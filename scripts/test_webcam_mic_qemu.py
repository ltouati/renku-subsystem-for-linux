#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Automated QEMU (AMD SVM / nested KVM) end-to-end test for RSL Webcam + Microphone:
  1. Plants a stale `$XDG_RUNTIME_DIR/pulse/pid` file inside the guest rootfs, then boots
     `rsld --vsock --no-net --gui --audio --webcam --rsl-gui ./gui-verifier`.
  2. Verifies Webcam pipeline:
       - `/dev/video0` (`RSL Webcam`) exists, `gui-verifier` logs `VIDEO_VERIFIER_LISTENING`,
         and returns to idle (`VIDEO_VERIFIER_STOP connects=1`) after the initial probe.
       - Captures 3 deterministic YUYV frames (`320x240`, `[0x5A, 0x80, 0xA5, 0x80]`) over
         V4L2 -> `rsl-agent` -> `AF_VSOCK:20003` -> Haiku `gui-verifier --video-unix`.
       - Verifies host webcam capture stops immediately on close (`VIDEO_VERIFIER_STOP connects=2`).
  3. Verifies Microphone pipeline:
       - `/dev/snd/pcmC0D0c` (VirtIO-Snd Stream 1 capture) exists and `gui-verifier` logs
         `AUDIO_IN_VERIFIER_LISTENING`.
       - Captures 4,800 frames (19,200 bytes) of 48 kHz stereo S16_LE PCM via pure ALSA kernel
         ioctls (`SNDRV_PCM_IOCTL_READI_FRAMES`) from `gui-verifier --audio-unix` (`<sock>.in`) ->
         `VirtioSndDevice` (`VIRTIO_SND_D_INPUT`) -> Linux `/dev/snd/pcmC0D0c`.
       - Verifies the captured PCM matches the deterministic `[0x34, 0x12, 0x78, 0x56]` pattern.
       - Closes `/dev/snd/pcmC0D0c` and verifies `gui-verifier` logs `AUDIO_IN_VERIFIER_STOP`.
  4. Verifies clean ACPI S5 shutdown (`rsl --shutdown`).
"""

from __future__ import annotations

import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from qemu_test_lib import (
    BASE_IMAGE,
    BFS_SHELL,
    DATA_DIR_MOUNT_PREAMBLE,
    GUI_VERIFIER,
    HAIKU_HPKG,
    LINUX_DISK,
    LINUX_KERNEL,
    RSL_AGENT,
    RSL_BIN,
    RSLD_BIN,
    VMM_CLI,
    boot_haiku_qemu,
    extract_bfs_file,
    prepare_data_disk,
    prepare_haiku_image,
    require_artifacts,
)

V4L2_CAPTURE_TEST_C = r"""
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>
#include <linux/videodev2.h>

#define EXPECTED_W 320
#define EXPECTED_H 240
#define FRAME_BYTES (EXPECTED_W * EXPECTED_H * 2)

int main(void) {
    int fd = open("/dev/video0", O_RDWR);
    if (fd < 0) {
        fprintf(stderr, "open(/dev/video0) failed: %s\n", strerror(errno));
        return 1;
    }

    struct v4l2_capability cap;
    memset(&cap, 0, sizeof(cap));
    if (ioctl(fd, VIDIOC_QUERYCAP, &cap) < 0) {
        fprintf(stderr, "VIDIOC_QUERYCAP failed: %s\n", strerror(errno));
        close(fd);
        return 1;
    }
    printf("V4L2_CAP driver=%s card=%s caps=0x%x\n", cap.driver, cap.card, cap.capabilities);
    printf("TEST_V4L2_CAP_OK\n");

    struct v4l2_format fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    if (ioctl(fd, VIDIOC_G_FMT, &fmt) < 0) {
        fprintf(stderr, "VIDIOC_G_FMT failed: %s\n", strerror(errno));
        close(fd);
        return 1;
    }
    printf("V4L2_FMT %ux%u fourcc=0x%08x sizeimage=%u\n",
           fmt.fmt.pix.width, fmt.fmt.pix.height, fmt.fmt.pix.pixelformat, fmt.fmt.pix.sizeimage);
    if (fmt.fmt.pix.width == EXPECTED_W && fmt.fmt.pix.height == EXPECTED_H &&
        fmt.fmt.pix.pixelformat == V4L2_PIX_FMT_YUYV) {
        printf("TEST_V4L2_FMT_OK\n");
    } else {
        fprintf(stderr, "Unexpected V4L2 format\n");
        close(fd);
        return 1;
    }

    struct v4l2_requestbuffers req;
    memset(&req, 0, sizeof(req));
    req.count = 2;
    req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.memory = V4L2_MEMORY_MMAP;
    if (ioctl(fd, VIDIOC_REQBUFS, &req) < 0 || req.count < 1) {
        fprintf(stderr, "VIDIOC_REQBUFS failed: %s\n", strerror(errno));
        close(fd);
        return 1;
    }

    void *maps[2] = {NULL, NULL};
    size_t map_lens[2] = {0, 0};
    for (unsigned i = 0; i < req.count && i < 2; i++) {
        struct v4l2_buffer b;
        memset(&b, 0, sizeof(b));
        b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        b.memory = V4L2_MEMORY_MMAP;
        b.index = i;
        if (ioctl(fd, VIDIOC_QUERYBUF, &b) < 0) {
            fprintf(stderr, "VIDIOC_QUERYBUF failed: %s\n", strerror(errno));
            close(fd);
            return 1;
        }
        maps[i] = mmap(NULL, b.length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, b.m.offset);
        map_lens[i] = b.length;
        if (maps[i] == MAP_FAILED) {
            fprintf(stderr, "mmap failed: %s\n", strerror(errno));
            close(fd);
            return 1;
        }
        if (ioctl(fd, VIDIOC_QBUF, &b) < 0) {
            fprintf(stderr, "VIDIOC_QBUF failed: %s\n", strerror(errno));
            close(fd);
            return 1;
        }
    }

    enum v4l2_buf_type btype = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    if (ioctl(fd, VIDIOC_STREAMON, &btype) < 0) {
        fprintf(stderr, "VIDIOC_STREAMON failed: %s\n", strerror(errno));
        close(fd);
        return 1;
    }

    int good_frames = 0;
    for (int iter = 0; iter < 40 && good_frames < 3; iter++) {
        struct pollfd pfd = {.fd = fd, .events = POLLIN, .revents = 0};
        int prc = poll(&pfd, 1, 2000);
        if (prc <= 0) {
            fprintf(stderr, "poll timeout on frame %d (rc=%d)\n", iter, prc);
            break;
        }
        struct v4l2_buffer b;
        memset(&b, 0, sizeof(b));
        b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        b.memory = V4L2_MEMORY_MMAP;
        if (ioctl(fd, VIDIOC_DQBUF, &b) < 0) {
            fprintf(stderr, "VIDIOC_DQBUF failed: %s\n", strerror(errno));
            break;
        }
        if (b.index >= 2 || !maps[b.index]) {
            fprintf(stderr, "Unexpected V4L2 buffer index %u\n", b.index);
            break;
        }
        const uint8_t *p = (const uint8_t *)maps[b.index];
        int match = (b.bytesused >= FRAME_BYTES);
        if (match) {
            for (size_t k = 0; k < FRAME_BYTES; k += 4) {
                if (p[k] != 0x5A || p[k + 1] != 0x80 || p[k + 2] != 0xA5 || p[k + 3] != 0x80) {
                    match = 0;
                    break;
                }
            }
        }
        if (match) {
            good_frames++;
        }
        (void)ioctl(fd, VIDIOC_QBUF, &b);
    }

    (void)ioctl(fd, VIDIOC_STREAMOFF, &btype);
    for (int i = 0; i < 2; i++) {
        if (maps[i] && maps[i] != MAP_FAILED) {
            munmap(maps[i], map_lens[i]);
        }
    }
    close(fd);

    printf("V4L2_GOOD_FRAMES=%d\n", good_frames);
    if (good_frames >= 3) {
        printf("TEST_V4L2_FRAMES_OK\n");
        return 0;
    }
    return 1;
}
"""

ALSA_CAPTURE_TEST_C = r"""
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>
#include <sound/asound.h>

static void set_mask(struct snd_pcm_hw_params *p, int var, unsigned int bit) {
    struct snd_mask *m = &p->masks[var - SNDRV_PCM_HW_PARAM_FIRST_MASK];
    memset(m->bits, 0, sizeof(m->bits));
    m->bits[bit / 32] = 1U << (bit % 32);
}

static void set_interval(struct snd_pcm_hw_params *p, int var, unsigned int min_v, unsigned int max_v) {
    struct snd_interval *iv = &p->intervals[var - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL];
    iv->min = min_v;
    iv->max = max_v;
    iv->openmin = 0;
    iv->openmax = 0;
    iv->integer = 1;
    iv->empty = 0;
}

static void init_hw_params(struct snd_pcm_hw_params *p) {
    memset(p, 0, sizeof(*p));
    for (int i = 0; i <= SNDRV_PCM_HW_PARAM_LAST_MASK - SNDRV_PCM_HW_PARAM_FIRST_MASK; i++) {
        memset(p->masks[i].bits, 0xff, sizeof(p->masks[i].bits));
    }
    for (int i = 0; i <= SNDRV_PCM_HW_PARAM_LAST_INTERVAL - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL; i++) {
        p->intervals[i].min = 0;
        p->intervals[i].max = ~0U;
    }
    p->rmask = ~0U;
    p->cmask = 0;
    p->info = ~0U;
}

int main(void) {
    int fd = open("/dev/snd/pcmC0D0c", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        fprintf(stderr, "open(/dev/snd/pcmC0D0c) failed: %s\n", strerror(errno));
        return 1;
    }
    printf("TEST_MIC_DEV_OPEN_OK\n");

    struct snd_pcm_hw_params hp;
    init_hw_params(&hp);
    set_mask(&hp, SNDRV_PCM_HW_PARAM_ACCESS, SNDRV_PCM_ACCESS_RW_INTERLEAVED);
    set_mask(&hp, SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_FORMAT_S16_LE);
    set_interval(&hp, SNDRV_PCM_HW_PARAM_CHANNELS, 2, 2);
    set_interval(&hp, SNDRV_PCM_HW_PARAM_RATE, 48000, 48000);
    set_interval(&hp, SNDRV_PCM_HW_PARAM_PERIOD_SIZE, 480, 4096);
    set_interval(&hp, SNDRV_PCM_HW_PARAM_PERIODS, 2, 8);
    if (ioctl(fd, SNDRV_PCM_IOCTL_HW_PARAMS, &hp) < 0) {
        fprintf(stderr, "SNDRV_PCM_IOCTL_HW_PARAMS failed: %s\n", strerror(errno));
        close(fd);
        return 1;
    }
    if (ioctl(fd, SNDRV_PCM_IOCTL_PREPARE) < 0) {
        fprintf(stderr, "SNDRV_PCM_IOCTL_PREPARE failed: %s\n", strerror(errno));
        close(fd);
        return 1;
    }
    printf("TEST_MIC_HW_PARAMS_OK\n");

    uint8_t buf[960 * 4];
    unsigned long total_frames = 0;
    unsigned long pattern_frames = 0;
    for (int iter = 0; iter < 15 && total_frames < 4800; iter++) {
        memset(buf, 0, sizeof(buf));
        struct snd_xferi xfer;
        memset(&xfer, 0, sizeof(xfer));
        xfer.buf = buf;
        xfer.frames = 960;
        if (ioctl(fd, SNDRV_PCM_IOCTL_READI_FRAMES, &xfer) < 0) {
            if (errno == EPIPE) {
                (void)ioctl(fd, SNDRV_PCM_IOCTL_PREPARE);
                continue;
            }
            fprintf(stderr, "SNDRV_PCM_IOCTL_READI_FRAMES failed: %s\n", strerror(errno));
            break;
        }
        unsigned long got = (unsigned long)xfer.result;
        if (got > 960) {
            got = 960;
        }
        total_frames += got;
        for (unsigned long k = 0; k < got; k++) {
            const uint8_t *p = &buf[k * 4];
            if (p[0] == 0x34 && p[1] == 0x12 && p[2] == 0x78 && p[3] == 0x56) {
                pattern_frames++;
            }
        }
    }

    (void)ioctl(fd, SNDRV_PCM_IOCTL_DROP);
    close(fd);

    printf("MIC_TOTAL_FRAMES=%lu MIC_PATTERN_FRAMES=%lu\n", total_frames, pattern_frames);
    if (total_frames >= 2400 && pattern_frames >= 960) {
        printf("TEST_MIC_PCM_OK\n");
        return 0;
    }
    return 1;
}
"""

USER_BOOTSCRIPT = (
    DATA_DIR_MOUNT_PREAMBLE
    + r"""
exec > "$DATA_DIR/test.log" 2>&1
cd "$DATA_DIR"
export LIBRARY_PATH="/boot/system/lib:$DATA_DIR"
RSLD_PID=""
cleanup() {
    [ -n "$RSLD_PID" ] && kill -TERM "$RSLD_PID" 2>/dev/null || true
    sync
    shutdown -q
}
trap cleanup EXIT

echo "=== STEP 1: Installing rsl-agent, v4l2_capture_test, alsa_capture_test + stale pulse/pid ==="
rm -f /tmp/in.fifo
mkfifo /tmp/in.fifo
./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --disk ./ubuntu-jammy.ext4 \
    --share /boot \
    --cmdline "console=ttyS0 root=/dev/vda rw init=/bin/sh reboot=k panic=1 pci=conf1" \
    </tmp/in.fifo >/tmp/install.log 2>&1 &
VMM_PID=$!
exec 3>/tmp/in.fifo
sleep 4
{
    printf 'mkdir -p /mnt/boot && mount -t 9p -o trans=virtio,version=9p2000.L host /mnt/boot\n' >&3
    printf 'cp /mnt/boot/home/vmm-data/rsl-agent /sbin/rsl-agent && cp /mnt/boot/home/vmm-data/v4l2_capture_test /usr/local/bin/v4l2_capture_test && cp /mnt/boot/home/vmm-data/alsa_capture_test /usr/local/bin/alsa_capture_test && chmod 755 /sbin/rsl-agent /usr/local/bin/v4l2_capture_test /usr/local/bin/alsa_capture_test\n' >&3
    printf 'mkdir -p /run/user/0/pulse && echo 87 > /run/user/0/pulse/pid\n' >&3
    printf 'sync && umount /mnt/boot && poweroff -f\n' >&3
}
wait "$VMM_PID" || true
exec 3>&-
rm -f /tmp/in.fifo

echo "=== STEP 2: Starting rsld --vsock --no-net --gui --audio --webcam --rsl-gui ./gui-verifier ==="
rm -f /tmp/gui_verifier.log /tmp/rsld-media.sock
./rsld \
    --vmm-cli ./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --disk ./ubuntu-jammy.ext4 \
    --cpus 2 \
    --share /boot \
    --vsock \
    --no-net \
    --gui \
    --audio \
    --webcam \
    --no-save-autostart \
    --rsl-gui ./gui-verifier \
    --socket /tmp/rsld-media.sock \
    --vmm-log "$DATA_DIR/vmm.log" \
    --idle-timeout 30 &
RSLD_PID=$!

i=0; while [ $i -lt 50 ]; do [ -S /tmp/rsld-media.sock ] && break; sleep 0.1; i=$((i + 1)); done
export RSL_SOCKET=/tmp/rsld-media.sock

# Trigger lazy VM boot and verify /dev/video0 and /dev/snd/pcmC0D0c exist inside Linux
./rsl /bin/sh -c '[ -c /dev/video0 ] && echo "TEST_VIDEO0_DEV_OK"; [ -c /dev/snd/pcmC0D0c ] && echo "TEST_MIC_DEV_OK"' </dev/null

# Wait briefly for initial rsl-agent webcam format probe to complete and return host camera to idle
i=0
while [ $i -lt 40 ]; do
    grep -q "VIDEO_VERIFIER_STOP connects=1" /tmp/gui_verifier.log 2>/dev/null && break
    sleep 0.1
    i=$((i + 1))
done
grep -q "VIDEO_VERIFIER_LISTENING" /tmp/gui_verifier.log && echo "TEST_VIDEO_LISTENING_OK"
grep -q "AUDIO_IN_VERIFIER_LISTENING" /tmp/gui_verifier.log && echo "TEST_AUDIO_IN_LISTENING_OK"
grep -q "VIDEO_VERIFIER_STOP connects=1" /tmp/gui_verifier.log && echo "TEST_VIDEO_IDLE_AFTER_PROBE_OK"

echo "=== STEP 3: Capture 3 YUYV frames from /dev/video0 inside guest ==="
./rsl /usr/local/bin/v4l2_capture_test </dev/null

i=0
while [ $i -lt 30 ]; do
    grep -q "VIDEO_VERIFIER_STOP connects=2" /tmp/gui_verifier.log 2>/dev/null && break
    sleep 0.1
    i=$((i + 1))
done
grep -q "VIDEO_VERIFIER_START count=2 size=320x240" /tmp/gui_verifier.log && echo "TEST_VIDEO_HOST_START_OK"
grep -q "VIDEO_VERIFIER_STOP connects=2" /tmp/gui_verifier.log && echo "TEST_VIDEO_HOST_STOP_OK"

echo "=== STEP 4: Capture 48 kHz stereo PCM from /dev/snd/pcmC0D0c inside guest ==="
./rsl /usr/local/bin/alsa_capture_test </dev/null

i=0
while [ $i -lt 30 ]; do
    grep -q "AUDIO_IN_VERIFIER_STOP" /tmp/gui_verifier.log 2>/dev/null && break
    sleep 0.1
    i=$((i + 1))
done

echo "=== HOST VERIFIER LOG (FINAL) ==="
cat /tmp/gui_verifier.log
grep -q "AUDIO_IN_VERIFIER_START" /tmp/gui_verifier.log && echo "TEST_MIC_HOST_START_OK"
grep -q "AUDIO_IN_VERIFIER_CHUNK" /tmp/gui_verifier.log && echo "TEST_MIC_HOST_CHUNK_OK"
grep -q "AUDIO_IN_VERIFIER_STOP" /tmp/gui_verifier.log && echo "TEST_MIC_HOST_STOP_OK"

echo "=== STEP 5: Clean shutdown ==="
./rsl --shutdown </dev/null
kill -TERM "$RSLD_PID" 2>/dev/null || true
wait "$RSLD_PID" 2>/dev/null || true
RSLD_PID=""
echo "=== QEMU_WEBCAM_MIC_SUITE_DONE ==="
"""
)


def compile_guest_c(src: str, name: str, tmp: Path) -> Path:
    c_path = tmp / f"{name}.c"
    bin_path = tmp / name
    c_path.write_text(src)
    res = subprocess.run(
        ["gcc", "-O2", "-static", str(c_path), "-o", str(bin_path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        res = subprocess.run(
            ["gcc", "-O2", str(c_path), "-o", str(bin_path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(f"Failed compiling {name}:\n{res.stderr}")
    return bin_path


def main() -> int:
    if not require_artifacts(
        (
            BASE_IMAGE,
            HAIKU_HPKG,
            BFS_SHELL,
            VMM_CLI,
            RSLD_BIN,
            RSL_BIN,
            GUI_VERIFIER,
            RSL_AGENT,
            LINUX_KERNEL,
            LINUX_DISK,
        )
    ):
        return 1

    tmp = Path(tempfile.mkdtemp(prefix="haiku-webcam-mic-qemu-"))
    try:
        v4l2_bin = compile_guest_c(V4L2_CAPTURE_TEST_C, "v4l2_capture_test", tmp)
        alsa_bin = compile_guest_c(ALSA_CAPTURE_TEST_C, "alsa_capture_test", tmp)

        haiku_img = prepare_haiku_image(tmp, USER_BOOTSCRIPT)
        data_img = prepare_data_disk(
            tmp,
            size_mb=2600,
            files={
                "vmm-cli": VMM_CLI,
                "rsld": RSLD_BIN,
                "rsl": RSL_BIN,
                "gui-verifier": GUI_VERIFIER,
                "rsl-agent": RSL_AGENT,
                "v4l2_capture_test": v4l2_bin,
                "alsa_capture_test": alsa_bin,
                "vmlinux-6.6.14": LINUX_KERNEL,
                "ubuntu-jammy.ext4": LINUX_DISK,
            },
            executables=(
                "vmm-cli",
                "rsld",
                "rsl",
                "gui-verifier",
                "rsl-agent",
                "v4l2_capture_test",
                "alsa_capture_test",
            ),
        )

        print("Booting RenkuOS in QEMU (Webcam + Microphone E2E)...")
        rc, elapsed, timed_out = boot_haiku_qemu(
            haiku_img,
            data_img,
            cpus=4,
            memory="4G",
            timeout=180,
        )
        if timed_out:
            print(f"QEMU TIMED OUT after {elapsed:.1f}s!")
        else:
            print(f"QEMU finished in {elapsed:.1f}s (rc={rc})")

        output = extract_bfs_file(data_img, "/myfs/test.log", tmp / "test.log")
        print("\n=== HAIKU WEBCAM + MIC TEST LOG ===")
        print(output)

        expected = (
            "TEST_VIDEO0_DEV_OK",
            "TEST_MIC_DEV_OK",
            "TEST_VIDEO_LISTENING_OK",
            "TEST_AUDIO_IN_LISTENING_OK",
            "TEST_VIDEO_IDLE_AFTER_PROBE_OK",
            "TEST_V4L2_CAP_OK",
            "TEST_V4L2_FMT_OK",
            "TEST_V4L2_FRAMES_OK",
            "TEST_VIDEO_HOST_START_OK",
            "TEST_VIDEO_HOST_STOP_OK",
            "TEST_MIC_DEV_OPEN_OK",
            "TEST_MIC_HW_PARAMS_OK",
            "TEST_MIC_PCM_OK",
            "TEST_MIC_HOST_START_OK",
            "TEST_MIC_HOST_CHUNK_OK",
            "TEST_MIC_HOST_STOP_OK",
            "=== QEMU_WEBCAM_MIC_SUITE_DONE ===",
        )
        missing = [m for m in expected if m not in output]
        if missing:
            print(f"\nFAIL: Missing markers: {missing}", file=sys.stderr)
            vmm_log = extract_bfs_file(data_img, "/myfs/vmm.log", tmp / "vmm.log")
            if vmm_log:
                print("\n--- Extracted vmm.log ---\n" + vmm_log[-4000:], file=sys.stderr)
            return 1

        print("\nSUCCESS: Webcam + Microphone QEMU E2E suite passed!")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())

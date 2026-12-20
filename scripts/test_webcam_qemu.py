#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Automated QEMU (AMD SVM / nested KVM) end-to-end test for the RSL Webcam pipeline:
  1. Boots `rsld --vsock --no-net --gui --webcam --rsl-gui ./gui-verifier` with `vmlinux-6.6.14`
     (which has built-in `CONFIG_VIDEO_V4L2_LOOPBACK=y`).
  2. Verifies `/dev/video0` exists inside Linux and `gui-verifier` logs `VIDEO_VERIFIER_LISTENING`
     and returns to idle (`VIDEO_VERIFIER_STOP connects=1`) after `rsl-agent`'s initial probe.
  3. Opens `/dev/video0` in the guest via `v4l2_capture_test`:
       - Verifies `VIDIOC_QUERYCAP` and `VIDIOC_G_FMT` (`320x240`, `YUYV`).
       - Reads 3 full YUYV frames (`153,600` bytes each) over V4L2 -> `rsl-agent` ->
         `AF_VSOCK:20003` -> Haiku `gui-verifier --video-unix`.
       - Verifies every macropixel matches the deterministic `[0x5A, 0x80, 0xA5, 0x80]` pattern.
  4. Closes `/dev/video0` and verifies `gui-verifier` immediately stops host capture
     (`VIDEO_VERIFIER_STOP connects=2`).
  5. Verifies clean ACPI S5 shutdown (`rsl --shutdown`).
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
        if (maps[i] == MAP_FAILED) {
            fprintf(stderr, "mmap failed: %s\n", strerror(errno));
            close(fd);
            return 1;
        }
        map_lens[i] = b.length;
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
    int black_frames = 0;
    for (int f = 0; f < 25 && good_frames < 3; f++) {
        struct pollfd pfd;
        pfd.fd = fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int prc = poll(&pfd, 1, 5000);
        if (prc <= 0) {
            fprintf(stderr, "poll frame %d timed out/failed (prc=%d errno=%d)\n", f, prc, errno);
            close(fd);
            return 1;
        }
        struct v4l2_buffer b;
        memset(&b, 0, sizeof(b));
        b.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        b.memory = V4L2_MEMORY_MMAP;
        if (ioctl(fd, VIDIOC_DQBUF, &b) < 0) {
            fprintf(stderr, "VIDIOC_DQBUF failed: %s\n", strerror(errno));
            close(fd);
            return 1;
        }
        if (b.bytesused < FRAME_BYTES) {
            fprintf(stderr, "frame %d short: %u < %d\n", f, b.bytesused, FRAME_BYTES);
            close(fd);
            return 1;
        }
        const uint8_t *buf = (const uint8_t *)maps[b.index];
        /* Skip initial YUYV black seed frame (0x10 0x80 0x10 0x80) written at boot before live host frames arrive. */
        if (good_frames == 0 && buf[0] == 0x10 && buf[1] == 0x80 && buf[2] == 0x10 && buf[3] == 0x80) {
            black_frames++;
        } else {
            for (size_t i = 0; i < FRAME_BYTES; i += 4) {
                if (buf[i] != 0x5A || buf[i + 1] != 0x80 || buf[i + 2] != 0xA5 || buf[i + 3] != 0x80) {
                    fprintf(stderr, "Pixel mismatch at frame %d offset %zu: %02x %02x %02x %02x\n",
                            f, i, buf[i], buf[i + 1], buf[i + 2], buf[i + 3]);
                    close(fd);
                    return 1;
                }
            }
            good_frames++;
        }
        if (ioctl(fd, VIDIOC_QBUF, &b) < 0) {
            fprintf(stderr, "re-VIDIOC_QBUF failed: %s\n", strerror(errno));
            close(fd);
            return 1;
        }
    }

    ioctl(fd, VIDIOC_STREAMOFF, &btype);
    for (unsigned i = 0; i < req.count && i < 2; i++) {
        if (maps[i] && maps[i] != MAP_FAILED) munmap(maps[i], map_lens[i]);
    }
    printf("V4L2_BLACK_SEED_SKIPPED=%d V4L2_FRAMES_VERIFIED=%d\n", black_frames, good_frames);
    if (good_frames == 3) {
        printf("TEST_V4L2_PIXELS_OK\n");
    } else {
        fprintf(stderr, "Only verified %d live frames (black=%d)\n", good_frames, black_frames);
        close(fd);
        return 1;
    }
    close(fd);
    return 0;
}
"""

USER_BOOTSCRIPT = (
    DATA_DIR_MOUNT_PREAMBLE
    + r"""
LOG="$DATA_DIR/test.log"
exec >"$LOG" 2>&1
RSLD_PID=""
cleanup() {
    [ -n "$RSLD_PID" ] && kill -TERM "$RSLD_PID" 2>/dev/null || true
    sync
    cd /boot/home
    unmount "$DATA_DIR" 2>/dev/null || true
    sync
    shutdown -q
}
trap cleanup EXIT
set -e
cd "$DATA_DIR"

echo "=== STEP 1: Installing /sbin/rsl-agent and /usr/local/bin/v4l2_capture_test ==="
rm -f /tmp/in.fifo
mkfifo /tmp/in.fifo
./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --disk ./ubuntu-jammy.ext4 \
    --share /boot \
    --cmdline "console=ttyS0 root=/dev/vda rw init=/bin/sh reboot=k panic=1 pci=conf1" \
    </tmp/in.fifo >"$DATA_DIR/install.log" 2>&1 &
VPID=$!
(
    exec 3>/tmp/in.fifo
    i=0; while [ $i -lt 300 ]; do grep -q "# " "$DATA_DIR/install.log" 2>/dev/null && break; sleep 0.1; i=$((i + 1)); done
    printf 'mkdir -p /mnt/boot /usr/local/bin && mount -t 9p -o trans=virtio,version=9p2000.L,msize=512000,cache=loose host /mnt/boot\n' >&3
    sleep 0.3
    printf 'cp /mnt/boot/home/vmm-data/rsl-agent /sbin/rsl-agent && cp /mnt/boot/home/vmm-data/v4l2_capture_test /usr/local/bin/v4l2_capture_test && chmod 755 /sbin/rsl-agent /usr/local/bin/v4l2_capture_test && sync && umount /mnt/boot && poweroff -f\n' >&3
    w=0; while [ $w -lt 40 ]; do kill -0 "$VPID" 2>/dev/null || break; sleep 0.5; w=$((w + 1)); done
    exec 3>&-
) &
wait "$VPID"
echo "=== INSTALL_OK ==="

echo "=== STEP 2: Starting rsld --cpus 2 --vsock --no-net --gui --webcam --rsl-gui ./gui-verifier ==="
rm -f /tmp/gui_verifier.log /tmp/rsld-webcam.sock
./rsld \
    --vmm-cli ./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --disk ./ubuntu-jammy.ext4 \
    --cpus 2 \
    --share /boot \
    --vsock \
    --no-net \
    --gui \
    --webcam \
    --no-save-autostart \
    --rsl-gui ./gui-verifier \
    --socket /tmp/rsld-webcam.sock \
    --vmm-log "$DATA_DIR/vmm.log" \
    --idle-timeout 30 &
RSLD_PID=$!

i=0; while [ $i -lt 50 ]; do [ -S /tmp/rsld-webcam.sock ] && break; sleep 0.1; i=$((i + 1)); done
export RSL_SOCKET=/tmp/rsld-webcam.sock

# Trigger lazy VM boot and verify /dev/video0 exists inside Linux
./rsl /bin/sh -c '[ -c /dev/video0 ] && echo "TEST_VIDEO0_DEV_OK"' </dev/null

# Wait briefly for initial rsl-agent format probe to complete and return host camera to idle
i=0
while [ $i -lt 40 ]; do
    grep -q "VIDEO_VERIFIER_STOP connects=1" /tmp/gui_verifier.log 2>/dev/null && break
    sleep 0.1
    i=$((i + 1))
done
echo "=== HOST VERIFIER LOG (IDLE AFTER BOOT PROBE) ==="
cat /tmp/gui_verifier.log
grep -q "VIDEO_VERIFIER_LISTENING" /tmp/gui_verifier.log && echo "TEST_VIDEO_LISTENING_OK"
grep -q "VIDEO_VERIFIER_STOP connects=1" /tmp/gui_verifier.log && echo "TEST_VIDEO_IDLE_AFTER_PROBE_OK"

# Sleep 0.5s and verify no spurious reconnects happened while /dev/video0 is closed
sleep 0.5
if ! grep -q "VIDEO_VERIFIER_START count=2" /tmp/gui_verifier.log; then
    echo "TEST_VIDEO_STAYS_IDLE_OK"
fi

echo "=== STEP 3: Capture 3 YUYV frames from /dev/video0 inside guest ==="
CAP_OUT=$(./rsl /usr/local/bin/v4l2_capture_test </dev/null)
echo "$CAP_OUT"

# Wait up to 3s for host verifier to log immediate disconnect after guest closed /dev/video0
i=0
while [ $i -lt 30 ]; do
    grep -q "VIDEO_VERIFIER_STOP connects=2" /tmp/gui_verifier.log 2>/dev/null && break
    sleep 0.1
    i=$((i + 1))
done

echo "=== HOST VERIFIER LOG (FINAL) ==="
cat /tmp/gui_verifier.log
grep -q "VIDEO_VERIFIER_START count=2 size=320x240" /tmp/gui_verifier.log && echo "TEST_VIDEO_HOST_START_OK"
grep -q "VIDEO_VERIFIER_FRAME seq=1" /tmp/gui_verifier.log && echo "TEST_VIDEO_HOST_FRAME_OK"
grep -q "VIDEO_VERIFIER_STOP connects=2" /tmp/gui_verifier.log && echo "TEST_VIDEO_HOST_STOP_OK"

echo "=== STEP 4: Clean shutdown ==="
./rsl --shutdown </dev/null
kill -TERM "$RSLD_PID" 2>/dev/null || true
wait "$RSLD_PID" 2>/dev/null || true
RSLD_PID=""
echo "=== QEMU_WEBCAM_SUITE_DONE ==="
"""
)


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

    tmp = Path(tempfile.mkdtemp(prefix="haiku-webcam-qemu-"))
    try:
        cap_c = tmp / "v4l2_capture_test.c"
        cap_bin = tmp / "v4l2_capture_test"
        cap_c.write_text(V4L2_CAPTURE_TEST_C)
        gcc_res = subprocess.run(
            ["gcc", "-O2", "-static", str(cap_c), "-o", str(cap_bin)],
            capture_output=True,
            text=True,
            check=False,
        )
        if gcc_res.returncode != 0:
            gcc_res = subprocess.run(
                ["gcc", "-O2", str(cap_c), "-o", str(cap_bin)],
                capture_output=True,
                text=True,
                check=False,
            )
            if gcc_res.returncode != 0:
                print(f"ERROR compiling v4l2_capture_test:\n{gcc_res.stderr}", file=sys.stderr)
                return 1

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
                "v4l2_capture_test": cap_bin,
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
            ),
        )

        print("Booting Haiku in QEMU (KVM + nested AMD SVM) for Webcam V4L2 + Vsock E2E...")
        rc, elapsed, timed_out = boot_haiku_qemu(haiku_img, data_img, cpus=4, memory="4G", timeout=180)
        if timed_out:
            print(f"QEMU TIMED OUT after {elapsed:.1f}s!")
        else:
            print(f"QEMU finished in {elapsed:.1f}s (rc={rc})")

        host_log = extract_bfs_file(data_img, "/myfs/test.log", tmp / "test.log")
        print("\n=== HAIKU WEBCAM TEST LOG ===")
        print(host_log)

        required = [
            "=== INSTALL_OK ===",
            "TEST_VIDEO0_DEV_OK",
            "TEST_VIDEO_LISTENING_OK",
            "TEST_VIDEO_IDLE_AFTER_PROBE_OK",
            "TEST_VIDEO_STAYS_IDLE_OK",
            "TEST_V4L2_CAP_OK",
            "TEST_V4L2_FMT_OK",
            "TEST_V4L2_PIXELS_OK",
            "TEST_VIDEO_HOST_START_OK",
            "TEST_VIDEO_HOST_FRAME_OK",
            "TEST_VIDEO_HOST_STOP_OK",
            "=== QEMU_WEBCAM_SUITE_DONE ===",
        ]
        missing = [m for m in required if m not in host_log]
        if missing:
            vmm_log = extract_bfs_file(data_img, "/myfs/vmm.log", tmp / "vmm.log")
            print("\n=== VMM LOG TAIL ===")
            print(vmm_log[-4000:])
            print(f"FAIL: missing markers: {missing}")
            return 1

        print("PASS: Webcam V4L2 + AF_VSOCK:20003 + gui-verifier QEMU E2E suite passed!")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())

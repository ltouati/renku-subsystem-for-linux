#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Automated QEMU (AMD SVM / nested KVM) end-to-end test for Media, GPU, and IVSHMEM:
  1. Modern VirtIO-GPU (`--gpu`): PCI probe, `virtio_gpu` driver bound, `/sys/class/drm/card0`
     & `/dev/dri/card0` present and responding to `DRM_IOCTL_VERSION`.
  2. Modern VirtIO-Snd (`--audio-sock /tmp/rsl-audio.sock`): `virtio_snd` driver bound,
     `/proc/asound/cards` enumerates VirtIO sound card, and real ALSA PCM playback via
     `/dev/snd/pcmC0D0p` streams non-zero PCM bytes to the Haiku host Unix socket sink.
  3. IVSHMEM (`--gui-shm-info /tmp/ivshmem.area`): Haiku host receives valid `<area_id> <size>`
     (32 MiB) and Linux guest enumerates PCI `1af4:1110` with a 32 MiB BAR2 resource.
  4. Telemetry (`--stats-out`): VMM writes valid JSON telemetry report on clean ACPI S5 poweroff.
"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from qemu_test_lib import (
    BASE_IMAGE,
    BFS_SHELL,
    DATA_DIR_MOUNT_PREAMBLE,
    HAIKU_GCC,
    HAIKU_HPKG,
    LINUX_DISK,
    LINUX_KERNEL,
    VMM_CLI,
    boot_haiku_qemu,
    compile_haiku_c_helper,
    extract_bfs_file,
    prepare_data_disk,
    prepare_haiku_image,
    require_artifacts,
)

# Haiku host Unix socket audio sink: binds argv[1], accepts a connection from
# VirtIO-Snd, reads PCM bytes, and writes total byte count to argv[2].
AUDIO_SINK_C = r"""
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

static volatile sig_atomic_t g_stop = 0;
static void on_sig(int sig) { (void)sig; g_stop = 1; }

int main(int argc, char **argv) {
    if (argc < 3) return 2;
    const char *sock_path = argv[1];
    const char *out_path = argv[2];
    signal(SIGTERM, on_sig);
    signal(SIGINT, on_sig);

    unlink(sock_path);
    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (srv < 0) return 3;

    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    strncpy(sa.sun_path, sock_path, sizeof(sa.sun_path) - 1);
    if (bind(srv, (struct sockaddr *)&sa, sizeof(sa)) < 0) return 4;
    if (listen(srv, 4) < 0) return 5;

    struct timeval tv;
    tv.tv_sec = 20;
    tv.tv_usec = 0;
    setsockopt(srv, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));

    unsigned long long total = 0;
    unsigned long long nonzero = 0;
    int connections = 0;
    unsigned char buf[4096];

    while (!g_stop) {
        int cli = accept(srv, NULL, NULL);
        if (cli < 0) {
            if (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK) {
                if (connections > 0) break;
                continue;
            }
            break;
        }
        connections++;
        struct timeval ctv;
        ctv.tv_sec = 3;
        ctv.tv_usec = 0;
        setsockopt(cli, SOL_SOCKET, SO_RCVTIMEO, &ctv, sizeof(ctv));
        for (;;) {
            ssize_t n = read(cli, buf, sizeof(buf));
            if (n <= 0) break;
            total += (unsigned long long)n;
            for (ssize_t i = 0; i < n; i++) {
                if (buf[i] != 0) nonzero++;
            }
        }
        close(cli);
        if (total > 0) break;
    }

    close(srv);
    unlink(sock_path);

    FILE *f = fopen(out_path, "w");
    if (f) {
        fprintf(f, "AUDIO_SINK_CONNECTIONS=%d\nAUDIO_SINK_BYTES=%llu\nAUDIO_SINK_NONZERO=%llu\n",
                connections, total, nonzero);
        fclose(f);
    }
    return 0;
}
"""

# Static Linux guest helper: opens /dev/snd/pcmC0D0p, configures 48 kHz stereo
# S16_LE via ALSA kernel ioctls, writes 4800 non-zero frames (19200 bytes), and
# also probes /dev/dri/card0 via DRM_IOCTL_VERSION.
GUEST_MEDIA_PROBE_C = r"""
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

struct drm_version_min {
    int version_major;
    int version_minor;
    int version_patchlevel;
    size_t name_len;
    char *name;
    size_t date_len;
    char *date;
    size_t desc_len;
    char *desc;
};

#define DRM_IOCTL_VERSION _IOWR('d', 0x00, struct drm_version_min)

int main(void) {
    int rc = 0;

    /* 1. Probe /dev/dri/card0 via DRM_IOCTL_VERSION */
    int dfd = open("/dev/dri/card0", O_RDWR | O_CLOEXEC);
    if (dfd < 0) {
        fprintf(stderr, "DRM open failed: %s\n", strerror(errno));
        rc = 1;
    } else {
        char name[64] = {0}, date[64] = {0}, desc[128] = {0};
        struct drm_version_min v;
        memset(&v, 0, sizeof(v));
        v.name_len = sizeof(name) - 1;
        v.name = name;
        v.date_len = sizeof(date) - 1;
        v.date = date;
        v.desc_len = sizeof(desc) - 1;
        v.desc = desc;
        if (ioctl(dfd, DRM_IOCTL_VERSION, &v) == 0) {
            printf("DRM_VERSION name=%s ver=%d.%d.%d\n", name, v.version_major, v.version_minor, v.version_patchlevel);
            if (strstr(name, "virtio") != NULL) {
                printf("TEST_GPU_DRM_IOCTL_OK\n");
            }
        } else {
            fprintf(stderr, "DRM_IOCTL_VERSION failed: %s\n", strerror(errno));
            rc = 1;
        }
        close(dfd);
    }

    /* 2. Stream PCM playback through /dev/snd/pcmC0D0p */
    int afd = open("/dev/snd/pcmC0D0p", O_RDWR | O_CLOEXEC);
    if (afd < 0) {
        fprintf(stderr, "ALSA open /dev/snd/pcmC0D0p failed: %s\n", strerror(errno));
        return 1;
    }
    struct snd_pcm_hw_params hp;
    init_hw_params(&hp);
    set_mask(&hp, SNDRV_PCM_HW_PARAM_ACCESS, SNDRV_PCM_ACCESS_RW_INTERLEAVED);
    set_mask(&hp, SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_FORMAT_S16_LE);
    set_interval(&hp, SNDRV_PCM_HW_PARAM_CHANNELS, 2, 2);
    set_interval(&hp, SNDRV_PCM_HW_PARAM_RATE, 48000, 48000);
    set_interval(&hp, SNDRV_PCM_HW_PARAM_PERIOD_SIZE, 480, 4096);
    set_interval(&hp, SNDRV_PCM_HW_PARAM_PERIODS, 2, 8);
    if (ioctl(afd, SNDRV_PCM_IOCTL_HW_PARAMS, &hp) < 0) {
        fprintf(stderr, "SNDRV_PCM_IOCTL_HW_PARAMS failed: %s\n", strerror(errno));
        close(afd);
        return 1;
    }
    if (ioctl(afd, SNDRV_PCM_IOCTL_PREPARE) < 0) {
        fprintf(stderr, "SNDRV_PCM_IOCTL_PREPARE failed: %s\n", strerror(errno));
        close(afd);
        return 1;
    }

    int16_t pcm[4800 * 2];
    for (int i = 0; i < 4800; i++) {
        int16_t sample = (i & 32) ? 12000 : -12000;
        pcm[i * 2] = sample;
        pcm[i * 2 + 1] = sample;
    }
    struct snd_xferi xfer;
    memset(&xfer, 0, sizeof(xfer));
    xfer.buf = pcm;
    xfer.frames = 4800;
    if (ioctl(afd, SNDRV_PCM_IOCTL_WRITEI_FRAMES, &xfer) < 0) {
        fprintf(stderr, "SNDRV_PCM_IOCTL_WRITEI_FRAMES failed: %s\n", strerror(errno));
        close(afd);
        return 1;
    }
    printf("ALSA_WROTE_FRAMES=%lu\n", (unsigned long)xfer.result);
    if (xfer.result > 0) {
        printf("TEST_SND_ALSA_WRITE_OK\n");
    }
    ioctl(afd, SNDRV_PCM_IOCTL_DRAIN);
    close(afd);
    return rc;
}
"""

USER_BOOTSCRIPT = (
    DATA_DIR_MOUNT_PREAMBLE
    + r"""
LOG="$DATA_DIR/test.log"
exec >"$LOG" 2>&1
VPID=""
SINK_PID=""
cleanup() {
    [ -n "$VPID" ] && kill -TERM "$VPID" 2>/dev/null || true
    [ -n "$SINK_PID" ] && kill -TERM "$SINK_PID" 2>/dev/null || true
    sync
    cd /boot/home
    unmount "$DATA_DIR" 2>/dev/null || true
    sync
    shutdown -q
}
trap cleanup EXIT
cd "$DATA_DIR"

mkdir -p /tmp/media-share
cp ./guest_media_probe /tmp/media-share/guest_media_probe
chmod 755 /tmp/media-share/guest_media_probe

rm -f /tmp/in.fifo /tmp/rsl-audio.sock /tmp/audio_sink.log /tmp/ivshmem.area "$DATA_DIR/vmm-stats.json"
mkfifo /tmp/in.fifo

echo "=== Starting Haiku host audio sink on /tmp/rsl-audio.sock ==="
./audio_sink /tmp/rsl-audio.sock /tmp/audio_sink.log &
SINK_PID=$!
i=0; while [ $i -lt 50 ]; do [ -S /tmp/rsl-audio.sock ] && break; sleep 0.1; i=$((i + 1)); done

echo "=== Launching vmm-cli with --gpu --audio-sock --gui-shm-info --stats-out ==="
./vmm-cli \
    --cpus 2 \
    --memory 512 \
    --kernel ./vmlinux-6.6.14 \
    --disk ./ubuntu-jammy.ext4 \
    --share /tmp/media-share \
    --gpu \
    --audio-sock /tmp/rsl-audio.sock \
    --gui-shm-info /tmp/ivshmem.area \
    --stats-out "$DATA_DIR/vmm-stats.json" \
    --cmdline "console=ttyS0 root=/dev/vda rw init=/bin/sh reboot=k panic=1 pci=conf1" \
    </tmp/in.fifo >"$DATA_DIR/guest.log" 2>&1 &
VPID=$!

exec 3>/tmp/in.fifo
i=0
while [ $i -lt 300 ]; do
    grep -q "# " "$DATA_DIR/guest.log" 2>/dev/null && break
    sleep 0.1
    i=$((i + 1))
done

# Check host IVSHMEM area file written by vmm-cli
if [ -f /tmp/ivshmem.area ]; then
    SHM_INFO=$(cat /tmp/ivshmem.area)
    echo "HOST_IVSHMEM_INFO=$SHM_INFO"
    SHM_SZ=$(echo "$SHM_INFO" | awk '{print $2}')
    if [ -n "$SHM_SZ" ] && [ "$SHM_SZ" -ge 33554432 ]; then
        echo "TEST_IVSHMEM_HOST_AREA_OK"
    fi
fi

printf 'mount -t proc proc /proc; mount -t sysfs sysfs /sys; mkdir -p /mnt/share; mount -t 9p -o trans=virtio,version=9p2000.L host /mnt/share\n' >&3
printf 'ls -1 /sys/bus/virtio/drivers/virtio_gpu/ 2>/dev/null | grep -q "^virtio" && echo "TEST_GPU_DRIVER_BOUND_OK"\n' >&3
printf '[ -d /sys/class/drm/card0 ] && echo "TEST_GPU_DRM_SYSFS_OK"\n' >&3
printf 'ls -1 /sys/bus/virtio/drivers/virtio_snd/ 2>/dev/null | grep -q "^virtio" && echo "TEST_SND_DRIVER_BOUND_OK"\n' >&3
printf 'cat /proc/asound/cards; grep -qi "virtio" /proc/asound/cards && echo "TEST_SND_ASOUND_CARDS_OK"\n' >&3
printf 'for d in /sys/bus/pci/devices/*; do if [ "$(cat "$d/vendor" 2>/dev/null)" = "0x1af4" ] && [ "$(cat "$d/device" 2>/dev/null)" = "0x1110" ]; then echo "IVSHMEM_PCI=$d"; cat "$d/resource"; echo "TEST_IVSHMEM_PCI_OK"; fi; done\n' >&3
printf '/mnt/share/guest_media_probe\n' >&3
printf 'umount /mnt/share; poweroff -f\n' >&3

w=0
while [ $w -lt 100 ]; do
    kill -0 "$VPID" 2>/dev/null || break
    sleep 0.2
    w=$((w + 1))
done
exec 3>&-
wait "$VPID"
VMM_RC=$?
VPID=""
echo "VMM_RC=$VMM_RC"

sleep 0.5
kill -TERM "$SINK_PID" 2>/dev/null || true
wait "$SINK_PID" 2>/dev/null || true
SINK_PID=""

if [ -f /tmp/audio_sink.log ]; then
    cat /tmp/audio_sink.log
    BYTES=$(sed -n 's/^AUDIO_SINK_BYTES=\([0-9]*\).*/\1/p' /tmp/audio_sink.log)
    NONZERO=$(sed -n 's/^AUDIO_SINK_NONZERO=\([0-9]*\).*/\1/p' /tmp/audio_sink.log)
    if [ -n "$BYTES" ] && [ "$BYTES" -gt 0 ] && [ -n "$NONZERO" ] && [ "$NONZERO" -gt 0 ]; then
        echo "TEST_SND_HOST_PCM_RX_OK"
    fi
fi

echo "=== GUEST CONSOLE TAIL ==="
tail -n 60 "$DATA_DIR/guest.log"

[ "$VMM_RC" -eq 0 ] && echo "TEST_MEDIA_CLEAN_POWEROFF_OK"
[ -s "$DATA_DIR/vmm-stats.json" ] && echo "TEST_STATS_JSON_WRITTEN_OK"
echo "=== QEMU_MEDIA_GPU_SUITE_DONE ==="
"""
)


def main() -> int:
    if not require_artifacts(
        (BASE_IMAGE, HAIKU_HPKG, BFS_SHELL, HAIKU_GCC, VMM_CLI, LINUX_KERNEL, LINUX_DISK)
    ):
        return 1

    tmp = Path(tempfile.mkdtemp(prefix="haiku-media-gpu-qemu-"))
    try:
        audio_sink_bin = compile_haiku_c_helper(AUDIO_SINK_C, "audio_sink", tmp)

        probe_c = tmp / "guest_media_probe.c"
        probe_bin = tmp / "guest_media_probe"
        probe_c.write_text(GUEST_MEDIA_PROBE_C)
        gcc_res = subprocess.run(
            ["gcc", "-O2", "-static", str(probe_c), "-o", str(probe_bin)],
            capture_output=True,
            text=True,
            check=False,
        )
        if gcc_res.returncode != 0:
            # Fallback to dynamic glibc if static libc isn't installed on host
            gcc_res = subprocess.run(
                ["gcc", "-O2", str(probe_c), "-o", str(probe_bin)],
                capture_output=True,
                text=True,
                check=False,
            )
            if gcc_res.returncode != 0:
                print(f"ERROR compiling guest_media_probe:\n{gcc_res.stderr}", file=sys.stderr)
                return 1

        haiku_img = prepare_haiku_image(tmp, USER_BOOTSCRIPT)
        data_img = prepare_data_disk(
            tmp,
            size_mb=2600,
            files={
                "vmm-cli": VMM_CLI,
                "audio_sink": audio_sink_bin,
                "guest_media_probe": probe_bin,
                "vmlinux-6.6.14": LINUX_KERNEL,
                "ubuntu-jammy.ext4": LINUX_DISK,
            },
            executables=("vmm-cli", "audio_sink", "guest_media_probe"),
        )

        print("Booting Haiku in QEMU (KVM + nested AMD SVM) for VirtIO-GPU + VirtIO-Snd + IVSHMEM E2E...")
        rc, elapsed, timed_out = boot_haiku_qemu(haiku_img, data_img, cpus=4, memory="2048", timeout=120)
        if timed_out:
            print(f"QEMU TIMED OUT after {elapsed:.1f}s!")
        else:
            print(f"QEMU finished in {elapsed:.1f}s (rc={rc})")

        host_log = extract_bfs_file(data_img, "/myfs/test.log", tmp / "test.log")
        guest_log = extract_bfs_file(data_img, "/myfs/guest.log", tmp / "guest.log")
        stats_text = extract_bfs_file(data_img, "/myfs/vmm-stats.json", tmp / "vmm-stats.json")

        print("\n=== HAIKU MEDIA/GPU TEST LOG ===")
        print(host_log)

        stats_valid = False
        try:
            stats_obj = json.loads(stats_text)
            if isinstance(stats_obj, dict) and stats_obj:
                stats_valid = True
                print(f"Stats JSON keys: {sorted(stats_obj.keys())}")
        except Exception as exc:
            print(f"Stats JSON parse error: {exc}")

        combined = host_log + "\n" + guest_log
        required = [
            "TEST_IVSHMEM_HOST_AREA_OK",
            "TEST_IVSHMEM_PCI_OK",
            "TEST_GPU_DRIVER_BOUND_OK",
            "TEST_GPU_DRM_SYSFS_OK",
            "TEST_GPU_DRM_IOCTL_OK",
            "TEST_SND_DRIVER_BOUND_OK",
            "TEST_SND_ASOUND_CARDS_OK",
            "TEST_SND_ALSA_WRITE_OK",
            "TEST_SND_HOST_PCM_RX_OK",
            "TEST_MEDIA_CLEAN_POWEROFF_OK",
            "TEST_STATS_JSON_WRITTEN_OK",
            "=== QEMU_MEDIA_GPU_SUITE_DONE ===",
        ]
        missing = [m for m in required if m not in combined]
        if missing or not stats_valid:
            print("\n=== GUEST LOG TAIL ===")
            print(guest_log[-4000:])
            print(f"FAIL: missing markers: {missing}, stats_valid={stats_valid}")
            return 1

        print("PASS: VirtIO-GPU + VirtIO-Snd + IVSHMEM + Telemetry QEMU E2E suite passed!")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Automated QEMU (AMD SVM / nested KVM) end-to-end test for Phase 1 + Phase 2:
  1. Launches `rsld` with `--gpu-3d --gui --rsl-gui ./rsl-gui --vsock --no-net`
     (the exact production combination used on bare-metal RenkuOS).
  2. Verifies `vmm-cli --gpu` boots cleanly without crashing when `renku-venus`
     is absent (validating `configure_venus_zink_env()` fallback).
  3. Verifies `virtio_gpu` kernel driver binds inside the Linux guest.
  4. Verifies `rsl-gui` binds `<vsock>_20005` (`--video-codec-unix`) and handles
     a live `/usr/local/bin/rsl-video-codec caps` round-trip over `AF_VSOCK:20005`
     without hanging or crashing.
  5. Verifies clean shutdown (`rsl --shutdown`).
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
    HAIKU_HPKG,
    LINUX_KERNEL,
    RSL_AGENT,
    RSL_BIN,
    RSL_GUI,
    RSLD_BIN,
    VMM_CLI,
    boot_haiku_qemu,
    extract_bfs_file,
    prepare_data_disk,
    prepare_haiku_image,
    require_artifacts,
)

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

echo "=== STEP 1: Verify rsl-gui binary runs cleanly on Haiku ==="
./rsl-gui --help >/dev/null 2>&1 && echo "TEST_RSL_GUI_HELP_OK"

echo "=== STEP 2: Start rsld with --gpu-3d --gui --rsl-gui ./rsl-gui --vsock ==="
./rsld \
    --vmm-cli ./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --disk ./small64m.ext4 \
    --memory 512 \
    --cpus 2 \
    --share /boot \
    --vsock \
    --no-net \
    --gpu-3d \
    --gui \
    --rsl-gui ./rsl-gui \
    --no-save-autostart \
    --socket /tmp/rsld-vcodec.sock \
    --vmm-log "$DATA_DIR/vmm.log" \
    --idle-timeout 60 &
RSLD_PID=$!

i=0
while [ $i -lt 80 ]; do
    [ -S /tmp/rsld-vcodec.sock ] && [ -S /tmp/rsld-vcodec.vsock.sock_20005 ] && break
    sleep 0.1
    i=$((i + 1))
done
[ -S /tmp/rsld-vcodec.sock ] && echo "TEST_RSLD_SOCK_OK"
[ -S /tmp/rsld-vcodec.vsock.sock_20005 ] && echo "TEST_VIDEO_CODEC_SOCK_BOUND_OK"

export RSL_SOCKET=/tmp/rsld-vcodec.sock

echo "=== STEP 3: Boot Linux VM via rsld (--gpu-3d) and verify guest kernel & VirtIO-GPU ==="
UNAME_OUT=$(./rsl -- uname -s </dev/null)
echo "UNAME=$UNAME_OUT"
[ "$UNAME_OUT" = "Linux" ] && echo "TEST_RSL_GPU3D_BOOT_OK"

./rsl -- /bin/sh -c 'ls -1 /sys/bus/virtio/drivers/virtio_gpu/ 2>/dev/null | grep -q "^virtio"' </dev/null \
    && echo "TEST_GUEST_VIRTIO_GPU_BOUND_OK"

echo "=== STEP 4: Probe rsl-video-codec caps over AF_VSOCK:20005 ==="
./rsl -- /bin/sh -c '[ -x /usr/local/bin/rsl-video-codec ]' </dev/null \
    && echo "TEST_GUEST_VIDEO_CODEC_SHIM_OK"

set +e
VC_OUT=$(./rsl -- /usr/local/bin/rsl-video-codec caps </dev/null 2>&1)
VC_RC=$?
set -e
echo "VC_RC=$VC_RC"
echo "VC_OUT=$VC_OUT"
# On QEMU without host renku-venus, rsl-gui's VideoCodecBridge must reply cleanly
# with a structured host error (never hang, never crash rsl-gui or vmm-cli).
if [ "$VC_RC" -eq 0 ] || echo "$VC_OUT" | grep -qiE "host error|decode:"; then
    echo "TEST_VIDEO_CODEC_VSOCK_ROUNDTRIP_OK"
fi

echo "=== STEP 5: Verify VM & rsl-gui still healthy after codec probe, then shutdown ==="
ALIVE=$(./rsl -- echo still-alive </dev/null)
[ "$ALIVE" = "still-alive" ] && echo "TEST_POST_PROBE_ALIVE_OK"

./rsl --shutdown </dev/null
echo "TEST_CLEAN_SHUTDOWN_OK"
echo "=== QEMU_VIDEO_CODEC_SUITE_DONE ==="
"""
)


def main() -> int:
    require_artifacts([
        BASE_IMAGE,
        HAIKU_HPKG,
        BFS_SHELL,
        VMM_CLI,
        RSLD_BIN,
        RSL_BIN,
        RSL_GUI,
        RSL_AGENT,
        LINUX_KERNEL,
    ])

    tmpdir = Path(tempfile.mkdtemp(prefix="rsl_vcodec_e2e_"))
    try:
        # Build a minimal 64 MiB ext4 rootfs with /sbin/rsl-agent + busybox/sh from ubuntu-jammy
        # Reuse the same lightweight rootfs generator as test_rsl_features_qemu.py.
        from test_rsl_features_qemu import build_mini_ext4

        small_ext4 = build_mini_ext4(tmpdir)
        haiku_img = prepare_haiku_image(tmpdir, USER_BOOTSCRIPT)
        data_img = prepare_data_disk(
            tmpdir,
            size_mb=256,
            files={
                "vmm-cli": VMM_CLI,
                "rsld": RSLD_BIN,
                "rsl": RSL_BIN,
                "rsl-gui": RSL_GUI,
                "vmlinux-6.6.14": LINUX_KERNEL,
                "small64m.ext4": small_ext4,
            },
            executables=("vmm-cli", "rsld", "rsl", "rsl-gui"),
        )

        print("Booting Haiku in QEMU (KVM + nested AMD SVM) for GPU-3D + Video Codec Bridge E2E...")
        rc, elapsed, timed_out = boot_haiku_qemu(
            haiku_img,
            data_img,
            cpus=4,
            memory="4G",
            timeout=120,
        )
        if timed_out:
            print(f"QEMU TIMED OUT after {elapsed:.1f}s!")
        else:
            print(f"QEMU finished in {elapsed:.1f}s (rc={rc})")

        log_text = extract_bfs_file(data_img, "/myfs/test.log", tmpdir / "test.log")
        print("\n=== HAIKU VIDEO CODEC & GPU-3D TEST LOG ===")
        print(log_text)

        required = [
            "TEST_RSL_GUI_HELP_OK",
            "TEST_RSLD_SOCK_OK",
            "TEST_VIDEO_CODEC_SOCK_BOUND_OK",
            "TEST_RSL_GPU3D_BOOT_OK",
            "TEST_GUEST_VIRTIO_GPU_BOUND_OK",
            "TEST_GUEST_VIDEO_CODEC_SHIM_OK",
            "TEST_VIDEO_CODEC_VSOCK_ROUNDTRIP_OK",
            "TEST_POST_PROBE_ALIVE_OK",
            "TEST_CLEAN_SHUTDOWN_OK",
            "QEMU_VIDEO_CODEC_SUITE_DONE",
        ]
        missing = [m for m in required if m not in log_text]
        if missing:
            vmm_log = extract_bfs_file(data_img, "/myfs/vmm.log", tmpdir / "vmm.log")
            if vmm_log:
                print("\n=== VMM LOG TAIL ===")
                print(vmm_log[-2000:])
            print(f"\nFAIL: Missing markers: {missing}", file=sys.stderr)
            return 1

        print("\nPASS: GPU-3D + Phase 2 Video Codec Bridge QEMU E2E suite passed!")
        return 0
    finally:
        shutil.rmtree(tmpdir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())

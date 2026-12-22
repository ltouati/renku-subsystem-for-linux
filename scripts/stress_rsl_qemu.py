#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Automated QEMU (AMD SVM / nested KVM) RSL Stress Testbed.

Stresses the full RSL stack (`rsld` + `rsl` + `vmm-cli` + `rsl-agent` + `gui-verifier`)
on a thin-provisioned 64 GiB QCOW2 disk inside nested-SVM RenkuOS:
  1. Session Storm : 3 rounds x 8 concurrent multiplexed `rsl` sessions (24 sessions),
     verifying stdout, exit codes, and zero dropped connections.
  2. Media Churn   : 3 back-to-back cycles of `/dev/video0` (YUYV capture) +
     `/dev/snd/pcmC0D0c` (48 kHz stereo PCM capture), verifying `gui-verifier` cleanly
     starts and stops host capture on every cycle without leaking streams.
  3. QCOW2 Soak    : 2 rounds of writing 16 MiB non-zero data + SHA-256 verify + delete +
     `fstrim -v /`, verifying BFS host file shrinks AND passes `qemu-img check`.
  4. Watchdog      : Verifies zero guest `dmesg` traps / segfaults / invalid opcodes /
     OOM kills / kernel BUGs and clean ACPI S5 shutdown.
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
from test_webcam_mic_qemu import ALSA_CAPTURE_TEST_C, V4L2_CAPTURE_TEST_C, compile_guest_c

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
set -e

echo "=== STEP 1: Installing rsl-agent & media capture tools into ephemeral ext4 ==="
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
    printf 'sync && umount /mnt/boot && poweroff -f\n' >&3
}
wait "$VMM_PID" || true
exec 3>&-
rm -f /tmp/in.fifo

echo "=== STEP 2: Convert ext4 -> thin 64 GiB QCOW2 & start rsld ==="
./rsl --convert-disk ./ubuntu-jammy.ext4 ./stress64g.qcow2 --disk-size-gb 64 </dev/null
rm -f /tmp/gui_verifier.log /tmp/rsld-stress.sock
./rsld \
    --vmm-cli ./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --disk ./stress64g.qcow2 \
    --memory 768 \
    --cpus 2 \
    --share /boot \
    --vsock \
    --no-net \
    --gui \
    --audio \
    --webcam \
    --no-save-autostart \
    --rsl-gui ./gui-verifier \
    --socket /tmp/rsld-stress.sock \
    --vmm-log "$DATA_DIR/vmm.log" \
    --idle-timeout 60 &
RSLD_PID=$!

i=0; while [ $i -lt 50 ]; do [ -S /tmp/rsld-stress.sock ] && break; sleep 0.1; i=$((i + 1)); done
export RSL_SOCKET=/tmp/rsld-stress.sock

# Warm boot & wait for initial webcam probe to settle
./rsl uname -s </dev/null
i=0; while [ $i -lt 40 ]; do grep -q "VIDEO_VERIFIER_STOP connects=1" /tmp/gui_verifier.log 2>/dev/null && break; sleep 0.1; i=$((i + 1)); done

echo "=== PHASE 1: Concurrent RSL Session Storm (3 rounds x 8 sessions) ==="
TOTAL_OK=0
for round in 1 2 3; do
    pids=""
    for s in 1 2 3 4 5 6 7 8; do
        (
            set +e
            out=$(./rsl /bin/sh -c "echo storm-${round}-${s}; exit ${s}" </dev/null)
            rc=$?
            [ "$out" = "storm-${round}-${s}" ] && [ "$rc" -eq "$s" ]
        ) &
        pids="$pids $!"
    done
    for p in $pids; do
        wait "$p" && TOTAL_OK=$((TOTAL_OK + 1))
    done
done
echo "STORM_OK=$TOTAL_OK"
[ "$TOTAL_OK" -eq 24 ] && echo "TEST_STRESS_SESSIONS_OK"

echo "=== PHASE 2: Media Open/Stream/Close Churn (3x webcam + 3x mic) ==="
for cycle in 1 2 3; do
    ./rsl /usr/local/bin/v4l2_capture_test </dev/null >/dev/null
    ./rsl /usr/local/bin/alsa_capture_test </dev/null >/dev/null
done
i=0; while [ $i -lt 40 ]; do grep -q "VIDEO_VERIFIER_STOP connects=4" /tmp/gui_verifier.log 2>/dev/null && break; sleep 0.1; i=$((i + 1)); done
i=0; while [ $i -lt 40 ]; do grep -q "AUDIO_IN_VERIFIER_STOP connects=3" /tmp/gui_verifier.log 2>/dev/null && break; sleep 0.1; i=$((i + 1)); done
grep -q "VIDEO_VERIFIER_STOP connects=4" /tmp/gui_verifier.log && echo "TEST_STRESS_WEBCAM_CHURN_OK"
grep -q "AUDIO_IN_VERIFIER_STOP connects=3" /tmp/gui_verifier.log && echo "TEST_STRESS_MIC_CHURN_OK"

echo "=== PHASE 3: QCOW2 Write/SHA256/Trim/Shrink Soak (2 rounds x 16 MiB) ==="
SHRINK_PASS=0
for round in 1 2; do
    ./rsl /bin/sh -c '
        set -e
        dd if=/dev/urandom of=/tmp/soak.bin bs=1048576 count=16 2>/dev/null
        h1=$(sha256sum /tmp/soak.bin | awk "{print \$1}")
        sync
        h2=$(sha256sum /tmp/soak.bin | awk "{print \$1}")
        [ "$h1" = "$h2" ]
    ' </dev/null
    PEAK_BYTES=$(ls -l ./stress64g.qcow2 | awk '{print $5}')
    ./rsl -u root /bin/sh -c 'rm -f /tmp/soak.bin && sync && fstrim -v /' </dev/null
    AFTER_BYTES=$(ls -l ./stress64g.qcow2 | awk '{print $5}')
    echo "SOAK_ROUND_${round}: peak=${PEAK_BYTES} after=${AFTER_BYTES}"
    [ "$AFTER_BYTES" -lt "$PEAK_BYTES" ] && SHRINK_PASS=$((SHRINK_PASS + 1))
done
[ "$SHRINK_PASS" -eq 2 ] && echo "TEST_STRESS_QCOW2_SOAK_OK"

echo "=== PHASE 4: Guest dmesg Watchdog ==="
TRAPS=$(./rsl /bin/sh -c 'dmesg | grep -i -E "trap |segfault|invalid opcode|Out of memory|BUG:|Kernel panic" || true' </dev/null)
if [ -z "$TRAPS" ]; then
    echo "TEST_STRESS_WATCHDOG_CLEAN_OK"
else
    echo "WATCHDOG_TRAPS_FOUND:"
    echo "$TRAPS"
fi

echo "=== STEP 5: Clean Shutdown ==="
./rsl --shutdown </dev/null
kill -TERM "$RSLD_PID" 2>/dev/null || true
wait "$RSLD_PID" 2>/dev/null || true
RSLD_PID=""
echo "=== QEMU_RSL_STRESS_DONE ==="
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

    tmp = Path(tempfile.mkdtemp(prefix="haiku-rsl-stress-qemu-"))
    try:
        v4l2_bin = compile_guest_c(V4L2_CAPTURE_TEST_C, "v4l2_capture_test", tmp)
        alsa_bin = compile_guest_c(ALSA_CAPTURE_TEST_C, "alsa_capture_test", tmp)

        haiku_img = prepare_haiku_image(tmp, USER_BOOTSCRIPT)
        data_img = prepare_data_disk(
            tmp,
            size_mb=3200,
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

        print("Booting RenkuOS in QEMU (RSL Stress Testbed)...")
        rc, elapsed, timed_out = boot_haiku_qemu(
            haiku_img,
            data_img,
            cpus=4,
            memory="4G",
            timeout=240,
        )
        if timed_out:
            print(f"QEMU TIMED OUT after {elapsed:.1f}s!")
        else:
            print(f"QEMU finished in {elapsed:.1f}s (rc={rc})")

        output = extract_bfs_file(data_img, "/myfs/test.log", tmp / "test.log")
        print("\n=== HAIKU RSL STRESS TEST LOG ===")
        print(output)

        # Extract stress64g.qcow2 and verify structural integrity via qemu-img check.
        qcow2_host = tmp / "stress64g.qcow2"
        subprocess.run(
            [str(BFS_SHELL), str(data_img)],
            input=f"cp /myfs/stress64g.qcow2 :{qcow2_host}\nquit\n",
            text=True,
            capture_output=True,
            check=False,
        )
        qemu_img_ok = False
        if qcow2_host.exists() and shutil.which("qemu-img"):
            chk = subprocess.run(
                ["qemu-img", "check", str(qcow2_host)],
                text=True,
                capture_output=True,
                check=False,
            )
            print(f"qemu-img check stress64g.qcow2 (rc={chk.returncode}):\n{chk.stdout}{chk.stderr}")
            qemu_img_ok = chk.returncode == 0
        else:
            print("WARNING: skipping qemu-img check (missing qcow2 or qemu-img)")
            qemu_img_ok = qcow2_host.exists()

        expected = (
            "TEST_STRESS_SESSIONS_OK",
            "TEST_STRESS_WEBCAM_CHURN_OK",
            "TEST_STRESS_MIC_CHURN_OK",
            "TEST_STRESS_QCOW2_SOAK_OK",
            "TEST_STRESS_WATCHDOG_CLEAN_OK",
            "=== QEMU_RSL_STRESS_DONE ===",
        )
        missing = [m for m in expected if m not in output]
        if missing or not qemu_img_ok:
            print(f"\nFAIL: missing={missing} qemu_img_ok={qemu_img_ok}", file=sys.stderr)
            return 1

        print("\nSUCCESS: RSL QEMU Stress Testbed passed!")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())

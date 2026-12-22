#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Automated QEMU (AMD SVM / nested KVM) end-to-end test for RSL daemon & CLI features:
  1. Multi-distro import & listing (`rsl --import`, `rsl --list`).
  2. VM lifecycle (`--status`, `--pause`, `--resume`, `--restart`, `--shutdown`).
  3. Runtime feature toggles (`--features`, `--enable`, `--disable`).
  4. Interop security boundary (`renku-run` blocked by default; allowed with `--allow-host-exec`)
     and bidirectional clipboard (`wl-copy` / `wl-paste`).
  5. Local TLS CA generation/trust (`--trust-ca`) and route listing (`--routes`).
  6. QCOW2 disk snapshots (`--snapshot`, `--snapshots`, `--restore`, `--delete-snapshot`)
     and live thin-disk compaction (`--compact`).
  7. RenkuOS Deskbar shortcuts (`--shortcut`, `--list-shortcuts`, `--remove-shortcut`).
"""

from __future__ import annotations

import os
import re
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

echo "=== STEP 1: Import 64 MiB ext4 into DistroRegistry as 'testvm' (64 GiB thin QCOW2) ==="
./rsl --import testvm ./small64m.ext4 --disk-size-gb 64 --memory 512 --cpus 2
./rsl --set-default testvm
LIST_OUT=$(./rsl --list)
echo "$LIST_OUT"
echo "$LIST_OUT" | grep -q "testvm" && echo "TEST_DISTRO_IMPORT_LIST_OK"

echo "=== STEP 2: Start rsld (default security: NO --allow-host-exec) ==="
./rsld \
    --vmm-cli ./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --cpus 2 \
    --share /boot \
    --vsock \
    --no-net \
    --no-save-autostart \
    --socket /tmp/rsld-feat.sock \
    --vmm-log "$DATA_DIR/vmm.log" \
    --idle-timeout 60 &
RSLD_PID=$!

i=0; while [ $i -lt 50 ]; do [ -S /tmp/rsld-feat.sock ] && break; sleep 0.1; i=$((i + 1)); done
export RSL_SOCKET=/tmp/rsld-feat.sock

UNAME_OUT=$(./rsl uname -s </dev/null)
echo "UNAME=$UNAME_OUT"
[ "$UNAME_OUT" = "Linux" ] && echo "TEST_RSL_BOOT_OK"

echo "=== STEP 3: Lifecycle (--status, --pause, --resume, --restart) ==="
./rsl --status </dev/null | grep -qi "running" && echo "TEST_STATUS_RUNNING_OK"
./rsl --pause </dev/null
./rsl --status </dev/null | grep -qi "paused" && echo "TEST_PAUSE_OK"
./rsl --resume </dev/null
RESUMED=$(./rsl echo resumed-ok </dev/null)
[ "$RESUMED" = "resumed-ok" ] && echo "TEST_RESUME_OK"

./rsl --restart </dev/null
RESTARTED=$(./rsl echo restarted-ok </dev/null)
[ "$RESTARTED" = "restarted-ok" ] && echo "TEST_RESTART_OK"

echo "=== STEP 4: Feature toggles (--features, --enable, --disable) ==="
./rsl --features </dev/null
./rsl --enable docker </dev/null
./rsl --features </dev/null | grep -i "docker" | grep -qiE "enabled|on|true" && echo "TEST_FEATURE_ENABLE_OK"
./rsl --disable docker </dev/null
./rsl --features </dev/null | grep -i "docker" | grep -qiE "disabled|off|false" && echo "TEST_FEATURE_DISABLE_OK"

echo "=== STEP 5: Interop default-deny (renku-run) & Clipboard (wl-copy/wl-paste) ==="
set +e
./rsl /usr/local/bin/renku-run /bin/echo SHOULD_NOT_RUN </dev/null >/tmp/rr_deny.out 2>&1
RR_RC=$?
set -e
echo "RENKU_RUN_DEFAULT_RC=$RR_RC OUT=$(cat /tmp/rr_deny.out)"
[ "$RR_RC" -ne 0 ] && echo "TEST_RENKU_RUN_BLOCKED_OK"

printf 'clip-e2e-payload' | ./rsl /usr/local/bin/wl-copy
CLIP_OUT=$(./rsl /usr/local/bin/wl-paste </dev/null)
echo "CLIP_OUT=$CLIP_OUT"
[ "$CLIP_OUT" = "clip-e2e-payload" ] && echo "TEST_CLIPBOARD_ROUNDTRIP_OK"

echo "=== STEP 6: Routes & Local TLS CA (--routes, --trust-ca) ==="
./rsl --trust-ca </dev/null | grep -qi "CA certificate" && echo "TEST_TRUST_CA_OK"
./rsl --routes </dev/null && echo "TEST_ROUTES_CMD_OK"

echo "=== STEP 7: Snapshots (--snapshot, --snapshots, --restore, --delete-snapshot) & --compact ==="
./rsl -u root /bin/sh -c 'echo snap-v1 > /etc/snap-marker && sync' </dev/null
./rsl --snapshot snap1 </dev/null
./rsl --snapshots </dev/null | grep -q "snap1" && echo "TEST_SNAPSHOT_CREATE_LIST_OK"

# Boot again, mutate file, write/delete 8 MiB to test --compact
./rsl -u root /bin/sh -c 'echo snap-v2 > /etc/snap-marker && dd if=/dev/urandom of=/tmp_compact.bin bs=1M count=8 status=none && rm -f /tmp_compact.bin && sync' </dev/null
MUTATED=$(./rsl cat /etc/snap-marker </dev/null)
[ "$MUTATED" = "snap-v2" ]
./rsl --compact </dev/null && echo "TEST_COMPACT_OK"

# Restore snap1 and verify marker reverted to snap-v1
./rsl --restore snap1 </dev/null
RESTORED=$(./rsl cat /etc/snap-marker </dev/null)
echo "RESTORED_MARKER=$RESTORED"
[ "$RESTORED" = "snap-v1" ] && echo "TEST_SNAPSHOT_RESTORE_OK"

./rsl --delete-snapshot snap1 </dev/null
if ! ./rsl --snapshots </dev/null | grep -q "snap1"; then
    echo "TEST_SNAPSHOT_DELETE_OK"
fi

echo "=== STEP 8: Deskbar shortcuts (--shortcut, --list-shortcuts, --remove-shortcut) ==="
mkdir -p /tmp/test-deskbar
./rsl --shortcut "Test App" --deskbar-dir /tmp/test-deskbar echo hello-shortcut </dev/null
./rsl --list-shortcuts --deskbar-dir /tmp/test-deskbar </dev/null | grep -q "Test App" && echo "TEST_SHORTCUT_CREATE_LIST_OK"
./rsl --remove-shortcut "Test App" --deskbar-dir /tmp/test-deskbar </dev/null
if ! ./rsl --list-shortcuts --deskbar-dir /tmp/test-deskbar </dev/null | grep -q "Test App"; then
    echo "TEST_SHORTCUT_REMOVE_OK"
fi

echo "=== STEP 9: Restart rsld with --allow-host-exec and verify renku-run succeeds ==="
./rsl --shutdown </dev/null
kill -TERM "$RSLD_PID" 2>/dev/null || true
wait "$RSLD_PID" 2>/dev/null || true
RSLD_PID=""

./rsld \
    --vmm-cli ./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --cpus 2 \
    --share /boot \
    --vsock \
    --no-net \
    --allow-host-exec \
    --no-save-autostart \
    --socket /tmp/rsld-exec.sock \
    --vmm-log "$DATA_DIR/vmm-exec.log" \
    --idle-timeout 60 &
RSLD_PID=$!

i=0; while [ $i -lt 50 ]; do [ -S /tmp/rsld-exec.sock ] && break; sleep 0.1; i=$((i + 1)); done
export RSL_SOCKET=/tmp/rsld-exec.sock

HOST_EXEC_OUT=$(./rsl /usr/local/bin/renku-run /bin/echo HOST_EXEC_ALLOWED_OK </dev/null)
echo "HOST_EXEC_OUT=$HOST_EXEC_OUT"
echo "$HOST_EXEC_OUT" | grep -q "HOST_EXEC_ALLOWED_OK" && echo "TEST_RENKU_RUN_ALLOWED_OK"

./rsl --shutdown </dev/null
kill -TERM "$RSLD_PID" 2>/dev/null || true
wait "$RSLD_PID" 2>/dev/null || true
RSLD_PID=""

echo "=== QEMU_RSL_FEATURES_SUITE_DONE ==="
"""
)


def find_shared_libs(binary: str) -> list[tuple[str, str]]:
    out = subprocess.check_output(["ldd", binary], text=True)
    libs: list[tuple[str, str]] = []
    for line in out.splitlines():
        line = line.strip()
        if not line or "linux-vdso" in line:
            continue
        m = re.search(r"=>\s+(\S+)\s+\(", line)
        if m:
            p = m.group(1)
            libs.append((p.lstrip("/"), os.path.realpath(p)))
        else:
            m2 = re.match(r"(/\S+)\s+\(", line)
            if m2:
                p = m2.group(1)
                libs.append((p.lstrip("/"), os.path.realpath(p)))
    return libs


def build_mini_ext4(tmp_dir: Path) -> Path:
    busybox = shutil.which("busybox")
    if not busybox:
        raise RuntimeError("busybox required on host")
    root = tmp_dir / "mini-root"
    for d in [
        "bin",
        "sbin",
        "usr/bin",
        "usr/sbin",
        "usr/local/bin",
        "etc",
        "proc",
        "sys",
        "dev",
        "tmp",
        "run/user/0",
        "mnt/boot",
        "lib",
        "lib64",
    ]:
        (root / d).mkdir(parents=True, exist_ok=True)
    shutil.copy2(busybox, root / "bin/busybox")
    (root / "bin/busybox").chmod(0o755)
    for app in [
        "sh",
        "ash",
        "mount",
        "umount",
        "ip",
        "df",
        "dd",
        "rm",
        "sync",
        "fstrim",
        "uname",
        "ls",
        "cat",
        "mkdir",
        "chmod",
        "awk",
        "grep",
        "echo",
        "printf",
        "stat",
        "sleep",
        "poweroff",
        "env",
        "true",
        "false",
        "id",
    ]:
        link = root / "bin" / app
        if not link.exists():
            link.symlink_to("busybox")
    (root / "etc/passwd").write_text("root:x:0:0:root:/:/bin/sh\n")
    (root / "etc/group").write_text("root:x:0:\n")
    shutil.copy2(RSL_AGENT, root / "sbin/rsl-agent")
    (root / "sbin/rsl-agent").chmod(0o755)
    resize2fs = shutil.which("resize2fs") or "/usr/sbin/resize2fs"
    shutil.copy2(resize2fs, root / "sbin/resize2fs")
    (root / "sbin/resize2fs").chmod(0o755)
    for dest_rel, real_path in find_shared_libs(resize2fs):
        dst = root / dest_rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        if not dst.exists():
            shutil.copy2(real_path, dst)

    small_ext4 = tmp_dir / "small64m.ext4"
    subprocess.run(["truncate", "-s", "64M", str(small_ext4)], check=True)
    subprocess.run(
        ["/usr/sbin/mke2fs", "-t", "ext4", "-F", "-q", "-d", str(root), str(small_ext4)],
        check=True,
    )
    return small_ext4


def main() -> int:
    if not require_artifacts(
        (BASE_IMAGE, HAIKU_HPKG, BFS_SHELL, VMM_CLI, RSLD_BIN, RSL_BIN, RSL_AGENT, LINUX_KERNEL)
    ):
        return 1

    tmp = Path(tempfile.mkdtemp(prefix="haiku-rsl-features-qemu-"))
    try:
        small_ext4 = build_mini_ext4(tmp)
        haiku_img = prepare_haiku_image(tmp, USER_BOOTSCRIPT)
        data_img = prepare_data_disk(
            tmp,
            size_mb=512,
            files={
                "vmm-cli": VMM_CLI,
                "rsld": RSLD_BIN,
                "rsl": RSL_BIN,
                "rsl-agent": RSL_AGENT,
                "vmlinux-6.6.14": LINUX_KERNEL,
                "small64m.ext4": small_ext4,
            },
            executables=("vmm-cli", "rsld", "rsl", "rsl-agent"),
        )

        print("Booting Haiku in QEMU (KVM + nested AMD SVM) for RSL Features E2E...")
        rc, elapsed, timed_out = boot_haiku_qemu(haiku_img, data_img, cpus=4, memory="4G", timeout=180)
        if timed_out:
            print(f"QEMU TIMED OUT after {elapsed:.1f}s!")
        else:
            print(f"QEMU finished in {elapsed:.1f}s (rc={rc})")

        host_log = extract_bfs_file(data_img, "/myfs/test.log", tmp / "test.log")
        print("\n=== HAIKU RSL FEATURES TEST LOG ===")
        print(host_log)

        required = [
            "TEST_DISTRO_IMPORT_LIST_OK",
            "TEST_RSL_BOOT_OK",
            "TEST_STATUS_RUNNING_OK",
            "TEST_PAUSE_OK",
            "TEST_RESUME_OK",
            "TEST_RESTART_OK",
            "TEST_FEATURE_ENABLE_OK",
            "TEST_FEATURE_DISABLE_OK",
            "TEST_RENKU_RUN_BLOCKED_OK",
            "TEST_CLIPBOARD_ROUNDTRIP_OK",
            "TEST_TRUST_CA_OK",
            "TEST_ROUTES_CMD_OK",
            "TEST_SNAPSHOT_CREATE_LIST_OK",
            "TEST_COMPACT_OK",
            "TEST_SNAPSHOT_RESTORE_OK",
            "TEST_SNAPSHOT_DELETE_OK",
            "TEST_SHORTCUT_CREATE_LIST_OK",
            "TEST_SHORTCUT_REMOVE_OK",
            "TEST_RENKU_RUN_ALLOWED_OK",
            "=== QEMU_RSL_FEATURES_SUITE_DONE ===",
        ]
        missing = [m for m in required if m not in host_log]
        if missing:
            for lname in ("vmm.log", "vmm-exec.log"):
                vlog = extract_bfs_file(data_img, f"/myfs/{lname}", tmp / lname)
                if not vlog.startswith("<missing"):
                    print(f"\n=== {lname} TAIL ===")
                    print(vlog[-3000:])
            print(f"FAIL: missing markers: {missing}")
            return 1

        print("PASS: All RSL Features QEMU (AMD SVM) E2E tests passed!")
        return 0
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())

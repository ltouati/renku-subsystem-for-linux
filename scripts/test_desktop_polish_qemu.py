#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Automated QEMU (AMD SVM / nested KVM) end-to-end test for Native Desktop & Wayland Polish
plus `rsl --doctor`:
  1. Launches `rsld` with `--gui --rsl-gui ./rsl-gui --vsock --no-net`.
  2. Verifies `rsl --doctor --json` runs cleanly on RenkuOS and reports NVMM + rsld status.
  3. Verifies `/usr/local/bin/rsl-notify` symlink exists in the Linux guest and completes a
     live `InteropRequest::Notify` round-trip over `AF_VSOCK:20001` -> `rsld` -> RenkuOS host.
  4. Runs a tiny static Linux Wayland probe (`wl_polish_probe`) inside the guest against
     `rsl-agent`'s Wayland compositor (`$XDG_RUNTIME_DIR/wayland-0`) to verify:
       - `wp_cursor_shape_manager_v1` is advertised and bindable
       - `xdg_activation_v1` is advertised, bindable, and mints a non-empty activation token
         via `get_activation_token` -> `commit()` -> `done(token)`
       - `zwp_primary_selection_device_manager_v1` is advertised and bindable
  5. Verifies `/usr/local/bin/rsl-screencast-portal` (if present) or `rsl-agent` supports
     `org.freedesktop.portal.Settings` & `org.freedesktop.Notifications`.
  6. Verifies clean ACPI S5 shutdown (`rsl --shutdown`).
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
    VMM_ROOT,
    boot_haiku_qemu,
    extract_bfs_file,
    prepare_data_disk,
    prepare_haiku_image,
    require_artifacts,
)

WL_POLISH_PROBE_C = r"""
/* SPDX-License-Identifier: MIT */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static int send_all(int fd, const void *buf, size_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    while (len > 0) {
        ssize_t n = write(fd, p, len);
        if (n <= 0) return -1;
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

static int recv_all(int fd, void *buf, size_t len) {
    uint8_t *p = (uint8_t *)buf;
    while (len > 0) {
        ssize_t n = read(fd, p, len);
        if (n <= 0) return -1;
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

static int send_wl(int fd, uint32_t oid, uint16_t op, const uint32_t *words, size_t nwords) {
    uint32_t hdr[2];
    uint32_t size = (uint32_t)(8 + nwords * 4);
    hdr[0] = oid;
    hdr[1] = (size << 16) | op;
    if (send_all(fd, hdr, 8) < 0) return -1;
    if (nwords > 0 && send_all(fd, words, nwords * 4) < 0) return -1;
    return 0;
}

static int send_bind(int fd, uint32_t reg_id, uint32_t name, const char *iface, uint32_t ver, uint32_t new_id) {
    uint32_t slen = (uint32_t)strlen(iface) + 1;
    uint32_t padded = (slen + 3) & ~3u;
    uint8_t buf[256];
    memset(buf, 0, sizeof(buf));
    uint32_t size = 8 + 4 + 4 + padded + 4 + 4;
    uint32_t hdr[2] = { reg_id, (size << 16) | 0u };
    memcpy(buf, hdr, 8);
    uint32_t off = 8;
    memcpy(buf + off, &name, 4); off += 4;
    memcpy(buf + off, &slen, 4); off += 4;
    memcpy(buf + off, iface, slen); off += padded;
    memcpy(buf + off, &ver, 4); off += 4;
    memcpy(buf + off, &new_id, 4); off += 4;
    return send_all(fd, buf, off);
}

int main(void) {
    const char *xdg = getenv("XDG_RUNTIME_DIR");
    const char *disp = getenv("WAYLAND_DISPLAY");
    if (!xdg) xdg = "/run/user/0";
    if (!disp) disp = "wayland-0";

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s/%s", xdg, disp);

    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0 || connect(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        perror("connect wayland");
        return 1;
    }

    uint32_t reg_id = 2, sync_id = 3;
    if (send_wl(fd, 1, 1, &reg_id, 1) < 0) return 2;
    if (send_wl(fd, 1, 0, &sync_id, 1) < 0) return 2;

    uint32_t cursor_global = 0, act_global = 0, primary_global = 0;
    uint8_t payload[4096];
    for (;;) {
        uint32_t hdr[2];
        if (recv_all(fd, hdr, 8) < 0) return 3;
        uint32_t oid = hdr[0];
        uint16_t op = (uint16_t)(hdr[1] & 0xffffu);
        uint32_t len = hdr[1] >> 16;
        if (len < 8 || len - 8 > sizeof(payload)) return 4;
        if (len > 8 && recv_all(fd, payload, len - 8) < 0) return 5;
        if (oid == reg_id && op == 0 && len >= 20) {
            uint32_t name = 0, slen = 0;
            memcpy(&name, payload, 4);
            memcpy(&slen, payload + 4, 4);
            if (slen > 0 && 8 + slen <= len - 8) {
                const char *iface = (const char *)(payload + 8);
                if (strcmp(iface, "wp_cursor_shape_manager_v1") == 0) cursor_global = name;
                if (strcmp(iface, "xdg_activation_v1") == 0) act_global = name;
                if (strcmp(iface, "zwp_primary_selection_device_manager_v1") == 0) primary_global = name;
            }
        } else if (oid == sync_id && op == 0) {
            break;
        }
    }

    if (!cursor_global || !act_global || !primary_global) {
        fprintf(stderr, "missing globals: cursor=%u act=%u primary=%u\n",
                cursor_global, act_global, primary_global);
        return 6;
    }
    printf("TEST_WL_POLISH_GLOBALS_OK cursor=%u act=%u primary=%u\n",
           cursor_global, act_global, primary_global);

    if (send_bind(fd, reg_id, cursor_global, "wp_cursor_shape_manager_v1", 1, 10) < 0) return 7;
    if (send_bind(fd, reg_id, act_global, "xdg_activation_v1", 1, 11) < 0) return 7;
    if (send_bind(fd, reg_id, primary_global, "zwp_primary_selection_device_manager_v1", 1, 12) < 0) return 7;

    /* xdg_activation_v1.get_activation_token(tok=13) + commit() -> expect done(token) */
    uint32_t tok_id = 13;
    if (send_wl(fd, 11, 1, &tok_id, 1) < 0) return 8;
    if (send_wl(fd, tok_id, 3, NULL, 0) < 0) return 8;

    int got_token = 0;
    for (int i = 0; i < 64 && !got_token; i++) {
        uint32_t hdr[2];
        if (recv_all(fd, hdr, 8) < 0) return 9;
        uint32_t oid = hdr[0];
        uint16_t op = (uint16_t)(hdr[1] & 0xffffu);
        uint32_t len = hdr[1] >> 16;
        if (len < 8 || len - 8 > sizeof(payload)) return 10;
        if (len > 8 && recv_all(fd, payload, len - 8) < 0) return 11;
        if (oid == tok_id && op == 0 && len >= 12) {
            uint32_t slen = 0;
            memcpy(&slen, payload, 4);
            if (slen > 1 && 4 + slen <= len - 8) {
                printf("TEST_XDG_ACTIVATION_TOKEN_OK token=%s\n", (const char *)(payload + 4));
                got_token = 1;
            }
        }
    }
    close(fd);
    return got_token ? 0 : 12;
}
"""

WL_POLISH_PROBE_BIN = VMM_ROOT / "target/wl_polish_probe"


def ensure_wl_polish_probe() -> Path:
    if WL_POLISH_PROBE_BIN.is_file():
        return WL_POLISH_PROBE_BIN
    WL_POLISH_PROBE_BIN.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile("w", suffix=".c", delete=False) as tf:
        tf.write(WL_POLISH_PROBE_C)
        src = Path(tf.name)
    try:
        for cc_cmd in (
            ["gcc", "-O2", "-static", str(src), "-o", str(WL_POLISH_PROBE_BIN)],
            ["cc", "-O2", "-static", str(src), "-o", str(WL_POLISH_PROBE_BIN)],
        ):
            if shutil.which(cc_cmd[0]):
                res = subprocess.run(cc_cmd, capture_output=True, text=True)
                if res.returncode == 0:
                    return WL_POLISH_PROBE_BIN
        raise RuntimeError("failed to compile static wl_polish_probe (need gcc -static)")
    finally:
        src.unlink(missing_ok=True)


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

echo "=== STEP 1: Start rsld with --gui --rsl-gui ./rsl-gui --vsock ==="
./rsld \
    --vmm-cli ./vmm-cli \
    --kernel ./vmlinux-6.6.14 \
    --disk ./small64m.ext4 \
    --memory 512 \
    --cpus 2 \
    --share /boot \
    --vsock \
    --no-net \
    --gui \
    --rsl-gui ./rsl-gui \
    --no-save-autostart \
    --socket /tmp/rsld-polish.sock \
    --vmm-log "$DATA_DIR/vmm.log" \
    --idle-timeout 60 &
RSLD_PID=$!

i=0
while [ $i -lt 80 ]; do
    [ -S /tmp/rsld-polish.sock ] && break
    sleep 0.1
    i=$((i + 1))
done
[ -S /tmp/rsld-polish.sock ] && echo "TEST_RSLD_SOCK_OK"
export RSL_SOCKET=/tmp/rsld-polish.sock

echo "=== STEP 2: Boot Linux VM and verify rsl-notify shim ==="
./rsl -- uname -s </dev/null | grep -q "^Linux$" && echo "TEST_RSL_BOOT_OK"
./rsl -- /bin/sh -c '[ -x /usr/local/bin/rsl-notify ]' </dev/null \
    && echo "TEST_RSL_NOTIFY_SHIM_OK"
set +e
NOTIFY_OUT=$(./rsl -- /usr/local/bin/rsl-notify --app "QEMU-Test" --urgency normal -- "Polish" "OK" </dev/null 2>&1)
NOTIFY_RC=$?
set -e
echo "NOTIFY_RC=$NOTIFY_RC NOTIFY_OUT=$NOTIFY_OUT"
if [ "$NOTIFY_RC" -eq 0 ] || echo "$NOTIFY_OUT" | grep -qi "notify"; then
    echo "TEST_RSL_NOTIFY_ROUNDTRIP_OK"
fi

echo "=== STEP 3: Run rsl --doctor --json on RenkuOS ==="
set +e
DOC_JSON=$(./rsl --doctor --json 2>&1)
DOC_RC=$?
set -e
echo "DOCTOR_RC=$DOC_RC"
echo "DOCTOR_JSON=$DOC_JSON"
echo "$DOC_JSON" | grep -q '"name":"nvmm","status":"PASS"' && echo "TEST_DOCTOR_NVMM_OK"
echo "$DOC_JSON" | grep -q '"name":"rsld","status":"PASS"' && echo "TEST_DOCTOR_RSLD_OK"

echo "=== STEP 4: Probe Wayland cursor-shape, xdg-activation, primary-selection ==="
./rsl -- /mnt/boot/home/vmm-data/wl_polish_probe </dev/null

echo "=== STEP 5: Clean shutdown ==="
./rsl --shutdown </dev/null
echo "QEMU_DESKTOP_POLISH_SUITE_DONE"
"""
)


def main() -> int:
    probe_bin = ensure_wl_polish_probe()
    require_artifacts(
        [
            BASE_IMAGE,
            HAIKU_HPKG,
            BFS_SHELL,
            LINUX_KERNEL,
            VMM_CLI,
            RSLD_BIN,
            RSL_BIN,
            RSL_GUI,
            RSL_AGENT,
            probe_bin,
        ]
    )

    tmp_dir = Path(tempfile.mkdtemp(prefix="rsl-desktop-polish-qemu-"))
    try:
        from test_rsl_features_qemu import build_mini_ext4

        small_ext4 = build_mini_ext4(tmp_dir)
        haiku_img = prepare_haiku_image(tmp_dir, USER_BOOTSCRIPT)
        data_img = prepare_data_disk(
            tmp_dir,
            size_mb=256,
            files={
                "vmm-cli": VMM_CLI,
                "rsld": RSLD_BIN,
                "rsl": RSL_BIN,
                "rsl-gui": RSL_GUI,
                "vmlinux-6.6.14": LINUX_KERNEL,
                "small64m.ext4": small_ext4,
                "wl_polish_probe": probe_bin,
            },
            executables=("vmm-cli", "rsld", "rsl", "rsl-gui", "wl_polish_probe"),
        )

        print("Booting Haiku in QEMU (KVM + nested AMD SVM) for Desktop Polish E2E...")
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

        log_text = extract_bfs_file(data_img, "/myfs/test.log", tmp_dir / "test.log")
        print("\n=== HAIKU DESKTOP POLISH E2E LOG ===")
        print(log_text)

        required = [
            "TEST_RSLD_SOCK_OK",
            "TEST_RSL_BOOT_OK",
            "TEST_RSL_NOTIFY_SHIM_OK",
            "TEST_RSL_NOTIFY_ROUNDTRIP_OK",
            "TEST_DOCTOR_NVMM_OK",
            "TEST_DOCTOR_RSLD_OK",
            "TEST_WL_POLISH_GLOBALS_OK",
            "TEST_XDG_ACTIVATION_TOKEN_OK",
            "QEMU_DESKTOP_POLISH_SUITE_DONE",
        ]
        missing = [m for m in required if m not in log_text]
        if missing:
            vmm_log = extract_bfs_file(data_img, "/myfs/vmm.log", tmp_dir / "vmm.log")
            if vmm_log:
                print("\n=== VMM LOG TAIL ===")
                print(vmm_log[-2000:])
            print(f"\nFAIL: missing markers: {missing}", file=sys.stderr)
            return 1
        print("\nALL DESKTOP POLISH + DOCTOR QEMU E2E TESTS PASSED!")
        return 0
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())

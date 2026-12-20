#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Master runner for all RenkuOS nested-SVM QEMU E2E functional test suites."""

from __future__ import annotations

import argparse
import subprocess
import sys
import time
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent

SUITES: list[tuple[str, str]] = [
    ("smp", "test_smp_qemu.py"),
    ("avx", "test_avx_qemu.py"),
    ("9p", "test_9p_qemu.py"),
    ("net", "test_net_qemu.py"),
    ("cloud_init", "test_cloud_init_qemu.py"),
    ("modern_virtio", "test_modern_virtio_qemu.py"),
    ("phase4c", "test_phase4c_qemu.py"),
    ("rsl", "test_rsl_qemu.py"),
    ("qcow2_provision", "test_qcow2_provision_qemu.py"),
    ("gui", "test_gui_qemu.py"),
    ("media_gpu", "test_media_gpu_qemu.py"),
    ("video_codec", "test_video_codec_qemu.py"),
    ("webcam", "test_webcam_qemu.py"),
    ("rsl_features", "test_rsl_features_qemu.py"),
]


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Run all RenkuOS nested-SVM QEMU E2E functional test suites."
    )
    parser.add_argument(
        "--filter",
        default="",
        help="Only run suites whose short name or filename contains this substring",
    )
    parser.add_argument(
        "--fail-fast",
        action="store_true",
        help="Stop immediately on the first failing suite",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="List available suites and exit",
    )
    args = parser.parse_args()

    selected = [
        (name, fname)
        for name, fname in SUITES
        if not args.filter or args.filter in name or args.filter in fname
    ]
    if args.list:
        for name, fname in selected:
            exists = (SCRIPTS_DIR / fname).exists()
            print(f"  {name:<18} {fname} {'(ok)' if exists else '(missing)'}")
        return 0

    if not selected:
        print(f"No suites matched --filter={args.filter!r}", file=sys.stderr)
        return 2

    results: list[tuple[str, bool, float, int]] = []
    total_t0 = time.monotonic()

    for name, fname in selected:
        script = SCRIPTS_DIR / fname
        if not script.exists():
            print(f"[SKIP] {name}: {script} not found")
            results.append((name, False, 0.0, 127))
            if args.fail_fast:
                break
            continue

        print(f"\n==================== [{name}] {fname} ====================", flush=True)
        t0 = time.monotonic()
        res = subprocess.run([sys.executable, str(script)], check=False)
        dt = time.monotonic() - t0
        ok = res.returncode == 0
        results.append((name, ok, dt, res.returncode))
        print(f"==> [{name}] {'PASS' if ok else 'FAIL'} in {dt:.1f}s (rc={res.returncode})", flush=True)
        if not ok and args.fail_fast:
            break

    total_dt = time.monotonic() - total_t0
    print("\n==================== QEMU E2E SUMMARY ====================")
    passed = 0
    for name, ok, dt, rc in results:
        status = "PASS" if ok else f"FAIL(rc={rc})"
        print(f"  {name:<18} {status:<14} {dt:6.1f}s")
        if ok:
            passed += 1
    print(f"Total: {passed}/{len(results)} passed in {total_dt:.1f}s")
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    sys.exit(main())

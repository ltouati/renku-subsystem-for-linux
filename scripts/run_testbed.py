#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Local & CI testbed runner for RSL QEMU nested-SVM E2E suites.

Usage examples:
  python3 scripts/run_testbed.py --list
  python3 scripts/run_testbed.py                        # Run all discovered suites
  python3 scripts/run_testbed.py webcam_mic rsl smp     # Run matching suites
  python3 scripts/run_testbed.py --fail-fast --junit target/testbed.xml
"""

from __future__ import annotations

import argparse
import dataclasses
import os
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent

# Preferred execution order: fast/core suites first, then media, network, and provisioning.
PREFERRED_ORDER = [
    "rsl",
    "smp",
    "modern_virtio",
    "9p",
    "phase4c",
    "gui",
    "desktop_polish",
    "webcam_mic",
    "webcam",
    "media_gpu",
    "video_codec",
    "rsl_features",
    "net",
    "avx",
    "cloud_init",
    "qcow2_provision",
]


@dataclasses.dataclass
class SuiteResult:
    name: str
    script: Path
    passed: bool
    returncode: int
    elapsed_sec: float
    timed_out: bool
    output_tail: str


def suite_name_from_path(path: Path) -> str:
    stem = path.stem
    if stem.startswith("test_"):
        stem = stem[len("test_") :]
    if stem.endswith("_qemu"):
        stem = stem[: -len("_qemu")]
    return stem


def discover_suites(
    scripts_dir: Path = SCRIPTS_DIR, include_stress: bool = False
) -> list[tuple[str, Path]]:
    found = {
        suite_name_from_path(p): p for p in sorted(scripts_dir.glob("test_*_qemu.py"))
    }
    ordered: list[tuple[str, Path]] = []
    for name in PREFERRED_ORDER:
        if name in found:
            ordered.append((name, found.pop(name)))
    for name in sorted(found):
        ordered.append((name, found[name]))
    if include_stress:
        for p in sorted(scripts_dir.glob("stress_*_qemu.py")):
            ordered.append((p.stem[: -len("_qemu")], p))
    return ordered


def select_suites(
    all_suites: list[tuple[str, Path]], selectors: list[str]
) -> list[tuple[str, Path]]:
    if not selectors:
        return all_suites
    selected: list[tuple[str, Path]] = []
    seen: set[str] = set()
    for sel in selectors:
        norm = sel.strip().lower()
        if not norm:
            continue
        exact = [(name, path) for name, path in all_suites if norm == name.lower()]
        matches = exact or [
            (name, path)
            for name, path in all_suites
            if norm in name.lower() or norm in path.name.lower()
        ]
        if not matches:
            raise ValueError(f"No QEMU E2E suite matches selector '{sel}'")
        for name, path in matches:
            if name not in seen:
                seen.add(name)
                selected.append((name, path))
    return selected


def run_suite(
    name: str,
    script: Path,
    timeout_sec: int,
    verbose: bool,
    extra_env: dict[str, str] | None = None,
) -> SuiteResult:
    print(f"\n=== [{name}] Running {script.name} (timeout={timeout_sec}s) ===", flush=True)
    t0 = time.monotonic()
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    try:
        proc = subprocess.run(
            [sys.executable, str(script)],
            cwd=str(REPO_ROOT),
            env=env,
            stdout=None if verbose else subprocess.PIPE,
            stderr=subprocess.STDOUT if not verbose else None,
            text=True,
            timeout=timeout_sec,
            check=False,
        )
        elapsed = time.monotonic() - t0
        out = proc.stdout or ""
        tail = "\n".join(out.splitlines()[-40:])
        passed = proc.returncode == 0
        status = "PASS" if passed else f"FAIL (rc={proc.returncode})"
        print(f"=== [{name}] {status} in {elapsed:.1f}s ===", flush=True)
        if not passed and not verbose and tail:
            print(tail, flush=True)
        return SuiteResult(
            name=name,
            script=script,
            passed=passed,
            returncode=proc.returncode,
            elapsed_sec=elapsed,
            timed_out=False,
            output_tail=tail,
        )
    except subprocess.TimeoutExpired as exc:
        elapsed = time.monotonic() - t0
        raw = exc.output or ""
        if isinstance(raw, bytes):
            raw = raw.decode(errors="replace")
        tail = "\n".join(raw.splitlines()[-40:])
        print(f"=== [{name}] TIMEOUT after {elapsed:.1f}s ===", flush=True)
        if tail:
            print(tail, flush=True)
        return SuiteResult(
            name=name,
            script=script,
            passed=False,
            returncode=124,
            elapsed_sec=elapsed,
            timed_out=True,
            output_tail=tail,
        )


def write_junit_xml(results: list[SuiteResult], out_path: Path) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    failures = sum(1 for r in results if not r.passed)
    total_time = sum(r.elapsed_sec for r in results)
    suite = ET.Element(
        "testsuite",
        attrib={
            "name": "rsl-qemu-e2e",
            "tests": str(len(results)),
            "failures": str(failures),
            "time": f"{total_time:.2f}",
        },
    )
    for r in results:
        tc = ET.SubElement(
            suite,
            "testcase",
            attrib={
                "classname": "rsl.qemu_e2e",
                "name": r.name,
                "time": f"{r.elapsed_sec:.2f}",
            },
        )
        if not r.passed:
            msg = "Timed out" if r.timed_out else f"Exited with code {r.returncode}"
            fail = ET.SubElement(tc, "failure", attrib={"message": msg})
            fail.text = r.output_tail
    ET.ElementTree(suite).write(out_path, encoding="utf-8", xml_declaration=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run RSL QEMU nested-SVM E2E suites.")
    parser.add_argument(
        "suites",
        nargs="*",
        help="Optional suite names or substrings (default: run all suites).",
    )
    parser.add_argument(
        "--list",
        action="store_true",
        help="List discovered suites and exit.",
    )
    parser.add_argument(
        "--stress",
        action="store_true",
        help="Also include QEMU stress suites (`stress_*_qemu.py`).",
    )
    parser.add_argument(
        "--fail-fast",
        action="store_true",
        help="Stop immediately after the first failing suite.",
    )
    parser.add_argument(
        "--timeout",
        type=int,
        default=240,
        help="Per-suite timeout in seconds (default: 240).",
    )
    parser.add_argument(
        "--verbose",
        action="store_true",
        help="Stream each suite's full stdout/stderr live.",
    )
    parser.add_argument(
        "--retries",
        type=int,
        default=0,
        help="Number of retries per failed/timed-out suite (default: 0).",
    )
    parser.add_argument(
        "--renku-branch",
        type=str,
        default="",
        help=(
            "Use the haiku-nvmm git worktree for this branch (e.g. renku-reverse-venus) "
            "for haiku-nightly.image, haiku.hpkg, and bfs_shell."
        ),
    )
    parser.add_argument(
        "--junit",
        type=Path,
        default=None,
        help="Optional path to write a JUnit XML report.",
    )
    args = parser.parse_args(argv)

    extra_env: dict[str, str] = {}
    if args.renku_branch.strip():
        extra_env["RENKU_TEST_BRANCH"] = args.renku_branch.strip()

    all_suites = discover_suites(include_stress=args.stress)
    if args.list:
        for name, path in all_suites:
            print(f"{name:20s} {path.relative_to(REPO_ROOT)}")
        return 0

    try:
        chosen = select_suites(all_suites, args.suites)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    results: list[SuiteResult] = []
    max_retries = max(0, args.retries)
    for name, path in chosen:
        res = run_suite(name, path, args.timeout, args.verbose, extra_env=extra_env)
        attempt = 0
        while not res.passed and attempt < max_retries:
            attempt += 1
            print(f"=== [{name}] Retrying ({attempt}/{max_retries}) ===", flush=True)
            res = run_suite(name, path, args.timeout, args.verbose, extra_env=extra_env)
        results.append(res)
        if args.fail_fast and not res.passed:
            break

    if args.junit is not None:
        write_junit_xml(results, args.junit)

    print("\n================ RSL QEMU E2E SUMMARY ================")
    for r in results:
        tag = "PASS" if r.passed else ("TIMEOUT" if r.timed_out else f"FAIL({r.returncode})")
        print(f"  {r.name:20s} {tag:10s} {r.elapsed_sec:6.1f}s")
    passed_cnt = sum(1 for r in results if r.passed)
    total_sec = sum(r.elapsed_sec for r in results)
    print(f"------------------------------------------------------")
    print(f"  {passed_cnt}/{len(results)} passed in {total_sec:.1f}s")
    print("======================================================")
    return 0 if passed_cnt == len(results) else 1


if __name__ == "__main__":
    raise SystemExit(main())

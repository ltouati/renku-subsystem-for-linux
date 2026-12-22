#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Full RSL Desktop & Media Stress Testbed (live RenkuOS local or over SSH).

Runs configurable stress phases against a live RenkuOS host running `rsld`:
  1. sessions : Rapid concurrent `rsl` session storm (multiplexed stdio, exit codes, CWD)
  2. storage  : QCOW2 allocate -> sha256 verify -> delete -> `rsl --compact` shrink check
  3. media    : Chrome `meet_repro.html` (Webcam + Microphone + Screen Share + WebRTC loopback)
  4. webgl    : Chrome `webgl_stress.html` (instanced WebGL2 GPU/Venus soak + FPS + readback)

A continuous `dmesg` + host daemon watchdog checks for traps, segfaults, invalid opcodes,
OOM kills, kernel BUGs, and crashed `rsld`/`vmm-cli`/`rsl-gui`/`pulseaudio` processes.

Usage examples:
  # From Linux workstation against Mac over SSH:
  python3 scripts/stress_rsl_live.py --ssh user@192.168.86.33
  python3 scripts/stress_rsl_live.py --ssh user@192.168.86.33 --rounds 2 --duration 15 --webgl-count 5000

  # Directly on RenkuOS:
  python3 scripts/stress_rsl_live.py --phases sessions,storage,media,webgl --junit /tmp/rsl-stress.xml
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import re
import shlex
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
ALL_PHASES = ("sessions", "storage", "media", "webgl")
TRAP_RE = re.compile(r"(trap |segfault|invalid opcode|Out of memory|BUG:|Kernel panic)", re.IGNORECASE)


@dataclasses.dataclass
class PhaseResult:
    name: str
    passed: bool
    elapsed_sec: float
    summary: str
    details: dict[str, object]


class HostRunner:
    """Executes shell commands on RenkuOS either locally or over SSH."""

    def __init__(self, ssh_target: str | None, stage_dir: str) -> None:
        self.ssh_target = ssh_target
        self.stage_dir = stage_dir

    def run_host(self, cmd: str, timeout: int = 120) -> subprocess.CompletedProcess[str]:
        if self.ssh_target:
            full = ["ssh", "-o", "ConnectTimeout=10", self.ssh_target, cmd]
        else:
            full = ["/bin/sh", "-c", cmd]
        return subprocess.run(full, text=True, capture_output=True, timeout=timeout, check=False)

    def run_guest(self, guest_cmd: str, timeout: int = 120) -> subprocess.CompletedProcess[str]:
        return self.run_host(f"rsl /bin/sh -c {shlex.quote(guest_cmd)}", timeout=timeout)

    def stage_files(self, files: list[Path]) -> None:
        self.run_host(f"mkdir -p {shlex.quote(self.stage_dir)}")
        if self.ssh_target:
            res = subprocess.run(
                ["scp", *[str(f) for f in files], f"{self.ssh_target}:{self.stage_dir}/"],
                text=True,
                capture_output=True,
                check=False,
            )
            if res.returncode != 0:
                raise RuntimeError(f"scp failed: {res.stderr}")
        else:
            dst = Path(self.stage_dir)
            dst.mkdir(parents=True, exist_ok=True)
            for f in files:
                (dst / f.name).write_bytes(f.read_bytes())

    def guest_stage_path(self, filename: str) -> str:
        # On RenkuOS, `/boot/home/...` is mounted at `/mnt/boot/home/...` in Linux.
        if self.stage_dir.startswith("/boot/"):
            return f"/mnt{self.stage_dir}/{filename}"
        if self.stage_dir.startswith("~/"):
            return f"/mnt/boot/home/{self.stage_dir[2:]}/{filename}"
        return f"/mnt/boot/home/rsl-stress/{filename}"


def count_dmesg_traps(runner: HostRunner) -> list[str]:
    res = runner.run_guest("dmesg 2>/dev/null || true", timeout=20)
    return [line.strip() for line in res.stdout.splitlines() if TRAP_RE.search(line)]


def check_daemons(runner: HostRunner) -> dict[str, bool]:
    host_ps = runner.run_host("ps", timeout=15).stdout
    guest_ps = runner.run_guest("ps aux 2>/dev/null || true", timeout=15).stdout
    return {
        "rsld": "rsld" in host_ps,
        "vmm_cli": "vmm-cli" in host_ps,
        "rsl_gui": "rsl-gui" in host_ps,
        "pulseaudio": "pulseaudio" in guest_ps,
    }


def phase_sessions(runner: HostRunner, concurrency: int, rounds: int) -> PhaseResult:
    t0 = time.monotonic()
    total_ok = 0
    total_expected = concurrency * rounds
    for r in range(rounds):
        script = (
            f"ok=0; pids=''; "
            f"for i in $(seq 1 {concurrency}); do "
            f"  (out=$(rsl /bin/sh -c \"echo s-{r}-$i; exit $((i % 7))\"); rc=$?; "
            f"   [ \"$out\" = \"s-{r}-$i\" ] && [ \"$rc\" -eq $((i % 7)) ]) & "
            f"  pids=\"$pids $!\"; "
            f"done; "
            f"for p in $pids; do wait \"$p\" && ok=$((ok+1)); done; "
            f"echo ROUND_OK=$ok"
        )
        res = runner.run_host(script, timeout=90)
        m = re.search(r"ROUND_OK=(\d+)", res.stdout)
        if m:
            total_ok += int(m.group(1))
    elapsed = time.monotonic() - t0
    passed = total_ok == total_expected
    return PhaseResult(
        name="sessions",
        passed=passed,
        elapsed_sec=elapsed,
        summary=f"{total_ok}/{total_expected} multiplexed sessions passed ({concurrency}x{rounds})",
        details={"ok": total_ok, "expected": total_expected},
    )


def phase_storage(runner: HostRunner, size_mib: int) -> PhaseResult:
    t0 = time.monotonic()
    disk_cmd = (
        "ls -l /boot/home/config/settings/rsl/distros/*/rootfs.qcow2 2>/dev/null "
        "| head -n 1 | awk '{print $5}'"
    )
    before_bytes = int((runner.run_host(disk_cmd).stdout.strip() or "0"))
    guest_write = (
        f"set -e; f=$(mktemp /tmp/.rsl-stress-io.XXXXXX); trap 'rm -f \"$f\"' EXIT; "
        f"head -c $(( {size_mib} * 1024 * 1024 )) /dev/urandom > \"$f\"; "
        f"h1=$(sha256sum \"$f\" | awk '{{print $1}}'); "
        f"sync; "
        f"h2=$(sha256sum \"$f\" | awk '{{print $1}}'); "
        f"[ \"$h1\" = \"$h2\" ] && echo HASH_OK=$h1; "
        f"rm -f \"$f\"; sync"
    )
    w_res = runner.run_guest(guest_write, timeout=180)
    peak_bytes = int((runner.run_host(disk_cmd).stdout.strip() or "0"))
    c_res = runner.run_host("rsl --compact", timeout=180)
    after_bytes = int((runner.run_host(disk_cmd).stdout.strip() or "0"))

    hash_ok = "HASH_OK=" in w_res.stdout and w_res.returncode == 0
    compact_ok = c_res.returncode == 0
    # Verify disk did not grow unboundedly after deleting & compacting.
    shrank_ok = (peak_bytes > before_bytes and after_bytes < peak_bytes) or (
        after_bytes <= before_bytes + 64 * 1024 * 1024
    )
    elapsed = time.monotonic() - t0
    passed = hash_ok and compact_ok and shrank_ok
    b_m, p_m, a_m = before_bytes // (1024 * 1024), peak_bytes // (1024 * 1024), after_bytes // (1024 * 1024)
    return PhaseResult(
        name="storage",
        passed=passed,
        elapsed_sec=elapsed,
        summary=f"{size_mib} MiB R/W SHA-256 {'OK' if hash_ok else 'FAIL'} | QCOW2 {b_m}->{p_m}->{a_m} MiB",
        details={
            "hash_ok": hash_ok,
            "compact_rc": c_res.returncode,
            "before_mib": b_m,
            "peak_mib": p_m,
            "after_mib": a_m,
        },
    )


def phase_media(runner: HostRunner, duration_sec: int, rounds: int, include_screen: bool) -> PhaseResult:
    t0 = time.monotonic()
    runner_py = runner.guest_stage_path("test_meet_repro.py")
    screen_flag = "" if include_screen else "--no-screen"
    passed_rounds = 0
    last_summary = ""
    last_err = ""
    for _ in range(rounds):
        res = runner.run_guest(
            f"python3 {shlex.quote(runner_py)} {screen_flag} --duration {duration_sec}",
            timeout=duration_sec + 45,
        )
        for line in res.stdout.splitlines():
            if line.startswith("SUMMARY:"):
                last_summary = line
        if res.returncode == 0:
            passed_rounds += 1
        else:
            tail = "\n".join((res.stdout + "\n" + res.stderr).splitlines()[-10:])
            last_err = f"rc={res.returncode} {tail}"
    elapsed = time.monotonic() - t0
    passed = passed_rounds == rounds
    return PhaseResult(
        name="media",
        passed=passed,
        elapsed_sec=elapsed,
        summary=f"{passed_rounds}/{rounds} rounds | {last_summary or last_err or 'no summary'}",
        details={"passed_rounds": passed_rounds, "rounds": rounds, "last_summary": last_summary, "last_err": last_err},
    )


def phase_webgl(runner: HostRunner, duration_sec: int, count: int) -> PhaseResult:
    t0 = time.monotonic()
    html_path = runner.guest_stage_path("webgl_stress.html")
    html_dir = str(Path(html_path).parent)
    guest_script = f"""
import http.server, json, shutil, socketserver, subprocess, sys, tempfile, threading
report = {{}}
done = threading.Event()
class H(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory={html_dir!r}, **kw)
    def do_POST(self):
        if self.path != "/report":
            self.send_error(404); return
        try:
            n = max(0, min(int(self.headers.get("Content-Length", "0")), 65536))
        except ValueError:
            self.send_error(400); return
        data = json.loads(self.rfile.read(n).decode("utf-8"))
        report.clear(); report.update(data)
        if data.get("phase") == "complete":
            done.set()
        self.send_response(204); self.end_headers()
    def log_message(self, *a): pass
socketserver.ThreadingTCPServer.allow_reuse_address = True
srv = socketserver.ThreadingTCPServer(("127.0.0.1", 0), H)
port = srv.server_address[1]
threading.Thread(target=srv.serve_forever, daemon=True).start()
prof = tempfile.mkdtemp(prefix="rsl-webgl-stress-")
chrome = shutil.which("google-chrome-stable") or shutil.which("chromium")
if not chrome:
    srv.shutdown(); shutil.rmtree(prof, ignore_errors=True); sys.exit(2)
url = f"http://127.0.0.1:{{port}}/webgl_stress.html?autorun=1&count={count}&duration={duration_sec}"
proc = subprocess.Popen([chrome, f"--user-data-dir={{prof}}", "--no-first-run", url])
try:
    ok = done.wait(timeout={duration_sec + 30})
    print("WEBGL_JSON=" + json.dumps(report))
    sys.exit(0 if (ok and report.get("status") == "ok") else 1)
finally:
    proc.terminate()
    try: proc.wait(timeout=5)
    except Exception: proc.kill()
    srv.shutdown()
    shutil.rmtree(prof, ignore_errors=True)
"""
    res = runner.run_guest(f"python3 -c {shlex.quote(guest_script)}", timeout=duration_sec + 50)
    data: dict[str, object] = {}
    for line in res.stdout.splitlines():
        if line.startswith("WEBGL_JSON="):
            try:
                data = json.loads(line[len("WEBGL_JSON=") :])
            except Exception:
                pass
    elapsed = time.monotonic() - t0
    passed = res.returncode == 0 and data.get("status") == "ok"
    fps = data.get("fps", 0)
    frames = data.get("frames", 0)
    renderer = data.get("renderer", "unknown")
    return PhaseResult(
        name="webgl",
        passed=passed,
        elapsed_sec=elapsed,
        summary=f"{count} instances | {frames} frames @ {fps} FPS | {renderer}",
        details=data,
    )


def write_junit(results: list[PhaseResult], out_path: Path) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    failures = sum(1 for r in results if not r.passed)
    total_time = sum(r.elapsed_sec for r in results)
    suite = ET.Element(
        "testsuite",
        attrib={
            "name": "rsl-live-stress",
            "tests": str(len(results)),
            "failures": str(failures),
            "time": f"{total_time:.2f}",
        },
    )
    for r in results:
        tc = ET.SubElement(
            suite,
            "testcase",
            attrib={"classname": "rsl.stress", "name": r.name, "time": f"{r.elapsed_sec:.2f}"},
        )
        if not r.passed:
            fail = ET.SubElement(tc, "failure", attrib={"message": r.summary})
            fail.text = json.dumps(r.details, indent=2)
    ET.ElementTree(suite).write(out_path, encoding="utf-8", xml_declaration=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="RSL Live Desktop & Media Stress Testbed.")
    parser.add_argument("--ssh", default=None, help="Run remotely against RenkuOS via SSH (e.g. user@192.168.86.33).")
    parser.add_argument("--stage-dir", default="/boot/home/rsl-stress", help="Staging directory on RenkuOS.")
    parser.add_argument("--phases", default=",".join(ALL_PHASES), help=f"Comma-separated phases ({','.join(ALL_PHASES)}).")
    parser.add_argument("--rounds", type=int, default=1, help="Rounds for sessions & media phases (default: 1).")
    parser.add_argument("--concurrency", type=int, default=8, help="Concurrent rsl sessions per round (default: 8).")
    parser.add_argument("--storage-mib", type=int, default=128, help="MiB written in storage soak (default: 128).")
    parser.add_argument("--duration", type=int, default=10, help="Duration in seconds for media & webgl phases (default: 10).")
    parser.add_argument("--webgl-count", type=int, default=5000, help="WebGL instance count (default: 5000).")
    parser.add_argument("--no-screen", action="store_true", help="Skip getDisplayMedia in media phase.")
    parser.add_argument("--junit", type=Path, default=None, help="Optional JUnit XML output path.")
    parser.add_argument("--json-out", type=Path, default=None, help="Optional JSON summary output path.")
    args = parser.parse_args(argv)
    args.rounds = max(1, args.rounds)
    args.concurrency = max(1, args.concurrency)
    args.storage_mib = max(1, args.storage_mib)
    args.duration = max(1, args.duration)
    args.webgl_count = max(100, args.webgl_count)

    phases = [p.strip().lower() for p in args.phases.split(",") if p.strip()]
    unknown = [p for p in phases if p not in ALL_PHASES]
    if unknown:
        print(f"ERROR: unknown phases: {unknown} (valid: {ALL_PHASES})", file=sys.stderr)
        return 2

    runner = HostRunner(args.ssh, args.stage_dir)
    stage_list = [SCRIPTS_DIR / "meet_repro.html", SCRIPTS_DIR / "test_meet_repro.py", SCRIPTS_DIR / "webgl_stress.html"]
    runner.stage_files(stage_list)

    baseline_traps = count_dmesg_traps(runner)
    results: list[PhaseResult] = []

    for phase in phases:
        print(f"\n=== [stress:{phase}] Starting ===", flush=True)
        if phase == "sessions":
            res = phase_sessions(runner, args.concurrency, args.rounds)
        elif phase == "storage":
            res = phase_storage(runner, args.storage_mib)
        elif phase == "media":
            res = phase_media(runner, args.duration, args.rounds, not args.no_screen)
        elif phase == "webgl":
            res = phase_webgl(runner, args.duration, args.webgl_count)
        else:
            continue
        results.append(res)
        print(f"=== [stress:{phase}] {'PASS' if res.passed else 'FAIL'} ({res.elapsed_sec:.1f}s): {res.summary} ===", flush=True)

    # Watchdog check: zero new dmesg traps and all core daemons alive.
    after_traps = count_dmesg_traps(runner)
    new_traps = after_traps[len(baseline_traps) :]
    daemons = check_daemons(runner)
    wd_ok = len(new_traps) == 0 and all(daemons.values())
    results.append(
        PhaseResult(
            name="watchdog",
            passed=wd_ok,
            elapsed_sec=0.0,
            summary=f"new_traps={len(new_traps)} daemons={daemons}",
            details={"new_traps": new_traps, "daemons": daemons},
        )
    )

    if args.junit:
        write_junit(results, args.junit)
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps([dataclasses.asdict(r) for r in results], indent=2))

    print("\n================ RSL LIVE STRESS SUMMARY ================")
    for r in results:
        print(f"  {r.name:12s} {'PASS' if r.passed else 'FAIL':6s} {r.elapsed_sec:6.1f}s  {r.summary}")
    passed_cnt = sum(1 for r in results if r.passed)
    print("---------------------------------------------------------")
    print(f"  {passed_cnt}/{len(results)} phases passed")
    print("=========================================================")
    return 0 if passed_cnt == len(results) else 1


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Serve and optionally auto-run `scripts/meet_repro.html` to reproduce and verify
Google Meet-style Webcam + Microphone + Screen Share + WebRTC loopback in Chrome.

Usage:
  # Interactive mode (prints http://127.0.0.1:<port>/meet_repro.html and waits):
  python3 scripts/test_meet_repro.py --serve-only

  # Automated Chrome run (works inside RSL guest or on Linux host):
  python3 scripts/test_meet_repro.py --duration 15
  python3 scripts/test_meet_repro.py --no-screen --duration 10
"""

from __future__ import annotations

import argparse
import http.server
import json
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

SCRIPTS_DIR = Path(__file__).resolve().parent
REPRO_HTML = SCRIPTS_DIR / "meet_repro.html"


def find_chrome() -> str | None:
    for cand in (
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
    ):
        found = shutil.which(cand)
        if found:
            return found
    return None


def make_handler(report_event: threading.Event, latest_report: dict[str, Any]):
    class Handler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=str(SCRIPTS_DIR), **kwargs)

        def do_POST(self):
            if self.path != "/report":
                self.send_error(404)
                return
            try:
                length = max(0, min(int(self.headers.get("Content-Length", "0")), 65536))
            except ValueError:
                self.send_error(400)
                return
            body = self.rfile.read(length)
            try:
                data = json.loads(body.decode("utf-8"))
                latest_report.clear()
                latest_report.update(data)
                print(f"[report:{data.get('phase')}] {json.dumps(data)}", flush=True)
                if data.get("phase") == "complete":
                    report_event.set()
            except Exception as exc:
                print(f"[report] invalid JSON: {exc}", file=sys.stderr, flush=True)
            self.send_response(204)
            self.end_headers()

        def log_message(self, fmt: str, *args: Any) -> None:
            pass

    return Handler


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run RSL Meet media repro (webcam/mic/screen).")
    parser.add_argument("--port", type=int, default=0, help="HTTP port (0 = ephemeral).")
    parser.add_argument(
        "--serve-only",
        action="store_true",
        help="Serve meet_repro.html on 127.0.0.1 without launching Chrome.",
    )
    parser.add_argument(
        "--duration",
        type=int,
        default=12,
        help="Autorun stress duration in seconds (default: 12).",
    )
    parser.add_argument(
        "--no-screen",
        action="store_true",
        help="Skip getDisplayMedia() in autorun mode.",
    )
    parser.add_argument(
        "--chrome",
        default=None,
        help="Path to Chrome/Chromium binary (auto-detected by default).",
    )
    args = parser.parse_args(argv)

    if not REPRO_HTML.exists():
        print(f"ERROR: missing {REPRO_HTML}", file=sys.stderr)
        return 1

    report_event = threading.Event()
    latest_report: dict[str, Any] = {}
    handler_cls = make_handler(report_event, latest_report)

    socketserver.ThreadingTCPServer.allow_reuse_address = True
    httpd = socketserver.ThreadingTCPServer(("127.0.0.1", args.port), handler_cls)
    port = httpd.server_address[1]
    srv_thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    srv_thread.start()

    screen_q = "0" if args.no_screen else "1"
    url = (
        f"http://127.0.0.1:{port}/meet_repro.html"
        if args.serve_only
        else f"http://127.0.0.1:{port}/meet_repro.html?autorun=1&screen={screen_q}&duration={args.duration}"
    )
    print(f"Serving Meet repro at: {url}", flush=True)

    if args.serve_only:
        try:
            while True:
                time.sleep(1)
        except KeyboardInterrupt:
            pass
        finally:
            httpd.shutdown()
        return 0

    chrome_bin = args.chrome or find_chrome()
    if not chrome_bin:
        print("ERROR: Chrome/Chromium not found in PATH (use --serve-only or --chrome).", file=sys.stderr)
        httpd.shutdown()
        return 2

    profile_dir = tempfile.mkdtemp(prefix="rsl-meet-repro-chrome-")
    cmd = [
        chrome_bin,
        f"--user-data-dir={profile_dir}",
        "--use-fake-ui-for-media-stream",
        "--auto-select-desktop-capture-source=Entire screen",
        "--autoplay-policy=no-user-gesture-required",
        "--no-first-run",
        "--disable-features=WebRtcPipeWireCamera",
        url,
    ]
    print("Launching:", " ".join(cmd), flush=True)
    proc = subprocess.Popen(cmd)
    try:
        timeout = args.duration + 25
        done = report_event.wait(timeout=timeout)
        if not done:
            print(f"FAIL: timed out after {timeout}s waiting for Meet repro completion", file=sys.stderr)
            return 1
        cam_ok = latest_report.get("webcam", {}).get("status") == "ok"
        mic_ok = latest_report.get("mic", {}).get("status") == "ok"
        rtc_ok = latest_report.get("webrtc", {}).get("status") == "ok"
        scr_ok = args.no_screen or latest_report.get("screen", {}).get("status") == "ok"
        print(
            f"SUMMARY: webcam={'PASS' if cam_ok else 'FAIL'} "
            f"mic={'PASS' if mic_ok else 'FAIL'} "
            f"screen={'SKIP' if args.no_screen else ('PASS' if scr_ok else 'FAIL')} "
            f"webrtc={'PASS' if rtc_ok else 'FAIL'}",
            flush=True,
        )
        return 0 if (cam_ok and mic_ok and scr_ok and rtc_ok) else 1
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        httpd.shutdown()
        shutil.rmtree(profile_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())

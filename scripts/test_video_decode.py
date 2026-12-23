#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Serve and auto-run `scripts/video_decode_testbed.html` in Google Chrome to verify
H.264 & VP9 HTML5 `<video>` decoding and WebCodecs hardware-accelerated encode/decode.

Usage:
  # Interactive mode (prints http://127.0.0.1:<port>/video_decode_testbed.html and waits):
  python3 scripts/test_video_decode.py --serve-only

  # Automated Chrome run (works inside RSL guest or on Linux host):
  python3 scripts/test_video_decode.py --duration 5
  python3 scripts/test_video_decode.py --headless --duration 4

  # Force Chrome to load RSL's VA-API driver (`rsl_drv_video.so`):
  python3 scripts/test_video_decode.py --use-rsl-vaapi --duration 5
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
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
REPO_ROOT = SCRIPTS_DIR.parent
TESTBED_HTML = SCRIPTS_DIR / "video_decode_testbed.html"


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


def generate_samples(sample_dir: Path, duration: int) -> None:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found in PATH (required to generate H.264/VP9 test clips)")
    clip_dur = str(max(4, duration + 2))
    h264_mp4 = sample_dir / "h264.mp4"
    vp9_webm = sample_dir / "vp9.webm"

    subprocess.run(
        [
            ffmpeg,
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            f"testsrc2=size=1280x720:rate=30:duration={clip_dur}",
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            str(h264_mp4),
        ],
        check=True,
    )
    subprocess.run(
        [
            ffmpeg,
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            f"testsrc2=size=1280x720:rate=30:duration={clip_dur}",
            "-c:v",
            "libvpx-vp9",
            "-profile:v",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            str(vp9_webm),
        ],
        check=True,
    )


def make_handler(
    sample_dir: Path, report_event: threading.Event, latest_report: dict[str, Any]
):
    class Handler(http.server.SimpleHTTPRequestHandler):
        def translate_path(self, path: str) -> str:
            clean = path.split("?", 1)[0].split("#", 1)[0]
            if clean.startswith("/samples/"):
                name = Path(clean[len("/samples/") :]).name
                return str(sample_dir / name)
            if clean in ("/", "/video_decode_testbed.html"):
                return str(TESTBED_HTML)
            return str(SCRIPTS_DIR / Path(clean.lstrip("/")).name)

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
    parser = argparse.ArgumentParser(
        description="Run RSL Chrome H.264/VP9 & WebCodecs video decode testbed."
    )
    parser.add_argument("--port", type=int, default=0, help="HTTP port (0 = ephemeral).")
    parser.add_argument(
        "--serve-only",
        action="store_true",
        help="Serve video_decode_testbed.html on 127.0.0.1 without launching Chrome.",
    )
    parser.add_argument(
        "--duration",
        type=int,
        default=5,
        help="Playback measurement duration in seconds (default: 5).",
    )
    parser.add_argument(
        "--headless",
        action="store_true",
        help="Launch Chrome with --headless=new.",
    )
    parser.add_argument(
        "--use-rsl-vaapi",
        action="store_true",
        help="Export LIBVA_DRIVER_NAME=rsl pointing at built rsl_drv_video.so.",
    )
    parser.add_argument(
        "--samples-dir",
        default=None,
        help="Directory containing pre-generated h264.mp4 and vp9.webm (skips ffmpeg).",
    )
    parser.add_argument(
        "--chrome",
        default=None,
        help="Path to Chrome/Chromium binary (auto-detected by default).",
    )
    args = parser.parse_args(argv)

    if not TESTBED_HTML.exists():
        print(f"ERROR: missing {TESTBED_HTML}", file=sys.stderr)
        return 1

    tmp_dir = Path(tempfile.mkdtemp(prefix="rsl-video-decode-testbed-"))
    sample_dir = tmp_dir / "samples"
    sample_dir.mkdir(parents=True, exist_ok=True)
    profile_dir = tmp_dir / "chrome-profile"
    profile_dir.mkdir(parents=True, exist_ok=True)

    try:
        if args.samples_dir:
            sample_dir = Path(args.samples_dir)
            if not (sample_dir / "h264.mp4").is_file() or not (sample_dir / "vp9.webm").is_file():
                print(
                    f"ERROR: --samples-dir '{sample_dir}' must contain h264.mp4 and vp9.webm",
                    file=sys.stderr,
                )
                return 1
        else:
            print("Generating 720p30 H.264 & VP9 test clips via ffmpeg...", flush=True)
            generate_samples(sample_dir, args.duration)

        report_event = threading.Event()
        latest_report: dict[str, Any] = {}
        handler_cls = make_handler(sample_dir, report_event, latest_report)

        socketserver.ThreadingTCPServer.allow_reuse_address = True
        httpd = socketserver.ThreadingTCPServer(("127.0.0.1", args.port), handler_cls)
        port = httpd.server_address[1]
        srv_thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        srv_thread.start()

        url = (
            f"http://127.0.0.1:{port}/video_decode_testbed.html"
            if args.serve_only
            else f"http://127.0.0.1:{port}/video_decode_testbed.html?autorun=1&duration={args.duration}"
        )
        print(f"Serving video decode testbed at: {url}", flush=True)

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
            print(
                "ERROR: Chrome/Chromium not found in PATH (use --serve-only or --chrome).",
                file=sys.stderr,
            )
            httpd.shutdown()
            return 2

        env = os.environ.copy()
        if args.use_rsl_vaapi:
            dri_dir = tmp_dir / "dri"
            dri_dir.mkdir(parents=True, exist_ok=True)
            so_src = REPO_ROOT / "target/release/librsl_vaapi.so"
            if so_src.is_file():
                shutil.copy2(so_src, dri_dir / "rsl_drv_video.so")
                env["LIBVA_DRIVERS_PATH"] = str(dri_dir)
                env["LIBVA_DRIVER_NAME"] = "rsl"
            elif Path("/usr/local/lib/rsl-dri/rsl_drv_video.so").is_file():
                env["LIBVA_DRIVERS_PATH"] = "/usr/local/lib/rsl-dri"
                env["LIBVA_DRIVER_NAME"] = "rsl"
            else:
                print(
                    f"ERROR: --use-rsl-vaapi requested but '{so_src}' not built",
                    file=sys.stderr,
                )
                httpd.shutdown()
                return 2

        cmd = [
            chrome_bin,
            f"--user-data-dir={profile_dir}",
            "--autoplay-policy=no-user-gesture-required",
            "--no-first-run",
            "--ignore-gpu-blocklist",
            "--use-gl=angle",
            "--use-angle=gl",
            "--enable-gpu-rasterization",
            "--enable-features=AcceleratedVideoDecodeLinuxGL,AcceleratedVideoDecodeLinuxZeroCopyGL,AcceleratedVideoEncoder,VaapiIgnoreDriverChecks",
        ]
        if args.use_rsl_vaapi and Path("/dev/dri/renderD128").exists():
            cmd.append("--render-node-override=/dev/dri/renderD128")
        if args.headless:
            cmd.append("--headless=new")
        cmd.append(url)

        print("Launching:", " ".join(cmd), flush=True)
        proc = subprocess.Popen(cmd, env=env)
        try:
            timeout = args.duration + 30
            done = report_event.wait(timeout=timeout)
            if not done:
                print(
                    f"FAIL: timed out after {timeout}s waiting for video decode testbed completion",
                    file=sys.stderr,
                )
                return 1
            h264_ok = latest_report.get("h264", {}).get("status") == "ok"
            vp9_ok = latest_report.get("vp9", {}).get("status") == "ok"
            wc_ok = latest_report.get("webcodecs", {}).get("status") == "ok"
            print(
                f"SUMMARY: h264={'PASS' if h264_ok else 'FAIL'} "
                f"vp9={'PASS' if vp9_ok else 'FAIL'} "
                f"webcodecs={'PASS' if wc_ok else 'FAIL'}",
                flush=True,
            )
            return 0 if (h264_ok and vp9_ok and wc_ok) else 1
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
            httpd.shutdown()
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())

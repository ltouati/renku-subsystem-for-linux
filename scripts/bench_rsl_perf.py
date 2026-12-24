#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""
Reproducible performance & pixel-perfect visual regression benchmark for RenkuOS RSL + Venus.

Runs deterministic, self-contained Chrome workloads inside a live RenkuOS host (QEMU or
bare-metal MacBook) over SSH, simultaneously profiling host CPU (`top`) and guest CPU
(`/proc`), collecting exact frame-time percentiles via Chrome DevTools Protocol, and
enforcing a strict pixel-perfect visual verification gate (both in-guest canvas SHA-256
and host RenkuOS `screenshot` comparison against golden images).

Usage:
  # Save baseline + golden images on QEMU (RTX 3050):
  python3 scripts/bench_rsl_perf.py --host localhost --port 22222 --label qemu-rtx3050 --save-golden --out target/bench_results/qemu_base.json

  # Save baseline + golden images on MacBook (Intel Haswell):
  python3 scripts/bench_rsl_perf.py --host 192.168.86.33 --port 22 --label macbook-haswell --save-golden --out target/bench_results/mac_base.json

  # Re-run after an optimization and verify zero visual regressions:
  python3 scripts/bench_rsl_perf.py --host localhost --port 22222 --label qemu-rtx3050 --out target/bench_results/qemu_opt1.json

  # Compare two runs:
  python3 scripts/bench_rsl_perf.py --compare target/bench_results/qemu_base.json target/bench_results/qemu_opt1.json
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shlex
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from PIL import Image, ImageChops

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_RESULTS_DIR = REPO_ROOT / "target" / "bench_results"
DEFAULT_GOLDEN_DIR = DEFAULT_RESULTS_DIR / "golden"

# ---------------------------------------------------------------------------
# Deterministic HTML Benchmarks (served locally inside the Linux guest)
# ---------------------------------------------------------------------------

WEBGL_3D_HTML = r"""<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<title>RSL Bench - WebGL 3D</title>
<style>
  html, body { margin: 0; padding: 0; background: #10141c; overflow: hidden; }
  canvas { display: block; width: 1280px; height: 720px; }
</style>
</head>
<body>
<canvas id="c" width="1280" height="720"></canvas>
<script>
(() => {
  const params = new URLSearchParams(location.search);
  const mode = params.get('mode') || 'bench';
  const numObjs = parseInt(params.get('objects') || '600', 10);
  const warmupMs = parseInt(params.get('warmup') || '2000', 10);
  const durationMs = parseInt(params.get('duration') || '8000', 10);

  const canvas = document.getElementById('c');
  const gl = canvas.getContext('webgl', {
    antialias: false,
    alpha: false,
    preserveDrawingBuffer: true,
    powerPreference: 'high-performance',
  });
  if (!gl) {
    window.__BENCH_RESULT = { error: 'WebGL unavailable' };
    return;
  }

  const vsSrc = `
    attribute vec3 aPos;
    attribute vec3 aNorm;
    attribute vec2 aUv;
    uniform mat4 uProj;
    uniform vec3 uOffset;
    uniform float uAngle;
    uniform float uScale;
    varying vec3 vNorm;
    varying vec2 vUv;
    varying vec3 vColor;
    void main() {
      float c = cos(uAngle), s = sin(uAngle);
      vec3 p = aPos * uScale;
      vec3 r1 = vec3(p.x * c - p.z * s, p.y, p.x * s + p.z * c);
      vec3 r2 = vec3(r1.x, r1.y * c - r1.z * s, r1.y * s + r1.z * c);
      vec3 n1 = vec3(aNorm.x * c - aNorm.z * s, aNorm.y, aNorm.x * s + aNorm.z * c);
      vNorm = normalize(vec3(n1.x, n1.y * c - n1.z * s, n1.y * s + n1.z * c));
      vUv = aUv;
      vColor = abs(sin(uOffset * 0.7)) * 0.7 + 0.3;
      gl_Position = uProj * vec4(r2 + uOffset, 1.0);
    }
  `;
  const fsSrc = `
    precision mediump float;
    varying vec3 vNorm;
    varying vec2 vUv;
    varying vec3 vColor;
    uniform sampler2D uTex;
    void main() {
      vec3 light = normalize(vec3(0.5, 0.8, 0.6));
      float diff = max(dot(normalize(vNorm), light), 0.18);
      vec3 tex = texture2D(uTex, vUv).rgb;
      gl_FragColor = vec4(tex * vColor * diff, 1.0);
    }
  `;

  function compile(type, src) {
    const sh = gl.createShader(type);
    gl.shaderSource(sh, src);
    gl.compileShader(sh);
    if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) {
      throw new Error(gl.getShaderInfoLog(sh));
    }
    return sh;
  }
  const prog = gl.createProgram();
  gl.attachShader(prog, compile(gl.VERTEX_SHADER, vsSrc));
  gl.attachShader(prog, compile(gl.FRAGMENT_SHADER, fsSrc));
  gl.linkProgram(prog);
  gl.useProgram(prog);

  // Unit cube (36 vertices: pos3, norm3, uv2)
  const faces = [
    [[0,0,1],  [[-1,-1,1],[1,-1,1],[1,1,1],[-1,1,1]]],
    [[0,0,-1], [[1,-1,-1],[-1,-1,-1],[-1,1,-1],[1,1,-1]]],
    [[0,1,0],  [[-1,1,1],[1,1,1],[1,1,-1],[-1,1,-1]]],
    [[0,-1,0], [[-1,-1,-1],[1,-1,-1],[1,-1,1],[-1,-1,1]]],
    [[1,0,0],  [[1,-1,1],[1,-1,-1],[1,1,-1],[1,1,1]]],
    [[-1,0,0], [[-1,-1,-1],[-1,-1,1],[-1,1,1],[-1,1,-1]]],
  ];
  const verts = [];
  const uvs = [[0,0],[1,0],[1,1],[0,1]];
  const idx = [0,1,2, 0,2,3];
  for (const [n, corners] of faces) {
    for (const k of idx) {
      verts.push(...corners[k], ...n, ...uvs[k]);
    }
  }
  const vbo = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
  gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(verts), gl.STATIC_DRAW);

  const aPos = gl.getAttribLocation(prog, 'aPos');
  const aNorm = gl.getAttribLocation(prog, 'aNorm');
  const aUv = gl.getAttribLocation(prog, 'aUv');
  gl.enableVertexAttribArray(aPos);
  gl.vertexAttribPointer(aPos, 3, gl.FLOAT, false, 32, 0);
  gl.enableVertexAttribArray(aNorm);
  gl.vertexAttribPointer(aNorm, 3, gl.FLOAT, false, 32, 12);
  gl.enableVertexAttribArray(aUv);
  gl.vertexAttribPointer(aUv, 2, gl.FLOAT, false, 32, 24);

  // Deterministic 64x64 checkerboard + gradient texture
  const texData = new Uint8Array(64 * 64 * 4);
  for (let y = 0; y < 64; y++) {
    for (let x = 0; x < 64; x++) {
      const i = (y * 64 + x) * 4;
      const chk = ((x >> 3) ^ (y >> 3)) & 1;
      texData[i]     = chk ? 240 : 60 + x * 2;
      texData[i + 1] = chk ? 220 : 80 + y * 2;
      texData[i + 2] = chk ? 255 : 180;
      texData[i + 3] = 255;
    }
  }
  const tex = gl.createTexture();
  gl.bindTexture(gl.TEXTURE_2D, tex);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 64, 64, 0, gl.RGBA, gl.UNSIGNED_BYTE, texData);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);

  // Perspective matrix
  function perspective(fovy, aspect, near, far) {
    const f = 1.0 / Math.tan(fovy / 2);
    const nf = 1 / (near - far);
    return new Float32Array([
      f / aspect, 0, 0, 0,
      0, f, 0, 0,
      0, 0, (far + near) * nf, -1,
      0, 0, (2 * far * near) * nf, 0,
    ]);
  }
  const uProj = gl.getUniformLocation(prog, 'uProj');
  const uOffset = gl.getUniformLocation(prog, 'uOffset');
  const uAngle = gl.getUniformLocation(prog, 'uAngle');
  const uScale = gl.getUniformLocation(prog, 'uScale');
  gl.uniformMatrix4fv(uProj, false, perspective(Math.PI / 3, 1280 / 720, 0.5, 100.0));

  // Fixed-seed PRNG (Mulberry32)
  let seed = 0x12345678;
  function rand() {
    seed |= 0; seed = (seed + 0x6D2B79F5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  }

  const objs = [];
  for (let i = 0; i < numObjs; i++) {
    objs.push({
      x: (rand() - 0.5) * 24,
      y: (rand() - 0.5) * 14,
      z: -8 - rand() * 24,
      phase: rand() * Math.PI * 2,
      speed: 0.5 + rand() * 1.5,
      scale: 0.25 + rand() * 0.45,
    });
  }

  gl.enable(gl.DEPTH_TEST);
  gl.viewport(0, 0, 1280, 720);

  function renderFrame(tSec) {
    gl.clearColor(0.08, 0.12, 0.20, 1.0);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
    for (let i = 0; i < objs.length; i++) {
      const o = objs[i];
      const ang = o.phase + tSec * o.speed;
      gl.uniform3f(uOffset, o.x + Math.sin(ang * 0.5) * 0.4, o.y + Math.cos(ang * 0.5) * 0.4, o.z);
      gl.uniform1f(uAngle, ang);
      gl.uniform1f(uScale, o.scale);
      gl.drawArrays(gl.TRIANGLES, 0, 36);
    }
  }

  async function sha256Pixels() {
    const buf = new Uint8Array(1280 * 720 * 4);
    gl.readPixels(0, 0, 1280, 720, gl.RGBA, gl.UNSIGNED_BYTE, buf);
    const digest = await crypto.subtle.digest('SHA-256', buf);
    return Array.from(new Uint8Array(digest)).map(b => b.toString(16).padStart(2, '0')).join('');
  }

  if (mode === 'golden') {
    renderFrame(1.25);
    gl.finish();
    const dbg = gl.getExtension('WEBGL_debug_renderer_info');
    const renderer = dbg ? gl.getParameter(dbg.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER);
    sha256Pixels().then(hash => {
      window.__BENCH_RESULT = { mode: 'golden', canvas_sha256: hash, renderer };
    });
    return;
  }

  const start = performance.now();
  let last = start;
  const dts = [];
  function tick(now) {
    const elapsed = now - start;
    renderFrame(elapsed * 0.001);
    if (elapsed >= warmupMs) {
      dts.push(now - last);
    }
    last = now;
    if (elapsed < warmupMs + durationMs) {
      requestAnimationFrame(tick);
    } else {
      dts.sort((a, b) => a - b);
      const n = dts.length || 1;
      const sum = dts.reduce((a, b) => a + b, 0);
      const pct = p => dts[Math.min(n - 1, Math.floor(n * p))];
      const dbg = gl.getExtension('WEBGL_debug_renderer_info');
      const renderer = dbg ? gl.getParameter(dbg.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER);
      window.__BENCH_RESULT = {
        mode: 'bench',
        renderer,
        objects: numObjs,
        frames: dts.length,
        fps: +(dts.length / (sum / 1000)).toFixed(2),
        p50_ms: +pct(0.50).toFixed(2),
        p95_ms: +pct(0.95).toFixed(2),
        p99_ms: +pct(0.99).toFixed(2),
        max_ms: +dts[n - 1].toFixed(2),
        jank_gt_20ms: dts.filter(x => x > 20).length,
        jank_gt_33ms: dts.filter(x => x > 33.3).length,
      };
    }
  }
  requestAnimationFrame(tick);
})();
</script>
</body>
</html>
"""

BLIT_2D_SCROLL_HTML = r"""<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<title>RSL Bench - 2D Blit & Scroll</title>
<style>
  html, body { margin: 0; padding: 0; background: #14161a; color: #e8ecf2; font-family: sans-serif; }
  .wrap { display: flex; flex-direction: column; align-items: center; padding: 8px; }
  canvas { width: 1280px; height: 720px; display: block; border: 2px solid #3a7afe; }
  .cards { width: 1280px; display: grid; grid-template-columns: repeat(4, 1fr); gap: 10px; margin-top: 12px; }
  .card { background: #1f2430; border: 1px solid #30384a; border-radius: 6px; padding: 10px; font-size: 13px; }
</style>
</head>
<body>
<div class="wrap">
  <canvas id="c" width="1280" height="720"></canvas>
  <div class="cards" id="cards"></div>
</div>
<script>
(() => {
  const params = new URLSearchParams(location.search);
  const mode = params.get('mode') || 'bench';
  const warmupMs = parseInt(params.get('warmup') || '2000', 10);
  const durationMs = parseInt(params.get('duration') || '8000', 10);

  const cards = document.getElementById('cards');
  for (let i = 0; i < 64; i++) {
    const d = document.createElement('div');
    d.className = 'card';
    d.innerHTML = `<b>Card #${i + 1}</b><br>RenkuOS RSL deterministic scroll &amp; 2D compositor stress item.`;
    cards.appendChild(d);
  }

  const canvas = document.getElementById('c');
  const ctx = canvas.getContext('2d', { alpha: false });
  const img = ctx.createImageData(1280, 720);
  const px32 = new Uint32Array(img.data.buffer);

  // Precompute two 1280-wide LUT rows so per-frame fill is fast in JS and forces full-frame upload
  function drawFrame(frameIdx) {
    // Fast full-frame video-like gradient + moving bars (changes every pixel every frame)
    const shift = (frameIdx * 7) & 255;
    for (let y = 0; y < 720; y++) {
      const rowOff = y * 1280;
      const g = (y + shift) & 255;
      const base = (255 << 24) | (((y >> 2) & 255) << 16) | (g << 8);
      for (let x = 0; x < 1280; x++) {
        const r = (x + shift) & 255;
        px32[rowOff + x] = base | r;
      }
    }
    ctx.putImageData(img, 0, 0);
    // Overlay crisp vector shapes + text (tests AA & subpixel accuracy)
    ctx.fillStyle = '#ffffff';
    ctx.fillRect(20, 20, 320, 56);
    ctx.fillStyle = '#10141c';
    ctx.font = 'bold 24px monospace';
    ctx.fillText(`RSL 2D FRAME #${String(frameIdx).padStart(4, '0')}`, 32, 56);
    // Color calibration bars
    const colors = ['#ff0000', '#00ff00', '#0000ff', '#ffff00', '#00ffff', '#ff00ff', '#ffffff', '#000000'];
    for (let i = 0; i < colors.length; i++) {
      ctx.fillStyle = colors[i];
      ctx.fillRect(20 + i * 60, 640, 56, 56);
    }
  }

  async function sha256Canvas() {
    const data = ctx.getImageData(0, 0, 1280, 720).data;
    const digest = await crypto.subtle.digest('SHA-256', data);
    return Array.from(new Uint8Array(digest)).map(b => b.toString(16).padStart(2, '0')).join('');
  }

  if (mode === 'golden') {
    window.scrollTo(0, 0);
    drawFrame(42);
    sha256Canvas().then(hash => {
      window.__BENCH_RESULT = { mode: 'golden', canvas_sha256: hash };
    });
    return;
  }

  const start = performance.now();
  let last = start;
  let frameIdx = 0;
  const dts = [];
  function tick(now) {
    const elapsed = now - start;
    drawFrame(frameIdx++);
    window.scrollTo(0, Math.floor((Math.sin(elapsed * 0.002) * 0.5 + 0.5) * 400));
    if (elapsed >= warmupMs) {
      dts.push(now - last);
    }
    last = now;
    if (elapsed < warmupMs + durationMs) {
      requestAnimationFrame(tick);
    } else {
      dts.sort((a, b) => a - b);
      const n = dts.length || 1;
      const sum = dts.reduce((a, b) => a + b, 0);
      const pct = p => dts[Math.min(n - 1, Math.floor(n * p))];
      window.__BENCH_RESULT = {
        mode: 'bench',
        frames: dts.length,
        fps: +(dts.length / (sum / 1000)).toFixed(2),
        p50_ms: +pct(0.50).toFixed(2),
        p95_ms: +pct(0.95).toFixed(2),
        p99_ms: +pct(0.99).toFixed(2),
        max_ms: +dts[n - 1].toFixed(2),
        jank_gt_20ms: dts.filter(x => x > 20).length,
        jank_gt_33ms: dts.filter(x => x > 33.3).length,
      };
    }
  }
  requestAnimationFrame(tick);
})();
</script>
</body>
</html>
"""

# Pure-stdlib CDP driver executed inside the Linux guest via python3
GUEST_CDP_DRIVER = r"""
import base64, hashlib, json, os, socket, struct, sys, time, urllib.request

PORT = int(sys.argv[1])
URL = sys.argv[2]
TIMEOUT = float(sys.argv[3])

def wait_cdp():
    deadline = time.time() + 20.0
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json", timeout=2) as r:
                tabs = json.loads(r.read().decode())
                for t in tabs:
                    if t.get("type") == "page" and t.get("webSocketDebuggerUrl"):
                        return t["webSocketDebuggerUrl"]
        except Exception:
            time.sleep(0.25)
    raise RuntimeError("Timed out waiting for Chrome CDP")

class MiniWS:
    def __init__(self, ws_url):
        assert ws_url.startswith("ws://")
        rest = ws_url[5:]
        hostport, path = rest.split("/", 1)
        host, port = hostport.split(":")
        self.sock = socket.create_connection((host, int(port)), timeout=10)
        key = base64.b64encode(os.urandom(16)).decode()
        req = (
            f"GET /{path} HTTP/1.1\r\n"
            f"Host: {hostport}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.sock.sendall(req.encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("WS handshake closed")
            buf += chunk
        self.buf = buf.split(b"\r\n\r\n", 1)[1]

    def _read_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise RuntimeError("WS closed")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def send_text(self, text):
        payload = text.encode("utf-8")
        mask = os.urandom(4)
        header = bytearray([0x81])
        L = len(payload)
        if L < 126:
            header.append(0x80 | L)
        elif L < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", L))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", L))
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def recv_text(self):
        while True:
            b1, b2 = self._read_exact(2)
            opcode = b1 & 0x0F
            L = b2 & 0x7F
            if L == 126:
                L = struct.unpack("!H", self._read_exact(2))[0]
            elif L == 127:
                L = struct.unpack("!Q", self._read_exact(8))[0]
            data = self._read_exact(L)
            if opcode == 1:
                return data.decode("utf-8")
            elif opcode == 9:  # ping -> pong
                self.sock.sendall(bytes([0x8A, 0x80, 0, 0, 0, 0]))
            elif opcode == 8:
                raise RuntimeError("WS close frame")

    def close(self):
        try:
            self.sock.close()
        except Exception:
            pass

ws_url = wait_cdp()
ws = MiniWS(ws_url)
msg_id = 0
def call(method, params=None):
    global msg_id
    msg_id += 1
    cid = msg_id
    ws.send_text(json.dumps({"id": cid, "method": method, "params": params or {}}))
    while True:
        resp = json.loads(ws.recv_text())
        if resp.get("id") == cid:
            return resp.get("result", {})

call("Page.enable")
call("Page.navigate", {"url": URL})

deadline = time.time() + TIMEOUT
while time.time() < deadline:
    res = call("Runtime.evaluate", {
        "expression": "window.__BENCH_RESULT ? JSON.stringify(window.__BENCH_RESULT) : ''",
        "returnByValue": True,
    })
    val = res.get("result", {}).get("value", "")
    if val:
        print(val)
        ws.close()
        sys.exit(0)
    time.sleep(0.2)

ws.close()
print(json.dumps({"error": "Timed out waiting for __BENCH_RESULT"}))
sys.exit(1)
"""

GUEST_CPU_SAMPLER = r"""
import json, os, sys, time

DUR = float(sys.argv[1])
HZ = os.sysconf(os.sysconf_names['SC_CLK_TCK'])

def snap():
    res = {}
    for pid in os.listdir('/proc'):
        if not pid.isdigit():
            continue
        try:
            with open(f'/proc/{pid}/stat', 'r') as f:
                s = f.read()
            rparen = s.rfind(')')
            comm = s[s.find('(')+1:rparen]
            fields = s[rparen+2:].split()
            utime, stime = int(fields[11]), int(fields[12])
            with open(f'/proc/{pid}/cmdline', 'rb') as f:
                cmd = f.read().replace(b'\x00', b' ').decode('utf-8', 'ignore')
            res[pid] = (comm, cmd, utime + stime)
        except Exception:
            pass
    return res

s0 = snap()
t0 = time.monotonic()
time.sleep(DUR)
s1 = snap()
dt = time.monotonic() - t0

buckets = {"chrome_total": 0.0, "chrome_gpu": 0.0, "chrome_renderer": 0.0, "rsl_agent": 0.0}
for pid, (comm, cmd, ticks1) in s1.items():
    if pid not in s0:
        continue
    dticks = max(0, ticks1 - s0[pid][2])
    ms_per_s = (dticks / HZ) * 1000.0 / dt
    if "rsl-agent" in comm or "rsl-agent" in cmd:
        buckets["rsl_agent"] += ms_per_s
    elif "chrome" in comm or "/chrome" in cmd:
        buckets["chrome_total"] += ms_per_s
        if "--type=gpu-process" in cmd:
            buckets["chrome_gpu"] += ms_per_s
        elif "--type=renderer" in cmd:
            buckets["chrome_renderer"] += ms_per_s

print(json.dumps({k: round(v, 1) for k, v in buckets.items()}))
"""

GUEST_ENV_CTL = r"""
import os, signal, shutil, subprocess, sys, time

ACTION = sys.argv[1]
HTTP_PORT = int(sys.argv[2])
CDP_PORT = int(sys.argv[3])
PROFILE = "/tmp/rsl_bench_chrome_profile"

def kill_matching(substr):
    me = {os.getpid(), os.getppid()}
    for pid in os.listdir("/proc"):
        if not pid.isdigit() or int(pid) in me:
            continue
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                cmd = f.read().replace(b"\x00", b" ").decode("utf-8", "ignore")
            if substr in cmd:
                os.kill(int(pid), signal.SIGTERM)
        except Exception:
            pass

kill_matching(f"http.server {HTTP_PORT}")
kill_matching(PROFILE)
time.sleep(0.5)

if ACTION == "stop":
    sys.exit(0)

shutil.rmtree(PROFILE, ignore_errors=True)
http_log = open("/tmp/rsl_bench/http.log", "wb")
subprocess.Popen(
    ["python3", "-m", "http.server", str(HTTP_PORT), "--bind", "127.0.0.1", "--directory", "/tmp/rsl_bench"],
    stdin=subprocess.DEVNULL, stdout=http_log, stderr=http_log, start_new_session=True,
)
chrome_log = open("/tmp/rsl_bench/chrome.log", "wb")
subprocess.Popen(
    [
        "google-chrome",
        f"--user-data-dir={PROFILE}",
        "--no-first-run",
        "--no-default-browser-check",
        "--window-size=1400,900",
        f"--remote-debugging-port={CDP_PORT}",
        "--enable-unsafe-webgpu",
        "--disable-features=WebRtcPipeWireCamera",
        "--ignore-gpu-blocklist",
        "--use-gl=angle",
        "--use-angle=gl",
        "--disable-gpu-rasterization",
        "about:blank",
    ],
    stdin=subprocess.DEVNULL, stdout=chrome_log, stderr=chrome_log, start_new_session=True,
)
time.sleep(3.0)
"""

# ---------------------------------------------------------------------------
# SSH / SCP Helpers
# ---------------------------------------------------------------------------


def ssh_cmd(host: str, port: int, cmd: str, timeout: int = 90) -> subprocess.CompletedProcess:
    args = [
        "ssh",
        "-p",
        str(port),
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "LogLevel=ERROR",
        "-o",
        "ConnectTimeout=10",
        f"user@{host}",
        cmd,
    ]
    return subprocess.run(args, capture_output=True, text=True, timeout=timeout)


def scp_from(host: str, port: int, remote_path: str, local_path: Path) -> None:
    local_path.parent.mkdir(parents=True, exist_ok=True)
    args = [
        "scp",
        "-P",
        str(port),
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "LogLevel=ERROR",
        f"user@{host}:{remote_path}",
        str(local_path),
    ]
    subprocess.run(args, check=True, capture_output=True, text=True, timeout=30)


# ---------------------------------------------------------------------------
# Host `top` Parsing (RenkuOS / Haiku)
# ---------------------------------------------------------------------------


def parse_haiku_top_blocks(output: str, interval_s: float = 2.0) -> dict[str, float]:
    """
    Parse `top -n 3 -i 2` output, averaging the last 2 intervals (skipping interval 1
    if 3 intervals are present). Returns CPU ms/s per process/thread category.
    """
    blocks = re.split(r"THID\s+TOTAL\s+USER\s+KERNEL", output)
    data_blocks = [b for b in blocks[1:] if b.strip()]
    if len(data_blocks) >= 2:
        data_blocks = data_blocks[1:]  # skip first interval

    if not data_blocks:
        return {}

    totals: dict[str, float] = {
        "gpu_microvm": 0.0,
        "vmm_cli": 0.0,
        "vmm_virtio_gpu": 0.0,
        "rsl_gui_srv": 0.0,
        "app_server_total": 0.0,
        "app_server_venus_display": 0.0,
        "app_server_compositor": 0.0,
        "rsld": 0.0,
    }

    line_re = re.compile(
        r"^\s*\d+\s+(\d+(?:\.\d+)?)\s+\d+(?:\.\d+)?\s+\d+(?:\.\d+)?\s+\d+(?:\.\d+)?\s+(.*)$"
    )
    for blk in data_blocks:
        for line in blk.splitlines():
            m = line_re.match(line)
            if not m:
                continue
            total_ms = float(m.group(1))
            rest = m.group(2)
            ms_per_s = total_ms / interval_s
            if "gpu_microvm" in rest:
                totals["gpu_microvm"] += ms_per_s
            elif "vmm-virtio-gpu" in rest or "vmm-venus-scanou" in rest:
                totals["vmm_virtio_gpu"] += ms_per_s
            elif "vmm-cli" in rest or "vmm-vcpu-" in rest:
                totals["vmm_cli"] += ms_per_s
            elif "rsl-gui-srv" in rest:
                totals["rsl_gui_srv"] += ms_per_s
            elif "app_server" in rest:
                totals["app_server_total"] += ms_per_s
                if "venus_display" in rest:
                    totals["app_server_venus_display"] += ms_per_s
                elif "compositor" in rest:
                    totals["app_server_compositor"] += ms_per_s
            elif "rsld" in rest:
                totals["rsld"] += ms_per_s

    n = len(data_blocks)
    return {k: round(v / n, 1) for k, v in totals.items()}


def sample_host_and_guest_cpu(
    host: str, port: int, delay_s: float = 2.5
) -> tuple[dict[str, float], dict[str, float]]:
    """Wait `delay_s` (for warmup), then sample host `top -n 3 -i 2` and guest `/proc` for 4s."""
    time.sleep(delay_s)
    host_res: dict[str, Any] = {}
    guest_res: dict[str, Any] = {}

    def run_host():
        p = ssh_cmd(host, port, "top -n 3 -i 2", timeout=30)
        host_res["cpu"] = parse_haiku_top_blocks(p.stdout, interval_s=2.0)

    def run_guest():
        p = ssh_cmd(host, port, "rsl -- python3 /tmp/rsl_bench/cpu_sampler.py 4.0", timeout=30)
        try:
            guest_res["cpu"] = json.loads(p.stdout.strip().splitlines()[-1])
        except Exception:
            guest_res["cpu"] = {"raw_err": p.stderr.strip()[:200]}

    t1 = threading.Thread(target=run_host)
    t2 = threading.Thread(target=run_guest)
    t1.start()
    t2.start()
    t1.join()
    t2.join()
    return host_res.get("cpu", {}), guest_res.get("cpu", {})


# ---------------------------------------------------------------------------
# Visual Verification (Host Screenshot + In-Guest Canvas SHA-256)
# ---------------------------------------------------------------------------


def capture_host_screenshot(host: str, port: int, local_path: Path) -> Path:
    remote = "/tmp/rsl_bench_shot.png"
    # -w captures the active window (immune to Haiku window cascade offset & Deskbar clock)
    ssh_cmd(host, port, f"rm -f {remote}; screenshot -s -w -f png {remote}; true", timeout=20)
    scp_from(host, port, remote, local_path)
    return local_path


def compare_screenshots(
    golden_path: Path, actual_path: Path, diff_out: Path | None = None
) -> dict[str, Any]:
    g = Image.open(golden_path).convert("RGB")
    a = Image.open(actual_path).convert("RGB")
    if g.size != a.size:
        return {"pass": False, "reason": f"size mismatch: golden={g.size} actual={a.size}"}

    w, h = g.size
    # Crop to the inner Chrome page viewport (exclude Chrome tab/URL bar: ~115px at 1x, ~175px at 2x Retina)
    top_crop = 175 if h > 1200 else 115
    box = (8, top_crop, max(9, w - 8), max(top_crop + 1, h - 8))
    gc = g.crop(box)
    ac = a.crop(box)

    diff = ImageChops.difference(gc, ac)
    # Compute max channel diff, MSE, PSNR, and % of pixels with max channel diff > 2
    g_bytes = gc.tobytes()
    a_bytes = ac.tobytes()
    n_pixels = gc.size[0] * gc.size[1]
    max_diff = 0
    diff_gt_2 = 0
    sq_sum = 0
    for i in range(0, len(g_bytes), 3):
        dr = abs(g_bytes[i] - a_bytes[i])
        dg = abs(g_bytes[i + 1] - a_bytes[i + 1])
        db = abs(g_bytes[i + 2] - a_bytes[i + 2])
        m = dr if dr >= dg and dr >= db else (dg if dg >= db else db)
        if m > max_diff:
            max_diff = m
        if m > 2:
            diff_gt_2 += 1
        sq_sum += dr * dr + dg * dg + db * db

    mse = sq_sum / (n_pixels * 3) if n_pixels else 0.0
    psnr = 99.9 if mse == 0.0 else round(10.0 * math.log10((255.0 * 255.0) / mse), 2)
    pct_diff = round((diff_gt_2 * 100.0) / n_pixels, 4) if n_pixels else 0.0
    passed = (pct_diff <= 0.05) and (max_diff <= 16)

    if not passed and diff_out is not None:
        diff_out.parent.mkdir(parents=True, exist_ok=True)
        # Amplify diff 8x for visual inspection
        amp = diff.point(lambda p: min(255, p * 8))
        amp.save(diff_out)

    return {
        "pass": passed,
        "crop_box": list(box),
        "max_channel_diff": max_diff,
        "pct_pixels_diff_gt_2": pct_diff,
        "psnr_db": psnr,
        "diff_image": str(diff_out) if (not passed and diff_out) else None,
    }


# ---------------------------------------------------------------------------
# Benchmark Orchestrator
# ---------------------------------------------------------------------------


def deploy_guest_bench_files(host: str, port: int) -> None:
    """Install local HTML pages + CDP driver + CPU sampler inside the Linux guest."""
    import base64

    files = {
        "webgl_3d.html": WEBGL_3D_HTML,
        "blit_2d_scroll.html": BLIT_2D_SCROLL_HTML,
        "cdp_driver.py": GUEST_CDP_DRIVER,
        "cpu_sampler.py": GUEST_CPU_SAMPLER,
        "env_ctl.py": GUEST_ENV_CTL,
    }
    cmds = ["mkdir -p /tmp/rsl_bench"]
    for name, content in files.items():
        b64 = base64.b64encode(content.encode("utf-8")).decode("ascii")
        cmds.append(f"printf '%s' {shlex.quote(b64)} | base64 -d > /tmp/rsl_bench/{name}")
    full = " && ".join(cmds)
    p = ssh_cmd(host, port, f"rsl -- sh -c {shlex.quote(full)}", timeout=30)
    if p.returncode != 0:
        raise RuntimeError(f"Failed to deploy guest bench files: {p.stderr}")


def start_guest_bench_env(host: str, port: int, http_port: int = 18765, cdp_port: int = 19222) -> None:
    """Start local HTTP server + dedicated benchmark Chrome window inside the Linux guest."""
    p = ssh_cmd(host, port, f"rsl -- python3 /tmp/rsl_bench/env_ctl.py start {http_port} {cdp_port}", timeout=30)
    if p.returncode != 0:
        raise RuntimeError(f"Failed to start guest bench env (rc={p.returncode}): out={p.stdout} err={p.stderr}")


def stop_guest_bench_env(host: str, port: int, http_port: int = 18765, cdp_port: int = 19222) -> None:
    ssh_cmd(host, port, f"rsl -- python3 /tmp/rsl_bench/env_ctl.py stop {http_port} {cdp_port}", timeout=20)


def run_workload(
    host: str,
    port: int,
    label: str,
    name: str,
    page: str,
    extra_qs: str,
    golden_dir: Path,
    save_golden: bool,
    http_port: int = 18765,
    cdp_port: int = 19222,
) -> dict[str, Any]:
    print(f"[{label}] Running workload: {name} ...", flush=True)
    bench_url = f"http://127.0.0.1:{http_port}/{page}?mode=bench{extra_qs}"

    # Launch CDP driver & simultaneous host+guest CPU profiler
    cdp_out: dict[str, Any] = {}

    def run_cdp():
        p = ssh_cmd(
            host,
            port,
            f"rsl -- python3 /tmp/rsl_bench/cdp_driver.py {cdp_port} {shlex.quote(bench_url)} 30",
            timeout=45,
        )
        try:
            cdp_out["res"] = json.loads(p.stdout.strip().splitlines()[-1])
        except Exception:
            cdp_out["res"] = {"error": f"CDP parse failed: rc={p.returncode} out={p.stdout[:200]} err={p.stderr[:200]}"}

    t_cdp = threading.Thread(target=run_cdp)
    t_cdp.start()
    host_cpu, guest_cpu = sample_host_and_guest_cpu(host, port, delay_s=2.5)
    t_cdp.join()
    perf = cdp_out.get("res", {"error": "missing result"})

    # Visual correctness pass (?mode=golden)
    print(f"[{label}] Visual check: {name} ...", flush=True)
    golden_url = f"http://127.0.0.1:{http_port}/{page}?mode=golden{extra_qs}"
    p_gold = ssh_cmd(
        host,
        port,
        f"rsl -- python3 /tmp/rsl_bench/cdp_driver.py {cdp_port} {shlex.quote(golden_url)} 20",
        timeout=30,
    )
    try:
        gold_res = json.loads(p_gold.stdout.strip().splitlines()[-1])
    except Exception:
        gold_res = {"error": f"Golden CDP failed: {p_gold.stdout[:200]} {p_gold.stderr[:200]}"}

    time.sleep(0.8)  # let compositor settle completely
    actual_png = DEFAULT_RESULTS_DIR / f"{label}_{name}_latest.png"
    capture_host_screenshot(host, port, actual_png)

    g_meta_path = golden_dir / f"{name}_golden.json"
    g_png_path = golden_dir / f"{name}_golden.png"
    visual: dict[str, Any] = {
        "canvas_sha256": gold_res.get("canvas_sha256"),
        "screenshot": str(actual_png),
    }

    if save_golden:
        golden_dir.mkdir(parents=True, exist_ok=True)
        Image.open(actual_png).save(g_png_path)
        g_meta_path.write_text(json.dumps({"canvas_sha256": gold_res.get("canvas_sha256")}, indent=2))
        visual["status"] = "GOLDEN_SAVED"
        visual["pass"] = bool(gold_res.get("canvas_sha256"))
    elif g_meta_path.exists() and g_png_path.exists():
        expected_sha = json.loads(g_meta_path.read_text()).get("canvas_sha256")
        sha_ok = (expected_sha is not None) and (gold_res.get("canvas_sha256") == expected_sha)
        diff_png = DEFAULT_RESULTS_DIR / f"{label}_{name}_DIFF.png"
        shot_cmp = compare_screenshots(g_png_path, actual_png, diff_out=diff_png)
        visual["canvas_sha_match"] = sha_ok
        visual["screenshot_cmp"] = shot_cmp
        visual["pass"] = sha_ok and shot_cmp.get("pass", False)
        visual["status"] = "PASS" if visual["pass"] else "FAIL"
    else:
        visual["status"] = "NO_GOLDEN"
        visual["pass"] = True

    return {
        "perf": perf,
        "host_cpu_ms_per_s": host_cpu,
        "guest_cpu_ms_per_s": guest_cpu,
        "visual": visual,
    }


def print_comparison(base_path: Path, cand_path: Path) -> None:
    b = json.loads(base_path.read_text())
    c = json.loads(cand_path.read_text())
    print(f"### Benchmark Comparison: `{b.get('label')}`")
    print(f"- Baseline:  `{base_path.name}` ({b.get('timestamp')})")
    print(f"- Candidate: `{cand_path.name}` ({c.get('timestamp')})\n")
    print("| Workload | Metric | Baseline | Candidate | Delta |")
    print("|---|---|---:|---:|---:|")

    def pct_delta(v0, v1, lower_is_better=False):
        if v0 is None or v1 is None or v0 == 0:
            return "n/a"
        d = ((v1 - v0) / abs(v0)) * 100.0
        sign = "+" if d > 0 else ""
        good = (d < 0) if lower_is_better else (d > 0)
        tag = " (better)" if abs(d) >= 1.0 and good else (" (worse)" if abs(d) >= 1.0 else "")
        return f"{sign}{d:.1f}%{tag}"

    for wk in ("webgl_3d", "blit_2d_scroll"):
        bw = b.get("workloads", {}).get(wk, {})
        cw = c.get("workloads", {}).get(wk, {})
        bp, cp = bw.get("perf", {}), cw.get("perf", {})
        bh, ch = bw.get("host_cpu_ms_per_s", {}), cw.get("host_cpu_ms_per_s", {})
        for k, lib in [("fps", False), ("p50_ms", True), ("p95_ms", True), ("p99_ms", True)]:
            print(f"| `{wk}` | `{k}` | {bp.get(k)} | {cp.get(k)} | {pct_delta(bp.get(k), cp.get(k), lib)} |")
        for k in ("gpu_microvm", "vmm_cli", "rsl_gui_srv", "app_server_total"):
            print(f"| `{wk}` | host `{k}` ms/s | {bh.get(k)} | {ch.get(k)} | {pct_delta(bh.get(k), ch.get(k), True)} |")
        cv = cw.get("visual", {})
        vstat = cv.get("status", "?")
        sc = cv.get("screenshot_cmp", {})
        detail = f"PSNR={sc.get('psnr_db')}dB diff={sc.get('pct_pixels_diff_gt_2')}%" if sc else ""
        print(f"| `{wk}` | **Visual Gate** | golden | **{vstat}** | {detail} |")


def main() -> int:
    ap = argparse.ArgumentParser(description="RenkuOS RSL reproducible performance & visual benchmark")
    ap.add_argument("--host", default="localhost")
    ap.add_argument("--port", type=int, default=22222)
    ap.add_argument("--label", default="qemu-rtx3050")
    ap.add_argument("--objects", type=int, default=600, help="Number of 3D cubes in webgl_3d")
    ap.add_argument("--save-golden", action="store_true", help="Save golden visual reference images & hashes")
    ap.add_argument("--out", type=Path, default=None, help="Output JSON path")
    ap.add_argument("--compare", nargs=2, type=Path, metavar=("BASE_JSON", "CAND_JSON"))
    args = ap.parse_args()

    if args.compare:
        print_comparison(args.compare[0], args.compare[1])
        return 0

    DEFAULT_RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    golden_dir = DEFAULT_GOLDEN_DIR / args.label
    out_path = args.out or (DEFAULT_RESULTS_DIR / f"{args.label}_{int(time.time())}.json")

    # Dismiss Haiku screen_blanker if active so it doesn't cover the benchmark window or burn CPU
    ssh_cmd(args.host, args.port, "kill -9 $(pidof screen_blanker) 2>/dev/null || true", timeout=10)

    deploy_guest_bench_files(args.host, args.port)
    start_guest_bench_env(args.host, args.port)
    try:
        workloads = {}
        workloads["webgl_3d"] = run_workload(
            args.host,
            args.port,
            args.label,
            "webgl_3d",
            "webgl_3d.html",
            f"&objects={args.objects}&warmup=2000&duration=8000",
            golden_dir,
            args.save_golden,
        )
        workloads["blit_2d_scroll"] = run_workload(
            args.host,
            args.port,
            args.label,
            "blit_2d_scroll",
            "blit_2d_scroll.html",
            "&warmup=2000&duration=8000",
            golden_dir,
            args.save_golden,
        )
    finally:
        stop_guest_bench_env(args.host, args.port)

    report = {
        "label": args.label,
        "host": args.host,
        "port": args.port,
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "workloads": workloads,
    }
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report, indent=2))
    print(f"\nSaved benchmark report to {out_path}")

    all_visual_ok = True
    for wk, data in workloads.items():
        p = data["perf"]
        h = data["host_cpu_ms_per_s"]
        g = data["guest_cpu_ms_per_s"]
        v = data["visual"]
        if not v.get("pass", False):
            all_visual_ok = False
        print(
            f"  {wk:15s} | FPS={p.get('fps')} p50={p.get('p50_ms')}ms p95={p.get('p95_ms')}ms p99={p.get('p99_ms')}ms | "
            f"host(gpu={h.get('gpu_microvm')} vmm={h.get('vmm_cli')} gui={h.get('rsl_gui_srv')} app={h.get('app_server_total')}) | "
            f"guest(chrome={g.get('chrome_total')} gpu={g.get('chrome_gpu')} agent={g.get('rsl_agent')}) | "
            f"visual={v.get('status')}"
        )

    return 0 if all_visual_ok else 2


if __name__ == "__main__":
    sys.exit(main())

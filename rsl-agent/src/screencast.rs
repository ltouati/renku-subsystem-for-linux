// SPDX-License-Identifier: MIT
//! In-guest `org.freedesktop.portal.ScreenCast` + PipeWire bridge for Chrome / WebRTC
//! ("Present now" -> "Entire Screen") on Wayland, fed on-demand from RenkuOS `rsl-gui`
//! over `AF_VSOCK` port `20006`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const SCREENCAST_PORTAL_BIN: &str = "/usr/local/bin/rsl-screencast-portal";

/// Lightweight `org.freedesktop.portal.ScreenCast` D-Bus service that reads YUYV frames
/// on-demand from `AF_VSOCK (VMADDR_CID_HOST=2, port=20006)` and publishes them as a
/// PipeWire `Video/Source` node via GStreamer `pipewiresink` for Chromium/WebRTC.
pub const SCREENCAST_PORTAL_SCRIPT: &str = r#"#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
import json
import os
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

import dbus
import dbus.lowlevel
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

import gi
gi.require_version("Gst", "1.0")
from gi.repository import Gst

Gst.init(None)

VMADDR_CID_HOST = 2
VSOCK_SCREEN_PORT = 20006
MAX_FRAME_LEN = 16 * 1024 * 1024
MAX_SESSIONS = 16
MAX_TOKEN_LEN = 64
PW_DUMP_BIN = "/usr/bin/pw-dump"

PORTAL_BUS_NAME = "org.freedesktop.portal.Desktop"
PORTAL_OBJ_PATH = "/org/freedesktop/portal/desktop"
SCREENCAST_IFACE = "org.freedesktop.portal.ScreenCast"
SETTINGS_IFACE = "org.freedesktop.portal.Settings"
NOTIFICATIONS_BUS_NAME = "org.freedesktop.Notifications"
NOTIFICATIONS_OBJ_PATH = "/org/freedesktop/Notifications"
NOTIFICATIONS_IFACE = "org.freedesktop.Notifications"
REQUEST_IFACE = "org.freedesktop.portal.Request"
SESSION_IFACE = "org.freedesktop.portal.Session"


def read_exact(sock, n):
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            return None
        buf.extend(chunk)
    return bytes(buf)


def find_pipewire_node_id(node_name, timeout=3.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            out = subprocess.check_output([PW_DUMP_BIN], stderr=subprocess.DEVNULL, timeout=1.0)
            objs = json.loads(out.decode("utf-8", "replace"))
            for obj in objs:
                if obj.get("type") != "PipeWire:Interface:Node":
                    continue
                props = (obj.get("info") or {}).get("props") or {}
                if props.get("node.name") == node_name:
                    return int(obj["id"])
        except Exception:
            pass
        time.sleep(0.1)
    return 0


def sanitize_dbus_token(raw, fallback):
    cleaned = "".join(c if (c.isalnum() or c == "_") else "_" for c in str(raw))[:MAX_TOKEN_LEN]
    return cleaned if cleaned else fallback


class ScreenStreamProducer:
    def __init__(self, node_name):
        self.node_name = node_name
        self.stop_ev = threading.Event()
        self.sock = None
        self.pipeline = None
        self.appsrc = None
        self.thread = None
        self.width = 0
        self.height = 0
        self.fps = 15
        self.node_id = 0

    def start(self):
        s = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
        s.settimeout(3.0)
        s.connect((VMADDR_CID_HOST, VSOCK_SCREEN_PORT))
        hdr = read_exact(s, 20)
        if not hdr:
            s.close()
            raise RuntimeError("EOF reading screen capture header")
        magic, w, h, fps, _fourcc = struct.unpack("<4sIIII", hdr)
        if magic != b"RSLV" or w < 2 or h < 2 or w > 4096 or h > 4096:
            s.close()
            raise RuntimeError(f"invalid screen header magic={magic!r} dims={w}x{h}")
        self.width = w
        self.height = h
        self.fps = max(1, min(30, fps))
        s.settimeout(2.0)
        self.sock = s

        try:
            desc = (
                f"appsrc name=src is-live=true format=time do-timestamp=true "
                f"max-buffers=2 leaky-type=downstream "
                f"caps=video/x-raw,format=YUY2,width={w},height={h},framerate={self.fps}/1 ! "
                f"videoconvert ! video/x-raw,format=BGRx ! "
                f"pipewiresink name=sink mode=provide client-name=rsl-screen"
            )
            self.pipeline = Gst.parse_launch(desc)
            self.appsrc = self.pipeline.get_by_name("src")
            sink = self.pipeline.get_by_name("sink")
            st = Gst.Structure.new_empty("props")
            st.set_value("media.class", "Video/Source")
            st.set_value("node.name", self.node_name)
            st.set_value("node.description", "RenkuOS Screen")
            sink.set_property("stream-properties", st)
            self.pipeline.set_state(Gst.State.PLAYING)

            self.thread = threading.Thread(target=self._pump_loop, daemon=True)
            self.thread.start()

            self.node_id = find_pipewire_node_id(self.node_name, timeout=3.0)
            if self.node_id == 0:
                raise RuntimeError("PipeWire node_id not found for rsl-screen")
        except Exception:
            self.stop()
            raise
        return self.node_id, self.width, self.height

    def _pump_loop(self):
        while not self.stop_ev.is_set():
            try:
                len_hdr = read_exact(self.sock, 4)
                if not len_hdr:
                    break
                (flen,) = struct.unpack("<I", len_hdr)
                if flen == 0 or flen > MAX_FRAME_LEN:
                    break
                data = read_exact(self.sock, flen)
                if not data:
                    break
                buf = Gst.Buffer.new_allocate(None, len(data), None)
                buf.fill(0, data)
                self.appsrc.emit("push-buffer", buf)
            except socket.timeout:
                continue
            except Exception:
                break
        if self.appsrc is not None:
            try:
                self.appsrc.emit("end-of-stream")
            except Exception:
                pass

    def stop(self):
        self.stop_ev.set()
        sock = self.sock
        self.sock = None
        if sock is not None:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except Exception:
                pass
            try:
                sock.close()
            except Exception:
                pass
        thread = self.thread
        self.thread = None
        if thread is not None and thread is not threading.current_thread():
            thread.join(timeout=1.0)
        pipeline = self.pipeline
        self.pipeline = None
        self.appsrc = None
        if pipeline is not None:
            try:
                pipeline.set_state(Gst.State.NULL)
            except Exception:
                pass


class PortalRequest(dbus.service.Object):
    def __init__(self, bus, path):
        super().__init__(bus, path)
        self._path = path

    @dbus.service.method(REQUEST_IFACE, in_signature="", out_signature="")
    def Close(self):
        self.remove_from_connection()

    @dbus.service.signal(REQUEST_IFACE, signature="ua{sv}")
    def Response(self, response, results):
        pass


class PortalSession(dbus.service.Object):
    def __init__(self, bus, path, owner, lock, on_close):
        super().__init__(bus, path)
        self._path = path
        self.owner = owner
        self._lock = lock
        self._on_close = on_close
        self.producer = None
        self._closed = False

    def close_internal(self):
        with self._lock:
            if self._closed:
                return
            self._closed = True
            prod = self.producer
            self.producer = None
        if prod is not None:
            prod.stop()
        self._on_close(self._path)
        try:
            self.Closed({})
        except Exception:
            pass
        try:
            self.remove_from_connection()
        except Exception:
            pass

    @dbus.service.method(SESSION_IFACE, in_signature="", out_signature="", sender_keyword="sender")
    def Close(self, sender=None):
        if self.owner and sender and sender != self.owner:
            raise dbus.exceptions.DBusException("org.freedesktop.DBus.Error.AccessDenied")
        self.close_internal()

    @dbus.service.signal(SESSION_IFACE, signature="a{sv}")
    def Closed(self, details):
        pass


class ScreenCastPortal(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, PORTAL_OBJ_PATH)
        self.bus = bus
        self.sessions = {}
        self.counter = 0
        self._producer_lock = threading.Lock()
        bus.add_signal_receiver(
            self._on_name_owner_changed,
            dbus_interface="org.freedesktop.DBus",
            signal_name="NameOwnerChanged",
        )

    def _on_name_owner_changed(self, name, old_owner, new_owner):
        if old_owner and not new_owner:
            stale = [s for s in list(self.sessions.values()) if s.owner == old_owner]
            for sess in stale:
                sess.close_internal()

    def close_all(self):
        for sess in list(self.sessions.values()):
            sess.close_internal()

    def _make_request_path(self, sender, options):
        self.counter += 1
        fallback = f"rsl_{self.counter}"
        token = sanitize_dbus_token(options.get("handle_token", fallback), fallback)
        clean_sender = sanitize_dbus_token((sender or "anon").lstrip(":").replace(".", "_"), "anon")
        return f"/org/freedesktop/portal/desktop/request/{clean_sender}/{token}"

    def _emit_response(self, req_obj, sender, code, results):
        def _send():
            try:
                # WebRTC subscribes with G_DBUS_SIGNAL_FLAGS_NO_MATCH_RULE and expects
                # a unicast Request::Response signal addressed to the caller's unique name.
                msg = dbus.lowlevel.SignalMessage(req_obj._path, REQUEST_IFACE, "Response")
                if sender:
                    msg.set_destination(sender)
                msg.append(
                    dbus.UInt32(code),
                    dbus.Dictionary(results, signature="sv"),
                    signature="ua{sv}",
                )
                self.bus.send_message(msg)
            finally:
                try:
                    req_obj.remove_from_connection()
                except Exception:
                    pass
            return False
        GLib.idle_add(_send)

    @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature="ss", out_signature="v")
    def Get(self, iface, prop):
        if iface == SCREENCAST_IFACE:
            props = self._props()
            if prop in props:
                return props[prop]
        raise dbus.exceptions.DBusException("org.freedesktop.DBus.Error.InvalidArgs")

    @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature="s", out_signature="a{sv}")
    def GetAll(self, iface):
        if iface == SCREENCAST_IFACE:
            return self._props()
        return {}

    def _props(self):
        return dbus.Dictionary({
            "AvailableSourceTypes": dbus.UInt32(1),  # MONITOR
            "AvailableCursorModes": dbus.UInt32(1),  # HIDDEN
            "version": dbus.UInt32(4),
        }, signature="sv")

    @dbus.service.method(SCREENCAST_IFACE, in_signature="a{sv}", out_signature="o", sender_keyword="sender")
    def CreateSession(self, options, sender=None):
        req_path = self._make_request_path(sender, options)
        req_obj = PortalRequest(self.bus, req_path)
        if len(self.sessions) >= MAX_SESSIONS:
            self._emit_response(req_obj, sender, 2, {})
            return dbus.ObjectPath(req_path)
        self.counter += 1
        fallback = f"sess_{self.counter}"
        stoken = sanitize_dbus_token(options.get("session_handle_token", fallback), fallback)
        clean_sender = sanitize_dbus_token((sender or "anon").lstrip(":").replace(".", "_"), "anon")
        sess_path = f"/org/freedesktop/portal/desktop/session/{clean_sender}/{stoken}"
        if sess_path in self.sessions:
            sess_path = f"{sess_path}_{self.counter}"
        sess = PortalSession(
            self.bus,
            sess_path,
            sender,
            self._producer_lock,
            lambda p: self.sessions.pop(p, None),
        )
        self.sessions[sess_path] = sess
        self._emit_response(req_obj, sender, 0, {"session_handle": dbus.String(sess_path)})
        return dbus.ObjectPath(req_path)

    @dbus.service.method(SCREENCAST_IFACE, in_signature="oa{sv}", out_signature="o", sender_keyword="sender")
    def SelectSources(self, session_handle, options, sender=None):
        req_path = self._make_request_path(sender, options)
        req_obj = PortalRequest(self.bus, req_path)
        sess = self.sessions.get(str(session_handle))
        code = 0 if (sess is not None and (not sess.owner or sess.owner == sender)) else 2
        self._emit_response(req_obj, sender, code, {})
        return dbus.ObjectPath(req_path)

    @dbus.service.method(SCREENCAST_IFACE, in_signature="osa{sv}", out_signature="o", sender_keyword="sender")
    def Start(self, session_handle, parent_window, options, sender=None):
        req_path = self._make_request_path(sender, options)
        req_obj = PortalRequest(self.bus, req_path)
        sess = self.sessions.get(str(session_handle))
        if sess is None or (sess.owner and sender and sess.owner != sender):
            self._emit_response(req_obj, sender, 2, {})
            return dbus.ObjectPath(req_path)

        stream_id = self.counter

        def _start_worker():
            try:
                with self._producer_lock:
                    if sess._closed:
                        self._emit_response(req_obj, sender, 2, {})
                        return
                    for other in list(self.sessions.values()):
                        if other.producer is not None:
                            other.producer.stop()
                            other.producer = None
                    prod = ScreenStreamProducer(f"rsl-screen-{stream_id}")
                    node_id, w, h = prod.start()
                    if sess._closed:
                        prod.stop()
                        self._emit_response(req_obj, sender, 2, {})
                        return
                    sess.producer = prod
                stream_props = dbus.Dictionary({
                    "source_type": dbus.UInt32(1),
                    "size": dbus.Struct((dbus.Int32(w), dbus.Int32(h)), signature="ii"),
                }, signature="sv")
                streams = dbus.Array([
                    dbus.Struct((dbus.UInt32(node_id), stream_props), signature="ua{sv}")
                ], signature="(ua{sv})")
                self._emit_response(req_obj, sender, 0, {"streams": streams})
            except Exception as e:
                sys.stderr.write(f"rsl-screencast-portal: Start failed: {e}\n")
                sys.stderr.flush()
                self._emit_response(req_obj, sender, 2, {})

        threading.Thread(target=_start_worker, daemon=True).start()
        return dbus.ObjectPath(req_path)

    @dbus.service.method(SCREENCAST_IFACE, in_signature="oa{sv}", out_signature="h", sender_keyword="sender")
    def OpenPipeWireRemote(self, session_handle, options, sender=None):
        sess = self.sessions.get(str(session_handle))
        if sess is None or (sess.owner and sender and sess.owner != sender):
            raise dbus.exceptions.DBusException("org.freedesktop.DBus.Error.AccessDenied")
        runtime_dir = os.environ.get("XDG_RUNTIME_DIR", "/run/user/1000")
        pw_sock = os.path.join(runtime_dir, "pipewire-0")
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(pw_sock)
        fd = dbus.types.UnixFd(s.fileno())
        s.close()
        return fd

    @staticmethod
    def _read_color_scheme():
        runtime_dir = os.environ.get("XDG_RUNTIME_DIR", "/run/user/1000")
        p = os.path.join(runtime_dir, "rsl-theme-scheme")
        try:
            v = int(open(p, "r").read().strip())
            if v in (0, 1, 2):
                return dbus.UInt32(v)
        except Exception:
            pass
        return dbus.UInt32(2)

    @dbus.service.method(SETTINGS_IFACE, in_signature="ss", out_signature="v")
    def Read(self, namespace, key):
        if str(namespace) == "org.freedesktop.appearance" and str(key) == "color-scheme":
            return dbus.UInt32(self._read_color_scheme(), variant_level=1)
        raise dbus.exceptions.DBusException("org.freedesktop.portal.Error.NotFound")

    @dbus.service.method(SETTINGS_IFACE, in_signature="ss", out_signature="v")
    def ReadOne(self, namespace, key):
        if str(namespace) == "org.freedesktop.appearance" and str(key) == "color-scheme":
            return self._read_color_scheme()
        raise dbus.exceptions.DBusException("org.freedesktop.portal.Error.NotFound")

    @dbus.service.method(SETTINGS_IFACE, in_signature="as", out_signature="a{sa{sv}}")
    def ReadAll(self, namespaces):
        want = [str(n) for n in namespaces]
        if not want or "" in want or "org.freedesktop.appearance" in want or "org.freedesktop.*" in want:
            return {
                "org.freedesktop.appearance": {
                    "color-scheme": self._read_color_scheme(),
                }
            }
        return {}


class NotificationService(dbus.service.Object):
    def __init__(self, bus):
        super().__init__(bus, NOTIFICATIONS_OBJ_PATH)
        self._next_id = 1
        self._last_notify_ts = 0.0

    @dbus.service.method(NOTIFICATIONS_IFACE, in_signature="", out_signature="as")
    def GetCapabilities(self):
        return ["body"]

    @dbus.service.method(NOTIFICATIONS_IFACE, in_signature="", out_signature="ssss")
    def GetServerInformation(self):
        return ("rsl-notifications", "RenkuOS", "0.1", "1.2")

    @dbus.service.method(NOTIFICATIONS_IFACE, in_signature="susssasa{sv}i", out_signature="u")
    def Notify(self, app_name, replaces_id, app_icon, summary, body, actions, hints, expire_timeout):
        nid = int(replaces_id) if int(replaces_id) > 0 else self._next_id
        self._next_id += 1
        now = time.monotonic()
        if now - self._last_notify_ts < 0.25:
            return dbus.UInt32(nid)
        self._last_notify_ts = now
        urgency = int(hints.get("urgency", 1)) if isinstance(hints, dict) else 1
        urg_str = "low" if urgency == 0 else ("critical" if urgency >= 2 else "normal")
        try:
            subprocess.Popen(
                [
                    "/usr/local/bin/rsl-notify",
                    "--app",
                    str(app_name)[:120] or "RSL",
                    "--urgency",
                    urg_str,
                    "--",
                    str(summary)[:240],
                    str(body)[:1024],
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except Exception:
            pass
        return dbus.UInt32(nid)

    @dbus.service.method(NOTIFICATIONS_IFACE, in_signature="u", out_signature="")
    def CloseNotification(self, _id):
        pass


def main():
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    _name = dbus.service.BusName(PORTAL_BUS_NAME, bus)
    portal = ScreenCastPortal(bus)
    try:
        _notif_name = dbus.service.BusName(NOTIFICATIONS_BUS_NAME, bus)
        _notif = NotificationService(bus)
    except Exception:
        pass
    loop = GLib.MainLoop()
    signal.signal(signal.SIGTERM, lambda *_: loop.quit())
    signal.signal(signal.SIGINT, lambda *_: loop.quit())
    try:
        loop.run()
    finally:
        portal.close_all()


if __name__ == "__main__":
    main()
"#;

/// Format the session D-Bus address for a user's `XDG_RUNTIME_DIR`.
pub fn session_dbus_address(runtime_dir: &Path) -> String {
    format!("unix:path={}/bus", runtime_dir.display())
}

/// Manages per-user `dbus-daemon`, `pipewire`, and `rsl-screencast-portal` processes.
pub struct ScreencastPortalService {
    children: Vec<Child>,
    pub dbus_addr: String,
}

fn spawn_user_daemon(
    bin: &str,
    args: &[&str],
    runtime_dir: &Path,
    dbus_addr: Option<&str>,
    uid: u32,
    gid: u32,
) -> Option<Child> {
    if !Path::new(bin).exists() {
        return None;
    }
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(addr) = dbus_addr {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", addr);
    }
    if uid != 0 {
        cmd.uid(uid).gid(gid);
    }
    cmd.spawn().ok()
}

fn wait_for_path(path: &Path, timeout: Duration, poll: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() && Instant::now() < deadline {
        std::thread::sleep(poll);
    }
}

impl ScreencastPortalService {
    /// Install `/usr/local/bin/rsl-screencast-portal` and start per-user `dbus-daemon`,
    /// `pipewire`, `wireplumber`, and the ScreenCast portal when the required binaries exist.
    pub fn start(runtime_dir: &Path, uid: u32, gid: u32, start_portal: bool) -> io::Result<Self> {
        let mut children = Vec::new();
        let bus_path = runtime_dir.join("bus");
        let dbus_addr = session_dbus_address(runtime_dir);
        let addr_arg = format!("--address={dbus_addr}");

        if Path::new("/usr/bin/dbus-daemon").exists() {
            let _ = fs::remove_file(&bus_path);
            if let Some(child) = spawn_user_daemon(
                "/usr/bin/dbus-daemon",
                &["--session", &addr_arg, "--nofork", "--nopidfile"],
                runtime_dir,
                None,
                uid,
                gid,
            ) {
                children.push(child);
                wait_for_path(&bus_path, Duration::from_secs(2), Duration::from_millis(20));
            }
        }

        if start_portal {
            let _ = install_portal_script(Path::new(SCREENCAST_PORTAL_BIN));
            let pw_sock = runtime_dir.join("pipewire-0");
            if Path::new("/usr/bin/pipewire").exists() {
                let _ = fs::remove_file(&pw_sock);
                if let Some(child) = spawn_user_daemon(
                    "/usr/bin/pipewire",
                    &[],
                    runtime_dir,
                    Some(&dbus_addr),
                    uid,
                    gid,
                ) {
                    children.push(child);
                    wait_for_path(&pw_sock, Duration::from_secs(2), Duration::from_millis(25));
                }
            }

            if pw_sock.exists()
                && let Some(child) = spawn_user_daemon(
                    "/usr/bin/wireplumber",
                    &[],
                    runtime_dir,
                    Some(&dbus_addr),
                    uid,
                    gid,
                )
            {
                children.push(child);
            }

            if bus_path.exists()
                && pw_sock.exists()
                && Path::new(SCREENCAST_PORTAL_BIN).exists()
                && let Some(child) = spawn_user_daemon(
                    "/usr/bin/python3",
                    &[SCREENCAST_PORTAL_BIN],
                    runtime_dir,
                    Some(&dbus_addr),
                    uid,
                    gid,
                )
            {
                children.push(child);
            }
        }

        Ok(Self {
            children,
            dbus_addr,
        })
    }

    pub fn stop(&mut self) {
        for child in self.children.iter_mut().rev() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.children.clear();
    }
}

impl Drop for ScreencastPortalService {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn install_portal_script(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&tmp)?;
    file.write_all(SCREENCAST_PORTAL_SCRIPT.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_dbus_address_and_portal_script_install() {
        assert_eq!(
            session_dbus_address(Path::new("/run/user/1000")),
            "unix:path=/run/user/1000/bus"
        );
        let dir = std::env::temp_dir().join(format!("rsl-portal-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let script = dir.join("rsl-screencast-portal");
        install_portal_script(&script).unwrap();
        let meta = fs::metadata(&script).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        let text = fs::read_to_string(&script).unwrap();
        assert!(text.contains("org.freedesktop.portal.ScreenCast"));
        assert!(text.contains("VSOCK_SCREEN_PORT = 20006"));
        assert!(text.contains("dbus.lowlevel.SignalMessage"));
        assert!(text.contains("msg.set_destination(sender)"));
        assert!(text.contains("max-buffers=2 leaky-type=downstream"));
        assert!(text.contains("NameOwnerChanged"));
        assert!(text.contains("sess.owner != sender"));
        assert!(text.contains("MAX_SESSIONS = 16"));
        assert!(text.contains("PW_DUMP_BIN = \"/usr/bin/pw-dump\""));
        assert!(text.contains("socket.SHUT_RDWR"));
        assert!(text.contains("portal.close_all()"));
        if Path::new("/usr/bin/python3").exists() {
            let status = Command::new("/usr/bin/python3")
                .args(["-m", "py_compile"])
                .arg(&script)
                .status()
                .unwrap();
            assert!(status.success(), "portal script must have valid Python syntax");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

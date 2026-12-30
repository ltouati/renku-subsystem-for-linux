// SPDX-License-Identifier: MIT
//! Core `rsl-gui` protocol session: Unix/TCP listener, `rsl-proto` framing, IVSHMEM zero-copy
//! frame blitting, `FrameAck` pacing, live keymap sync, and echo-suppressed clipboard sync.

use std::collections::HashSet;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::video_codec::VideoScanoutRegistry;

const MAX_OPEN_WINDOWS: usize = 64;
const MAX_SHM_COPY_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_VENUS_SCANOUT_SOCK: &str = "/tmp/rsl-venus-scanout.sock";
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// ABI-frozen prefix of `struct venus_rsp_hello` (192 bytes, `venus_protocol.h`).
#[repr(C)]
struct VenusRspHello {
    protocol_version: u32,
    server_features: u32,
    max_contexts: u32,
    vk_api_version: u32,
    vk_driver_version: u32,
    vk_vendor_id: u32,
    vk_device_id: u32,
    vk_device_type: u32,
    device_name: [u8; 128],
    backend_name: [u8; 32],
}

const VK_API_VERSION_1_3: u32 = (1 << 22) | (3 << 12);
const PCI_VENDOR_INTEL: u32 = 0x8086;

/// Returns `false` for Intel Gen7/Gen7.5 (Ivybridge/Haswell) GPUs whose `anv`
/// Vulkan 1.2 driver uses 32-bit aliasing PPGTT and corrupts cross-process
/// `VK_KHR_external_memory_fd` dma-buf imports under multi-buffer Chrome/WebGL.
fn is_gpu_dmabuf_safe(vk_vendor_id: u32, vk_api_version: u32, device_name: &str) -> bool {
    if vk_vendor_id == PCI_VENDOR_INTEL {
        if vk_api_version < VK_API_VERSION_1_3 {
            return false;
        }
        let upper = device_name.to_ascii_uppercase();
        if upper.contains("HSW")
            || upper.contains("HASWELL")
            || upper.contains("IVB")
            || upper.contains("IVYBRIDGE")
        {
            return false;
        }
    }
    true
}

/// Client to `vmm`'s Venus scanout bridge + lightweight Venus channel registration
/// so `app_server`'s `venus_validate_layer_buffer(scanout_token, rsl_gui_pid)` succeeds.
struct VenusScanoutClient {
    sock_path: PathBuf,
    stream: Option<UnixStream>,
    venus_dl: *mut std::ffi::c_void,
    venus_client: *mut std::ffi::c_void,
    venus_disconnect: Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
    force_unsafe_gpu: bool,
    #[cfg(test)]
    bypass_venus_channel: bool,
}

// SAFETY: accessed exclusively on a single session thread.
unsafe impl Send for VenusScanoutClient {}

impl Drop for VenusScanoutClient {
    fn drop(&mut self) {
        if !self.venus_client.is_null()
            && let Some(disc) = self.venus_disconnect
        {
            unsafe { disc(self.venus_client) };
            self.venus_client = std::ptr::null_mut();
        }
        if !self.venus_dl.is_null() {
            unsafe { libc::dlclose(self.venus_dl) };
            self.venus_dl = std::ptr::null_mut();
        }
    }
}

impl VenusScanoutClient {
    fn new(override_sock: Option<PathBuf>, force_unsafe_gpu: bool) -> Self {
        #[cfg(test)]
        let bypass_venus_channel = override_sock.is_some();
        let sock_path = override_sock
            .or_else(|| {
                std::env::var("RENKU_RSL_SCANOUT_SOCK")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| PathBuf::from(DEFAULT_VENUS_SCANOUT_SOCK));
        Self {
            sock_path,
            stream: None,
            venus_dl: std::ptr::null_mut(),
            venus_client: std::ptr::null_mut(),
            venus_disconnect: None,
            force_unsafe_gpu,
            #[cfg(test)]
            bypass_venus_channel,
        }
    }

    fn ensure_venus_channel(&mut self) -> bool {
        #[cfg(test)]
        if self.bypass_venus_channel {
            return true;
        }
        if !self.venus_client.is_null() {
            return true;
        }
        let mut dl: *mut std::ffi::c_void = std::ptr::null_mut();
        for lib in [
            c"libvenus_transport.so",
            c"/boot/system/lib/libvenus_transport.so",
        ] {
            let h = unsafe { libc::dlopen(lib.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !h.is_null() {
                dl = h;
                break;
            }
        }
        if dl.is_null() {
            return false;
        }
        type FnConnect = unsafe extern "C" fn(
            *const std::ffi::c_char,
            *const std::ffi::c_char,
            *mut *mut std::ffi::c_void,
        ) -> std::ffi::c_int;
        let conn_ptr = unsafe { libc::dlsym(dl, c"venus_client_connect".as_ptr()) };
        let disc_ptr = unsafe { libc::dlsym(dl, c"venus_client_disconnect".as_ptr()) };
        let info_ptr = unsafe { libc::dlsym(dl, c"venus_client_info".as_ptr()) };
        if conn_ptr.is_null() || disc_ptr.is_null() {
            unsafe { libc::dlclose(dl) };
            return false;
        }
        let connect: FnConnect = unsafe { std::mem::transmute(conn_ptr) };
        let disconnect: unsafe extern "C" fn(*mut std::ffi::c_void) =
            unsafe { std::mem::transmute(disc_ptr) };
        let get_info: Option<unsafe extern "C" fn(*mut std::ffi::c_void) -> *const VenusRspHello> =
            if info_ptr.is_null() {
                None
            } else {
                Some(unsafe {
                    std::mem::transmute::<
                        *mut std::ffi::c_void,
                        unsafe extern "C" fn(*mut std::ffi::c_void) -> *const VenusRspHello,
                    >(info_ptr)
                })
            };

        let mut client: *mut std::ffi::c_void = std::ptr::null_mut();
        for sock in [c"/var/run/venus/renku-venus.sock", c"/tmp/renku-venus.sock"] {
            let rc = unsafe { connect(sock.as_ptr(), c"rsl-gui-dmabuf".as_ptr(), &mut client) };
            if rc == 0 && !client.is_null() {
                if !self.force_unsafe_gpu
                    && let Some(info_fn) = get_info
                {
                    let info = unsafe { info_fn(client) };
                    if !info.is_null() {
                        let hi = unsafe { &*info };
                        let nul = hi
                            .device_name
                            .iter()
                            .position(|&b| b == 0)
                            .unwrap_or(hi.device_name.len());
                        let dev_name = String::from_utf8_lossy(&hi.device_name[..nul]);
                        if !is_gpu_dmabuf_safe(hi.vk_vendor_id, hi.vk_api_version, &dev_name) {
                            unsafe { disconnect(client) };
                            unsafe { libc::dlclose(dl) };
                            return false;
                        }
                    }
                }
                self.venus_dl = dl;
                self.venus_client = client;
                self.venus_disconnect = Some(disconnect);
                return true;
            }
        }
        unsafe { libc::dlclose(dl) };
        false
    }

    fn is_available(&mut self) -> bool {
        if !self.sock_path.exists() {
            return false;
        }
        self.ensure_venus_channel()
    }

    fn resolve_scanout_token(
        &mut self,
        res_id: u32,
        width: u32,
        height: u32,
        stride: u32,
        drm_format: u32,
    ) -> Option<u32> {
        if !self.ensure_venus_channel() {
            return None;
        }
        if self.stream.is_none() {
            let s = UnixStream::connect(&self.sock_path).ok()?;
            let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
            self.stream = Some(s);
        }
        let pid = std::process::id();
        let mut req = [0u8; 24];
        req[0..4].copy_from_slice(&res_id.to_le_bytes());
        req[4..8].copy_from_slice(&width.to_le_bytes());
        req[8..12].copy_from_slice(&height.to_le_bytes());
        req[12..16].copy_from_slice(&stride.to_le_bytes());
        req[16..20].copy_from_slice(&drm_format.to_le_bytes());
        req[20..24].copy_from_slice(&pid.to_le_bytes());

        let mut rsp = [0u8; 8];
        let mut ok = if let Some(ref mut s) = self.stream {
            s.write_all(&req).is_ok() && s.read_exact(&mut rsp).is_ok()
        } else {
            false
        };
        if !ok {
            // Reconnect once if vmm-cli closed the idle UDS connection.
            self.stream = None;
            if let Ok(mut s) = UnixStream::connect(&self.sock_path) {
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
                if s.write_all(&req).is_ok() && s.read_exact(&mut rsp).is_ok() {
                    self.stream = Some(s);
                    ok = true;
                }
            }
        }
        if !ok {
            return None;
        }
        let rc = i32::from_le_bytes([rsp[0], rsp[1], rsp[2], rsp[3]]);
        let tok = u32::from_le_bytes([rsp[4], rsp[5], rsp[6], rsp[7]]);
        if rc == 0 && tok != 0 {
            Some(tok)
        } else {
            None
        }
    }
}

#[must_use]
fn has_queued_shm_for_window(next_buf: &[u8], window_id: u32) -> bool {
    next_buf.len() >= 9
        && next_buf[4] == rsl_proto::gui::TAG_GUI_WINDOW_FRAME_SHM
        && u32::from_le_bytes([next_buf[5], next_buf[6], next_buf[7], next_buf[8]]) == window_id
}

fn has_valid_png_signature(bytes: &[u8]) -> bool {
    bytes.len() >= PNG_SIGNATURE.len() && bytes[..PNG_SIGNATURE.len()] == PNG_SIGNATURE
}

use rsl_proto::gui::{
    GUI_PROTOCOL_VERSION, GuiGuestMsg, GuiHostMsg, MAX_GUI_CLIPBOARD_LEN, MAX_GUI_KEYMAP_LEN,
    read_gui_guest_msg, write_gui_host_msg,
};

use crate::backend::{BlitRect, GuiBackend, GuiEventHandler};
use crate::keymap::{
    CompiledRenkuKeyMap, XKB_MOD_LOCK, XKB_MOD_MOD5, XKB_MOD_SHIFT, renku_keycode_to_evdev,
    renku_mods_to_xkb,
};
use crate::shm::ShmAttachment;

/// Listener endpoint for `rsl-gui` (`--unix`, `--tcp`, or `--app-worker` client connect).
#[derive(Clone, Debug)]
pub enum ListenEndpoint {
    Unix(PathBuf),
    Tcp(u16),
    ConnectUnix(PathBuf),
}

enum ClientStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl ClientStream {
    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Unix(s) => Ok(Self::Unix(s.try_clone()?)),
            Self::Tcp(s) => Ok(Self::Tcp(s.try_clone()?)),
        }
    }

    fn shutdown_both(&self) {
        match self {
            Self::Unix(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
            Self::Tcp(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) {
        match self {
            Self::Unix(s) => {
                let _ = s.set_write_timeout(dur);
            }
            Self::Tcp(s) => {
                let _ = s.set_write_timeout(dur);
            }
        }
    }

    fn raw_fd(&self) -> i32 {
        match self {
            Self::Unix(s) => s.as_raw_fd(),
            Self::Tcp(s) => s.as_raw_fd(),
        }
    }
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

enum GuiListener {
    Unix { listener: UnixListener, path: PathBuf },
    Tcp(TcpListener),
}

impl GuiListener {
    fn bind(endpoint: &ListenEndpoint) -> io::Result<Self> {
        match endpoint {
            ListenEndpoint::Unix(path) => {
                let listener = rsl_proto::bind_private_unix_listener(path)?;
                Ok(Self::Unix {
                    listener,
                    path: path.clone(),
                })
            }
            ListenEndpoint::Tcp(port) => {
                let listener = TcpListener::bind(("127.0.0.1", *port))?;
                Ok(Self::Tcp(listener))
            }
            ListenEndpoint::ConnectUnix(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ConnectUnix does not bind a listener",
            )),
        }
    }

    fn local_tcp_port(&self) -> u16 {
        match self {
            Self::Unix { .. } => 0,
            Self::Tcp(l) => l.local_addr().map(|a| a.port()).unwrap_or(0),
        }
    }

    fn accept(&self) -> io::Result<ClientStream> {
        match self {
            Self::Unix { listener, .. } => {
                let (s, _) = listener.accept()?;
                s.set_nonblocking(false)?;
                Ok(ClientStream::Unix(s))
            }
            Self::Tcp(listener) => {
                let (s, _) = listener.accept()?;
                s.set_nonblocking(false)?;
                let _ = s.set_nodelay(true);
                Ok(ClientStream::Tcp(s))
            }
        }
    }
}

impl Drop for GuiListener {
    fn drop(&mut self) {
        if let Self::Unix { path, .. } = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

enum SessionCmd {
    Connected {
        conn_id: u64,
        writer: ClientStream,
    },
    Disconnected {
        conn_id: u64,
        reply: mpsc::SyncSender<()>,
    },
    ShutdownActive,
    SendHostMsg(GuiHostMsg),
    RegisterWindow {
        window_id: u32,
        reply: mpsc::SyncSender<bool>,
    },
    IsWindowOpen {
        window_id: u32,
        reply: mpsc::SyncSender<bool>,
    },
    DestroyWindow {
        window_id: u32,
    },
    GuestClipboardSet {
        text: String,
    },
    SyncKeymap {
        force: bool,
        reply: Option<mpsc::SyncSender<()>>,
    },
    SyncClipboard {
        force: bool,
        only_if_focused: bool,
        reply: Option<mpsc::SyncSender<()>>,
    },
    KeyEvent {
        wid: u32,
        renku_key: i32,
        renku_mods: u32,
        pressed: bool,
        utf8: String,
    },
    Configure {
        wid: u32,
        width: u32,
        height: u32,
        active: bool,
    },
    CloseRequested {
        wid: u32,
        reply: mpsc::SyncSender<bool>,
    },
    SetClipboardEnabled(bool),
    Stop,
}

struct SessionActor {
    backend: Arc<dyn GuiBackend>,
    active_conn: Option<(u64, ClientStream)>,
    keymap_last: String,
    compiled_keymap: CompiledRenkuKeyMap,
    last_synthetic_evdev: Option<u32>,
    clipboard_last: String,
    clipboard_enabled: bool,
    open_windows: HashSet<u32>,
    active_windows: HashSet<u32>,
    close_sent: HashSet<u32>,
}

impl SessionActor {
    fn new(backend: Arc<dyn GuiBackend>) -> Self {
        Self {
            backend,
            active_conn: None,
            keymap_last: String::new(),
            compiled_keymap: CompiledRenkuKeyMap::default(),
            last_synthetic_evdev: None,
            clipboard_last: String::new(),
            clipboard_enabled: true,
            open_windows: HashSet::new(),
            active_windows: HashSet::new(),
            close_sent: HashSet::new(),
        }
    }

    fn send(&mut self, msg: &GuiHostMsg) -> bool {
        let Some((_, ref mut writer)) = self.active_conn else {
            return false;
        };
        write_gui_host_msg(writer, msg).is_ok()
    }

    fn sync_keymap(&mut self, force: bool) {
        let Some(compiled) = self.backend.read_compiled_keymap() else {
            return;
        };
        let xkb = compiled.xkb_keymap.clone();
        if xkb.is_empty() || xkb.len() > MAX_GUI_KEYMAP_LEN {
            return;
        }
        self.compiled_keymap = compiled;
        if !force && self.keymap_last == xkb {
            return;
        }
        self.keymap_last = xkb.clone();
        self.send(&GuiHostMsg::Keymap { xkb_keymap: xkb });
    }

    fn sync_clipboard(&mut self, force: bool) {
        if !self.clipboard_enabled {
            return;
        }
        let Some(text) = self.backend.read_clipboard() else {
            return;
        };
        if text.len() > MAX_GUI_CLIPBOARD_LEN {
            return;
        }
        if !force && self.clipboard_last == text {
            return;
        }
        self.clipboard_last = text.clone();
        self.send(&GuiHostMsg::ClipboardUpdate { text });
    }

    fn handle_key(&mut self, wid: u32, renku_key: i32, renku_mods: u32, pressed: bool, utf8: &str) {
        let xm = renku_mods_to_xkb(renku_mods);
        let evdev = renku_keycode_to_evdev(renku_key);
        if evdev != 0 {
            self.send(&GuiHostMsg::KeyEvent {
                window_id: wid,
                keycode: evdev,
                pressed,
                mods_depressed: xm.depressed,
                mods_latched: xm.latched,
                mods_locked: xm.locked,
            });
            return;
        }

        // Fallback for synthetic input sources (e.g. HaikuRemoteDesktop) that deliver
        // `key == 0` alongside the UTF-8 character in `bytes`/`raw_char`.
        let resolved = if !utf8.is_empty() {
            self.compiled_keymap.resolve_utf8(utf8)
        } else {
            None
        };

        if pressed {
            let Some(stroke) = resolved else {
                return;
            };
            self.last_synthetic_evdev = Some(stroke.evdev);
            let base_depressed = xm.depressed & !(XKB_MOD_SHIFT | XKB_MOD_MOD5);
            let base_locked = xm.locked & !XKB_MOD_LOCK;
            self.send(&GuiHostMsg::KeyEvent {
                window_id: wid,
                keycode: stroke.evdev,
                pressed: true,
                mods_depressed: base_depressed | stroke.layer_depressed,
                mods_latched: 0,
                mods_locked: base_locked | stroke.layer_locked,
            });
        } else {
            let release_evdev = resolved
                .map(|s| s.evdev)
                .or_else(|| self.last_synthetic_evdev.take());
            if let Some(code) = release_evdev {
                if self.last_synthetic_evdev == Some(code) {
                    self.last_synthetic_evdev = None;
                }
                // Restore real host modifiers on release so synthetic Shift/Option never sticks.
                self.send(&GuiHostMsg::KeyEvent {
                    window_id: wid,
                    keycode: code,
                    pressed: false,
                    mods_depressed: xm.depressed,
                    mods_latched: xm.latched,
                    mods_locked: xm.locked,
                });
            }
        }
    }

    fn run(mut self, rx: mpsc::Receiver<SessionCmd>) {
        while let Ok(cmd) = rx.recv() {
            match cmd {
                SessionCmd::Connected { conn_id, writer } => {
                    self.active_conn = Some((conn_id, writer));
                }
                SessionCmd::Disconnected { conn_id, reply } => {
                    if self.active_conn.as_ref().is_some_and(|(id, _)| *id == conn_id) {
                        self.active_conn = None;
                    }
                    self.open_windows.clear();
                    self.active_windows.clear();
                    self.close_sent.clear();
                    self.last_synthetic_evdev = None;
                    let _ = reply.send(());
                }
                SessionCmd::ShutdownActive => {
                    if let Some((_, ref writer)) = self.active_conn {
                        writer.shutdown_both();
                    }
                }
                SessionCmd::SendHostMsg(msg) => {
                    self.send(&msg);
                }
                SessionCmd::RegisterWindow { window_id, reply } => {
                    let allowed = if !self.open_windows.contains(&window_id)
                        && self.open_windows.len() >= MAX_OPEN_WINDOWS
                    {
                        false
                    } else {
                        self.open_windows.insert(window_id);
                        self.close_sent.remove(&window_id);
                        true
                    };
                    let _ = reply.send(allowed);
                }
                SessionCmd::IsWindowOpen { window_id, reply } => {
                    let _ = reply.send(self.open_windows.contains(&window_id));
                }
                SessionCmd::DestroyWindow { window_id } => {
                    self.open_windows.remove(&window_id);
                    self.active_windows.remove(&window_id);
                    self.close_sent.remove(&window_id);
                }
                SessionCmd::GuestClipboardSet { text } => {
                    if self.clipboard_enabled {
                        self.clipboard_last = text.clone();
                        self.backend.write_clipboard(&text);
                    }
                }
                SessionCmd::SyncKeymap { force, reply } => {
                    self.sync_keymap(force);
                    if let Some(r) = reply {
                        let _ = r.send(());
                    }
                }
                SessionCmd::SyncClipboard {
                    force,
                    only_if_focused,
                    reply,
                } => {
                    if !only_if_focused || !self.active_windows.is_empty() {
                        self.sync_clipboard(force);
                    }
                    if let Some(r) = reply {
                        let _ = r.send(());
                    }
                }
                SessionCmd::KeyEvent {
                    wid,
                    renku_key,
                    renku_mods,
                    pressed,
                    utf8,
                } => {
                    self.handle_key(wid, renku_key, renku_mods, pressed, &utf8);
                }
                SessionCmd::Configure {
                    wid,
                    width,
                    height,
                    active,
                } => {
                    if active {
                        self.active_windows.insert(wid);
                    } else {
                        self.active_windows.remove(&wid);
                    }
                    self.send(&GuiHostMsg::WindowConfigure {
                        window_id: wid,
                        width,
                        height,
                        active,
                    });
                    if active {
                        // Sync host clipboard lazily when the user focuses a Linux window.
                        self.sync_clipboard(false);
                    }
                }
                SessionCmd::CloseRequested { wid, reply } => {
                    let already_sent = self.close_sent.contains(&wid);
                    let sent = self.send(&GuiHostMsg::WindowClose { window_id: wid });
                    let allow_close = if !sent || already_sent {
                        self.open_windows.remove(&wid);
                        self.active_windows.remove(&wid);
                        self.close_sent.remove(&wid);
                        true
                    } else {
                        self.close_sent.insert(wid);
                        false
                    };
                    let _ = reply.send(allow_close);
                }
                SessionCmd::SetClipboardEnabled(enabled) => {
                    self.clipboard_enabled = enabled;
                }
                SessionCmd::Stop => {
                    if let Some((_, ref writer)) = self.active_conn {
                        writer.shutdown_both();
                    }
                    self.active_conn = None;
                    break;
                }
            }
        }
    }
}

struct SessionLifecycle {
    pending_shm: Option<ShmAttachment>,
    server_thread: Option<JoinHandle<()>>,
    actor_thread: Option<JoinHandle<()>>,
    app_workers_shm: Option<Option<PathBuf>>,
}

/// Core `rsl-gui` host session coordinating the native `GuiBackend` and the guest Wayland bridge.
pub struct GuiSession {
    endpoint: ListenEndpoint,
    bound_tcp_port: std::sync::atomic::AtomicU16,
    backend: Arc<dyn GuiBackend>,
    cmd_tx: mpsc::SyncSender<SessionCmd>,
    active_shutdown: Mutex<Option<ClientStream>>,
    screen_w: AtomicU32,
    screen_h: AtomicU32,
    stop: AtomicBool,
    lifecycle: Mutex<SessionLifecycle>,
    scanout_sock_override: Option<PathBuf>,
    video_scanouts: Option<Arc<VideoScanoutRegistry>>,
}

impl GuiSession {
    #[must_use]
    pub fn new(
        endpoint: ListenEndpoint,
        shm: ShmAttachment,
        backend: Arc<dyn GuiBackend>,
    ) -> Arc<Self> {
        Self::new_with_options(endpoint, shm, backend, None, None)
    }

    #[must_use]
    pub fn new_with_video_scanouts(
        endpoint: ListenEndpoint,
        shm: ShmAttachment,
        backend: Arc<dyn GuiBackend>,
        video_scanouts: Arc<VideoScanoutRegistry>,
    ) -> Arc<Self> {
        Self::new_with_options(endpoint, shm, backend, None, Some(video_scanouts))
    }

    #[cfg(test)]
    #[must_use]
    fn new_with_scanout_sock(
        endpoint: ListenEndpoint,
        shm: ShmAttachment,
        backend: Arc<dyn GuiBackend>,
        scanout_sock_override: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::new_with_options(endpoint, shm, backend, scanout_sock_override, None)
    }

    #[must_use]
    fn new_with_options(
        endpoint: ListenEndpoint,
        shm: ShmAttachment,
        backend: Arc<dyn GuiBackend>,
        scanout_sock_override: Option<PathBuf>,
        video_scanouts: Option<Arc<VideoScanoutRegistry>>,
    ) -> Arc<Self> {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<SessionCmd>(512);
        let actor_backend = Arc::clone(&backend);
        let actor_thread = thread::Builder::new()
            .name("rsl-gui-state".into())
            .spawn(move || {
                SessionActor::new(actor_backend).run(cmd_rx);
            })
            .ok();
        Arc::new(Self {
            endpoint,
            bound_tcp_port: std::sync::atomic::AtomicU16::new(0),
            backend,
            cmd_tx,
            active_shutdown: Mutex::new(None),
            screen_w: AtomicU32::new(1920),
            screen_h: AtomicU32::new(1080),
            stop: AtomicBool::new(false),
            lifecycle: Mutex::new(SessionLifecycle {
                pending_shm: Some(shm),
                server_thread: None,
                actor_thread,
                app_workers_shm: None,
            }),
            scanout_sock_override,
            video_scanouts,
        })
    }

    pub fn set_clipboard_enabled(&self, enabled: bool) {
        let _ = self.cmd_tx.send(SessionCmd::SetClipboardEnabled(enabled));
    }

    /// Enable per-Linux-app child worker teams so each distinct Linux application
    /// appears as its own Deskbar entry with its own icon and active tab title.
    pub fn enable_app_workers(&self, shm_area_file: Option<PathBuf>) {
        if let Ok(mut lc) = self.lifecycle.lock() {
            lc.app_workers_shm = Some(shm_area_file);
        }
    }

    /// Start the background listener/worker thread (called from `on_ready` or directly in tests).
    pub fn start_server(self: &Arc<Self>) -> io::Result<()> {
        let shm = self
            .lifecycle
            .lock()
            .ok()
            .and_then(|mut lc| lc.pending_shm.take())
            .unwrap_or_else(|| ShmAttachment::new(None));
        if let ListenEndpoint::ConnectUnix(ref path) = self.endpoint {
            let stream = UnixStream::connect(path)?;
            let session = Arc::clone(self);
            let handle = thread::Builder::new()
                .name("rsl-gui-worker".into())
                .spawn(move || session.worker_loop(stream, shm))
                .map_err(io::Error::other)?;
            if let Ok(mut lc) = self.lifecycle.lock() {
                lc.server_thread = Some(handle);
            }
            return Ok(());
        }
        let listener = GuiListener::bind(&self.endpoint)?;
        self.bound_tcp_port
            .store(listener.local_tcp_port(), Ordering::Release);
        let session = Arc::clone(self);
        let handle = thread::Builder::new()
            .name("rsl-gui-srv".into())
            .spawn(move || session.server_loop(listener, shm))
            .map_err(io::Error::other)?;
        if let Ok(mut lc) = self.lifecycle.lock() {
            lc.server_thread = Some(handle);
        }
        Ok(())
    }

    /// Signal stop, interrupt active client socket, and join the listener and state actor threads.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        match &self.endpoint {
            ListenEndpoint::Unix(path) => {
                let _ = UnixStream::connect(path);
            }
            ListenEndpoint::ConnectUnix(_) => {}
            ListenEndpoint::Tcp(port) => {
                let p = self.bound_tcp_port.load(Ordering::Acquire);
                let target = if p != 0 { p } else { *port };
                if target != 0 {
                    let _ = TcpStream::connect(("127.0.0.1", target));
                }
            }
        }
        if let Ok(mut slot) = self.active_shutdown.lock()
            && let Some(stream) = slot.take()
        {
            // Shut down the cloned active client stream directly (holding a live OwnedFd so
            // POSIX fd reuse is impossible) without blocking on `SessionActor`.
            stream.shutdown_both();
        }
        let _ = self.cmd_tx.try_send(SessionCmd::ShutdownActive);
        let server_h = self
            .lifecycle
            .lock()
            .ok()
            .and_then(|mut lc| lc.server_thread.take());
        if let Some(h) = server_h {
            let _ = h.join();
        }
        let _ = self.cmd_tx.send(SessionCmd::Stop);
        let actor_h = self
            .lifecycle
            .lock()
            .ok()
            .and_then(|mut lc| lc.actor_thread.take());
        if let Some(h) = actor_h {
            let _ = h.join();
        }
    }

    fn server_loop(self: Arc<Self>, listener: GuiListener, mut shm: ShmAttachment) {
        let mut next_conn_id = 1u64;
        while !self.stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok(stream) => {
                    if self.stop.load(Ordering::SeqCst) {
                        drop(stream);
                        break;
                    }
                    let conn_id = next_conn_id;
                    next_conn_id = next_conn_id.wrapping_add(1).max(1);
                    let rcvbuf: libc::c_int = 262_144;
                    unsafe {
                        libc::setsockopt(
                            stream.raw_fd(),
                            libc::SOL_SOCKET,
                            libc::SO_RCVBUF,
                            (&rcvbuf as *const libc::c_int).cast(),
                            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                        );
                    }
                    if let Ok(shutdown_clone) = stream.try_clone()
                        && let Ok(mut slot) = self.active_shutdown.lock()
                    {
                        *slot = Some(shutdown_clone);
                    }
                    self.handle_connection(conn_id, stream, &mut shm);
                    if let Ok(mut slot) = self.active_shutdown.lock() {
                        *slot = None;
                    }
                    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                    if self
                        .cmd_tx
                        .send(SessionCmd::Disconnected {
                            conn_id,
                            reply: reply_tx,
                        })
                        .is_ok()
                    {
                        let _ = reply_rx.recv();
                    }
                    self.backend.destroy_all_windows();
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    fn worker_loop(self: Arc<Self>, raw_stream: UnixStream, mut shm: ShmAttachment) {
        let stream = ClientStream::Unix(raw_stream);
        let rcvbuf: libc::c_int = 262_144;
        unsafe {
            libc::setsockopt(
                stream.raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&rcvbuf as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        if let Ok(shutdown_clone) = stream.try_clone()
            && let Ok(mut slot) = self.active_shutdown.lock()
        {
            *slot = Some(shutdown_clone);
        }
        self.handle_connection(1, stream, &mut shm);
        if let Ok(mut slot) = self.active_shutdown.lock() {
            *slot = None;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .cmd_tx
            .send(SessionCmd::Disconnected {
                conn_id: 1,
                reply: reply_tx,
            })
            .is_ok()
        {
            let _ = reply_rx.recv();
        }
        self.backend.destroy_all_windows();
        self.backend.quit();
    }

    fn handle_connection(&self, conn_id: u64, mut stream: ClientStream, shm: &mut ShmAttachment) {
        match read_gui_guest_msg(&mut stream) {
            Ok(GuiGuestMsg::Hello { version }) if version == GUI_PROTOCOL_VERSION => {}
            _ => return,
        }

        let ack = GuiHostMsg::HelloAck {
            version: GUI_PROTOCOL_VERSION,
            ok: true,
            screen_width: self.screen_w.load(Ordering::Acquire),
            screen_height: self.screen_h.load(Ordering::Acquire),
        };
        if write_gui_host_msg(&mut stream, &ack).is_err() {
            return;
        }
        let Ok(writer) = stream.try_clone() else {
            return;
        };
        writer.set_write_timeout(Some(Duration::from_secs(2)));
        let _ = self.cmd_tx.send(SessionCmd::Connected { conn_id, writer });
        let _ = self.cmd_tx.send(SessionCmd::SyncKeymap {
            force: true,
            reply: None,
        });
        let theme_scheme = self.backend.read_theme_color_scheme();
        if theme_scheme != rsl_proto::gui::THEME_NO_PREFERENCE {
            let _ = self
                .cmd_tx
                .send(SessionCmd::SendHostMsg(GuiHostMsg::ThemeUpdate {
                    color_scheme: theme_scheme,
                }));
        }
        // Do NOT push host clipboard unconditionally on connect; push lazily once a Linux window
        // actually gains focus (`on_configure(..., active: true)`) so a disconnected/reconnecting
        // guest cannot snoop native host clipboard contents without a focused Linux window.

        let attached_shm = shm.try_attach();
        let _ = self
            .cmd_tx
            .send(SessionCmd::SendHostMsg(GuiHostMsg::FrameAck {
                window_id: 0,
                seq: attached_shm as u32,
            }));

        let dmabuf_env = std::env::var("RENKU_RSL_DMABUF").ok();
        let dmabuf_disabled = dmabuf_env.as_deref() == Some("0");
        let dmabuf_force = dmabuf_env.as_deref() == Some("force");
        let mut scanout_client =
            VenusScanoutClient::new(self.scanout_sock_override.clone(), dmabuf_force);
        let dmabuf_enabled = !dmabuf_disabled
            && self.backend.supports_3d_overlay()
            && scanout_client.is_available();
        if dmabuf_enabled {
            let _ = self
                .cmd_tx
                .send(SessionCmd::SendHostMsg(GuiHostMsg::DmabufCap {
                    enabled: true,
                }));
        }

        let mut app_mux: Option<crate::app_mux::AppWorkerMux> = self
            .lifecycle
            .lock()
            .ok()
            .and_then(|lc| lc.app_workers_shm.clone())
            .map(|shm_file| {
                let tx = self.cmd_tx.clone();
                let relay: crate::app_mux::HostMsgRelay = Arc::new(move |host_msg| {
                    let sync_clip = matches!(
                        host_msg,
                        GuiHostMsg::WindowConfigure { active: true, .. }
                    );
                    let _ = tx.send(SessionCmd::SendHostMsg(host_msg));
                    if sync_clip {
                        let _ = tx.send(SessionCmd::SyncClipboard {
                            force: false,
                            only_if_focused: false,
                            reply: None,
                        });
                    }
                });
                crate::app_mux::AppWorkerMux::new(
                    Arc::new(crate::app_mux::ProcessWorkerSpawner::current_exe()),
                    shm_file,
                    relay,
                )
            });

        let mut reader = std::io::BufReader::with_capacity(4096, stream);
        while !self.stop.load(Ordering::SeqCst) {
            let msg = match read_gui_guest_msg(&mut reader) {
                Ok(m) => m,
                Err(_) => break,
            };
            if let Some(ref mut mux) = app_mux {
                match &msg {
                    GuiGuestMsg::WindowCreate { window_id, .. } => {
                        if *window_id == 0 {
                            continue;
                        }
                        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                        let allowed = self
                            .cmd_tx
                            .send(SessionCmd::RegisterWindow {
                                window_id: *window_id,
                                reply: reply_tx,
                            })
                            .is_ok()
                            && reply_rx.recv().unwrap_or(false);
                        if !allowed {
                            continue;
                        }
                        if mux.dispatch_guest_msg(&msg).unwrap_or(false) {
                            continue;
                        }
                        // Fallback to local backend if worker spawn failed:
                        if let GuiGuestMsg::WindowCreate {
                            window_id,
                            width,
                            height,
                            title,
                            ..
                        } = msg
                        {
                            self.backend.create_window(window_id, width, height, &title);
                        }
                        continue;
                    }
                    GuiGuestMsg::WindowDestroy { window_id } => {
                        if mux.has_window(*window_id) {
                            let _ = self.cmd_tx.send(SessionCmd::DestroyWindow {
                                window_id: *window_id,
                            });
                            let _ = mux.dispatch_guest_msg(&msg);
                            continue;
                        }
                    }
                    GuiGuestMsg::WindowTitle { window_id, .. }
                    | GuiGuestMsg::WindowIcon { window_id, .. }
                    | GuiGuestMsg::WindowFrame { window_id, .. }
                    | GuiGuestMsg::WindowFrameShm { window_id, .. }
                    | GuiGuestMsg::WindowFrameDmabuf { window_id, .. }
                    | GuiGuestMsg::CursorShape { window_id, .. }
                    | GuiGuestMsg::WindowActivate { window_id } => {
                        if mux.has_window(*window_id) {
                            if let GuiGuestMsg::WindowIcon { png_bytes, .. } = &msg
                                && !has_valid_png_signature(png_bytes)
                            {
                                continue;
                            }
                            let _ = mux.dispatch_guest_msg(&msg);
                            continue;
                        }
                    }
                    GuiGuestMsg::Hello { .. } | GuiGuestMsg::ClipboardSet { .. } => {}
                }
            }
            match msg {
                GuiGuestMsg::Hello { .. } => {}
                GuiGuestMsg::WindowCreate {
                    window_id,
                    width,
                    height,
                    title,
                    ..
                } => {
                    if window_id == 0 {
                        continue;
                    }
                    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                    let allowed = self
                        .cmd_tx
                        .send(SessionCmd::RegisterWindow {
                            window_id,
                            reply: reply_tx,
                        })
                        .is_ok()
                        && reply_rx.recv().unwrap_or(false);
                    if !allowed {
                        continue;
                    }
                    self.backend.create_window(window_id, width, height, &title);
                }
                GuiGuestMsg::WindowTitle { window_id, title } => {
                    self.backend.set_title(window_id, &title);
                }
                GuiGuestMsg::WindowIcon {
                    window_id,
                    png_bytes,
                    ..
                } => {
                    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                    let known = self
                        .cmd_tx
                        .send(SessionCmd::IsWindowOpen {
                            window_id,
                            reply: reply_tx,
                        })
                        .is_ok()
                        && reply_rx.recv().unwrap_or(false);
                    if known && has_valid_png_signature(&png_bytes) {
                        self.backend.set_window_icon(window_id, &png_bytes);
                    }
                }
                GuiGuestMsg::WindowFrame {
                    window_id,
                    buf_width,
                    buf_height,
                    damage_x,
                    damage_y,
                    damage_w,
                    damage_h,
                    stride,
                    pixels,
                } => {
                    self.backend.blit_window(
                        window_id,
                        BlitRect {
                            buf_w: buf_width,
                            buf_h: buf_height,
                            dx: damage_x,
                            dy: damage_y,
                            dw: damage_w,
                            dh: damage_h,
                            stride,
                        },
                        &pixels,
                    );
                    let _ = self
                        .cmd_tx
                        .send(SessionCmd::SendHostMsg(GuiHostMsg::FrameAck {
                            window_id,
                            seq: 0,
                        }));
                }
                GuiGuestMsg::WindowFrameShm {
                    window_id,
                    buf_width,
                    buf_height,
                    damage_x,
                    damage_y,
                    damage_w,
                    damage_h,
                    stride,
                    shm_offset,
                    seq,
                } => {
                    std::sync::atomic::fence(Ordering::Acquire);
                    let copy_len = (stride as usize).checked_mul(damage_h as usize);
                    if let Some(len) = copy_len
                        && len > 0
                        && len <= MAX_SHM_COPY_BYTES
                    {
                        let rect = BlitRect {
                            buf_w: buf_width,
                            buf_h: buf_height,
                            dx: damage_x,
                            dy: damage_y,
                            dw: damage_w,
                            dh: damage_h,
                            stride,
                        };
                        // Coalesce multi-strip IVSHMEM frames into a single app_server Flush()
                        // whenever the next queued message in our read buffer is another
                        // WindowFrameShm strip for the same window.
                        let flush = !has_queued_shm_for_window(reader.buffer(), window_id);
                        let _ = shm.with_raw_range(shm_offset as usize, len, |ptr, n| {
                            // SAFETY: `with_raw_range` bounds-checked `[shm_offset..shm_offset+len]`
                            // against the mapped IVSHMEM area, and `shm` is exclusively owned by
                            // `server_loop` for the duration of the blit.
                            unsafe {
                                self.backend.blit_window_raw(window_id, rect, ptr, n, flush);
                            }
                        });
                    }
                    let _ = self
                        .cmd_tx
                        .send(SessionCmd::SendHostMsg(GuiHostMsg::FrameAck {
                            window_id,
                            seq,
                        }));
                }
                GuiGuestMsg::WindowFrameDmabuf {
                    window_id,
                    res_id,
                    buf_width,
                    buf_height,
                    stride,
                    drm_format,
                    flags: _wl_flags,
                    seq,
                } => {
                    // Map DRM FourCC to RenkuOS app_server overlay format bit:
                    // kOverlayFlagFormatRGBA8888 = (1 << 3) for AB24/XB24; 0 for AR24/XR24.
                    const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;
                    const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;
                    let overlay_flags = if drm_format == DRM_FORMAT_ABGR8888
                        || drm_format == DRM_FORMAT_XBGR8888
                    {
                        1u32 << 3
                    } else {
                        0u32
                    };
                    if let Some(entry) = self
                        .video_scanouts
                        .as_ref()
                        .and_then(|reg| reg.lookup(res_id))
                    {
                        let _ = self.backend.set_window_3d_overlay(
                            window_id,
                            entry.venus_scanout_token,
                            entry.width,
                            entry.height,
                            overlay_flags,
                        );
                    } else if let Some(tok) = scanout_client.resolve_scanout_token(
                        res_id, buf_width, buf_height, stride, drm_format,
                    ) {
                        let _ = self.backend.set_window_3d_overlay(
                            window_id, tok, buf_width, buf_height, overlay_flags,
                        );
                    }
                    let _ = self
                        .cmd_tx
                        .send(SessionCmd::SendHostMsg(GuiHostMsg::FrameAck {
                            window_id,
                            seq,
                        }));
                }
                GuiGuestMsg::WindowDestroy { window_id } => {
                    let _ = self.cmd_tx.send(SessionCmd::DestroyWindow { window_id });
                    self.backend.destroy_window(window_id);
                }
                GuiGuestMsg::ClipboardSet { text } => {
                    let _ = self.cmd_tx.send(SessionCmd::GuestClipboardSet { text });
                }
                GuiGuestMsg::CursorShape { window_id, shape } => {
                    self.backend.set_cursor_shape(window_id, shape);
                }
                GuiGuestMsg::WindowActivate { window_id } => {
                    self.backend.activate_window(window_id);
                }
            }
        }
    }

    pub fn sync_host_keymap(&self, force: bool) {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .cmd_tx
            .send(SessionCmd::SyncKeymap {
                force,
                reply: Some(reply_tx),
            })
            .is_ok()
        {
            let _ = reply_rx.recv();
        }
    }

    pub fn sync_host_clipboard(&self, force: bool) {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .cmd_tx
            .send(SessionCmd::SyncClipboard {
                force,
                only_if_focused: false,
                reply: Some(reply_tx),
            })
            .is_ok()
        {
            let _ = reply_rx.recv();
        }
    }
}

impl GuiEventHandler for Arc<GuiSession> {
    fn on_ready(&self, screen_w: u32, screen_h: u32) {
        self.screen_w.store(screen_w.max(640), Ordering::Release);
        self.screen_h.store(screen_h.max(480), Ordering::Release);
        if let Err(e) = self.start_server() {
            eprintln!("rsl-gui: failed to start listener: {e}");
            self.backend.quit();
        }
    }

    fn on_pointer_enter(&self, wid: u32, x: f32, y: f32) {
        let _ = self
            .cmd_tx
            .try_send(SessionCmd::SendHostMsg(GuiHostMsg::PointerEnter {
                window_id: wid,
                x,
                y,
            }));
    }

    fn on_pointer_leave(&self, wid: u32, _x: f32, _y: f32) {
        let _ = self
            .cmd_tx
            .try_send(SessionCmd::SendHostMsg(GuiHostMsg::PointerLeave {
                window_id: wid,
            }));
    }

    fn on_pointer_motion(&self, wid: u32, x: f32, y: f32) {
        let _ = self
            .cmd_tx
            .try_send(SessionCmd::SendHostMsg(GuiHostMsg::PointerMotion {
                window_id: wid,
                x,
                y,
            }));
    }

    fn on_pointer_wheel(&self, wid: u32, dx: f32, dy: f32) {
        let _ = self
            .cmd_tx
            .try_send(SessionCmd::SendHostMsg(GuiHostMsg::PointerWheel {
                window_id: wid,
                dx,
                dy,
            }));
    }

    fn on_file_drop(&self, wid: u32, x: f32, y: f32, uris: String) {
        let _ = self
            .cmd_tx
            .send(SessionCmd::SendHostMsg(GuiHostMsg::FileDrop {
                window_id: wid,
                x,
                y,
                uris,
            }));
    }

    fn on_pointer_button(&self, wid: u32, linux_btn: u32, pressed: bool) {
        let _ = self
            .cmd_tx
            .send(SessionCmd::SendHostMsg(GuiHostMsg::PointerButton {
                window_id: wid,
                button: linux_btn,
                pressed,
            }));
    }

    fn on_key(&self, wid: u32, renku_key: i32, renku_mods: u32, pressed: bool, utf8: &str) {
        let _ = self.cmd_tx.send(SessionCmd::KeyEvent {
            wid,
            renku_key,
            renku_mods,
            pressed,
            utf8: utf8.to_owned(),
        });
    }

    fn on_configure(&self, wid: u32, width: u32, height: u32, active: bool) {
        let _ = self.cmd_tx.send(SessionCmd::Configure {
            wid,
            width,
            height,
            active,
        });
    }

    fn on_close_requested(&self, wid: u32) -> bool {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .cmd_tx
            .send(SessionCmd::CloseRequested {
                wid,
                reply: reply_tx,
            })
            .is_ok()
        {
            reply_rx.recv().unwrap_or(true)
        } else {
            true
        }
    }

    fn on_keymap_changed(&self) {
        let _ = self.cmd_tx.send(SessionCmd::SyncKeymap {
            force: false,
            reply: None,
        });
    }

    fn on_clipboard_changed(&self) {
        // Only push background host clipboard changes when a Linux window is actively focused,
        // preventing passive clipboard snooping while the user works in native RenkuOS apps.
        let _ = self.cmd_tx.send(SessionCmd::SyncClipboard {
            force: false,
            only_if_focused: true,
            reply: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{RENKU_CONTROL_KEY, RENKU_SHIFT_KEY, XKB_MOD_CTRL, XKB_MOD_SHIFT};
    use rsl_proto::gui::{read_gui_host_msg, write_gui_guest_msg};
    use std::time::Instant;

    type OverlayCall = (u32, u32, u32, u32, u32);

    #[derive(Default)]
    struct MockBackend {
        created: Mutex<Vec<(u32, u32, u32, String)>>,
        icons: Mutex<Vec<(u32, Vec<u8>)>>,
        blits: Mutex<Vec<(u32, BlitRect, Vec<u8>)>>,
        overlays: Mutex<Vec<OverlayCall>>,
        enable_3d_overlay: bool,
        destroyed: Mutex<Vec<u32>>,
        clipboard: Mutex<Option<String>>,
        keymap: Mutex<Option<CompiledRenkuKeyMap>>,
        cursor_shapes: Mutex<Vec<(u32, u32)>>,
        activated: Mutex<Vec<u32>>,
        theme_scheme: u32,
    }

    impl GuiBackend for MockBackend {
        fn create_window(&self, wid: u32, width: u32, height: u32, title: &str) {
            self.created
                .lock()
                .unwrap()
                .push((wid, width, height, title.to_owned()));
        }
        fn set_title(&self, _wid: u32, _title: &str) {}
        fn set_window_icon(&self, wid: u32, png_bytes: &[u8]) {
            self.icons.lock().unwrap().push((wid, png_bytes.to_vec()));
        }
        fn set_cursor_shape(&self, wid: u32, shape: u32) {
            self.cursor_shapes.lock().unwrap().push((wid, shape));
        }
        fn activate_window(&self, wid: u32) {
            self.activated.lock().unwrap().push(wid);
        }
        fn read_theme_color_scheme(&self) -> u32 {
            self.theme_scheme
        }
        fn supports_3d_overlay(&self) -> bool {
            self.enable_3d_overlay
        }
        fn set_window_3d_overlay(
            &self,
            wid: u32,
            scanout_token: u32,
            src_w: u32,
            src_h: u32,
            flags: u32,
        ) -> bool {
            self.overlays
                .lock()
                .unwrap()
                .push((wid, scanout_token, src_w, src_h, flags));
            true
        }
        fn blit_window(&self, wid: u32, rect: BlitRect, pixels: &[u8]) {
            let need = (rect.stride as usize) * (rect.dh as usize);
            self.blits
                .lock()
                .unwrap()
                .push((wid, rect, pixels[..need.min(pixels.len())].to_vec()));
        }
        fn destroy_window(&self, wid: u32) {
            self.destroyed.lock().unwrap().push(wid);
        }
        fn destroy_all_windows(&self) {}
        fn read_clipboard(&self) -> Option<String> {
            self.clipboard.lock().unwrap().clone()
        }
        fn write_clipboard(&self, text: &str) {
            *self.clipboard.lock().unwrap() = Some(text.to_owned());
        }
        fn read_xkb_keymap(&self) -> Option<String> {
            self.keymap
                .lock()
                .unwrap()
                .as_ref()
                .map(|c| c.xkb_keymap.clone())
        }
        fn read_compiled_keymap(&self) -> Option<CompiledRenkuKeyMap> {
            self.keymap.lock().unwrap().clone()
        }
        fn quit(&self) {}
    }

    #[test]
    fn test_session_ivshmem_frame_ack_keymap_clipboard_and_double_close() {
        let sock = std::env::temp_dir().join(format!(
            "rsl-gui-sess-{}-{}.sock",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let mock = Arc::new(MockBackend::default());
        let mut rev = std::collections::HashMap::new();
        rev.insert(
            "2".into(),
            crate::keymap::SyntheticKeyStroke {
                evdev: 3,
                layer_depressed: XKB_MOD_SHIFT,
                layer_locked: 0,
            },
        );
        *mock.keymap.lock().unwrap() = Some(CompiledRenkuKeyMap {
            xkb_keymap: "xkb_keymap { /* test */ };".into(),
            reverse_map: rev,
        });
        *mock.clipboard.lock().unwrap() = Some("Initial RenkuOS Clip".into());

        let mut shm_backing = vec![0u8; 8192];
        shm_backing[4096..4096 + 16].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xFF].repeat(4));

        let session = GuiSession::new(
            ListenEndpoint::Unix(sock.clone()),
            ShmAttachment::from_test_bytes(shm_backing),
            Arc::clone(&mock) as Arc<dyn GuiBackend>,
        );
        session.on_ready(1440, 900);

        // Wait briefly for listener bind
        let mut client = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        };

        // 1) Hello -> HelloAck + Keymap + FrameAck(0, 8192)
        //    (host clipboard is NOT pushed until a Linux window gains focus).
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::Hello {
                version: GUI_PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::HelloAck {
                version: GUI_PROTOCOL_VERSION,
                ok: true,
                screen_width: 1440,
                screen_height: 900,
            }
        );
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::Keymap {
                xkb_keymap: "xkb_keymap { /* test */ };".into(),
            }
        );
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::FrameAck {
                window_id: 0,
                seq: 8192,
            }
        );

        // Background clipboard change while unfocused must NOT be pushed to guest.
        session.on_clipboard_changed();
        // Focusing window 7 triggers WindowConfigure + lazy ClipboardUpdate.
        session.on_configure(7, 2, 2, true);
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::WindowConfigure {
                window_id: 7,
                width: 2,
                height: 2,
                active: true,
            }
        );
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::ClipboardUpdate {
                text: "Initial RenkuOS Clip".into(),
            }
        );

        // 2) WindowCreate + WindowIcon + WindowFrameShm -> blits from SHM offset 4096 + returns FrameAck(7, 42)
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::WindowCreate {
                window_id: 7,
                width: 2,
                height: 2,
                title: "Chrome".into(),
                app_id: "chrome".into(),
            },
        )
        .unwrap();
        let fake_png = b"\x89PNG\r\n\x1a\nchrome-icon".to_vec();
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::WindowIcon {
                window_id: 7,
                app_id: "google-chrome".into(),
                png_bytes: fake_png.clone(),
            },
        )
        .unwrap();
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::WindowFrameShm {
                window_id: 7,
                buf_width: 2,
                buf_height: 2,
                damage_x: 0,
                damage_y: 0,
                damage_w: 2,
                damage_h: 2,
                stride: 8,
                shm_offset: 4096,
                seq: 42,
            },
        )
        .unwrap();
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::FrameAck {
                window_id: 7,
                seq: 42,
            }
        );
        assert_eq!(mock.created.lock().unwrap().len(), 1);
        assert_eq!(mock.icons.lock().unwrap().as_slice(), &[(7, fake_png)]);
        let blits = mock.blits.lock().unwrap();
        assert_eq!(blits.len(), 1);
        assert_eq!(blits[0].2, [0xAA, 0xBB, 0xCC, 0xFF].repeat(4));
        drop(blits);

        // 3) Guest ClipboardSet updates RenkuOS clipboard & suppresses echo on on_clipboard_changed()
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::ClipboardSet {
                text: "From Linux".into(),
            },
        )
        .unwrap();
        // Send a key event after brief sync so we know ClipboardSet was processed
        for _ in 0..50 {
            if mock.clipboard.lock().unwrap().as_deref() == Some("From Linux") {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(mock.clipboard.lock().unwrap().as_deref(), Some("From Linux"));
        session.on_clipboard_changed(); // MUST be suppressed (no echo!)
        session.on_key(7, 0x3c, RENKU_SHIFT_KEY | RENKU_CONTROL_KEY, true, "A");
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::KeyEvent {
                window_id: 7,
                keycode: 30,
                pressed: true,
                mods_depressed: XKB_MOD_SHIFT | XKB_MOD_CTRL,
                mods_latched: 0,
                mods_locked: 0,
            }
        );

        // 3b) Synthetic remote-desktop input (key == 0, bytes = "2", mods = 0 on French AZERTY):
        //     synthesizes evdev 3 + XKB_MOD_SHIFT on press and restores mods = 0 on release.
        session.on_key(7, 0, 0, true, "2");
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::KeyEvent {
                window_id: 7,
                keycode: 3,
                pressed: true,
                mods_depressed: XKB_MOD_SHIFT,
                mods_latched: 0,
                mods_locked: 0,
            }
        );
        session.on_key(7, 0, 0, false, "");
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::KeyEvent {
                window_id: 7,
                keycode: 3,
                pressed: false,
                mods_depressed: 0,
                mods_latched: 0,
                mods_locked: 0,
            }
        );

        // 4) Double close request: first returns false (wait for guest), second returns true (allow BWindow close)
        assert!(!session.on_close_requested(7));
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::WindowClose { window_id: 7 }
        );
        assert!(session.on_close_requested(7));
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::WindowClose { window_id: 7 }
        );

        drop(client);
        session.stop();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn test_has_queued_shm_for_window_lookahead() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&41u32.to_le_bytes());
        buf.push(rsl_proto::gui::TAG_GUI_WINDOW_FRAME_SHM);
        buf.extend_from_slice(&7u32.to_le_bytes());
        assert!(has_queued_shm_for_window(&buf, 7));
        assert!(!has_queued_shm_for_window(&buf, 8));
        assert!(!has_queued_shm_for_window(&buf[..8], 7));
        buf[4] = rsl_proto::gui::TAG_GUI_WINDOW_TITLE;
        assert!(!has_queued_shm_for_window(&buf, 7));
    }

    #[test]
    fn test_window_icon_rejects_non_png_signatures() {
        assert!(!has_valid_png_signature(b""));
        assert!(!has_valid_png_signature(b"\x89PNG"));
        assert!(!has_valid_png_signature(b"BM\x36\x00\x00\x00\x00\x00\x00\x00")); // BMP
        assert!(!has_valid_png_signature(b"GIF89a\x01\x00\x01\x00")); // GIF
        assert!(!has_valid_png_signature(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>")); // SVG
        assert!(has_valid_png_signature(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"));
    }

    #[test]
    fn test_session_dmabuf_cap_and_window_frame_dmabuf() {
        let nanos = Instant::now().elapsed().as_nanos();
        let gui_sock = std::env::temp_dir().join(format!(
            "rsl-gui-dmabuf-{}-{}.sock",
            std::process::id(),
            nanos
        ));
        let scanout_sock = std::env::temp_dir().join(format!(
            "rsl-gui-scanout-{}-{}.sock",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_file(&scanout_sock);
        let scanout_listener = UnixListener::bind(&scanout_sock).unwrap();
        let scanout_thread = thread::spawn(move || {
            if let Ok((mut s, _)) = scanout_listener.accept() {
                let mut req = [0u8; 24];
                while s.read_exact(&mut req).is_ok() {
                    let res_id = u32::from_le_bytes([req[0], req[1], req[2], req[3]]);
                    let pid = u32::from_le_bytes([req[20], req[21], req[22], req[23]]);
                    assert_eq!(pid, std::process::id());
                    let mut rsp = [0u8; 8];
                    rsp[0..4].copy_from_slice(&0i32.to_le_bytes());
                    rsp[4..8].copy_from_slice(&(0x9000 + res_id).to_le_bytes());
                    if s.write_all(&rsp).is_err() {
                        break;
                    }
                }
            }
        });

        let mock = Arc::new(MockBackend {
            enable_3d_overlay: true,
            ..Default::default()
        });
        let session = GuiSession::new_with_scanout_sock(
            ListenEndpoint::Unix(gui_sock.clone()),
            ShmAttachment::from_test_bytes(vec![0u8; 4096]),
            Arc::clone(&mock) as Arc<dyn GuiBackend>,
            Some(scanout_sock.clone()),
        );
        session.on_ready(1440, 900);

        let mut client = loop {
            match UnixStream::connect(&gui_sock) {
                Ok(s) => break s,
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        };

        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::Hello {
                version: GUI_PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::HelloAck {
                version: GUI_PROTOCOL_VERSION,
                ok: true,
                screen_width: 1440,
                screen_height: 900,
            }
        );
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::FrameAck {
                window_id: 0,
                seq: 4096,
            }
        );
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::DmabufCap { enabled: true }
        );

        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::WindowCreate {
                window_id: 3,
                width: 1024,
                height: 768,
                title: "Chrome".into(),
                app_id: "chrome".into(),
            },
        )
        .unwrap();
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::WindowFrameDmabuf {
                window_id: 3,
                res_id: 55,
                buf_width: 1024,
                buf_height: 768,
                stride: 4096,
                drm_format: 0x3432_5258,
                flags: 1,
                seq: 99,
            },
        )
        .unwrap();
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::FrameAck {
                window_id: 3,
                seq: 99,
            }
        );
        assert_eq!(
            mock.overlays.lock().unwrap().as_slice(),
            &[(3, 0x9000 + 55, 1024, 768, 0)]
        );

        drop(client);
        session.stop();
        let _ = scanout_thread.join();
        let _ = std::fs::remove_file(&gui_sock);
        let _ = std::fs::remove_file(&scanout_sock);
    }

    #[test]
    fn test_session_zero_readback_video_scanout_token_overlay_and_forgery_rejection() {
        let dir = std::env::temp_dir();
        let gui_sock = dir.join(format!("rsl-gui-vscan-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&gui_sock);

        let reg = Arc::new(VideoScanoutRegistry::new());
        let minted = reg.mint(1, 0xBEEF, 1920, 1080, 1);

        let mock = Arc::new(MockBackend {
            enable_3d_overlay: true,
            ..Default::default()
        });
        let session = GuiSession::new_with_video_scanouts(
            ListenEndpoint::Unix(gui_sock.clone()),
            ShmAttachment::new(None),
            Arc::clone(&mock) as Arc<dyn GuiBackend>,
            Arc::clone(&reg),
        );
        session.on_ready(1920, 1080);

        let mut client = loop {
            match UnixStream::connect(&gui_sock) {
                Ok(s) => break s,
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        };
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::Hello {
                version: GUI_PROTOCOL_VERSION,
            },
        )
        .unwrap();
        let _ = read_gui_host_msg(&mut client).unwrap(); // HelloAck
        let _ = read_gui_host_msg(&mut client).unwrap(); // FrameAck(0)

        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::WindowCreate {
                window_id: 9,
                width: 1920,
                height: 1080,
                title: "Video".into(),
                app_id: "video".into(),
            },
        )
        .unwrap();
        // Valid host-minted token presents directly to set_window_3d_overlay with raw Venus token 0xBEEF
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::WindowFrameDmabuf {
                window_id: 9,
                res_id: minted,
                buf_width: 1920,
                buf_height: 1080,
                stride: 7680,
                drm_format: 0x3432_5258,
                flags: 0,
                seq: 1,
            },
        )
        .unwrap();
        let _ = read_gui_host_msg(&mut client).unwrap();
        // Forged high-bit token is ignored (never reaches set_window_3d_overlay)
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::WindowFrameDmabuf {
                window_id: 9,
                res_id: minted ^ 0x1234,
                buf_width: 1920,
                buf_height: 1080,
                stride: 7680,
                drm_format: 0x3432_5258,
                flags: 0,
                seq: 2,
            },
        )
        .unwrap();
        let _ = read_gui_host_msg(&mut client).unwrap();

        assert_eq!(
            mock.overlays.lock().unwrap().as_slice(),
            &[(9, 0xBEEF, 1920, 1080, 0)]
        );

        drop(client);
        session.stop();
        let _ = std::fs::remove_file(&gui_sock);
    }

    #[test]
    fn test_session_cursor_shape_activate_and_theme_update() {
        let gui_sock = std::env::temp_dir().join(format!(
            "rsl-gui-polish-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&gui_sock);

        let mock = Arc::new(MockBackend {
            theme_scheme: rsl_proto::gui::THEME_PREFER_DARK,
            ..Default::default()
        });
        let session = GuiSession::new(
            ListenEndpoint::Unix(gui_sock.clone()),
            ShmAttachment::new(None),
            Arc::clone(&mock) as Arc<dyn GuiBackend>,
        );
        session.on_ready(1280, 800);

        let mut client = loop {
            match UnixStream::connect(&gui_sock) {
                Ok(s) => break s,
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        };
        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::Hello {
                version: GUI_PROTOCOL_VERSION,
            },
        )
        .unwrap();
        let _ = read_gui_host_msg(&mut client).unwrap(); // HelloAck
        assert_eq!(
            read_gui_host_msg(&mut client).unwrap(),
            GuiHostMsg::ThemeUpdate {
                color_scheme: rsl_proto::gui::THEME_PREFER_DARK,
            }
        );
        let _ = read_gui_host_msg(&mut client).unwrap(); // FrameAck(0)

        write_gui_guest_msg(
            &mut client,
            &GuiGuestMsg::CursorShape {
                window_id: 4,
                shape: rsl_proto::gui::CURSOR_SHAPE_TEXT,
            },
        )
        .unwrap();
        write_gui_guest_msg(&mut client, &GuiGuestMsg::WindowActivate { window_id: 4 }).unwrap();
        write_gui_guest_msg(&mut client, &GuiGuestMsg::WindowDestroy { window_id: 4 }).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while mock.activated.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            mock.cursor_shapes.lock().unwrap().as_slice(),
            &[(4, rsl_proto::gui::CURSOR_SHAPE_TEXT)]
        );
        assert_eq!(mock.activated.lock().unwrap().as_slice(), &[4]);

        drop(client);
        session.stop();
        let _ = std::fs::remove_file(&gui_sock);
    }

    #[test]
    fn venus_rsp_hello_abi_size_and_gpu_dmabuf_guard() {
        assert_eq!(std::mem::size_of::<VenusRspHello>(), 192);
        let vk_1_2 = (1 << 22) | (2 << 12) | 318;
        let vk_1_3 = (1 << 22) | (3 << 12);
        let vk_1_4 = (1 << 22) | (4 << 12) | 318;

        // Intel Haswell / Ivybridge must be rejected (32-bit aliasing PPGTT anv bugs)
        assert!(!is_gpu_dmabuf_safe(
            0x8086,
            vk_1_2,
            "Intel(R) Iris(R) Pro Graphics P5200 (HSW GT3)"
        ));
        assert!(!is_gpu_dmabuf_safe(
            0x8086,
            vk_1_3,
            "Intel(R) HD Graphics 4000 (IVB GT2)"
        ));
        // Modern Intel Gen12+ / NVIDIA / AMD are safe
        assert!(is_gpu_dmabuf_safe(
            0x8086,
            vk_1_3,
            "Intel(R) Iris(R) Xe Graphics (TGL GT2)"
        ));
        assert!(is_gpu_dmabuf_safe(
            0x10DE,
            vk_1_4,
            "NVIDIA GeForce RTX 3050 (NVK GA107)"
        ));
        assert!(is_gpu_dmabuf_safe(
            0x1002,
            vk_1_3,
            "AMD Radeon Graphics (RADV RAPHAEL_MENDOCINO)"
        ));
    }
}

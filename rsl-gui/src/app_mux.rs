// SPDX-License-Identifier: MIT
//! Per-Linux-app worker multiplexer for `rsl-gui`.
//!
//! Spawns one lightweight `rsl-gui --app-worker` child process (a distinct native
//! RenkuOS `BApplication` team with signature `application/x-vnd.RSL-App.<key>`)
//! per running Linux application so Deskbar, Mission Control, and window previews
//! give each Linux app its own independent taskbar entry, icon, active tab title,
//! click-to-switch target, and Close-All scope while sharing zero-copy IVSHMEM.

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rsl_proto::gui::{
    GUI_PROTOCOL_VERSION, GuiGuestMsg, GuiHostMsg, read_gui_host_msg, write_gui_guest_msg,
};

const MAX_APP_WORKERS: usize = 32;
const MAX_APP_KEY_LEN: usize = 40;
const WORKER_ACCEPT_TIMEOUT: Duration = Duration::from_secs(5);
static WORKER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Callback invoked when a per-app worker sends a `GuiHostMsg` back to the guest.
pub type HostMsgRelay = Arc<dyn Fn(GuiHostMsg) + Send + Sync>;

/// Strategy for spawning a per-app worker process connected to `sock_path` (swappable
/// in unit tests for in-process mock workers).
pub trait WorkerSpawner: Send + Sync {
    fn spawn(
        &self,
        app_key: &str,
        sock_path: &Path,
        shm_area_file: Option<&Path>,
    ) -> io::Result<Option<Child>>;
}

/// Production spawner that launches `rsl-gui --app-worker <sock> --app-key <key>`.
pub struct ProcessWorkerSpawner {
    exe_path: PathBuf,
}

impl ProcessWorkerSpawner {
    #[must_use]
    pub fn current_exe() -> Self {
        let exe_path = std::env::current_exe()
            .unwrap_or_else(|_| PathBuf::from("/boot/system/bin/rsl-gui"));
        Self { exe_path }
    }
}

impl WorkerSpawner for ProcessWorkerSpawner {
    fn spawn(
        &self,
        app_key: &str,
        sock_path: &Path,
        shm_area_file: Option<&Path>,
    ) -> io::Result<Option<Child>> {
        let mut cmd = Command::new(&self.exe_path);
        cmd.arg("--app-worker")
            .arg(sock_path)
            .arg("--app-key")
            .arg(app_key)
            .arg("--no-clipboard");
        if let Some(shm) = shm_area_file {
            cmd.arg("--shm-area-file").arg(shm);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn().map(Some)
    }
}

fn sanitize_key_segment(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' {
            out.push(lower);
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= MAX_APP_KEY_LEN {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Normalize a Linux Wayland `app_id` (falling back to the app suffix of `title`) into
/// a stable, MIME-safe per-app key such as `"google-chrome"`, `"code"`, or `"firefox"`.
#[must_use]
pub fn normalize_app_key(app_id: &str, title: &str) -> String {
    let trimmed_id = app_id.trim();
    if !trimmed_id.is_empty() {
        let stripped = trimmed_id
            .strip_suffix(".desktop")
            .or_else(|| trimmed_id.strip_suffix(".DESKTOP"))
            .unwrap_or(trimmed_id);
        // For reverse-DNS IDs like `com.google.Chrome` or `org.mozilla.firefox`,
        // keep the last component unless it's overly generic.
        let candidate = if stripped.contains('.') {
            stripped.rsplit('.').next().unwrap_or(stripped)
        } else {
            stripped
        };
        let key = sanitize_key_segment(candidate);
        if !key.is_empty() {
            return key;
        }
    }

    let trimmed_title = title.trim();
    if !trimmed_title.is_empty() && !trimmed_title.eq_ignore_ascii_case("Linux App") {
        let suffix = trimmed_title
            .rsplit_once(" - ")
            .map(|(_, s)| s)
            .unwrap_or(trimmed_title);
        let key = sanitize_key_segment(suffix);
        if !key.is_empty() {
            return key;
        }
    }

    "linux-app".to_owned()
}

/// Build the Haiku/RenkuOS `BApplication` MIME signature for a per-app worker team.
#[must_use]
pub fn worker_app_signature(app_key: &str) -> String {
    let clean = sanitize_key_segment(app_key);
    let suffix = if clean.is_empty() {
        "linux-app"
    } else {
        clean.as_str()
    };
    format!("application/x-vnd.RSL-App.{suffix}")
}

/// Returns `true` if a `GuiHostMsg` from a per-app worker should be relayed to the Linux guest.
/// Global session messages (`HelloAck`, `Keymap`, `ClipboardUpdate`, `ThemeUpdate`, `DmabufCap`,
/// and connect-time `FrameAck { window_id: 0 }`) remain owned by the primary `rsl-gui` tray host.
#[must_use]
pub fn should_relay_worker_host_msg(msg: &GuiHostMsg) -> bool {
    !matches!(
        msg,
        GuiHostMsg::HelloAck { .. }
            | GuiHostMsg::Keymap { .. }
            | GuiHostMsg::ClipboardUpdate { .. }
            | GuiHostMsg::ThemeUpdate { .. }
            | GuiHostMsg::DmabufCap { .. }
            | GuiHostMsg::FrameAck { window_id: 0, .. }
    )
}

struct WorkerEntry {
    stream: UnixStream,
    windows: HashSet<u32>,
    sock_path: PathBuf,
    child: Option<Child>,
    reader_stop: Arc<AtomicBool>,
    reader_join: Option<JoinHandle<()>>,
}

impl WorkerEntry {
    fn shutdown(mut self) {
        self.reader_stop.store(true, Ordering::Release);
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        if let Some(h) = self.reader_join.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.sock_path);
        if let Some(mut child) = self.child.take() {
            // Reap asynchronously so closing one Linux app never stalls other apps.
            let _ = thread::Builder::new()
                .name("rsl-worker-reap".into())
                .spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline {
                        match child.try_wait() {
                            Ok(Some(_)) | Err(_) => return,
                            Ok(None) => thread::sleep(Duration::from_millis(25)),
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                });
        }
    }
}

/// Multiplexes guest window messages across one `rsl-gui --app-worker` child process
/// per distinct Linux application.
pub struct AppWorkerMux {
    spawner: Arc<dyn WorkerSpawner>,
    shm_area_file: Option<PathBuf>,
    relay: HostMsgRelay,
    workers: HashMap<String, WorkerEntry>,
    wid_to_app: HashMap<u32, String>,
}

impl AppWorkerMux {
    #[must_use]
    pub fn new(
        spawner: Arc<dyn WorkerSpawner>,
        shm_area_file: Option<PathBuf>,
        relay: HostMsgRelay,
    ) -> Self {
        Self {
            spawner,
            shm_area_file,
            relay,
            workers: HashMap::new(),
            wid_to_app: HashMap::new(),
        }
    }

    #[must_use]
    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    #[must_use]
    pub fn has_window(&self, wid: u32) -> bool {
        self.wid_to_app.contains_key(&wid)
    }

    fn ensure_worker(&mut self, app_key: &str) -> io::Result<&mut WorkerEntry> {
        if !self.workers.contains_key(app_key) {
            if self.workers.len() >= MAX_APP_WORKERS {
                return Err(io::Error::other("per-app worker cap reached"));
            }
            let entry = self.spawn_and_handshake(app_key)?;
            self.workers.insert(app_key.to_owned(), entry);
        }
        self.workers
            .get_mut(app_key)
            .ok_or_else(|| io::Error::other("missing app worker after insert"))
    }

    fn spawn_and_handshake(&self, app_key: &str) -> io::Result<WorkerEntry> {
        let seq = WORKER_SEQ.fetch_add(1, Ordering::Relaxed);
        let sock_path = std::env::temp_dir()
            .join(format!("rsl-app-{}-{seq}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;
        let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;

        let mut child = match self
            .spawner
            .spawn(app_key, &sock_path, self.shm_area_file.as_deref())
        {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_file(&sock_path);
                return Err(e);
            }
        };

        let deadline = Instant::now() + WORKER_ACCEPT_TIMEOUT;
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if let Some(ref mut c) = child
                        && let Ok(Some(st)) = c.try_wait()
                    {
                        let _ = std::fs::remove_file(&sock_path);
                        return Err(io::Error::other(format!(
                            "rsl-gui worker '{app_key}' exited early ({st})"
                        )));
                    }
                    if Instant::now() >= deadline {
                        if let Some(ref mut c) = child {
                            let _ = c.kill();
                            let _ = c.wait();
                        }
                        let _ = std::fs::remove_file(&sock_path);
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("timed out waiting for rsl-gui worker '{app_key}'"),
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    if let Some(ref mut c) = child {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    let _ = std::fs::remove_file(&sock_path);
                    return Err(e);
                }
            }
        };
        drop(listener);
        let _ = std::fs::remove_file(&sock_path);

        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(WORKER_ACCEPT_TIMEOUT))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;

        // Complete the standard GuiGuestMsg::Hello / GuiHostMsg::HelloAck handshake.
        write_gui_guest_msg(
            &mut stream,
            &GuiGuestMsg::Hello {
                version: GUI_PROTOCOL_VERSION,
            },
        )?;
        match read_gui_host_msg(&mut stream)? {
            GuiHostMsg::HelloAck { ok: true, .. } => {}
            other => {
                if let Some(ref mut c) = child {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                return Err(io::Error::other(format!(
                    "unexpected worker handshake reply: {other:?}"
                )));
            }
        }
        stream.set_read_timeout(None)?;

        let reader_stream = stream.try_clone()?;
        let reader_stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&reader_stop);
        let relay = Arc::clone(&self.relay);
        let reader_join = thread::Builder::new()
            .name(format!("rsl-w-rx-{app_key}"))
            .spawn(move || {
                let mut reader = io::BufReader::with_capacity(4096, reader_stream);
                while !stop_flag.load(Ordering::Acquire) {
                    match read_gui_host_msg(&mut reader) {
                        Ok(msg) => {
                            if should_relay_worker_host_msg(&msg) {
                                relay(msg);
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
            .ok();

        Ok(WorkerEntry {
            stream,
            windows: HashSet::new(),
            sock_path,
            child,
            reader_stop,
            reader_join,
        })
    }

    /// Forward a window-scoped `GuiGuestMsg` to the worker owning its Linux app.
    /// Returns `Ok(true)` if handled by a worker, `Ok(false)` if not a window message.
    pub fn dispatch_guest_msg(&mut self, msg: &GuiGuestMsg) -> io::Result<bool> {
        match msg {
            GuiGuestMsg::WindowCreate {
                window_id,
                app_id,
                title,
                ..
            } => {
                let app_key = normalize_app_key(app_id, title);
                let worker = self.ensure_worker(&app_key)?;
                if let Err(e) = write_gui_guest_msg(&mut worker.stream, msg) {
                    if let Some(dead) = self.workers.remove(&app_key) {
                        dead.shutdown();
                    }
                    return Err(e);
                }
                worker.windows.insert(*window_id);
                self.wid_to_app.insert(*window_id, app_key);
                Ok(true)
            }
            GuiGuestMsg::WindowDestroy { window_id } => {
                let Some(app_key) = self.wid_to_app.remove(window_id) else {
                    return Ok(false);
                };
                let mut remove_worker = false;
                if let Some(worker) = self.workers.get_mut(&app_key) {
                    let _ = write_gui_guest_msg(&mut worker.stream, msg);
                    worker.windows.remove(window_id);
                    remove_worker = worker.windows.is_empty();
                }
                if remove_worker && let Some(done) = self.workers.remove(&app_key) {
                    done.shutdown();
                }
                Ok(true)
            }
            GuiGuestMsg::WindowTitle { window_id, .. }
            | GuiGuestMsg::WindowIcon { window_id, .. }
            | GuiGuestMsg::WindowFrame { window_id, .. }
            | GuiGuestMsg::WindowFrameShm { window_id, .. }
            | GuiGuestMsg::WindowFrameDmabuf { window_id, .. }
            | GuiGuestMsg::CursorShape { window_id, .. }
            | GuiGuestMsg::WindowActivate { window_id } => {
                let Some(app_key) = self.wid_to_app.get(window_id).cloned() else {
                    return Ok(false);
                };
                if let Some(worker) = self.workers.get_mut(&app_key)
                    && let Err(e) = write_gui_guest_msg(&mut worker.stream, msg)
                {
                    if let Some(dead) = self.workers.remove(&app_key) {
                        for wid in &dead.windows {
                            self.wid_to_app.remove(wid);
                        }
                        dead.shutdown();
                    }
                    return Err(e);
                }
                Ok(true)
            }
            GuiGuestMsg::Hello { .. } | GuiGuestMsg::ClipboardSet { .. } => Ok(false),
        }
    }

    /// Tear down all running per-app workers cleanly (e.g. on guest disconnect or shutdown).
    pub fn shutdown_all(&mut self) {
        self.wid_to_app.clear();
        let drained: Vec<WorkerEntry> = self.workers.drain().map(|(_, w)| w).collect();
        for w in drained {
            w.shutdown();
        }
    }
}

impl Drop for AppWorkerMux {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsl_proto::gui::{read_gui_guest_msg, write_gui_host_msg};
    use std::sync::Mutex;

    #[test]
    fn test_normalize_app_key_and_worker_signature() {
        assert_eq!(
            normalize_app_key("google-chrome", "WebGL Aquarium - Google Chrome"),
            "google-chrome"
        );
        assert_eq!(
            normalize_app_key("com.google.Chrome.desktop", "Tab - Google Chrome"),
            "chrome"
        );
        assert_eq!(
            normalize_app_key("org.mozilla.firefox", "Mozilla Firefox"),
            "firefox"
        );
        assert_eq!(
            normalize_app_key("", "main.rs - Visual Studio Code"),
            "visual-studio-code"
        );
        assert_eq!(normalize_app_key("", "Linux App"), "linux-app");
        assert_eq!(
            worker_app_signature("google-chrome"),
            "application/x-vnd.RSL-App.google-chrome"
        );
        assert_eq!(
            worker_app_signature("..bad/app!name"),
            "application/x-vnd.RSL-App.bad-app-name"
        );
    }

    struct InProcessMockSpawner {
        received: Arc<Mutex<HashMap<String, Vec<GuiGuestMsg>>>>,
    }

    impl WorkerSpawner for InProcessMockSpawner {
        fn spawn(
            &self,
            app_key: &str,
            sock_path: &Path,
            _shm_area_file: Option<&Path>,
        ) -> io::Result<Option<Child>> {
            let key = app_key.to_owned();
            let path = sock_path.to_path_buf();
            let log = Arc::clone(&self.received);
            thread::spawn(move || {
                let mut stream = UnixStream::connect(&path).expect("connect mock worker");
                let hello = read_gui_guest_msg(&mut stream).expect("read Hello");
                assert!(matches!(hello, GuiGuestMsg::Hello { .. }));
                write_gui_host_msg(
                    &mut stream,
                    &GuiHostMsg::HelloAck {
                        version: GUI_PROTOCOL_VERSION,
                        ok: true,
                        screen_width: 1280,
                        screen_height: 800,
                    },
                )
                .expect("write HelloAck");
                // Send a filtered global message + a relayed FrameAck
                let _ = write_gui_host_msg(
                    &mut stream,
                    &GuiHostMsg::DmabufCap { enabled: true },
                );
                while let Ok(msg) = read_gui_guest_msg(&mut stream) {
                    if let GuiGuestMsg::WindowFrameShm { window_id, seq, .. } = &msg {
                        let _ = write_gui_host_msg(
                            &mut stream,
                            &GuiHostMsg::FrameAck {
                                window_id: *window_id,
                                seq: *seq,
                            },
                        );
                    }
                    log.lock().unwrap().entry(key.clone()).or_default().push(msg);
                }
            });
            Ok(None)
        }
    }

    #[test]
    fn test_app_worker_mux_routes_two_apps_independently_and_relays_host_events() {
        let received: Arc<Mutex<HashMap<String, Vec<GuiGuestMsg>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let relayed: Arc<Mutex<Vec<GuiHostMsg>>> = Arc::new(Mutex::new(Vec::new()));
        let relayed_clone = Arc::clone(&relayed);
        let spawner = Arc::new(InProcessMockSpawner {
            received: Arc::clone(&received),
        });
        let mut mux = AppWorkerMux::new(
            spawner,
            None,
            Arc::new(move |msg| {
                relayed_clone.lock().unwrap().push(msg);
            }),
        );

        // Launch Chrome (wid 1) and VS Code (wid 2) -> 2 separate per-app workers!
        assert!(
            mux.dispatch_guest_msg(&GuiGuestMsg::WindowCreate {
                window_id: 1,
                width: 1000,
                height: 700,
                title: "WebGL Aquarium - Google Chrome".into(),
                app_id: "google-chrome".into(),
            })
            .unwrap()
        );
        assert!(
            mux.dispatch_guest_msg(&GuiGuestMsg::WindowCreate {
                window_id: 2,
                width: 1200,
                height: 800,
                title: "main.rs - Visual Studio Code".into(),
                app_id: "code".into(),
            })
            .unwrap()
        );
        assert_eq!(mux.worker_count(), 2);

        // Switch Chrome tab title & send SHM frame -> routes ONLY to google-chrome worker
        assert!(
            mux.dispatch_guest_msg(&GuiGuestMsg::WindowTitle {
                window_id: 1,
                title: "GitHub - Google Chrome".into(),
            })
            .unwrap()
        );
        assert!(
            mux.dispatch_guest_msg(&GuiGuestMsg::WindowFrameShm {
                window_id: 1,
                buf_width: 1000,
                buf_height: 700,
                damage_x: 0,
                damage_y: 0,
                damage_w: 100,
                damage_h: 100,
                stride: 4000,
                shm_offset: 4096,
                seq: 77,
            })
            .unwrap()
        );

        // Wait for FrameAck relay (and verify DmabufCap was filtered out)
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !relayed.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let host_msgs = relayed.lock().unwrap().clone();
        assert_eq!(
            host_msgs,
            vec![GuiHostMsg::FrameAck {
                window_id: 1,
                seq: 77
            }]
        );

        // Destroy Chrome window -> removes ONLY google-chrome worker, keeping code worker alive!
        assert!(
            mux.dispatch_guest_msg(&GuiGuestMsg::WindowDestroy { window_id: 1 })
                .unwrap()
        );
        assert_eq!(mux.worker_count(), 1);
        assert!(!mux.has_window(1));
        assert!(mux.has_window(2));

        let log = received.lock().unwrap();
        assert!(log.get("google-chrome").unwrap().len() >= 3);
        assert_eq!(log.get("code").unwrap().len(), 1);
    }
}

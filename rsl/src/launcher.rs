// SPDX-License-Identifier: MIT
//! Production `VmLauncher` spawning `vmm-cli` as a managed child process.

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rsl_proto::{DEFAULT_IDLE_STOP_TIMEOUT_SECS, IdlePolicy, VmConfigSnapshot};

use crate::distro::DistroRegistry;
use crate::interop::{
    InteropServer, RenkuHostExecutor, SshAgentHostBridge, interop_vsock_socket_path,
};
use crate::provision::ProvisionConfig;
use crate::{
    AgentEndpoint, DistroIdleConfig, PortForwardSink, RouteSink, RunningVm, VmLauncher,
};

/// Derive the host Unix socket path `VirtioVsock` connects to when the guest
/// opens `AF_VSOCK (VMADDR_CID_HOST, gui_port)`: `<vsock_socket>_<gui_port>`.
#[must_use]
pub fn gui_vsock_socket_path(vsock_socket: &Path, gui_port: u16) -> PathBuf {
    PathBuf::from(format!("{}_{gui_port}", vsock_socket.display()))
}

/// Derive the host IVSHMEM area descriptor path shared between `vmm-cli` and `rsl-gui`.
#[must_use]
pub fn gui_shm_info_path(vsock_socket: &Path) -> PathBuf {
    PathBuf::from(format!("{}.fb.area", vsock_socket.display()))
}

/// Non-root Linux guest user identity passed to `rsl-agent` via `rsl.user=<name>:<uid>:<gid>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestUserSpec {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    /// When `true` (e.g. RenkuOS where host uid/gid is `0:0`), pass
    /// `--share-uid-gid <uid>:<gid>` so `/mnt/boot` is writable by the Linux user.
    pub remap_share_root: bool,
}

fn sanitize_linux_username(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_lowercase()
            || c == '_'
            || (!out.is_empty() && (c.is_ascii_digit() || c == '-'))
        {
            out.push(c);
            if out.len() == 32 {
                break;
            }
        }
    }
    if out.is_empty() || out == "root" {
        "user".to_string()
    } else {
        out
    }
}

/// Resolve the Linux guest user from host `(uid, gid)` and username.
/// On RenkuOS (`host_uid == 0`), maps to Linux `uid=1000, gid=1000` with
/// VirtIO-9P root remapping enabled so `/mnt/boot` stays seamlessly writable.
#[must_use]
pub fn resolve_guest_user_spec(
    host_uid: u32,
    host_gid: u32,
    requested_name: &str,
) -> Option<GuestUserSpec> {
    let trimmed = requested_name.trim();
    if trimmed.eq_ignore_ascii_case("root") || trimmed == "0" {
        return None;
    }
    let name = sanitize_linux_username(trimmed);
    let uid = if host_uid == 0 { 1000 } else { host_uid };
    let gid = if host_gid == 0 { 1000 } else { host_gid };
    Some(GuestUserSpec {
        name,
        uid,
        gid,
        remap_share_root: host_uid == 0 || host_gid == 0,
    })
}

/// Detect the current host user and derive the corresponding non-root Linux guest user.
#[must_use]
pub fn detect_host_guest_user(override_name: Option<&str>) -> Option<GuestUserSpec> {
    let host_uid = unsafe { libc::getuid() };
    let host_gid = unsafe { libc::getgid() };
    let env_user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let name = override_name.unwrap_or(&env_user);
    resolve_guest_user_spec(host_uid, host_gid, name)
}

/// Callback invoked when runtime VM config is updated via `rsld` control IPC.
pub type ConfigUpdatedHook = Arc<dyn Fn(&VmConfigSnapshot) + Send + Sync>;

/// Configuration for launching a Linux VM via `vmm-cli`.
#[derive(Clone)]
pub struct VmmCliConfig {
    pub vmm_cli: PathBuf,
    pub kernel: PathBuf,
    pub disk: PathBuf,
    pub memory_mib: u64,
    pub num_cpus: u8,
    pub share_dir: Option<PathBuf>,
    pub cloud_init: Option<PathBuf>,
    pub init_path: String,
    pub host_agent_port: u16,
    pub guest_agent_port: u16,
    pub net_ctl_socket: Option<PathBuf>,
    pub vsock_socket: Option<PathBuf>,
    pub enable_net: bool,
    pub enable_balloon: bool,
    pub enable_audio: bool,
    pub enable_webcam: bool,
    pub enable_gpu_3d: bool,
    pub enable_docker: bool,
    pub gui_binary: Option<PathBuf>,
    pub gui_port: u16,
    pub log_file: Option<PathBuf>,
    pub provision: Option<ProvisionConfig>,
    pub guest_user: Option<GuestUserSpec>,
    /// Default host share directory remembered even if `share_dir` is toggled off at runtime.
    pub default_share_dir: PathBuf,
    /// Default GUI binary path remembered even if `gui_binary` is toggled off at runtime.
    pub default_gui_binary: PathBuf,
    /// Optional persistence callback invoked when runtime VM config is updated.
    pub on_config_updated: Option<ConfigUpdatedHook>,
    /// Active registered distro name (empty if launched with an ad-hoc `--disk`).
    pub active_distro: String,
    /// Config directory containing `distros.conf` (optional; enables multi-distro listing & switching).
    pub config_dir: Option<PathBuf>,
    /// Allow guest-to-host command execution via `renku-run` (default `false`, opt-in).
    pub allow_host_exec: bool,
    /// Allow guest access to the host SSH agent via vsock bridge (default `false`, opt-in).
    pub allow_ssh_agent: bool,
    /// Allow guest read-only access to host screen capture via `/dev/video1` (default `false`, opt-in).
    pub allow_screen_capture: bool,
}

struct PersistentGui {
    child: Child,
    reaped: bool,
    gui_socket: PathBuf,
    audio_socket: PathBuf,
    video_socket: PathBuf,
    video_codec_socket: PathBuf,
    screen_capture_socket: PathBuf,
    shm_info: PathBuf,
    gui_enabled: bool,
    audio_enabled: bool,
    webcam_enabled: bool,
    gpu_3d_enabled: bool,
    screen_capture_enabled: bool,
}

impl PersistentGui {
    fn is_alive(&mut self) -> bool {
        if self.reaped {
            return false;
        }
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                self.reaped = true;
                false
            }
        }
    }

    fn stop(&mut self) {
        if !self.reaped && self.is_alive() {
            // Ask rsl-gui gracefully via SIGTERM first so it cleanly removes its Deskbar tray item.
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                if matches!(self.child.try_wait(), Ok(Some(_)) | Err(_)) {
                    self.reaped = true;
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if !self.reaped {
                if matches!(self.child.try_wait(), Ok(None)) {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                }
                self.reaped = true;
            }
        }
        let _ = std::fs::remove_file(&self.gui_socket);
        let _ = std::fs::remove_file(&self.audio_socket);
        let mut audio_in = self.audio_socket.clone().into_os_string();
        audio_in.push(".in");
        let _ = std::fs::remove_file(PathBuf::from(audio_in));
        let _ = std::fs::remove_file(&self.video_socket);
        let _ = std::fs::remove_file(&self.video_codec_socket);
        let _ = std::fs::remove_file(&self.screen_capture_socket);
        let _ = std::fs::remove_file(&self.shm_info);
    }
}

pub struct VmmCliLauncher {
    cfg: RwLock<VmmCliConfig>,
    daemon_socket: RwLock<Option<PathBuf>>,
    persistent_gui: Mutex<Option<PersistentGui>>,
    interop_server: Mutex<Option<InteropServer>>,
    ssh_agent_bridge: Mutex<Option<SshAgentHostBridge>>,
}

impl VmmCliLauncher {
    #[must_use]
    pub fn new(cfg: VmmCliConfig) -> Self {
        Self {
            cfg: RwLock::new(cfg),
            daemon_socket: RwLock::new(None),
            persistent_gui: Mutex::new(None),
            interop_server: Mutex::new(None),
            ssh_agent_bridge: Mutex::new(None),
        }
    }

    fn ensure_interop_server(&self) {
        let (vsock_path, allow_host_exec, allow_ssh_agent) = match self.cfg.read() {
            Ok(c) => (c.vsock_socket.clone(), c.allow_host_exec, c.allow_ssh_agent),
            Err(_) => return,
        };
        let Some(vsock_path) = vsock_path else {
            return;
        };
        let Ok(mut slot) = self.interop_server.lock() else {
            return;
        };
        if slot.is_none() {
            let sock =
                interop_vsock_socket_path(&vsock_path, rsl_proto::interop::DEFAULT_INTEROP_PORT);
            let exec = Arc::new(RenkuHostExecutor {
                allow_host_exec,
                ..RenkuHostExecutor::default()
            });
            if let Ok(srv) = InteropServer::start(sock, exec) {
                *slot = Some(srv);
            }
        }
        drop(slot);
        if allow_ssh_agent
            && let Ok(mut ssh_slot) = self.ssh_agent_bridge.lock()
            && ssh_slot.is_none()
        {
            let ssh_sock = interop_vsock_socket_path(
                &vsock_path,
                rsl_proto::interop::DEFAULT_SSH_AGENT_PORT,
            );
            if let Ok(bridge) = SshAgentHostBridge::start(ssh_sock) {
                *ssh_slot = Some(bridge);
            }
        }
    }

    fn ensure_gui_process(&self) -> anyhow::Result<Option<PathBuf>> {
        let cfg = self
            .cfg
            .read()
            .map_err(|_| anyhow::anyhow!("poisoned VmmCliConfig lock"))?
            .clone();
        let gui_enabled = cfg.gui_binary.is_some();
        let daemon_sock = self
            .daemon_socket
            .read()
            .ok()
            .and_then(|g| g.clone());
        let gui_bin = if let Some(ref b) = cfg.gui_binary {
            b.clone()
        } else if cfg.default_gui_binary.is_file() && daemon_sock.is_some() {
            // Even when guest GUI is disabled (lean default on a fresh install), keep the
            // Deskbar tray icon & Configuration Panel running so users can start/configure VMs.
            cfg.default_gui_binary.clone()
        } else {
            return Ok(None);
        };
        let (gui_sock, shm_info, audio_sock, video_sock, video_codec_sock, screen_cap_sock) =
            if let Some(vsock_path) = cfg.vsock_socket.as_ref() {
                (
                    gui_vsock_socket_path(vsock_path, cfg.gui_port),
                    gui_shm_info_path(vsock_path),
                    interop_vsock_socket_path(vsock_path, rsl_proto::interop::DEFAULT_AUDIO_PORT),
                    interop_vsock_socket_path(vsock_path, rsl_proto::interop::DEFAULT_VIDEO_PORT),
                    interop_vsock_socket_path(
                        vsock_path,
                        rsl_proto::video_codec::DEFAULT_VIDEO_CODEC_VSOCK_PORT,
                    ),
                    interop_vsock_socket_path(
                        vsock_path,
                        rsl_proto::interop::DEFAULT_SCREEN_CAPTURE_VSOCK_PORT,
                    ),
                )
            } else {
                (
                    PathBuf::new(),
                    PathBuf::new(),
                    PathBuf::new(),
                    PathBuf::new(),
                    PathBuf::new(),
                    PathBuf::new(),
                )
            };
        let mut slot = self
            .persistent_gui
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned persistent_gui lock"))?;
        if let Some(pg) = slot.as_mut() {
            if pg.is_alive()
                && pg.gui_enabled == gui_enabled
                && pg.audio_enabled == cfg.enable_audio
                && pg.webcam_enabled == cfg.enable_webcam
                && pg.gpu_3d_enabled == cfg.enable_gpu_3d
                && pg.screen_capture_enabled == cfg.allow_screen_capture
            {
                return Ok((gui_enabled && !shm_info.as_os_str().is_empty()).then_some(shm_info));
            }
            // Feature gating changed (e.g. GUI, webcam, or audio toggled): restart rsl-gui
            // so disabled host bridge/capture sockets are immediately closed and unlinked.
            if let Some(mut old) = slot.take() {
                old.stop();
            }
        }
        if !shm_info.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&shm_info);
        }
        let mut gcmd = Command::new(&gui_bin);
        if gui_enabled && !gui_sock.as_os_str().is_empty() {
            gcmd.arg("--unix")
                .arg(&gui_sock)
                .arg("--shm-area-file")
                .arg(&shm_info);
        } else if !gui_sock.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&gui_sock);
        }
        if cfg.enable_audio && !audio_sock.as_os_str().is_empty() {
            gcmd.arg("--audio-unix").arg(&audio_sock);
        } else if !audio_sock.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&audio_sock);
            let mut audio_in = audio_sock.clone().into_os_string();
            audio_in.push(".in");
            let _ = std::fs::remove_file(PathBuf::from(audio_in));
        }
        if cfg.enable_webcam && !video_sock.as_os_str().is_empty() {
            gcmd.arg("--video-unix").arg(&video_sock);
        } else if !video_sock.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&video_sock);
        }
        if cfg.enable_gpu_3d && !video_codec_sock.as_os_str().is_empty() {
            gcmd.arg("--video-codec-unix").arg(&video_codec_sock);
        } else if !video_codec_sock.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&video_codec_sock);
        }
        if cfg.allow_screen_capture && !screen_cap_sock.as_os_str().is_empty() {
            gcmd.arg("--screen-capture-unix").arg(&screen_cap_sock);
        } else if !screen_cap_sock.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&screen_cap_sock);
        }
        if let Some(ds) = daemon_sock.as_ref() {
            gcmd.arg("--daemon-sock").arg(ds).arg("--deskbar");
        }
        gcmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let mut gchild = gcmd.spawn().map_err(|e| {
            anyhow::anyhow!("Failed to spawn rsl-gui '{}': {e}", gui_bin.display())
        })?;
        let wait_gui = gui_enabled && !gui_sock.as_os_str().is_empty();
        let wait_audio = cfg.enable_audio && !audio_sock.as_os_str().is_empty();
        let wait_video = cfg.enable_webcam && !video_sock.as_os_str().is_empty();
        let wait_vcodec = cfg.enable_gpu_3d && !video_codec_sock.as_os_str().is_empty();
        let wait_screen = cfg.allow_screen_capture && !screen_cap_sock.as_os_str().is_empty();
        if wait_gui || wait_audio || wait_video || wait_vcodec || wait_screen {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(1) {
                let gui_ready = !wait_gui || gui_sock.exists();
                let audio_ready = !wait_audio || audio_sock.exists();
                let video_ready = !wait_video || video_sock.exists();
                let vcodec_ready = !wait_vcodec || video_codec_sock.exists();
                let screen_ready = !wait_screen || screen_cap_sock.exists();
                if gui_ready && audio_ready && video_ready && vcodec_ready && screen_ready {
                    break;
                }
                if let Ok(Some(status)) = gchild.try_wait() {
                    anyhow::bail!(
                        "rsl-gui '{}' exited early with status {status}",
                        gui_bin.display()
                    );
                }
                thread::sleep(Duration::from_millis(15));
            }
        }
        *slot = Some(PersistentGui {
            child: gchild,
            reaped: false,
            gui_socket: gui_sock,
            audio_socket: audio_sock,
            video_socket: video_sock,
            video_codec_socket: video_codec_sock,
            screen_capture_socket: screen_cap_sock,
            shm_info: shm_info.clone(),
            gui_enabled,
            audio_enabled: cfg.enable_audio,
            webcam_enabled: cfg.enable_webcam,
            gpu_3d_enabled: cfg.enable_gpu_3d,
            screen_capture_enabled: cfg.allow_screen_capture,
        });
        Ok((gui_enabled && !shm_info.as_os_str().is_empty()).then_some(shm_info))
    }
}

impl Drop for VmmCliLauncher {
    fn drop(&mut self) {
        self.stop_persistent_gui();
    }
}

struct UnixNetCtlSink {
    path: PathBuf,
}

impl PortForwardSink for UnixNetCtlSink {
    fn update_ports(&self, added: &[u16], removed: &[u16]) {
        if added.is_empty() && removed.is_empty() {
            return;
        }
        if let Ok(mut stream) = UnixStream::connect(&self.path) {
            for &p in added {
                let _ = writeln!(stream, "ADD {p}");
            }
            for &p in removed {
                let _ = writeln!(stream, "DEL {p}");
            }
            let _ = stream.flush();
        }
    }
}

struct ChildRunningVm {
    child: Child,
    reaped: bool,
    gui_shm_info: Option<PathBuf>,
    addr: SocketAddr,
    endpoint: AgentEndpoint,
    sink: Option<Arc<dyn PortForwardSink>>,
    route_sink: Option<Arc<dyn RouteSink>>,
}

impl ChildRunningVm {
    fn cleanup_shm(&mut self) {
        if let Some(shm) = self.gui_shm_info.take() {
            let _ = std::fs::remove_file(shm);
        }
    }
}

impl RunningVm for ChildRunningVm {
    fn agent_addr(&self) -> SocketAddr {
        self.addr
    }

    fn agent_endpoint(&self) -> AgentEndpoint {
        self.endpoint.clone()
    }

    fn is_alive(&mut self) -> bool {
        if self.reaped {
            return false;
        }
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                self.reaped = true;
                false
            }
        }
    }

    fn wait_exit(&mut self, timeout: Duration) {
        if self.reaped {
            self.cleanup_shm();
            return;
        }
        let start = Instant::now();
        while start.elapsed() < timeout {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    self.reaped = true;
                    self.cleanup_shm();
                    return;
                }
                Ok(None) => thread::sleep(Duration::from_millis(25)),
            }
        }
    }

    fn kill(&mut self) {
        if !self.reaped && self.is_alive() {
            // Ensure a SIGSTOP-paused child is resumed so SIGKILL / reaping completes immediately.
            let _ = self.resume();
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
        self.cleanup_shm();
    }

    fn pause(&mut self) -> anyhow::Result<()> {
        if self.reaped || !self.is_alive() {
            return Err(anyhow::anyhow!("vmm-cli has already exited"));
        }
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGSTOP) };
        if rc != 0 {
            return Err(anyhow::anyhow!(
                "SIGSTOP failed for vmm-cli: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    fn resume(&mut self) -> anyhow::Result<()> {
        if self.reaped || !self.is_alive() {
            return Err(anyhow::anyhow!("vmm-cli has already exited"));
        }
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGCONT) };
        if rc != 0 {
            return Err(anyhow::anyhow!(
                "SIGCONT failed for vmm-cli: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    fn port_sink(&self) -> Option<Arc<dyn PortForwardSink>> {
        self.sink.clone()
    }

    fn route_sink(&self) -> Option<Arc<dyn RouteSink>> {
        self.route_sink.clone()
    }
}

impl Drop for ChildRunningVm {
    fn drop(&mut self) {
        if self.is_alive() {
            self.kill();
        } else {
            self.cleanup_shm();
        }
    }
}

impl VmLauncher for VmmCliLauncher {
    fn start_persistent_gui(&self, daemon_socket: &Path) -> anyhow::Result<()> {
        if let Ok(mut ds) = self.daemon_socket.write() {
            *ds = Some(daemon_socket.to_path_buf());
        }
        self.ensure_interop_server();
        let _ = self.ensure_gui_process()?;
        Ok(())
    }

    fn stop_persistent_gui(&self) {
        if let Ok(mut slot) = self.persistent_gui.lock()
            && let Some(mut pg) = slot.take()
        {
            pg.stop();
        }
        if let Ok(mut slot) = self.interop_server.lock()
            && let Some(mut srv) = slot.take()
        {
            srv.stop();
        }
    }

    fn reserved_ports(&self) -> Vec<u16> {
        self.cfg
            .read()
            .map(|c| vec![c.host_agent_port, c.guest_agent_port, c.gui_port])
            .unwrap_or_default()
    }

    fn config_snapshot(&self) -> VmConfigSnapshot {
        let Ok(cfg) = self.cfg.read() else {
            return VmConfigSnapshot::default();
        };
        let available_distros = cfg
            .config_dir
            .as_ref()
            .and_then(|dir| DistroRegistry::load(dir).ok())
            .map(|r| r.names())
            .unwrap_or_default();
        VmConfigSnapshot {
            memory_mib: cfg.memory_mib,
            cpus: cfg.num_cpus,
            idle_timeout_secs: 0,
            idle_policy: IdlePolicy::PauseThenStop,
            idle_stop_timeout_secs: DEFAULT_IDLE_STOP_TIMEOUT_SECS,
            enable_net: cfg.enable_net,
            enable_balloon: cfg.enable_balloon,
            enable_gui: cfg.gui_binary.is_some(),
            enable_share: cfg.share_dir.is_some(),
            enable_audio: cfg.enable_audio,
            enable_webcam: cfg.enable_webcam,
            enable_gpu_3d: cfg.enable_gpu_3d,
            enable_docker: cfg.enable_docker,
            disk_path: cfg.disk.to_string_lossy().into_owned(),
            kernel_path: cfg.kernel.to_string_lossy().into_owned(),
            share_path: cfg
                .share_dir
                .as_ref()
                .unwrap_or(&cfg.default_share_dir)
                .to_string_lossy()
                .into_owned(),
            active_distro: cfg.active_distro.clone(),
            available_distros,
        }
    }

    fn validate_distro(&self, name: &str) -> anyhow::Result<()> {
        let cfg = self
            .cfg
            .read()
            .map_err(|_| anyhow::anyhow!("poisoned VmmCliConfig lock"))?;
        let Some(ref config_dir) = cfg.config_dir else {
            anyhow::bail!("multi-distro registry is not configured");
        };
        let reg = DistroRegistry::load(config_dir)?;
        if reg.get(name).is_none() {
            anyhow::bail!("distro '{name}' is not registered");
        }
        Ok(())
    }

    fn switch_distro(&self, name: &str) -> anyhow::Result<DistroIdleConfig> {
        let mut cfg = self
            .cfg
            .write()
            .map_err(|_| anyhow::anyhow!("poisoned VmmCliConfig lock"))?;
        let Some(ref config_dir) = cfg.config_dir else {
            anyhow::bail!("multi-distro registry is not configured");
        };
        let reg = DistroRegistry::load(config_dir)?;
        let Some(entry) = reg.get(name) else {
            anyhow::bail!("distro '{name}' is not registered");
        };
        cfg.active_distro = entry.name.clone();
        cfg.disk = entry.disk_path.clone();
        cfg.memory_mib = entry.memory_mib;
        cfg.num_cpus = entry.cpus;
        cfg.enable_net = entry.enable_net;
        cfg.enable_balloon = entry.enable_balloon;
        cfg.enable_audio = entry.enable_audio;
        cfg.enable_webcam = entry.enable_webcam;
        cfg.enable_gpu_3d = entry.enable_gpu_3d;
        cfg.enable_docker = entry.enable_docker;
        cfg.share_dir = if entry.enable_share {
            Some(cfg.default_share_dir.clone())
        } else {
            None
        };
        cfg.gui_binary = if entry.enable_gui {
            Some(cfg.default_gui_binary.clone())
        } else {
            None
        };
        if let Some(ref mut prov) = cfg.provision {
            prov.disk = entry.disk_path.clone();
            prov.disk_size_gb = entry.disk_size_gb;
            prov.memory_mib = entry.memory_mib;
            if let Ok(d) = crate::provision::Distro::parse(&entry.distro_kind) {
                prov.distro = d;
            }
        }
        Ok(DistroIdleConfig {
            idle_timeout_secs: entry.idle_timeout_secs,
            idle_policy: entry.idle_policy,
            idle_stop_timeout_secs: entry.idle_stop_timeout_secs,
        })
    }

    fn update_config(&self, new_cfg: &VmConfigSnapshot) -> anyhow::Result<()> {
        if !(128..=65_536).contains(&new_cfg.memory_mib) {
            anyhow::bail!("memory_mib must be between 128 and 65536");
        }
        if !(1..=15).contains(&new_cfg.cpus) {
            anyhow::bail!("cpus must be between 1 and 15");
        }
        let cb = {
            let mut cfg = self
                .cfg
                .write()
                .map_err(|_| anyhow::anyhow!("poisoned VmmCliConfig lock"))?;
            if !new_cfg.enable_net && cfg.vsock_socket.is_none() {
                anyhow::bail!("disabling networking requires --vsock");
            }
            cfg.memory_mib = new_cfg.memory_mib;
            cfg.num_cpus = new_cfg.cpus;
            cfg.enable_net = new_cfg.enable_net;
            cfg.enable_balloon = new_cfg.enable_balloon;
            cfg.enable_audio = new_cfg.enable_audio;
            cfg.enable_webcam = new_cfg.enable_webcam;
            cfg.enable_gpu_3d = new_cfg.enable_gpu_3d;
            cfg.enable_docker = new_cfg.enable_docker;
            if new_cfg.enable_share {
                let p = if new_cfg.share_path.trim().is_empty() {
                    cfg.default_share_dir.clone()
                } else {
                    PathBuf::from(&new_cfg.share_path)
                };
                cfg.share_dir = Some(p);
            } else {
                cfg.share_dir = None;
            }
            if new_cfg.enable_gui {
                if cfg.gui_binary.is_none() {
                    cfg.gui_binary = Some(cfg.default_gui_binary.clone());
                }
            } else {
                cfg.gui_binary = None;
            }
            cfg.on_config_updated.clone()
        };
        if let Some(f) = cb {
            f(new_cfg);
        }
        Ok(())
    }

    fn launch(&self) -> anyhow::Result<Box<dyn RunningVm>> {
        let cfg = self
            .cfg
            .read()
            .map_err(|_| anyhow::anyhow!("poisoned VmmCliConfig lock"))?
            .clone();

        if !cfg.disk.exists()
            && let Some(prov) = cfg.provision.as_ref()
        {
            crate::provision::ensure_disk_provisioned(prov)?;
        }

        self.ensure_interop_server();
        let gui_shm_info = self.ensure_gui_process()?;
        if let Some(shm) = gui_shm_info.as_ref() {
            let _ = std::fs::remove_file(shm);
        }
        let mut cmdline = format!(
            "console=ttyS0 root=/dev/vda rw init={} reboot=k panic=1 pci=conf1",
            cfg.init_path
        );
        if let Some(u) = cfg.guest_user.as_ref() {
            cmdline.push_str(&format!(" rsl.user={}:{}:{}", u.name, u.uid, u.gid));
        }
        cmdline.push_str(&format!(" rsl.hostname={}", detect_host_hostname()));
        if cfg.vsock_socket.is_some() {
            cmdline.push_str(" rsl.vsock_only=1");
        }
        let mut feats: Vec<&str> = Vec::new();
        if cfg.gui_binary.is_some() {
            feats.push("gui");
        }
        if cfg.enable_audio {
            feats.push("audio");
        }
        if cfg.enable_webcam {
            feats.push("webcam");
        }
        if cfg.allow_screen_capture {
            feats.push("screen");
        }
        if cfg.enable_webcam && cfg.allow_screen_capture {
            cmdline.push_str(
                " v4l2loopback.devices=2 v4l2loopback.video_nr=0,1 v4l2loopback.exclusive_caps=1,1",
            );
        } else if cfg.enable_webcam {
            // Required for Chrome / WebRTC (Google Meet) to enumerate /dev/video0:
            // without exclusive_caps=1, v4l2loopback advertises V4L2_CAP_VIDEO_OUTPUT
            // alongside CAPTURE and Chromium's V4L2 factory filters the device out.
            cmdline.push_str(" v4l2loopback.exclusive_caps=1");
        } else if cfg.allow_screen_capture {
            cmdline.push_str(
                " v4l2loopback.devices=1 v4l2loopback.video_nr=1 v4l2loopback.exclusive_caps=1",
            );
        }
        if cfg.enable_gpu_3d {
            feats.push("gpu3d");
        }
        if cfg.enable_docker {
            feats.push("docker");
        }
        if feats.is_empty() {
            cmdline.push_str(" rsl.features=none");
        } else {
            cmdline.push_str(&format!(" rsl.features={}", feats.join(",")));
        }
        let mut cmd = Command::new(&cfg.vmm_cli);
        cmd.arg("--kernel")
            .arg(&cfg.kernel)
            .arg("--disk")
            .arg(&cfg.disk)
            .arg("--memory")
            .arg(cfg.memory_mib.to_string())
            .arg("--cpus")
            .arg(cfg.num_cpus.clamp(1, 15).to_string())
            .arg("--cmdline")
            .arg(cmdline);

        if cfg.enable_net {
            cmd.arg("--net").arg(format!(
                "user,hostfwd=tcp:127.0.0.1:{}:{}",
                cfg.host_agent_port, cfg.guest_agent_port
            ));
            if let Some(net_ctl) = cfg.net_ctl_socket.as_ref() {
                cmd.arg("--net-ctl").arg(net_ctl);
            }
        }
        if let Some(vsock) = cfg.vsock_socket.as_ref() {
            cmd.arg("--vsock").arg(vsock);
            if cfg.enable_audio {
                let audio_sock =
                    interop_vsock_socket_path(vsock, rsl_proto::interop::DEFAULT_AUDIO_PORT);
                cmd.arg("--audio-sock").arg(audio_sock);
            }
        }
        if cfg.enable_gpu_3d {
            cmd.arg("--gpu");
        }
        if let Some(shm_info) = gui_shm_info.as_ref() {
            cmd.arg("--gui-shm-info").arg(shm_info);
        }
        if cfg.enable_balloon {
            cmd.arg("--balloon");
            if let Some(balloon_sock) = self.balloon_ctl_socket_path() {
                let _ = std::fs::remove_file(&balloon_sock);
                cmd.arg("--balloon-ctl").arg(balloon_sock);
            }
        }
        if let Some(share) = cfg.share_dir.as_ref() {
            cmd.arg("--virtiofs")
                .arg(format!("host:{}", share.display()));
            cmd.arg("--share").arg(format!("host:{}", share.display()));
            if let Some(u) = cfg.guest_user.as_ref()
                && u.remap_share_root
            {
                cmd.arg("--share-uid-gid")
                    .arg(format!("{}:{}", u.uid, u.gid));
            }
        }
        if let Some(ci) = cfg.cloud_init.as_ref() {
            cmd.arg("--cloud-init").arg(ci);
        }

        cmd.stdin(Stdio::null());
        if let Some(log_path) = cfg.log_file.as_ref() {
            let log_f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(log_path)?;
            let err_f = log_f.try_clone()?;
            cmd.stdout(Stdio::from(log_f)).stderr(Stdio::from(err_f));
        } else {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }

        let child = cmd.spawn().map_err(|e| {
            anyhow::anyhow!("Failed to spawn vmm-cli '{}': {e}", cfg.vmm_cli.display())
        })?;

        let sink: Option<Arc<dyn PortForwardSink>> = if cfg.enable_net {
            cfg.net_ctl_socket
                .as_ref()
                .map(|p| Arc::new(UnixNetCtlSink { path: p.clone() }) as Arc<dyn PortForwardSink>)
        } else {
            None
        };

        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, cfg.host_agent_port));
        let (endpoint, route_sink) = if let Some(vsock) = cfg.vsock_socket.as_ref() {
            (
                AgentEndpoint::VsockUnix {
                    socket_path: vsock.clone(),
                    guest_port: u32::from(cfg.guest_agent_port),
                },
                Some(
                    Arc::new(crate::router::RouteManager::for_vsock(vsock.clone()))
                        as Arc<dyn RouteSink>,
                ),
            )
        } else {
            (AgentEndpoint::Tcp(addr), None)
        };

        Ok(Box::new(ChildRunningVm {
            child,
            reaped: false,
            gui_shm_info,
            addr,
            endpoint,
            sink,
            route_sink,
        }))
    }

    fn set_balloon_target_mib(&self, mib: u32) {
        let Some(sock) = self.balloon_ctl_socket_path() else {
            return;
        };
        if let Ok(mut stream) = UnixStream::connect(&sock) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            let _ = writeln!(stream, "SET {mib}");
            let _ = stream.flush();
        }
    }
}

impl VmmCliLauncher {
    fn balloon_ctl_socket_path(&self) -> Option<PathBuf> {
        let cfg = self.cfg.read().ok()?;
        let base = cfg
            .vsock_socket
            .as_ref()
            .or(cfg.net_ctl_socket.as_ref())?;
        let mut s = base.clone().into_os_string();
        s.push(".balloon");
        Some(PathBuf::from(s))
    }
}

/// Sanitize a host machine name into a valid RFC 1123 DNS label with `-rsl` suffix.
#[must_use]
pub fn format_guest_hostname(host: &str) -> String {
    let label = host.trim().split('.').next().unwrap_or("");
    let mut sanitized = String::with_capacity(label.len().min(59) + 4);
    let mut prev_dash = false;
    for ch in label.chars() {
        let mapped = if ch.is_ascii_alphanumeric() {
            prev_dash = false;
            ch.to_ascii_lowercase()
        } else if !prev_dash && !sanitized.is_empty() {
            prev_dash = true;
            '-'
        } else {
            continue;
        };
        if sanitized.len() >= 59 {
            break;
        }
        sanitized.push(mapped);
    }
    let base = sanitized.trim_matches('-');
    if base.is_empty() {
        "renku-rsl".to_string()
    } else {
        format!("{base}-rsl")
    }
}

fn detect_host_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return "renku-rsl".to_string();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let raw = String::from_utf8_lossy(&buf[..len]);
    format_guest_hostname(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gui_vsock_socket_path_matches_virtio_vsock_convention() {
        let p = gui_vsock_socket_path(Path::new("/tmp/rsld.vsock.sock"), 20_000);
        assert_eq!(p, PathBuf::from("/tmp/rsld.vsock.sock_20000"));
    }

    #[test]
    fn test_resolve_guest_user_spec_renku_root_and_nonroot() {
        // RenkuOS host user has uid=0, gid=0 -> Linux uid=1000, gid=1000 + 9P root remap.
        assert_eq!(
            resolve_guest_user_spec(0, 0, "user"),
            Some(GuestUserSpec {
                name: "user".into(),
                uid: 1000,
                gid: 1000,
                remap_share_root: true,
            })
        );
        // Non-zero host uid/gid is preserved verbatim without root remapping.
        assert_eq!(
            resolve_guest_user_spec(1042, 1042, "Alice"),
            Some(GuestUserSpec {
                name: "alice".into(),
                uid: 1042,
                gid: 1042,
                remap_share_root: false,
            })
        );
        // Explicit root disables non-root drop.
        assert_eq!(resolve_guest_user_spec(0, 0, "root"), None);
    }

    #[test]
    fn test_reaped_child_skips_signals_in_stop_and_kill() {
        let true_bin = if Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };

        // 1. PersistentGui: reap /bin/true via is_alive(), then call stop().
        let child = Command::new(true_bin).spawn().unwrap();
        let mut pg = PersistentGui {
            child,
            reaped: false,
            gui_socket: PathBuf::new(),
            audio_socket: PathBuf::new(),
            video_socket: PathBuf::new(),
            video_codec_socket: PathBuf::new(),
            screen_capture_socket: PathBuf::new(),
            shm_info: PathBuf::new(),
            gui_enabled: false,
            audio_enabled: false,
            webcam_enabled: false,
            gpu_3d_enabled: false,
            screen_capture_enabled: false,
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while pg.is_alive() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(pg.reaped, "PersistentGui should be marked reaped after is_alive() == false");
        assert!(!pg.is_alive());
        pg.stop();
        assert!(pg.reaped);

        // 2. ChildRunningVm: reap /bin/true via is_alive(), then verify pause/resume/kill skip libc::kill().
        let child2 = Command::new(true_bin).spawn().unwrap();
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let mut vm = ChildRunningVm {
            child: child2,
            reaped: false,
            gui_shm_info: None,
            addr,
            endpoint: AgentEndpoint::Tcp(addr),
            sink: None,
            route_sink: None,
        };
        let deadline2 = Instant::now() + Duration::from_secs(2);
        while vm.is_alive() && Instant::now() < deadline2 {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(vm.reaped, "ChildRunningVm should be marked reaped after is_alive() == false");
        assert!(!vm.is_alive());
        assert!(vm.pause().is_err());
        assert!(vm.resume().is_err());
        vm.kill();
        assert!(vm.reaped);
    }

    #[test]
    fn test_ssh_agent_bridge_disabled_by_default_in_launcher() {
        let dir = std::env::temp_dir().join(format!("rsl-launcher-ssh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let vsock = dir.join("test.vsock.sock");

        let launcher = VmmCliLauncher::new(VmmCliConfig {
            vmm_cli: PathBuf::from("/bin/true"),
            kernel: PathBuf::from("/dev/null"),
            disk: PathBuf::from("/dev/null"),
            memory_mib: 512,
            num_cpus: 1,
            share_dir: None,
            cloud_init: None,
            init_path: "/sbin/rsl-agent".into(),
            host_agent_port: 19999,
            guest_agent_port: 19999,
            net_ctl_socket: None,
            vsock_socket: Some(vsock.clone()),
            enable_net: false,
            enable_balloon: false,
            enable_audio: false,
            enable_webcam: false,
            enable_gpu_3d: false,
            enable_docker: false,
            gui_binary: None,
            gui_port: 20000,
            log_file: None,
            provision: None,
            guest_user: None,
            default_share_dir: PathBuf::new(),
            default_gui_binary: PathBuf::new(),
            on_config_updated: None,
            active_distro: "ubuntu".into(),
            config_dir: None,
            allow_host_exec: false,
            allow_ssh_agent: false,
            allow_screen_capture: false,
        });

        launcher.ensure_interop_server();
        assert!(
            launcher.ssh_agent_bridge.lock().unwrap().is_none(),
            "SshAgentHostBridge must remain disabled when allow_ssh_agent is false"
        );
        let ssh_sock =
            interop_vsock_socket_path(&vsock, rsl_proto::interop::DEFAULT_SSH_AGENT_PORT);
        assert!(!ssh_sock.exists());

        if let Some(mut srv) = launcher.interop_server.lock().unwrap().take() {
            srv.stop();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_format_guest_hostname() {
        assert_eq!(format_guest_hostname("shredder"), "shredder-rsl");
        assert_eq!(format_guest_hostname("My-Renku.local"), "my-renku-rsl");
        assert_eq!(format_guest_hostname("  foo__bar!! "), "foo-bar-rsl");
        assert_eq!(format_guest_hostname(""), "renku-rsl");
        assert_eq!(format_guest_hostname("---"), "renku-rsl");
        let long = "a".repeat(80);
        let formatted = format_guest_hostname(&long);
        assert_eq!(formatted.len(), 63);
        assert!(formatted.ends_with("-rsl"));
    }
}

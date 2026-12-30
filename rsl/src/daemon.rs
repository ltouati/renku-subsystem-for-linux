// SPDX-License-Identifier: MIT
//! `rsld` background VM manager and Unix-socket session multiplexer.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rsl_proto::{
    Frame, IdlePolicy, PROTOCOL_VERSION, VmConfigSnapshot, VmControlAction, VmRunState, read_frame,
    write_frame,
};

use crate::notify::{NotificationSink, NotifyLevel};
use crate::{AgentEndpoint, DaemonConfig, PortForwardSink, RouteSink, RunningVm, VmLauncher};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const AGENT_CONNECT_RETRY_DELAY: Duration = Duration::from_millis(25);
const MAX_DAEMON_CLIENTS: usize = 64;
const MIN_FORWARDABLE_PORT: u16 = 1024;

enum AgentStream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl AgentStream {
    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Tcp(s) => Ok(Self::Tcp(s.try_clone()?)),
            Self::Unix(s) => Ok(Self::Unix(s.try_clone()?)),
        }
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            Self::Unix(s) => s.set_write_timeout(dur),
        }
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(how),
            Self::Unix(s) => s.shutdown(how),
        }
    }
}

impl Read for AgentStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for AgentStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Unix(s) => s.flush(),
        }
    }
}

type ClientTx = mpsc::SyncSender<Frame>;

enum AgentWriteCmd {
    Send(Frame),
    Shutdown,
}

type AgentTx = mpsc::SyncSender<AgentWriteCmd>;

fn spawn_agent_writer(mut stream: AgentStream) -> io::Result<AgentTx> {
    let (tx, rx) = mpsc::sync_channel::<AgentWriteCmd>(256);
    thread::Builder::new()
        .name("rsld-agent-tx".to_string())
        .spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    AgentWriteCmd::Send(frame) => {
                        if write_frame(&mut stream, &frame).is_err() {
                            break;
                        }
                    }
                    AgentWriteCmd::Shutdown => {
                        let _ = write_frame(&mut stream, &Frame::Shutdown);
                        let _ = stream.shutdown(Shutdown::Both);
                        break;
                    }
                }
            }
        })?;
    Ok(tx)
}

fn spawn_client_writer(mut stream: UnixStream) -> io::Result<ClientTx> {
    let (tx, rx) = mpsc::sync_channel::<Frame>(512);
    thread::Builder::new()
        .name("rsld-client-tx".to_string())
        .spawn(move || {
            while let Ok(frame) = rx.recv() {
                if write_frame(&mut stream, &frame).is_err() {
                    break;
                }
            }
        })?;
    Ok(tx)
}

struct ActiveVm {
    vm_gen: u64,
    vm: Box<dyn RunningVm>,
    agent_tx: AgentTx,
    agent_connected: Arc<AtomicBool>,
    reader_stop: Arc<AtomicBool>,
    reader_shutdown: AgentStream,
    reader_join: Option<JoinHandle<()>>,
    paused: bool,
    /// Set when the VM was auto-paused by the idle policy (as opposed to manual `rsl --pause`).
    auto_paused_since: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct IdleConfig {
    timeout: Option<Duration>,
    policy: IdlePolicy,
    stop_timeout: Option<Duration>,
}

enum DaemonCmd {
    ShutdownVm {
        reply: mpsc::SyncSender<()>,
    },
    VmControl {
        action: VmControlAction,
        reply: mpsc::SyncSender<Frame>,
    },
    ListRoutes {
        reply: mpsc::SyncSender<Vec<rsl_proto::ActiveRouteInfo>>,
    },
    VmSetConfig {
        config: VmConfigSnapshot,
        restart_if_running: bool,
        reply: mpsc::SyncSender<Frame>,
    },
    SwitchDistro {
        name: String,
        restart_if_running: bool,
        reply: mpsc::SyncSender<Frame>,
    },
    OpenSession {
        argv: Vec<String>,
        env: Vec<(String, String)>,
        cwd: String,
        pty: Option<rsl_proto::WinSize>,
        client_tx: ClientTx,
        reply: mpsc::SyncSender<Result<(u32, AgentTx), String>>,
    },
    ClientDisconnected {
        sid: u32,
    },
    AgentSessionFrame {
        sid: u32,
        frame: Frame,
        is_exit: bool,
    },
    AgentResourceStats {
        cpu_pct_tenths: u16,
        mem_used_mib: u32,
        mem_total_mib: u32,
    },
    AgentDisconnected {
        vm_gen: u64,
    },
    StopDaemon,
}

struct DaemonActor {
    cfg: DaemonConfig,
    idle_cfg: IdleConfig,
    launcher: Box<dyn VmLauncher>,
    vm_state: Option<ActiveVm>,
    next_vm_gen: u64,
    router: HashMap<u32, ClientTx>,
    next_session_id: u32,
    idle_since: Option<Instant>,
    resource_stats: Option<(u16, u32, u32)>,
    balloon_reclaimed_mib: u32,
    notifier: Option<Arc<dyn NotificationSink>>,
    stopping: bool,
    cmd_tx: mpsc::SyncSender<DaemonCmd>,
}

impl DaemonActor {
    fn emit_notify(&self, level: NotifyLevel, title: &str, body: impl AsRef<str>) {
        if let Some(ref sink) = self.notifier {
            sink.send(level, title, body.as_ref());
        }
    }

    fn distro_label(&self) -> String {
        let name = self.launcher.config_snapshot().active_distro;
        if name.trim().is_empty() {
            "Linux".to_string()
        } else {
            name
        }
    }

    fn alloc_session_id(&mut self) -> u32 {
        loop {
            let id = self.next_session_id;
            self.next_session_id = self.next_session_id.wrapping_add(1);
            if id != 0 {
                return id;
            }
        }
    }

    fn mark_activity(&mut self) {
        self.idle_since = None;
        if self.balloon_reclaimed_mib > 0 {
            self.balloon_reclaimed_mib = 0;
            self.launcher.set_balloon_target_mib(0);
        }
    }

    fn check_mark_idle(&mut self) {
        if self.router.is_empty() && self.idle_since.is_none() {
            self.idle_since = Some(Instant::now());
        }
    }

    /// Ensure the Linux VM is booted and the persistent `rsl-agent` control stream is connected.
    fn ensure_agent_tx(&mut self, notify_on_boot: bool) -> anyhow::Result<AgentTx> {
        if let Some(active) = self.vm_state.as_mut() {
            if active.vm.is_alive() {
                if active.paused {
                    active.vm.resume()?;
                    active.paused = false;
                    active.auto_paused_since = None;
                }
                if active.agent_connected.load(Ordering::Acquire) {
                    return Ok(active.agent_tx.clone());
                }
                // VM is still alive, but the control stream dropped: reconnect cleanly.
                if let Some(j) = active.reader_join.take() {
                    let _ = j.join();
                }
                let endpoint = active.vm.agent_endpoint();
                if let Ok(stream) =
                    connect_and_handshake(&endpoint, &mut *active.vm, self.cfg.boot_timeout)
                {
                    let reader_stream = stream.try_clone()?;
                    let reader_shutdown = stream.try_clone()?;
                    let agent_tx = spawn_agent_writer(stream)?;
                    let connected = Arc::new(AtomicBool::new(true));
                    let reader_stop = Arc::new(AtomicBool::new(false));
                    let conn_clone = Arc::clone(&connected);
                    let stop_clone = Arc::clone(&reader_stop);
                    let sink = active.vm.port_sink();
                    let route_sink = active.vm.route_sink();
                    let cmd_tx = self.cmd_tx.clone();
                    let reserved_ports = self.launcher.reserved_ports();
                    let active_distro = self.launcher.config_snapshot().active_distro;
                    let vm_gen = active.vm_gen;
                    let reader_join = thread::Builder::new()
                        .name("rsld-agent-rx".to_string())
                        .spawn(move || {
                            run_agent_reader(
                                reader_stream,
                                vm_gen,
                                cmd_tx,
                                reserved_ports,
                                active_distro,
                                conn_clone,
                                stop_clone,
                                sink,
                                route_sink,
                            );
                        })?;
                    active.agent_tx = agent_tx.clone();
                    active.agent_connected = connected;
                    active.reader_stop = reader_stop;
                    active.reader_shutdown = reader_shutdown;
                    active.reader_join = Some(reader_join);
                    self.mark_activity();
                    return Ok(agent_tx);
                }
            }
            // Previous VM died or became unreachable; clean it up and re-launch.
            if let Some(mut dead) = self.vm_state.take() {
                dead.vm.kill();
                if let Some(j) = dead.reader_join.take() {
                    let _ = j.join();
                }
            }
        }

        let mut vm = self.launcher.launch()?;
        let endpoint = vm.agent_endpoint();
        let stream = match connect_and_handshake(&endpoint, &mut *vm, self.cfg.boot_timeout) {
            Ok(s) => s,
            Err(e) => {
                vm.kill();
                return Err(e);
            }
        };

        let reader_stream = stream.try_clone()?;
        let reader_shutdown = stream.try_clone()?;
        let agent_tx = spawn_agent_writer(stream)?;
        let agent_connected = Arc::new(AtomicBool::new(true));
        let reader_stop = Arc::new(AtomicBool::new(false));
        let conn_clone = Arc::clone(&agent_connected);
        let stop_clone = Arc::clone(&reader_stop);
        let sink = vm.port_sink();
        let route_sink = vm.route_sink();
        let cmd_tx = self.cmd_tx.clone();
        let reserved_ports = self.launcher.reserved_ports();
        let active_distro = self.launcher.config_snapshot().active_distro;

        self.next_vm_gen = self.next_vm_gen.wrapping_add(1);
        let vm_gen = self.next_vm_gen;
        let reader_join = thread::Builder::new()
            .name("rsld-agent-rx".to_string())
            .spawn(move || {
                run_agent_reader(
                    reader_stream,
                    vm_gen,
                    cmd_tx,
                    reserved_ports,
                    active_distro,
                    conn_clone,
                    stop_clone,
                    sink,
                    route_sink,
                );
            })?;

        self.vm_state = Some(ActiveVm {
            vm_gen,
            vm,
            agent_tx: agent_tx.clone(),
            agent_connected,
            reader_stop,
            reader_shutdown,
            reader_join: Some(reader_join),
            paused: false,
            auto_paused_since: None,
        });
        self.mark_activity();
        if notify_on_boot {
            let cfg = self.launcher.config_snapshot();
            let distro = if cfg.active_distro.trim().is_empty() {
                "Linux".to_string()
            } else {
                cfg.active_distro
            };
            self.emit_notify(
                NotifyLevel::Information,
                "Linux VM Started",
                format!(
                    "{distro} ({} vCPU, {} MiB) is ready.",
                    cfg.cpus, cfg.memory_mib
                ),
            );
        }
        #[cfg(target_os = "haiku")]
        {
            // Refresh Deskbar Applications/Linux shortcuts (real app PNG icons + prune
            // any shortcuts whose binaries no longer exist inside this Linux VM).
            let sock = self.cfg.socket_path.clone();
            let _ = std::thread::Builder::new()
                .name("rsl-shortcut-sync".into())
                .spawn(move || {
                    let rsl_bin = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(|d| d.join("rsl")))
                        .filter(|p| p.is_file())
                        .unwrap_or_else(|| PathBuf::from("/boot/system/bin/rsl"));
                    let _ = std::process::Command::new(rsl_bin)
                        .arg("--socket")
                        .arg(&sock)
                        .args(["--sync-shortcuts", "--prune"])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                });
        }
        Ok(agent_tx)
    }

    fn vm_status_frame(&mut self, ok: bool, message: impl Into<String>) -> Frame {
        let state = if let Some(active) = self.vm_state.as_mut() {
            if active.vm.is_alive() {
                if active.paused {
                    VmRunState::Paused
                } else {
                    VmRunState::Running
                }
            } else {
                if let Some(mut dead) = self.vm_state.take() {
                    dead.vm.kill();
                    if let Some(j) = dead.reader_join.take() {
                        let _ = j.join();
                    }
                }
                VmRunState::Stopped
            }
        } else {
            VmRunState::Stopped
        };
        let active_sessions = self.router.len() as u32;
        let mut config = self.launcher.config_snapshot();
        let ic = self.idle_cfg;
        config.idle_timeout_secs = ic.timeout.map_or(0, |d| d.as_secs());
        config.idle_policy = ic.policy;
        config.idle_stop_timeout_secs = ic.stop_timeout.map_or(0, |d| d.as_secs());
        let message = message.into();
        let msg_str = if message.is_empty() && state == VmRunState::Running {
            if let Some((cpu_tenths, used_mib, total_mib)) = self.resource_stats {
                let reclaimed = self.balloon_reclaimed_mib;
                if reclaimed > 0 {
                    format!(
                        "CPU {}.{}% · RAM {} / {} MiB (reclaimed {} MiB)",
                        cpu_tenths / 10,
                        cpu_tenths % 10,
                        used_mib,
                        total_mib,
                        reclaimed
                    )
                } else {
                    format!(
                        "CPU {}.{}% · RAM {} / {} MiB",
                        cpu_tenths / 10,
                        cpu_tenths % 10,
                        used_mib,
                        total_mib
                    )
                }
            } else {
                String::new()
            }
        } else {
            message
        };
        Frame::VmStatus {
            state,
            active_sessions,
            config,
            ok,
            message: msg_str,
        }
    }

    fn pause_vm(&mut self) -> anyhow::Result<()> {
        let Some(active) = self.vm_state.as_mut() else {
            anyhow::bail!("VM is not running");
        };
        if !active.vm.is_alive() {
            anyhow::bail!("VM is not running");
        }
        if !active.paused {
            active.vm.pause()?;
            active.paused = true;
        }
        // Manual pause must not be auto-stopped by the idle policy.
        active.auto_paused_since = None;
        Ok(())
    }

    fn auto_pause_vm(&mut self) -> bool {
        if !self.router.is_empty() || self.idle_since.is_none() {
            return false;
        }
        let Some(active) = self.vm_state.as_mut() else {
            return false;
        };
        if !active.vm.is_alive() || active.paused {
            return false;
        }
        if active.vm.pause().is_err() {
            return false;
        }
        active.paused = true;
        active.auto_paused_since = Some(Instant::now());
        true
    }

    fn resume_vm(&mut self) -> anyhow::Result<()> {
        let Some(active) = self.vm_state.as_mut() else {
            anyhow::bail!("VM is not running");
        };
        if !active.vm.is_alive() {
            anyhow::bail!("VM is not running");
        }
        if active.paused {
            active.vm.resume()?;
            active.paused = false;
            active.auto_paused_since = None;
            self.mark_activity();
        }
        Ok(())
    }

    fn handle_vm_control(&mut self, action: VmControlAction) -> Frame {
        match action {
            VmControlAction::Status => self.vm_status_frame(true, ""),
            VmControlAction::Start => match self.ensure_agent_tx(true) {
                Ok(_) => self.vm_status_frame(true, "VM started"),
                Err(e) => {
                    let distro = self.distro_label();
                    self.emit_notify(
                        NotifyLevel::Error,
                        "Linux VM Start Failed",
                        format!("{distro}: {e}"),
                    );
                    self.vm_status_frame(false, format!("Failed to start VM: {e}"))
                }
            },
            VmControlAction::Stop => {
                if self.shutdown_vm() {
                    let distro = self.distro_label();
                    self.emit_notify(
                        NotifyLevel::Information,
                        "Linux VM Stopped",
                        format!("{distro} shut down cleanly."),
                    );
                }
                self.vm_status_frame(true, "VM stopped")
            }
            VmControlAction::Pause => match self.pause_vm() {
                Ok(()) => {
                    let distro = self.distro_label();
                    self.emit_notify(
                        NotifyLevel::Information,
                        "Linux VM Paused",
                        format!("{distro} execution paused."),
                    );
                    self.vm_status_frame(true, "VM paused")
                }
                Err(e) => self.vm_status_frame(false, e.to_string()),
            },
            VmControlAction::Resume => match self.resume_vm() {
                Ok(()) => {
                    let distro = self.distro_label();
                    self.emit_notify(
                        NotifyLevel::Information,
                        "Linux VM Resumed",
                        format!("{distro} execution resumed."),
                    );
                    self.vm_status_frame(true, "VM resumed")
                }
                Err(e) => self.vm_status_frame(false, e.to_string()),
            },
            VmControlAction::Restart => {
                self.shutdown_vm();
                match self.ensure_agent_tx(false) {
                    Ok(_) => {
                        let cfg = self.launcher.config_snapshot();
                        let distro = self.distro_label();
                        self.emit_notify(
                            NotifyLevel::Information,
                            "Linux VM Restarted",
                            format!(
                                "{distro} ({} vCPU, {} MiB) is ready.",
                                cfg.cpus, cfg.memory_mib
                            ),
                        );
                        self.vm_status_frame(true, "VM restarted")
                    }
                    Err(e) => {
                        let distro = self.distro_label();
                        self.emit_notify(
                            NotifyLevel::Error,
                            "Linux VM Restart Failed",
                            format!("{distro}: {e}"),
                        );
                        self.vm_status_frame(false, format!("Failed to restart VM: {e}"))
                    }
                }
            }
        }
    }

    fn handle_vm_set_config(
        &mut self,
        cfg: &VmConfigSnapshot,
        restart_if_running: bool,
    ) -> Frame {
        if let Err(e) = self.launcher.update_config(cfg) {
            return self.vm_status_frame(false, e.to_string());
        }
        self.idle_cfg.timeout = (cfg.idle_timeout_secs > 0)
            .then(|| Duration::from_secs(cfg.idle_timeout_secs));
        self.idle_cfg.policy = cfg.idle_policy;
        self.idle_cfg.stop_timeout = (cfg.idle_stop_timeout_secs > 0)
            .then(|| Duration::from_secs(cfg.idle_stop_timeout_secs));

        let was_running = self.vm_state.as_mut().is_some_and(|a| a.vm.is_alive());
        if restart_if_running && was_running {
            self.shutdown_vm();
            match self.ensure_agent_tx(false) {
                Ok(_) => {
                    let distro = self.distro_label();
                    self.emit_notify(
                        NotifyLevel::Information,
                        "Linux VM Restarted",
                        format!("{distro} applied updated VM configuration."),
                    );
                    self.vm_status_frame(true, "Configuration applied and VM restarted")
                }
                Err(e) => {
                    let distro = self.distro_label();
                    self.emit_notify(
                        NotifyLevel::Error,
                        "Linux VM Restart Failed",
                        format!("{distro}: {e}"),
                    );
                    self.vm_status_frame(
                        false,
                        format!("Configuration saved, but VM restart failed: {e}"),
                    )
                }
            }
        } else {
            self.vm_status_frame(
                true,
                if was_running {
                    "Configuration saved (will apply on next VM restart)"
                } else {
                    "Configuration saved"
                },
            )
        }
    }

    fn handle_switch_distro(&mut self, name: &str, restart_if_running: bool) -> Frame {
        let current = self.launcher.config_snapshot();
        if current.active_distro == name {
            return self.vm_status_frame(true, format!("Already using distro '{name}'"));
        }
        // Validate the target distro exists before tearing down any running VM.
        if let Err(e) = self.launcher.validate_distro(name) {
            return self.vm_status_frame(false, e.to_string());
        }
        let was_running = self.vm_state.as_mut().is_some_and(|a| a.vm.is_alive());
        if was_running {
            self.shutdown_vm();
        }
        let new_idle = match self.launcher.switch_distro(name) {
            Ok(idle) => idle,
            Err(e) => return self.vm_status_frame(false, e.to_string()),
        };
        self.idle_cfg.timeout = (new_idle.idle_timeout_secs > 0)
            .then(|| Duration::from_secs(new_idle.idle_timeout_secs));
        self.idle_cfg.policy = new_idle.idle_policy;
        self.idle_cfg.stop_timeout = (new_idle.idle_stop_timeout_secs > 0)
            .then(|| Duration::from_secs(new_idle.idle_stop_timeout_secs));
        if was_running && restart_if_running {
            match self.ensure_agent_tx(false) {
                Ok(_) => {
                    self.emit_notify(
                        NotifyLevel::Information,
                        "Switched Linux Distro",
                        format!("Switched to {name} and started VM."),
                    );
                    self.vm_status_frame(true, format!("Switched to '{name}' and started VM"))
                }
                Err(e) => {
                    self.emit_notify(
                        NotifyLevel::Error,
                        "Linux VM Start Failed",
                        format!("Switched to {name}, but VM start failed: {e}"),
                    );
                    self.vm_status_frame(
                        false,
                        format!("Switched to '{name}' but VM start failed: {e}"),
                    )
                }
            }
        } else {
            self.emit_notify(
                NotifyLevel::Information,
                "Switched Linux Distro",
                format!("Active distribution is now {name}."),
            );
            self.vm_status_frame(true, format!("Switched active distro to '{name}'"))
        }
    }

    fn shutdown_vm(&mut self) -> bool {
        self.resource_stats = None;
        self.balloon_reclaimed_mib = 0;
        let mut was_active = false;
        if let Some(mut active) = self.vm_state.take() {
            was_active = true;
            if active.paused {
                let _ = active.vm.resume();
                active.paused = false;
                active.auto_paused_since = None;
            }
            active.reader_stop.store(true, Ordering::Release);
            let _ = active.agent_tx.try_send(AgentWriteCmd::Shutdown);
            active.vm.wait_exit(SHUTDOWN_GRACE);
            if active.vm.is_alive() {
                active.vm.kill();
            }
            let _ = active.reader_shutdown.shutdown(Shutdown::Both);
            if let Some(j) = active.reader_join.take() {
                let _ = j.join();
            }
        }
        // Fail any lingering routed sessions cleanly.
        for (_, client_tx) in self.router.drain() {
            let _ = client_tx.try_send(Frame::Exit { id: 1, code: 1 });
        }
        self.idle_since = None;
        was_active
    }

    fn maybe_handle_idle(&mut self) {
        let ic = self.idle_cfg;
        let Some(timeout) = ic.timeout else {
            return;
        };
        if !self.router.is_empty() {
            return;
        }
        let Some((is_paused, auto_paused_since)) = self
            .vm_state
            .as_ref()
            .map(|a| (a.paused, a.auto_paused_since))
        else {
            return;
        };

        if !is_paused {
            let expired = self.idle_since.is_some_and(|t| t.elapsed() >= timeout);
            if !expired {
                return;
            }
            match ic.policy {
                IdlePolicy::Stop => {
                    if self.shutdown_vm() {
                        let distro = self.distro_label();
                        self.emit_notify(
                            NotifyLevel::Information,
                            "Linux VM Auto-Stopped",
                            format!("{distro} stopped after idle timeout to free memory."),
                        );
                    }
                }
                IdlePolicy::Pause | IdlePolicy::PauseThenStop => {
                    if self.auto_pause_vm() {
                        let distro = self.distro_label();
                        self.emit_notify(
                            NotifyLevel::Information,
                            "Linux VM Auto-Paused",
                            format!("{distro} paused after idle timeout (0% CPU, instant resume)."),
                        );
                    }
                }
            }
        } else if let Some(paused_since) = auto_paused_since {
            let should_stop = match ic.policy {
                IdlePolicy::Stop => true,
                IdlePolicy::Pause => false,
                IdlePolicy::PauseThenStop => ic
                    .stop_timeout
                    .is_some_and(|st| paused_since.elapsed() >= st),
            };
            if should_stop && self.shutdown_vm() {
                let distro = self.distro_label();
                self.emit_notify(
                    NotifyLevel::Information,
                    "Linux VM Auto-Stopped",
                    format!("{distro} stopped after idle pause timeout to free memory."),
                );
            }
        }
    }

    fn next_idle_timeout(&self) -> Option<Duration> {
        let ic = self.idle_cfg;
        let timeout = ic.timeout?;
        if !self.router.is_empty() {
            return None;
        }
        let (is_paused, auto_paused_since) = self
            .vm_state
            .as_ref()
            .map(|a| (a.paused, a.auto_paused_since))?;

        if !is_paused {
            let since = self.idle_since?;
            Some(timeout.saturating_sub(since.elapsed()).max(Duration::from_millis(1)))
        } else if let Some(paused_since) = auto_paused_since
            && ic.policy == IdlePolicy::PauseThenStop
            && let Some(stop_timeout) = ic.stop_timeout
        {
            Some(
                stop_timeout
                    .saturating_sub(paused_since.elapsed())
                    .max(Duration::from_millis(1)),
            )
        } else {
            None
        }
    }

    fn run(mut self, cmd_rx: mpsc::Receiver<DaemonCmd>) {
        loop {
            self.maybe_handle_idle();
            let cmd = match self.next_idle_timeout() {
                Some(dur) => match cmd_rx.recv_timeout(dur) {
                    Ok(c) => c,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
                None => match cmd_rx.recv() {
                    Ok(c) => c,
                    Err(_) => break,
                },
            };

            match cmd {
                DaemonCmd::ShutdownVm { reply } => {
                    if self.shutdown_vm() {
                        let distro = self.distro_label();
                        self.emit_notify(
                            NotifyLevel::Information,
                            "Linux VM Stopped",
                            format!("{distro} shut down cleanly."),
                        );
                    }
                    let _ = reply.send(());
                }
                DaemonCmd::VmControl { action, reply } => {
                    let resp = self.handle_vm_control(action);
                    let _ = reply.send(resp);
                }
                DaemonCmd::ListRoutes { reply } => {
                    let routes = self
                        .vm_state
                        .as_ref()
                        .and_then(|a| a.vm.route_sink())
                        .map(|rs| rs.snapshot_routes())
                        .unwrap_or_default();
                    let _ = reply.send(routes);
                }
                DaemonCmd::VmSetConfig {
                    config,
                    restart_if_running,
                    reply,
                } => {
                    let resp = self.handle_vm_set_config(&config, restart_if_running);
                    let _ = reply.send(resp);
                }
                DaemonCmd::SwitchDistro {
                    name,
                    restart_if_running,
                    reply,
                } => {
                    let resp = self.handle_switch_distro(&name, restart_if_running);
                    let _ = reply.send(resp);
                }
                DaemonCmd::OpenSession {
                    argv,
                    env,
                    cwd,
                    pty,
                    client_tx,
                    reply,
                } => {
                    self.mark_activity();
                    match self.ensure_agent_tx(true) {
                        Ok(agent_tx) => {
                            let sid = self.alloc_session_id();
                            self.router.insert(sid, client_tx);
                            let fwd = Frame::OpenSession {
                                id: sid,
                                argv,
                                env,
                                cwd,
                                pty,
                            };
                            if agent_tx.try_send(AgentWriteCmd::Send(fwd)).is_err() {
                                self.router.remove(&sid);
                                let _ = reply.send(Err("agent writer saturated or closed".to_string()));
                            } else {
                                let _ = reply.send(Ok((sid, agent_tx)));
                            }
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e.to_string()));
                        }
                    }
                }
                DaemonCmd::ClientDisconnected { sid } => {
                    if self.router.remove(&sid).is_some() {
                        if let Some(active) = self.vm_state.as_ref() {
                            let _ = active.agent_tx.try_send(AgentWriteCmd::Send(Frame::Signal {
                                id: sid,
                                sig: libc::SIGHUP,
                            }));
                        }
                        self.check_mark_idle();
                    }
                }
                DaemonCmd::AgentSessionFrame {
                    sid,
                    frame,
                    is_exit,
                } => {
                    let client_opt = if is_exit {
                        self.router.remove(&sid)
                    } else {
                        self.router.get(&sid).cloned()
                    };
                    let mut evicted = false;
                    if let Some(client_tx) = client_opt
                        && client_tx.try_send(frame).is_err()
                        && !is_exit
                    {
                        // Stalled or disconnected client: evict route so DaemonActor never
                        // blocks and rsld memory stays strictly bounded.
                        self.router.remove(&sid);
                        if let Some(active) = self.vm_state.as_ref() {
                            let _ = active.agent_tx.try_send(AgentWriteCmd::Send(Frame::Signal {
                                id: sid,
                                sig: libc::SIGHUP,
                            }));
                        }
                        evicted = true;
                    }
                    if is_exit || evicted {
                        self.check_mark_idle();
                    }
                }
                DaemonCmd::AgentResourceStats {
                    cpu_pct_tenths,
                    mem_used_mib,
                    mem_total_mib,
                } => {
                    self.resource_stats = Some((cpu_pct_tenths, mem_used_mib, mem_total_mib));
                    let is_idle_long = self.router.is_empty()
                        && self
                            .idle_since
                            .is_some_and(|t| t.elapsed() >= Duration::from_secs(20));
                    if is_idle_long && self.launcher.config_snapshot().enable_balloon {
                        let reclaim = mem_total_mib
                            .saturating_sub(mem_used_mib)
                            .saturating_sub(256)
                            .min(mem_total_mib / 2);
                        if reclaim >= 64 && self.balloon_reclaimed_mib != reclaim {
                            self.launcher.set_balloon_target_mib(reclaim);
                            self.balloon_reclaimed_mib = reclaim;
                        }
                    }
                }
                DaemonCmd::AgentDisconnected { vm_gen } => {
                    let is_current_vm = self
                        .vm_state
                        .as_ref()
                        .is_some_and(|active| active.vm_gen == vm_gen);
                    if is_current_vm && !self.stopping {
                        let distro = self.distro_label();
                        self.emit_notify(
                            NotifyLevel::Error,
                            "Linux VM Stopped Unexpectedly",
                            format!("{distro} agent connection closed unexpectedly."),
                        );
                        for (_, client_tx) in self.router.drain() {
                            let _ = client_tx.try_send(Frame::Exit { id: 1, code: 1 });
                        }
                    }
                }
                DaemonCmd::StopDaemon => {
                    self.stopping = true;
                    self.shutdown_vm();
                    self.launcher.stop_persistent_gui();
                    break;
                }
            }
        }
    }
}

fn connect_endpoint(endpoint: &AgentEndpoint) -> io::Result<AgentStream> {
    match endpoint {
        AgentEndpoint::Tcp(addr) => {
            let stream = TcpStream::connect_timeout(addr, Duration::from_millis(250))?;
            let _ = stream.set_nodelay(true);
            Ok(AgentStream::Tcp(stream))
        }
        AgentEndpoint::VsockUnix {
            socket_path,
            guest_port,
        } => {
            let mut stream = UnixStream::connect(socket_path)?;
            let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
            writeln!(stream, "CONNECT {guest_port}")?;
            stream.flush()?;

            // Read "OK <local_port>\n" byte-by-byte so zero framed bytes are over-read.
            let mut line = Vec::with_capacity(32);
            let mut b = [0u8; 1];
            loop {
                stream.read_exact(&mut b)?;
                if b[0] == b'\n' {
                    break;
                }
                line.push(b[0]);
                if line.len() > 64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "vsock bridge handshake line too long",
                    ));
                }
            }
            if !line.starts_with(b"OK ") {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "vsock bridge did not reply OK",
                ));
            }
            Ok(AgentStream::Unix(stream))
        }
    }
}

fn connect_and_handshake(
    endpoint: &AgentEndpoint,
    vm: &mut dyn RunningVm,
    timeout: Duration,
) -> anyhow::Result<AgentStream> {
    let deadline = Instant::now() + timeout;
    let mut last_err: Option<io::Error> = None;

    while Instant::now() < deadline {
        if !vm.is_alive() {
            anyhow::bail!("VM exited before rsl-agent became ready");
        }
        match connect_endpoint(endpoint) {
            Ok(mut stream) => {
                // Keep handshake timeout short (300ms) while guest kernel boots `rsl-agent`.
                let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
                if write_frame(
                    &mut stream,
                    &Frame::Hello {
                        version: PROTOCOL_VERSION,
                    },
                )
                .is_ok()
                    && let Ok(Some(Frame::HelloAck { ok: true, .. })) = read_frame(&mut stream)
                {
                    let _ = stream.set_read_timeout(None);
                    let _ = stream.set_write_timeout(None);
                    return Ok(stream);
                }
            }
            Err(e) => last_err = Some(e),
        }
        thread::sleep(AGENT_CONNECT_RETRY_DELAY);
    }

    anyhow::bail!(
        "Timed out waiting for rsl-agent at {endpoint:?} after {:?} (last err: {last_err:?})",
        timeout
    )
}

#[allow(clippy::too_many_arguments)]
fn run_agent_reader(
    mut reader: AgentStream,
    vm_gen: u64,
    cmd_tx: mpsc::SyncSender<DaemonCmd>,
    reserved_ports: Vec<u16>,
    active_distro: String,
    agent_connected: Arc<AtomicBool>,
    reader_stop: Arc<AtomicBool>,
    port_sink: Option<Arc<dyn PortForwardSink>>,
    route_sink: Option<Arc<dyn RouteSink>>,
) {
    while !reader_stop.load(Ordering::Acquire)
        && let Ok(Some(frame)) = read_frame(&mut reader)
    {
        let (sid, rewritten, is_exit) = match frame {
            Frame::SessionOpened { id, ok, error } => {
                (id, Frame::SessionOpened { id: 1, ok, error }, !ok)
            }
            Frame::Stdout { id, data } => (id, Frame::Stdout { id: 1, data }, false),
            Frame::Stderr { id, data } => (id, Frame::Stderr { id: 1, data }, false),
            Frame::Exit { id, code } => (id, Frame::Exit { id: 1, code }, true),
            Frame::PortUpdate { added, removed } => {
                if let Some(sink) = port_sink.as_ref() {
                    let safe_added: Vec<u16> = added
                        .into_iter()
                        .filter(|p| *p >= MIN_FORWARDABLE_PORT && !reserved_ports.contains(p))
                        .collect();
                    let safe_removed: Vec<u16> = removed
                        .into_iter()
                        .filter(|p| *p >= MIN_FORWARDABLE_PORT && !reserved_ports.contains(p))
                        .collect();
                    if !safe_added.is_empty() || !safe_removed.is_empty() {
                        sink.update_ports(&safe_added, &safe_removed);
                    }
                }
                continue;
            }
            Frame::RoutesUpdate { routes } => {
                if let Some(rsink) = route_sink.as_ref() {
                    rsink.update_routes(&active_distro, &routes);
                }
                continue;
            }
            Frame::ResourceStats {
                cpu_pct_tenths,
                mem_used_mib,
                mem_total_mib,
            } => {
                let _ = cmd_tx.try_send(DaemonCmd::AgentResourceStats {
                    cpu_pct_tenths,
                    mem_used_mib,
                    mem_total_mib,
                });
                continue;
            }
            Frame::Pong => continue,
            _ => continue,
        };

        let mut pending = DaemonCmd::AgentSessionFrame {
            sid,
            frame: rewritten,
            is_exit,
        };
        loop {
            match cmd_tx.try_send(pending) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(cmd)) => {
                    if reader_stop.load(Ordering::Acquire) {
                        break;
                    }
                    pending = cmd;
                    thread::sleep(Duration::from_millis(2));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    reader_stop.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }

    agent_connected.store(false, Ordering::Release);
    if let Some(rsink) = route_sink.as_ref() {
        rsink.clear_routes();
    }
    if !reader_stop.load(Ordering::Acquire) {
        let _ = cmd_tx.try_send(DaemonCmd::AgentDisconnected { vm_gen });
    }
}

fn handle_client(mut reader: UnixStream, cmd_tx: mpsc::SyncSender<DaemonCmd>) {
    let Ok(writer_clone) = reader.try_clone() else {
        return;
    };
    let Ok(client_tx) = spawn_client_writer(writer_clone) else {
        return;
    };

    // Handshake with `rsl` client
    match read_frame(&mut reader) {
        Ok(Some(Frame::Hello { version })) if version == PROTOCOL_VERSION => {
            let _ = client_tx.send(Frame::HelloAck {
                version: PROTOCOL_VERSION,
                ok: true,
            });
        }
        _ => return,
    }

    let mut owned_sid: Option<u32> = None;
    let mut agent_tx_opt: Option<AgentTx> = None;

    while let Ok(Some(frame)) = read_frame(&mut reader) {
        match frame {
            Frame::Ping => {
                let _ = client_tx.send(Frame::Pong);
            }
            Frame::Shutdown => {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if cmd_tx.send(DaemonCmd::ShutdownVm { reply: reply_tx }).is_ok() {
                    let _ = reply_rx.recv();
                }
                let _ = client_tx.send(Frame::Pong);
                break;
            }
            Frame::VmControl { action } => {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if cmd_tx
                    .send(DaemonCmd::VmControl {
                        action,
                        reply: reply_tx,
                    })
                    .is_ok()
                    && let Ok(resp) = reply_rx.recv()
                {
                    let _ = client_tx.send(resp);
                }
            }
            Frame::ListRoutes => {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                let routes = if cmd_tx.send(DaemonCmd::ListRoutes { reply: reply_tx }).is_ok() {
                    reply_rx.recv().unwrap_or_default()
                } else {
                    Vec::new()
                };
                let _ = client_tx.send(Frame::RoutesList { routes });
            }
            Frame::VmSetConfig {
                config,
                restart_if_running,
            } => {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if cmd_tx
                    .send(DaemonCmd::VmSetConfig {
                        config,
                        restart_if_running,
                        reply: reply_tx,
                    })
                    .is_ok()
                    && let Ok(resp) = reply_rx.recv()
                {
                    let _ = client_tx.send(resp);
                }
            }
            Frame::SwitchDistro {
                name,
                restart_if_running,
            } => {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if cmd_tx
                    .send(DaemonCmd::SwitchDistro {
                        name,
                        restart_if_running,
                        reply: reply_tx,
                    })
                    .is_ok()
                    && let Ok(resp) = reply_rx.recv()
                {
                    let _ = client_tx.send(resp);
                }
            }
            Frame::OpenSession {
                argv,
                env,
                cwd,
                pty,
                ..
            } => {
                if owned_sid.is_some() {
                    let _ = client_tx.send(Frame::SessionOpened {
                        id: 1,
                        ok: false,
                        error: "session already open on this client connection".to_string(),
                    });
                    continue;
                }
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if cmd_tx
                    .send(DaemonCmd::OpenSession {
                        argv,
                        env,
                        cwd,
                        pty,
                        client_tx: client_tx.clone(),
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    let _ = client_tx.send(Frame::SessionOpened {
                        id: 1,
                        ok: false,
                        error: "daemon stopped".to_string(),
                    });
                    break;
                }
                match reply_rx.recv() {
                    Ok(Ok((sid, agent_tx))) => {
                        owned_sid = Some(sid);
                        agent_tx_opt = Some(agent_tx);
                    }
                    Ok(Err(err)) => {
                        let _ = client_tx.send(Frame::SessionOpened {
                            id: 1,
                            ok: false,
                            error: err,
                        });
                        break;
                    }
                    Err(_) => {
                        let _ = client_tx.send(Frame::SessionOpened {
                            id: 1,
                            ok: false,
                            error: "daemon stopped".to_string(),
                        });
                        break;
                    }
                }
            }
            Frame::Stdin { data, .. } => {
                if let (Some(sid), Some(atx)) = (owned_sid, agent_tx_opt.as_ref()) {
                    let _ = atx.send(AgentWriteCmd::Send(Frame::Stdin { id: sid, data }));
                }
            }
            Frame::Resize { rows, cols, .. } => {
                if let (Some(sid), Some(atx)) = (owned_sid, agent_tx_opt.as_ref()) {
                    let _ = atx.send(AgentWriteCmd::Send(Frame::Resize {
                        id: sid,
                        rows,
                        cols,
                    }));
                }
            }
            Frame::Signal { sig, .. } => {
                if let (Some(sid), Some(atx)) = (owned_sid, agent_tx_opt.as_ref()) {
                    let _ = atx.send(AgentWriteCmd::Send(Frame::Signal { id: sid, sig }));
                }
            }
            _ => {}
        }
    }

    // If the client dropped while its session was still active, clean up and signal the child.
    if let Some(sid) = owned_sid {
        let _ = cmd_tx.send(DaemonCmd::ClientDisconnected { sid });
    }
}

fn set_nonblocking_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if fd_flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Running `rsld` background daemon instance.
pub struct RslDaemon {
    cmd_tx: mpsc::SyncSender<DaemonCmd>,
    stop: Arc<AtomicBool>,
    wake_tx: OwnedFd,
    socket_path: PathBuf,
    accept_join: Option<JoinHandle<()>>,
    supervisor_join: Option<JoinHandle<()>>,
}

impl RslDaemon {
    pub fn start(cfg: DaemonConfig, launcher: Box<dyn VmLauncher>) -> anyhow::Result<Self> {
        Self::start_with_notifier(cfg, launcher, None)
    }

    pub fn start_with_notifier(
        cfg: DaemonConfig,
        mut launcher: Box<dyn VmLauncher>,
        notifier: Option<Arc<dyn NotificationSink>>,
    ) -> anyhow::Result<Self> {
        let listener = rsl_proto::bind_private_unix_listener(&cfg.socket_path).map_err(|e| {
            if e.kind() == io::ErrorKind::AddrInUse {
                anyhow::anyhow!(
                    "Another rsld daemon is already listening on '{}'",
                    cfg.socket_path.display()
                )
            } else {
                e.into()
            }
        })?;
        listener.set_nonblocking(true)?;

        let mut fds = [-1i32; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let wake_rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wake_tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_nonblocking_cloexec(wake_rx.as_raw_fd())?;
        set_nonblocking_cloexec(wake_tx.as_raw_fd())?;

        let socket_path = cfg.socket_path.clone();
        // Launch persistent GUI renderer & Deskbar tray (if --gui enabled) now that socket is bound.
        if let Err(e) = launcher.start_persistent_gui(&socket_path) {
            eprintln!("rsld warning: persistent GUI launch failed: {e}");
        }

        let initial_idle_cfg = IdleConfig {
            timeout: cfg.idle_timeout,
            policy: cfg.idle_policy,
            stop_timeout: cfg.idle_stop_timeout,
        };
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<DaemonCmd>(1024);
        let actor = DaemonActor {
            cfg,
            idle_cfg: initial_idle_cfg,
            launcher,
            vm_state: None,
            next_vm_gen: 0,
            router: HashMap::new(),
            next_session_id: 1,
            idle_since: None,
            resource_stats: None,
            balloon_reclaimed_mib: 0,
            notifier,
            stopping: false,
            cmd_tx: cmd_tx.clone(),
        };
        let supervisor_join = thread::Builder::new()
            .name("rsld-supervisor".to_string())
            .spawn(move || {
                actor.run(cmd_rx);
            })?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_loop = Arc::clone(&stop);
        let accept_cmd_tx = cmd_tx.clone();
        let accept_join = thread::Builder::new()
            .name("rsld-accept".to_string())
            .spawn(move || {
                run_accept_loop(listener, wake_rx, stop_loop, accept_cmd_tx);
            })?;

        Ok(Self {
            cmd_tx,
            stop,
            wake_tx,
            socket_path,
            accept_join: Some(accept_join),
            supervisor_join: Some(supervisor_join),
        })
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        let b = 1u8;
        let _ = unsafe {
            libc::write(
                self.wake_tx.as_raw_fd(),
                (&raw const b).cast::<libc::c_void>(),
                1,
            )
        };
        if let Some(j) = self.accept_join.take() {
            let _ = j.join();
        }
        let _ = self.cmd_tx.send(DaemonCmd::StopDaemon);
        if let Some(j) = self.supervisor_join.take() {
            let _ = j.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for RslDaemon {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn drain_pipe(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

struct ClientSlotGuard(Arc<AtomicUsize>);

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn run_accept_loop(
    listener: UnixListener,
    wake_rx: OwnedFd,
    stop: Arc<AtomicBool>,
    cmd_tx: mpsc::SyncSender<DaemonCmd>,
) {
    let active_clients = Arc::new(AtomicUsize::new(0));
    let mut pfds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_rx.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    while !stop.load(Ordering::Acquire) {
        pfds[0].revents = 0;
        pfds[1].revents = 0;
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if (pfds[1].revents & libc::POLLIN) != 0 {
            drain_pipe(wake_rx.as_raw_fd());
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        if (pfds[0].revents & libc::POLLIN) != 0 {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        #[allow(deprecated)]
                        if active_clients
                            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                (n < MAX_DAEMON_CLIENTS).then_some(n + 1)
                            })
                            .is_err()
                        {
                            drop(stream);
                            continue;
                        }
                        let _ = stream.set_nonblocking(false);
                        let tx = cmd_tx.clone();
                        let guard = ClientSlotGuard(Arc::clone(&active_clients));
                        if thread::Builder::new()
                            .name("rsld-client".to_string())
                            .spawn(move || {
                                let _guard = guard;
                                handle_client(stream, tx);
                            })
                            .is_err()
                        {
                            // `guard` drops here and releases the slot.
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    }
}

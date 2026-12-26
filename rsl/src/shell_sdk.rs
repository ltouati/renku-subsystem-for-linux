// SPDX-License-Identifier: MIT
//! RenkuShell SDK integrations for RSL:
//!
//! - **Control Center Widgets**:
//!   - [`RslVmToggleWidget`] (`rsl-cc-vm`): compact toggle tile to start/stop the Linux VM
//!   - [`RslShellActionWidget`] (`rsl-cc-shell`): compact quick-action tile to launch Linux Terminal
//!   - [`RslResourcesWidget`] (`rsl-cc-resources`): live CPU/RAM meter card shown in both
//!     Control Center and Notification Center's Today strip (`WidgetSurface::Both`)
//! - **Notification Center Customizer**:
//!   - [`RslNotificationCustomizer`] (`rsl-notify-customizer`): badges, accents, icons,
//!     error pinning, and inline action buttons (`Start VM`, `Stop VM`, `Resume VM`,
//!     `Open Terminal`) for `RSL` notifications.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use renku_shell_sdk::{
    ActionOutcome, ControlCenterWidget, NotificationAction, NotificationCustomization,
    NotificationCustomizer, NotificationRecord, WidgetSpec, WidgetSurface,
};
use rsl_proto::{Frame, PROTOCOL_VERSION, VmControlAction, VmRunState, read_frame, write_frame};

use crate::DEFAULT_SOCKET_PATH;
use crate::client::VmStatusReply;
use crate::notify::RSL_NOTIFICATION_GROUP;

/// Accent palette for RSL widgets and notifications.
pub const RSL_ACCENT_ORANGE: &str = "#e07a22";
pub const RSL_ACCENT_GREEN: &str = "#2f9e44";
pub const RSL_ACCENT_AMBER: &str = "#d97706";
pub const RSL_ACCENT_RED: &str = "#d94848";

/// Render timeout kept strictly below RenkuShell's 500 ms plugin render budget.
pub const RENDER_IO_TIMEOUT: Duration = Duration::from_millis(280);
/// Action timeout kept strictly below RenkuShell's 3 s plugin action budget.
pub const ACTION_IO_TIMEOUT: Duration = Duration::from_millis(2200);

/// Resolve the `rsld` Unix socket path from `RSL_SOCKET` or the default path.
#[must_use]
pub fn resolve_socket_path() -> PathBuf {
    std::env::var_os("RSL_SOCKET")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH))
}

/// Parsed live resource telemetry from `rsld`'s `VmStatus::message`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResourceTelemetry {
    pub cpu_pct: f32,
    pub mem_used_mib: u32,
    pub mem_total_mib: u32,
    pub reclaimed_mib: u32,
}

impl ResourceTelemetry {
    #[must_use]
    pub fn mem_ratio(self) -> f32 {
        if self.mem_total_mib == 0 {
            0.0
        } else {
            (self.mem_used_mib as f32 / self.mem_total_mib as f32).clamp(0.0, 1.0)
        }
    }
}

/// Parse `rsld`'s telemetry string, e.g.:
/// `"CPU 12.4% · RAM 512 / 2048 MiB"` or
/// `"CPU 3.0% · RAM 400 / 2048 MiB (reclaimed 256 MiB)"`.
#[must_use]
pub fn parse_resource_telemetry(msg: &str) -> Option<ResourceTelemetry> {
    let cpu_idx = msg.find("CPU ")?;
    let after_cpu = &msg[cpu_idx + 4..];
    let pct_idx = after_cpu.find('%')?;
    let cpu_pct = after_cpu[..pct_idx].trim().parse::<f32>().ok()?;
    if !cpu_pct.is_finite() {
        return None;
    }

    let ram_idx = msg.find("RAM ")?;
    let after_ram = &msg[ram_idx + 4..];
    let slash_idx = after_ram.find('/')?;
    let mem_used_mib = after_ram[..slash_idx].trim().parse::<u32>().ok()?;

    let after_slash = &after_ram[slash_idx + 1..];
    let mib_idx = after_slash.find("MiB")?;
    let mem_total_mib = after_slash[..mib_idx].trim().parse::<u32>().ok()?;

    let reclaimed_mib = msg
        .find("(reclaimed ")
        .and_then(|idx| {
            let rest = &msg[idx + 11..];
            let end = rest.find(" MiB")?;
            rest[..end].trim().parse::<u32>().ok()
        })
        .unwrap_or(0);

    Some(ResourceTelemetry {
        cpu_pct,
        mem_used_mib,
        mem_total_mib,
        reclaimed_mib,
    })
}

/// Backend abstraction used by RSL RenkuShell plugins (real UDS client or mock in tests).
pub trait RslControlBackend {
    fn query_status(&self, timeout: Duration) -> Result<VmStatusReply, String>;
    fn vm_control(
        &self,
        action: VmControlAction,
        timeout: Duration,
    ) -> Result<VmStatusReply, String>;
    fn launch_terminal(&self) -> Result<(), String>;
}

/// Real `rsld` Unix-socket backend for RenkuShell plugins.
#[derive(Clone, Debug)]
pub struct SocketControlBackend {
    socket_path: PathBuf,
}

impl SocketControlBackend {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    #[must_use]
    pub fn from_env() -> Self {
        Self::new(resolve_socket_path())
    }

    fn send_vm_control(
        &self,
        action: VmControlAction,
        timeout: Duration,
    ) -> Result<VmStatusReply, String> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| format!("cannot connect to rsld: {e}"))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        write_frame(
            &mut stream,
            &Frame::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .map_err(|e| format!("handshake write failed: {e}"))?;

        match read_frame(&mut stream).map_err(|e| format!("handshake read failed: {e}"))? {
            Some(Frame::HelloAck { ok: true, .. }) => {}
            _ => return Err("rsld handshake rejected".into()),
        }

        write_frame(&mut stream, &Frame::VmControl { action })
            .map_err(|e| format!("control write failed: {e}"))?;

        match read_frame(&mut stream) {
            Ok(Some(Frame::VmStatus {
                state,
                active_sessions,
                config,
                ok,
                message,
            })) => Ok(VmStatusReply {
                state,
                active_sessions,
                config,
                ok,
                message,
            }),
            Ok(other) => Err(format!("unexpected rsld reply: {other:?}")),
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                Err("timeout".into())
            }
            Err(e) => Err(format!("control read failed: {e}")),
        }
    }
}

fn find_rsl_binary() -> PathBuf {
    let candidates = [
        PathBuf::from("/boot/system/bin/rsl"),
        PathBuf::from("/boot/home/config/non-packaged/bin/rsl"),
    ];
    for c in candidates {
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from("rsl")
}

impl RslControlBackend for SocketControlBackend {
    fn query_status(&self, timeout: Duration) -> Result<VmStatusReply, String> {
        self.send_vm_control(VmControlAction::Status, timeout)
    }

    fn vm_control(
        &self,
        action: VmControlAction,
        timeout: Duration,
    ) -> Result<VmStatusReply, String> {
        self.send_vm_control(action, timeout)
    }

    fn launch_terminal(&self) -> Result<(), String> {
        let terminal = if Path::new("/boot/system/apps/Terminal").is_file() {
            "/boot/system/apps/Terminal"
        } else {
            "Terminal"
        };
        let rsl_bin = find_rsl_binary();
        Command::new(terminal)
            .arg(rsl_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to launch Terminal: {e}"))
    }
}

fn distro_display(reply: &VmStatusReply) -> &str {
    let d = reply.config.active_distro.trim();
    if d.is_empty() { "Linux" } else { d }
}

fn sessions_suffix(sessions: u32) -> String {
    match sessions {
        0 => "Running".to_string(),
        1 => "1 session".to_string(),
        n => format!("{n} sessions"),
    }
}

// ---------------------------------------------------------------------------
// 1. Control Center Toggle Widget: Linux VM On/Off
// ---------------------------------------------------------------------------

pub struct RslVmToggleWidget<B: RslControlBackend> {
    backend: B,
}

impl<B: RslControlBackend> RslVmToggleWidget<B> {
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    fn render_from_reply(reply: &VmStatusReply) -> WidgetSpec {
        let distro = distro_display(reply);
        match reply.state {
            VmRunState::Running => WidgetSpec::toggle(
                "rsl-vm",
                "Linux VM",
                format!("{distro} · {}", sessions_suffix(reply.active_sessions)),
                true,
            )
            .icon("terminal")
            .accent(RSL_ACCENT_ORANGE)
            .order(20),
            VmRunState::Paused => WidgetSpec::toggle(
                "rsl-vm",
                "Linux VM",
                format!("{distro} · Paused"),
                true,
            )
            .icon("pause")
            .accent(RSL_ACCENT_AMBER)
            .order(20),
            VmRunState::Stopped => WidgetSpec::toggle(
                "rsl-vm",
                "Linux VM",
                format!("{distro} · Stopped"),
                false,
            )
            .icon("terminal")
            .accent(RSL_ACCENT_ORANGE)
            .order(20),
        }
    }
}

impl<B: RslControlBackend> ControlCenterWidget for RslVmToggleWidget<B> {
    fn render(&self) -> WidgetSpec {
        match self.backend.query_status(RENDER_IO_TIMEOUT) {
            Ok(reply) => Self::render_from_reply(&reply),
            Err(_) => WidgetSpec::toggle("rsl-vm", "Linux VM", "Daemon offline", false)
                .icon("warning")
                .accent(RSL_ACCENT_ORANGE)
                .order(20),
        }
    }

    fn on_action(
        &self,
        action_id: &str,
        _value: Option<f32>,
    ) -> Result<Option<WidgetSpec>, String> {
        if action_id != "toggle" && action_id != "trigger" {
            return Ok(Some(self.render()));
        }
        let Ok(current) = self.backend.query_status(RENDER_IO_TIMEOUT) else {
            return Ok(Some(
                WidgetSpec::toggle("rsl-vm", "Linux VM", "Daemon offline", false)
                    .icon("warning")
                    .accent(RSL_ACCENT_ORANGE)
                    .order(20),
            ));
        };

        let distro = distro_display(&current).to_string();
        match current.state {
            VmRunState::Running | VmRunState::Paused => {
                match self.backend.vm_control(VmControlAction::Stop, ACTION_IO_TIMEOUT) {
                    Ok(reply) => Ok(Some(Self::render_from_reply(&reply))),
                    Err(_) => Ok(Some(
                        WidgetSpec::toggle(
                            "rsl-vm",
                            "Linux VM",
                            format!("{distro} · Stopping…"),
                            false,
                        )
                        .icon("terminal")
                        .accent(RSL_ACCENT_ORANGE)
                        .order(20),
                    )),
                }
            }
            VmRunState::Stopped => {
                match self
                    .backend
                    .vm_control(VmControlAction::Start, ACTION_IO_TIMEOUT)
                {
                    Ok(reply) => Ok(Some(Self::render_from_reply(&reply))),
                    Err(e) if e == "timeout" => Ok(Some(
                        WidgetSpec::toggle(
                            "rsl-vm",
                            "Linux VM",
                            format!("{distro} · Starting…"),
                            true,
                        )
                        .icon("terminal")
                        .accent(RSL_ACCENT_ORANGE)
                        .order(20),
                    )),
                    Err(_) => Ok(Some(
                        WidgetSpec::toggle(
                            "rsl-vm",
                            "Linux VM",
                            format!("{distro} · Start failed"),
                            false,
                        )
                        .icon("warning")
                        .accent(RSL_ACCENT_RED)
                        .order(20),
                    )),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Control Center Quick-Action Widget: Open Linux Shell
// ---------------------------------------------------------------------------

pub struct RslShellActionWidget<B: RslControlBackend> {
    backend: B,
}

impl<B: RslControlBackend> RslShellActionWidget<B> {
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self { backend }
    }
}

impl<B: RslControlBackend> ControlCenterWidget for RslShellActionWidget<B> {
    fn render(&self) -> WidgetSpec {
        let subtitle = match self.backend.query_status(RENDER_IO_TIMEOUT) {
            Ok(reply) => format!("{} shell", distro_display(&reply)),
            Err(_) => "Open Terminal".to_string(),
        };
        WidgetSpec::action("rsl-shell", "Linux Shell", subtitle)
            .icon("terminal")
            .accent(RSL_ACCENT_ORANGE)
            .order(21)
    }

    fn on_action(
        &self,
        _action_id: &str,
        _value: Option<f32>,
    ) -> Result<Option<WidgetSpec>, String> {
        self.backend.launch_terminal()?;
        Ok(Some(self.render()))
    }
}

// ---------------------------------------------------------------------------
// 3. Control Center + Today Strip Meter Widget: Live VM Resources
// ---------------------------------------------------------------------------

pub struct RslResourcesWidget<B: RslControlBackend> {
    backend: B,
}

impl<B: RslControlBackend> RslResourcesWidget<B> {
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self { backend }
    }
}

impl<B: RslControlBackend> ControlCenterWidget for RslResourcesWidget<B> {
    fn render(&self) -> WidgetSpec {
        match self.backend.query_status(RENDER_IO_TIMEOUT) {
            Ok(reply) => {
                let distro = distro_display(&reply);
                let title = format!("RSL · {distro}");
                match reply.state {
                    VmRunState::Running => {
                        if let Some(t) = parse_resource_telemetry(&reply.message) {
                            let subtitle = format!(
                                "CPU {:.1}% · {} vCPU · {}",
                                t.cpu_pct,
                                reply.config.cpus,
                                sessions_suffix(reply.active_sessions)
                            );
                            let value_label =
                                format!("{} / {} MiB", t.mem_used_mib, t.mem_total_mib);
                            WidgetSpec::meter(
                                "rsl-resources",
                                title,
                                subtitle,
                                t.mem_ratio(),
                                value_label,
                            )
                            .surface(WidgetSurface::Both)
                            .icon("cpu")
                            .accent(RSL_ACCENT_ORANGE)
                            .order(25)
                        } else {
                            let subtitle = format!(
                                "{} vCPU · {} MiB · {}",
                                reply.config.cpus,
                                reply.config.memory_mib,
                                sessions_suffix(reply.active_sessions)
                            );
                            WidgetSpec::meter("rsl-resources", title, subtitle, 0.0, "Active")
                                .surface(WidgetSurface::Both)
                                .icon("cpu")
                                .accent(RSL_ACCENT_ORANGE)
                                .order(25)
                        }
                    }
                    VmRunState::Paused => WidgetSpec::meter(
                        "rsl-resources",
                        title,
                        "Paused · Click to open shell",
                        0.0,
                        "Paused",
                    )
                    .surface(WidgetSurface::Both)
                    .icon("pause")
                    .accent(RSL_ACCENT_AMBER)
                    .order(25),
                    VmRunState::Stopped => WidgetSpec::meter(
                        "rsl-resources",
                        title,
                        "Stopped · Click to open shell",
                        0.0,
                        "Stopped",
                    )
                    .surface(WidgetSurface::Both)
                    .icon("cpu")
                    .accent(RSL_ACCENT_ORANGE)
                    .order(25),
                }
            }
            Err(_) => WidgetSpec::meter(
                "rsl-resources",
                "RSL",
                "Daemon offline · Start rsld to run Linux",
                0.0,
                "Offline",
            )
            .surface(WidgetSurface::Both)
            .icon("warning")
            .accent(RSL_ACCENT_ORANGE)
            .order(25),
        }
    }

    fn on_action(
        &self,
        _action_id: &str,
        _value: Option<f32>,
    ) -> Result<Option<WidgetSpec>, String> {
        self.backend.launch_terminal()?;
        Ok(Some(self.render()))
    }
}

// ---------------------------------------------------------------------------
// 4. Notification Center Customizer Plugin
// ---------------------------------------------------------------------------

pub struct RslNotificationCustomizer<B: RslControlBackend> {
    backend: B,
}

impl<B: RslControlBackend> RslNotificationCustomizer<B> {
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self { backend }
    }
}

impl<B: RslControlBackend> NotificationCustomizer for RslNotificationCustomizer<B> {
    fn customize(&self, notifications: &[NotificationRecord]) -> Vec<NotificationCustomization> {
        let mut out = Vec::new();
        for n in notifications {
            if !n.group.eq_ignore_ascii_case(RSL_NOTIFICATION_GROUP) {
                continue;
            }
            let title_lc = n.title.to_ascii_lowercase();
            let kind_lc = n.kind.to_ascii_lowercase();

            let is_error = kind_lc == "error"
                || title_lc.contains("error")
                || title_lc.contains("failed")
                || title_lc.contains("unexpectedly");

            let custom = if is_error {
                NotificationCustomization::for_id(n.id)
                    .accent(RSL_ACCENT_RED)
                    .badge("Error")
                    .icon("warning")
                    .pinned(true)
                    .action(NotificationAction::plugin("start-vm", "Start VM").dismiss_after())
                    .action(NotificationAction::plugin("open-shell", "Open Terminal"))
            } else if title_lc.contains("paused") {
                NotificationCustomization::for_id(n.id)
                    .accent(RSL_ACCENT_AMBER)
                    .badge("Paused")
                    .icon("pause")
                    .action(NotificationAction::plugin("resume-vm", "Resume VM").dismiss_after())
                    .action(NotificationAction::plugin("stop-vm", "Stop VM").dismiss_after())
            } else if title_lc.contains("stopped") {
                NotificationCustomization::for_id(n.id)
                    .accent(RSL_ACCENT_ORANGE)
                    .badge("VM")
                    .icon("terminal")
                    .action(NotificationAction::plugin("start-vm", "Start VM").dismiss_after())
                    .action(NotificationAction::plugin("open-shell", "Open Terminal"))
            } else if title_lc.contains("started")
                || title_lc.contains("resumed")
                || title_lc.contains("restarted")
            {
                NotificationCustomization::for_id(n.id)
                    .accent(RSL_ACCENT_GREEN)
                    .badge("VM")
                    .icon("terminal")
                    .action(NotificationAction::plugin("open-shell", "Open Terminal"))
                    .action(NotificationAction::plugin("stop-vm", "Stop VM").dismiss_after())
            } else if title_lc.contains("distro") {
                NotificationCustomization::for_id(n.id)
                    .accent(RSL_ACCENT_ORANGE)
                    .badge("Distro")
                    .icon("terminal")
                    .action(NotificationAction::plugin("open-shell", "Open Terminal"))
            } else if title_lc.contains("snapshot") {
                NotificationCustomization::for_id(n.id)
                    .accent(RSL_ACCENT_ORANGE)
                    .badge("Snapshot")
                    .icon("check")
                    .action(NotificationAction::plugin("open-shell", "Open Terminal"))
            } else {
                NotificationCustomization::for_id(n.id)
                    .accent(RSL_ACCENT_ORANGE)
                    .badge("RSL")
                    .icon("terminal")
                    .action(NotificationAction::plugin("open-shell", "Open Terminal"))
            };
            out.push(custom);
        }
        out
    }

    fn on_action(&self, action_id: &str, _notification_id: i64) -> Result<ActionOutcome, String> {
        match action_id {
            "start-vm" => {
                match self
                    .backend
                    .vm_control(VmControlAction::Start, ACTION_IO_TIMEOUT)
                {
                    Ok(_) => Ok(ActionOutcome::dismiss()),
                    Err(e) if e == "timeout" => Ok(ActionOutcome {
                        dismiss: true,
                        message: Some("Linux VM starting in background".into()),
                    }),
                    Err(e) => Err(e),
                }
            }
            "stop-vm" => {
                self.backend
                    .vm_control(VmControlAction::Stop, ACTION_IO_TIMEOUT)?;
                Ok(ActionOutcome::dismiss())
            }
            "resume-vm" => {
                self.backend
                    .vm_control(VmControlAction::Resume, ACTION_IO_TIMEOUT)?;
                Ok(ActionOutcome::dismiss())
            }
            "open-shell" => {
                self.backend.launch_terminal()?;
                Ok(ActionOutcome::ok())
            }
            _ => Ok(ActionOutcome::ok()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use renku_shell_sdk::{WidgetKind, dispatch_customizer, dispatch_widget};
    use rsl_proto::VmConfigSnapshot;
    use std::sync::Mutex;

    struct MockBackend {
        reply: Mutex<Result<VmStatusReply, String>>,
        actions: Mutex<Vec<VmControlAction>>,
        terminals_launched: Mutex<u32>,
    }

    impl MockBackend {
        fn running(distro: &str, sessions: u32, msg: &str) -> Self {
            Self {
                reply: Mutex::new(Ok(VmStatusReply {
                    state: VmRunState::Running,
                    active_sessions: sessions,
                    config: VmConfigSnapshot {
                        cpus: 4,
                        memory_mib: 2048,
                        active_distro: distro.to_string(),
                        ..VmConfigSnapshot::default()
                    },
                    ok: true,
                    message: msg.to_string(),
                })),
                actions: Mutex::new(Vec::new()),
                terminals_launched: Mutex::new(0),
            }
        }

        fn stopped(distro: &str) -> Self {
            Self {
                reply: Mutex::new(Ok(VmStatusReply {
                    state: VmRunState::Stopped,
                    active_sessions: 0,
                    config: VmConfigSnapshot {
                        cpus: 4,
                        memory_mib: 2048,
                        active_distro: distro.to_string(),
                        ..VmConfigSnapshot::default()
                    },
                    ok: true,
                    message: String::new(),
                })),
                actions: Mutex::new(Vec::new()),
                terminals_launched: Mutex::new(0),
            }
        }

        fn offline() -> Self {
            Self {
                reply: Mutex::new(Err("cannot connect to rsld".into())),
                actions: Mutex::new(Vec::new()),
                terminals_launched: Mutex::new(0),
            }
        }
    }

    impl RslControlBackend for MockBackend {
        fn query_status(&self, _timeout: Duration) -> Result<VmStatusReply, String> {
            self.reply.lock().unwrap().clone()
        }

        fn vm_control(
            &self,
            action: VmControlAction,
            _timeout: Duration,
        ) -> Result<VmStatusReply, String> {
            self.actions.lock().unwrap().push(action);
            let mut guard = self.reply.lock().unwrap();
            if let Ok(ref mut r) = *guard {
                match action {
                    VmControlAction::Start | VmControlAction::Resume => {
                        r.state = VmRunState::Running;
                    }
                    VmControlAction::Stop => {
                        r.state = VmRunState::Stopped;
                        r.active_sessions = 0;
                    }
                    VmControlAction::Pause => r.state = VmRunState::Paused,
                    _ => {}
                }
            }
            guard.clone()
        }

        fn launch_terminal(&self) -> Result<(), String> {
            *self.terminals_launched.lock().unwrap() += 1;
            Ok(())
        }
    }

    #[test]
    fn parse_telemetry_extracts_cpu_ram_and_reclaimed() {
        let t = parse_resource_telemetry("CPU 14.5% · RAM 512 / 2048 MiB (reclaimed 256 MiB)")
            .expect("should parse telemetry");
        assert!((t.cpu_pct - 14.5).abs() < 0.01);
        assert_eq!(t.mem_used_mib, 512);
        assert_eq!(t.mem_total_mib, 2048);
        assert_eq!(t.reclaimed_mib, 256);
        assert!((t.mem_ratio() - 0.25).abs() < 0.001);
    }

    #[test]
    fn vm_toggle_widget_starts_and_stops_vm() {
        let widget = RslVmToggleWidget::new(MockBackend::stopped("ubuntu"));
        let initial = widget.render();
        assert_eq!(initial.kind, WidgetKind::Toggle);
        assert!(!initial.active);
        assert_eq!(initial.subtitle, "ubuntu · Stopped");

        let started = widget.on_action("toggle", None).unwrap().unwrap();
        assert!(started.active);
        assert_eq!(started.subtitle, "ubuntu · Running");

        let stopped = widget.on_action("toggle", None).unwrap().unwrap();
        assert!(!stopped.active);
        assert_eq!(stopped.subtitle, "ubuntu · Stopped");
    }

    #[test]
    fn resources_widget_renders_meter_for_both_surfaces() {
        let widget = RslResourcesWidget::new(MockBackend::running(
            "debian",
            2,
            "CPU 22.0% · RAM 1024 / 2048 MiB",
        ));
        let spec = widget.render();
        assert_eq!(spec.kind, WidgetKind::Meter);
        assert_eq!(spec.surface, WidgetSurface::Both);
        assert_eq!(spec.title, "RSL · debian");
        assert!(spec.subtitle.contains("CPU 22.0%"));
        assert!(spec.subtitle.contains("2 sessions"));
        assert_eq!(spec.value_label.as_deref(), Some("1024 / 2048 MiB"));
        assert!((spec.value.unwrap() - 0.5).abs() < 0.01);

        let json = dispatch_widget(&widget, &["rsl-cc-resources".into(), "--render".into()])
            .expect("dispatch_widget should succeed");
        assert!(json.contains("\"surface\":\"both\""));
        assert!(json.contains("\"kind\":\"meter\""));
    }

    #[test]
    fn shell_action_widget_launches_terminal() {
        let widget = RslShellActionWidget::new(MockBackend::offline());
        let spec = widget.render();
        assert_eq!(spec.kind, WidgetKind::Action);
        assert_eq!(spec.subtitle, "Open Terminal");

        widget.on_action("trigger", None).unwrap();
        assert_eq!(*widget.backend.terminals_launched.lock().unwrap(), 1);
    }

    #[test]
    fn notification_customizer_styles_and_handles_actions() {
        let customizer = RslNotificationCustomizer::new(MockBackend::running("ubuntu", 1, ""));
        let records = vec![
            NotificationRecord {
                id: 10,
                timestamp: 1000,
                kind: "information".into(),
                group: "RSL".into(),
                title: "Linux VM Started".into(),
                content: "ubuntu (4 vCPU, 2048 MiB) is ready.".into(),
                source_sig: String::new(),
                source_name: "RSL".into(),
                read: false,
            },
            NotificationRecord {
                id: 11,
                timestamp: 1001,
                kind: "error".into(),
                group: "RSL".into(),
                title: "Linux VM Stopped Unexpectedly".into(),
                content: "ubuntu agent connection closed.".into(),
                source_sig: String::new(),
                source_name: "RSL".into(),
                read: false,
            },
            NotificationRecord {
                id: 12,
                timestamp: 1002,
                kind: "information".into(),
                group: "Mail".into(),
                title: "Hello".into(),
                content: "Ignored".into(),
                source_sig: String::new(),
                source_name: "Mail".into(),
                read: false,
            },
        ];

        let customized = customizer.customize(&records);
        assert_eq!(customized.len(), 2);
        assert_eq!(customized[0].id, 10);
        assert_eq!(customized[0].accent.as_deref(), Some(RSL_ACCENT_GREEN));
        assert_eq!(customized[0].actions.len(), 2);

        assert_eq!(customized[1].id, 11);
        assert!(customized[1].pinned);
        assert_eq!(customized[1].accent.as_deref(), Some(RSL_ACCENT_RED));
        assert_eq!(customized[1].badge.as_deref(), Some("Error"));

        let out = dispatch_customizer(
            &customizer,
            &[
                "rsl-notify-customizer".into(),
                "--action".into(),
                "stop-vm".into(),
                "--id".into(),
                "10".into(),
            ],
            "",
        )
        .expect("action dispatch should succeed");
        assert!(out.contains("\"dismiss\":true"));
        assert_eq!(
            *customizer.backend.actions.lock().unwrap(),
            vec![VmControlAction::Stop]
        );
    }
}

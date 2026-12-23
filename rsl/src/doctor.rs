// SPDX-License-Identifier: MIT
//! `rsl --doctor` self-diagnostics: checks NVMM, core binaries/kernel, `rsld` daemon & VM
//! telemetry, QCOW2 disk health, Venus 3D / `rsl-vaapi` hardware video codec status,
//! `*.rsl.local` routing, and SSH/media interop.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use rsl_proto::{VmControlAction, VmRunState};

use crate::ExecRequest;
use crate::client::{client_exec_buffered, client_list_routes, client_vm_control};
use crate::distro::{DistroRegistry, default_config_dir};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

impl CheckStatus {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Clone, Debug, Default)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn push(&mut self, name: impl Into<String>, status: CheckStatus, detail: impl Into<String>) {
        self.checks.push(DoctorCheck {
            name: name.into(),
            status,
            detail: detail.into(),
        });
    }

    #[must_use]
    pub fn has_failures(&self) -> bool {
        self.checks.iter().any(|c| c.status == CheckStatus::Fail)
    }

    #[must_use]
    pub fn summary_counts(&self) -> (usize, usize, usize) {
        let pass = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Pass)
            .count();
        let warn = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Warn)
            .count();
        let fail = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .count();
        (pass, warn, fail)
    }

    #[must_use]
    pub fn format_text(&self) -> String {
        let mut out = String::from("RSL Doctor Diagnostics\n======================\n");
        for c in &self.checks {
            let _ = writeln!(out, "[{}] {:<20} {}", c.status.label(), c.name, c.detail);
        }
        let (p, w, f) = self.summary_counts();
        let _ = writeln!(out, "\nSummary: {p} passed, {w} warnings, {f} failed");
        out
    }

    #[must_use]
    pub fn format_json(&self) -> String {
        let mut out = String::from("{\"checks\":[");
        for (i, c) in self.checks.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"name\":\"{}\",\"status\":\"{}\",\"detail\":\"{}\"}}",
                escape_json(&c.name),
                c.status.label(),
                escape_json(&c.detail)
            );
        }
        let (p, w, f) = self.summary_counts();
        let _ = write!(
            out,
            "],\"summary\":{{\"pass\":{p},\"warn\":{w},\"fail\":{f}}}}}"
        );
        out
    }
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

const NVMM_DEVICE_PATHS: &[&str] = &["/dev/misc/nvmm", "/dev/nvmm"];

fn check_nvmm_paths(paths: &[&Path], is_renku_os: bool) -> DoctorCheck {
    for &nvmm_path in paths {
        if nvmm_path.exists() {
            return match fs::OpenOptions::new().read(true).open(nvmm_path) {
                Ok(_) => DoctorCheck {
                    name: "nvmm".to_string(),
                    status: CheckStatus::Pass,
                    detail: format!("{} accessible", nvmm_path.display()),
                },
                Err(e) => DoctorCheck {
                    name: "nvmm".to_string(),
                    status: CheckStatus::Fail,
                    detail: format!("{} error: {e}", nvmm_path.display()),
                },
            };
        }
    }
    if is_renku_os {
        DoctorCheck {
            name: "nvmm".to_string(),
            status: CheckStatus::Fail,
            detail: "/dev/misc/nvmm (and /dev/nvmm) not found".to_string(),
        }
    } else {
        DoctorCheck {
            name: "nvmm".to_string(),
            status: CheckStatus::Warn,
            detail: "/dev/misc/nvmm absent (non-RenkuOS host)".to_string(),
        }
    }
}

/// Run host + live guest RSL diagnostics against `sock`.
#[must_use]
pub fn run_doctor(sock: &Path, kernel_path: Option<&Path>) -> DoctorReport {
    let mut report = DoctorReport::default();

    // 1. NVMM hypervisor device (/dev/misc/nvmm on RenkuOS, /dev/nvmm fallback)
    let nvmm_paths: Vec<&Path> = NVMM_DEVICE_PATHS.iter().map(Path::new).collect();
    report
        .checks
        .push(check_nvmm_paths(&nvmm_paths, cfg!(target_os = "haiku")));

    // 2. Kernel & VA-API driver assets
    match kernel_path {
        Some(k) if k.is_file() => {
            let mib = fs::metadata(k).map(|m| m.len() / (1024 * 1024)).unwrap_or(0);
            report.push(
                "kernel",
                CheckStatus::Pass,
                format!("{} ({mib} MiB)", k.display()),
            );
        }
        Some(k) => report.push(
            "kernel",
            CheckStatus::Fail,
            format!("missing kernel '{}'", k.display()),
        ),
        None => report.push(
            "kernel",
            CheckStatus::Fail,
            "could not locate vmlinux-7.3.9 or vmlinux-6.6.14",
        ),
    }

    let host_vaapi = Path::new("/boot/system/data/rsl/rsl_drv_video.so");
    if host_vaapi.is_file() {
        report.push(
            "vaapi-asset",
            CheckStatus::Pass,
            format!("{} installed", host_vaapi.display()),
        );
    } else {
        report.push(
            "vaapi-asset",
            CheckStatus::Warn,
            format!("{} not installed (optional HW video VA-API)", host_vaapi.display()),
        );
    }

    // 3. Venus GPU transport socket
    let venus_sock = ["/var/run/venus/renku-venus.sock", "/tmp/renku-venus.sock"]
        .into_iter()
        .map(Path::new)
        .find(|p| p.exists());
    match venus_sock {
        Some(p) => report.push(
            "venus-gpu",
            CheckStatus::Pass,
            format!("socket present at {}", p.display()),
        ),
        None => report.push(
            "venus-gpu",
            CheckStatus::Warn,
            "renku-venus socket not found (3D/HW video will use software fallback)",
        ),
    }

    // 4. Distro registry & QCOW2 storage check
    let cfg_dir = default_config_dir();
    match DistroRegistry::load(&cfg_dir) {
        Ok(reg) => {
            if reg.is_empty() {
                report.push(
                    "distros",
                    CheckStatus::Warn,
                    "no registered distributions yet (run `rsl` to auto-provision)",
                );
            } else {
                let mut missing = 0usize;
                let mut bloat_names = Vec::new();
                for d in reg.list() {
                    if !d.disk_path.is_file() {
                        missing += 1;
                    } else if let Ok(meta) = fs::metadata(&d.disk_path) {
                        let gib = meta.len() / (1024 * 1024 * 1024);
                        if gib >= 16 {
                            bloat_names.push(format!("{} ({gib} GiB)", d.name));
                        }
                    }
                }
                if missing > 0 {
                    report.push(
                        "distros",
                        CheckStatus::Fail,
                        format!(
                            "{} registered, {missing} missing disk file(s)",
                            reg.list().len()
                        ),
                    );
                } else if !bloat_names.is_empty() {
                    report.push(
                        "distros",
                        CheckStatus::Warn,
                        format!(
                            "{} registered; large QCOW2 disk(s): {} (consider `rsl --compact`)",
                            reg.list().len(),
                            bloat_names.join(", ")
                        ),
                    );
                } else {
                    report.push(
                        "distros",
                        CheckStatus::Pass,
                        format!(
                            "{} registered (default: {})",
                            reg.list().len(),
                            reg.default_name().unwrap_or("none")
                        ),
                    );
                }
            }
        }
        Err(e) => report.push("distros", CheckStatus::Fail, format!("registry error: {e}")),
    }

    // 5. Daemon (`rsld`) status + guest probe
    let mut vm_running = false;
    match client_vm_control(sock, VmControlAction::Status) {
        Ok(st) if st.ok => {
            vm_running = st.state == VmRunState::Running;
            report.push(
                "rsld",
                CheckStatus::Pass,
                format!(
                    "state={:?} distro={} cpus={} mem={}MiB",
                    st.state, st.config.active_distro, st.config.cpus, st.config.memory_mib
                ),
            );
        }
        Ok(st) => report.push("rsld", CheckStatus::Warn, format!("daemon error: {}", st.message)),
        Err(e) => report.push(
            "rsld",
            CheckStatus::Warn,
            format!("not running on {} ({e})", sock.display()),
        ),
    }

    // 6. Routes (*.rsl.local)
    if vm_running {
        match client_list_routes(sock) {
            Ok(routes) => report.push(
                "routes",
                CheckStatus::Pass,
                format!("{} active *.rsl.local route(s)", routes.len()),
            ),
            Err(e) => report.push("routes", CheckStatus::Warn, format!("route query failed: {e}")),
        }

        // 7. Live guest video codec & VA-API driver check
        let probe_req = ExecRequest {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "rsl-video-codec caps 2>&1".into(),
            ],
            env: Vec::new(),
            cwd: "/".into(),
            pty: None,
        };
        match client_exec_buffered(sock, probe_req, &[]) {
            Ok((0, stdout, _)) => {
                let out_str = String::from_utf8_lossy(&stdout);
                let summary = out_str.lines().collect::<Vec<_>>().join(" | ");
                let status = if summary.contains("hw=1") {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Warn
                };
                report.push("video-codec", status, summary);
            }
            Ok((code, stdout, stderr)) => report.push(
                "video-codec",
                CheckStatus::Warn,
                format!(
                    "probe exited {code}: {} {}",
                    String::from_utf8_lossy(&stdout).trim(),
                    String::from_utf8_lossy(&stderr).trim()
                ),
            ),
            Err(e) => report.push("video-codec", CheckStatus::Warn, format!("probe failed: {e}")),
        }
    } else {
        report.push(
            "guest-probe",
            CheckStatus::Warn,
            "VM not running (start with `rsl --start` to probe guest codecs and routes)",
        );
    }

    // 8. SSH Agent forwarding readiness
    match std::env::var("SSH_AUTH_SOCK") {
        Ok(p) if !p.is_empty() && Path::new(&p).exists() => {
            report.push("ssh-agent", CheckStatus::Pass, format!("SSH_AUTH_SOCK={p}"));
        }
        _ => report.push(
            "ssh-agent",
            CheckStatus::Warn,
            "SSH_AUTH_SOCK unset (host SSH agent forwarding inactive)",
        ),
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_doctor_report_text_and_json_formatting() {
        let mut r = DoctorReport::default();
        r.push("nvmm", CheckStatus::Pass, "/dev/nvmm ok");
        r.push("venus", CheckStatus::Warn, "no \"gpu\"\nsocket");
        r.push("kernel", CheckStatus::Fail, "missing");

        assert!(r.has_failures());
        assert_eq!(r.summary_counts(), (1, 1, 1));
        let txt = r.format_text();
        assert!(txt.contains("[PASS] nvmm"));
        assert!(txt.contains("[FAIL] kernel"));
        assert!(txt.contains("Summary: 1 passed, 1 warnings, 1 failed"));

        let json = r.format_json();
        assert!(json.contains("\"name\":\"nvmm\",\"status\":\"PASS\""));
        assert!(json.contains("no \\\"gpu\\\"\\nsocket"));
        assert!(json.contains("\"summary\":{\"pass\":1,\"warn\":1,\"fail\":1}"));
    }

    #[test]
    fn test_check_nvmm_paths_prefers_first_existing_device() {
        let missing = Path::new("/nonexistent/rsl-nvmm-device");
        let existing = Path::new("/dev/null");

        let found = check_nvmm_paths(&[missing, existing], true);
        assert_eq!(found.status, CheckStatus::Pass);
        assert!(found.detail.contains("/dev/null"));

        let fail_renku = check_nvmm_paths(&[missing], true);
        assert_eq!(fail_renku.status, CheckStatus::Fail);

        let warn_other = check_nvmm_paths(&[missing], false);
        assert_eq!(warn_other.status, CheckStatus::Warn);
    }
}

// SPDX-License-Identifier: MIT
//! Modular Linux guest feature gating and on-demand package provisioning.
//!
//! Parses `rsl.features=<csv>` from `/proc/cmdline` (`gui`, `audio`, `webcam`, `gpu3d`,
//! `docker`, or `none`) so users running lean CLI/Docker VMs don't pay for desktop, audio,
//! webcam, or 3D stacks, while enabling any feature automatically installs its missing
//! guest packages in the background on first boot.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

/// Active guest features requested by `rsld` via kernel cmdline `rsl.features=...`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestFeatures {
    pub gui: bool,
    pub audio: bool,
    pub webcam: bool,
    pub gpu_3d: bool,
    pub docker: bool,
    pub screen: bool,
}

impl Default for GuestFeatures {
    fn default() -> Self {
        Self {
            gui: true,
            audio: true,
            webcam: true,
            gpu_3d: true,
            docker: true,
            screen: false,
        }
    }
}

impl GuestFeatures {
    /// Parse `rsl.features=...` from a Linux kernel command line string.
    /// If `rsl.features=` is absent, returns `GuestFeatures::default()` for legacy compatibility.
    #[must_use]
    pub fn from_cmdline(cmdline: &str) -> Self {
        let Some(token) = cmdline
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("rsl.features="))
        else {
            return Self::default();
        };
        let mut f = Self {
            gui: false,
            audio: false,
            webcam: false,
            gpu_3d: false,
            docker: false,
            screen: false,
        };
        if token == "none" || token.is_empty() {
            return f;
        }
        for part in token.split(',') {
            match part.trim() {
                "gui" => f.gui = true,
                "audio" => f.audio = true,
                "webcam" => f.webcam = true,
                "gpu3d" | "3d" | "gpu" => f.gpu_3d = true,
                "docker" => f.docker = true,
                "screen" => f.screen = true,
                _ => {}
            }
        }
        f
    }

    #[must_use]
    pub fn from_proc_cmdline() -> Self {
        let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
        Self::from_cmdline(&cmdline)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PkgManager {
    Apt,
    Apk,
    Dnf,
}

fn detect_pkg_manager() -> Option<PkgManager> {
    if Path::new("/usr/bin/apt-get").exists() {
        Some(PkgManager::Apt)
    } else if Path::new("/sbin/apk").exists() || Path::new("/usr/sbin/apk").exists() {
        Some(PkgManager::Apk)
    } else if Path::new("/usr/bin/dnf").exists() {
        Some(PkgManager::Dnf)
    } else {
        None
    }
}

fn any_exists_in(root: &Path, paths: &[&str]) -> bool {
    paths.iter().any(|p| root.join(p.trim_start_matches('/')).exists())
}

/// Compute the list of base + feature packages missing on `pm` under `root`.
fn missing_packages_in_root(
    root: &Path,
    features: GuestFeatures,
    pm: PkgManager,
) -> Vec<&'static str> {
    let mut pkgs = Vec::new();
    // Base packages: `rsl-agent` always configures `/etc/sudoers.d/<user>`, so ensure
    // `sudo` is installed on minimal base tarballs (e.g. ubuntu-base, alpine-minirootfs,
    // debian-slim) regardless of optional desktop/docker features.
    if !any_exists_in(root, &["/usr/bin/sudo", "/bin/sudo"]) {
        pkgs.push("sudo");
    }
    if features.gui && !any_exists_in(root, &["/usr/bin/Xwayland"]) {
        match pm {
            PkgManager::Apt => pkgs.extend_from_slice(&["xwayland", "fonts-dejavu-core"]),
            PkgManager::Apk => pkgs.extend_from_slice(&["xwayland", "font-dejavu"]),
            PkgManager::Dnf => {
                pkgs.extend_from_slice(&["xorg-x11-server-Xwayland", "dejavu-sans-fonts"]);
            }
        }
    }
    if features.gui && !any_exists_in(root, &["/usr/bin/certutil", "/bin/certutil"]) {
        match pm {
            PkgManager::Apt => pkgs.push("libnss3-tools"),
            PkgManager::Apk | PkgManager::Dnf => pkgs.push("nss-tools"),
        }
    }
    if features.audio
        && !any_exists_in(
            root,
            &[
                "/usr/lib/x86_64-linux-gnu/libasound.so.2",
                "/usr/lib/libasound.so.2",
            ],
        )
    {
        match pm {
            PkgManager::Apt => {
                let has_t64 = Command::new("/usr/bin/apt-cache")
                    .args(["show", "libasound2t64"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                pkgs.push(if has_t64 { "libasound2t64" } else { "libasound2" });
            }
            PkgManager::Apk | PkgManager::Dnf => pkgs.push("alsa-lib"),
        }
    }
    if features.gpu_3d
        && !any_exists_in(
            root,
            &[
                "/usr/lib/x86_64-linux-gnu/libEGL.so.1",
                "/usr/lib/libEGL.so.1",
            ],
        )
    {
        match pm {
            PkgManager::Apt => {
                pkgs.extend_from_slice(&["libegl1", "libgles2", "libgl1-mesa-dri"]);
            }
            PkgManager::Apk => {
                pkgs.extend_from_slice(&["mesa-egl", "mesa-gles", "mesa-dri-gallium"]);
            }
            PkgManager::Dnf => {
                pkgs.extend_from_slice(&["mesa-libEGL", "mesa-libGLES", "mesa-dri-drivers"]);
            }
        }
    }
    if features.gpu_3d
        && !any_exists_in(
            root,
            &[
                "/usr/lib/x86_64-linux-gnu/libva-drm.so.2",
                "/usr/lib64/libva-drm.so.2",
                "/usr/lib/libva-drm.so.2",
            ],
        )
    {
        match pm {
            PkgManager::Apt => pkgs.extend_from_slice(&["libva2", "libva-drm2"]),
            PkgManager::Apk | PkgManager::Dnf => pkgs.push("libva"),
        }
    }
    if features.docker && !any_exists_in(root, &["/usr/bin/dockerd", "/usr/sbin/dockerd"]) {
        match pm {
            PkgManager::Apt => pkgs.push("docker.io"),
            PkgManager::Apk | PkgManager::Dnf => pkgs.push("docker"),
        }
    }
    if features.screen
        && (!any_exists_in(root, &["/usr/bin/pipewire"])
            || !any_exists_in(
                root,
                &[
                    "/usr/lib/x86_64-linux-gnu/gstreamer-1.0/libgstpipewire.so",
                    "/usr/lib64/gstreamer-1.0/libgstpipewire.so",
                    "/usr/lib/gstreamer-1.0/libgstpipewire.so",
                ],
            ))
    {
        match pm {
            PkgManager::Apt => pkgs.extend_from_slice(&[
                "pipewire",
                "pipewire-bin",
                "wireplumber",
                "gstreamer1.0-tools",
                "gstreamer1.0-plugins-base",
                "gstreamer1.0-plugins-good",
                "gstreamer1.0-pipewire",
                "python3-dbus",
                "python3-gi",
                "gir1.2-gstreamer-1.0",
            ]),
            PkgManager::Apk => pkgs.extend_from_slice(&[
                "pipewire",
                "pipewire-tools",
                "gst-plugin-pipewire",
                "py3-dbus",
                "py3-gobject3",
            ]),
            PkgManager::Dnf => pkgs.extend_from_slice(&[
                "pipewire",
                "pipewire-utils",
                "pipewire-gstreamer",
                "python3-dbus",
                "python3-gobject",
            ]),
        }
    }
    pkgs
}

/// Compute the list of base + feature packages missing on `pm`.
fn missing_packages(features: GuestFeatures, pm: PkgManager) -> Vec<&'static str> {
    missing_packages_in_root(Path::new("/"), features, pm)
}

const HOST_PROVISION_LOG: &str = "/mnt/boot/home/config/settings/rsl/provision.log";

fn append_provision_log(msg: &str) {
    use std::io::Write;
    let p = Path::new(HOST_PROVISION_LOG);
    if let Some(parent) = p.parent()
        && parent.is_dir()
        && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p)
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// Standard system PATH ensuring `dockerd` finds `docker-proxy`, `containerd`, and `runc`.
const DOCKER_SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Remove stale Docker and containerd PID/socket files left behind by an unclean VM shutdown.
///
/// On persistent `/run` / `/var/run`, a stale `containerd.pid` (e.g. `129`) can collide with
/// an unrelated process (such as Chrome) on the next boot, causing `dockerd` to think
/// `containerd` is still running and time out waiting for `containerd.sock`.
pub(crate) fn clean_stale_docker_runtime_files(run_root: &Path) {
    const STALE_REL_PATHS: &[&str] = &[
        "docker.sock",
        "docker.pid",
        "docker-ssd.pid",
        "docker/containerd/containerd.pid",
        "docker/containerd/containerd.sock",
        "docker/containerd/containerd.sock.ttrpc",
        "docker/containerd/containerd-debug.sock",
        "containerd/containerd.pid",
        "containerd/containerd.sock",
    ];
    for rel in STALE_REL_PATHS {
        let _ = std::fs::remove_file(run_root.join(rel));
    }
}

fn start_docker_daemon_async() {
    let _ = thread::Builder::new()
        .name("rsl-docker-start".into())
        .spawn(|| {
            start_docker_daemon_now();
        });
}

fn start_docker_daemon_now() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;

    static DOCKER_START_LOCK: Mutex<()> = Mutex::new(());
    let _guard = DOCKER_START_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if !any_exists_in(Path::new("/"), &["/usr/bin/dockerd", "/usr/sbin/dockerd"]) {
        return;
    }
    if UnixStream::connect("/var/run/docker.sock").is_ok() {
        return;
    }
    let already_running = Command::new("/bin/sh")
        .args(["-c", "pidof dockerd >/dev/null 2>&1"])
        .env("PATH", DOCKER_SYSTEM_PATH)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if already_running {
        return;
    }

    append_provision_log("Starting Docker daemon (dockerd)...");
    clean_stale_docker_runtime_files(Path::new("/var/run"));
    clean_stale_docker_runtime_files(Path::new("/run"));

    let init_script = Path::new("/etc/init.d/docker");
    let use_init_script = std::fs::metadata(init_script)
        .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0);
    if use_init_script {
        let _ = Command::new(init_script)
            .arg("start")
            .env("PATH", DOCKER_SYSTEM_PATH)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else {
        let _ = Command::new("/bin/sh")
            .args(["-c", "nohup dockerd >>/var/log/docker.log 2>&1 </dev/null &"])
            .env("PATH", DOCKER_SYSTEM_PATH)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Spawn a non-blocking background thread that installs any missing guest packages required
/// by the enabled `features` (no-op in <1ms when already installed) and starts Docker when enabled.
pub fn spawn_feature_provisioner(
    features: GuestFeatures,
    user_nss: Option<(std::path::PathBuf, u32, u32)>,
) {
    let _ = std::fs::write(
        HOST_PROVISION_LOG,
        format!(
            "RSL guest boot — features: gui={} audio={} webcam={} 3d={} docker={}\n",
            features.gui, features.audio, features.webcam, features.gpu_3d, features.docker
        ),
    );
    let Some(pm) = detect_pkg_manager() else {
        if features.docker {
            start_docker_daemon_async();
        }
        return;
    };
    let pkgs = missing_packages(features, pm);
    if pkgs.is_empty() {
        append_provision_log("All packages for enabled features are already installed.");
        if features.docker {
            start_docker_daemon_async();
        }
        return;
    }

    let _ = thread::Builder::new()
        .name("rsl-feature-prov".into())
        .spawn(move || {
            let line = format!(
                "rsl-agent: installing missing packages for enabled features: {}",
                pkgs.join(" ")
            );
            eprintln!("{line}");
            append_provision_log(&line);
            let ok = match pm {
                PkgManager::Apt => {
                    append_provision_log("Running apt-get update...");
                    let _ = Command::new("/usr/bin/apt-get")
                        .args(["update", "-qq"])
                        .env("DEBIAN_FRONTEND", "noninteractive")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    append_provision_log(&format!("Running apt-get install {}...", pkgs.join(" ")));
                    let mut cmd = Command::new("/usr/bin/apt-get");
                    cmd.args(["install", "-y", "-qq", "--no-install-recommends"])
                        .args(&pkgs)
                        .env("DEBIAN_FRONTEND", "noninteractive")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    cmd.status().map(|s| s.success()).unwrap_or(false)
                }
                PkgManager::Apk => {
                    append_provision_log(&format!("Running apk add {}...", pkgs.join(" ")));
                    let mut cmd = Command::new("apk");
                    cmd.args(["add", "--no-cache"])
                        .args(&pkgs)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    cmd.status().map(|s| s.success()).unwrap_or(false)
                }
                PkgManager::Dnf => {
                    append_provision_log(&format!("Running dnf install {}...", pkgs.join(" ")));
                    let mut cmd = Command::new("/usr/bin/dnf");
                    cmd.args(["install", "-y", "-q"])
                        .args(&pkgs)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    cmd.status().map(|s| s.success()).unwrap_or(false)
                }
            };
            if ok {
                eprintln!("rsl-agent: feature packages installed successfully");
                append_provision_log("Feature packages installed successfully.");
                if let Some((home, uid, gid)) = user_nss.as_ref() {
                    crate::tls_proxy::install_guest_ca_in_nssdb(home, *uid, *gid);
                }
                if features.docker {
                    start_docker_daemon_now();
                }
            } else {
                let warn = format!(
                    "rsl-agent: warning: failed to auto-install some feature packages ({})",
                    pkgs.join(" ")
                );
                eprintln!("{warn}");
                append_provision_log(&warn);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_guest_features_from_cmdline() {
        assert_eq!(
            GuestFeatures::from_cmdline("console=ttyS0 root=/dev/vda rw"),
            GuestFeatures::default()
        );
        assert_eq!(
            GuestFeatures::from_cmdline("console=ttyS0 rsl.features=none"),
            GuestFeatures {
                gui: false,
                audio: false,
                webcam: false,
                gpu_3d: false,
                docker: false,
                screen: false,
            }
        );
        assert_eq!(
            GuestFeatures::from_cmdline("console=ttyS0 rsl.features=docker"),
            GuestFeatures {
                gui: false,
                audio: false,
                webcam: false,
                gpu_3d: false,
                docker: true,
                screen: false,
            }
        );
        assert_eq!(
            GuestFeatures::from_cmdline("rsl.features=gui,audio,webcam,gpu3d,docker,screen"),
            GuestFeatures {
                gui: true,
                audio: true,
                webcam: true,
                gpu_3d: true,
                docker: true,
                screen: true,
            }
        );
    }

    #[test]
    fn test_clean_stale_docker_runtime_files_removes_containerd_and_docker_pids() {
        let dir =
            std::env::temp_dir().join(format!("rsl-docker-clean-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let containerd_dir = dir.join("docker/containerd");
        std::fs::create_dir_all(&containerd_dir).unwrap();
        let standalone_ctrd = dir.join("containerd");
        std::fs::create_dir_all(&standalone_ctrd).unwrap();

        let stale_files = [
            dir.join("docker.sock"),
            dir.join("docker.pid"),
            dir.join("docker-ssd.pid"),
            containerd_dir.join("containerd.pid"),
            containerd_dir.join("containerd.sock"),
            containerd_dir.join("containerd.sock.ttrpc"),
            containerd_dir.join("containerd-debug.sock"),
            standalone_ctrd.join("containerd.pid"),
            standalone_ctrd.join("containerd.sock"),
        ];
        for f in &stale_files {
            std::fs::write(f, b"129\n").unwrap();
        }
        // Preserve unrelated config files like containerd.toml.
        let keep = containerd_dir.join("containerd.toml");
        std::fs::write(&keep, b"version = 2\n").unwrap();

        clean_stale_docker_runtime_files(&dir);

        for f in &stale_files {
            assert!(!f.exists(), "stale runtime file must be removed: {}", f.display());
        }
        assert!(keep.exists(), "containerd.toml must be preserved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_missing_packages_always_includes_sudo_when_absent() {
        let dir = std::env::temp_dir().join(format!("rsl-sudo-pkg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("usr/bin")).unwrap();

        let none = GuestFeatures::from_cmdline("rsl.features=none");
        for pm in [PkgManager::Apt, PkgManager::Apk, PkgManager::Dnf] {
            assert_eq!(missing_packages_in_root(&dir, none, pm), vec!["sudo"]);
        }

        std::fs::write(dir.join("usr/bin/sudo"), b"").unwrap();
        for pm in [PkgManager::Apt, PkgManager::Apk, PkgManager::Dnf] {
            assert!(missing_packages_in_root(&dir, none, pm).is_empty());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

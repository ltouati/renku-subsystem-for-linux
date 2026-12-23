// SPDX-License-Identifier: MIT
//! In-guest Auto-HTTPS (`https://*.rsl.local`) TLS terminator and CA trust installation.
//!
//! Mirrors the host `rsld` router (`127.17.0.x:443 -> <container-ip>:<http-port>`) inside
//! the Linux guest so browsers like Chrome running inside RSL can reach `https://<name>.rsl.local`
//! without hitting `ECONNREFUSED` on containers that only expose plaintext HTTP (e.g. nginx `:80`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rsl_proto::{RSL_LOCAL_DOMAIN, RouteEntry};
use rustls::ServerConnection;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

const HOST_CERT_DIR: &str = "/mnt/boot/home/config/settings/rsl/certs";
const GUEST_CA_PATH: &str = "/usr/local/share/ca-certificates/rsl-ca.crt";
const MAX_CERT_BYTES: u64 = 64 * 1024;
const MAX_GUEST_LISTENERS: usize = 64;
const MAX_ACTIVE_CONNS: usize = 128;
const MAX_PENDING_BYTES: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const TLS_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);

struct ConnGuard;

impl ConnGuard {
    fn try_acquire() -> Option<Self> {
        let mut cur = ACTIVE_CONNS.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_ACTIVE_CONNS {
                return None;
            }
            match ACTIVE_CONNS.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Install the host's RSL Root CA into the guest's system trust store (`/usr/local/share/ca-certificates`)
/// and refresh `ca-certificates.crt` when changed.
pub fn install_guest_ca_from_host() {
    let host_ca = Path::new(HOST_CERT_DIR).join("rsl-ca.crt");
    let guest_ca = Path::new(GUEST_CA_PATH);
    if install_guest_ca_file(&host_ca, guest_ca) {
        for updater in ["/usr/sbin/update-ca-certificates", "/usr/bin/update-ca-certificates"] {
            if Path::new(updater).exists() {
                let _ = Command::new(updater)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                break;
            }
        }
    }
}

/// Import the RSL Root CA into a Linux user's Chrome/Chromium NSS database (`~/.pki/nssdb`)
/// using `certutil` dropped to `(uid, gid)` so Chrome trusts `https://*.rsl.local` without warnings.
pub fn install_guest_ca_in_nssdb(user_home: &Path, uid: u32, gid: u32) {
    let ca_path = if Path::new(GUEST_CA_PATH).is_file() {
        PathBuf::from(GUEST_CA_PATH)
    } else {
        let host_ca = Path::new(HOST_CERT_DIR).join("rsl-ca.crt");
        if !host_ca.is_file() {
            return;
        }
        host_ca
    };
    let certutil = ["/usr/bin/certutil", "/bin/certutil"]
        .into_iter()
        .find(|p| Path::new(p).exists());
    let Some(certutil) = certutil else {
        return;
    };
    let nssdb = user_home.join(".pki").join("nssdb");
    let db_arg = format!("sql:{}", nssdb.display());

    // Create ~/.pki/nssdb as the target user so we never follow user-controlled symlinks as root.
    if let Some(mkdir) = ["/bin/mkdir", "/usr/bin/mkdir"]
        .into_iter()
        .find(|p| Path::new(p).exists())
    {
        let _ = Command::new(mkdir)
            .args(["-p", &nssdb.to_string_lossy()])
            .uid(uid)
            .gid(gid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    if !nssdb.join("cert9.db").exists() {
        let _ = Command::new(certutil)
            .args(["-d", &db_arg, "-N", "--empty-password"])
            .uid(uid)
            .gid(gid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // Remove any previous entry with the same nickname so CA rotation stays clean.
    let _ = Command::new(certutil)
        .args(["-d", &db_arg, "-D", "-n", "RSL Local Development CA"])
        .uid(uid)
        .gid(gid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new(certutil)
        .args([
            "-d",
            &db_arg,
            "-A",
            "-t",
            "C,,",
            "-n",
            "RSL Local Development CA",
            "-i",
            &ca_path.to_string_lossy(),
        ])
        .uid(uid)
        .gid(gid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Copy `host_ca` to `guest_ca` (`0644`) if `host_ca` is a valid bounded regular file and differs.
/// Returns `true` if `guest_ca` was created or updated.
pub fn install_guest_ca_file(host_ca: &Path, guest_ca: &Path) -> bool {
    let Ok(meta) = fs::metadata(host_ca) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CERT_BYTES {
        return false;
    }
    let Ok(bytes) = fs::read(host_ca) else {
        return false;
    };
    if !bytes.windows(27).any(|w| w == b"-----BEGIN CERTIFICATE-----") {
        return false;
    }
    if let Ok(existing) = fs::read(guest_ca)
        && existing == bytes
    {
        return false;
    }
    if let Some(parent) = guest_ca.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::write(guest_ca, &bytes).is_err() {
        return false;
    }
    let _ = fs::set_permissions(guest_ca, fs::Permissions::from_mode(0o644));
    true
}

/// Build a pure-Rust `rustls::ServerConfig` from `leaf_cert` and `leaf_key`.
pub fn load_server_config(
    leaf_cert: &Path,
    leaf_key: &Path,
) -> Option<Arc<rustls::ServerConfig>> {
    let cert_meta = fs::metadata(leaf_cert).ok()?;
    let key_meta = fs::metadata(leaf_key).ok()?;
    if !cert_meta.is_file()
        || !key_meta.is_file()
        || cert_meta.len() > MAX_CERT_BYTES
        || key_meta.len() > MAX_CERT_BYTES
    {
        return None;
    }
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(leaf_cert)
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if certs.is_empty() {
        return None;
    }
    let key = PrivateKeyDer::from_pem_file(leaf_key).ok()?;
    let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls_rustcrypto::provider(),
    ))
    .with_safe_default_protocol_versions()
    .ok()?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .ok()?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Some(Arc::new(cfg))
}

/// Pick the best plaintext HTTP backend port for Auto-HTTPS `:443` termination.
/// Returns `None` if the container already exposes port `443` directly or has no ports.
#[must_use]
pub fn pick_http_backend_port(ports: &[u16]) -> Option<u16> {
    if ports.contains(&443) {
        return None;
    }
    for &preferred in &[80u16, 8080, 3000, 5000, 8000, 8888] {
        if ports.contains(&preferred) {
            return Some(preferred);
        }
    }
    ports.first().copied()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ListenerTarget {
    target_ip: [u8; 4],
    target_port: u16,
    is_tls: bool,
}

struct ActiveListener {
    addr: SocketAddrV4,
    target: ListenerTarget,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ActiveListener {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&SocketAddr::V4(self.addr), Duration::from_millis(50));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ActiveListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Manages in-guest `127.17.0.x` loopback listeners (HTTP passthrough + Auto-HTTPS `:443`)
/// for Docker/Podman containers so guest browsers reach `https://<name>.rsl.local`.
pub struct GuestTlsRouter {
    cert_dir: PathBuf,
    tls_config: Option<Arc<rustls::ServerConfig>>,
    id_to_ip: HashMap<String, [u8; 4]>,
    next_octet: u16,
    listeners: HashMap<([u8; 4], u16), ActiveListener>,
}

impl Default for GuestTlsRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl GuestTlsRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::with_cert_dir(PathBuf::from(HOST_CERT_DIR))
    }

    #[must_use]
    pub fn with_cert_dir(cert_dir: PathBuf) -> Self {
        Self {
            cert_dir,
            tls_config: None,
            id_to_ip: HashMap::new(),
            next_octet: 2, // 127.17.0.2+ (127.17.0.1 is reserved for VM)
            listeners: HashMap::new(),
        }
    }

    fn ensure_tls_config(&mut self) -> Option<Arc<rustls::ServerConfig>> {
        if let Some(cfg) = self.tls_config.as_ref() {
            return Some(Arc::clone(cfg));
        }
        let leaf_cert = self.cert_dir.join("rsl-wildcard.crt");
        let leaf_key = self.cert_dir.join("rsl-wildcard.key");
        let cfg = load_server_config(&leaf_cert, &leaf_key)?;
        self.tls_config = Some(Arc::clone(&cfg));
        Some(cfg)
    }

    fn alloc_ip(&mut self, id: &str) -> Option<[u8; 4]> {
        if let Some(&ip) = self.id_to_ip.get(id) {
            return Some(ip);
        }
        let used: HashSet<[u8; 4]> = self.id_to_ip.values().copied().collect();
        for _ in 0..250 {
            let cur = self.next_octet;
            self.next_octet = if cur >= 254 { 2 } else { cur + 1 };
            let candidate = [127, 17, 0, cur as u8];
            if !used.contains(&candidate) {
                self.id_to_ip.insert(id.to_owned(), candidate);
                return Some(candidate);
            }
        }
        None
    }

    /// Reconcile guest loopback listeners against `routes` and return the `/etc/hosts`
    /// `(ip, fqdns)` entries to write.
    pub fn sync_routes(&mut self, routes: &[RouteEntry]) -> Vec<([u8; 4], Vec<String>)> {
        let mut host_entries: Vec<([u8; 4], Vec<String>)> = Vec::new();
        host_entries.push(([127, 0, 0, 1], vec![RSL_LOCAL_DOMAIN.to_owned()]));

        let tls_cfg = self.ensure_tls_config();
        let active_ids: HashSet<&str> = routes
            .iter()
            .filter(|r| r.id != "vm")
            .map(|r| r.id.as_str())
            .collect();
        self.id_to_ip.retain(|id, _| active_ids.contains(id.as_str()));

        struct PlannedHostEntry {
            loopback_ip: Option<[u8; 4]>,
            fallback_ip: [u8; 4],
            fqdns: Vec<String>,
        }

        let mut desired: HashMap<([u8; 4], u16), ListenerTarget> = HashMap::new();
        let mut planned_entries: Vec<PlannedHostEntry> = Vec::new();

        for r in routes {
            if r.id == "vm" {
                continue;
            }
            let fqdns: Vec<String> = r
                .names
                .iter()
                .map(|n| format!("{n}.{RSL_LOCAL_DOMAIN}"))
                .collect();
            if fqdns.is_empty() {
                continue;
            }

            if tls_cfg.is_none() {
                // No TLS certs available: fall back to direct container bridge IP.
                planned_entries.push(PlannedHostEntry {
                    loopback_ip: None,
                    fallback_ip: r.target_ip,
                    fqdns,
                });
                continue;
            }

            let Some(loopback_ip) = self.alloc_ip(&r.id) else {
                planned_entries.push(PlannedHostEntry {
                    loopback_ip: None,
                    fallback_ip: r.target_ip,
                    fqdns,
                });
                continue;
            };

            let mut container_bound_any = false;
            for &port in &r.ports {
                if desired.len() < MAX_GUEST_LISTENERS {
                    desired.insert(
                        (loopback_ip, port),
                        ListenerTarget {
                            target_ip: r.target_ip,
                            target_port: port,
                            is_tls: false,
                        },
                    );
                    container_bound_any = true;
                }
            }
            if let Some(http_port) = pick_http_backend_port(&r.ports)
                && desired.len() < MAX_GUEST_LISTENERS
            {
                desired.insert(
                    (loopback_ip, 443),
                    ListenerTarget {
                        target_ip: r.target_ip,
                        target_port: http_port,
                        is_tls: true,
                    },
                );
                container_bound_any = true;
            }
            planned_entries.push(PlannedHostEntry {
                loopback_ip: container_bound_any.then_some(loopback_ip),
                fallback_ip: r.target_ip,
                fqdns,
            });
        }

        // Tear down stale or changed listeners.
        let to_remove: Vec<([u8; 4], u16)> = self
            .listeners
            .iter()
            .filter(|(k, l)| desired.get(*k) != Some(&l.target))
            .map(|(k, _)| *k)
            .collect();
        for k in to_remove {
            if let Some(mut l) = self.listeners.remove(&k) {
                l.shutdown();
            }
        }

        // Spawn missing listeners.
        for ((ip, port), target) in desired {
            if self.listeners.contains_key(&(ip, port)) {
                continue;
            }
            let bind_addr = SocketAddrV4::new(Ipv4Addr::from(ip), port);
            let Ok(listener) = TcpListener::bind(bind_addr) else {
                continue;
            };
            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = Arc::clone(&stop);
            let tls_c = if target.is_tls { tls_cfg.clone() } else { None };
            let handle = thread::Builder::new()
                .name(format!("rsl-gtls-{port}"))
                .spawn(move || {
                    for stream in listener.incoming() {
                        if stop_c.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(client) = stream else {
                            continue;
                        };
                        let Some(guard) = ConnGuard::try_acquire() else {
                            drop(client);
                            continue;
                        };
                        let _ = client.set_nodelay(true);
                        let cfg = tls_c.clone();
                        let _ = thread::Builder::new()
                            .name("rsl-gproxy".to_owned())
                            .spawn(move || {
                                let _guard = guard;
                                let upstream_addr = SocketAddr::V4(SocketAddrV4::new(
                                    Ipv4Addr::from(target.target_ip),
                                    target.target_port,
                                ));
                                let Ok(upstream) =
                                    TcpStream::connect_timeout(&upstream_addr, CONNECT_TIMEOUT)
                                else {
                                    return;
                                };
                                let _ = upstream.set_nodelay(true);
                                if let Some(tls) = cfg {
                                    splice_tls_stream(client, upstream, tls);
                                } else {
                                    splice_raw_tcp(client, upstream);
                                }
                            });
                    }
                })
                .ok();
            self.listeners.insert(
                (ip, port),
                ActiveListener {
                    addr: bind_addr,
                    target,
                    stop,
                    handle,
                },
            );
        }

        // Only advertise loopback_ip in /etc/hosts if at least one listener actually bound on it.
        for entry in planned_entries {
            let ip = match entry.loopback_ip {
                Some(lb) if self.listeners.keys().any(|(bound_ip, _)| *bound_ip == lb) => lb,
                _ => entry.fallback_ip,
            };
            host_entries.push((ip, entry.fqdns));
        }

        host_entries
    }
}

fn splice_raw_tcp(mut client: TcpStream, mut upstream: TcpStream) {
    let (Ok(mut c_r), Ok(mut u_w)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    let t = thread::Builder::new()
        .name("rsl-graw-c2u".to_owned())
        .spawn(move || {
            let _ = io::copy(&mut c_r, &mut u_w);
            let _ = u_w.shutdown(Shutdown::Write);
        });
    let _ = io::copy(&mut upstream, &mut client);
    let _ = client.shutdown(Shutdown::Write);
    if let Ok(h) = t {
        let _ = h.join();
    }
}

fn set_fd_nonblocking(fd: libc::c_int) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Terminate TLS on `client` and bidirectionally splice plaintext bytes with `upstream`.
pub fn splice_tls_stream(
    mut client: TcpStream,
    mut upstream: TcpStream,
    tls_cfg: Arc<rustls::ServerConfig>,
) {
    let Ok(mut conn) = ServerConnection::new(tls_cfg) else {
        return;
    };
    set_fd_nonblocking(client.as_raw_fd());
    set_fd_nonblocking(upstream.as_raw_fd());

    let mut plain_to_upstream: Vec<u8> = Vec::new();
    let mut plain_offset = 0usize;
    let mut client_eof = false;
    let mut upstream_eof = false;
    let mut upstream_write_closed = false;
    let mut last_activity = Instant::now();
    let mut buf = [0u8; 16384];

    loop {
        if last_activity.elapsed() > TLS_IDLE_TIMEOUT {
            break;
        }
        let mut made_progress = false;

        while conn.wants_write() {
            match conn.write_tls(&mut client) {
                Ok(0) => {
                    client_eof = true;
                    break;
                }
                Ok(_) => {
                    made_progress = true;
                    last_activity = Instant::now();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return,
            }
        }

        if !client_eof
            && conn.wants_read()
            && plain_to_upstream.len().saturating_sub(plain_offset) < MAX_PENDING_BYTES
        {
            match conn.read_tls(&mut client) {
                Ok(0) => {
                    client_eof = true;
                }
                Ok(_) => {
                    made_progress = true;
                    last_activity = Instant::now();
                    if conn.process_new_packets().is_err() {
                        while conn.wants_write() {
                            if conn.write_tls(&mut client).is_err() {
                                break;
                            }
                        }
                        return;
                    }
                    loop {
                        match conn.reader().read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                plain_to_upstream.extend_from_slice(&buf[..n]);
                                made_progress = true;
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                client_eof = true;
                                break;
                            }
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
        }

        if plain_offset < plain_to_upstream.len() {
            match upstream.write(&plain_to_upstream[plain_offset..]) {
                Ok(0) => return,
                Ok(n) => {
                    plain_offset += n;
                    made_progress = true;
                    last_activity = Instant::now();
                    if plain_offset == plain_to_upstream.len() {
                        plain_to_upstream.clear();
                        plain_offset = 0;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
        }

        if client_eof && plain_offset == plain_to_upstream.len() && !upstream_write_closed {
            let _ = upstream.shutdown(Shutdown::Write);
            upstream_write_closed = true;
        }

        if !upstream_eof && !conn.is_handshaking() && !conn.wants_write() {
            match upstream.read(&mut buf) {
                Ok(0) => {
                    upstream_eof = true;
                    conn.send_close_notify();
                    made_progress = true;
                }
                Ok(n) => {
                    if conn.writer().write_all(&buf[..n]).is_err() {
                        return;
                    }
                    made_progress = true;
                    last_activity = Instant::now();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    upstream_eof = true;
                    conn.send_close_notify();
                }
            }
        }

        if upstream_eof && !conn.wants_write() {
            break;
        }

        if made_progress {
            continue;
        }

        let mut c_events: libc::c_short = 0;
        if !client_eof
            && conn.wants_read()
            && plain_to_upstream.len().saturating_sub(plain_offset) < MAX_PENDING_BYTES
        {
            c_events |= libc::POLLIN;
        }
        if conn.wants_write() {
            c_events |= libc::POLLOUT;
        }
        let mut u_events: libc::c_short = 0;
        if !upstream_eof && !conn.is_handshaking() && !conn.wants_write() {
            u_events |= libc::POLLIN;
        }
        if plain_offset < plain_to_upstream.len() {
            u_events |= libc::POLLOUT;
        }
        let mut pfds = [
            libc::pollfd {
                fd: client.as_raw_fd(),
                events: c_events,
                revents: 0,
            },
            libc::pollfd {
                fd: upstream.as_raw_fd(),
                events: u_events,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, 1000) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pick_http_backend_port() {
        assert_eq!(pick_http_backend_port(&[80]), Some(80));
        assert_eq!(pick_http_backend_port(&[8080, 80]), Some(80));
        assert_eq!(pick_http_backend_port(&[3000, 9000]), Some(3000));
        assert_eq!(pick_http_backend_port(&[80, 443]), None);
        assert_eq!(pick_http_backend_port(&[]), None);
    }

    #[test]
    fn test_install_guest_ca_file_validates_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("rsl-guest-ca-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("rsl-ca.crt");
        let dst = dir.join("ca-certificates/rsl-ca.crt");

        // Rejects non-PEM content
        fs::write(&src, b"not a cert").unwrap();
        assert!(!install_guest_ca_file(&src, &dst));
        assert!(!dst.exists());

        // Accepts valid PEM and is idempotent on second call
        let pem = b"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
        fs::write(&src, pem).unwrap();
        assert!(install_guest_ca_file(&src, &dst));
        assert_eq!(fs::read(&dst).unwrap(), pem);
        assert!(!install_guest_ca_file(&src, &dst));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_guest_tls_router_falls_back_to_bridge_ip_without_certs() {
        let dir = std::env::temp_dir().join(format!("rsl-gtls-nocert-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut router = GuestTlsRouter::with_cert_dir(dir);
        let routes = vec![RouteEntry {
            id: "cid1".to_owned(),
            names: vec!["epic-villani".to_owned()],
            target_ip: [172, 17, 0, 2],
            ports: vec![80],
        }];
        let entries = router.sync_routes(&routes);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].0, [172, 17, 0, 2]);
        assert_eq!(entries[1].1, vec!["epic-villani.rsl.local"]);
    }
}

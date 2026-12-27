// SPDX-License-Identifier: MIT
//! Linux guest agent library for RSL (multiplexed PTY & piped command execution).

pub mod docker;
pub mod features;
pub mod interop;
pub mod ports;
#[cfg(target_os = "linux")]
pub mod pty;
#[cfg(target_os = "linux")]
pub mod screencast;
pub mod tls_proxy;
pub mod user;
#[cfg(target_os = "linux")]
pub mod video;
#[cfg(target_os = "linux")]
pub mod wayland;

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use rsl_proto::{
    DEFAULT_TUNNEL_PORT, Frame, MAX_PORT_LIST, PROTOCOL_VERSION, WinSize, read_frame, write_frame,
};

const MAX_SESSIONS_PER_CONN: usize = 64;
const MAX_CONCURRENT_AGENT_CONNS: usize = 16;
const STREAM_CHUNK_SIZE: usize = 16 * 1024;
const DEFAULT_PATH_ENV: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const PORT_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

#[cfg(target_os = "linux")]
const AF_VSOCK: libc::c_int = 40;
#[cfg(target_os = "linux")]
const VMADDR_CID_HOST: u32 = 2;
#[cfg(target_os = "linux")]
const VMADDR_CID_ANY: u32 = u32::MAX;

#[cfg(target_os = "linux")]
#[repr(C)]
struct SockAddrVm {
    svm_family: libc::sa_family_t,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_flags: u8,
    svm_zero: [u8; 3],
}

#[cfg(target_os = "linux")]
const _: () = {
    assert!(std::mem::size_of::<SockAddrVm>() == 16);
};

#[cfg(target_os = "linux")]
fn bind_vsock_listener(port: u32) -> io::Result<OwnedFd> {
    let raw_fd = unsafe {
        libc::socket(
            AF_VSOCK,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let addr = SockAddrVm {
        svm_family: AF_VSOCK as libc::sa_family_t,
        svm_reserved1: 0,
        svm_port: port,
        svm_cid: VMADDR_CID_ANY,
        svm_flags: 0,
        svm_zero: [0; 3],
    };
    let rc = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            std::mem::size_of::<SockAddrVm>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::listen(fd.as_raw_fd(), 16) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

enum AgentStream {
    Tcp(TcpStream),
    #[cfg(target_os = "linux")]
    Fd(OwnedFd),
}

impl AgentStream {
    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Tcp(s) => Ok(Self::Tcp(s.try_clone()?)),
            #[cfg(target_os = "linux")]
            Self::Fd(fd) => {
                let dup = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
                if dup < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self::Fd(unsafe { OwnedFd::from_raw_fd(dup) }))
            }
        }
    }
}

impl Read for AgentStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(target_os = "linux")]
            Self::Fd(fd) => loop {
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n >= 0 {
                    return Ok(n as usize);
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            },
        }
    }
}

impl Write for AgentStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(target_os = "linux")]
            Self::Fd(fd) => loop {
                let n = unsafe {
                    libc::send(
                        fd.as_raw_fd(),
                        buf.as_ptr().cast(),
                        buf.len(),
                        libc::MSG_NOSIGNAL,
                    )
                };
                if n >= 0 {
                    return Ok(n as usize);
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            },
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(target_os = "linux")]
            Self::Fd(_) => Ok(()),
        }
    }
}

/// Cloneable handle that stops a running `AgentServer` immediately (waking `poll(2)`).
#[derive(Clone)]
pub struct ShutdownHandle {
    stop: Arc<AtomicBool>,
    wake_tx: Arc<OwnedFd>,
}

impl ShutdownHandle {
    pub fn request_shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        let b = 1u8;
        let _ = unsafe {
            libc::write(
                self.wake_tx.as_raw_fd(),
                (&raw const b).cast::<libc::c_void>(),
                1,
            )
        };
    }

    #[must_use]
    pub fn is_requested(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

fn make_wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1i32; 2];
    #[cfg(target_os = "linux")]
    {
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            unsafe { OwnedFd::from_raw_fd(fds[0]) },
            unsafe { OwnedFd::from_raw_fd(fds[1]) },
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let wake_rx = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let wake_tx = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [wake_rx.as_raw_fd(), wake_tx.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error());
            }
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if fd_flags < 0
                || unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok((wake_rx, wake_tx))
    }
}

struct ConnSlotGuard(Arc<AtomicUsize>);

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Default)]
struct SessionDefaults {
    default_user: Option<user::GuestUser>,
    xdg_runtime_dir: Option<PathBuf>,
}

/// Event-driven TCP + optional AF_VSOCK server accepting multiplexed `rsl-proto` connections.
pub struct AgentServer {
    listener: Option<TcpListener>,
    addr: SocketAddr,
    allowed_tcp_peer: Option<IpAddr>,
    #[cfg(target_os = "linux")]
    vsock_listener: Option<OwnedFd>,
    vsock_port: Option<u32>,
    wake_rx: OwnedFd,
    shutdown: ShutdownHandle,
    watch_ports: bool,
    defaults: Arc<SessionDefaults>,
    tunnel_targets: docker::AllowedTunnelTargets,
}

impl AgentServer {
    pub fn bind(addr: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let local = listener.local_addr()?;
        let (wake_rx, wake_tx) = make_wake_pipe()?;

        Ok(Self {
            listener: Some(listener),
            addr: local,
            allowed_tcp_peer: None,
            #[cfg(target_os = "linux")]
            vsock_listener: None,
            vsock_port: None,
            wake_rx,
            shutdown: ShutdownHandle {
                stop: Arc::new(AtomicBool::new(false)),
                wake_tx: Arc::new(wake_tx),
            },
            watch_ports: false,
            defaults: Arc::new(SessionDefaults::default()),
            tunnel_targets: docker::AllowedTunnelTargets::new(),
        })
    }

    /// Bind an `AF_VSOCK`-only listener (no TCP socket opened at all).
    #[cfg(target_os = "linux")]
    pub fn bind_vsock_only(port: u32) -> io::Result<Self> {
        let vsock_fd = bind_vsock_listener(port)?;
        let (wake_rx, wake_tx) = make_wake_pipe()?;
        Ok(Self {
            listener: None,
            addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)),
            allowed_tcp_peer: None,
            vsock_listener: Some(vsock_fd),
            vsock_port: Some(port),
            wake_rx,
            shutdown: ShutdownHandle {
                stop: Arc::new(AtomicBool::new(false)),
                wake_tx: Arc::new(wake_tx),
            },
            watch_ports: false,
            defaults: Arc::new(SessionDefaults::default()),
            tunnel_targets: docker::AllowedTunnelTargets::new(),
        })
    }

    /// Restrict incoming TCP connections to a single peer IP (e.g. `10.0.2.2`, the host
    /// `UserNetBackend` gateway), blocking local unprivileged guest processes and LAN hosts.
    #[must_use]
    pub fn with_allowed_tcp_peer(mut self, peer: Option<IpAddr>) -> Self {
        self.allowed_tcp_peer = peer;
        self
    }

    #[must_use]
    pub fn has_tcp_listener(&self) -> bool {
        self.listener.is_some()
    }

    /// Best-effort bind an `AF_VSOCK` (`VMADDR_CID_ANY`) listener on `port` alongside TCP.
    /// Silently stays TCP-only if the kernel lacks `AF_VSOCK` support.
    #[must_use]
    pub fn with_vsock_port(mut self, port: u32) -> Self {
        #[cfg(target_os = "linux")]
        {
            if let Ok(fd) = bind_vsock_listener(port) {
                self.vsock_listener = Some(fd);
                self.vsock_port = Some(port);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = port;
        self
    }

    #[must_use]
    pub fn vsock_port(&self) -> Option<u32> {
        self.vsock_port
    }

    #[must_use]
    pub fn tunnel_targets(&self) -> docker::AllowedTunnelTargets {
        self.tunnel_targets.clone()
    }

    /// Enable automatic `/proc/net/tcp{,6}` listening-port detection emitting `Frame::PortUpdate`.
    #[must_use]
    pub fn with_port_watcher(mut self, enabled: bool) -> Self {
        self.watch_ports = enabled;
        self
    }

    /// Set the default non-root Linux user for incoming sessions (overridable via `rsl -u root`).
    #[must_use]
    pub fn with_default_user(mut self, default_user: Option<user::GuestUser>) -> Self {
        let mut d = (*self.defaults).clone();
        d.default_user = default_user;
        self.defaults = Arc::new(d);
        self
    }

    /// Override `XDG_RUNTIME_DIR` injected into Wayland-enabled guest sessions.
    #[must_use]
    pub fn with_xdg_runtime_dir(mut self, dir: PathBuf) -> Self {
        let mut d = (*self.defaults).clone();
        d.xdg_runtime_dir = Some(dir);
        self.defaults = Arc::new(d);
        self
    }

    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    #[must_use]
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    /// Block in `poll(2)` accepting incoming `rsld` connections until shutdown is requested.
    pub fn run_until_stopped(&self) -> io::Result<()> {
        let active_conns = Arc::new(AtomicUsize::new(0));
        let mut pfds = vec![libc::pollfd {
            fd: self.wake_rx.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let tcp_idx = self.listener.as_ref().map(|l| {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: l.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });
        #[cfg(target_os = "linux")]
        let vsock_idx = self.vsock_listener.as_ref().map(|vfd| {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: vfd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });

        while !self.shutdown.is_requested() {
            for p in &mut pfds {
                p.revents = 0;
            }
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if self.shutdown.is_requested() {
                break;
            }
            if let (Some(idx), Some(listener)) = (tcp_idx, self.listener.as_ref())
                && (pfds[idx].revents & libc::POLLIN) != 0
            {
                loop {
                    match listener.accept() {
                        Ok((stream, peer_addr)) => {
                            if let Some(allowed) = self.allowed_tcp_peer
                                && peer_addr.ip() != allowed
                            {
                                eprintln!(
                                    "rsl-agent: rejecting unauthorized TCP peer {peer_addr} (expected {allowed})"
                                );
                                drop(stream);
                                continue;
                            }
                            #[allow(deprecated)]
                            if active_conns
                                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                    (n < MAX_CONCURRENT_AGENT_CONNS).then_some(n + 1)
                                })
                                .is_err()
                            {
                                drop(stream);
                                continue;
                            }
                            let guard = ConnSlotGuard(Arc::clone(&active_conns));
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_nodelay(true);
                            let sh = self.shutdown.clone();
                            let watch_ports = self.watch_ports;
                            let exclude_port = self.addr.port();
                            let defaults = Arc::clone(&self.defaults);
                            let tunnel_targets = self.tunnel_targets.clone();
                            let _ = thread::Builder::new()
                                .name("rsl-agent-conn".to_string())
                                .spawn(move || {
                                    let _guard = guard;
                                    let _ = handle_connection_with_options(
                                        AgentStream::Tcp(stream),
                                        sh,
                                        watch_ports,
                                        exclude_port,
                                        defaults,
                                        tunnel_targets,
                                    );
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
            #[cfg(target_os = "linux")]
            if let (Some(idx), Some(vfd)) = (vsock_idx, self.vsock_listener.as_ref())
                && (pfds[idx].revents & libc::POLLIN) != 0
            {
                loop {
                    let mut peer: SockAddrVm = unsafe { std::mem::zeroed() };
                    let mut peer_len = std::mem::size_of::<SockAddrVm>() as libc::socklen_t;
                    let conn_fd = unsafe {
                        libc::accept4(
                            vfd.as_raw_fd(),
                            (&raw mut peer).cast::<libc::sockaddr>(),
                            &raw mut peer_len,
                            libc::SOCK_CLOEXEC,
                        )
                    };
                    if conn_fd >= 0 {
                        let owned = unsafe { OwnedFd::from_raw_fd(conn_fd) };
                        if peer_len < std::mem::size_of::<SockAddrVm>() as libc::socklen_t
                            || peer.svm_family != AF_VSOCK as libc::sa_family_t
                            || peer.svm_cid != VMADDR_CID_HOST
                        {
                            eprintln!(
                                "rsl-agent: rejecting AF_VSOCK connection from non-host CID {}",
                                peer.svm_cid
                            );
                            drop(owned);
                            continue;
                        }
                        #[allow(deprecated)]
                        if active_conns
                            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                (n < MAX_CONCURRENT_AGENT_CONNS).then_some(n + 1)
                            })
                            .is_err()
                        {
                            drop(owned);
                            continue;
                        }
                        let guard = ConnSlotGuard(Arc::clone(&active_conns));
                        let stream = AgentStream::Fd(owned);
                        let sh = self.shutdown.clone();
                        let watch_ports = self.watch_ports;
                        let exclude_port = self.addr.port();
                        let defaults = Arc::clone(&self.defaults);
                        let tunnel_targets = self.tunnel_targets.clone();
                        let _ = thread::Builder::new()
                            .name("rsl-agent-vsock".to_string())
                            .spawn(move || {
                                let _guard = guard;
                                let _ = handle_connection_with_options(
                                    stream,
                                    sh,
                                    watch_ports,
                                    exclude_port,
                                    defaults,
                                    tunnel_targets,
                                );
                            });
                    } else {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::WouldBlock {
                            break;
                        }
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

enum SessionStdin {
    Pipe(Option<ChildStdin>),
    Pty(Arc<OwnedFd>),
}

struct ActiveSession {
    pid: i32,
    stdin: SessionStdin,
    /// Synchronizes `signal_session` / disconnect cleanup with `wait_and_finish` so
    /// `child.wait()` never releases the PID before `reaped` is set to `true`.
    reaped: Arc<Mutex<bool>>,
}

type FrameTx = mpsc::SyncSender<Frame>;
type SessionTable = HashMap<u32, ActiveSession>;

fn send_frame(writer: &FrameTx, frame: Frame) -> io::Result<()> {
    writer
        .send(frame)
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "agent writer closed"))
}

fn drain_reaped_sessions(sessions: &mut SessionTable, reaped_rx: &mpsc::Receiver<u32>) {
    while let Ok(done_id) = reaped_rx.try_recv() {
        sessions.remove(&done_id);
    }
}

/// Handle a single multiplexed `rsl-proto` TCP connection.
pub fn handle_connection(reader: TcpStream, shutdown: ShutdownHandle) -> io::Result<()> {
    handle_connection_with_options(
        AgentStream::Tcp(reader),
        shutdown,
        false,
        rsl_proto::DEFAULT_AGENT_PORT,
        Arc::new(SessionDefaults::default()),
        docker::AllowedTunnelTargets::new(),
    )
}

fn handle_connection_with_options(
    mut reader: AgentStream,
    shutdown: ShutdownHandle,
    watch_ports: bool,
    exclude_port: u16,
    defaults: Arc<SessionDefaults>,
    tunnel_targets: docker::AllowedTunnelTargets,
) -> io::Result<()> {
    let mut writer_stream = reader.try_clone()?;
    let (writer, writer_rx) = mpsc::sync_channel::<Frame>(256);
    let writer_join = thread::Builder::new()
        .name("rsl-agent-tx".to_string())
        .spawn(move || {
            while let Ok(frame) = writer_rx.recv() {
                if write_frame(&mut writer_stream, &frame).is_err() {
                    break;
                }
            }
        })?;
    let mut sessions: SessionTable = HashMap::new();
    let (reaped_tx, reaped_rx) = mpsc::channel::<u32>();

    // 1. Require Hello handshake first.
    match read_frame(&mut reader)? {
        Some(Frame::Hello { version }) if version == PROTOCOL_VERSION => {
            send_frame(
                &writer,
                Frame::HelloAck {
                    version: PROTOCOL_VERSION,
                    ok: true,
                },
            )?;
        }
        Some(Frame::Hello { .. }) => {
            let _ = send_frame(
                &writer,
                Frame::HelloAck {
                    version: PROTOCOL_VERSION,
                    ok: false,
                },
            );
            drop(writer);
            let _ = writer_join.join();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "protocol version mismatch",
            ));
        }
        _ => {
            drop(writer);
            let _ = writer_join.join();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected Hello handshake",
            ));
        }
    }

    // 1b. Optional listening-port + Docker/VM route watcher thread emitting
    //     incremental Frame::PortUpdate diffs and Frame::RoutesUpdate snapshots.
    let conn_alive = Arc::new(AtomicBool::new(true));
    let port_watcher_join = if watch_ports {
        let alive = Arc::clone(&conn_alive);
        let w = writer.clone();
        let container_sockets =
            docker::default_container_sockets(defaults.default_user.as_ref().map(|u| u.uid));
        thread::Builder::new()
            .name("rsl-port-watch".to_string())
            .spawn(move || {
                let mut watcher = ports::PortWatcher::new();
                let mut guest_tls_router = tls_proxy::GuestTlsRouter::new();
                let mut last_routes: Option<Vec<rsl_proto::RouteEntry>> = None;
                let mut prev_cpu: Option<(u64, u64)> = sample_proc_cpu_ticks();
                let mut tick: u64 = 0;
                while alive.load(Ordering::Acquire) {
                    let current = ports::scan_system_listening_ports(exclude_port);
                    if let Some((added, removed)) = watcher.diff(current) {
                        // Chunk diffs to MAX_PORT_LIST so >1024 ports cannot break frame encoding.
                        let mut failed = false;
                        for chunk in added.chunks(MAX_PORT_LIST) {
                            if send_frame(
                                &w,
                                Frame::PortUpdate {
                                    added: chunk.to_vec(),
                                    removed: Vec::new(),
                                },
                            )
                            .is_err()
                            {
                                failed = true;
                                break;
                            }
                        }
                        if !failed {
                            for chunk in removed.chunks(MAX_PORT_LIST) {
                                if send_frame(
                                    &w,
                                    Frame::PortUpdate {
                                        added: Vec::new(),
                                        removed: chunk.to_vec(),
                                    },
                                )
                                .is_err()
                                {
                                    failed = true;
                                    break;
                                }
                            }
                        }
                        if failed {
                            break;
                        }
                    }

                    // Poll VM + Docker/Podman container routes every 1s (and immediately on tick 0).
                    if tick.is_multiple_of(4) {
                        let routes = docker::scan_all_routes_from_sockets(
                            &container_sockets,
                            &[exclude_port, DEFAULT_TUNNEL_PORT],
                        );
                        if last_routes.as_ref() != Some(&routes) {
                            tunnel_targets.update_from_routes(&routes);
                            let host_entries = guest_tls_router.sync_routes(&routes);
                            docker::sync_guest_hosts_entries(Path::new("/etc/hosts"), &host_entries);
                            if send_frame(
                                &w,
                                Frame::RoutesUpdate {
                                    routes: routes.clone(),
                                },
                            )
                            .is_err()
                            {
                                break;
                            }
                            last_routes = Some(routes);
                        }
                    }
                    // Poll guest CPU/RAM telemetry every 3s (and immediately on tick 0).
                    if tick.is_multiple_of(12) {
                        let cpu_pct_tenths = match (prev_cpu, sample_proc_cpu_ticks()) {
                            (Some((p_busy, p_tot)), Some((c_busy, c_tot))) => {
                                prev_cpu = Some((c_busy, c_tot));
                                let d_tot = c_tot.saturating_sub(p_tot);
                                let d_busy = c_busy.saturating_sub(p_busy);
                                d_busy
                                    .saturating_mul(1000)
                                    .checked_div(d_tot)
                                    .unwrap_or(0)
                                    .min(1000) as u16
                            }
                            (_, cur) => {
                                prev_cpu = cur;
                                0
                            }
                        };
                        let (mem_used_mib, mem_total_mib) = read_proc_meminfo_mib();
                        if mem_total_mib > 0
                            && send_frame(
                                &w,
                                Frame::ResourceStats {
                                    cpu_pct_tenths,
                                    mem_used_mib,
                                    mem_total_mib,
                                },
                            )
                            .is_err()
                        {
                            break;
                        }
                    }
                    tick = tick.wrapping_add(1);
                    thread::sleep(PORT_WATCH_INTERVAL);
                }
            })
            .ok()
    } else {
        None
    };

    // 2. Dispatch multiplexed control & I/O frames.
    let loop_res: io::Result<()> = (|| {
        while let Some(frame) = read_frame(&mut reader)? {
            drain_reaped_sessions(&mut sessions, &reaped_rx);
            match frame {
                Frame::Ping => {
                    send_frame(&writer, Frame::Pong)?;
                }
                Frame::Shutdown => {
                    shutdown.request_shutdown();
                    break;
                }
                Frame::OpenSession {
                    id,
                    argv,
                    env,
                    cwd,
                    pty,
                } => {
                    if let Err(e) = open_session(
                        id,
                        argv,
                        env,
                        cwd,
                        pty,
                        writer.clone(),
                        &mut sessions,
                        reaped_tx.clone(),
                        &defaults,
                    ) {
                        send_frame(
                            &writer,
                            Frame::SessionOpened {
                                id,
                                ok: false,
                                error: e.to_string(),
                            },
                        )?;
                    }
                }
                Frame::Stdin { id, data } => {
                    write_session_stdin(&mut sessions, id, &data);
                }
                Frame::Resize { id, rows, cols } => {
                    resize_session(&sessions, id, rows, cols);
                }
                Frame::Signal { id, sig } => {
                    signal_session(&sessions, id, sig);
                }
                _ => {}
            }
        }
        Ok(())
    })();

    // 3. Stop port watcher and clean up any active child sessions on disconnect.
    conn_alive.store(false, Ordering::Release);
    if let Some(j) = port_watcher_join {
        let _ = j.join();
    }
    drain_reaped_sessions(&mut sessions, &reaped_rx);
    for (_, sess) in sessions.drain() {
        if let Ok(reaped) = sess.reaped.lock()
            && !*reaped
        {
            unsafe {
                libc::kill(-sess.pid, libc::SIGHUP);
                libc::kill(-sess.pid, libc::SIGTERM);
            }
        }
    }
    drop(writer);
    let _ = writer_join.join();

    loop_res
}

fn dir_is_traversable(p: &Path) -> bool {
    p.is_dir() && std::fs::read_dir(p).is_ok()
}

fn resolve_cwd(requested: &str, default_home: &Path) -> PathBuf {
    if !requested.is_empty() {
        let p = Path::new(requested);
        if dir_is_traversable(p) {
            return p.to_path_buf();
        }
    }
    if dir_is_traversable(default_home) {
        return default_home.to_path_buf();
    }
    if let Some(home) = std::env::var_os("HOME") {
        let p = PathBuf::from(home);
        if dir_is_traversable(&p) {
            return p;
        }
    }
    PathBuf::from("/")
}

#[derive(Clone, Copy)]
pub struct PreExecCreds {
    uid: libc::uid_t,
    gid: libc::gid_t,
    gids: [libc::gid_t; 8],
    ngroups: usize,
}

impl PreExecCreds {
    pub fn from_user(u: &user::GuestUser) -> Option<Self> {
        // Only drop privileges when the agent itself runs as root.
        if unsafe { libc::geteuid() } != 0 {
            return None;
        }
        let mut gids = [0 as libc::gid_t; 8];
        let mut ngroups = 0usize;
        for &g in &u.supp_gids {
            if ngroups < gids.len() {
                gids[ngroups] = g as libc::gid_t;
                ngroups += 1;
            }
        }
        if ngroups == 0 {
            gids[0] = u.gid as libc::gid_t;
            ngroups = 1;
        }
        Some(Self {
            uid: u.uid as libc::uid_t,
            gid: u.gid as libc::gid_t,
            gids,
            ngroups,
        })
    }

    /// # Safety
    /// Must only be called in `pre_exec`; uses only async-signal-safe syscalls.
    pub unsafe fn apply(self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            if unsafe { libc::setgroups(self.ngroups as _, self.gids.as_ptr()) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if unsafe { libc::setgid(self.gid) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::setuid(self.uid) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Returns `true` when the guest `virtio-gpu` PCI device advertises
/// `VIRTIO_GPU_F_CONTEXT_INIT` (feature bit 4), indicating native host-visible
/// `CAPSET_VENUS` hardware Vulkan is active.
#[cfg(target_os = "linux")]
pub(crate) fn has_virtio_gpu_venus_context_init() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/bus/virtio/drivers/virtio_gpu") else {
        return false;
    };
    for entry in entries.flatten() {
        let feat_path = entry.path().join("features");
        if let Ok(bits) = std::fs::read_to_string(feat_path)
            && bits.trim().as_bytes().get(4) == Some(&b'1')
        {
            return true;
        }
    }
    false
}

/// Inject WebGL + WebGPU flags for Chromium-family browsers while preserving
/// explicit caller overrides and `--help`/`--version` invocations.
pub const GUEST_VAAPI_DRI_DIR: &str = "/usr/local/lib/rsl-dri";
pub const GUEST_VAAPI_DRIVER_PATH: &str = "/usr/local/lib/rsl-dri/rsl_drv_video.so";

#[cfg(target_os = "linux")]
pub(crate) fn has_hw_video_codec() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        if !Path::new(GUEST_VAAPI_DRIVER_PATH).is_file() {
            return false;
        }
        let Ok(mut stream) =
            interop::connect_host_vsock(rsl_proto::video_codec::DEFAULT_VIDEO_CODEC_VSOCK_PORT)
        else {
            return false;
        };
        {
            use std::os::unix::io::AsRawFd;
            let tv = libc::timeval {
                tv_sec: 1,
                tv_usec: 0,
            };
            unsafe {
                libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    (&raw const tv).cast::<libc::c_void>(),
                    std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                );
                libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDTIMEO,
                    (&raw const tv).cast::<libc::c_void>(),
                    std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                );
            }
        }
        if rsl_proto::video_codec::write_codec_msg(
            &mut stream,
            &rsl_proto::video_codec::VideoCodecMsg::QueryCaps,
        )
        .is_err()
        {
            return false;
        }
        matches!(
            rsl_proto::video_codec::read_codec_msg(&mut stream),
            Ok(Some(rsl_proto::video_codec::VideoCodecMsg::CapsRsp(caps)))
                if caps.hw_decode_backend != 0 || caps.hw_encode_backend != 0
        )
    })
}

pub fn augment_browser_gpu_args(
    argv: &[String],
    has_hw_venus: bool,
    has_hw_vaapi: bool,
) -> Vec<String> {
    let Some(prog) = argv.first() else {
        return Vec::new();
    };
    let basename = Path::new(prog)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let is_chromium = matches!(
        basename,
        "google-chrome"
            | "google-chrome-stable"
            | "google-chrome-beta"
            | "google-chrome-unstable"
            | "chromium"
            | "chromium-browser"
            | "brave-browser"
            | "microsoft-edge"
            | "microsoft-edge-stable"
    );
    if !is_chromium
        || argv
            .iter()
            .skip(1)
            .any(|a| matches!(a.as_str(), "--version" | "-v" | "--help" | "-h" | "--disable-gpu"))
    {
        return argv.to_vec();
    }
    let mut out = Vec::with_capacity(argv.len() + 8);
    out.push(prog.clone());
    let has_flag = |f: &str| argv.iter().skip(1).any(|a| a == f || a.starts_with(&format!("{f}=")));
    if !has_flag("--enable-unsafe-webgpu") {
        out.push("--enable-unsafe-webgpu".to_string());
    }
    // Use V4L2 (/dev/video0 RSL Webcam) directly rather than org.freedesktop.portal.Camera
    // (which rsl-screencast-portal does not implement, causing a black camera preview in Meet).
    if !has_flag("--disable-features") {
        out.push("--disable-features=WebRtcPipeWireCamera".to_string());
    }
    if has_hw_venus {
        // Route ANGLE directly through Vulkan -> hardware VirtIO-GPU Venus
        // (skipping Mesa Zink's GL-to-Vulkan layer for ~30% higher WebGL FPS),
        // while leaving Skia/Wayland on EGL/DMA-BUF (do NOT pass
        // --enable-features=Vulkan, which Ozone/Wayland rejects). Explicitly
        // pass --disable-gpu-rasterization so 2D DOM overlays rasterize cleanly
        // on guest CPU without texture aliasing.
        for (flag, arg) in [
            ("--ignore-gpu-blocklist", "--ignore-gpu-blocklist"),
            ("--use-gl", "--use-gl=angle"),
            ("--use-angle", "--use-angle=vulkan"),
        ] {
            if !has_flag(flag) {
                out.push(arg.to_string());
            }
        }
        if !has_flag("--enable-gpu-rasterization") && !has_flag("--disable-gpu-rasterization") {
            out.push("--disable-gpu-rasterization".to_string());
        }
        if has_hw_vaapi {
            if !has_flag("--enable-features") {
                out.push(
                    "--enable-features=AcceleratedVideoDecodeLinuxGL,AcceleratedVideoDecodeLinuxZeroCopyGL,AcceleratedVideoEncoder,VaapiIgnoreDriverChecks"
                        .to_string(),
                );
            }
            if !has_flag("--render-node-override") {
                out.push("--render-node-override=/dev/dri/renderD128".to_string());
            }
        }
    } else if !has_flag("--enable-unsafe-swiftshader") && !has_flag("--ignore-gpu-blocklist") {
        out.push("--enable-unsafe-swiftshader".to_string());
    }
    out.extend(argv.iter().skip(1).cloned());
    out
}

fn build_base_command(
    argv: &[String],
    env: &[(String, String)],
    cwd: &str,
    session_user: Option<&user::GuestUser>,
    xdg_runtime_dir: Option<&Path>,
) -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    let has_hw_venus = has_virtio_gpu_venus_context_init();
    #[cfg(not(target_os = "linux"))]
    let has_hw_venus = false;
    #[cfg(target_os = "linux")]
    let has_hw_vaapi = has_hw_venus && has_hw_video_codec();
    #[cfg(not(target_os = "linux"))]
    let has_hw_vaapi = false;
    let effective_argv = augment_browser_gpu_args(argv, has_hw_venus, has_hw_vaapi);
    let prog = effective_argv
        .first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty argv"))?;
    #[cfg(target_os = "linux")]
    let mut cmd = if let Ok(sd_pid_raw) = std::fs::read_to_string("/run/rsl-systemd.pid")
        && let Ok(sd_pid) = sd_pid_raw.trim().parse::<u32>()
        && sd_pid > 1
        && Path::new(&format!("/proc/{sd_pid}/ns/pid")).exists()
        && Path::new("/usr/bin/nsenter").exists()
    {
        let mut c = Command::new("/usr/bin/nsenter");
        c.args(["-t", &sd_pid.to_string(), "-p", "-m", "--", prog.as_str()]);
        c.args(&effective_argv[1..]);
        c
    } else {
        let mut c = Command::new(prog);
        c.args(&effective_argv[1..]);
        c
    };
    #[cfg(not(target_os = "linux"))]
    let mut cmd = {
        let mut c = Command::new(prog);
        c.args(&effective_argv[1..]);
        c
    };

    let default_home = session_user
        .map(|u| u.home.as_path())
        .unwrap_or_else(|| Path::new("/root"));
    cmd.current_dir(resolve_cwd(cwd, default_home));

    if std::env::var_os("PATH").is_none() {
        cmd.env("PATH", DEFAULT_PATH_ENV);
    }
    if let Some(u) = session_user {
        cmd.env("HOME", &u.home);
        cmd.env("USER", &u.name);
        cmd.env("LOGNAME", &u.name);
        cmd.env("SHELL", &u.shell);
    } else if std::env::var_os("HOME").is_none() {
        cmd.env("HOME", "/root");
        cmd.env("USER", "root");
        cmd.env("LOGNAME", "root");
    }
    #[cfg(target_os = "linux")]
    {
        let xdg_dir =
            xdg_runtime_dir.unwrap_or_else(|| Path::new(wayland::DEFAULT_XDG_RUNTIME_DIR));
        let wl_sock = xdg_dir.join(wayland::DEFAULT_WAYLAND_DISPLAY);
        if wl_sock.exists() {
            cmd.env("XDG_RUNTIME_DIR", xdg_dir);
            cmd.env("XDG_SESSION_TYPE", "wayland");
            cmd.env("WAYLAND_DISPLAY", wayland::DEFAULT_WAYLAND_DISPLAY);
            cmd.env("GDK_BACKEND", "wayland");
            cmd.env("QT_QPA_PLATFORM", "wayland");
            cmd.env("SDL_VIDEODRIVER", "wayland");
            cmd.env("MOZ_ENABLE_WAYLAND", "1");
            cmd.env("ELECTRON_OZONE_PLATFORM_HINT", "wayland");
        }
        if xdg_dir.join("bus").exists() {
            cmd.env(
                "DBUS_SESSION_BUS_ADDRESS",
                screencast::session_dbus_address(xdg_dir),
            );
        }
        let x0_sock = Path::new("/tmp/.X11-unix/X0");
        if wl_sock.exists() && !x0_sock.exists() && Path::new("/usr/bin/Xwayland").exists() {
            // Cold boot: wait briefly for freshly spawned Xwayland :0 (with VirGL Glamor) to bind X0.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !x0_sock.exists() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        if x0_sock.exists() {
            cmd.env("DISPLAY", ":0");
        }
        let xauth = xdg_dir.join("Xauthority");
        if xauth.is_file() {
            cmd.env("XAUTHORITY", &xauth);
        }
        let pulse_dir = xdg_dir.join("pulse");
        let pulse_sock = pulse_dir.join("native");
        if pulse_sock.exists()
            || (pulse_dir.is_dir() && Path::new("/usr/bin/pulseaudio").exists())
        {
            cmd.env("PULSE_SERVER", format!("unix:{}", pulse_sock.display()));
        }
        let ssh_sock = Path::new(interop::DEFAULT_SSH_AGENT_GUEST_SOCK);
        if ssh_sock.exists() {
            cmd.env("SSH_AUTH_SOCK", ssh_sock);
        }
        if has_hw_venus {
            if Path::new("/usr/share/vulkan/icd.d/virtio_icd.json").exists() {
                cmd.env("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/virtio_icd.json");
                cmd.env("MESA_LOADER_DRIVER_OVERRIDE", "zink");
                // Keep descriptor-set allocation and queue submission synchronous
                // so dynamic uniform/vertex buffers are never overwritten in BAR4
                // while in-flight on the host GPU (eliminates red/magenta/stretched
                // geometry artifacts and frame rewinds under heavy WebGL loads) and
                // OOM errors propagate cleanly instead of aborting virgl_render_server.
                cmd.env("VN_PERF", "no_async_set_alloc,no_async_queue_submit");
                cmd.env("ZINK_DEBUG", "flushsync");
            }
            if Path::new(GUEST_VAAPI_DRIVER_PATH).is_file() {
                cmd.env("LIBVA_DRIVERS_PATH", GUEST_VAAPI_DRI_DIR);
                cmd.env("LIBVA_DRIVER_NAME", "rsl");
            }
        } else if Path::new("/usr/share/vulkan/icd.d/lvp_icd.json").exists() {
            cmd.env("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json");
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = xdg_runtime_dir;

    for (k, v) in env {
        if k == user::RSL_RUN_USER_ENV {
            continue;
        }
        cmd.env(k, v);
    }
    Ok(cmd)
}

#[allow(clippy::too_many_arguments)]
fn open_session(
    id: u32,
    argv: Vec<String>,
    env: Vec<(String, String)>,
    cwd: String,
    pty_opt: Option<WinSize>,
    writer: FrameTx,
    sessions: &mut SessionTable,
    reaped_tx: mpsc::Sender<u32>,
    defaults: &SessionDefaults,
) -> io::Result<()> {
    if sessions.len() >= MAX_SESSIONS_PER_CONN {
        return Err(io::Error::other("MAX_SESSIONS_PER_CONN exceeded"));
    }
    if sessions.contains_key(&id) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("duplicate session id {id}"),
        ));
    }

    let session_user =
        user::resolve_session_user(Path::new("/"), defaults.default_user.as_ref(), &env)?;
    let xdg_dir = defaults.xdg_runtime_dir.as_deref();

    match pty_opt {
        None => spawn_piped_session(
            id,
            &argv,
            &env,
            &cwd,
            session_user.as_ref(),
            xdg_dir,
            writer,
            sessions,
            reaped_tx,
        ),
        Some(ws) => {
            #[cfg(target_os = "linux")]
            {
                spawn_pty_session(
                    id,
                    &argv,
                    &env,
                    &cwd,
                    ws,
                    session_user.as_ref(),
                    xdg_dir,
                    writer,
                    sessions,
                    reaped_tx,
                )
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = ws;
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "PTY sessions are only supported on Linux",
                ))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_piped_session(
    id: u32,
    argv: &[String],
    env: &[(String, String)],
    cwd: &str,
    session_user: Option<&user::GuestUser>,
    xdg_runtime_dir: Option<&Path>,
    writer: FrameTx,
    sessions: &mut SessionTable,
    reaped_tx: mpsc::Sender<u32>,
) -> io::Result<()> {
    let mut cmd = build_base_command(argv, env, cwd, session_user, xdg_runtime_dir)?;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let creds = session_user.and_then(PreExecCreds::from_user);

    // Place piped commands in their own process group so signals (SIGINT/SIGTERM)
    // reach subshells and their entire child process tree, then drop privileges if configured.
    // SAFETY: setpgid, setgroups, setgid, and setuid are async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(c) = creds {
                c.apply()?;
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn()?;
    let pid = child.id() as i32;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let reaped = Arc::new(Mutex::new(false));

    sessions.insert(
        id,
        ActiveSession {
            pid,
            stdin: SessionStdin::Pipe(stdin),
            reaped: Arc::clone(&reaped),
        },
    );

    // Emit SessionOpened strictly BEFORE spawning reader/waiter threads so clients
    // always observe SessionOpened prior to any Stdout/Stderr/Exit frames.
    send_frame(
        &writer,
        Frame::SessionOpened {
            id,
            ok: true,
            error: String::new(),
        },
    )?;

    let out_thread = stdout.map(|mut r| {
        let w = writer.clone();
        thread::spawn(move || pump_reader_to_frame(&mut r, &w, id, false))
    });
    let err_thread = stderr.map(|mut r| {
        let w = writer.clone();
        thread::spawn(move || pump_reader_to_frame(&mut r, &w, id, true))
    });

    thread::spawn(move || {
        wait_and_finish(id, child, out_thread, err_thread, writer, reaped, reaped_tx);
    });

    Ok(())
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn spawn_pty_session(
    id: u32,
    argv: &[String],
    env: &[(String, String)],
    cwd: &str,
    ws: WinSize,
    session_user: Option<&user::GuestUser>,
    xdg_runtime_dir: Option<&Path>,
    writer: FrameTx,
    sessions: &mut SessionTable,
    reaped_tx: mpsc::Sender<u32>,
) -> io::Result<()> {
    let (master, slave) = pty::open_pty(ws)?;
    let slave_raw = slave.as_raw_fd();

    let creds = session_user.and_then(PreExecCreds::from_user);
    if let Some(c) = creds {
        unsafe {
            let _ = libc::fchown(slave_raw, c.uid, c.gid);
            let _ = libc::fchmod(slave_raw, 0o620);
        }
    }

    let mut cmd = build_base_command(argv, env, cwd, session_user, xdg_runtime_dir)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: pre_exec only calls async-signal-safe POSIX/Linux syscalls.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            for target_fd in 0..=2 {
                if libc::dup2(slave_raw, target_fd) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if slave_raw > 2 {
                libc::close(slave_raw);
            }
            if let Some(c) = creds {
                c.apply()?;
            }
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    // Parent closes slave fd immediately so master receives EIO/EOF when child exits.
    drop(slave);

    let pid = child.id() as i32;
    let master_arc = Arc::new(master);
    let master_for_reader = Arc::clone(&master_arc);
    let reaped = Arc::new(Mutex::new(false));

    sessions.insert(
        id,
        ActiveSession {
            pid,
            stdin: SessionStdin::Pty(master_arc),
            reaped: Arc::clone(&reaped),
        },
    );

    // Emit SessionOpened strictly BEFORE spawning reader/waiter threads.
    send_frame(
        &writer,
        Frame::SessionOpened {
            id,
            ok: true,
            error: String::new(),
        },
    )?;

    let w_clone = writer.clone();
    let reader_thread = thread::spawn(move || {
        let mut buf = [0u8; STREAM_CHUNK_SIZE];
        loop {
            let n = unsafe {
                libc::read(
                    master_for_reader.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n > 0 {
                if send_frame(
                    &w_clone,
                    Frame::Stdout {
                        id,
                        data: buf[..n as usize].to_vec(),
                    },
                )
                .is_err()
                {
                    break;
                }
            } else if n == 0 {
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // Linux PTY master returns EIO once all slave fds are closed.
                break;
            }
        }
    });

    thread::spawn(move || {
        wait_and_finish(
            id,
            child,
            Some(reader_thread),
            None,
            writer,
            reaped,
            reaped_tx,
        );
    });

    Ok(())
}

fn pump_reader_to_frame<R: Read>(reader: &mut R, writer: &FrameTx, id: u32, is_stderr: bool) {
    let mut buf = [0u8; STREAM_CHUNK_SIZE];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let frame = if is_stderr {
                    Frame::Stderr {
                        id,
                        data: buf[..n].to_vec(),
                    }
                } else {
                    Frame::Stdout {
                        id,
                        data: buf[..n].to_vec(),
                    }
                };
                if send_frame(writer, frame).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn wait_and_finish(
    id: u32,
    mut child: Child,
    out_thread: Option<thread::JoinHandle<()>>,
    err_thread: Option<thread::JoinHandle<()>>,
    writer: FrameTx,
    reaped: Arc<Mutex<bool>>,
    reaped_tx: mpsc::Sender<u32>,
) {
    // Wait for child exit WITHOUT reaping the PID first (`WNOWAIT`), then mark `reaped = true`
    // under the per-session lock before `child.wait()` releases the PID to the kernel.
    #[cfg(target_os = "linux")]
    {
        let pid = child.id() as libc::id_t;
        let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &raw mut siginfo,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
    if let Ok(mut guard) = reaped.lock() {
        *guard = true;
    }
    let status = child.wait();
    let _ = reaped_tx.send(id);
    // Always drain stdout/stderr/PTY readers BEFORE sending Exit so no output is lost.
    if let Some(t) = out_thread {
        let _ = t.join();
    }
    if let Some(t) = err_thread {
        let _ = t.join();
    }
    let code = match status {
        Ok(st) => st
            .code()
            .unwrap_or_else(|| st.signal().map_or(1, |sig| 128 + sig)),
        Err(_) => 1,
    };
    let _ = send_frame(&writer, Frame::Exit { id, code });
}

fn write_session_stdin(sessions: &mut SessionTable, id: u32, data: &[u8]) {
    let Some(sess) = sessions.get_mut(&id) else {
        return;
    };
    match &mut sess.stdin {
        SessionStdin::Pipe(pipe_opt) => {
            if data.is_empty() {
                *pipe_opt = None;
            } else if let Some(stdin) = pipe_opt.as_mut() {
                let _ = stdin.write_all(data);
                let _ = stdin.flush();
            }
        }
        SessionStdin::Pty(master) => {
            if !data.is_empty() {
                let mut written = 0usize;
                while written < data.len() {
                    let n = unsafe {
                        libc::write(
                            master.as_raw_fd(),
                            data[written..].as_ptr().cast::<libc::c_void>(),
                            data.len() - written,
                        )
                    };
                    if n > 0 {
                        written += n as usize;
                    } else if n < 0
                        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                    {
                        continue;
                    } else {
                        break;
                    }
                }
            }
        }
    }
}

fn resize_session(sessions: &SessionTable, id: u32, rows: u16, cols: u16) {
    #[cfg(target_os = "linux")]
    {
        if let Some(sess) = sessions.get(&id)
            && let SessionStdin::Pty(master) = &sess.stdin
        {
            let _ = pty::resize_pty(master.as_raw_fd(), rows, cols);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sessions, id, rows, cols);
    }
}

fn is_valid_session_signal(sig: i32) -> bool {
    (1..=64).contains(&sig)
}

fn signal_session(sessions: &SessionTable, id: u32, sig: i32) {
    if !is_valid_session_signal(sig) {
        return;
    }
    if let Some(sess) = sessions.get(&id)
        && let Ok(reaped) = sess.reaped.lock()
        && !*reaped
    {
        unsafe {
            libc::kill(-sess.pid, sig);
        }
    }
}

/// Read aggregate `(busy_ticks, total_ticks)` from `/proc/stat`'s `cpu ` line.
fn sample_proc_cpu_ticks() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let vals: Vec<u64> = parts.filter_map(|p| p.parse::<u64>().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3].saturating_add(vals.get(4).copied().unwrap_or(0));
    let total: u64 = vals.iter().copied().fold(0u64, u64::saturating_add);
    Some((total.saturating_sub(idle), total))
}

/// Read `(used_mib, total_mib)` from `/proc/meminfo` (`MemTotal - MemAvailable`).
fn read_proc_meminfo_mib() -> (u32, u32) {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut total_kib: u64 = 0;
    let mut avail_kib: u64 = 0;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kib = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
    }
    let used_kib = total_kib.saturating_sub(avail_kib);
    ((used_kib / 1024) as u32, (total_kib / 1024) as u32)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn spawn_test_server() -> (SocketAddr, ShutdownHandle, thread::JoinHandle<()>) {
        let srv = AgentServer::bind("127.0.0.1:0").expect("bind test server");
        let addr = srv.local_addr();
        let sh = srv.shutdown_handle();
        let join = thread::spawn(move || {
            let _ = srv.run_until_stopped();
        });
        (addr, sh, join)
    }

    #[test]
    fn test_agent_handshake_ping_and_piped_command_io_and_exit_codes() {
        let (addr, sh, join) = spawn_test_server();
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        write_frame(
            &mut s,
            &Frame::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame(&mut s).unwrap(),
            Some(Frame::HelloAck {
                version: PROTOCOL_VERSION,
                ok: true
            })
        );

        write_frame(&mut s, &Frame::Ping).unwrap();
        assert_eq!(read_frame(&mut s).unwrap(), Some(Frame::Pong));

        write_frame(
            &mut s,
            &Frame::OpenSession {
                id: 1,
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "cat; echo err-msg >&2; exit 42".into(),
                ],
                env: vec![("RSL_TEST_VAR".into(), "ok".into())],
                cwd: "/tmp".into(),
                pty: None,
            },
        )
        .unwrap();

        assert_eq!(
            read_frame(&mut s).unwrap(),
            Some(Frame::SessionOpened {
                id: 1,
                ok: true,
                error: String::new()
            })
        );

        write_frame(
            &mut s,
            &Frame::Stdin {
                id: 1,
                data: b"hello-pipe\n".to_vec(),
            },
        )
        .unwrap();
        write_frame(
            &mut s,
            &Frame::Stdin {
                id: 1,
                data: vec![],
            },
        )
        .unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut exit_code = None;
        while let Some(frame) = read_frame(&mut s).unwrap() {
            match frame {
                Frame::Stdout { id: 1, data } => out.extend_from_slice(&data),
                Frame::Stderr { id: 1, data } => err.extend_from_slice(&data),
                Frame::Exit { id: 1, code } => {
                    exit_code = Some(code);
                    break;
                }
                other => panic!("Unexpected frame: {other:?}"),
            }
        }
        assert_eq!(out, b"hello-pipe\n");
        assert_eq!(err, b"err-msg\n");
        assert_eq!(exit_code, Some(42));

        drop(s);
        sh.request_shutdown();
        join.join().unwrap();
    }

    #[test]
    fn test_agent_concurrent_multiplexed_sessions() {
        let (addr, sh, join) = spawn_test_server();
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        write_frame(
            &mut s,
            &Frame::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        let _ = read_frame(&mut s).unwrap();

        for id in [10u32, 20u32] {
            write_frame(
                &mut s,
                &Frame::OpenSession {
                    id,
                    argv: vec!["/bin/sh".into(), "-c".into(), format!("echo session-{id}")],
                    env: vec![],
                    cwd: "/nonexistent-dir-should-fallback".into(),
                    pty: None,
                },
            )
            .unwrap();
        }

        let mut outs: HashMap<u32, Vec<u8>> = HashMap::new();
        let mut exits: HashMap<u32, i32> = HashMap::new();
        while exits.len() < 2 {
            match read_frame(&mut s).unwrap().unwrap() {
                Frame::SessionOpened { ok, .. } => assert!(ok),
                Frame::Stdout { id, data } => outs.entry(id).or_default().extend_from_slice(&data),
                Frame::Exit { id, code } => {
                    exits.insert(id, code);
                }
                _ => {}
            }
        }
        assert_eq!(outs[&10], b"session-10\n");
        assert_eq!(outs[&20], b"session-20\n");
        assert_eq!(exits[&10], 0);
        assert_eq!(exits[&20], 0);

        drop(s);
        sh.request_shutdown();
        join.join().unwrap();
    }

    #[test]
    fn test_agent_pty_winsize_resize_and_sigint() {
        let (addr, sh, join) = spawn_test_server();
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

        write_frame(
            &mut s,
            &Frame::Hello {
                version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        let _ = read_frame(&mut s).unwrap();

        // 1. Verify PTY reports initial WinSize (30x100), then after Resize (45x140)
        write_frame(
            &mut s,
            &Frame::OpenSession {
                id: 3,
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "stty size; read line; stty size".into(),
                ],
                env: vec![("TERM".into(), "xterm-256color".into())],
                cwd: "/tmp".into(),
                pty: Some(WinSize {
                    rows: 30,
                    cols: 100,
                }),
            },
        )
        .unwrap();

        assert_eq!(
            read_frame(&mut s).unwrap(),
            Some(Frame::SessionOpened {
                id: 3,
                ok: true,
                error: String::new()
            })
        );

        let mut pty_out = Vec::new();
        while !String::from_utf8_lossy(&pty_out).contains("30 100") {
            match read_frame(&mut s).unwrap().unwrap() {
                Frame::Stdout { id: 3, data } => pty_out.extend_from_slice(&data),
                other => panic!("Unexpected frame while waiting for initial stty: {other:?}"),
            }
        }

        write_frame(
            &mut s,
            &Frame::Resize {
                id: 3,
                rows: 45,
                cols: 140,
            },
        )
        .unwrap();
        write_frame(
            &mut s,
            &Frame::Stdin {
                id: 3,
                data: b"go\n".to_vec(),
            },
        )
        .unwrap();

        let mut exit_code = None;
        while let Some(frame) = read_frame(&mut s).unwrap() {
            match frame {
                Frame::Stdout { id: 3, data } => pty_out.extend_from_slice(&data),
                Frame::Exit { id: 3, code } => {
                    exit_code = Some(code);
                    break;
                }
                _ => {}
            }
        }
        let text = String::from_utf8_lossy(&pty_out);
        assert!(text.contains("30 100"), "missing initial size in: {text}");
        assert!(text.contains("45 140"), "missing resized size in: {text}");
        assert_eq!(exit_code, Some(0));

        // 2. Verify Frame::Signal(SIGTERM) terminates a subshell child process tree promptly
        write_frame(
            &mut s,
            &Frame::OpenSession {
                id: 4,
                argv: vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()],
                env: vec![],
                cwd: "/tmp".into(),
                pty: None,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame(&mut s).unwrap(),
            Some(Frame::SessionOpened {
                id: 4,
                ok: true,
                error: String::new()
            })
        );
        // Give /bin/sh a moment to spawn `sleep 30`
        thread::sleep(Duration::from_millis(50));
        write_frame(
            &mut s,
            &Frame::Signal {
                id: 4,
                sig: libc::SIGINT,
            },
        )
        .unwrap();
        match read_frame(&mut s).unwrap() {
            Some(Frame::Exit { id: 4, code }) => assert_ne!(code, 0),
            other => panic!("Expected Exit for signaled subshell, got {other:?}"),
        }

        // 3. Frame::Shutdown wakes AgentServer cleanly without external connect hack
        write_frame(&mut s, &Frame::Shutdown).unwrap();
        drop(s);
        join.join().unwrap();
        assert!(sh.is_requested());
    }

    #[test]
    fn test_agent_rejects_unauthorized_tcp_peer() {
        let srv = AgentServer::bind("127.0.0.1:0")
            .unwrap()
            .with_allowed_tcp_peer(Some(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2))));
        let addr = srv.local_addr();
        let sh = srv.shutdown_handle();
        let join = thread::spawn(move || {
            let _ = srv.run_until_stopped();
        });

        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = write_frame(
            &mut s,
            &Frame::Hello {
                version: PROTOCOL_VERSION,
            },
        );
        // Server must close our 127.0.0.1 connection without sending HelloAck.
        match read_frame(&mut s) {
            Ok(None) | Err(_) => {}
            Ok(Some(other)) => panic!("unauthorized peer received frame: {other:?}"),
        }

        sh.request_shutdown();
        join.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_build_base_command_exports_xauthority_when_present() {
        let dir = std::env::temp_dir().join(format!("rsl-agent-xauth-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let xauth = dir.join("Xauthority");
        std::fs::write(&xauth, b"dummy").unwrap();

        let cmd = build_base_command(
            &["/bin/sh".into(), "-c".into(), "true".into()],
            &[],
            "/",
            None,
            Some(&dir),
        )
        .unwrap();
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(
            envs.iter().any(|(k, v)| {
                *k == std::ffi::OsStr::new("XAUTHORITY") && *v == Some(xauth.as_os_str())
            }),
            "expected XAUTHORITY={} in command env, got {:?}",
            xauth.display(),
            envs
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_augment_browser_gpu_args_hw_venus_and_swiftshader_fallback() {
        let chrome = vec!["/usr/bin/google-chrome-stable".to_string(), "https://example.com".to_string()];
        // Without hardware Venus: WebGPU + SwiftShader WebGL/WebGPU fallback
        let sw = augment_browser_gpu_args(&chrome, false, false);
        assert_eq!(
            sw,
            vec![
                "/usr/bin/google-chrome-stable",
                "--enable-unsafe-webgpu",
                "--disable-features=WebRtcPipeWireCamera",
                "--enable-unsafe-swiftshader",
                "https://example.com",
            ]
        );
        // With hardware Venus (no HW VA-API): WebGPU + ANGLE-Vulkan (direct Venus) + explicit --disable-gpu-rasterization
        let hw = augment_browser_gpu_args(&chrome, true, false);
        assert_eq!(
            hw,
            vec![
                "/usr/bin/google-chrome-stable",
                "--enable-unsafe-webgpu",
                "--disable-features=WebRtcPipeWireCamera",
                "--ignore-gpu-blocklist",
                "--use-gl=angle",
                "--use-angle=vulkan",
                "--disable-gpu-rasterization",
                "https://example.com",
            ]
        );
        // With hardware Venus + HW VA-API: also injects Chrome VA-API decode/encode feature flags
        let hw_va = augment_browser_gpu_args(&chrome, true, true);
        assert_eq!(
            hw_va,
            vec![
                "/usr/bin/google-chrome-stable",
                "--enable-unsafe-webgpu",
                "--disable-features=WebRtcPipeWireCamera",
                "--ignore-gpu-blocklist",
                "--use-gl=angle",
                "--use-angle=vulkan",
                "--disable-gpu-rasterization",
                "--enable-features=AcceleratedVideoDecodeLinuxGL,AcceleratedVideoDecodeLinuxZeroCopyGL,AcceleratedVideoEncoder,VaapiIgnoreDriverChecks",
                "--render-node-override=/dev/dri/renderD128",
                "https://example.com",
            ]
        );
        // Non-browser commands, --version, and explicit --disable-gpu are untouched
        let sh = vec!["/bin/bash".to_string(), "-l".to_string()];
        assert_eq!(augment_browser_gpu_args(&sh, false, false), sh);
        let ver = vec!["google-chrome".to_string(), "--version".to_string()];
        assert_eq!(augment_browser_gpu_args(&ver, false, false), ver);
        let nogpu = vec!["google-chrome".to_string(), "--disable-gpu".to_string()];
        assert_eq!(augment_browser_gpu_args(&nogpu, true, true), nogpu);
        // Existing caller flags are not duplicated
        let custom = vec![
            "chromium".to_string(),
            "--enable-unsafe-webgpu".to_string(),
            "--disable-features=WebRtcPipeWireCamera".to_string(),
            "--enable-unsafe-swiftshader".to_string(),
        ];
        assert_eq!(augment_browser_gpu_args(&custom, false, false), custom);
    }

    #[test]
    fn test_is_valid_session_signal_bounds() {
        assert!(!is_valid_session_signal(0));
        assert!(!is_valid_session_signal(-1));
        assert!(!is_valid_session_signal(65));
        assert!(is_valid_session_signal(libc::SIGINT));
        assert!(is_valid_session_signal(libc::SIGTERM));
        assert!(is_valid_session_signal(64));
    }
}

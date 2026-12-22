// SPDX-License-Identifier: MIT
//! Persistent transport client for `rsl-proto::video_codec` over `AF_VSOCK:20005`
//! (opened during `vaInitialize` before Chrome's GPU sandbox lockdown) with
//! `RSL_VIDEO_CODEC_SOCK` Unix-socket override for tests and fallback.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use rsl_proto::video_codec::{
    DEFAULT_VIDEO_CODEC_VSOCK_PORT, VideoCodecCaps, VideoCodecMsg, read_codec_msg, write_codec_msg,
};

pub const ENV_VIDEO_CODEC_SOCK: &str = "RSL_VIDEO_CODEC_SOCK";

const AF_VSOCK: libc::c_int = 40;
const VMADDR_CID_HOST: u32 = 2;

#[repr(C)]
struct SockaddrVm {
    svm_family: libc::sa_family_t,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_flags: u8,
    svm_zero: [u8; 3],
}

enum StreamKind {
    Unix(UnixStream),
    Vsock(File),
}

impl Read for StreamKind {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(buf),
            Self::Vsock(f) => f.read(buf),
        }
    }
}

impl Write for StreamKind {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(buf),
            Self::Vsock(f) => f.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Vsock(f) => f.flush(),
        }
    }
}

fn connect_vsock(port: u32) -> io::Result<File> {
    let fd = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let tv = libc::timeval {
        tv_sec: 10,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const tv).cast::<libc::c_void>(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&raw const tv).cast::<libc::c_void>(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    let addr = SockaddrVm {
        svm_family: AF_VSOCK as libc::sa_family_t,
        svm_reserved1: 0,
        svm_port: port,
        svm_cid: VMADDR_CID_HOST,
        svm_flags: 0,
        svm_zero: [0; 3],
    };
    let rc = unsafe {
        libc::connect(
            fd,
            (&raw const addr).cast::<libc::sockaddr>(),
            std::mem::size_of::<SockaddrVm>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err);
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub struct CodecClient {
    stream: StreamKind,
}

impl CodecClient {
    /// Connect to the host video codec bridge via `RSL_VIDEO_CODEC_SOCK` (if set)
    /// or `AF_VSOCK (VMADDR_CID_HOST, 20005)`.
    pub fn connect() -> io::Result<Self> {
        if let Ok(path) = std::env::var(ENV_VIDEO_CODEC_SOCK)
            && !path.is_empty()
        {
            let stream = UnixStream::connect(&path)?;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            return Ok(Self {
                stream: StreamKind::Unix(stream),
            });
        }
        let file = connect_vsock(DEFAULT_VIDEO_CODEC_VSOCK_PORT)?;
        Ok(Self {
            stream: StreamKind::Vsock(file),
        })
    }

    pub fn rpc(&mut self, req: &VideoCodecMsg) -> io::Result<VideoCodecMsg> {
        write_codec_msg(&mut self.stream, req)?;
        self.stream.flush()?;
        read_codec_msg(&mut self.stream)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "video codec peer closed"))
    }

    pub fn query_caps(&mut self) -> io::Result<VideoCodecCaps> {
        match self.rpc(&VideoCodecMsg::QueryCaps)? {
            VideoCodecMsg::CapsRsp(caps) => Ok(caps),
            VideoCodecMsg::Error { code, message } => Err(io::Error::other(format!(
                "QueryCaps error {code}: {message}"
            ))),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected QueryCaps response: {other:?}"),
            )),
        }
    }
}

// SPDX-License-Identifier: MIT
//! Guest-side RenkuOS interop multi-call shims (`renku-open`/`xdg-open`,
//! `renku-run`, `rsl-clip`/`wl-copy`/`wl-paste`, `rsl-audio-play`)
//! communicating with the RenkuOS host over `AF_VSOCK (VMADDR_CID_HOST, 20001/20002)`.

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rsl_proto::interop::{
    AUDIO_BITS_PER_SAMPLE, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioStreamHeader,
    DEFAULT_AUDIO_PORT, DEFAULT_INTEROP_PORT, InteropRequest, InteropResponse, MAX_AUDIO_CHUNK_LEN,
    MAX_CLIP_LEN, read_interop_response, write_audio_chunk, write_audio_header,
    write_interop_request,
};

/// Named FIFO read by `rsl-agent` and forwarded lazily over `AF_VSOCK :20002` to RenkuOS `BSoundPlayer`.
pub const DEFAULT_AUDIO_FIFO_PATH: &str = "/run/rsl-audio.pcm";

#[cfg(target_os = "linux")]
const VMADDR_CID_HOST: u32 = 2;

/// Connect to the RenkuOS host over `AF_VSOCK` (`VMADDR_CID_HOST`, `port`).
#[cfg(target_os = "linux")]
pub fn connect_host_vsock(port: u32) -> io::Result<std::fs::File> {
    use std::os::unix::io::FromRawFd;

    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_port = port;
    addr.svm_cid = VMADDR_CID_HOST;
    let rc = unsafe {
        libc::connect(
            fd,
            (&raw const addr).cast::<libc::sockaddr>(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err);
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(not(target_os = "linux"))]
pub fn connect_host_vsock(_port: u32) -> io::Result<std::fs::File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "AF_VSOCK client requires Linux guest",
    ))
}

fn send_interop(req: &InteropRequest) -> io::Result<InteropResponse> {
    let mut stream = connect_host_vsock(DEFAULT_INTEROP_PORT)?;
    write_interop_request(&mut stream, req)?;
    read_interop_response(&mut stream)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "host closed interop socket"))
}

/// If `rsl-agent` was invoked via one of its multi-call interop symlink names
/// (`renku-open`, `xdg-open`, `renku-run`, `rsl-clip`,
/// `wl-copy`, `wl-paste`, `rsl-audio-play`), execute that command and return `Some(exit_code)`.
#[must_use]
pub fn maybe_dispatch_multicall(args: &[String]) -> Option<i32> {
    let prog = args.first()?;
    let base = Path::new(prog).file_name()?.to_str()?;
    let rest = &args[1..];
    match base {
        "renku-open" | "xdg-open" => Some(cmd_open(rest)),
        "renku-run" => Some(cmd_run(rest)),
        "rsl-clip" => Some(cmd_clip(rest)),
        "wl-copy" => Some(cmd_wl_copy(rest)),
        "wl-paste" => Some(cmd_wl_paste(rest)),
        "rsl-audio-play" => Some(cmd_audio_play(rest)),
        "rsl-video-codec" => Some(cmd_video_codec(rest)),
        "rsl-notify" => Some(cmd_notify(rest)),
        _ => None,
    }
}

fn parse_notify_args(args: &[String]) -> Option<(String, String, String, u8)> {
    let mut app_name = String::from("RSL");
    let mut urgency = rsl_proto::interop::NOTIFY_URGENCY_NORMAL;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    let mut end_of_flags = false;
    while i < args.len() {
        if !end_of_flags {
            match args[i].as_str() {
                "--" => {
                    end_of_flags = true;
                    i += 1;
                    continue;
                }
                "--app" | "-a" => {
                    if let Some(v) = args.get(i + 1) {
                        app_name = v.clone();
                        i += 2;
                        continue;
                    }
                }
                "--urgency" | "-u" => {
                    if let Some(v) = args.get(i + 1) {
                        urgency = match v.to_ascii_lowercase().as_str() {
                            "low" | "0" => rsl_proto::interop::NOTIFY_URGENCY_LOW,
                            "critical" | "2" => rsl_proto::interop::NOTIFY_URGENCY_CRITICAL,
                            _ => rsl_proto::interop::NOTIFY_URGENCY_NORMAL,
                        };
                        i += 2;
                        continue;
                    }
                }
                _ => {}
            }
        }
        positional.push(args[i].clone());
        i += 1;
    }
    let summary = positional.first()?.clone();
    let body = if positional.len() > 1 {
        positional[1..].join(" ")
    } else {
        String::new()
    };
    Some((app_name, summary, body, urgency))
}

fn cmd_notify(args: &[String]) -> i32 {
    let Some((app_name, summary, body, urgency)) = parse_notify_args(args) else {
        eprintln!("usage: rsl-notify [--app <name>] [--urgency low|normal|critical] <summary> [body]");
        return 2;
    };
    match send_interop(&InteropRequest::Notify {
        app_name,
        summary,
        body,
        urgency,
    }) {
        Ok(InteropResponse::Ok { .. }) => 0,
        Ok(InteropResponse::Error { message }) => {
            eprintln!("rsl-notify: {message}");
            1
        }
        Ok(other) => {
            eprintln!("rsl-notify: unexpected response {other:?}");
            1
        }
        Err(e) => {
            eprintln!("rsl-notify: {e}");
            1
        }
    }
}

fn cmd_video_codec(args: &[String]) -> i32 {
    use rsl_proto::video_codec::{
        CODEC_H264, DEFAULT_VIDEO_CODEC_VSOCK_PORT, PIXFMT_NV12, VideoCodecMsg, format_codec_mask,
        read_codec_msg, write_codec_msg,
    };

    let sub = args.first().map(String::as_str).unwrap_or("caps");
    let mut stream = match connect_host_vsock(DEFAULT_VIDEO_CODEC_VSOCK_PORT) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rsl-video-codec: failed to connect to host vsock:{DEFAULT_VIDEO_CODEC_VSOCK_PORT}: {e}");
            return 1;
        }
    };

    match sub {
        "caps" => {
            if let Err(e) = write_codec_msg(&mut stream, &VideoCodecMsg::QueryCaps) {
                eprintln!("rsl-video-codec: write failed: {e}");
                return 1;
            }
            match read_codec_msg(&mut stream) {
                Ok(Some(VideoCodecMsg::CapsRsp(c))) => {
                    println!(
                        "decode: hw={} driver='{}' codecs={} max={}x{} flags=0x{:x}",
                        c.hw_decode_backend,
                        c.decode_driver,
                        format_codec_mask(c.decode_codec_mask),
                        c.decode_max_width,
                        c.decode_max_height,
                        c.decode_flags,
                    );
                    println!(
                        "encode: hw={} driver='{}' codecs={} max={}x{} flags=0x{:x}",
                        c.hw_encode_backend,
                        c.encode_driver,
                        format_codec_mask(c.encode_codec_mask),
                        c.encode_max_width,
                        c.encode_max_height,
                        c.encode_flags,
                    );
                    0
                }
                Ok(Some(VideoCodecMsg::Error { code, message })) => {
                    eprintln!("rsl-video-codec: host error ({code}): {message}");
                    1
                }
                Ok(other) => {
                    eprintln!("rsl-video-codec: unexpected reply: {other:?}");
                    1
                }
                Err(e) => {
                    eprintln!("rsl-video-codec: read failed: {e}");
                    1
                }
            }
        }
        "selftest" => {
            let create = VideoCodecMsg::DecodeCreate {
                codec: CODEC_H264,
                width: 640,
                height: 360,
                out_pixfmt: PIXFMT_NV12,
                extradata: Vec::new(),
            };
            if let Err(e) = write_codec_msg(&mut stream, &create) {
                eprintln!("rsl-video-codec: write failed: {e}");
                return 1;
            }
            let sid = match read_codec_msg(&mut stream) {
                Ok(Some(VideoCodecMsg::SessionCreated {
                    session_id,
                    hw_active,
                    negotiated_pixfmt,
                })) => {
                    println!(
                        "decode_session: id={session_id} hw_active={hw_active} pixfmt={negotiated_pixfmt}"
                    );
                    session_id
                }
                Ok(Some(VideoCodecMsg::Error { code, message })) => {
                    eprintln!("rsl-video-codec: decode_create failed ({code}): {message}");
                    return 1;
                }
                other => {
                    eprintln!("rsl-video-codec: unexpected create reply: {other:?}");
                    return 1;
                }
            };
            let _ = write_codec_msg(&mut stream, &VideoCodecMsg::DecodeDestroy { session_id: sid });
            let _ = read_codec_msg(&mut stream);
            0
        }
        _ => {
            eprintln!("Usage: rsl-video-codec [caps | selftest]");
            2
        }
    }
}

fn cmd_open(args: &[String]) -> i32 {
    let Some(raw) = args.first() else {
        eprintln!("Usage: renku-open <url | /boot/home/... | /mnt/boot/...>");
        return 2;
    };
    // Resolve relative paths under `/boot/home` or `/mnt/boot` to absolute paths before sending.
    let target = if !raw.contains("://") && !raw.starts_with("mailto:") && !raw.starts_with('/') {
        env::current_dir()
            .map(|d| d.join(raw).to_string_lossy().into_owned())
            .unwrap_or_else(|_| raw.clone())
    } else {
        raw.clone()
    };
    match send_interop(&InteropRequest::Open { target }) {
        Ok(InteropResponse::Ok { .. }) => 0,
        Ok(InteropResponse::Error { message }) => {
            eprintln!("renku-open: {message}");
            1
        }
        Ok(other) => {
            eprintln!("renku-open: unexpected reply {other:?}");
            1
        }
        Err(e) => {
            eprintln!("renku-open: failed to contact host ({e})");
            1
        }
    }
}

fn cmd_run(args: &[String]) -> i32 {
    let Some((program, rest)) = args.split_first() else {
        eprintln!("Usage: renku-run <host-command> [args...]");
        return 2;
    };
    let cwd = env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    match send_interop(&InteropRequest::Run {
        program: program.clone(),
        args: rest.to_vec(),
        cwd,
    }) {
        Ok(InteropResponse::RunResult {
            exit_code,
            stdout,
            stderr,
        }) => {
            let _ = io::stdout().write_all(&stdout);
            let _ = io::stderr().write_all(&stderr);
            exit_code
        }
        Ok(InteropResponse::Error { message }) => {
            eprintln!("renku-run: {message}");
            1
        }
        Ok(other) => {
            eprintln!("renku-run: unexpected reply {other:?}");
            1
        }
        Err(e) => {
            eprintln!("renku-run: failed to contact host ({e})");
            1
        }
    }
}

fn read_stdin_bounded(limit: usize) -> io::Result<String> {
    let mut buf = Vec::new();
    io::stdin().take((limit + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > limit {
        buf.truncate(limit);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn cmd_clip(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("-o" | "--get" | "get")) {
        return cmd_wl_paste(&[]);
    }
    if matches!(args.first().map(String::as_str), Some("-c" | "--clear")) {
        return send_clip_set(String::new());
    }
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        println!("Usage: rsl-clip [-o|--get | -c|--clear | <text> | < stdin]");
        return 0;
    }
    cmd_wl_copy(args)
}

fn send_clip_set(text: String) -> i32 {
    match send_interop(&InteropRequest::ClipSet { text }) {
        Ok(InteropResponse::Ok { .. }) => 0,
        Ok(InteropResponse::Error { message }) => {
            eprintln!("rsl-clip: {message}");
            1
        }
        Ok(_) => 1,
        Err(e) => {
            eprintln!("rsl-clip: failed to contact host ({e})");
            1
        }
    }
}

fn cmd_wl_copy(args: &[String]) -> i32 {
    // Skip common wl-copy flags (`-n`, `--clear`, `-t <mime>`, `--`).
    let mut text_parts = Vec::new();
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if end_of_opts {
            text_parts.push(args[i].as_str());
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => {
                end_of_opts = true;
                i += 1;
            }
            "-c" | "--clear" => return send_clip_set(String::new()),
            "-t" | "--type" => {
                i += 2;
            }
            "-n" | "--trim-newline" | "-p" | "--primary" | "-f" | "--foreground" => {
                i += 1;
            }
            other => {
                text_parts.push(other);
                i += 1;
            }
        }
    }
    let text = if !text_parts.is_empty() {
        text_parts.join(" ")
    } else {
        match read_stdin_bounded(MAX_CLIP_LEN) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("rsl-clip: failed reading stdin: {e}");
                return 1;
            }
        }
    };
    send_clip_set(text)
}

fn cmd_wl_paste(args: &[String]) -> i32 {
    let no_newline = args.iter().any(|a| a == "-n" || a == "--no-newline");
    match send_interop(&InteropRequest::ClipGet) {
        Ok(InteropResponse::ClipData { text }) => {
            let _ = io::stdout().write_all(text.as_bytes());
            if !no_newline && !text.is_empty() && !text.ends_with('\n') {
                let _ = io::stdout().write_all(b"\n");
            }
            0
        }
        Ok(InteropResponse::Error { message }) => {
            eprintln!("rsl-clip: {message}");
            1
        }
        Ok(_) => 1,
        Err(e) => {
            eprintln!("rsl-clip: failed to contact host ({e})");
            1
        }
    }
}

/// Parse a minimal RIFF/WAVE header (if present) and return `(AudioStreamHeader, data_offset)`.
pub fn parse_wav_prefix(buf: &[u8]) -> Option<(AudioStreamHeader, usize)> {
    if buf.len() < 44 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut sample_rate = AUDIO_SAMPLE_RATE;
    let mut channels = AUDIO_CHANNELS;
    let mut bits = AUDIO_BITS_PER_SAMPLE;
    while pos + 8 <= buf.len() {
        let id = &buf[pos..pos + 4];
        let size = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().ok()?) as usize;
        let data_start = pos + 8;
        if id == b"fmt " && size >= 16 && data_start + 16 <= buf.len() {
            let audio_fmt = u16::from_le_bytes(buf[data_start..data_start + 2].try_into().ok()?);
            if audio_fmt != 1 {
                return None; // Only uncompressed PCM
            }
            channels = u16::from_le_bytes(buf[data_start + 2..data_start + 4].try_into().ok()?);
            sample_rate = u32::from_le_bytes(buf[data_start + 4..data_start + 8].try_into().ok()?);
            bits = u16::from_le_bytes(buf[data_start + 14..data_start + 16].try_into().ok()?);
        } else if id == b"data" {
            if !(8_000..=192_000).contains(&sample_rate)
                || !(1..=2).contains(&channels)
                || bits != 16
            {
                return None;
            }
            return Some((
                AudioStreamHeader {
                    sample_rate,
                    channels,
                    bits_per_sample: bits,
                },
                data_start,
            ));
        }
        pos = data_start.saturating_add(size.saturating_add(size & 1));
    }
    None
}

fn cmd_audio_play(args: &[String]) -> i32 {
    let mut reader: Box<dyn Read> = match args.first() {
        Some(path) if path != "-" => match fs::File::open(path) {
            Ok(f) => Box::new(f),
            Err(e) => {
                eprintln!("rsl-audio-play: cannot open '{path}': {e}");
                return 1;
            }
        },
        _ => Box::new(io::stdin()),
    };

    let mut first_buf = vec![0u8; 4096];
    let first_n = match reader.read(&mut first_buf) {
        Ok(0) => return 0,
        Ok(n) => n,
        Err(e) => {
            eprintln!("rsl-audio-play: read failed: {e}");
            return 1;
        }
    };

    let (hdr, pcm_start) = match parse_wav_prefix(&first_buf[..first_n]) {
        Some((h, off)) => (h, off),
        None => (AudioStreamHeader::default(), 0),
    };

    let mut stream = match connect_host_vsock(DEFAULT_AUDIO_PORT) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rsl-audio-play: failed to connect to host audio bridge ({e})");
            return 1;
        }
    };

    if let Err(e) = write_audio_header(&mut stream, &hdr) {
        eprintln!("rsl-audio-play: header write failed: {e}");
        return 1;
    }
    if pcm_start < first_n
        && let Err(e) = write_audio_chunk(&mut stream, &first_buf[pcm_start..first_n])
    {
        eprintln!("rsl-audio-play: write failed: {e}");
        return 1;
    }

    let mut chunk = vec![0u8; MAX_AUDIO_CHUNK_LEN.min(8192)];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if write_audio_chunk(&mut stream, &chunk[..n]).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = write_audio_chunk(&mut stream, &[]);
    0
}

/// Returns `true` when the Linux kernel exposed a hardware ALSA playback card (e.g. `virtio-snd`).
#[must_use]
pub fn has_hardware_sound_card() -> bool {
    Path::new("/dev/snd/pcmC0D0p").exists()
}

/// Render the auto-generated `/etc/asound.conf` content for the active guest audio configuration.
///
/// When hardware `virtio-snd` is absent and the `audio` feature is disabled, routes ALSA `default`
/// to `type null` so non-root apps (like Chrome's AudioService) succeed silently instead of hitting
/// `EACCES` on `/run/rsl-audio.pcm` and stalling `<video>` playback.
///
/// Note: ALSA `dmix` is intentionally avoided on `virtio-snd` because `dmix` uses freerunning
/// `MMAP_INTERLEAVED` (`appl_ptr == 0`) which stalls `virtio_snd`'s message-passing TX queue at
/// `hw_ptr == 0` on Linux 7.x. When PulseAudio is available, ALSA routes through `type pulse`
/// (which opens `hw:0,0` with `tsched=0 mmap=0` / `RW_INTERLEAVED`); otherwise it uses `plug`
/// directly over `hw:0,0`.
#[must_use]
pub fn render_asound_conf(
    has_hw_snd: bool,
    _has_hw_capture: bool,
    audio_enabled: bool,
    use_pulse: bool,
) -> &'static str {
    if has_hw_snd && use_pulse {
        r#"# Auto-generated by rsl-agent for VirtIO-Snd via PulseAudio
pcm.!default {
    type pulse
}
ctl.!default {
    type pulse
}
"#
    } else if has_hw_snd {
        r#"# Auto-generated by rsl-agent for VirtIO-Snd direct hardware audio
pcm.!default {
    type plug
    slave.pcm "hw:0,0"
}
ctl.!default {
    type hw
    card 0
}
"#
    } else if audio_enabled {
        r#"# Auto-generated by rsl-agent for RenkuOS Media Kit audio playback
pcm.!default {
    type plug
    slave {
        pcm "rsl_out"
        format S16_LE
        rate 48000
        channels 2
    }
}
pcm.rsl_out {
    type file
    slave.pcm "null"
    format "raw"
    file "/run/rsl-audio.pcm"
}
ctl.!default {
    type null
}
"#
    } else {
        r#"# Auto-generated by rsl-agent (audio disabled; null sink prevents ALSA EACCES stalls)
pcm.!default {
    type null
}
ctl.!default {
    type null
}
"#
    }
}

/// Install multi-call interop symlinks in `/usr/local/bin` and configure default ALSA routing
/// (hardware `virtio-snd` via ALSA `dmix` when present, `/run/rsl-audio.pcm` FIFO fallback when
/// `audio_enabled` is true, or ALSA `null` sink when audio is disabled).
pub fn install_guest_interop_shims(agent_path: &Path, audio_enabled: bool) {
    let bin_dir = Path::new("/usr/local/bin");
    let _ = fs::create_dir_all(bin_dir);

    let always_links = [
        "renku-open",
        "renku-run",
        "rsl-clip",
        "rsl-audio-play",
        "rsl-video-codec",
        "rsl-notify",
    ];
    for name in always_links {
        let link = bin_dir.join(name);
        let _ = fs::remove_file(&link);
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(agent_path, &link);
    }

    // Only provide fallback shims for standard Linux desktop tools if not already installed.
    for fallback in ["xdg-open", "wl-copy", "wl-paste"] {
        let link = bin_dir.join(fallback);
        let usr_bin = Path::new("/usr/bin").join(fallback);
        if !link.exists() && !usr_bin.exists() {
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink(agent_path, &link);
        }
    }

    // Ensure unprivileged guest users (and Chrome's sandboxed AudioService) can access /dev/snd/*
    // when VirtIO-Snd is attached, and /dev/dri/* when VirtIO-GPU is attached.
    let has_hw_snd = has_hardware_sound_card();
    #[cfg(unix)]
    if has_hw_snd && let Ok(entries) = fs::read_dir("/dev/snd") {
        use std::os::unix::fs::PermissionsExt;
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o666));
            }
        }
    }
    #[cfg(unix)]
    if let Ok(entries) = fs::read_dir("/dev/dri") {
        use std::os::unix::fs::PermissionsExt;
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o666));
            }
        }
    }

    // Auto-upgrade any previous auto-generated `/etc/asound.conf` while respecting user-edited files.
    let asound = Path::new("/etc/asound.conf");
    let should_write_asound = match fs::read_to_string(asound) {
        Err(_) => true,
        Ok(existing) => existing.starts_with("# Auto-generated by rsl-agent"),
    };
    if should_write_asound {
        let has_hw_capture = has_hw_snd && Path::new("/dev/snd/pcmC0D0c").exists();
        let use_pulse = audio_enabled
            && Path::new("/usr/bin/pulseaudio").exists()
            && Path::new("/usr/lib/x86_64-linux-gnu/alsa-lib/libasound_module_pcm_pulse.so")
                .exists();
        let conf = render_asound_conf(has_hw_snd, has_hw_capture, audio_enabled, use_pulse);
        let _ = fs::write(asound, conf);
    }
}

/// Background FIFO forwarder reading 48 kHz stereo S16LE PCM from `fifo_path`
/// (written by PulseAudio `module-pipe-sink` or ALSA `pcm.rsl_out`) and streaming it lazily
/// over `AF_VSOCK (VMADDR_CID_HOST, 20002)` to RenkuOS `rsl-gui` (`BSoundPlayer`).
pub struct AudioFifoBridge {
    fifo_path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioFifoBridge {
    /// Create `fifo_path` (`0666` FIFO) and start forwarding PCM bytes to `connect_sink`.
    #[cfg(unix)]
    pub fn start_with_connector<W, F>(fifo_path: PathBuf, connect_sink: F) -> io::Result<Self>
    where
        W: Write + 'static,
        F: Fn() -> io::Result<W> + Send + 'static,
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

        if let Some(parent) = fifo_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::remove_file(&fifo_path);
        let cpath = CString::new(fifo_path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid audio FIFO path"))?;
        if unsafe { libc::mkfifo(cpath.as_ptr(), 0o666) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = fs::set_permissions(&fifo_path, fs::Permissions::from_mode(0o666));

        // Open O_RDWR | O_NONBLOCK | O_CLOEXEC so the reader never sees spurious EOF when a
        // writer closes between sounds, and poll(2) sleeps with 0% idle CPU.
        let raw_fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("rsl-audio-fifo".into())
            .spawn(move || {
                const IDLE_FLUSH: Duration = Duration::from_millis(600);
                const RETRY_BACKOFF: Duration = Duration::from_millis(500);
                let mut buf = vec![0u8; MAX_AUDIO_CHUNK_LEN.min(8192)];
                let mut sink: Option<W> = None;
                let mut last_data = Instant::now();
                let mut last_connect_fail: Option<Instant> = None;

                while !stop_c.load(Ordering::Acquire) {
                    let mut pfd = libc::pollfd {
                        fd: fd.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let timeout_ms = if sink.is_some() { 100 } else { 250 };
                    let prc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                    if prc < 0 {
                        if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if prc == 0 {
                        if last_data.elapsed() >= IDLE_FLUSH
                            && let Some(mut s) = sink.take()
                        {
                            let _ = write_audio_chunk(&mut s, &[]);
                        }
                        continue;
                    }
                    if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                        break;
                    }
                    if (pfd.revents & libc::POLLIN) != 0 {
                        let n = unsafe {
                            libc::read(
                                fd.as_raw_fd(),
                                buf.as_mut_ptr().cast::<libc::c_void>(),
                                buf.len(),
                            )
                        };
                        if n > 0 {
                            let bytes = &buf[..n as usize];
                            last_data = Instant::now();
                            let can_retry = last_connect_fail
                                .is_none_or(|t| t.elapsed() >= RETRY_BACKOFF);
                            if sink.is_none() && can_retry {
                                if let Ok(mut s) = connect_sink()
                                    && write_audio_header(&mut s, &AudioStreamHeader::default())
                                        .is_ok()
                                {
                                    sink = Some(s);
                                    last_connect_fail = None;
                                } else {
                                    last_connect_fail = Some(Instant::now());
                                }
                            }
                            if let Some(s) = sink.as_mut()
                                && write_audio_chunk(s, bytes).is_err()
                            {
                                sink = None;
                                last_connect_fail = Some(Instant::now());
                            }
                        }
                    }
                }
                if let Some(mut s) = sink.take() {
                    let _ = write_audio_chunk(&mut s, &[]);
                }
            })?;

        Ok(Self {
            fifo_path,
            stop,
            thread: Some(handle),
        })
    }

    /// Start forwarding `fifo_path` to RenkuOS host `AF_VSOCK (VMADDR_CID_HOST, 20002)`.
    #[cfg(target_os = "linux")]
    pub fn start(fifo_path: PathBuf) -> io::Result<Self> {
        Self::start_with_connector(fifo_path, || connect_host_vsock(DEFAULT_AUDIO_PORT))
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.fifo_path);
    }
}

impl Drop for AudioFifoBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

pub const DEFAULT_SSH_AGENT_GUEST_SOCK: &str = "/run/rsl-ssh-agent.sock";

/// Guest-side Unix socket listener (`/run/rsl-ssh-agent.sock`) that forwards SSH agent
/// connections over VirtIO-Vsock port `20004` to the RenkuOS host `SSH_AUTH_SOCK`.
pub struct SshAgentGuestBridge {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl SshAgentGuestBridge {
    pub fn start(socket_path: PathBuf, owner: Option<(u32, u32)>) -> io::Result<Self> {
        let listener = rsl_proto::bind_private_unix_listener(&socket_path)?;
        #[cfg(target_os = "linux")]
        if let Some((uid, gid)) = owner {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            if let Ok(cpath) = CString::new(socket_path.as_os_str().as_bytes()) {
                unsafe {
                    libc::chown(cpath.as_ptr(), uid, gid);
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = owner;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("rsl-ssh-agent".into())
            .spawn(move || {
                let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                while !stop_c.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            if active.load(Ordering::Acquire) >= 16 {
                                drop(client);
                                continue;
                            }
                            active.fetch_add(1, Ordering::AcqRel);
                            let act = Arc::clone(&active);
                            let _ = thread::Builder::new()
                                .name("rsl-ssh-w".into())
                                .spawn(move || {
                                    let _ = client.set_nonblocking(false);
                                    if let Ok(host_vsock) =
                                        connect_host_vsock(rsl_proto::interop::DEFAULT_SSH_AGENT_PORT)
                                        && let (Ok(mut c_r), Ok(mut h_w)) =
                                            (client.try_clone(), host_vsock.try_clone())
                                    {
                                        let mut h_r = host_vsock;
                                        let mut c_w = client;
                                        let t = thread::spawn(move || {
                                            let _ = io::copy(&mut c_r, &mut h_w);
                                            use std::os::fd::AsRawFd;
                                            unsafe {
                                                libc::shutdown(h_w.as_raw_fd(), libc::SHUT_WR);
                                            }
                                        });
                                        let _ = io::copy(&mut h_r, &mut c_w);
                                        let _ = c_w.shutdown(std::net::Shutdown::Write);
                                        let _ = t.join();
                                    }
                                    act.fetch_sub(1, Ordering::AcqRel);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            socket_path,
            stop,
            accept_thread: Some(handle),
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl Drop for SshAgentGuestBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_wav_prefix_pcm_and_raw_fallback() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&40u32.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&44_100u32.to_le_bytes()); // 44.1 kHz
        wav.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&[1, 2, 3, 4]);

        let (hdr, off) = parse_wav_prefix(&wav).unwrap();
        assert_eq!(hdr.sample_rate, 44_100);
        assert_eq!(hdr.channels, 2);
        assert_eq!(hdr.bits_per_sample, 16);
        assert_eq!(off, 44);

        assert!(parse_wav_prefix(&[0u8; 64]).is_none());

        // Malformed sample rate (0 Hz) must be rejected rather than forwarded to host.
        let mut bad_wav = wav.clone();
        bad_wav[24..28].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_wav_prefix(&bad_wav).is_none());
    }

    #[test]
    fn test_parse_notify_args_flags_and_body() {
        let args: Vec<String> = ["--app", "Chrome", "--urgency", "critical", "Done", "All", "good"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (app, sum, body, urg) = parse_notify_args(&args).unwrap();
        assert_eq!(app, "Chrome");
        assert_eq!(sum, "Done");
        assert_eq!(body, "All good");
        assert_eq!(urg, rsl_proto::interop::NOTIFY_URGENCY_CRITICAL);
        assert!(parse_notify_args(&[]).is_none());
    }

    #[test]
    fn test_audio_fifo_bridge_forwards_pcm_and_flushes() {
        use rsl_proto::interop::{read_audio_chunk, read_audio_header};
        use std::os::unix::net::{UnixListener, UnixStream};

        let dir = std::env::temp_dir().join(format!("rsl-audio-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("audio.pcm");
        let sock = dir.join("host-audio.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let sock_c = sock.clone();
        let mut bridge =
            AudioFifoBridge::start_with_connector(fifo.clone(), move || UnixStream::connect(&sock_c))
                .unwrap();

        let rx_thread = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let hdr = read_audio_header(&mut conn).unwrap();
            assert_eq!(hdr, AudioStreamHeader::default());
            let mut got = Vec::new();
            let mut chunk = Vec::new();
            while let Some(n) = read_audio_chunk(&mut conn, &mut chunk).unwrap() {
                got.extend_from_slice(&chunk[..n]);
            }
            got
        });

        let mut writer = fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        writer.write_all(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        drop(writer);

        let received = rx_thread.join().unwrap();
        assert_eq!(received, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        bridge.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_render_asound_conf_uses_null_when_audio_disabled() {
        let disabled = render_asound_conf(false, false, false, false);
        assert!(disabled.starts_with("# Auto-generated by rsl-agent"));
        assert!(disabled.contains("type null"));
        assert!(!disabled.contains("/run/rsl-audio.pcm"));

        let fifo = render_asound_conf(false, false, true, false);
        assert!(fifo.contains("/run/rsl-audio.pcm"));

        let hw_direct = render_asound_conf(true, false, true, false);
        assert!(hw_direct.contains("hw:0,0"));
        assert!(!hw_direct.contains("dmix"));

        let hw_pulse = render_asound_conf(true, true, true, true);
        assert!(hw_pulse.contains("type pulse"));
        assert!(!hw_pulse.contains("dmix"));
    }
}

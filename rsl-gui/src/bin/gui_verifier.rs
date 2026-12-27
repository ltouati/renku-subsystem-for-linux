// SPDX-License-Identifier: MIT
//! Headless E2E GUI & webcam protocol verifier binary used by `scripts/test_gui_qemu.py`
//! and `scripts/test_webcam_qemu.py` on RenkuOS.

use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use rsl_gui::audio::{AudioCaptureBridge, AudioSource};
use rsl_gui::video::{VideoCaptureBridge, VideoSource};
use rsl_proto::gui::{
    BTN_LEFT, GUI_PROTOCOL_VERSION, GuiGuestMsg, GuiHostMsg, read_gui_guest_msg, write_gui_host_msg,
};

const VIDEO_VERIFIER_WIDTH: u32 = 320;
const VIDEO_VERIFIER_HEIGHT: u32 = 240;
const VIDEO_VERIFIER_FPS: u32 = 30;
const VIDEO_VERIFIER_FRAME_BYTES: usize =
    (VIDEO_VERIFIER_WIDTH as usize) * (VIDEO_VERIFIER_HEIGHT as usize) * 2;
/// Deterministic YUYV macropixel pattern `[Y0, U, Y1, V]`.
const VIDEO_VERIFIER_YUYV_PATTERN: [u8; 4] = [0x5A, 0x80, 0xA5, 0x80];
/// Deterministic 48 kHz stereo S16LE PCM frame `[L_lo, L_hi, R_lo, R_hi]`.
const AUDIO_IN_VERIFIER_PCM_PATTERN: [u8; 4] = [0x34, 0x12, 0x78, 0x56];

enum LogMsg {
    Line(String),
    Flush(mpsc::SyncSender<()>),
}

#[derive(Clone)]
struct SharedLog {
    tx: mpsc::Sender<LogMsg>,
}

impl SharedLog {
    fn open(path: &str) -> Self {
        let (tx, rx) = mpsc::channel::<LogMsg>();
        let mut file = File::create(path).ok();
        let _ = thread::Builder::new()
            .name("gui-verifier-log".into())
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    match msg {
                        LogMsg::Line(line) => {
                            if let Some(ref mut f) = file {
                                let _ = writeln!(f, "{line}");
                                let _ = f.flush();
                            }
                        }
                        LogMsg::Flush(ack) => {
                            if let Some(ref mut f) = file {
                                let _ = f.flush();
                            }
                            let _ = ack.send(());
                        }
                    }
                }
            });
        Self { tx }
    }

    fn write_line(&self, line: &str) {
        let _ = self.tx.send(LogMsg::Line(line.to_owned()));
    }

    fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.send(LogMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

struct VerifierVideoSource {
    log: SharedLog,
    connects: usize,
    frames_sent: usize,
}

impl VerifierVideoSource {
    fn new(log: SharedLog) -> Box<Self> {
        Box::new(Self {
            log,
            connects: 0,
            frames_sent: 0,
        })
    }
}

impl VideoSource for VerifierVideoSource {
    fn start(&mut self) -> Option<(u32, u32, u32)> {
        self.connects += 1;
        let count = self.connects;
        self.log.write_line(&format!(
            "VIDEO_VERIFIER_START count={count} size={}x{}",
            VIDEO_VERIFIER_WIDTH, VIDEO_VERIFIER_HEIGHT
        ));
        Some((VIDEO_VERIFIER_WIDTH, VIDEO_VERIFIER_HEIGHT, VIDEO_VERIFIER_FPS))
    }

    fn read_frame(&mut self, out: &mut [u8], _timeout_ms: u32) -> (usize, u32, u32) {
        thread::sleep(Duration::from_millis(33));
        if out.len() < VIDEO_VERIFIER_FRAME_BYTES {
            return (0, VIDEO_VERIFIER_WIDTH, VIDEO_VERIFIER_HEIGHT);
        }
        let dst = &mut out[..VIDEO_VERIFIER_FRAME_BYTES];
        for chunk in dst.as_chunks_mut::<4>().0 {
            *chunk = VIDEO_VERIFIER_YUYV_PATTERN;
        }
        self.frames_sent += 1;
        let seq = self.frames_sent;
        if seq <= 3 || seq.is_multiple_of(10) {
            self.log
                .write_line(&format!("VIDEO_VERIFIER_FRAME seq={seq}"));
        }
        (
            VIDEO_VERIFIER_FRAME_BYTES,
            VIDEO_VERIFIER_WIDTH,
            VIDEO_VERIFIER_HEIGHT,
        )
    }

    fn stop(&mut self) {
        self.log.write_line(&format!(
            "VIDEO_VERIFIER_STOP connects={} frames={}",
            self.connects, self.frames_sent
        ));
    }
}

struct VerifierAudioSource {
    log: SharedLog,
    connects: AtomicU32,
    chunks_sent: AtomicU32,
}

impl VerifierAudioSource {
    fn new(log: SharedLog) -> Arc<Self> {
        Arc::new(Self {
            log,
            connects: AtomicU32::new(0),
            chunks_sent: AtomicU32::new(0),
        })
    }
}

impl AudioSource for VerifierAudioSource {
    fn start(&self, sample_rate: u32, channels: u16) -> bool {
        let count = self.connects.fetch_add(1, Ordering::AcqRel) + 1;
        self.log.write_line(&format!(
            "AUDIO_IN_VERIFIER_START count={count} rate={sample_rate} ch={channels}"
        ));
        true
    }

    fn read_pcm(&self, out: &mut [u8], _timeout_ms: u32) -> usize {
        thread::sleep(Duration::from_millis(10));
        let n = (out.len() / 4) * 4;
        if n == 0 {
            return 0;
        }
        for chunk in out[..n].as_chunks_mut::<4>().0 {
            *chunk = AUDIO_IN_VERIFIER_PCM_PATTERN;
        }
        let seq = self.chunks_sent.fetch_add(1, Ordering::AcqRel) + 1;
        if seq <= 3 || seq.is_multiple_of(20) {
            self.log
                .write_line(&format!("AUDIO_IN_VERIFIER_CHUNK seq={seq} bytes={n}"));
        }
        n
    }

    fn stop(&self) {
        let connects = self.connects.load(Ordering::Acquire);
        let chunks = self.chunks_sent.load(Ordering::Acquire);
        self.log.write_line(&format!(
            "AUDIO_IN_VERIFIER_STOP connects={connects} chunks={chunks}"
        ));
    }
}

fn main() {
    let mut unix_path: Option<PathBuf> = None;
    let mut video_unix: Option<PathBuf> = None;
    let mut audio_unix: Option<PathBuf> = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--unix" => unix_path = args.next().map(PathBuf::from),
            "--video-unix" => video_unix = args.next().map(PathBuf::from),
            "--audio-unix" => audio_unix = args.next().map(PathBuf::from),
            "--shm-area-file" | "--daemon-sock" | "--tray-addon" => {
                let _ = args.next();
            }
            "--deskbar" | "--no-clipboard" => {}
            _ => {}
        }
    }
    if unix_path.is_none() && video_unix.is_none() && audio_unix.is_none() {
        process::exit(2);
    }

    let log = SharedLog::open("/tmp/gui_verifier.log");

    let mut _audio_in_bridge = if let Some(apath) = audio_unix {
        let mut in_os = apath.into_os_string();
        in_os.push(".in");
        let in_sock = PathBuf::from(in_os);
        let src = VerifierAudioSource::new(log.clone());
        match AudioCaptureBridge::start(in_sock, src) {
            Ok(bridge) => {
                log.write_line("AUDIO_IN_VERIFIER_LISTENING");
                Some(bridge)
            }
            Err(_) => {
                log.write_line("ERR_AUDIO_IN_BIND");
                process::exit(5);
            }
        }
    } else {
        None
    };

    let mut _video_bridge = if let Some(vpath) = video_unix {
        let src = VerifierVideoSource::new(log.clone());
        match VideoCaptureBridge::start(vpath, src) {
            Ok(bridge) => {
                log.write_line("VIDEO_VERIFIER_LISTENING");
                Some(bridge)
            }
            Err(_) => {
                log.write_line("ERR_VIDEO_BIND");
                process::exit(4);
            }
        }
    } else {
        None
    };

    let Some(path) = unix_path else {
        // Video-only mode: keep serving until terminated by rsld / test harness.
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    };

    let _ = fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        process::exit(3);
    };
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    log.write_line("GUI_VERIFIER_LISTENING");

    let Ok((mut conn, _)) = listener.accept() else {
        process::exit(6);
    };

    match read_gui_guest_msg(&mut conn) {
        Ok(GuiGuestMsg::Hello { version }) if version == GUI_PROTOCOL_VERSION => {}
        _ => {
            log.write_line("ERR_BAD_HELLO");
            process::exit(7);
        }
    }

    if write_gui_host_msg(
        &mut conn,
        &GuiHostMsg::HelloAck {
            version: GUI_PROTOCOL_VERSION,
            ok: true,
            screen_width: 1280,
            screen_height: 720,
        },
    )
    .is_err()
    {
        process::exit(8);
    }
    log.write_line("GUI_VERIFIER_HELLO_OK");

    let mut wid = 0u32;
    let mut got_create = false;
    let mut got_frame = false;
    let mut got_destroy = false;

    while !got_destroy {
        let Ok(msg) = read_gui_guest_msg(&mut conn) else {
            break;
        };
        match msg {
            GuiGuestMsg::WindowCreate {
                window_id,
                width,
                height,
                title,
                ..
            } => {
                wid = window_id;
                if width == 320 && height == 200 && title == "RSL GUI E2E" {
                    got_create = true;
                    log.write_line("GUI_VERIFIER_CREATE_OK");
                }
            }
            GuiGuestMsg::WindowFrame {
                buf_width,
                buf_height,
                stride,
                pixels,
                ..
            } if !got_frame => {
                let o1 = (10usize * stride as usize) + 40;
                if buf_width == 320
                    && buf_height == 200
                    && o1 + 4 <= pixels.len()
                    && pixels[0..4] == [0xFF, 0xFF, 0xFF, 0xFF]
                    && pixels[o1..o1 + 4] == [0x00, 0xCC, 0xFF, 0xFF]
                {
                    got_frame = true;
                    log.write_line("GUI_VERIFIER_FRAME_PIXELS_OK");
                }
                let _ = write_gui_host_msg(
                    &mut conn,
                    &GuiHostMsg::PointerMotion {
                        window_id: wid,
                        x: 50.0,
                        y: 50.0,
                    },
                );
                let _ = write_gui_host_msg(
                    &mut conn,
                    &GuiHostMsg::PointerButton {
                        window_id: wid,
                        button: BTN_LEFT,
                        pressed: true,
                    },
                );
                let _ = write_gui_host_msg(
                    &mut conn,
                    &GuiHostMsg::KeyEvent {
                        window_id: wid,
                        keycode: 30,
                        pressed: true,
                        mods_depressed: 0,
                        mods_latched: 0,
                        mods_locked: 0,
                    },
                );
                let _ = write_gui_host_msg(&mut conn, &GuiHostMsg::WindowClose { window_id: wid });
            }
            GuiGuestMsg::WindowDestroy { window_id } if window_id == wid => {
                got_destroy = true;
                log.write_line("GUI_VERIFIER_DESTROY_OK");
            }
            _ => {}
        }
    }

    if got_create && got_frame && got_destroy {
        log.write_line("GUI_VERIFIER_ALL_OK");
    }
    if let Some(ref mut vb) = _video_bridge {
        vb.stop();
    }
    log.flush();
    let _ = fs::remove_file(&path);
    process::exit(if got_create && got_frame && got_destroy {
        0
    } else {
        9
    });
}

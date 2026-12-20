// SPDX-License-Identifier: MIT
//! Opt-in host screen capture source (`BScreen::GetBitmap()` -> YUYV) for streaming
//! the RenkuOS desktop (backed by `VenusHWInterface` / `VENUS_CMD_KMS_CAPTURE_FRAME`
//! on Mode-B displays) to Linux guest `/dev/video1` ("RSL Screen") over `AF_VSOCK:20006`.
//!
//! Strictly opt-in: only instantiated when `rsld` is launched with `--allow-screen-capture`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::video::VideoSource;

/// Maximum streamed screen dimensions (clamped to 1280x720 YUYV = 1.84 MiB/frame
/// so 2880x1800 Retina displays stream smoothly at 15 fps without saturating vsock).
pub const MAX_SCREEN_STREAM_W: u32 = 1280;
pub const MAX_SCREEN_STREAM_H: u32 = 720;
pub const DEFAULT_SCREEN_FPS: u32 = 15;

/// Compute even target `(dst_w, dst_h)` preserving aspect ratio within `(max_w, max_h)`.
pub fn compute_screen_stream_dims(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_w < 2 || max_h < 2 {
        return (0, 0);
    }
    let (mut dw, mut dh) = if src_w <= max_w && src_h <= max_h {
        (src_w, src_h)
    } else {
        let scale_w = u64::from(max_w) * u64::from(src_h);
        let scale_h = u64::from(max_h) * u64::from(src_w);
        if scale_w <= scale_h {
            let h = ((u64::from(src_h) * u64::from(max_w)) / u64::from(src_w)) as u32;
            (max_w, h.max(2))
        } else {
            let w = ((u64::from(src_w) * u64::from(max_h)) / u64::from(src_h)) as u32;
            (w.max(2), max_h)
        }
    };
    // YUYV requires even width (2 pixels per 4-byte macropixel).
    dw &= !1;
    dh &= !1;
    (dw.max(2), dh.max(2))
}

/// Convert a BGRA32 (B, G, R, A) host framebuffer of `(src_w, src_h)` with `src_stride`
/// into a packed YUYV422 frame of `(dst_w, dst_h)` using nearest-neighbor scaling.
/// Returns bytes written (`dst_w * dst_h * 2`), or `0` if buffers are invalid/too small.
pub fn bgra_to_yuyv_scaled(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
) -> usize {
    if src_w == 0 || src_h == 0 || dst_w < 2 || dst_h == 0 || !dst_w.is_multiple_of(2) {
        return 0;
    }
    let Some(min_src_row) = (src_w as usize).checked_mul(4) else {
        return 0;
    };
    if src_stride < min_src_row {
        return 0;
    }
    let Some(min_src_bytes) = src_stride.checked_mul(src_h as usize) else {
        return 0;
    };
    if src.len() < min_src_bytes {
        return 0;
    }
    let Some(out_bytes) = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|n| n.checked_mul(2))
    else {
        return 0;
    };
    if dst.len() < out_bytes {
        return 0;
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    let mut out_off = 0usize;
    for dy in 0..dh {
        let sy = (dy * sh) / dh;
        let row = &src[sy * src_stride..sy * src_stride + sw * 4];
        for dx in (0..dw).step_by(2) {
            let sx0 = (dx * sw) / dw;
            let sx1 = ((dx + 1) * sw) / dw;
            let p0 = sx0 * 4;
            let p1 = sx1 * 4;

            let (b0, g0, r0) = (row[p0] as i32, row[p0 + 1] as i32, row[p0 + 2] as i32);
            let (b1, g1, r1) = (row[p1] as i32, row[p1 + 1] as i32, row[p1 + 2] as i32);

            let y0 = (((66 * r0 + 129 * g0 + 25 * b0 + 128) >> 8) + 16).clamp(0, 255) as u8;
            let y1 = (((66 * r1 + 129 * g1 + 25 * b1 + 128) >> 8) + 16).clamp(0, 255) as u8;
            let r_avg = (r0 + r1) >> 1;
            let g_avg = (g0 + g1) >> 1;
            let b_avg = (b0 + b1) >> 1;
            let u = (((-38 * r_avg - 74 * g_avg + 112 * b_avg + 128) >> 8) + 128).clamp(0, 255)
                as u8;
            let v = (((112 * r_avg - 94 * g_avg - 18 * b_avg + 128) >> 8) + 128).clamp(0, 255)
                as u8;

            dst[out_off] = y0;
            dst[out_off + 1] = u;
            dst[out_off + 2] = y1;
            dst[out_off + 3] = v;
            out_off += 4;
        }
    }
    out_bytes
}

/// Callback fetching a host BGRA32 screen frame into `scratch`, returning
/// `Some((width, height, stride))` on success.
pub type ScreenGrabFn = Box<dyn Fn(&mut Vec<u8>) -> Option<(u32, u32, usize)> + Send + Sync>;

/// `VideoSource` streaming the host RenkuOS desktop at a bounded frame rate (`15 fps`).
pub struct HostScreenSource {
    grab: ScreenGrabFn,
    fps: u32,
    active: AtomicBool,
    scratch: std::sync::Mutex<(Vec<u8>, Option<Instant>)>,
}

impl HostScreenSource {
    pub fn new(grab: ScreenGrabFn, fps: u32) -> Self {
        Self {
            grab,
            fps: fps.clamp(1, 30),
            active: AtomicBool::new(false),
            scratch: std::sync::Mutex::new((Vec::new(), None)),
        }
    }
}

impl VideoSource for HostScreenSource {
    fn start(&self) -> Option<(u32, u32, u32)> {
        self.active.store(true, Ordering::Release);
        let mut guard = self.scratch.lock().ok()?;
        guard.1 = None;
        if let Some((sw, sh, _)) = (self.grab)(&mut guard.0) {
            let (dw, dh) = compute_screen_stream_dims(sw, sh, MAX_SCREEN_STREAM_W, MAX_SCREEN_STREAM_H);
            if dw > 0 && dh > 0 {
                return Some((dw, dh, self.fps));
            }
        }
        Some((0, 0, self.fps))
    }

    fn read_frame(&self, out: &mut [u8], timeout_ms: u32) -> (usize, u32, u32) {
        if !self.active.load(Ordering::Acquire) {
            return (0, 0, 0);
        }
        let interval = Duration::from_millis(1000 / u64::from(self.fps.max(1)));
        let mut guard = match self.scratch.lock() {
            Ok(g) => g,
            Err(_) => return (0, 0, 0),
        };
        if let Some(last) = guard.1 {
            let elapsed = last.elapsed();
            if elapsed < interval {
                let wait = (interval - elapsed).min(Duration::from_millis(u64::from(timeout_ms)));
                drop(guard);
                std::thread::sleep(wait);
                guard = match self.scratch.lock() {
                    Ok(g) => g,
                    Err(_) => return (0, 0, 0),
                };
            }
        }
        let Some((sw, sh, stride)) = (self.grab)(&mut guard.0) else {
            return (0, 0, 0);
        };
        let (dw, dh) = compute_screen_stream_dims(sw, sh, MAX_SCREEN_STREAM_W, MAX_SCREEN_STREAM_H);
        let n = bgra_to_yuyv_scaled(&guard.0, sw, sh, stride, out, dw, dh);
        guard.1 = Some(Instant::now());
        (n, dw, dh)
    }

    fn stop(&self) {
        self.active.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_screen_stream_dims_preserves_aspect_and_even_width() {
        // 2880x1800 (16:10 Retina) -> fits within 1280x720 as 1152x720
        assert_eq!(compute_screen_stream_dims(2880, 1800, 1280, 720), (1152, 720));
        // 1920x1080 -> 1280x720
        assert_eq!(compute_screen_stream_dims(1920, 1080, 1280, 720), (1280, 720));
        // Smaller than cap keeps native (even) dims
        assert_eq!(compute_screen_stream_dims(640, 480, 1280, 720), (640, 480));
        assert_eq!(compute_screen_stream_dims(0, 480, 1280, 720), (0, 0));
    }

    #[test]
    fn test_bgra_to_yuyv_scaled_converts_and_validates_bounds() {
        // 4x2 pure white BGRA32 (B=255, G=255, R=255, A=255) -> Y=235, U=128, V=128
        let src = vec![255u8; 4 * 2 * 4];
        let mut dst = vec![0u8; 2 * 2 * 2];
        let n = bgra_to_yuyv_scaled(&src, 4, 2, 16, &mut dst, 2, 2);
        assert_eq!(n, 8);
        assert_eq!(dst[0], 235);
        assert_eq!(dst[1], 128);
        assert_eq!(dst[2], 235);
        assert_eq!(dst[3], 128);

        // Odd dst_w or undersized dst rejected
        assert_eq!(bgra_to_yuyv_scaled(&src, 4, 2, 16, &mut dst, 3, 2), 0);
        let mut tiny = vec![0u8; 4];
        assert_eq!(bgra_to_yuyv_scaled(&src, 4, 2, 16, &mut tiny, 2, 2), 0);
    }

    #[test]
    fn test_host_screen_source_streams_yuyv_frames() {
        let src = HostScreenSource::new(
            Box::new(|buf| {
                buf.resize(4 * 2 * 4, 200);
                Some((4, 2, 16))
            }),
            30,
        );
        assert_eq!(src.start(), Some((4, 2, 30)));
        let mut out = vec![0u8; 64];
        let (n, w, h) = src.read_frame(&mut out, 50);
        assert_eq!((n, w, h), (16, 4, 2));
        src.stop();
        assert_eq!(src.read_frame(&mut out, 10), (0, 0, 0));
    }
}

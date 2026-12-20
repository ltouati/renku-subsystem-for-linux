// SPDX-License-Identifier: MIT
//! Wire protocol for RSL <-> RenkuOS `renku-venus` hardware video decode & encode bridge
//! over `AF_VSOCK` port `20005` (`<vsock_socket>_20005`).

use std::io::{self, ErrorKind, Read, Write};

/// Default `AF_VSOCK` port for hardware video decode/encode RPCs.
pub const DEFAULT_VIDEO_CODEC_VSOCK_PORT: u32 = 20_005;

/// Security bounds on guest-supplied video codec requests.
pub const MAX_CODEC_DIM: u32 = 4096;
pub const MAX_CODEC_EXTRADATA: usize = 65_536;
pub const MAX_CODEC_PACKET_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CODEC_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CODEC_MSG_BYTES: usize = MAX_CODEC_FRAME_BYTES + 128;
pub const MAX_CODEC_SESSIONS_PER_CLIENT: usize = 8;
pub const MAX_CODEC_DRIVER_NAME: usize = 40;

// Codec IDs matching `enum venus_video_codec` in `venus_protocol.h`.
pub const CODEC_H264: u32 = 1;
pub const CODEC_HEVC: u32 = 2;
pub const CODEC_VP9: u32 = 3;
pub const CODEC_AV1: u32 = 4;
pub const CODEC_MPEG2: u32 = 5;
pub const CODEC_VC1: u32 = 6;

// Pixel formats matching `enum venus_video_pixfmt` in `venus_protocol.h`.
pub const PIXFMT_NV12: u32 = 1;
pub const PIXFMT_BGRA32: u32 = 2;

// Decode flags matching `VENUS_VIDEO_DECODE_FLAG_*`.
pub const DECODE_FLAG_FLUSH: u32 = 1 << 0;
pub const DECODE_FLAG_RESET: u32 = 1 << 1;
pub const DECODE_FLAG_EXPORT_SCANOUT: u32 = 1 << 2;

// Decode status matching `enum venus_video_decode_status`.
pub const DECODE_STATUS_FRAME_READY: u32 = 0;
pub const DECODE_STATUS_NEED_MORE_DATA: u32 = 1;
pub const DECODE_STATUS_EOF: u32 = 2;

// Encode flags matching `VENUS_VIDEO_ENC_FLAG_*`.
pub const ENCODE_FLAG_FORCE_IDR: u32 = 1 << 0;
pub const ENCODE_FLAG_LOW_LATENCY: u32 = 1 << 1;

// Encode status matching `enum venus_video_encode_status`.
pub const ENCODE_STATUS_PACKET_READY: u32 = 0;
pub const ENCODE_STATUS_UNCHANGED: u32 = 1;
pub const ENCODE_STATUS_NEED_MORE_DATA: u32 = 2;

const TAG_QUERY_CAPS: u8 = 0x01;
const TAG_CAPS_RSP: u8 = 0x02;
const TAG_DECODE_CREATE: u8 = 0x10;
const TAG_DECODE_PACKET: u8 = 0x11;
const TAG_DECODE_DESTROY: u8 = 0x12;
const TAG_DECODED_FRAME: u8 = 0x13;
const TAG_ENCODE_CREATE: u8 = 0x20;
const TAG_ENCODE_FRAME: u8 = 0x21;
const TAG_ENCODE_DESTROY: u8 = 0x22;
const TAG_ENCODED_PACKET: u8 = 0x23;
const TAG_SESSION_CREATED: u8 = 0x30;
const TAG_OK: u8 = 0x31;
const TAG_ERROR: u8 = 0x3F;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoCodecCaps {
    pub hw_decode_backend: u32,
    pub decode_codec_mask: u32,
    pub decode_max_width: u32,
    pub decode_max_height: u32,
    pub decode_pixfmt_mask: u32,
    pub decode_flags: u32,
    pub decode_driver: String,
    pub hw_encode_backend: u32,
    pub encode_codec_mask: u32,
    pub encode_max_width: u32,
    pub encode_max_height: u32,
    pub encode_pixfmt_mask: u32,
    pub encode_flags: u32,
    pub encode_driver: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoCodecMsg {
    QueryCaps,
    CapsRsp(VideoCodecCaps),
    DecodeCreate {
        codec: u32,
        width: u32,
        height: u32,
        out_pixfmt: u32,
        extradata: Vec<u8>,
    },
    DecodePacket {
        session_id: u32,
        flags: u32,
        pts: i64,
        out_pixfmt: u32,
        data: Vec<u8>,
    },
    DecodeDestroy {
        session_id: u32,
    },
    DecodedFrame {
        status: u32,
        width: u32,
        height: u32,
        stride: u32,
        uv_offset: u32,
        uv_stride: u32,
        out_pixfmt: u32,
        scanout_token: u32,
        pts: i64,
        interlaced: u32,
        pixels: Vec<u8>,
    },
    EncodeCreate {
        codec: u32,
        src_width: u32,
        src_height: u32,
        enc_width: u32,
        enc_height: u32,
        in_pixfmt: u32,
        bitrate_kbps: u32,
        fps_num: u32,
        fps_den: u32,
        gop_size: u32,
        flags: u32,
    },
    EncodeFrame {
        session_id: u32,
        flags: u32,
        in_stride: u32,
        pts: i64,
        pixels: Vec<u8>,
    },
    EncodeDestroy {
        session_id: u32,
    },
    EncodedPacket {
        status: u32,
        flags: u32,
        pts: i64,
        src_width: u32,
        src_height: u32,
        packet: Vec<u8>,
    },
    SessionCreated {
        session_id: u32,
        hw_active: u32,
        negotiated_pixfmt: u32,
    },
    Ok,
    Error {
        code: i32,
        message: String,
    },
}

/// Format a `venus_video_codec` bitmask into a human-readable comma-separated list.
#[must_use]
pub fn format_codec_mask(mask: u32) -> String {
    let mut names = Vec::new();
    for (id, label) in [
        (CODEC_H264, "h264"),
        (CODEC_HEVC, "hevc"),
        (CODEC_VP9, "vp9"),
        (CODEC_AV1, "av1"),
        (CODEC_MPEG2, "mpeg2"),
        (CODEC_VC1, "vc1"),
    ] {
        if (mask & (1u32 << id)) != 0 {
            names.push(label);
        }
    }
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(",")
    }
}

/// Parse a codec name (`h264`, `hevc`, `vp9`, `av1`, `mpeg2`, `vc1`) to its protocol ID.
#[must_use]
pub fn parse_codec_name(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "h264" | "avc" => Some(CODEC_H264),
        "hevc" | "h265" => Some(CODEC_HEVC),
        "vp9" => Some(CODEC_VP9),
        "av1" => Some(CODEC_AV1),
        "mpeg2" => Some(CODEC_MPEG2),
        "vc1" => Some(CODEC_VC1),
        _ => None,
    }
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_i32(buf: &mut Vec<u8>, v: i32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_i64(buf: &mut Vec<u8>, v: i64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_bytes(buf: &mut Vec<u8>, data: &[u8]) -> io::Result<()> {
    let len = u32::try_from(data.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "byte slice too large"))?;
    push_u32(buf, len);
    buf.extend_from_slice(data);
    Ok(())
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "cursor overflow"))?;
        if end > self.buf.len() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "truncated video codec message",
            ));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_i32(&mut self) -> io::Result<i32> {
        let s = self.take(4)?;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_i64(&mut self) -> io::Result<i64> {
        let s = self.take(8)?;
        Ok(i64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    fn read_bytes(&mut self, max_len: usize) -> io::Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        if len > max_len {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("payload length {len} exceeds cap {max_len}"),
            ));
        }
        Ok(self.take(len)?.to_vec())
    }

    fn read_string(&mut self, max_len: usize) -> io::Result<String> {
        let b = self.read_bytes(max_len)?;
        String::from_utf8(b)
            .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid UTF-8 string"))
    }
}

pub fn encode_codec_msg(msg: &VideoCodecMsg) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(64);
    match msg {
        VideoCodecMsg::QueryCaps => out.push(TAG_QUERY_CAPS),
        VideoCodecMsg::CapsRsp(c) => {
            out.push(TAG_CAPS_RSP);
            push_u32(&mut out, c.hw_decode_backend);
            push_u32(&mut out, c.decode_codec_mask);
            push_u32(&mut out, c.decode_max_width);
            push_u32(&mut out, c.decode_max_height);
            push_u32(&mut out, c.decode_pixfmt_mask);
            push_u32(&mut out, c.decode_flags);
            push_bytes(&mut out, c.decode_driver.as_bytes())?;
            push_u32(&mut out, c.hw_encode_backend);
            push_u32(&mut out, c.encode_codec_mask);
            push_u32(&mut out, c.encode_max_width);
            push_u32(&mut out, c.encode_max_height);
            push_u32(&mut out, c.encode_pixfmt_mask);
            push_u32(&mut out, c.encode_flags);
            push_bytes(&mut out, c.encode_driver.as_bytes())?;
        }
        VideoCodecMsg::DecodeCreate {
            codec,
            width,
            height,
            out_pixfmt,
            extradata,
        } => {
            if extradata.len() > MAX_CODEC_EXTRADATA {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "extradata exceeds cap",
                ));
            }
            out.push(TAG_DECODE_CREATE);
            push_u32(&mut out, *codec);
            push_u32(&mut out, *width);
            push_u32(&mut out, *height);
            push_u32(&mut out, *out_pixfmt);
            push_bytes(&mut out, extradata)?;
        }
        VideoCodecMsg::DecodePacket {
            session_id,
            flags,
            pts,
            out_pixfmt,
            data,
        } => {
            if data.len() > MAX_CODEC_PACKET_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "bitstream packet exceeds cap",
                ));
            }
            out.push(TAG_DECODE_PACKET);
            push_u32(&mut out, *session_id);
            push_u32(&mut out, *flags);
            push_i64(&mut out, *pts);
            push_u32(&mut out, *out_pixfmt);
            push_bytes(&mut out, data)?;
        }
        VideoCodecMsg::DecodeDestroy { session_id } => {
            out.push(TAG_DECODE_DESTROY);
            push_u32(&mut out, *session_id);
        }
        VideoCodecMsg::DecodedFrame {
            status,
            width,
            height,
            stride,
            uv_offset,
            uv_stride,
            out_pixfmt,
            scanout_token,
            pts,
            interlaced,
            pixels,
        } => {
            if pixels.len() > MAX_CODEC_FRAME_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "decoded frame exceeds cap",
                ));
            }
            out.push(TAG_DECODED_FRAME);
            push_u32(&mut out, *status);
            push_u32(&mut out, *width);
            push_u32(&mut out, *height);
            push_u32(&mut out, *stride);
            push_u32(&mut out, *uv_offset);
            push_u32(&mut out, *uv_stride);
            push_u32(&mut out, *out_pixfmt);
            push_u32(&mut out, *scanout_token);
            push_i64(&mut out, *pts);
            push_u32(&mut out, *interlaced);
            push_bytes(&mut out, pixels)?;
        }
        VideoCodecMsg::EncodeCreate {
            codec,
            src_width,
            src_height,
            enc_width,
            enc_height,
            in_pixfmt,
            bitrate_kbps,
            fps_num,
            fps_den,
            gop_size,
            flags,
        } => {
            out.push(TAG_ENCODE_CREATE);
            push_u32(&mut out, *codec);
            push_u32(&mut out, *src_width);
            push_u32(&mut out, *src_height);
            push_u32(&mut out, *enc_width);
            push_u32(&mut out, *enc_height);
            push_u32(&mut out, *in_pixfmt);
            push_u32(&mut out, *bitrate_kbps);
            push_u32(&mut out, *fps_num);
            push_u32(&mut out, *fps_den);
            push_u32(&mut out, *gop_size);
            push_u32(&mut out, *flags);
        }
        VideoCodecMsg::EncodeFrame {
            session_id,
            flags,
            in_stride,
            pts,
            pixels,
        } => {
            if pixels.len() > MAX_CODEC_FRAME_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "encode input frame exceeds cap",
                ));
            }
            out.push(TAG_ENCODE_FRAME);
            push_u32(&mut out, *session_id);
            push_u32(&mut out, *flags);
            push_u32(&mut out, *in_stride);
            push_i64(&mut out, *pts);
            push_bytes(&mut out, pixels)?;
        }
        VideoCodecMsg::EncodeDestroy { session_id } => {
            out.push(TAG_ENCODE_DESTROY);
            push_u32(&mut out, *session_id);
        }
        VideoCodecMsg::EncodedPacket {
            status,
            flags,
            pts,
            src_width,
            src_height,
            packet,
        } => {
            if packet.len() > MAX_CODEC_PACKET_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "encoded packet exceeds cap",
                ));
            }
            out.push(TAG_ENCODED_PACKET);
            push_u32(&mut out, *status);
            push_u32(&mut out, *flags);
            push_i64(&mut out, *pts);
            push_u32(&mut out, *src_width);
            push_u32(&mut out, *src_height);
            push_bytes(&mut out, packet)?;
        }
        VideoCodecMsg::SessionCreated {
            session_id,
            hw_active,
            negotiated_pixfmt,
        } => {
            out.push(TAG_SESSION_CREATED);
            push_u32(&mut out, *session_id);
            push_u32(&mut out, *hw_active);
            push_u32(&mut out, *negotiated_pixfmt);
        }
        VideoCodecMsg::Ok => out.push(TAG_OK),
        VideoCodecMsg::Error { code, message } => {
            out.push(TAG_ERROR);
            push_i32(&mut out, *code);
            let clamped = &message.as_bytes()[..message.len().min(256)];
            push_bytes(&mut out, clamped)?;
        }
    }
    Ok(out)
}

pub fn decode_codec_msg(buf: &[u8]) -> io::Result<VideoCodecMsg> {
    let mut cur = Cursor::new(buf);
    let tag = cur.read_u8()?;
    match tag {
        TAG_QUERY_CAPS => Ok(VideoCodecMsg::QueryCaps),
        TAG_CAPS_RSP => Ok(VideoCodecMsg::CapsRsp(VideoCodecCaps {
            hw_decode_backend: cur.read_u32()?,
            decode_codec_mask: cur.read_u32()?,
            decode_max_width: cur.read_u32()?,
            decode_max_height: cur.read_u32()?,
            decode_pixfmt_mask: cur.read_u32()?,
            decode_flags: cur.read_u32()?,
            decode_driver: cur.read_string(MAX_CODEC_DRIVER_NAME)?,
            hw_encode_backend: cur.read_u32()?,
            encode_codec_mask: cur.read_u32()?,
            encode_max_width: cur.read_u32()?,
            encode_max_height: cur.read_u32()?,
            encode_pixfmt_mask: cur.read_u32()?,
            encode_flags: cur.read_u32()?,
            encode_driver: cur.read_string(MAX_CODEC_DRIVER_NAME)?,
        })),
        TAG_DECODE_CREATE => {
            let codec = cur.read_u32()?;
            let width = cur.read_u32()?;
            let height = cur.read_u32()?;
            let out_pixfmt = cur.read_u32()?;
            if width == 0 || height == 0 || width > MAX_CODEC_DIM || height > MAX_CODEC_DIM {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid decode dimensions",
                ));
            }
            let extradata = cur.read_bytes(MAX_CODEC_EXTRADATA)?;
            Ok(VideoCodecMsg::DecodeCreate {
                codec,
                width,
                height,
                out_pixfmt,
                extradata,
            })
        }
        TAG_DECODE_PACKET => Ok(VideoCodecMsg::DecodePacket {
            session_id: cur.read_u32()?,
            flags: cur.read_u32()?,
            pts: cur.read_i64()?,
            out_pixfmt: cur.read_u32()?,
            data: cur.read_bytes(MAX_CODEC_PACKET_BYTES)?,
        }),
        TAG_DECODE_DESTROY => Ok(VideoCodecMsg::DecodeDestroy {
            session_id: cur.read_u32()?,
        }),
        TAG_DECODED_FRAME => Ok(VideoCodecMsg::DecodedFrame {
            status: cur.read_u32()?,
            width: cur.read_u32()?,
            height: cur.read_u32()?,
            stride: cur.read_u32()?,
            uv_offset: cur.read_u32()?,
            uv_stride: cur.read_u32()?,
            out_pixfmt: cur.read_u32()?,
            scanout_token: cur.read_u32()?,
            pts: cur.read_i64()?,
            interlaced: cur.read_u32()?,
            pixels: cur.read_bytes(MAX_CODEC_FRAME_BYTES)?,
        }),
        TAG_ENCODE_CREATE => {
            let codec = cur.read_u32()?;
            let src_width = cur.read_u32()?;
            let src_height = cur.read_u32()?;
            let enc_width = cur.read_u32()?;
            let enc_height = cur.read_u32()?;
            let in_pixfmt = cur.read_u32()?;
            let bitrate_kbps = cur.read_u32()?;
            let fps_num = cur.read_u32()?;
            let fps_den = cur.read_u32()?;
            let gop_size = cur.read_u32()?;
            let flags = cur.read_u32()?;
            if src_width == 0
                || src_height == 0
                || src_width > MAX_CODEC_DIM
                || src_height > MAX_CODEC_DIM
                || enc_width > MAX_CODEC_DIM
                || enc_height > MAX_CODEC_DIM
            {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid encode dimensions",
                ));
            }
            Ok(VideoCodecMsg::EncodeCreate {
                codec,
                src_width,
                src_height,
                enc_width,
                enc_height,
                in_pixfmt,
                bitrate_kbps,
                fps_num,
                fps_den,
                gop_size,
                flags,
            })
        }
        TAG_ENCODE_FRAME => Ok(VideoCodecMsg::EncodeFrame {
            session_id: cur.read_u32()?,
            flags: cur.read_u32()?,
            in_stride: cur.read_u32()?,
            pts: cur.read_i64()?,
            pixels: cur.read_bytes(MAX_CODEC_FRAME_BYTES)?,
        }),
        TAG_ENCODE_DESTROY => Ok(VideoCodecMsg::EncodeDestroy {
            session_id: cur.read_u32()?,
        }),
        TAG_ENCODED_PACKET => Ok(VideoCodecMsg::EncodedPacket {
            status: cur.read_u32()?,
            flags: cur.read_u32()?,
            pts: cur.read_i64()?,
            src_width: cur.read_u32()?,
            src_height: cur.read_u32()?,
            packet: cur.read_bytes(MAX_CODEC_PACKET_BYTES)?,
        }),
        TAG_SESSION_CREATED => Ok(VideoCodecMsg::SessionCreated {
            session_id: cur.read_u32()?,
            hw_active: cur.read_u32()?,
            negotiated_pixfmt: cur.read_u32()?,
        }),
        TAG_OK => Ok(VideoCodecMsg::Ok),
        TAG_ERROR => Ok(VideoCodecMsg::Error {
            code: cur.read_i32()?,
            message: cur.read_string(256)?,
        }),
        other => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unknown video codec tag 0x{other:02x}"),
        )),
    }
}

pub fn write_codec_msg<W: Write>(w: &mut W, msg: &VideoCodecMsg) -> io::Result<()> {
    let payload = encode_codec_msg(msg)?;
    if payload.len() > MAX_CODEC_MSG_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "video codec message exceeds maximum length",
        ));
    }
    let len = payload.len() as u32;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&payload)?;
    w.flush()
}

pub fn read_codec_msg<R: Read>(r: &mut R) -> io::Result<Option<VideoCodecMsg>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CODEC_MSG_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid video codec frame length {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    decode_codec_msg(&payload).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_video_codec_msg_roundtrip_all_variants() {
        let msgs = vec![
            VideoCodecMsg::QueryCaps,
            VideoCodecMsg::CapsRsp(VideoCodecCaps {
                hw_decode_backend: 1,
                decode_codec_mask: (1 << CODEC_H264) | (1 << CODEC_VP9),
                decode_max_width: 4096,
                decode_max_height: 2160,
                decode_pixfmt_mask: (1 << PIXFMT_NV12) | (1 << PIXFMT_BGRA32),
                decode_flags: 1,
                decode_driver: "Intel i965".into(),
                hw_encode_backend: 1,
                encode_codec_mask: 1 << CODEC_H264,
                encode_max_width: 1920,
                encode_max_height: 1080,
                encode_pixfmt_mask: 1 << PIXFMT_NV12,
                encode_flags: 1,
                encode_driver: "Intel i965".into(),
            }),
            VideoCodecMsg::DecodeCreate {
                codec: CODEC_H264,
                width: 1920,
                height: 1080,
                out_pixfmt: PIXFMT_NV12,
                extradata: vec![0, 0, 0, 1, 0x67],
            },
            VideoCodecMsg::DecodePacket {
                session_id: 7,
                flags: DECODE_FLAG_FLUSH,
                pts: 123_456,
                out_pixfmt: PIXFMT_NV12,
                data: vec![0xAA; 64],
            },
            VideoCodecMsg::DecodedFrame {
                status: DECODE_STATUS_FRAME_READY,
                width: 320,
                height: 240,
                stride: 320,
                uv_offset: 320 * 240,
                uv_stride: 320,
                out_pixfmt: PIXFMT_NV12,
                scanout_token: 0,
                pts: 123_456,
                interlaced: 0,
                pixels: vec![0x10; 64],
            },
            VideoCodecMsg::EncodeCreate {
                codec: CODEC_H264,
                src_width: 1280,
                src_height: 720,
                enc_width: 1280,
                enc_height: 720,
                in_pixfmt: PIXFMT_NV12,
                bitrate_kbps: 2500,
                fps_num: 30,
                fps_den: 1,
                gop_size: 60,
                flags: ENCODE_FLAG_LOW_LATENCY,
            },
            VideoCodecMsg::EncodeFrame {
                session_id: 3,
                flags: ENCODE_FLAG_FORCE_IDR,
                in_stride: 1280,
                pts: 42,
                pixels: vec![0x55; 32],
            },
            VideoCodecMsg::EncodedPacket {
                status: ENCODE_STATUS_PACKET_READY,
                flags: 1,
                pts: 42,
                src_width: 1280,
                src_height: 720,
                packet: vec![0, 0, 0, 1, 0x65],
            },
            VideoCodecMsg::SessionCreated {
                session_id: 9,
                hw_active: 1,
                negotiated_pixfmt: PIXFMT_NV12,
            },
            VideoCodecMsg::DecodeDestroy { session_id: 7 },
            VideoCodecMsg::EncodeDestroy { session_id: 3 },
            VideoCodecMsg::Ok,
            VideoCodecMsg::Error {
                code: -22,
                message: "invalid argument".into(),
            },
        ];

        for msg in msgs {
            let mut wire = Vec::new();
            write_codec_msg(&mut wire, &msg).unwrap();
            let mut slice = wire.as_slice();
            let decoded = read_codec_msg(&mut slice).unwrap().unwrap();
            assert_eq!(decoded, msg);
            assert!(slice.is_empty());
        }
    }

    #[test]
    fn test_video_codec_rejects_oversized_dimensions_and_frames() {
        let mut bad = vec![TAG_DECODE_CREATE];
        push_u32(&mut bad, CODEC_H264);
        push_u32(&mut bad, MAX_CODEC_DIM + 1);
        push_u32(&mut bad, 720);
        push_u32(&mut bad, PIXFMT_NV12);
        push_u32(&mut bad, 0);
        assert!(decode_codec_msg(&bad).is_err());

        let mut bad_len = ((MAX_CODEC_MSG_BYTES + 1) as u32).to_le_bytes().to_vec();
        let mut slice = bad_len.as_slice();
        assert!(read_codec_msg(&mut slice).is_err());
        bad_len.clear();
        assert_eq!(format_codec_mask((1 << CODEC_H264) | (1 << CODEC_AV1)), "h264,av1");
        assert_eq!(parse_codec_name("h265"), Some(CODEC_HEVC));
    }
}

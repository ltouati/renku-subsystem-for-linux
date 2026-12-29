// SPDX-License-Identifier: MIT
//! Host-side hardware video decode & encode bridge listening on `<vsock_socket>_20005`
//! and forwarding guest VA-API/codec requests into `renku-venus` (`libvenus_transport.so`)
//! over zero-copy BAR4 SHM blobs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rsl_proto::video_codec::{
    DECODE_FLAG_EXPORT_SCANOUT, DECODE_STATUS_FRAME_READY, MAX_CODEC_DIM, MAX_CODEC_EXTRADATA,
    MAX_CODEC_FRAME_BYTES, MAX_CODEC_PACKET_BYTES, MAX_CODEC_SESSIONS_PER_CLIENT, PIXFMT_BGRA32,
    PIXFMT_NV12, VideoCodecCaps, VideoCodecMsg, read_codec_msg, write_codec_msg,
};

const MAX_CODEC_CLIENTS: usize = 8;
/// High-bit namespace distinguishing host-minted zero-readback video scanout tokens
/// from `virtio-gpu` 3D resource IDs in `GuiGuestMsg::WindowFrameDmabuf`.
pub const VIDEO_SCANOUT_TOKEN_FLAG: u32 = 0x8000_0000;
const MAX_SCANOUT_TOKENS: usize = 256;

/// Host-side metadata for a zero-readback decoded video frame minted by `VideoCodecBridge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostScanoutEntry {
    pub venus_scanout_token: u32,
    pub width: u32,
    pub height: u32,
    pub out_pixfmt: u32,
    pub session_id: u32,
}

#[derive(Default)]
struct ScanoutRegistryInner {
    next_seq: u32,
    entries: HashMap<u32, HostScanoutEntry>,
    order: VecDeque<u32>,
}

/// Thread-safe registry mapping opaque guest-visible tokens (`VIDEO_SCANOUT_TOKEN_FLAG | seq`)
/// to host `renku-venus` KMS scanout tokens. Shared between `VideoCodecBridge` and `GuiSession`
/// so decoded video frames can be presented zero-readback while preventing guest token forgery.
#[derive(Default)]
pub struct VideoScanoutRegistry {
    inner: Mutex<ScanoutRegistryInner>,
}

impl VideoScanoutRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mint(
        &self,
        session_id: u32,
        venus_scanout_token: u32,
        width: u32,
        height: u32,
        out_pixfmt: u32,
    ) -> u32 {
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        guard.next_seq = guard.next_seq.wrapping_add(1) & 0x7FFF_FFFF;
        if guard.next_seq == 0 {
            guard.next_seq = 1;
        }
        let guest_token = VIDEO_SCANOUT_TOKEN_FLAG | guard.next_seq;
        while guard.entries.len() >= MAX_SCANOUT_TOKENS {
            if let Some(old) = guard.order.pop_front() {
                guard.entries.remove(&old);
            } else {
                break;
            }
        }
        guard.entries.insert(
            guest_token,
            HostScanoutEntry {
                venus_scanout_token,
                width,
                height,
                out_pixfmt,
                session_id,
            },
        );
        guard.order.push_back(guest_token);
        guest_token
    }

    #[must_use]
    pub fn lookup(&self, guest_token: u32) -> Option<HostScanoutEntry> {
        if (guest_token & VIDEO_SCANOUT_TOKEN_FLAG) == 0 {
            return None;
        }
        let guard = self.inner.lock().ok()?;
        guard.entries.get(&guest_token).copied()
    }

    pub fn remove_session(&self, session_id: u32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.entries.retain(|_, v| v.session_id != session_id);
            let live = &guard.entries;
            let mut new_order = VecDeque::with_capacity(live.len());
            for tok in guard.order.iter().copied() {
                if live.contains_key(&tok) {
                    new_order.push_back(tok);
                }
            }
            guard.order = new_order;
        }
    }
}
/// Disconnect stalled/idle video codec clients after 12 consecutive 5s read timeouts (60s)
/// so they cannot permanently starve `MAX_CODEC_CLIENTS` slots.
const MAX_IDLE_READ_TIMEOUTS: u32 = 12;
const VENUS_CTRL_RUNTIME_SOCKET: &str = "/var/run/venus/renku-venus.sock";
const VENUS_CTRL_FALLBACK_SOCKET: &str = "/tmp/renku-venus.sock";
/// Matches `VENUS_CAPSET_ID_VENUS` in `venus_protocol.h` (`VIRGL_RENDERER_CAPSET_VENUS = 4`).
const VENUS_CAPSET_ID_VENUS: u32 = 4;
const VENUS_BLOB_MEM_HOST3D: u32 = 2;
const VENUS_BLOB_FLAG_MAPPABLE: u32 = 1 << 0;

// ---------------------------------------------------------------------------
// Exact `renku-venus` C ABI structs (`include/graphics/venus/venus_protocol.h`)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct VenusBlob {
    resource_id: u32,
    shm_offset: u64,
    size: u64,
    host_ptr: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusRspVideoQueryCaps {
    hw_backend: u32,
    codec_mask: u32,
    max_width: u32,
    max_height: u32,
    pixfmt_mask: u32,
    flags: u32,
    driver_name: [u8; 40],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusCmdVideoSessionCreate {
    codec: u32,
    width: u32,
    height: u32,
    out_pixfmt: u32,
    extradata_shm_offset: u64,
    extradata_size: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusRspVideoSessionCreate {
    session_id: u32,
    hw_active: u32,
    out_pixfmt: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusCmdVideoDecode {
    session_id: u32,
    flags: u32,
    bitstream_shm_offset: u64,
    bitstream_size: u32,
    out_pixfmt: u32,
    pts: i64,
    out_shm_offset: u64,
    out_shm_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusRspVideoDecode {
    decode_status: u32,
    width: u32,
    height: u32,
    stride: u32,
    uv_offset: u32,
    uv_stride: u32,
    out_pixfmt: u32,
    scanout_token: u32,
    pts: i64,
    frame_bytes: u32,
    interlaced: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusRspVideoEncQueryCaps {
    hw_backend: u32,
    codec_mask: u32,
    max_width: u32,
    max_height: u32,
    in_pixfmt_mask: u32,
    flags: u32,
    driver_name: [u8; 40],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusCmdVideoEncSessionCreate {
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
    kms_output_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusRspVideoEncSessionCreate {
    session_id: u32,
    hw_active: u32,
    codec: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusCmdVideoEncEncode {
    session_id: u32,
    flags: u32,
    in_shm_offset: u64,
    in_stride: u32,
    in_shm_size: u32,
    pts: i64,
    last_kms_frame_seq: u64,
    out_shm_offset: u64,
    out_shm_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VenusRspVideoEncEncode {
    encode_status: u32,
    packet_bytes: u32,
    flags: u32,
    reserved: u32,
    pts: i64,
    kms_frame_seq: u64,
    encode_time_ns: u64,
    src_width: u32,
    src_height: u32,
}

const _: () = {
    assert!(std::mem::size_of::<VenusRspVideoQueryCaps>() == 64);
    assert!(std::mem::size_of::<VenusCmdVideoSessionCreate>() == 32);
    assert!(std::mem::size_of::<VenusRspVideoSessionCreate>() == 16);
    assert!(std::mem::size_of::<VenusCmdVideoDecode>() == 48);
    assert!(std::mem::size_of::<VenusRspVideoDecode>() == 48);
    assert!(std::mem::size_of::<VenusRspVideoEncQueryCaps>() == 64);
    assert!(std::mem::size_of::<VenusCmdVideoEncSessionCreate>() == 48);
    assert!(std::mem::size_of::<VenusRspVideoEncSessionCreate>() == 16);
    assert!(std::mem::size_of::<VenusCmdVideoEncEncode>() == 56);
    assert!(std::mem::size_of::<VenusRspVideoEncEncode>() == 48);
};

// ---------------------------------------------------------------------------
// Backend trait (DIP) + Mockable request/response types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DecodeCreateParams {
    pub codec: u32,
    pub width: u32,
    pub height: u32,
    pub out_pixfmt: u32,
    pub extradata: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct EncodeCreateParams {
    pub codec: u32,
    pub src_width: u32,
    pub src_height: u32,
    pub enc_width: u32,
    pub enc_height: u32,
    pub in_pixfmt: u32,
    pub bitrate_kbps: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub gop_size: u32,
    pub flags: u32,
}

pub trait VideoCodecBackend: Send {
    fn query_caps(&mut self) -> Result<VideoCodecCaps, i32>;
    fn decode_create(&mut self, params: &DecodeCreateParams) -> Result<(u32, u32, u32), i32>;
    fn decode_packet(
        &mut self,
        session_id: u32,
        flags: u32,
        pts: i64,
        out_pixfmt: u32,
        data: &[u8],
    ) -> Result<VideoCodecMsg, i32>;
    fn decode_destroy(&mut self, session_id: u32) -> Result<(), i32>;
    fn encode_create(&mut self, params: &EncodeCreateParams) -> Result<(u32, u32, u32), i32>;
    fn encode_frame(
        &mut self,
        session_id: u32,
        flags: u32,
        in_stride: u32,
        pts: i64,
        pixels: &[u8],
    ) -> Result<VideoCodecMsg, i32>;
    fn encode_destroy(&mut self, session_id: u32) -> Result<(), i32>;
}

pub type CodecBackendFactory = Arc<dyn Fn() -> Result<Box<dyn VideoCodecBackend>, String> + Send + Sync>;

// ---------------------------------------------------------------------------
// Runtime `dlopen("libvenus_transport.so")` backend
// ---------------------------------------------------------------------------

type FnVenusConnect =
    unsafe extern "C" fn(*const c_char, *const c_char, *mut *mut c_void) -> c_int;
type FnVenusDisconnect = unsafe extern "C" fn(*mut c_void);
type FnVenusCtxCreate =
    unsafe extern "C" fn(*mut c_void, u32, *const c_char, *mut u32) -> c_int;
type FnVenusCtxDestroy = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type FnVenusBlobCreate =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, u64, u64, *mut VenusBlob) -> c_int;
type FnVenusBlobDestroy = unsafe extern "C" fn(*mut c_void, u32, *mut VenusBlob) -> c_int;
type FnVenusVideoQueryCaps =
    unsafe extern "C" fn(*mut c_void, *mut VenusRspVideoQueryCaps) -> c_int;
type FnVenusVideoSessionCreate = unsafe extern "C" fn(
    *mut c_void,
    *const VenusCmdVideoSessionCreate,
    *mut VenusRspVideoSessionCreate,
) -> c_int;
type FnVenusVideoDecode = unsafe extern "C" fn(
    *mut c_void,
    *const VenusCmdVideoDecode,
    *mut VenusRspVideoDecode,
) -> c_int;
type FnVenusVideoSessionDestroy = unsafe extern "C" fn(*mut c_void, u32) -> c_int;
type FnVenusVideoEncQueryCaps =
    unsafe extern "C" fn(*mut c_void, *mut VenusRspVideoEncQueryCaps) -> c_int;
type FnVenusVideoEncSessionCreate = unsafe extern "C" fn(
    *mut c_void,
    *const VenusCmdVideoEncSessionCreate,
    *mut VenusRspVideoEncSessionCreate,
) -> c_int;
type FnVenusVideoEncEncode = unsafe extern "C" fn(
    *mut c_void,
    *const VenusCmdVideoEncEncode,
    *mut VenusRspVideoEncEncode,
) -> c_int;
type FnVenusVideoEncSessionDestroy = unsafe extern "C" fn(*mut c_void, u32) -> c_int;

struct VenusApi {
    dl: *mut c_void,
    connect: FnVenusConnect,
    disconnect: FnVenusDisconnect,
    ctx_create: FnVenusCtxCreate,
    ctx_destroy: FnVenusCtxDestroy,
    blob_create: FnVenusBlobCreate,
    blob_destroy: FnVenusBlobDestroy,
    video_query_caps: FnVenusVideoQueryCaps,
    video_session_create: FnVenusVideoSessionCreate,
    video_decode: FnVenusVideoDecode,
    video_session_destroy: FnVenusVideoSessionDestroy,
    video_enc_query_caps: Option<FnVenusVideoEncQueryCaps>,
    video_enc_session_create: Option<FnVenusVideoEncSessionCreate>,
    video_enc_encode: Option<FnVenusVideoEncEncode>,
    video_enc_session_destroy: Option<FnVenusVideoEncSessionDestroy>,
}

impl VenusApi {
    fn try_load() -> Result<Self, String> {
        let candidates = [
            "libvenus_transport.so",
            "/boot/system/lib/libvenus_transport.so",
            "/boot/system/non-packaged/lib/libvenus_transport.so",
        ];
        let mut dl = ptr::null_mut();
        for path in candidates {
            if let Ok(c) = CString::new(path) {
                let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
                if !h.is_null() {
                    dl = h;
                    break;
                }
            }
        }
        if dl.is_null() {
            return Err("libvenus_transport.so not found".into());
        }

        unsafe fn load<T>(dl: *mut c_void, name: &CStr) -> Result<T, String> {
            let p = unsafe { libc::dlsym(dl, name.as_ptr()) };
            if p.is_null() {
                return Err(format!("missing symbol '{}'", name.to_string_lossy()));
            }
            Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
        }

        let res = unsafe {
            (|| -> Result<Self, String> {
                Ok(Self {
                    dl,
                    connect: load(dl, c"venus_client_connect")?,
                    disconnect: load(dl, c"venus_client_disconnect")?,
                    ctx_create: load(dl, c"venus_client_ctx_create")?,
                    ctx_destroy: load(dl, c"venus_client_ctx_destroy")?,
                    blob_create: load(dl, c"venus_client_blob_create")?,
                    blob_destroy: load(dl, c"venus_client_blob_destroy")?,
                    video_query_caps: load(dl, c"venus_client_video_query_caps")?,
                    video_session_create: load(dl, c"venus_client_video_session_create")?,
                    video_decode: load(dl, c"venus_client_video_decode")?,
                    video_session_destroy: load(dl, c"venus_client_video_session_destroy")?,
                    video_enc_query_caps: load(dl, c"venus_client_video_enc_query_caps").ok(),
                    video_enc_session_create: load(dl, c"venus_client_video_enc_session_create")
                        .ok(),
                    video_enc_encode: load(dl, c"venus_client_video_enc_encode").ok(),
                    video_enc_session_destroy: load(dl, c"venus_client_video_enc_session_destroy")
                        .ok(),
                })
            })()
        };
        if res.is_err() {
            unsafe { libc::dlclose(dl) };
        }
        res
    }
}

impl Drop for VenusApi {
    fn drop(&mut self) {
        if !self.dl.is_null() {
            unsafe { libc::dlclose(self.dl) };
            self.dl = ptr::null_mut();
        }
    }
}

pub struct VenusVideoCodecBackend {
    api: VenusApi,
    client: *mut c_void,
    ctx_id: u32,
    in_blob: Option<VenusBlob>,
    out_blob: Option<VenusBlob>,
    next_blob_id: u64,
    decode_dims: HashMap<u32, (u32, u32)>,
}

// SAFETY: Owned exclusively by a single client worker thread.
unsafe impl Send for VenusVideoCodecBackend {}

impl VenusVideoCodecBackend {
    pub fn connect_default() -> Result<Box<dyn VideoCodecBackend>, String> {
        let api = VenusApi::try_load()?;
        let mut sock_candidates: Vec<String> = Vec::new();
        if let Ok(env_sock) = std::env::var("RENKU_VENUS_SOCKET")
            && !env_sock.is_empty()
        {
            sock_candidates.push(env_sock);
        }
        for s in [VENUS_CTRL_RUNTIME_SOCKET, VENUS_CTRL_FALLBACK_SOCKET] {
            if !sock_candidates.iter().any(|c| c == s) {
                sock_candidates.push(s.to_string());
            }
        }

        let mut client: *mut c_void = ptr::null_mut();
        let mut last_rc: c_int = -2;
        for sock in &sock_candidates {
            let Ok(csock) = CString::new(sock.as_str()) else {
                continue;
            };
            let mut c: *mut c_void = ptr::null_mut();
            let rc = unsafe { (api.connect)(csock.as_ptr(), c"rsl-video-codec".as_ptr(), &mut c) };
            if rc == 0 && !c.is_null() {
                client = c;
                last_rc = 0;
                break;
            }
            last_rc = rc;
        }
        if last_rc != 0 || client.is_null() {
            return Err(format!("venus_client_connect failed ({last_rc})"));
        }
        let mut ctx_id = 0u32;
        let rc = unsafe {
            (api.ctx_create)(
                client,
                VENUS_CAPSET_ID_VENUS,
                c"rsl-video-codec".as_ptr(),
                &mut ctx_id,
            )
        };
        if rc != 0 {
            unsafe { (api.disconnect)(client) };
            return Err(format!("venus_client_ctx_create failed ({rc})"));
        }
        Ok(Box::new(Self {
            api,
            client,
            ctx_id,
            in_blob: None,
            out_blob: None,
            next_blob_id: 1,
            decode_dims: HashMap::new(),
        }))
    }

    fn ensure_blob(
        api: &VenusApi,
        client: *mut c_void,
        ctx_id: u32,
        slot: &mut Option<VenusBlob>,
        next_blob_id: &mut u64,
        needed: usize,
    ) -> Result<VenusBlob, i32> {
        let alloc_size = needed.clamp(64 * 1024, MAX_CODEC_FRAME_BYTES);
        if let Some(b) = *slot
            && (b.size as usize) >= alloc_size
            && !b.host_ptr.is_null()
        {
            return Ok(b);
        }
        if let Some(mut old) = slot.take() {
            unsafe { (api.blob_destroy)(client, ctx_id, &mut old) };
        }
        let mut blob = VenusBlob {
            resource_id: 0,
            shm_offset: 0,
            size: 0,
            host_ptr: ptr::null_mut(),
        };
        let id = *next_blob_id;
        *next_blob_id = next_blob_id.wrapping_add(1).max(1);
        let rc = unsafe {
            (api.blob_create)(
                client,
                ctx_id,
                VENUS_BLOB_MEM_HOST3D,
                VENUS_BLOB_FLAG_MAPPABLE,
                id,
                alloc_size as u64,
                &mut blob,
            )
        };
        if rc != 0 || blob.host_ptr.is_null() || (blob.size as usize) < alloc_size {
            if blob.resource_id != 0 {
                unsafe { (api.blob_destroy)(client, ctx_id, &mut blob) };
            }
            return Err(if rc != 0 { rc } else { -12 });
        }
        *slot = Some(blob);
        Ok(blob)
    }
}

impl Drop for VenusVideoCodecBackend {
    fn drop(&mut self) {
        if let Some(mut b) = self.in_blob.take() {
            unsafe { (self.api.blob_destroy)(self.client, self.ctx_id, &mut b) };
        }
        if let Some(mut b) = self.out_blob.take() {
            unsafe { (self.api.blob_destroy)(self.client, self.ctx_id, &mut b) };
        }
        if !self.client.is_null() {
            if self.ctx_id != 0 {
                unsafe { (self.api.ctx_destroy)(self.client, self.ctx_id) };
            }
            unsafe { (self.api.disconnect)(self.client) };
            self.client = ptr::null_mut();
        }
    }
}

fn c_buf_to_string(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().to_string()
}

fn validate_decoded_frame(rsp: &VenusRspVideoDecode, out_blob_size: usize) -> bool {
    if rsp.width == 0 || rsp.width > MAX_CODEC_DIM || rsp.height == 0 || rsp.height > MAX_CODEC_DIM {
        return false;
    }
    if (rsp.frame_bytes as usize) > out_blob_size || (rsp.frame_bytes as usize) > MAX_CODEC_FRAME_BYTES {
        return false;
    }
    if rsp.stride == 0 {
        return false;
    }
    match rsp.out_pixfmt {
        PIXFMT_BGRA32 => {
            let Some(min_stride) = (rsp.width as u64).checked_mul(4) else {
                return false;
            };
            let Some(total) = (rsp.stride as u64).checked_mul(rsp.height as u64) else {
                return false;
            };
            (rsp.stride as u64) >= min_stride && total <= (out_blob_size as u64)
        }
        PIXFMT_NV12 => {
            if rsp.uv_stride == 0 {
                return false;
            }
            let Some(y_bytes) = (rsp.stride as u64).checked_mul(rsp.height as u64) else {
                return false;
            };
            if y_bytes > (out_blob_size as u64) {
                return false;
            }
            let uv_h = (rsp.height as u64).div_ceil(2);
            let Some(uv_bytes) = (rsp.uv_stride as u64).checked_mul(uv_h) else {
                return false;
            };
            let Some(end) = (rsp.uv_offset as u64).checked_add(uv_bytes) else {
                return false;
            };
            (rsp.stride as u64) >= (rsp.width as u64)
                && (rsp.uv_offset as u64) >= y_bytes
                && end <= (out_blob_size as u64)
        }
        _ => false,
    }
}

impl VideoCodecBackend for VenusVideoCodecBackend {
    fn query_caps(&mut self) -> Result<VideoCodecCaps, i32> {
        let mut dec: VenusRspVideoQueryCaps = unsafe { std::mem::zeroed() };
        let rc = unsafe { (self.api.video_query_caps)(self.client, &mut dec) };
        if rc != 0 {
            return Err(rc);
        }
        let mut enc: VenusRspVideoEncQueryCaps = unsafe { std::mem::zeroed() };
        let enc_ok = self
            .api
            .video_enc_query_caps
            .is_some_and(|f| unsafe { f(self.client, &mut enc) } == 0);
        Ok(VideoCodecCaps {
            hw_decode_backend: dec.hw_backend,
            decode_codec_mask: dec.codec_mask,
            decode_max_width: dec.max_width,
            decode_max_height: dec.max_height,
            decode_pixfmt_mask: dec.pixfmt_mask,
            decode_flags: dec.flags,
            decode_driver: c_buf_to_string(&dec.driver_name),
            hw_encode_backend: if enc_ok { enc.hw_backend } else { 0 },
            encode_codec_mask: if enc_ok { enc.codec_mask } else { 0 },
            encode_max_width: if enc_ok { enc.max_width } else { 0 },
            encode_max_height: if enc_ok { enc.max_height } else { 0 },
            encode_pixfmt_mask: if enc_ok { enc.in_pixfmt_mask } else { 0 },
            encode_flags: if enc_ok { enc.flags } else { 0 },
            encode_driver: if enc_ok {
                c_buf_to_string(&enc.driver_name)
            } else {
                String::new()
            },
        })
    }

    fn decode_create(&mut self, params: &DecodeCreateParams) -> Result<(u32, u32, u32), i32> {
        if params.codec == 0
            || !matches!(params.out_pixfmt, PIXFMT_NV12 | PIXFMT_BGRA32)
            || params.extradata.len() > MAX_CODEC_EXTRADATA
            || params.width == 0
            || params.height == 0
            || params.width > MAX_CODEC_DIM
            || params.height > MAX_CODEC_DIM
        {
            return Err(-22);
        }
        let extradata_shm_offset = if !params.extradata.is_empty() {
            let blob = Self::ensure_blob(
                &self.api,
                self.client,
                self.ctx_id,
                &mut self.in_blob,
                &mut self.next_blob_id,
                params.extradata.len(),
            )?;
            unsafe {
                ptr::copy_nonoverlapping(
                    params.extradata.as_ptr(),
                    blob.host_ptr as *mut u8,
                    params.extradata.len(),
                );
            }
            blob.shm_offset
        } else {
            0
        };
        let cmd = VenusCmdVideoSessionCreate {
            codec: params.codec,
            width: params.width,
            height: params.height,
            out_pixfmt: params.out_pixfmt,
            extradata_shm_offset,
            extradata_size: params.extradata.len() as u32,
            flags: 0,
        };
        let mut rsp: VenusRspVideoSessionCreate = unsafe { std::mem::zeroed() };
        let rc = unsafe { (self.api.video_session_create)(self.client, &cmd, &mut rsp) };
        if rc != 0 {
            return Err(rc);
        }
        self.decode_dims
            .insert(rsp.session_id, (params.width, params.height));
        Ok((rsp.session_id, rsp.hw_active, rsp.out_pixfmt))
    }

    fn decode_packet(
        &mut self,
        session_id: u32,
        flags: u32,
        pts: i64,
        out_pixfmt: u32,
        data: &[u8],
    ) -> Result<VideoCodecMsg, i32> {
        if data.len() > MAX_CODEC_PACKET_BYTES {
            return Err(-22);
        }
        let bitstream_shm_offset = if !data.is_empty() {
            let blob = Self::ensure_blob(
                &self.api,
                self.client,
                self.ctx_id,
                &mut self.in_blob,
                &mut self.next_blob_id,
                data.len(),
            )?;
            unsafe {
                ptr::copy_nonoverlapping(data.as_ptr(), blob.host_ptr as *mut u8, data.len());
            }
            blob.shm_offset
        } else {
            0
        };
        let (w, h) = self
            .decode_dims
            .get(&session_id)
            .copied()
            .unwrap_or((1920, 1080));
        let bpp_num: usize = if out_pixfmt == PIXFMT_NV12 { 2 } else { 4 };
        let out_needed = (w as usize)
            .saturating_mul(h as usize)
            .saturating_mul(bpp_num)
            .clamp(4 * 1024 * 1024, MAX_CODEC_FRAME_BYTES);
        let out_blob = Self::ensure_blob(
            &self.api,
            self.client,
            self.ctx_id,
            &mut self.out_blob,
            &mut self.next_blob_id,
            out_needed,
        )?;
        // Only allow known decode flags (FLUSH, RESET, EXPORT_SCANOUT).
        // `VideoCodecBridge` strips `DECODE_FLAG_EXPORT_SCANOUT` unless a `VideoScanoutRegistry`
        // is active, and translates any returned raw host token into an opaque guest token.
        let safe_flags = flags
            & (rsl_proto::video_codec::DECODE_FLAG_FLUSH
                | rsl_proto::video_codec::DECODE_FLAG_RESET
                | DECODE_FLAG_EXPORT_SCANOUT);
        let cmd = VenusCmdVideoDecode {
            session_id,
            flags: safe_flags,
            bitstream_shm_offset,
            bitstream_size: data.len() as u32,
            out_pixfmt,
            pts,
            out_shm_offset: out_blob.shm_offset,
            out_shm_size: out_blob.size,
        };
        let mut rsp: VenusRspVideoDecode = unsafe { std::mem::zeroed() };
        let rc = unsafe { (self.api.video_decode)(self.client, &cmd, &mut rsp) };
        if rc != 0 {
            return Err(rc);
        }
        let zero_copy_exported = (safe_flags & DECODE_FLAG_EXPORT_SCANOUT) != 0
            && rsp.decode_status == DECODE_STATUS_FRAME_READY
            && rsp.scanout_token != 0;
        let pixels = if zero_copy_exported {
            // Zero-readback: frame remains in host GPU VRAM referenced by `rsp.scanout_token`.
            Vec::new()
        } else if rsp.decode_status == DECODE_STATUS_FRAME_READY {
            if !validate_decoded_frame(&rsp, out_blob.size as usize) {
                return Err(-71);
            }
            let n = rsp.frame_bytes as usize;
            let mut buf = vec![0u8; n];
            unsafe {
                ptr::copy_nonoverlapping(out_blob.host_ptr as *const u8, buf.as_mut_ptr(), n);
            }
            buf
        } else {
            Vec::new()
        };
        Ok(VideoCodecMsg::DecodedFrame {
            status: rsp.decode_status,
            width: rsp.width,
            height: rsp.height,
            stride: rsp.stride,
            uv_offset: rsp.uv_offset,
            uv_stride: rsp.uv_stride,
            out_pixfmt: rsp.out_pixfmt,
            scanout_token: rsp.scanout_token,
            pts: rsp.pts,
            interlaced: rsp.interlaced,
            pixels,
        })
    }

    fn decode_destroy(&mut self, session_id: u32) -> Result<(), i32> {
        self.decode_dims.remove(&session_id);
        let rc = unsafe { (self.api.video_session_destroy)(self.client, session_id) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }

    fn encode_create(&mut self, params: &EncodeCreateParams) -> Result<(u32, u32, u32), i32> {
        let Some(f) = self.api.video_enc_session_create else {
            return Err(-38);
        };
        if params.codec == 0
            || !matches!(params.in_pixfmt, PIXFMT_NV12 | PIXFMT_BGRA32)
            || params.src_width == 0
            || params.src_height == 0
            || params.src_width > MAX_CODEC_DIM
            || params.src_height > MAX_CODEC_DIM
            || params.enc_width == 0
            || params.enc_height == 0
            || params.enc_width > MAX_CODEC_DIM
            || params.enc_height > MAX_CODEC_DIM
        {
            return Err(-22);
        }
        // Disallow SOURCE_KMS from untrusted guest codec RPC (KMS capture requires explicit consent).
        let safe_flags = params.flags & !(1u32 << 3);
        let cmd = VenusCmdVideoEncSessionCreate {
            codec: params.codec,
            src_width: params.src_width,
            src_height: params.src_height,
            enc_width: params.enc_width,
            enc_height: params.enc_height,
            in_pixfmt: params.in_pixfmt,
            bitrate_kbps: params.bitrate_kbps,
            fps_num: params.fps_num,
            fps_den: params.fps_den,
            gop_size: params.gop_size,
            flags: safe_flags,
            kms_output_id: 0,
        };
        let mut rsp: VenusRspVideoEncSessionCreate = unsafe { std::mem::zeroed() };
        let rc = unsafe { f(self.client, &cmd, &mut rsp) };
        if rc != 0 {
            return Err(rc);
        }
        Ok((rsp.session_id, rsp.hw_active, params.in_pixfmt))
    }

    fn encode_frame(
        &mut self,
        session_id: u32,
        flags: u32,
        in_stride: u32,
        pts: i64,
        pixels: &[u8],
    ) -> Result<VideoCodecMsg, i32> {
        let Some(f) = self.api.video_enc_encode else {
            return Err(-38);
        };
        if pixels.is_empty() || pixels.len() > MAX_CODEC_FRAME_BYTES {
            return Err(-22);
        }
        let in_blob = Self::ensure_blob(
            &self.api,
            self.client,
            self.ctx_id,
            &mut self.in_blob,
            &mut self.next_blob_id,
            pixels.len(),
        )?;
        unsafe {
            ptr::copy_nonoverlapping(pixels.as_ptr(), in_blob.host_ptr as *mut u8, pixels.len());
        }
        let out_blob = Self::ensure_blob(
            &self.api,
            self.client,
            self.ctx_id,
            &mut self.out_blob,
            &mut self.next_blob_id,
            MAX_CODEC_PACKET_BYTES,
        )?;
        let safe_flags = flags & !(1u32 << 3);
        let cmd = VenusCmdVideoEncEncode {
            session_id,
            flags: safe_flags,
            in_shm_offset: in_blob.shm_offset,
            in_stride,
            in_shm_size: pixels.len() as u32,
            pts,
            last_kms_frame_seq: 0,
            out_shm_offset: out_blob.shm_offset,
            out_shm_size: out_blob.size,
        };
        let mut rsp: VenusRspVideoEncEncode = unsafe { std::mem::zeroed() };
        let rc = unsafe { f(self.client, &cmd, &mut rsp) };
        if rc != 0 {
            return Err(rc);
        }
        let n = (rsp.packet_bytes as usize)
            .min(out_blob.size as usize)
            .min(MAX_CODEC_PACKET_BYTES);
        let mut packet = vec![0u8; n];
        if n > 0 {
            unsafe {
                ptr::copy_nonoverlapping(out_blob.host_ptr as *const u8, packet.as_mut_ptr(), n);
            }
        }
        Ok(VideoCodecMsg::EncodedPacket {
            status: rsp.encode_status,
            flags: rsp.flags,
            pts: rsp.pts,
            src_width: rsp.src_width,
            src_height: rsp.src_height,
            packet,
        })
    }

    fn encode_destroy(&mut self, session_id: u32) -> Result<(), i32> {
        let Some(f) = self.api.video_enc_session_destroy else {
            return Err(-38);
        };
        let rc = unsafe { f(self.client, session_id) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }
}

// ---------------------------------------------------------------------------
// Unix socket server (`<vsock_socket>_20005`)
// ---------------------------------------------------------------------------

pub struct VideoCodecBridge {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl VideoCodecBridge {
    pub fn start(socket_path: PathBuf, factory: CodecBackendFactory) -> io::Result<Self> {
        Self::start_with_scanouts(socket_path, factory, None)
    }

    pub fn start_with_scanouts(
        socket_path: PathBuf,
        factory: CodecBackendFactory,
        scanouts: Option<Arc<VideoScanoutRegistry>>,
    ) -> io::Result<Self> {
        let listener = rsl_proto::bind_private_unix_listener(&socket_path)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let active_clients = Arc::new(AtomicUsize::new(0));
        let handle = thread::Builder::new()
            .name("rsl-gui-vcodec".into())
            .spawn(move || {
                while !stop_c.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if stop_c.load(Ordering::Acquire) {
                                drop(stream);
                                break;
                            }
                            let prev = active_clients.fetch_add(1, Ordering::AcqRel);
                            if prev >= MAX_CODEC_CLIENTS {
                                active_clients.fetch_sub(1, Ordering::AcqRel);
                                let mut s = stream;
                                let _ = write_codec_msg(
                                    &mut s,
                                    &VideoCodecMsg::Error {
                                        code: -16,
                                        message: "too many video codec clients".into(),
                                    },
                                );
                                continue;
                            }
                            let fac = Arc::clone(&factory);
                            let stop_w = Arc::clone(&stop_c);
                            let count = Arc::clone(&active_clients);
                            let sc = scanouts.clone();
                            if thread::Builder::new()
                                .name("rsl-vcodec-cli".into())
                                .spawn(move || {
                                    Self::handle_client(stream, &*fac, &stop_w, sc.as_deref());
                                    count.fetch_sub(1, Ordering::AcqRel);
                                })
                                .is_err()
                            {
                                active_clients.fetch_sub(1, Ordering::AcqRel);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            socket_path,
            stop,
            thread: Some(handle),
        })
    }

    fn handle_client(
        mut stream: UnixStream,
        factory: &(dyn Fn() -> Result<Box<dyn VideoCodecBackend>, String> + Send + Sync),
        stop: &AtomicBool,
        scanouts: Option<&VideoScanoutRegistry>,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut backend = match factory() {
            Ok(b) => b,
            Err(e) => {
                let _ = write_codec_msg(
                    &mut stream,
                    &VideoCodecMsg::Error {
                        code: -19,
                        message: e,
                    },
                );
                return;
            }
        };

        let mut dec_sessions: HashSet<u32> = HashSet::new();
        let mut enc_sessions: HashSet<u32> = HashSet::new();
        let mut idle_timeouts: u32 = 0;

        while !stop.load(Ordering::Acquire) {
            let msg = match read_codec_msg(&mut stream) {
                Ok(Some(m)) => {
                    idle_timeouts = 0;
                    m
                }
                Ok(None) => break,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    idle_timeouts = idle_timeouts.saturating_add(1);
                    if idle_timeouts >= MAX_IDLE_READ_TIMEOUTS {
                        break;
                    }
                    continue;
                }
                Err(_) => break,
            };

            let reply = match msg {
                VideoCodecMsg::QueryCaps => match backend.query_caps() {
                    Ok(mut caps) => {
                        if scanouts.is_some() && caps.hw_decode_backend != 0 {
                            caps.decode_flags |= DECODE_FLAG_EXPORT_SCANOUT;
                        }
                        VideoCodecMsg::CapsRsp(caps)
                    }
                    Err(code) => VideoCodecMsg::Error {
                        code,
                        message: format!("query_caps failed ({code})"),
                    },
                },
                VideoCodecMsg::DecodeCreate {
                    codec,
                    width,
                    height,
                    out_pixfmt,
                    extradata,
                } => {
                    if dec_sessions.len() + enc_sessions.len() >= MAX_CODEC_SESSIONS_PER_CLIENT {
                        VideoCodecMsg::Error {
                            code: -28,
                            message: "session limit reached".into(),
                        }
                    } else {
                        let params = DecodeCreateParams {
                            codec,
                            width,
                            height,
                            out_pixfmt,
                            extradata,
                        };
                        match backend.decode_create(&params) {
                            Ok((session_id, hw_active, negotiated_pixfmt)) => {
                                dec_sessions.insert(session_id);
                                VideoCodecMsg::SessionCreated {
                                    session_id,
                                    hw_active,
                                    negotiated_pixfmt,
                                }
                            }
                            Err(code) => VideoCodecMsg::Error {
                                code,
                                message: format!("decode_create failed ({code})"),
                            },
                        }
                    }
                }
                VideoCodecMsg::DecodePacket {
                    session_id,
                    flags,
                    pts,
                    out_pixfmt,
                    data,
                } => {
                    if !dec_sessions.contains(&session_id) {
                        VideoCodecMsg::Error {
                            code: -2,
                            message: "unknown decode session".into(),
                        }
                    } else {
                        let effective_flags = if scanouts.is_some() {
                            flags
                        } else {
                            flags & !DECODE_FLAG_EXPORT_SCANOUT
                        };
                        match backend.decode_packet(
                            session_id,
                            effective_flags,
                            pts,
                            out_pixfmt,
                            &data,
                        ) {
                            Ok(VideoCodecMsg::DecodedFrame {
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
                            }) => {
                                let guest_token = match (scanouts, scanout_token) {
                                    (Some(reg), raw_tok) if raw_tok != 0 => {
                                        reg.mint(session_id, raw_tok, width, height, out_pixfmt)
                                    }
                                    _ => 0,
                                };
                                VideoCodecMsg::DecodedFrame {
                                    status,
                                    width,
                                    height,
                                    stride,
                                    uv_offset,
                                    uv_stride,
                                    out_pixfmt,
                                    scanout_token: guest_token,
                                    pts,
                                    interlaced,
                                    pixels,
                                }
                            }
                            Ok(rsp) => rsp,
                            Err(code) => VideoCodecMsg::Error {
                                code,
                                message: format!("decode_packet failed ({code})"),
                            },
                        }
                    }
                }
                VideoCodecMsg::DecodeDestroy { session_id } => {
                    if dec_sessions.remove(&session_id) {
                        if let Some(reg) = scanouts {
                            reg.remove_session(session_id);
                        }
                        match backend.decode_destroy(session_id) {
                            Ok(()) => VideoCodecMsg::Ok,
                            Err(code) => VideoCodecMsg::Error {
                                code,
                                message: format!("decode_destroy failed ({code})"),
                            },
                        }
                    } else {
                        VideoCodecMsg::Error {
                            code: -2,
                            message: "unknown decode session".into(),
                        }
                    }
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
                    if dec_sessions.len() + enc_sessions.len() >= MAX_CODEC_SESSIONS_PER_CLIENT {
                        VideoCodecMsg::Error {
                            code: -28,
                            message: "session limit reached".into(),
                        }
                    } else {
                        let params = EncodeCreateParams {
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
                        };
                        match backend.encode_create(&params) {
                            Ok((session_id, hw_active, negotiated_pixfmt)) => {
                                enc_sessions.insert(session_id);
                                VideoCodecMsg::SessionCreated {
                                    session_id,
                                    hw_active,
                                    negotiated_pixfmt,
                                }
                            }
                            Err(code) => VideoCodecMsg::Error {
                                code,
                                message: format!("encode_create failed ({code})"),
                            },
                        }
                    }
                }
                VideoCodecMsg::EncodeFrame {
                    session_id,
                    flags,
                    in_stride,
                    pts,
                    pixels,
                } => {
                    if !enc_sessions.contains(&session_id) {
                        VideoCodecMsg::Error {
                            code: -2,
                            message: "unknown encode session".into(),
                        }
                    } else {
                        match backend.encode_frame(session_id, flags, in_stride, pts, &pixels) {
                            Ok(rsp) => rsp,
                            Err(code) => VideoCodecMsg::Error {
                                code,
                                message: format!("encode_frame failed ({code})"),
                            },
                        }
                    }
                }
                VideoCodecMsg::EncodeDestroy { session_id } => {
                    if enc_sessions.remove(&session_id) {
                        match backend.encode_destroy(session_id) {
                            Ok(()) => VideoCodecMsg::Ok,
                            Err(code) => VideoCodecMsg::Error {
                                code,
                                message: format!("encode_destroy failed ({code})"),
                            },
                        }
                    } else {
                        VideoCodecMsg::Error {
                            code: -2,
                            message: "unknown encode session".into(),
                        }
                    }
                }
                _ => VideoCodecMsg::Error {
                    code: -22,
                    message: "unexpected client message".into(),
                },
            };

            if write_codec_msg(&mut stream, &reply).is_err() {
                break;
            }
        }

        // Reclaim any sessions leaked by an abrupt guest disconnect.
        for sid in dec_sessions {
            if let Some(reg) = scanouts {
                reg.remove_session(sid);
            }
            let _ = backend.decode_destroy(sid);
        }
        for sid in enc_sessions {
            let _ = backend.encode_destroy(sid);
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for VideoCodecBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsl_proto::video_codec::{
        CODEC_H264, ENCODE_STATUS_PACKET_READY, PIXFMT_NV12,
    };
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockCodecState {
        next_id: u32,
        destroyed: Vec<u32>,
    }

    struct MockCodecBackend {
        shared: Arc<Mutex<MockCodecState>>,
    }

    impl VideoCodecBackend for MockCodecBackend {
        fn query_caps(&mut self) -> Result<VideoCodecCaps, i32> {
            Ok(VideoCodecCaps {
                hw_decode_backend: 1,
                decode_codec_mask: 1 << CODEC_H264,
                decode_max_width: 4096,
                decode_max_height: 2160,
                decode_pixfmt_mask: 1 << PIXFMT_NV12,
                decode_flags: 1,
                decode_driver: "MockVenusVA".into(),
                hw_encode_backend: 1,
                encode_codec_mask: 1 << CODEC_H264,
                encode_max_width: 1920,
                encode_max_height: 1080,
                encode_pixfmt_mask: 1 << PIXFMT_NV12,
                encode_flags: 1,
                encode_driver: "MockVenusVA".into(),
            })
        }

        fn decode_create(&mut self, params: &DecodeCreateParams) -> Result<(u32, u32, u32), i32> {
            let mut g = self.shared.lock().unwrap();
            g.next_id += 1;
            Ok((g.next_id, 1, params.out_pixfmt))
        }

        fn decode_packet(
            &mut self,
            _session_id: u32,
            _flags: u32,
            pts: i64,
            out_pixfmt: u32,
            data: &[u8],
        ) -> Result<VideoCodecMsg, i32> {
            Ok(VideoCodecMsg::DecodedFrame {
                status: DECODE_STATUS_FRAME_READY,
                width: 16,
                height: 16,
                stride: 16,
                uv_offset: 256,
                uv_stride: 16,
                out_pixfmt,
                scanout_token: 0,
                pts,
                interlaced: 0,
                pixels: vec![data.first().copied().unwrap_or(0); 384],
            })
        }

        fn decode_destroy(&mut self, session_id: u32) -> Result<(), i32> {
            self.shared.lock().unwrap().destroyed.push(session_id);
            Ok(())
        }

        fn encode_create(&mut self, params: &EncodeCreateParams) -> Result<(u32, u32, u32), i32> {
            let mut g = self.shared.lock().unwrap();
            g.next_id += 1;
            Ok((g.next_id, 1, params.in_pixfmt))
        }

        fn encode_frame(
            &mut self,
            _session_id: u32,
            _flags: u32,
            _in_stride: u32,
            pts: i64,
            pixels: &[u8],
        ) -> Result<VideoCodecMsg, i32> {
            Ok(VideoCodecMsg::EncodedPacket {
                status: ENCODE_STATUS_PACKET_READY,
                flags: 1,
                pts,
                src_width: 16,
                src_height: 16,
                packet: vec![0, 0, 0, 1, pixels.first().copied().unwrap_or(0)],
            })
        }

        fn encode_destroy(&mut self, session_id: u32) -> Result<(), i32> {
            self.shared.lock().unwrap().destroyed.push(session_id);
            Ok(())
        }
    }

    #[test]
    fn test_video_codec_bridge_roundtrip_and_session_cap_cleanup() {
        let dir = std::env::temp_dir().join(format!("rsl-vcodec-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("vsock_20005");

        let shared = Arc::new(Mutex::new(MockCodecState::default()));
        let shared_c = Arc::clone(&shared);
        let factory: CodecBackendFactory = Arc::new(move || {
            Ok(Box::new(MockCodecBackend {
                shared: Arc::clone(&shared_c),
            }))
        });

        let mut bridge = VideoCodecBridge::start(sock.clone(), factory).unwrap();
        let mut client = UnixStream::connect(&sock).unwrap();

        // 1. Query caps
        write_codec_msg(&mut client, &VideoCodecMsg::QueryCaps).unwrap();
        match read_codec_msg(&mut client).unwrap().unwrap() {
            VideoCodecMsg::CapsRsp(caps) => {
                assert_eq!(caps.hw_decode_backend, 1);
                assert_eq!(caps.decode_driver, "MockVenusVA");
            }
            other => panic!("unexpected caps reply: {other:?}"),
        }

        // 2. Decode create + packet
        write_codec_msg(
            &mut client,
            &VideoCodecMsg::DecodeCreate {
                codec: CODEC_H264,
                width: 16,
                height: 16,
                out_pixfmt: PIXFMT_NV12,
                extradata: vec![],
            },
        )
        .unwrap();
        let sid = match read_codec_msg(&mut client).unwrap().unwrap() {
            VideoCodecMsg::SessionCreated { session_id, .. } => session_id,
            other => panic!("unexpected create reply: {other:?}"),
        };
        write_codec_msg(
            &mut client,
            &VideoCodecMsg::DecodePacket {
                session_id: sid,
                flags: 0,
                pts: 77,
                out_pixfmt: PIXFMT_NV12,
                data: vec![0xAB; 8],
            },
        )
        .unwrap();
        match read_codec_msg(&mut client).unwrap().unwrap() {
            VideoCodecMsg::DecodedFrame { pts, pixels, .. } => {
                assert_eq!(pts, 77);
                assert_eq!(pixels.len(), 384);
                assert_eq!(pixels[0], 0xAB);
            }
            other => panic!("unexpected decode reply: {other:?}"),
        }

        // 3. Enforce MAX_CODEC_SESSIONS_PER_CLIENT
        for _ in 1..MAX_CODEC_SESSIONS_PER_CLIENT {
            write_codec_msg(
                &mut client,
                &VideoCodecMsg::EncodeCreate {
                    codec: CODEC_H264,
                    src_width: 16,
                    src_height: 16,
                    enc_width: 16,
                    enc_height: 16,
                    in_pixfmt: PIXFMT_NV12,
                    bitrate_kbps: 1000,
                    fps_num: 30,
                    fps_den: 1,
                    gop_size: 30,
                    flags: 0,
                },
            )
            .unwrap();
            assert!(matches!(
                read_codec_msg(&mut client).unwrap().unwrap(),
                VideoCodecMsg::SessionCreated { .. }
            ));
        }
        write_codec_msg(
            &mut client,
            &VideoCodecMsg::DecodeCreate {
                codec: CODEC_H264,
                width: 16,
                height: 16,
                out_pixfmt: PIXFMT_NV12,
                extradata: vec![],
            },
        )
        .unwrap();
        assert!(matches!(
            read_codec_msg(&mut client).unwrap().unwrap(),
            VideoCodecMsg::Error { code: -28, .. }
        ));

        // 4. Disconnect abruptly and verify all leaked sessions are cleaned up.
        drop(client);
        std::thread::sleep(Duration::from_millis(80));
        bridge.stop();
        let destroyed = shared.lock().unwrap().destroyed.clone();
        assert_eq!(destroyed.len(), MAX_CODEC_SESSIONS_PER_CLIENT);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_validate_decoded_frame_bounds_nv12_and_bgra32() {
        let base_nv12 = VenusRspVideoDecode {
            decode_status: DECODE_STATUS_FRAME_READY,
            width: 64,
            height: 64,
            stride: 64,
            uv_offset: 64 * 64,
            uv_stride: 64,
            out_pixfmt: PIXFMT_NV12,
            scanout_token: 0,
            pts: 0,
            frame_bytes: 64 * 64 + 64 * 32,
            interlaced: 0,
        };
        assert!(validate_decoded_frame(&base_nv12, 8192));

        // NV12 Y plane overlapping UV plane (uv_offset < stride * height) must fail.
        let mut overlap = base_nv12;
        overlap.uv_offset = 64 * 32;
        assert!(!validate_decoded_frame(&overlap, 8192));

        // NV12 Y plane exceeding out_blob_size must fail even if uv_offset+uv_bytes is small.
        let mut y_oob = base_nv12;
        y_oob.stride = 256;
        assert!(!validate_decoded_frame(&y_oob, 8192));

        // Valid BGRA32 and undersized stride rejection.
        let mut bgra = base_nv12;
        bgra.out_pixfmt = PIXFMT_BGRA32;
        bgra.stride = 64 * 4;
        bgra.frame_bytes = 64 * 64 * 4;
        assert!(validate_decoded_frame(&bgra, 16384));
        bgra.stride = 64 * 4 - 4;
        assert!(!validate_decoded_frame(&bgra, 16384));
    }

    #[test]
    fn test_video_scanout_registry_mint_lookup_and_session_cleanup() {
        let reg = VideoScanoutRegistry::new();
        let tok1 = reg.mint(10, 0x1234, 1920, 1080, PIXFMT_NV12);
        let tok2 = reg.mint(10, 0x5678, 1280, 720, PIXFMT_BGRA32);
        let tok3 = reg.mint(20, 0x9ABC, 3840, 2160, PIXFMT_NV12);
        assert_ne!(tok1 & VIDEO_SCANOUT_TOKEN_FLAG, 0);
        assert_ne!(tok1, tok2);
        assert_eq!(reg.lookup(tok1).unwrap().venus_scanout_token, 0x1234);
        assert_eq!(reg.lookup(tok2).unwrap().width, 1280);
        assert!(reg.lookup(0x1234).is_none());
        assert!(reg.lookup(VIDEO_SCANOUT_TOKEN_FLAG | 99_999).is_none());

        reg.remove_session(10);
        assert!(reg.lookup(tok1).is_none());
        assert!(reg.lookup(tok2).is_none());
        assert_eq!(reg.lookup(tok3).unwrap().venus_scanout_token, 0x9ABC);
    }
}

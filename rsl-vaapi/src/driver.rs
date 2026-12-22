// SPDX-License-Identifier: MIT
//! Core VA-API driver implementation (`rsl_drv_video.so`).

use std::collections::HashMap;
use std::ffi::{CStr, c_int, c_short, c_uint, c_ushort, c_void};
use std::ptr;
use std::sync::Mutex;

use rsl_proto::video_codec::{
    CODEC_AV1, CODEC_H264, CODEC_HEVC, CODEC_VP9, DECODE_FLAG_EXPORT_SCANOUT, DECODE_FLAG_FLUSH,
    DECODE_STATUS_FRAME_READY, ENCODE_FLAG_FORCE_IDR, ENCODE_FLAG_LOW_LATENCY,
    ENCODE_STATUS_PACKET_READY, MAX_CODEC_DIM, MAX_CODEC_FRAME_BYTES, PIXFMT_BGRA32, PIXFMT_NV12,
    VideoCodecCaps, VideoCodecMsg,
};

use crate::bitstream::{
    assemble_h264_access_unit, extract_av1_obus, extract_vp9_frame, synthesize_h264_pps,
    synthesize_h264_sps, synthesize_hevc_pps, synthesize_hevc_sps, synthesize_hevc_vps,
};
use crate::drm_prime::SurfaceBacking;
use crate::transport::CodecClient;
use crate::va_abi::{
    SIZEOF_VA_SLICE_PARAM_AV1, SIZEOF_VA_SLICE_PARAM_H264, SIZEOF_VA_SLICE_PARAM_HEVC,
    VA_ATTRIB_NOT_SUPPORTED, VA_CODED_BUF_STATUS_SINGLE_NALU,
    VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES, VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS,
    VA_CONFIG_ATTRIB_RATE_CONTROL, VA_CONFIG_ATTRIB_RT_FORMAT, VA_DISPLAY_DRM,
    VA_DISPLAY_MAJOR_MASK, VA_ENC_CODED_BUFFER_TYPE, VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE,
    VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE, VA_ENTRYPOINT_ENC_SLICE, VA_ENTRYPOINT_ENC_SLICE_LP,
    VA_ENTRYPOINT_VLD, VA_FOURCC_BGRA, VA_FOURCC_NV12, VA_GENERIC_VALUE_TYPE_INTEGER,
    VA_IMAGE_BUFFER_TYPE, VA_LSB_FIRST, VA_PICTURE_PARAMETER_BUFFER_TYPE,
    VA_PROFILE_AV1_PROFILE0, VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_HIGH,
    VA_PROFILE_H264_MAIN, VA_PROFILE_HEVC_MAIN, VA_PROFILE_HEVC_MAIN10, VA_PROFILE_VP9_PROFILE0,
    VA_RC_CBR, VA_RC_CQP, VA_RC_VBR, VA_RT_FORMAT_RGB32, VA_RT_FORMAT_YUV420,
    VA_SLICE_DATA_BUFFER_TYPE, VA_SLICE_PARAMETER_BUFFER_TYPE, VA_STATUS_ERROR_ALLOCATION_FAILED,
    VA_STATUS_ERROR_INVALID_BUFFER, VA_STATUS_ERROR_INVALID_CONFIG,
    VA_STATUS_ERROR_INVALID_CONTEXT, VA_STATUS_ERROR_INVALID_DISPLAY,
    VA_STATUS_ERROR_INVALID_IMAGE, VA_STATUS_ERROR_INVALID_PARAMETER,
    VA_STATUS_ERROR_INVALID_SURFACE, VA_STATUS_ERROR_OPERATION_FAILED,
    VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED, VA_STATUS_ERROR_UNIMPLEMENTED,
    VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT, VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE,
    VA_STATUS_ERROR_UNSUPPORTED_PROFILE, VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT, VA_STATUS_SUCCESS,
    VA_SURFACE_ATTRIB_GETTABLE, VA_SURFACE_ATTRIB_MAX_HEIGHT, VA_SURFACE_ATTRIB_MAX_WIDTH,
    VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2, VA_SURFACE_ATTRIB_MEM_TYPE_VA,
    VA_SURFACE_ATTRIB_MEMORY_TYPE, VA_SURFACE_ATTRIB_MIN_HEIGHT, VA_SURFACE_ATTRIB_MIN_WIDTH,
    VA_SURFACE_ATTRIB_PIXEL_FORMAT, VA_SURFACE_ATTRIB_SETTABLE, VA_SURFACE_READY, VABufferID,
    VABufferInfo, VABufferType, VACodedBufferSegment, VAConfigAttrib, VAConfigID, VAContextID,
    VADecPictureParameterBufferVP9, VADisplayAttribute, VADRMPRIMESurfaceDescriptor,
    VADriverContextP, VAEncPictureParameterBufferH264, VAEncSequenceParameterBufferH264,
    VAEntrypoint, VAGenericValue, VAGenericValueUnion, VAImage, VAImageFormat, VAImageID,
    VAMFContextID, VAPictureParameterBufferH264, VAPictureParameterBufferHEVC, VAProfile,
    VARectangle, VASliceParameterBufferAV1Prefix, VASliceParameterBufferH264Prefix,
    VASliceParameterBufferHEVCPrefix, VASliceParameterBufferVP9Prefix, VAStatus, VASubpictureID,
    VASurfaceAttrib, VASurfaceID, VASurfaceStatus, drm_state,
};

const VENDOR_STRING: &CStr = c"RSL Venus VA-API driver 0.1";
const MIN_CODEC_DIM: u32 = 16;
const MAX_SURFACES_PER_CALL: u32 = 128;

#[derive(Clone, Copy, Debug)]
struct Config {
    profile: VAProfile,
    entrypoint: VAEntrypoint,
    rt_format: u32,
}

struct Surface {
    width: u32,
    height: u32,
    fourcc: u32,
    stride: u32,
    uv_offset: u32,
    uv_stride: u32,
    backing: SurfaceBacking,
    /// Tier-2 hook for future zero-readback host Venus scanout export.
    #[allow(dead_code)]
    scanout_token: Option<u32>,
}

impl Surface {
    fn new(drm_fd: Option<c_int>, width: u32, height: u32, fourcc: u32) -> Result<Self, VAStatus> {
        let aligned_w = (width + 1) & !1;
        let aligned_h = (height + 1) & !1;
        let (stride, uv_offset, uv_stride, total_bytes) = if fourcc == VA_FOURCC_BGRA {
            let stride = aligned_w
                .checked_mul(4)
                .ok_or(VA_STATUS_ERROR_ALLOCATION_FAILED)?;
            let total = (stride as usize)
                .checked_mul(aligned_h as usize)
                .ok_or(VA_STATUS_ERROR_ALLOCATION_FAILED)?;
            (stride, 0, 0, total)
        } else {
            let stride = aligned_w;
            let uv_offset = stride
                .checked_mul(aligned_h)
                .ok_or(VA_STATUS_ERROR_ALLOCATION_FAILED)?;
            let uv_size = stride
                .checked_mul(aligned_h / 2)
                .ok_or(VA_STATUS_ERROR_ALLOCATION_FAILED)?;
            let total = (uv_offset as usize)
                .checked_add(uv_size as usize)
                .ok_or(VA_STATUS_ERROR_ALLOCATION_FAILED)?;
            (stride, uv_offset, stride, total)
        };
        let backing = SurfaceBacking::allocate(drm_fd, total_bytes)
            .map_err(|_| VA_STATUS_ERROR_ALLOCATION_FAILED)?;
        Ok(Self {
            width,
            height,
            fourcc,
            stride,
            uv_offset,
            uv_stride,
            backing,
            scanout_token: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn write_decoded_frame(
        &mut self,
        src_w: u32,
        src_h: u32,
        src_stride: u32,
        src_uv_offset: u32,
        src_uv_stride: u32,
        out_pixfmt: u32,
        pixels: &[u8],
    ) {
        let copy_h = src_h.min(self.height) as usize;
        if out_pixfmt == PIXFMT_NV12 && self.fourcc == VA_FOURCC_NV12 {
            let copy_w = src_w.min(self.width) as usize;
            let dst_stride = self.stride as usize;
            let s_stride = src_stride as usize;
            let dst = self.backing.as_mut_slice();
            for row in 0..copy_h {
                let s_off = row.saturating_mul(s_stride);
                let d_off = row.saturating_mul(dst_stride);
                if s_off + copy_w <= pixels.len() && d_off + copy_w <= dst.len() {
                    dst[d_off..d_off + copy_w].copy_from_slice(&pixels[s_off..s_off + copy_w]);
                }
            }
            let uv_rows = copy_h / 2;
            let s_uv_base = src_uv_offset as usize;
            let s_uv_stride = src_uv_stride as usize;
            let d_uv_base = self.uv_offset as usize;
            let d_uv_stride = self.uv_stride as usize;
            for row in 0..uv_rows {
                let s_off = s_uv_base.saturating_mul(1).saturating_add(row.saturating_mul(s_uv_stride));
                let d_off = d_uv_base.saturating_add(row.saturating_mul(d_uv_stride));
                if s_off + copy_w <= pixels.len() && d_off + copy_w <= dst.len() {
                    dst[d_off..d_off + copy_w].copy_from_slice(&pixels[s_off..s_off + copy_w]);
                }
            }
        } else if out_pixfmt == PIXFMT_BGRA32 && self.fourcc == VA_FOURCC_BGRA {
            let copy_bytes = (src_w.min(self.width) as usize).saturating_mul(4);
            let dst_stride = self.stride as usize;
            let s_stride = src_stride as usize;
            let dst = self.backing.as_mut_slice();
            for row in 0..copy_h {
                let s_off = row.saturating_mul(s_stride);
                let d_off = row.saturating_mul(dst_stride);
                if s_off + copy_bytes <= pixels.len() && d_off + copy_bytes <= dst.len() {
                    dst[d_off..d_off + copy_bytes]
                        .copy_from_slice(&pixels[s_off..s_off + copy_bytes]);
                }
            }
        }
    }
}

struct CodedOutput {
    segment: Box<VACodedBufferSegment>,
    data: Vec<u8>,
}

struct Buffer {
    buf_type: VABufferType,
    size: u32,
    num_elements: u32,
    data: Vec<u8>,
    coded: Option<CodedOutput>,
    /// If this buffer was created by `vaDeriveImage`, point directly at the surface backing.
    derived_surface: Option<VASurfaceID>,
}

struct Image {
    buf_id: VABufferID,
    width: u32,
    height: u32,
    fourcc: u32,
    pitches: [u32; 3],
    offsets: [u32; 3],
    derived_surface: Option<VASurfaceID>,
}

#[derive(Default)]
struct PendingPicture {
    render_target: VASurfaceID,
    buffers: Vec<VABufferID>,
}

struct Context {
    config: Config,
    width: u32,
    height: u32,
    host_session_id: Option<u32>,
    is_encode: bool,
    last_sps_pps: Vec<u8>,
    pending: Option<PendingPicture>,
    /// Sequence parameters cached across frames for H.264 encode.
    enc_bitrate_kbps: u32,
    enc_fps_num: u32,
    enc_fps_den: u32,
    enc_gop_size: u32,
    frame_counter: i64,
}

struct DriverState {
    client: CodecClient,
    caps: VideoCodecCaps,
    drm_fd: Option<c_int>,
    next_id: u32,
    configs: HashMap<VAConfigID, Config>,
    surfaces: HashMap<VASurfaceID, Surface>,
    contexts: HashMap<VAContextID, Context>,
    buffers: HashMap<VABufferID, Buffer>,
    images: HashMap<VAImageID, Image>,
    /// Maps `(pts cookie)` -> `VASurfaceID` for out-of-order B-frame decode delivery.
    pts_to_surface: HashMap<i64, VASurfaceID>,
    /// Maps `VASurfaceID` -> `VAContextID` currently decoding into it (for flush on sync).
    surface_pending_ctx: HashMap<VASurfaceID, VAContextID>,
    next_pts_gen: u32,
}

impl DriverState {
    fn new(client: CodecClient, caps: VideoCodecCaps, drm_fd: Option<c_int>) -> Self {
        Self {
            client,
            caps,
            drm_fd,
            next_id: 1,
            configs: HashMap::new(),
            surfaces: HashMap::new(),
            contexts: HashMap::new(),
            buffers: HashMap::new(),
            images: HashMap::new(),
            pts_to_surface: HashMap::new(),
            surface_pending_ctx: HashMap::new(),
            next_pts_gen: 1,
        }
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn supports_decode(&self, codec_id: u32) -> bool {
        (self.caps.decode_codec_mask & (1u32 << codec_id)) != 0
    }

    fn supports_encode(&self, codec_id: u32) -> bool {
        (self.caps.encode_codec_mask & (1u32 << codec_id)) != 0
    }

    fn supported_profiles(&self) -> Vec<VAProfile> {
        let mut out = Vec::new();
        if self.supports_decode(CODEC_H264) || self.supports_encode(CODEC_H264) {
            out.push(VA_PROFILE_H264_CONSTRAINED_BASELINE);
            out.push(VA_PROFILE_H264_MAIN);
            out.push(VA_PROFILE_H264_HIGH);
        }
        if self.supports_decode(CODEC_HEVC) {
            out.push(VA_PROFILE_HEVC_MAIN);
            out.push(VA_PROFILE_HEVC_MAIN10);
        }
        if self.supports_decode(CODEC_VP9) {
            out.push(VA_PROFILE_VP9_PROFILE0);
        }
        if self.supports_decode(CODEC_AV1) {
            out.push(VA_PROFILE_AV1_PROFILE0);
        }
        out
    }

    fn supported_entrypoints(&self, profile: VAProfile) -> Vec<VAEntrypoint> {
        let mut out = Vec::new();
        match profile {
            VA_PROFILE_H264_CONSTRAINED_BASELINE | VA_PROFILE_H264_MAIN | VA_PROFILE_H264_HIGH => {
                if self.supports_decode(CODEC_H264) {
                    out.push(VA_ENTRYPOINT_VLD);
                }
                if self.supports_encode(CODEC_H264) {
                    out.push(VA_ENTRYPOINT_ENC_SLICE);
                    out.push(VA_ENTRYPOINT_ENC_SLICE_LP);
                }
            }
            VA_PROFILE_HEVC_MAIN | VA_PROFILE_HEVC_MAIN10 if self.supports_decode(CODEC_HEVC) => {
                out.push(VA_ENTRYPOINT_VLD);
            }
            VA_PROFILE_VP9_PROFILE0 if self.supports_decode(CODEC_VP9) => {
                out.push(VA_ENTRYPOINT_VLD);
            }
            VA_PROFILE_AV1_PROFILE0 if self.supports_decode(CODEC_AV1) => {
                out.push(VA_ENTRYPOINT_VLD);
            }
            _ => {}
        }
        out
    }

    fn zero_copy_decode_flags(&self) -> u32 {
        match std::env::var("RSL_VAAPI_ZERO_COPY").ok().as_deref() {
            Some("1") => DECODE_FLAG_EXPORT_SCANOUT,
            Some("0") => 0,
            _ => {
                if (self.caps.decode_flags & DECODE_FLAG_EXPORT_SCANOUT) != 0 {
                    DECODE_FLAG_EXPORT_SCANOUT
                } else {
                    0
                }
            }
        }
    }

    fn make_pts_cookie(&mut self, surface_id: VASurfaceID) -> i64 {
        let generation = self.next_pts_gen;
        self.next_pts_gen = self.next_pts_gen.wrapping_add(1);
        let cookie = ((generation as i64) << 32) | (surface_id as i64);
        self.pts_to_surface.insert(cookie, surface_id);
        cookie
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_decoded_frame(
        &mut self,
        fallback_surface: VASurfaceID,
        status: u32,
        width: u32,
        height: u32,
        stride: u32,
        uv_offset: u32,
        uv_stride: u32,
        out_pixfmt: u32,
        scanout_token: u32,
        pts: i64,
        pixels: &[u8],
    ) {
        if status != DECODE_STATUS_FRAME_READY {
            return;
        }
        let target_id = self
            .pts_to_surface
            .remove(&pts)
            .unwrap_or(fallback_surface);
        self.surface_pending_ctx.remove(&target_id);
        if let Some(surface) = self.surfaces.get_mut(&target_id) {
            if !pixels.is_empty() {
                surface.write_decoded_frame(
                    width,
                    height,
                    stride,
                    uv_offset,
                    uv_stride,
                    out_pixfmt,
                    pixels,
                );
            }
            surface.scanout_token = if scanout_token != 0 {
                Some(scanout_token)
            } else {
                None
            };
        }
    }

    fn end_picture_decode(&mut self, ctx_id: VAContextID) -> VAStatus {
        let (config, ctx_w, ctx_h, pending, existing_session, last_sps_pps) = {
            let Some(ctx) = self.contexts.get_mut(&ctx_id) else {
                return VA_STATUS_ERROR_INVALID_CONTEXT;
            };
            let Some(pending) = ctx.pending.take() else {
                return VA_STATUS_ERROR_OPERATION_FAILED;
            };
            (
                ctx.config,
                ctx.width,
                ctx.height,
                pending,
                ctx.host_session_id,
                ctx.last_sps_pps.clone(),
            )
        };

        let target_surface = pending.render_target;
        let out_pixfmt = match self.surfaces.get(&target_surface) {
            Some(s) if s.fourcc == VA_FOURCC_BGRA => PIXFMT_BGRA32,
            Some(_) => PIXFMT_NV12,
            None => return VA_STATUS_ERROR_INVALID_SURFACE,
        };

        let (codec_id, packet, new_sps_pps) = match config.profile {
            VA_PROFILE_H264_CONSTRAINED_BASELINE | VA_PROFILE_H264_MAIN | VA_PROFILE_H264_HIGH => {
                let mut pic_param: Option<VAPictureParameterBufferH264> = None;
                let mut slice_params: Vec<VASliceParameterBufferH264Prefix> = Vec::new();
                let mut slice_datas: Vec<Vec<u8>> = Vec::new();

                for buf_id in &pending.buffers {
                    let Some(buf) = self.buffers.get(buf_id) else {
                        continue;
                    };
                    match buf.buf_type {
                        VA_PICTURE_PARAMETER_BUFFER_TYPE => {
                            if buf.data.len() >= size_of::<VAPictureParameterBufferH264>() {
                                let p = unsafe {
                                    ptr::read_unaligned(
                                        buf.data.as_ptr().cast::<VAPictureParameterBufferH264>(),
                                    )
                                };
                                pic_param = Some(p);
                            }
                        }
                        VA_SLICE_PARAMETER_BUFFER_TYPE => {
                            let elem_size = (buf.size as usize).max(SIZEOF_VA_SLICE_PARAM_H264);
                            for idx in 0..(buf.num_elements as usize) {
                                let off = idx.saturating_mul(elem_size);
                                if off + size_of::<VASliceParameterBufferH264Prefix>()
                                    <= buf.data.len()
                                {
                                    let sp = unsafe {
                                        ptr::read_unaligned(
                                            buf.data
                                                .as_ptr()
                                                .add(off)
                                                .cast::<VASliceParameterBufferH264Prefix>(),
                                        )
                                    };
                                    slice_params.push(sp);
                                }
                            }
                        }
                        VA_SLICE_DATA_BUFFER_TYPE => {
                            slice_datas.push(buf.data.clone());
                        }
                        _ => {}
                    }
                }

                let mut sps_pps_opt = None;
                let mut updated_sps_pps = last_sps_pps;
                if let Some(ref pic) = pic_param {
                    let mut hdr = synthesize_h264_sps(config.profile, pic, Some((ctx_w, ctx_h)));
                    hdr.extend_from_slice(&synthesize_h264_pps(config.profile, pic));
                    if hdr != updated_sps_pps || existing_session.is_none() {
                        updated_sps_pps = hdr.clone();
                        sps_pps_opt = Some(hdr);
                    }
                }

                let mut nal_slices: Vec<&[u8]> = Vec::new();
                if slice_params.len() == slice_datas.len() && !slice_params.is_empty() {
                    for (sp, sd) in slice_params.iter().zip(slice_datas.iter()) {
                        let start = sp.slice_data_offset as usize;
                        let end = start.saturating_add(sp.slice_data_size as usize);
                        if end <= sd.len() && sp.slice_data_size > 0 {
                            nal_slices.push(&sd[start..end]);
                        }
                    }
                } else if slice_datas.len() == 1 && !slice_params.is_empty() {
                    let sd = &slice_datas[0];
                    for sp in &slice_params {
                        let start = sp.slice_data_offset as usize;
                        let end = start.saturating_add(sp.slice_data_size as usize);
                        if end <= sd.len() && sp.slice_data_size > 0 {
                            nal_slices.push(&sd[start..end]);
                        }
                    }
                } else {
                    for sd in &slice_datas {
                        if !sd.is_empty() {
                            nal_slices.push(sd.as_slice());
                        }
                    }
                }

                let pkt = assemble_h264_access_unit(sps_pps_opt.as_deref(), &nal_slices);
                (CODEC_H264, pkt, updated_sps_pps)
            }
            VA_PROFILE_VP9_PROFILE0 => {
                let mut sp_opt: Option<VASliceParameterBufferVP9Prefix> = None;
                let mut sd_opt: Option<Vec<u8>> = None;
                for buf_id in &pending.buffers {
                    let Some(buf) = self.buffers.get(buf_id) else {
                        continue;
                    };
                    match buf.buf_type {
                        VA_SLICE_PARAMETER_BUFFER_TYPE => {
                            if buf.data.len() >= size_of::<VASliceParameterBufferVP9Prefix>() {
                                let sp = unsafe {
                                    ptr::read_unaligned(
                                        buf.data
                                            .as_ptr()
                                            .cast::<VASliceParameterBufferVP9Prefix>(),
                                    )
                                };
                                sp_opt = Some(sp);
                            }
                        }
                        VA_SLICE_DATA_BUFFER_TYPE => {
                            sd_opt = Some(buf.data.clone());
                        }
                        VA_PICTURE_PARAMETER_BUFFER_TYPE => {
                            let _ = size_of::<VADecPictureParameterBufferVP9>();
                        }
                        _ => {}
                    }
                }
                let pkt = match (sp_opt, sd_opt) {
                    (Some(sp), Some(sd)) => {
                        extract_vp9_frame(&sd, sp.slice_data_offset, sp.slice_data_size)
                            .unwrap_or(sd)
                    }
                    (None, Some(sd)) => sd,
                    _ => Vec::new(),
                };
                (CODEC_VP9, pkt, last_sps_pps)
            }
            VA_PROFILE_HEVC_MAIN | VA_PROFILE_HEVC_MAIN10 => {
                let mut pic_param: Option<VAPictureParameterBufferHEVC> = None;
                let mut slice_params: Vec<VASliceParameterBufferHEVCPrefix> = Vec::new();
                let mut slice_datas: Vec<Vec<u8>> = Vec::new();

                for buf_id in &pending.buffers {
                    let Some(buf) = self.buffers.get(buf_id) else {
                        continue;
                    };
                    match buf.buf_type {
                        VA_PICTURE_PARAMETER_BUFFER_TYPE
                            if buf.data.len() >= size_of::<VAPictureParameterBufferHEVC>() =>
                        {
                            let p = unsafe {
                                ptr::read_unaligned(
                                    buf.data.as_ptr().cast::<VAPictureParameterBufferHEVC>(),
                                )
                            };
                            pic_param = Some(p);
                        }
                        VA_SLICE_PARAMETER_BUFFER_TYPE => {
                            let elem_size = (buf.size as usize).max(SIZEOF_VA_SLICE_PARAM_HEVC);
                            for idx in 0..(buf.num_elements as usize) {
                                let off = idx.saturating_mul(elem_size);
                                if off + size_of::<VASliceParameterBufferHEVCPrefix>()
                                    <= buf.data.len()
                                {
                                    let sp = unsafe {
                                        ptr::read_unaligned(
                                            buf.data
                                                .as_ptr()
                                                .add(off)
                                                .cast::<VASliceParameterBufferHEVCPrefix>(),
                                        )
                                    };
                                    slice_params.push(sp);
                                }
                            }
                        }
                        VA_SLICE_DATA_BUFFER_TYPE => {
                            slice_datas.push(buf.data.clone());
                        }
                        _ => {}
                    }
                }

                let mut hdr_opt = None;
                let mut updated_hdr = last_sps_pps;
                if let Some(ref pic) = pic_param {
                    let mut hdr = synthesize_hevc_vps(config.profile, pic);
                    hdr.extend_from_slice(&synthesize_hevc_sps(config.profile, pic));
                    hdr.extend_from_slice(&synthesize_hevc_pps(pic));
                    if hdr != updated_hdr || existing_session.is_none() {
                        updated_hdr = hdr.clone();
                        hdr_opt = Some(hdr);
                    }
                }

                let mut nal_slices: Vec<&[u8]> = Vec::new();
                if slice_params.len() == slice_datas.len() && !slice_params.is_empty() {
                    for (sp, sd) in slice_params.iter().zip(slice_datas.iter()) {
                        let start = sp.slice_data_offset as usize;
                        let end = start.saturating_add(sp.slice_data_size as usize);
                        if end <= sd.len() && sp.slice_data_size > 0 {
                            nal_slices.push(&sd[start..end]);
                        }
                    }
                } else if slice_datas.len() == 1 && !slice_params.is_empty() {
                    let sd = &slice_datas[0];
                    for sp in &slice_params {
                        let start = sp.slice_data_offset as usize;
                        let end = start.saturating_add(sp.slice_data_size as usize);
                        if end <= sd.len() && sp.slice_data_size > 0 {
                            nal_slices.push(&sd[start..end]);
                        }
                    }
                } else {
                    for sd in &slice_datas {
                        if !sd.is_empty() {
                            nal_slices.push(sd.as_slice());
                        }
                    }
                }

                let pkt = assemble_h264_access_unit(hdr_opt.as_deref(), &nal_slices);
                (CODEC_HEVC, pkt, updated_hdr)
            }
            VA_PROFILE_AV1_PROFILE0 => {
                let mut ranges: Vec<(u32, u32)> = Vec::new();
                let mut sd_opt: Option<Vec<u8>> = None;
                for buf_id in &pending.buffers {
                    let Some(buf) = self.buffers.get(buf_id) else {
                        continue;
                    };
                    match buf.buf_type {
                        VA_SLICE_PARAMETER_BUFFER_TYPE => {
                            let elem_size = (buf.size as usize).max(SIZEOF_VA_SLICE_PARAM_AV1);
                            for idx in 0..(buf.num_elements as usize) {
                                let off = idx.saturating_mul(elem_size);
                                if off + size_of::<VASliceParameterBufferAV1Prefix>()
                                    <= buf.data.len()
                                {
                                    let sp = unsafe {
                                        ptr::read_unaligned(
                                            buf.data
                                                .as_ptr()
                                                .add(off)
                                                .cast::<VASliceParameterBufferAV1Prefix>(),
                                        )
                                    };
                                    ranges.push((sp.slice_data_offset, sp.slice_data_size));
                                }
                            }
                        }
                        VA_SLICE_DATA_BUFFER_TYPE => {
                            sd_opt = Some(buf.data.clone());
                        }
                        _ => {}
                    }
                }
                let pkt = sd_opt
                    .map(|sd| extract_av1_obus(&sd, &ranges))
                    .unwrap_or_default();
                (CODEC_AV1, pkt, last_sps_pps)
            }
            _ => return VA_STATUS_ERROR_UNSUPPORTED_PROFILE,
        };

        if packet.is_empty() {
            return VA_STATUS_ERROR_INVALID_PARAMETER;
        }

        let session_id = if let Some(sid) = existing_session {
            sid
        } else {
            let extradata = if codec_id == CODEC_H264 || codec_id == CODEC_HEVC {
                new_sps_pps.clone()
            } else {
                Vec::new()
            };
            match self.client.rpc(&VideoCodecMsg::DecodeCreate {
                codec: codec_id,
                width: ctx_w,
                height: ctx_h,
                out_pixfmt,
                extradata,
            }) {
                Ok(VideoCodecMsg::SessionCreated { session_id, .. }) => {
                    if let Some(ctx) = self.contexts.get_mut(&ctx_id) {
                        ctx.host_session_id = Some(session_id);
                    }
                    session_id
                }
                _ => return VA_STATUS_ERROR_OPERATION_FAILED,
            }
        };

        if let Some(ctx) = self.contexts.get_mut(&ctx_id) {
            ctx.last_sps_pps = new_sps_pps;
        }

        let pts_cookie = self.make_pts_cookie(target_surface);
        self.surface_pending_ctx.insert(target_surface, ctx_id);
        let decode_flags = self.zero_copy_decode_flags();

        match self.client.rpc(&VideoCodecMsg::DecodePacket {
            session_id,
            flags: decode_flags,
            pts: pts_cookie,
            out_pixfmt,
            data: packet,
        }) {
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
                pixels,
                ..
            }) => {
                self.deliver_decoded_frame(
                    target_surface,
                    status,
                    width,
                    height,
                    stride,
                    uv_offset,
                    uv_stride,
                    out_pixfmt,
                    scanout_token,
                    pts,
                    &pixels,
                );
                VA_STATUS_SUCCESS
            }
            _ => VA_STATUS_ERROR_OPERATION_FAILED,
        }
    }

    fn end_picture_encode(&mut self, ctx_id: VAContextID) -> VAStatus {
        let (ctx_w, ctx_h, pending, existing_session, mut bitrate_kbps, mut fps_num, mut fps_den, mut gop_size, frame_pts) = {
            let Some(ctx) = self.contexts.get_mut(&ctx_id) else {
                return VA_STATUS_ERROR_INVALID_CONTEXT;
            };
            let Some(pending) = ctx.pending.take() else {
                return VA_STATUS_ERROR_OPERATION_FAILED;
            };
            let pts = ctx.frame_counter;
            ctx.frame_counter += 1;
            (
                ctx.width,
                ctx.height,
                pending,
                ctx.host_session_id,
                ctx.enc_bitrate_kbps,
                ctx.enc_fps_num,
                ctx.enc_fps_den,
                ctx.enc_gop_size,
                pts,
            )
        };

        let mut coded_buf_id: Option<VABufferID> = None;
        let mut force_idr = false;

        for buf_id in &pending.buffers {
            let Some(buf) = self.buffers.get(buf_id) else {
                continue;
            };
            match buf.buf_type {
                VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE => {
                    if buf.data.len() >= size_of::<VAEncSequenceParameterBufferH264>() {
                        let seq = unsafe {
                            ptr::read_unaligned(
                                buf.data.as_ptr().cast::<VAEncSequenceParameterBufferH264>(),
                            )
                        };
                        if seq.bits_per_second > 0 {
                            bitrate_kbps = (seq.bits_per_second / 1000).max(100);
                        }
                        if seq.intra_idr_period > 0 {
                            gop_size = seq.intra_idr_period;
                        } else if seq.intra_period > 0 {
                            gop_size = seq.intra_period;
                        }
                        if seq.num_units_in_tick > 0 && seq.time_scale > 0 {
                            fps_num = (seq.time_scale / (2 * seq.num_units_in_tick)).max(1);
                            fps_den = 1;
                        }
                    }
                }
                VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE
                    if buf.data.len() >= size_of::<VAEncPictureParameterBufferH264>() =>
                {
                    let pic = unsafe {
                        ptr::read_unaligned(
                            buf.data.as_ptr().cast::<VAEncPictureParameterBufferH264>(),
                        )
                    };
                    coded_buf_id = Some(pic.coded_buf);
                    if (pic.pic_fields & 1) != 0 {
                        force_idr = true;
                    }
                }
                _ => {}
            }
        }

        let Some(coded_id) = coded_buf_id else {
            return VA_STATUS_ERROR_INVALID_BUFFER;
        };
        let (in_pixfmt, in_stride, pixels) = match self.surfaces.get(&pending.render_target) {
            Some(s) => {
                let pf = if s.fourcc == VA_FOURCC_BGRA {
                    PIXFMT_BGRA32
                } else {
                    PIXFMT_NV12
                };
                let needed = if pf == PIXFMT_BGRA32 {
                    (s.stride as usize).saturating_mul(s.height as usize)
                } else {
                    (s.uv_offset as usize)
                        .saturating_add((s.uv_stride as usize).saturating_mul((s.height as usize) / 2))
                };
                let raw = s.backing.as_slice();
                let copy_len = needed.min(raw.len());
                (pf, s.stride, raw[..copy_len].to_vec())
            }
            None => return VA_STATUS_ERROR_INVALID_SURFACE,
        };

        let session_id = if let Some(sid) = existing_session {
            sid
        } else {
            match self.client.rpc(&VideoCodecMsg::EncodeCreate {
                codec: CODEC_H264,
                src_width: ctx_w,
                src_height: ctx_h,
                enc_width: ctx_w,
                enc_height: ctx_h,
                in_pixfmt,
                bitrate_kbps,
                fps_num,
                fps_den,
                gop_size,
                flags: ENCODE_FLAG_LOW_LATENCY,
            }) {
                Ok(VideoCodecMsg::SessionCreated { session_id, .. }) => {
                    if let Some(ctx) = self.contexts.get_mut(&ctx_id) {
                        ctx.host_session_id = Some(session_id);
                        ctx.enc_bitrate_kbps = bitrate_kbps;
                        ctx.enc_fps_num = fps_num;
                        ctx.enc_fps_den = fps_den;
                        ctx.enc_gop_size = gop_size;
                    }
                    session_id
                }
                _ => return VA_STATUS_ERROR_OPERATION_FAILED,
            }
        };

        let enc_flags = if force_idr { ENCODE_FLAG_FORCE_IDR } else { 0 };
        match self.client.rpc(&VideoCodecMsg::EncodeFrame {
            session_id,
            flags: enc_flags,
            in_stride,
            pts: frame_pts,
            pixels,
        }) {
            Ok(VideoCodecMsg::EncodedPacket { status, packet, .. }) => {
                let Some(coded_buf) = self.buffers.get_mut(&coded_id) else {
                    return VA_STATUS_ERROR_INVALID_BUFFER;
                };
                let data = if status == ENCODE_STATUS_PACKET_READY {
                    packet
                } else {
                    Vec::new()
                };
                let mut boxed_data = data;
                let data_ptr = if boxed_data.is_empty() {
                    ptr::null_mut()
                } else {
                    boxed_data.as_mut_ptr().cast::<c_void>()
                };
                let seg = Box::new(VACodedBufferSegment {
                    size: boxed_data.len() as u32,
                    bit_offset: 0,
                    status: VA_CODED_BUF_STATUS_SINGLE_NALU,
                    reserved: 0,
                    buf: data_ptr,
                    next: ptr::null_mut(),
                    va_reserved: [0; 4],
                });
                coded_buf.coded = Some(CodedOutput {
                    segment: seg,
                    data: boxed_data,
                });
                VA_STATUS_SUCCESS
            }
            _ => VA_STATUS_ERROR_OPERATION_FAILED,
        }
    }

    fn flush_surface_if_pending(&mut self, surface_id: VASurfaceID) {
        let Some(ctx_id) = self.surface_pending_ctx.get(&surface_id).copied() else {
            return;
        };
        let Some((session_id, out_pixfmt)) = self.contexts.get(&ctx_id).and_then(|c| {
            let sid = c.host_session_id?;
            let pf = match self.surfaces.get(&surface_id) {
                Some(s) if s.fourcc == VA_FOURCC_BGRA => PIXFMT_BGRA32,
                _ => PIXFMT_NV12,
            };
            Some((sid, pf))
        }) else {
            return;
        };

        // Drain up to 8 buffered frames if the host decoder is holding frames for reordering.
        for _ in 0..8 {
            if !self.surface_pending_ctx.contains_key(&surface_id) {
                break;
            }
            match self.client.rpc(&VideoCodecMsg::DecodePacket {
                session_id,
                flags: DECODE_FLAG_FLUSH,
                pts: 0,
                out_pixfmt,
                data: Vec::new(),
            }) {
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
                    pixels,
                    ..
                }) if status == DECODE_STATUS_FRAME_READY => {
                    self.deliver_decoded_frame(
                        surface_id,
                        status,
                        width,
                        height,
                        stride,
                        uv_offset,
                        uv_stride,
                        out_pixfmt,
                        scanout_token,
                        pts,
                        &pixels,
                    );
                }
                _ => break,
            }
        }
        self.surface_pending_ctx.remove(&surface_id);
    }
}

unsafe fn lock_state<'a>(ctx: VADriverContextP) -> Option<std::sync::MutexGuard<'a, DriverState>> {
    if ctx.is_null() {
        return None;
    }
    let data = unsafe { (*ctx).pDriverData };
    if data.is_null() {
        return None;
    }
    let mutex = unsafe { &*(data.cast::<Mutex<DriverState>>()) };
    mutex.lock().ok()
}

// ---------------------------------------------------------------------------
// VA-API VTable Entrypoints
// ---------------------------------------------------------------------------

unsafe extern "C" fn va_terminate(ctx: VADriverContextP) -> VAStatus {
    if ctx.is_null() {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    }
    let data = unsafe { (*ctx).pDriverData };
    if !data.is_null() {
        unsafe { (*ctx).pDriverData = ptr::null_mut() };
        let boxed = unsafe { Box::from_raw(data.cast::<Mutex<DriverState>>()) };
        if let Ok(mut st) = boxed.into_inner() {
            let sessions: Vec<(u32, bool)> = st
                .contexts
                .values()
                .filter_map(|c| c.host_session_id.map(|sid| (sid, c.is_encode)))
                .collect();
            for (sid, is_enc) in sessions {
                let msg = if is_enc {
                    VideoCodecMsg::EncodeDestroy { session_id: sid }
                } else {
                    VideoCodecMsg::DecodeDestroy { session_id: sid }
                };
                let _ = st.client.rpc(&msg);
            }
        }
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_query_config_profiles(
    ctx: VADriverContextP,
    profile_list: *mut VAProfile,
    num_profiles: *mut c_int,
) -> VAStatus {
    if profile_list.is_null() || num_profiles.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let profiles = st.supported_profiles();
    for (i, &p) in profiles.iter().enumerate() {
        unsafe { *profile_list.add(i) = p };
    }
    unsafe { *num_profiles = profiles.len() as c_int };
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_query_config_entrypoints(
    ctx: VADriverContextP,
    profile: VAProfile,
    entrypoint_list: *mut VAEntrypoint,
    num_entrypoints: *mut c_int,
) -> VAStatus {
    if entrypoint_list.is_null() || num_entrypoints.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let eps = st.supported_entrypoints(profile);
    if eps.is_empty() {
        return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
    }
    for (i, &ep) in eps.iter().enumerate() {
        unsafe { *entrypoint_list.add(i) = ep };
    }
    unsafe { *num_entrypoints = eps.len() as c_int };
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_get_config_attributes(
    ctx: VADriverContextP,
    profile: VAProfile,
    entrypoint: VAEntrypoint,
    attrib_list: *mut VAConfigAttrib,
    num_attribs: c_int,
) -> VAStatus {
    if num_attribs < 0 || (num_attribs > 0 && attrib_list.is_null()) {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if !st.supported_entrypoints(profile).contains(&entrypoint) {
        return VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT;
    }
    let is_enc = entrypoint == VA_ENTRYPOINT_ENC_SLICE || entrypoint == VA_ENTRYPOINT_ENC_SLICE_LP;
    for i in 0..(num_attribs as usize) {
        let attr = unsafe { &mut *attrib_list.add(i) };
        attr.value = match attr.type_ {
            VA_CONFIG_ATTRIB_RT_FORMAT => VA_RT_FORMAT_YUV420 | VA_RT_FORMAT_RGB32,
            VA_CONFIG_ATTRIB_RATE_CONTROL if is_enc => VA_RC_CBR | VA_RC_VBR | VA_RC_CQP,
            VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS if is_enc => 0,
            VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES if is_enc => 1,
            _ => VA_ATTRIB_NOT_SUPPORTED,
        };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_create_config(
    ctx: VADriverContextP,
    profile: VAProfile,
    entrypoint: VAEntrypoint,
    attrib_list: *mut VAConfigAttrib,
    num_attribs: c_int,
    config_id: *mut VAConfigID,
) -> VAStatus {
    if config_id.is_null() || num_attribs < 0 {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if !st.supported_entrypoints(profile).contains(&entrypoint) {
        return VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT;
    }
    let mut rt_format = VA_RT_FORMAT_YUV420;
    if !attrib_list.is_null() {
        for i in 0..(num_attribs as usize) {
            let attr = unsafe { *attrib_list.add(i) };
            if attr.type_ == VA_CONFIG_ATTRIB_RT_FORMAT {
                if (attr.value & (VA_RT_FORMAT_YUV420 | VA_RT_FORMAT_RGB32)) == 0 {
                    return VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT;
                }
                rt_format = attr.value;
            }
        }
    }
    let id = st.alloc_id();
    st.configs.insert(
        id,
        Config {
            profile,
            entrypoint,
            rt_format,
        },
    );
    unsafe { *config_id = id };
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_destroy_config(ctx: VADriverContextP, config_id: VAConfigID) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if st.configs.remove(&config_id).is_some() {
        VA_STATUS_SUCCESS
    } else {
        VA_STATUS_ERROR_INVALID_CONFIG
    }
}

unsafe extern "C" fn va_query_config_attributes(
    ctx: VADriverContextP,
    config_id: VAConfigID,
    profile: *mut VAProfile,
    entrypoint: *mut VAEntrypoint,
    attrib_list: *mut VAConfigAttrib,
    num_attribs: *mut c_int,
) -> VAStatus {
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let Some(&cfg) = st.configs.get(&config_id) else {
        return VA_STATUS_ERROR_INVALID_CONFIG;
    };
    if !profile.is_null() {
        unsafe { *profile = cfg.profile };
    }
    if !entrypoint.is_null() {
        unsafe { *entrypoint = cfg.entrypoint };
    }
    if !attrib_list.is_null() {
        unsafe {
            *attrib_list = VAConfigAttrib {
                type_: VA_CONFIG_ATTRIB_RT_FORMAT,
                value: cfg.rt_format,
            };
        }
    }
    if !num_attribs.is_null() {
        unsafe { *num_attribs = 1 };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_create_surfaces2(
    ctx: VADriverContextP,
    format: c_uint,
    width: c_uint,
    height: c_uint,
    surfaces: *mut VASurfaceID,
    num_surfaces: c_uint,
    attrib_list: *mut VASurfaceAttrib,
    num_attribs: c_uint,
) -> VAStatus {
    if surfaces.is_null() || num_surfaces == 0 || num_surfaces > MAX_SURFACES_PER_CALL {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    if width < MIN_CODEC_DIM || height < MIN_CODEC_DIM || width > MAX_CODEC_DIM || height > MAX_CODEC_DIM {
        return VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };

    let mut fourcc = if format == VA_RT_FORMAT_RGB32 {
        VA_FOURCC_BGRA
    } else {
        VA_FOURCC_NV12
    };
    if !attrib_list.is_null() {
        for i in 0..(num_attribs as usize) {
            let attr = unsafe { &*attrib_list.add(i) };
            if attr.type_ == VA_SURFACE_ATTRIB_PIXEL_FORMAT
                && attr.value.type_ == VA_GENERIC_VALUE_TYPE_INTEGER
            {
                let req_fourcc = unsafe { attr.value.value.i } as u32;
                if req_fourcc == VA_FOURCC_NV12 || req_fourcc == VA_FOURCC_BGRA {
                    fourcc = req_fourcc;
                }
            }
        }
    }

    let mut created = Vec::with_capacity(num_surfaces as usize);
    for _ in 0..num_surfaces {
        match Surface::new(st.drm_fd, width, height, fourcc) {
            Ok(s) => {
                let id = st.alloc_id();
                st.surfaces.insert(id, s);
                created.push(id);
            }
            Err(status) => {
                for id in created {
                    st.surfaces.remove(&id);
                }
                return status;
            }
        }
    }
    for (i, id) in created.into_iter().enumerate() {
        unsafe { *surfaces.add(i) = id };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_create_surfaces(
    ctx: VADriverContextP,
    width: c_int,
    height: c_int,
    format: c_int,
    num_surfaces: c_int,
    surfaces: *mut VASurfaceID,
) -> VAStatus {
    if width <= 0 || height <= 0 || num_surfaces <= 0 {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    unsafe {
        va_create_surfaces2(
            ctx,
            format as c_uint,
            width as c_uint,
            height as c_uint,
            surfaces,
            num_surfaces as c_uint,
            ptr::null_mut(),
            0,
        )
    }
}

unsafe extern "C" fn va_destroy_surfaces(
    ctx: VADriverContextP,
    surface_list: *mut VASurfaceID,
    num_surfaces: c_int,
) -> VAStatus {
    if num_surfaces < 0 || (num_surfaces > 0 && surface_list.is_null()) {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    for i in 0..(num_surfaces as usize) {
        let id = unsafe { *surface_list.add(i) };
        st.surfaces.remove(&id);
        st.surface_pending_ctx.remove(&id);
        st.pts_to_surface.retain(|_, &mut sid| sid != id);
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_query_surface_attributes(
    ctx: VADriverContextP,
    config: VAConfigID,
    attrib_list: *mut VASurfaceAttrib,
    num_attribs: *mut c_uint,
) -> VAStatus {
    if num_attribs.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let Some(&cfg) = st.configs.get(&config) else {
        return VA_STATUS_ERROR_INVALID_CONFIG;
    };
    let is_enc =
        cfg.entrypoint == VA_ENTRYPOINT_ENC_SLICE || cfg.entrypoint == VA_ENTRYPOINT_ENC_SLICE_LP;
    let max_w = if is_enc {
        st.caps.encode_max_width.clamp(MIN_CODEC_DIM, MAX_CODEC_DIM)
    } else {
        st.caps.decode_max_width.clamp(MIN_CODEC_DIM, MAX_CODEC_DIM)
    };
    let max_h = if is_enc {
        st.caps.encode_max_height.clamp(MIN_CODEC_DIM, MAX_CODEC_DIM)
    } else {
        st.caps.decode_max_height.clamp(MIN_CODEC_DIM, MAX_CODEC_DIM)
    };

    let int_attr = |type_, flags, val: i32| VASurfaceAttrib {
        type_,
        flags,
        value: VAGenericValue {
            type_: VA_GENERIC_VALUE_TYPE_INTEGER,
            value: VAGenericValueUnion { i: val },
        },
    };
    let attrs = [
        int_attr(
            VA_SURFACE_ATTRIB_PIXEL_FORMAT,
            VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
            VA_FOURCC_NV12 as i32,
        ),
        int_attr(
            VA_SURFACE_ATTRIB_PIXEL_FORMAT,
            VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
            VA_FOURCC_BGRA as i32,
        ),
        int_attr(
            VA_SURFACE_ATTRIB_MIN_WIDTH,
            VA_SURFACE_ATTRIB_GETTABLE,
            MIN_CODEC_DIM as i32,
        ),
        int_attr(
            VA_SURFACE_ATTRIB_MAX_WIDTH,
            VA_SURFACE_ATTRIB_GETTABLE,
            max_w as i32,
        ),
        int_attr(
            VA_SURFACE_ATTRIB_MIN_HEIGHT,
            VA_SURFACE_ATTRIB_GETTABLE,
            MIN_CODEC_DIM as i32,
        ),
        int_attr(
            VA_SURFACE_ATTRIB_MAX_HEIGHT,
            VA_SURFACE_ATTRIB_GETTABLE,
            max_h as i32,
        ),
        int_attr(
            VA_SURFACE_ATTRIB_MEMORY_TYPE,
            VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE,
            (VA_SURFACE_ATTRIB_MEM_TYPE_VA | VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2) as i32,
        ),
    ];

    let cap = unsafe { *num_attribs } as usize;
    unsafe { *num_attribs = attrs.len() as c_uint };
    if attrib_list.is_null() {
        return VA_STATUS_SUCCESS;
    }
    let copy_n = attrs.len().min(cap);
    for (i, attr) in attrs.into_iter().take(copy_n).enumerate() {
        unsafe { *attrib_list.add(i) = attr };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_create_context(
    ctx: VADriverContextP,
    config_id: VAConfigID,
    picture_width: c_int,
    picture_height: c_int,
    _flag: c_int,
    _render_targets: *mut VASurfaceID,
    _num_render_targets: c_int,
    context: *mut VAContextID,
) -> VAStatus {
    if context.is_null() || picture_width <= 0 || picture_height <= 0 {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let Some(&cfg) = st.configs.get(&config_id) else {
        return VA_STATUS_ERROR_INVALID_CONFIG;
    };
    let is_encode =
        cfg.entrypoint == VA_ENTRYPOINT_ENC_SLICE || cfg.entrypoint == VA_ENTRYPOINT_ENC_SLICE_LP;
    let id = st.alloc_id();
    st.contexts.insert(
        id,
        Context {
            config: cfg,
            width: picture_width as u32,
            height: picture_height as u32,
            host_session_id: None,
            is_encode,
            last_sps_pps: Vec::new(),
            pending: None,
            enc_bitrate_kbps: 2000,
            enc_fps_num: 30,
            enc_fps_den: 1,
            enc_gop_size: 60,
            frame_counter: 0,
        },
    );
    unsafe { *context = id };
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_destroy_context(ctx: VADriverContextP, context: VAContextID) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let Some(c) = st.contexts.remove(&context) else {
        return VA_STATUS_ERROR_INVALID_CONTEXT;
    };
    st.surface_pending_ctx.retain(|_, &mut cid| cid != context);
    if let Some(sid) = c.host_session_id {
        let msg = if c.is_encode {
            VideoCodecMsg::EncodeDestroy { session_id: sid }
        } else {
            VideoCodecMsg::DecodeDestroy { session_id: sid }
        };
        let _ = st.client.rpc(&msg);
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_create_buffer(
    ctx: VADriverContextP,
    _context: VAContextID,
    type_: VABufferType,
    size: c_uint,
    num_elements: c_uint,
    data: *mut c_void,
    buf_id: *mut VABufferID,
) -> VAStatus {
    if buf_id.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(total) = (size as usize).checked_mul(num_elements.max(1) as usize) else {
        return VA_STATUS_ERROR_ALLOCATION_FAILED;
    };
    if total > MAX_CODEC_FRAME_BYTES {
        return VA_STATUS_ERROR_ALLOCATION_FAILED;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let mut vec = vec![0u8; total];
    if !data.is_null() && total > 0 {
        unsafe { ptr::copy_nonoverlapping(data.cast::<u8>(), vec.as_mut_ptr(), total) };
    }
    let id = st.alloc_id();
    st.buffers.insert(
        id,
        Buffer {
            buf_type: type_,
            size,
            num_elements: num_elements.max(1),
            data: vec,
            coded: None,
            derived_surface: None,
        },
    );
    unsafe { *buf_id = id };
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_buffer_set_num_elements(
    ctx: VADriverContextP,
    buf_id: VABufferID,
    num_elements: c_uint,
) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let Some(buf) = st.buffers.get_mut(&buf_id) else {
        return VA_STATUS_ERROR_INVALID_BUFFER;
    };
    let Some(req_bytes) = (buf.size as usize).checked_mul(num_elements as usize) else {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    };
    if req_bytes > buf.data.len() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    buf.num_elements = num_elements;
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_map_buffer(
    ctx: VADriverContextP,
    buf_id: VABufferID,
    pbuf: *mut *mut c_void,
) -> VAStatus {
    if pbuf.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let derived_surface = match st.buffers.get(&buf_id) {
        Some(b) => b.derived_surface,
        None => return VA_STATUS_ERROR_INVALID_BUFFER,
    };
    if let Some(surf_id) = derived_surface {
        let Some(surf) = st.surfaces.get_mut(&surf_id) else {
            return VA_STATUS_ERROR_INVALID_SURFACE;
        };
        unsafe { *pbuf = surf.backing.as_mut_slice().as_mut_ptr().cast::<c_void>() };
        return VA_STATUS_SUCCESS;
    }
    let Some(buf) = st.buffers.get_mut(&buf_id) else {
        return VA_STATUS_ERROR_INVALID_BUFFER;
    };
    if buf.buf_type == VA_ENC_CODED_BUFFER_TYPE {
        if let Some(ref mut coded) = buf.coded {
            coded.segment.buf = if coded.data.is_empty() {
                ptr::null_mut()
            } else {
                coded.data.as_mut_ptr().cast::<c_void>()
            };
            unsafe { *pbuf = (&raw mut *coded.segment).cast::<c_void>() };
            return VA_STATUS_SUCCESS;
        }
        // Empty coded buffer before encode finishes
        let seg = Box::new(VACodedBufferSegment {
            size: 0,
            bit_offset: 0,
            status: 0,
            reserved: 0,
            buf: ptr::null_mut(),
            next: ptr::null_mut(),
            va_reserved: [0; 4],
        });
        buf.coded = Some(CodedOutput {
            segment: seg,
            data: Vec::new(),
        });
        if let Some(ref mut coded) = buf.coded {
            unsafe { *pbuf = (&raw mut *coded.segment).cast::<c_void>() };
        }
        return VA_STATUS_SUCCESS;
    }
    unsafe { *pbuf = buf.data.as_mut_ptr().cast::<c_void>() };
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_map_buffer2(
    ctx: VADriverContextP,
    buf_id: VABufferID,
    pbuf: *mut *mut c_void,
    _flags: u32,
) -> VAStatus {
    unsafe { va_map_buffer(ctx, buf_id, pbuf) }
}

unsafe extern "C" fn va_unmap_buffer(ctx: VADriverContextP, buf_id: VABufferID) -> VAStatus {
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if st.buffers.contains_key(&buf_id) {
        VA_STATUS_SUCCESS
    } else {
        VA_STATUS_ERROR_INVALID_BUFFER
    }
}

unsafe extern "C" fn va_destroy_buffer(ctx: VADriverContextP, buffer_id: VABufferID) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if st.buffers.remove(&buffer_id).is_some() {
        VA_STATUS_SUCCESS
    } else {
        VA_STATUS_ERROR_INVALID_BUFFER
    }
}

unsafe extern "C" fn va_begin_picture(
    ctx: VADriverContextP,
    context: VAContextID,
    render_target: VASurfaceID,
) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if !st.surfaces.contains_key(&render_target) {
        return VA_STATUS_ERROR_INVALID_SURFACE;
    }
    let Some(c) = st.contexts.get_mut(&context) else {
        return VA_STATUS_ERROR_INVALID_CONTEXT;
    };
    c.pending = Some(PendingPicture {
        render_target,
        buffers: Vec::new(),
    });
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_render_picture(
    ctx: VADriverContextP,
    context: VAContextID,
    buffers: *mut VABufferID,
    num_buffers: c_int,
) -> VAStatus {
    if num_buffers < 0 || (num_buffers > 0 && buffers.is_null()) {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let Some(c) = st.contexts.get_mut(&context) else {
        return VA_STATUS_ERROR_INVALID_CONTEXT;
    };
    let Some(ref mut pending) = c.pending else {
        return VA_STATUS_ERROR_OPERATION_FAILED;
    };
    for i in 0..(num_buffers as usize) {
        pending.buffers.push(unsafe { *buffers.add(i) });
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_end_picture(ctx: VADriverContextP, context: VAContextID) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let is_encode = match st.contexts.get(&context) {
        Some(c) => c.is_encode,
        None => return VA_STATUS_ERROR_INVALID_CONTEXT,
    };
    if is_encode {
        st.end_picture_encode(context)
    } else {
        st.end_picture_decode(context)
    }
}

unsafe extern "C" fn va_sync_surface(
    ctx: VADriverContextP,
    render_target: VASurfaceID,
) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if !st.surfaces.contains_key(&render_target) {
        return VA_STATUS_ERROR_INVALID_SURFACE;
    }
    st.flush_surface_if_pending(render_target);
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_sync_surface2(
    ctx: VADriverContextP,
    surface: VASurfaceID,
    _timeout_ns: u64,
) -> VAStatus {
    unsafe { va_sync_surface(ctx, surface) }
}

unsafe extern "C" fn va_sync_buffer(
    ctx: VADriverContextP,
    buf_id: VABufferID,
    _timeout_ns: u64,
) -> VAStatus {
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if st.buffers.contains_key(&buf_id) {
        VA_STATUS_SUCCESS
    } else {
        VA_STATUS_ERROR_INVALID_BUFFER
    }
}

unsafe extern "C" fn va_query_surface_status(
    ctx: VADriverContextP,
    render_target: VASurfaceID,
    status: *mut VASurfaceStatus,
) -> VAStatus {
    if status.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    if !st.surfaces.contains_key(&render_target) {
        return VA_STATUS_ERROR_INVALID_SURFACE;
    }
    unsafe { *status = VA_SURFACE_READY };
    VA_STATUS_SUCCESS
}

fn nv12_image_format() -> VAImageFormat {
    VAImageFormat {
        fourcc: VA_FOURCC_NV12,
        byte_order: VA_LSB_FIRST,
        bits_per_pixel: 12,
        ..VAImageFormat::default()
    }
}

fn bgra_image_format() -> VAImageFormat {
    VAImageFormat {
        fourcc: VA_FOURCC_BGRA,
        byte_order: VA_LSB_FIRST,
        bits_per_pixel: 32,
        depth: 32,
        red_mask: 0x00ff_0000,
        green_mask: 0x0000_ff00,
        blue_mask: 0x0000_00ff,
        alpha_mask: 0xff00_0000,
        ..VAImageFormat::default()
    }
}

unsafe extern "C" fn va_query_image_formats(
    _ctx: VADriverContextP,
    format_list: *mut VAImageFormat,
    num_formats: *mut c_int,
) -> VAStatus {
    if format_list.is_null() || num_formats.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    unsafe {
        *format_list.add(0) = nv12_image_format();
        *format_list.add(1) = bgra_image_format();
        *num_formats = 2;
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_create_image(
    ctx: VADriverContextP,
    format: *mut VAImageFormat,
    width: c_int,
    height: c_int,
    image: *mut VAImage,
) -> VAStatus {
    if format.is_null() || image.is_null() || width <= 0 || height <= 0 {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let fmt = unsafe { *format };
    let w = width as u32;
    let h = height as u32;
    if w > MAX_CODEC_DIM || h > MAX_CODEC_DIM {
        return VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED;
    }
    let aligned_w = (w + 1) & !1;
    let aligned_h = (h + 1) & !1;

    let (num_planes, pitches, offsets, data_size, resolved_fmt) = if fmt.fourcc == VA_FOURCC_BGRA {
        let Some(stride) = aligned_w.checked_mul(4) else {
            return VA_STATUS_ERROR_ALLOCATION_FAILED;
        };
        let Some(total) = stride.checked_mul(aligned_h) else {
            return VA_STATUS_ERROR_ALLOCATION_FAILED;
        };
        (1, [stride, 0, 0], [0, 0, 0], total, bgra_image_format())
    } else if fmt.fourcc == VA_FOURCC_NV12 {
        let stride = aligned_w;
        let Some(uv_off) = stride.checked_mul(aligned_h) else {
            return VA_STATUS_ERROR_ALLOCATION_FAILED;
        };
        let Some(uv_sz) = stride.checked_mul(aligned_h / 2) else {
            return VA_STATUS_ERROR_ALLOCATION_FAILED;
        };
        let Some(total) = uv_off.checked_add(uv_sz) else {
            return VA_STATUS_ERROR_ALLOCATION_FAILED;
        };
        (
            2,
            [stride, stride, 0],
            [0, uv_off, 0],
            total,
            nv12_image_format(),
        )
    } else {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    };
    if (data_size as usize) > MAX_CODEC_FRAME_BYTES {
        return VA_STATUS_ERROR_ALLOCATION_FAILED;
    }

    let buf_id = st.alloc_id();
    st.buffers.insert(
        buf_id,
        Buffer {
            buf_type: VA_IMAGE_BUFFER_TYPE,
            size: data_size,
            num_elements: 1,
            data: vec![0u8; data_size as usize],
            coded: None,
            derived_surface: None,
        },
    );
    let img_id = st.alloc_id();
    st.images.insert(
        img_id,
        Image {
            buf_id,
            width: w,
            height: h,
            fourcc: resolved_fmt.fourcc,
            pitches,
            offsets,
            derived_surface: None,
        },
    );
    unsafe {
        *image = VAImage {
            image_id: img_id,
            format: resolved_fmt,
            buf: buf_id,
            width: w as u16,
            height: h as u16,
            data_size,
            num_planes,
            pitches,
            offsets,
            ..VAImage::default()
        };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_derive_image(
    ctx: VADriverContextP,
    surface: VASurfaceID,
    image: *mut VAImage,
) -> VAStatus {
    if image.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    st.flush_surface_if_pending(surface);
    let (w, h, fourcc, stride, uv_offset, uv_stride, size) = match st.surfaces.get(&surface) {
        Some(s) => (
            s.width,
            s.height,
            s.fourcc,
            s.stride,
            s.uv_offset,
            s.uv_stride,
            s.backing.size() as u32,
        ),
        None => return VA_STATUS_ERROR_INVALID_SURFACE,
    };

    let (num_planes, pitches, offsets, fmt) = if fourcc == VA_FOURCC_BGRA {
        (1, [stride, 0, 0], [0, 0, 0], bgra_image_format())
    } else {
        (
            2,
            [stride, uv_stride, 0],
            [0, uv_offset, 0],
            nv12_image_format(),
        )
    };

    let buf_id = st.alloc_id();
    st.buffers.insert(
        buf_id,
        Buffer {
            buf_type: VA_IMAGE_BUFFER_TYPE,
            size,
            num_elements: 1,
            data: Vec::new(),
            coded: None,
            derived_surface: Some(surface),
        },
    );
    let img_id = st.alloc_id();
    st.images.insert(
        img_id,
        Image {
            buf_id,
            width: w,
            height: h,
            fourcc,
            pitches,
            offsets,
            derived_surface: Some(surface),
        },
    );
    unsafe {
        *image = VAImage {
            image_id: img_id,
            format: fmt,
            buf: buf_id,
            width: w as u16,
            height: h as u16,
            data_size: size,
            num_planes,
            pitches,
            offsets,
            ..VAImage::default()
        };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_destroy_image(ctx: VADriverContextP, image: VAImageID) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let Some(img) = st.images.remove(&image) else {
        return VA_STATUS_ERROR_INVALID_IMAGE;
    };
    st.buffers.remove(&img.buf_id);
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_get_image(
    ctx: VADriverContextP,
    surface: VASurfaceID,
    _x: c_int,
    _y: c_int,
    _width: c_uint,
    _height: c_uint,
    image: VAImageID,
) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    st.flush_surface_if_pending(surface);
    let (img_buf_id, img_fourcc, derived) = match st.images.get(&image) {
        Some(img) => (img.buf_id, img.fourcc, img.derived_surface),
        None => return VA_STATUS_ERROR_INVALID_IMAGE,
    };
    if derived == Some(surface) {
        return VA_STATUS_SUCCESS;
    }
    let src_bytes = match st.surfaces.get(&surface) {
        Some(s) if s.fourcc == img_fourcc => s.backing.as_slice().to_vec(),
        Some(_) => return VA_STATUS_ERROR_OPERATION_FAILED,
        None => return VA_STATUS_ERROR_INVALID_SURFACE,
    };
    let Some(dst_buf) = st.buffers.get_mut(&img_buf_id) else {
        return VA_STATUS_ERROR_INVALID_BUFFER;
    };
    let n = dst_buf.data.len().min(src_bytes.len());
    dst_buf.data[..n].copy_from_slice(&src_bytes[..n]);
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_put_image(
    ctx: VADriverContextP,
    surface: VASurfaceID,
    image: VAImageID,
    _src_x: c_int,
    _src_y: c_int,
    _src_width: c_uint,
    _src_height: c_uint,
    _dest_x: c_int,
    _dest_y: c_int,
    _dest_width: c_uint,
    _dest_height: c_uint,
) -> VAStatus {
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let (img_buf_id, img_fourcc, img_w, img_h, img_pitches, img_offsets) =
        match st.images.get(&image) {
            Some(img) => (
                img.buf_id,
                img.fourcc,
                img.width,
                img.height,
                img.pitches,
                img.offsets,
            ),
            None => return VA_STATUS_ERROR_INVALID_IMAGE,
        };
    let src_bytes = match st.buffers.get(&img_buf_id) {
        Some(b) => b.data.clone(),
        None => return VA_STATUS_ERROR_INVALID_BUFFER,
    };
    let Some(surf) = st.surfaces.get_mut(&surface) else {
        return VA_STATUS_ERROR_INVALID_SURFACE;
    };
    let out_pf = if img_fourcc == VA_FOURCC_BGRA {
        PIXFMT_BGRA32
    } else {
        PIXFMT_NV12
    };
    surf.write_decoded_frame(
        img_w,
        img_h,
        img_pitches[0],
        img_offsets[1],
        img_pitches[1],
        out_pf,
        &src_bytes,
    );
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_export_surface_handle(
    ctx: VADriverContextP,
    surface_id: VASurfaceID,
    mem_type: u32,
    flags: u32,
    descriptor: *mut c_void,
) -> VAStatus {
    if descriptor.is_null() {
        return VA_STATUS_ERROR_INVALID_PARAMETER;
    }
    if mem_type != VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 {
        return VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;
    }
    let Some(mut st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    st.flush_surface_if_pending(surface_id);
    let Some(surf) = st.surfaces.get(&surface_id) else {
        return VA_STATUS_ERROR_INVALID_SURFACE;
    };
    let desc = unsafe { &mut *(descriptor.cast::<VADRMPRIMESurfaceDescriptor>()) };
    surf.backing.export_drm_prime_2(
        surf.fourcc,
        surf.width,
        surf.height,
        surf.stride,
        surf.uv_offset,
        surf.uv_stride,
        flags,
        desc,
    )
}

unsafe extern "C" fn va_buffer_info(
    ctx: VADriverContextP,
    buf_id: VABufferID,
    type_: *mut VABufferType,
    size: *mut c_uint,
    num_elements: *mut c_uint,
) -> VAStatus {
    let Some(st) = (unsafe { lock_state(ctx) }) else {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    };
    let Some(buf) = st.buffers.get(&buf_id) else {
        return VA_STATUS_ERROR_INVALID_BUFFER;
    };
    if !type_.is_null() {
        unsafe { *type_ = buf.buf_type };
    }
    if !size.is_null() {
        unsafe { *size = buf.size };
    }
    if !num_elements.is_null() {
        unsafe { *num_elements = buf.num_elements };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_query_subpicture_formats(
    _ctx: VADriverContextP,
    _format_list: *mut VAImageFormat,
    _flags: *mut c_uint,
    num_formats: *mut c_uint,
) -> VAStatus {
    if !num_formats.is_null() {
        unsafe { *num_formats = 0 };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_query_display_attributes(
    _ctx: VADriverContextP,
    _attr_list: *mut VADisplayAttribute,
    num_attributes: *mut c_int,
) -> VAStatus {
    if !num_attributes.is_null() {
        unsafe { *num_attributes = 0 };
    }
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_get_display_attributes(
    _ctx: VADriverContextP,
    _attr_list: *mut VADisplayAttribute,
    _num_attributes: c_int,
) -> VAStatus {
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_set_display_attributes(
    _ctx: VADriverContextP,
    _attr_list: *mut VADisplayAttribute,
    _num_attributes: c_int,
) -> VAStatus {
    VA_STATUS_SUCCESS
}

unsafe extern "C" fn va_put_surface_unimpl(
    _ctx: VADriverContextP,
    _surface: VASurfaceID,
    _draw: *mut c_void,
    _srcx: c_short,
    _srcy: c_short,
    _srcw: c_ushort,
    _srch: c_ushort,
    _destx: c_short,
    _desty: c_short,
    _destw: c_ushort,
    _desth: c_ushort,
    _cliprects: *mut VARectangle,
    _number_cliprects: c_uint,
    _flags: c_uint,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_query_surface_error_unimpl(
    _ctx: VADriverContextP,
    _render_target: VASurfaceID,
    _error_status: VAStatus,
    _error_info: *mut *mut c_void,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_set_image_palette_unimpl(
    _ctx: VADriverContextP,
    _image: VAImageID,
    _palette: *mut u8,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_create_subpicture_unimpl(
    _ctx: VADriverContextP,
    _image: VAImageID,
    _subpicture: *mut VASubpictureID,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_destroy_subpicture_unimpl(
    _ctx: VADriverContextP,
    _subpicture: VASubpictureID,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_set_subpicture_image_unimpl(
    _ctx: VADriverContextP,
    _subpicture: VASubpictureID,
    _image: VAImageID,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_set_subpicture_chromakey_unimpl(
    _ctx: VADriverContextP,
    _subpicture: VASubpictureID,
    _chromakey_min: c_uint,
    _chromakey_max: c_uint,
    _chromakey_mask: c_uint,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_set_subpicture_global_alpha_unimpl(
    _ctx: VADriverContextP,
    _subpicture: VASubpictureID,
    _global_alpha: f32,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_associate_subpicture_unimpl(
    _ctx: VADriverContextP,
    _subpicture: VASubpictureID,
    _target_surfaces: *mut VASurfaceID,
    _num_surfaces: c_int,
    _src_x: c_short,
    _src_y: c_short,
    _src_width: c_ushort,
    _src_height: c_ushort,
    _dest_x: c_short,
    _dest_y: c_short,
    _dest_width: c_ushort,
    _dest_height: c_ushort,
    _flags: c_uint,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_deassociate_subpicture_unimpl(
    _ctx: VADriverContextP,
    _subpicture: VASubpictureID,
    _target_surfaces: *mut VASurfaceID,
    _num_surfaces: c_int,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_lock_surface_unimpl(
    _ctx: VADriverContextP,
    _surface: VASurfaceID,
    _fourcc: *mut c_uint,
    _luma_stride: *mut c_uint,
    _chroma_u_stride: *mut c_uint,
    _chroma_v_stride: *mut c_uint,
    _luma_offset: *mut c_uint,
    _chroma_u_offset: *mut c_uint,
    _chroma_v_offset: *mut c_uint,
    _buffer_name: *mut c_uint,
    _buffer: *mut *mut c_void,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_unlock_surface_unimpl(
    _ctx: VADriverContextP,
    _surface: VASurfaceID,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_acquire_buffer_handle_unimpl(
    _ctx: VADriverContextP,
    _buf_id: VABufferID,
    _buf_info: *mut VABufferInfo,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_release_buffer_handle_unimpl(
    _ctx: VADriverContextP,
    _buf_id: VABufferID,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

unsafe extern "C" fn va_create_mf_context_unimpl(
    _ctx: VADriverContextP,
    _mfe_context: *mut VAMFContextID,
) -> VAStatus {
    VA_STATUS_ERROR_UNIMPLEMENTED
}

// ---------------------------------------------------------------------------
// Driver Initialization
// ---------------------------------------------------------------------------

/// Initialize the RSL VA-API driver context.
///
/// Connects to the host `vsock:20005` video codec bridge (or `RSL_VIDEO_CODEC_SOCK`)
/// and queries hardware codec capabilities. Fails gracefully with
/// `VA_STATUS_ERROR_OPERATION_FAILED` if no hardware decode/encode backend is available,
/// allowing Linux apps to fall back cleanly to software codecs.
///
/// # Safety
/// `ctx` must be a valid non-null `VADriverContextP` allocated by `libva`.
pub unsafe fn va_driver_init(ctx: VADriverContextP) -> VAStatus {
    if ctx.is_null() {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    }
    let vtable = unsafe { (*ctx).vtable };
    if vtable.is_null() {
        return VA_STATUS_ERROR_INVALID_DISPLAY;
    }

    let Ok(mut client) = CodecClient::connect() else {
        return VA_STATUS_ERROR_OPERATION_FAILED;
    };
    let Ok(caps) = client.query_caps() else {
        return VA_STATUS_ERROR_OPERATION_FAILED;
    };

    let allow_sw = std::env::var("RSL_VAAPI_ALLOW_SW")
        .map(|v| v == "1")
        .unwrap_or(false);
    if !allow_sw && caps.hw_decode_backend == 0 && caps.hw_encode_backend == 0 {
        return VA_STATUS_ERROR_OPERATION_FAILED;
    }

    let drm_fd = unsafe {
        if ((*ctx).display_type & VA_DISPLAY_MAJOR_MASK) == VA_DISPLAY_DRM
            && !(*ctx).drm_state.is_null()
        {
            let ds = &*((*ctx).drm_state.cast::<drm_state>());
            if ds.fd >= 0 { Some(ds.fd) } else { None }
        } else {
            None
        }
    };

    let state = DriverState::new(client, caps, drm_fd);
    let max_profiles = state.supported_profiles().len().max(1) as c_int;

    unsafe {
        (*ctx).version_major = 1;
        (*ctx).version_minor = 22;
        (*ctx).max_profiles = max_profiles;
        (*ctx).max_entrypoints = 3;
        (*ctx).max_attributes = 8;
        (*ctx).max_image_formats = 2;
        (*ctx).max_subpic_formats = 1;
        (*ctx).max_display_attributes = 1;
        (*ctx).str_vendor = VENDOR_STRING.as_ptr();
        (*ctx).pDriverData = Box::into_raw(Box::new(Mutex::new(state))).cast::<c_void>();

        let vt = &mut *vtable;
        vt.vaTerminate = Some(va_terminate);
        vt.vaQueryConfigProfiles = Some(va_query_config_profiles);
        vt.vaQueryConfigEntrypoints = Some(va_query_config_entrypoints);
        vt.vaGetConfigAttributes = Some(va_get_config_attributes);
        vt.vaCreateConfig = Some(va_create_config);
        vt.vaDestroyConfig = Some(va_destroy_config);
        vt.vaQueryConfigAttributes = Some(va_query_config_attributes);
        vt.vaCreateSurfaces = Some(va_create_surfaces);
        vt.vaCreateSurfaces2 = Some(va_create_surfaces2);
        vt.vaDestroySurfaces = Some(va_destroy_surfaces);
        vt.vaQuerySurfaceAttributes = Some(va_query_surface_attributes);
        vt.vaCreateContext = Some(va_create_context);
        vt.vaDestroyContext = Some(va_destroy_context);
        vt.vaCreateBuffer = Some(va_create_buffer);
        vt.vaBufferSetNumElements = Some(va_buffer_set_num_elements);
        vt.vaMapBuffer = Some(va_map_buffer);
        vt.vaMapBuffer2 = Some(va_map_buffer2);
        vt.vaUnmapBuffer = Some(va_unmap_buffer);
        vt.vaDestroyBuffer = Some(va_destroy_buffer);
        vt.vaBeginPicture = Some(va_begin_picture);
        vt.vaRenderPicture = Some(va_render_picture);
        vt.vaEndPicture = Some(va_end_picture);
        vt.vaSyncSurface = Some(va_sync_surface);
        vt.vaSyncSurface2 = Some(va_sync_surface2);
        vt.vaSyncBuffer = Some(va_sync_buffer);
        vt.vaQuerySurfaceStatus = Some(va_query_surface_status);
        vt.vaQuerySurfaceError = Some(va_query_surface_error_unimpl);
        vt.vaPutSurface = Some(va_put_surface_unimpl);
        vt.vaQueryImageFormats = Some(va_query_image_formats);
        vt.vaCreateImage = Some(va_create_image);
        vt.vaDeriveImage = Some(va_derive_image);
        vt.vaDestroyImage = Some(va_destroy_image);
        vt.vaSetImagePalette = Some(va_set_image_palette_unimpl);
        vt.vaGetImage = Some(va_get_image);
        vt.vaPutImage = Some(va_put_image);
        vt.vaQuerySubpictureFormats = Some(va_query_subpicture_formats);
        vt.vaCreateSubpicture = Some(va_create_subpicture_unimpl);
        vt.vaDestroySubpicture = Some(va_destroy_subpicture_unimpl);
        vt.vaSetSubpictureImage = Some(va_set_subpicture_image_unimpl);
        vt.vaSetSubpictureChromakey = Some(va_set_subpicture_chromakey_unimpl);
        vt.vaSetSubpictureGlobalAlpha = Some(va_set_subpicture_global_alpha_unimpl);
        vt.vaAssociateSubpicture = Some(va_associate_subpicture_unimpl);
        vt.vaDeassociateSubpicture = Some(va_deassociate_subpicture_unimpl);
        vt.vaQueryDisplayAttributes = Some(va_query_display_attributes);
        vt.vaGetDisplayAttributes = Some(va_get_display_attributes);
        vt.vaSetDisplayAttributes = Some(va_set_display_attributes);
        vt.vaBufferInfo = Some(va_buffer_info);
        vt.vaLockSurface = Some(va_lock_surface_unimpl);
        vt.vaUnlockSurface = Some(va_unlock_surface_unimpl);
        vt.vaAcquireBufferHandle = Some(va_acquire_buffer_handle_unimpl);
        vt.vaReleaseBufferHandle = Some(va_release_buffer_handle_unimpl);
        vt.vaCreateMFContext = Some(va_create_mf_context_unimpl);
        vt.vaExportSurfaceHandle = Some(va_export_surface_handle);
    }

    VA_STATUS_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use rsl_proto::video_codec::{
        DECODE_STATUS_NEED_MORE_DATA, read_codec_msg, write_codec_msg,
    };

    use crate::transport::ENV_VIDEO_CODEC_SOCK;
    use crate::va_abi::{
        DRM_FORMAT_GR88, DRM_FORMAT_R8, VA_EXPORT_SURFACE_READ_ONLY,
        VA_EXPORT_SURFACE_SEPARATE_LAYERS, VADriverContext, VADriverVTable, VAPictureH264,
    };

    /// Serialize tests that mutate process-wide `RSL_VIDEO_CODEC_SOCK`.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_sock_path(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("rsl-vaapi-test-{}-{tag}.sock", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn spawn_mock_bridge<F>(sock: PathBuf, handler: F) -> (Arc<AtomicBool>, thread::JoinHandle<()>)
    where
        F: Fn(VideoCodecMsg) -> VideoCodecMsg + Send + 'static,
    {
        let listener = UnixListener::bind(&sock).expect("bind mock bridge");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                while !stop_c.load(Ordering::Acquire) {
                    let Ok(Some(req)) = read_codec_msg(&mut stream) else {
                        break;
                    };
                    let rsp = handler(req);
                    if write_codec_msg(&mut stream, &rsp).is_err() {
                        break;
                    }
                }
            }
            let _ = std::fs::remove_file(&sock);
        });
        (stop, handle)
    }

    fn hw_caps() -> VideoCodecCaps {
        VideoCodecCaps {
            hw_decode_backend: 1,
            decode_codec_mask: (1 << CODEC_H264) | (1 << CODEC_VP9),
            decode_max_width: 3840,
            decode_max_height: 2160,
            decode_pixfmt_mask: (1 << PIXFMT_NV12) | (1 << PIXFMT_BGRA32),
            decode_flags: 0,
            decode_driver: "mock-venus-hw".into(),
            hw_encode_backend: 1,
            encode_codec_mask: 1 << CODEC_H264,
            encode_max_width: 3840,
            encode_max_height: 2160,
            encode_pixfmt_mask: 1 << PIXFMT_NV12,
            encode_flags: 0,
            encode_driver: "mock-venus-hw".into(),
        }
    }

    fn make_ctx() -> (Box<VADriverContext>, Box<VADriverVTable>) {
        let mut vt: Box<VADriverVTable> = unsafe { Box::new(std::mem::zeroed()) };
        let mut ctx: Box<VADriverContext> = unsafe { Box::new(std::mem::zeroed()) };
        ctx.vtable = &raw mut *vt;
        (ctx, vt)
    }

    #[test]
    fn test_driver_rejects_sw_only_host() {
        let _guard = ENV_LOCK.lock().unwrap();
        let sock = temp_sock_path("sw-reject");
        let (stop, handle) = spawn_mock_bridge(sock.clone(), |req| match req {
            VideoCodecMsg::QueryCaps => {
                let mut c = hw_caps();
                c.hw_decode_backend = 0;
                c.hw_encode_backend = 0;
                VideoCodecMsg::CapsRsp(c)
            }
            _ => VideoCodecMsg::Ok,
        });

        unsafe { std::env::set_var(ENV_VIDEO_CODEC_SOCK, &sock) };
        let (mut ctx, _vt) = make_ctx();
        let st = unsafe { va_driver_init(&raw mut *ctx) };
        unsafe { std::env::remove_var(ENV_VIDEO_CODEC_SOCK) };
        stop.store(true, Ordering::Release);
        let _ = handle.join();

        assert_eq!(st, VA_STATUS_ERROR_OPERATION_FAILED);
        assert!(ctx.pDriverData.is_null());
    }

    #[test]
    fn test_h264_decode_reorder_export_and_encode_roundtrip() {
        let _guard = ENV_LOCK.lock().unwrap();
        let sock = temp_sock_path("full-rt");
        let pending_pts = Mutex::new(None::<i64>);
        let (stop, handle) = spawn_mock_bridge(sock.clone(), move |req| match req {
            VideoCodecMsg::QueryCaps => VideoCodecMsg::CapsRsp(hw_caps()),
            VideoCodecMsg::DecodeCreate { codec, .. } => {
                assert!(codec == CODEC_H264 || codec == CODEC_VP9);
                VideoCodecMsg::SessionCreated {
                    session_id: 42,
                    hw_active: 1,
                    negotiated_pixfmt: PIXFMT_NV12,
                }
            }
            VideoCodecMsg::DecodePacket {
                flags, pts, data, ..
            } => {
                let mut guard = pending_pts.lock().unwrap();
                if (flags & DECODE_FLAG_FLUSH) != 0 {
                    if let Some(p) = guard.take() {
                        let mut pixels = vec![0x77u8; 64 * 64 + 64 * 32];
                        pixels[0] = 0xAB;
                        return VideoCodecMsg::DecodedFrame {
                            status: DECODE_STATUS_FRAME_READY,
                            width: 64,
                            height: 64,
                            stride: 64,
                            uv_offset: 64 * 64,
                            uv_stride: 64,
                            out_pixfmt: PIXFMT_NV12,
                            scanout_token: 0,
                            pts: p,
                            interlaced: 0,
                            pixels,
                        };
                    }
                    return VideoCodecMsg::DecodedFrame {
                        status: DECODE_STATUS_NEED_MORE_DATA,
                        width: 0,
                        height: 0,
                        stride: 0,
                        uv_offset: 0,
                        uv_stride: 0,
                        out_pixfmt: PIXFMT_NV12,
                        scanout_token: 0,
                        pts: 0,
                        interlaced: 0,
                        pixels: Vec::new(),
                    };
                }
                // Verify Annex-B header on first H.264 packet
                assert!(!data.is_empty());
                if guard.is_none() {
                    // Simulate B-frame reordering: hold first frame until next packet / flush
                    *guard = Some(pts);
                    VideoCodecMsg::DecodedFrame {
                        status: DECODE_STATUS_NEED_MORE_DATA,
                        width: 0,
                        height: 0,
                        stride: 0,
                        uv_offset: 0,
                        uv_stride: 0,
                        out_pixfmt: PIXFMT_NV12,
                        scanout_token: 0,
                        pts: 0,
                        interlaced: 0,
                        pixels: Vec::new(),
                    }
                } else {
                    let prev = guard.replace(pts).unwrap();
                    let mut pixels = vec![0x55u8; 64 * 64 + 64 * 32];
                    pixels[0] = 0xCD;
                    VideoCodecMsg::DecodedFrame {
                        status: DECODE_STATUS_FRAME_READY,
                        width: 64,
                        height: 64,
                        stride: 64,
                        uv_offset: 64 * 64,
                        uv_stride: 64,
                        out_pixfmt: PIXFMT_NV12,
                        scanout_token: 0,
                        pts: prev,
                        interlaced: 0,
                        pixels,
                    }
                }
            }
            VideoCodecMsg::EncodeCreate { codec, .. } => {
                assert_eq!(codec, CODEC_H264);
                VideoCodecMsg::SessionCreated {
                    session_id: 99,
                    hw_active: 1,
                    negotiated_pixfmt: PIXFMT_NV12,
                }
            }
            VideoCodecMsg::EncodeFrame { pixels, pts, .. } => {
                assert!(!pixels.is_empty());
                VideoCodecMsg::EncodedPacket {
                    status: ENCODE_STATUS_PACKET_READY,
                    flags: ENCODE_FLAG_FORCE_IDR,
                    pts,
                    src_width: 64,
                    src_height: 64,
                    packet: vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xDE, 0xAD],
                }
            }
            VideoCodecMsg::DecodeDestroy { .. } | VideoCodecMsg::EncodeDestroy { .. } => {
                VideoCodecMsg::Ok
            }
            _ => VideoCodecMsg::Ok,
        });

        unsafe { std::env::set_var(ENV_VIDEO_CODEC_SOCK, &sock) };
        let (mut ctx, _vt) = make_ctx();
        let ctx_ptr = &raw mut *ctx;
        assert_eq!(unsafe { va_driver_init(ctx_ptr) }, VA_STATUS_SUCCESS);

        let vt = unsafe { &*ctx.vtable };
        let mut profiles = [0; 8];
        let mut nprof = 0;
        assert_eq!(
            unsafe { (vt.vaQueryConfigProfiles.unwrap())(ctx_ptr, profiles.as_mut_ptr(), &mut nprof) },
            VA_STATUS_SUCCESS
        );
        assert_eq!(nprof, 4);

        // Create H.264 decode config, 2 surfaces, context
        let mut dec_cfg = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateConfig.unwrap())(
                    ctx_ptr,
                    VA_PROFILE_H264_HIGH,
                    VA_ENTRYPOINT_VLD,
                    ptr::null_mut(),
                    0,
                    &mut dec_cfg,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut surfs = [0u32; 2];
        assert_eq!(
            unsafe {
                (vt.vaCreateSurfaces2.unwrap())(
                    ctx_ptr,
                    VA_RT_FORMAT_YUV420,
                    64,
                    64,
                    surfs.as_mut_ptr(),
                    2,
                    ptr::null_mut(),
                    0,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut dec_ctx = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateContext.unwrap())(
                    ctx_ptr,
                    dec_cfg,
                    64,
                    64,
                    0,
                    surfs.as_mut_ptr(),
                    2,
                    &mut dec_ctx,
                )
            },
            VA_STATUS_SUCCESS
        );

        // Submit frame 0 (reordered -> NEED_MORE_DATA)
        let mut pic = VAPictureParameterBufferH264 {
            CurrPic: VAPictureH264::default(),
            ReferenceFrames: [VAPictureH264::default(); 16],
            picture_width_in_mbs_minus1: 3,
            picture_height_in_mbs_minus1: 3,
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            num_ref_frames: 1,
            seq_fields: 1 | (1 << 4),
            num_slice_groups_minus1: 0,
            slice_group_map_type: 0,
            slice_group_change_rate_minus1: 0,
            pic_init_qp_minus26: 0,
            pic_init_qs_minus26: 0,
            chroma_qp_index_offset: 0,
            second_chroma_qp_index_offset: 0,
            pic_fields: 1,
            frame_num: 0,
            va_reserved: [0; 8],
        };
        let mut slice_data = [0x65u8, 0x88, 0x84, 0x21];
        let mut pic_buf = 0;
        let mut sd_buf = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    dec_ctx,
                    VA_PICTURE_PARAMETER_BUFFER_TYPE,
                    size_of::<VAPictureParameterBufferH264>() as u32,
                    1,
                    (&raw mut pic).cast::<c_void>(),
                    &mut pic_buf,
                )
            },
            VA_STATUS_SUCCESS
        );
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    dec_ctx,
                    VA_SLICE_DATA_BUFFER_TYPE,
                    slice_data.len() as u32,
                    1,
                    slice_data.as_mut_ptr().cast::<c_void>(),
                    &mut sd_buf,
                )
            },
            VA_STATUS_SUCCESS
        );

        let mut bufs = [pic_buf, sd_buf];
        assert_eq!(unsafe { (vt.vaBeginPicture.unwrap())(ctx_ptr, dec_ctx, surfs[0]) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaRenderPicture.unwrap())(ctx_ptr, dec_ctx, bufs.as_mut_ptr(), 2) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaEndPicture.unwrap())(ctx_ptr, dec_ctx) }, VA_STATUS_SUCCESS);

        // Submit frame 1 -> host returns frame 0's pixels with frame 0's pts!
        assert_eq!(unsafe { (vt.vaBeginPicture.unwrap())(ctx_ptr, dec_ctx, surfs[1]) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaRenderPicture.unwrap())(ctx_ptr, dec_ctx, bufs.as_mut_ptr(), 2) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaEndPicture.unwrap())(ctx_ptr, dec_ctx) }, VA_STATUS_SUCCESS);

        // Verify frame 0 landed on surfs[0] via vaDeriveImage
        let mut img0 = VAImage::default();
        assert_eq!(unsafe { (vt.vaDeriveImage.unwrap())(ctx_ptr, surfs[0], &mut img0) }, VA_STATUS_SUCCESS);
        let mut mapped: *mut c_void = ptr::null_mut();
        assert_eq!(unsafe { (vt.vaMapBuffer.unwrap())(ctx_ptr, img0.buf, &mut mapped) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { *(mapped.cast::<u8>()) }, 0xCD);
        assert_eq!(unsafe { (vt.vaUnmapBuffer.unwrap())(ctx_ptr, img0.buf) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaDestroyImage.unwrap())(ctx_ptr, img0.image_id) }, VA_STATUS_SUCCESS);

        // Sync surfs[1] -> triggers flush drain -> frame 1 (0xAB) lands on surfs[1]
        assert_eq!(unsafe { (vt.vaSyncSurface.unwrap())(ctx_ptr, surfs[1]) }, VA_STATUS_SUCCESS);
        let mut desc = VADRMPRIMESurfaceDescriptor::default();
        assert_eq!(
            unsafe {
                (vt.vaExportSurfaceHandle.unwrap())(
                    ctx_ptr,
                    surfs[1],
                    VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                    VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
                    (&raw mut desc).cast::<c_void>(),
                )
            },
            VA_STATUS_SUCCESS
        );
        assert_eq!(desc.num_layers, 2);
        assert_eq!(desc.layers[0].drm_format, DRM_FORMAT_R8);
        assert_eq!(desc.layers[1].drm_format, DRM_FORMAT_GR88);
        unsafe { libc::close(desc.objects[0].fd) };

        // H.264 Encode roundtrip
        let mut enc_cfg = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateConfig.unwrap())(
                    ctx_ptr,
                    VA_PROFILE_H264_HIGH,
                    VA_ENTRYPOINT_ENC_SLICE,
                    ptr::null_mut(),
                    0,
                    &mut enc_cfg,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut enc_ctx = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateContext.unwrap())(
                    ctx_ptr,
                    enc_cfg,
                    64,
                    64,
                    0,
                    surfs.as_mut_ptr(),
                    1,
                    &mut enc_ctx,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut coded_buf = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    enc_ctx,
                    VA_ENC_CODED_BUFFER_TYPE,
                    65536,
                    1,
                    ptr::null_mut(),
                    &mut coded_buf,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut enc_pic: VAEncPictureParameterBufferH264 = unsafe { std::mem::zeroed() };
        enc_pic.coded_buf = coded_buf;
        enc_pic.pic_fields = 1; // idr_pic_flag
        let mut enc_pic_buf = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    enc_ctx,
                    VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE,
                    size_of::<VAEncPictureParameterBufferH264>() as u32,
                    1,
                    (&raw mut enc_pic).cast::<c_void>(),
                    &mut enc_pic_buf,
                )
            },
            VA_STATUS_SUCCESS
        );
        assert_eq!(unsafe { (vt.vaBeginPicture.unwrap())(ctx_ptr, enc_ctx, surfs[0]) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaRenderPicture.unwrap())(ctx_ptr, enc_ctx, &mut enc_pic_buf, 1) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaEndPicture.unwrap())(ctx_ptr, enc_ctx) }, VA_STATUS_SUCCESS);

        let mut seg_ptr: *mut c_void = ptr::null_mut();
        assert_eq!(unsafe { (vt.vaMapBuffer.unwrap())(ctx_ptr, coded_buf, &mut seg_ptr) }, VA_STATUS_SUCCESS);
        let seg = unsafe { &*(seg_ptr.cast::<VACodedBufferSegment>()) };
        assert_eq!(seg.size, 7);
        let coded_slice = unsafe { std::slice::from_raw_parts(seg.buf.cast::<u8>(), seg.size as usize) };
        assert_eq!(coded_slice, &[0x00, 0x00, 0x00, 0x01, 0x65, 0xDE, 0xAD]);
        assert_eq!(unsafe { (vt.vaUnmapBuffer.unwrap())(ctx_ptr, coded_buf) }, VA_STATUS_SUCCESS);

        // Terminate cleanly
        assert_eq!(unsafe { (vt.vaTerminate.unwrap())(ctx_ptr) }, VA_STATUS_SUCCESS);
        unsafe { std::env::remove_var(ENV_VIDEO_CODEC_SOCK) };
        stop.store(true, Ordering::Release);
        let _ = handle.join();
    }

    #[test]
    fn test_vp9_decode_roundtrip() {
        let _guard = ENV_LOCK.lock().unwrap();
        let sock = temp_sock_path("vp9-rt");
        let (stop, handle) = spawn_mock_bridge(sock.clone(), |req| match req {
            VideoCodecMsg::QueryCaps => VideoCodecMsg::CapsRsp(hw_caps()),
            VideoCodecMsg::DecodeCreate { codec, .. } => {
                assert_eq!(codec, CODEC_VP9);
                VideoCodecMsg::SessionCreated {
                    session_id: 7,
                    hw_active: 1,
                    negotiated_pixfmt: PIXFMT_NV12,
                }
            }
            VideoCodecMsg::DecodePacket { data, pts, .. } => {
                assert_eq!(data, vec![0x82, 0x49, 0x83, 0x42]);
                let mut pixels = vec![0x33u8; 64 * 64 + 64 * 32];
                pixels[0] = 0x9E;
                VideoCodecMsg::DecodedFrame {
                    status: DECODE_STATUS_FRAME_READY,
                    width: 64,
                    height: 64,
                    stride: 64,
                    uv_offset: 64 * 64,
                    uv_stride: 64,
                    out_pixfmt: PIXFMT_NV12,
                    scanout_token: 0,
                    pts,
                    interlaced: 0,
                    pixels,
                }
            }
            _ => VideoCodecMsg::Ok,
        });

        unsafe { std::env::set_var(ENV_VIDEO_CODEC_SOCK, &sock) };
        let (mut ctx, _vt) = make_ctx();
        let ctx_ptr = &raw mut *ctx;
        assert_eq!(unsafe { va_driver_init(ctx_ptr) }, VA_STATUS_SUCCESS);
        let vt = unsafe { &*ctx.vtable };

        let mut cfg = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateConfig.unwrap())(
                    ctx_ptr,
                    VA_PROFILE_VP9_PROFILE0,
                    VA_ENTRYPOINT_VLD,
                    ptr::null_mut(),
                    0,
                    &mut cfg,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut surf = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateSurfaces2.unwrap())(
                    ctx_ptr,
                    VA_RT_FORMAT_YUV420,
                    64,
                    64,
                    &mut surf,
                    1,
                    ptr::null_mut(),
                    0,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut cctx = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateContext.unwrap())(
                    ctx_ptr,
                    cfg,
                    64,
                    64,
                    0,
                    &mut surf,
                    1,
                    &mut cctx,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut sp = VASliceParameterBufferVP9Prefix {
            slice_data_size: 4,
            slice_data_offset: 2,
            slice_data_flag: 0,
        };
        let mut sd = [0x00u8, 0x00, 0x82, 0x49, 0x83, 0x42];
        let mut sp_buf = 0;
        let mut sd_buf = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    cctx,
                    VA_SLICE_PARAMETER_BUFFER_TYPE,
                    size_of::<VASliceParameterBufferVP9Prefix>() as u32,
                    1,
                    (&raw mut sp).cast::<c_void>(),
                    &mut sp_buf,
                )
            },
            VA_STATUS_SUCCESS
        );
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    cctx,
                    VA_SLICE_DATA_BUFFER_TYPE,
                    sd.len() as u32,
                    1,
                    sd.as_mut_ptr().cast::<c_void>(),
                    &mut sd_buf,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut bufs = [sp_buf, sd_buf];
        assert_eq!(unsafe { (vt.vaBeginPicture.unwrap())(ctx_ptr, cctx, surf) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaRenderPicture.unwrap())(ctx_ptr, cctx, bufs.as_mut_ptr(), 2) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaEndPicture.unwrap())(ctx_ptr, cctx) }, VA_STATUS_SUCCESS);

        let mut img = VAImage::default();
        let mut fmt = nv12_image_format();
        assert_eq!(unsafe { (vt.vaCreateImage.unwrap())(ctx_ptr, &mut fmt, 64, 64, &mut img) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaGetImage.unwrap())(ctx_ptr, surf, 0, 0, 64, 64, img.image_id) }, VA_STATUS_SUCCESS);
        let mut mapped: *mut c_void = ptr::null_mut();
        assert_eq!(unsafe { (vt.vaMapBuffer.unwrap())(ctx_ptr, img.buf, &mut mapped) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { *(mapped.cast::<u8>()) }, 0x9E);
        assert_eq!(unsafe { (vt.vaUnmapBuffer.unwrap())(ctx_ptr, img.buf) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaDestroyImage.unwrap())(ctx_ptr, img.image_id) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaTerminate.unwrap())(ctx_ptr) }, VA_STATUS_SUCCESS);

        unsafe { std::env::remove_var(ENV_VIDEO_CODEC_SOCK) };
        stop.store(true, Ordering::Release);
        let _ = handle.join();
    }

    #[test]
    fn test_hevc_av1_and_zero_copy_scanout_decode() {
        let _guard = ENV_LOCK.lock().unwrap();
        let sock = temp_sock_path("hevc-av1-zc");
        let (stop, handle) = spawn_mock_bridge(sock.clone(), |req| match req {
            VideoCodecMsg::QueryCaps => {
                let mut c = hw_caps();
                c.decode_codec_mask |= (1 << CODEC_HEVC) | (1 << CODEC_AV1);
                c.decode_flags = DECODE_FLAG_EXPORT_SCANOUT;
                VideoCodecMsg::CapsRsp(c)
            }
            VideoCodecMsg::DecodeCreate { codec, .. } => {
                assert!(codec == CODEC_HEVC || codec == CODEC_AV1);
                VideoCodecMsg::SessionCreated {
                    session_id: codec + 100,
                    hw_active: 1,
                    negotiated_pixfmt: PIXFMT_NV12,
                }
            }
            VideoCodecMsg::DecodePacket {
                flags,
                pts,
                data,
                ..
            } => {
                assert_ne!(flags & DECODE_FLAG_EXPORT_SCANOUT, 0);
                assert!(!data.is_empty());
                VideoCodecMsg::DecodedFrame {
                    status: DECODE_STATUS_FRAME_READY,
                    width: 64,
                    height: 64,
                    stride: 64,
                    uv_offset: 64 * 64,
                    uv_stride: 64,
                    out_pixfmt: PIXFMT_NV12,
                    scanout_token: 0x8000_0042,
                    pts,
                    interlaced: 0,
                    pixels: Vec::new(), // Zero-readback: no pixels over vsock!
                }
            }
            _ => VideoCodecMsg::Ok,
        });

        unsafe { std::env::set_var(ENV_VIDEO_CODEC_SOCK, &sock) };
        let (mut ctx, _vt) = make_ctx();
        let ctx_ptr = &raw mut *ctx;
        assert_eq!(unsafe { va_driver_init(ctx_ptr) }, VA_STATUS_SUCCESS);
        let vt = unsafe { &*ctx.vtable };

        let mut profiles = [0; 16];
        let mut nprof = 0;
        assert_eq!(
            unsafe { (vt.vaQueryConfigProfiles.unwrap())(ctx_ptr, profiles.as_mut_ptr(), &mut nprof) },
            VA_STATUS_SUCCESS
        );
        let plist = &profiles[..(nprof as usize)];
        assert!(plist.contains(&VA_PROFILE_HEVC_MAIN));
        assert!(plist.contains(&VA_PROFILE_AV1_PROFILE0));

        // HEVC zero-copy decode
        let mut hcfg = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateConfig.unwrap())(
                    ctx_ptr,
                    VA_PROFILE_HEVC_MAIN,
                    VA_ENTRYPOINT_VLD,
                    ptr::null_mut(),
                    0,
                    &mut hcfg,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut surf = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateSurfaces2.unwrap())(
                    ctx_ptr,
                    VA_RT_FORMAT_YUV420,
                    64,
                    64,
                    &mut surf,
                    1,
                    ptr::null_mut(),
                    0,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut hctx = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateContext.unwrap())(ctx_ptr, hcfg, 64, 64, 0, &mut surf, 1, &mut hctx)
            },
            VA_STATUS_SUCCESS
        );
        let mut hpic: VAPictureParameterBufferHEVC = unsafe { std::mem::zeroed() };
        hpic.pic_width_in_luma_samples = 64;
        hpic.pic_height_in_luma_samples = 64;
        hpic.pic_fields = 1; // 4:2:0
        let mut hsd = [0x26u8, 0x01, 0xAF, 0x09];
        let mut b1 = 0;
        let mut b2 = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    hctx,
                    VA_PICTURE_PARAMETER_BUFFER_TYPE,
                    size_of::<VAPictureParameterBufferHEVC>() as u32,
                    1,
                    (&raw mut hpic).cast::<c_void>(),
                    &mut b1,
                )
            },
            VA_STATUS_SUCCESS
        );
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    hctx,
                    VA_SLICE_DATA_BUFFER_TYPE,
                    hsd.len() as u32,
                    1,
                    hsd.as_mut_ptr().cast::<c_void>(),
                    &mut b2,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut bufs = [b1, b2];
        assert_eq!(unsafe { (vt.vaBeginPicture.unwrap())(ctx_ptr, hctx, surf) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaRenderPicture.unwrap())(ctx_ptr, hctx, bufs.as_mut_ptr(), 2) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaEndPicture.unwrap())(ctx_ptr, hctx) }, VA_STATUS_SUCCESS);

        // Verify scanout_token was stored on the surface without requiring pixel readback
        {
            let st = unsafe { lock_state(ctx_ptr) }.unwrap();
            assert_eq!(st.surfaces.get(&surf).unwrap().scanout_token, Some(0x8000_0042));
        }

        // AV1 zero-copy decode
        let mut acfg = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateConfig.unwrap())(
                    ctx_ptr,
                    VA_PROFILE_AV1_PROFILE0,
                    VA_ENTRYPOINT_VLD,
                    ptr::null_mut(),
                    0,
                    &mut acfg,
                )
            },
            VA_STATUS_SUCCESS
        );
        let mut actx = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateContext.unwrap())(ctx_ptr, acfg, 64, 64, 0, &mut surf, 1, &mut actx)
            },
            VA_STATUS_SUCCESS
        );
        let mut asd = [0x0Au8, 0x0B, 0x00, 0x00];
        let mut abuf = 0;
        assert_eq!(
            unsafe {
                (vt.vaCreateBuffer.unwrap())(
                    ctx_ptr,
                    actx,
                    VA_SLICE_DATA_BUFFER_TYPE,
                    asd.len() as u32,
                    1,
                    asd.as_mut_ptr().cast::<c_void>(),
                    &mut abuf,
                )
            },
            VA_STATUS_SUCCESS
        );
        assert_eq!(unsafe { (vt.vaBeginPicture.unwrap())(ctx_ptr, actx, surf) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaRenderPicture.unwrap())(ctx_ptr, actx, &mut abuf, 1) }, VA_STATUS_SUCCESS);
        assert_eq!(unsafe { (vt.vaEndPicture.unwrap())(ctx_ptr, actx) }, VA_STATUS_SUCCESS);

        assert_eq!(unsafe { (vt.vaTerminate.unwrap())(ctx_ptr) }, VA_STATUS_SUCCESS);
        unsafe { std::env::remove_var(ENV_VIDEO_CODEC_SOCK) };
        stop.store(true, Ordering::Release);
        let _ = handle.join();
    }
}

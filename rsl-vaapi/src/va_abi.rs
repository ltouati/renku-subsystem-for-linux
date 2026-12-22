// SPDX-License-Identifier: MIT
//! C ABI definitions matching `intel/libva` 2.x (`va/va.h`, `va/va_backend.h`,
//! `va/va_drmcommon.h`, `va/va_dec_vp9.h`, `va/va_enc_h264.h`).

#![allow(non_camel_case_types, non_snake_case, dead_code, clippy::type_complexity)]

use std::ffi::{c_char, c_int, c_short, c_uint, c_ulong, c_ushort, c_void};

pub type VAStatus = c_int;
pub type VAGenericID = c_uint;
pub type VAConfigID = VAGenericID;
pub type VAContextID = VAGenericID;
pub type VASurfaceID = VAGenericID;
pub type VABufferID = VAGenericID;
pub type VAImageID = VAGenericID;
pub type VASubpictureID = VAGenericID;
pub type VAMFContextID = VAGenericID;
pub type VAProfile = c_int;
pub type VAEntrypoint = c_int;
pub type VABufferType = c_int;
pub type VASurfaceStatus = c_int;
pub type VAConfigAttribType = c_int;
pub type VASurfaceAttribType = c_int;
pub type VAGenericValueType = c_int;
pub type VADisplayAttribType = c_int;

pub const VA_INVALID_ID: VAGenericID = 0xffff_ffff;
pub const VA_INVALID_SURFACE: VASurfaceID = VA_INVALID_ID;

// Status codes
pub const VA_STATUS_SUCCESS: VAStatus = 0x0000_0000;
pub const VA_STATUS_ERROR_OPERATION_FAILED: VAStatus = 0x0000_0001;
pub const VA_STATUS_ERROR_ALLOCATION_FAILED: VAStatus = 0x0000_0002;
pub const VA_STATUS_ERROR_INVALID_DISPLAY: VAStatus = 0x0000_0003;
pub const VA_STATUS_ERROR_INVALID_CONFIG: VAStatus = 0x0000_0004;
pub const VA_STATUS_ERROR_INVALID_CONTEXT: VAStatus = 0x0000_0005;
pub const VA_STATUS_ERROR_INVALID_SURFACE: VAStatus = 0x0000_0006;
pub const VA_STATUS_ERROR_INVALID_BUFFER: VAStatus = 0x0000_0007;
pub const VA_STATUS_ERROR_INVALID_IMAGE: VAStatus = 0x0000_0008;
pub const VA_STATUS_ERROR_INVALID_SUBPICTURE: VAStatus = 0x0000_0009;
pub const VA_STATUS_ERROR_ATTR_NOT_SUPPORTED: VAStatus = 0x0000_000a;
pub const VA_STATUS_ERROR_MAX_NUM_EXCEEDED: VAStatus = 0x0000_000b;
pub const VA_STATUS_ERROR_UNSUPPORTED_PROFILE: VAStatus = 0x0000_000c;
pub const VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT: VAStatus = 0x0000_000d;
pub const VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT: VAStatus = 0x0000_000e;
pub const VA_STATUS_ERROR_UNSUPPORTED_BUFFERTYPE: VAStatus = 0x0000_000f;
pub const VA_STATUS_ERROR_SURFACE_BUSY: VAStatus = 0x0000_0010;
pub const VA_STATUS_ERROR_FLAG_NOT_SUPPORTED: VAStatus = 0x0000_0011;
pub const VA_STATUS_ERROR_INVALID_PARAMETER: VAStatus = 0x0000_0012;
pub const VA_STATUS_ERROR_RESOLUTION_NOT_SUPPORTED: VAStatus = 0x0000_0013;
pub const VA_STATUS_ERROR_UNIMPLEMENTED: VAStatus = 0x0000_0014;
pub const VA_STATUS_ERROR_INVALID_VALUE: VAStatus = 0x0000_0019;
pub const VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE: VAStatus = 0x0000_001a;
pub const VA_STATUS_ERROR_TIMEDOUT: VAStatus = 0x0000_0023;

// Profiles
pub const VA_PROFILE_H264_MAIN: VAProfile = 6;
pub const VA_PROFILE_H264_HIGH: VAProfile = 7;
pub const VA_PROFILE_H264_CONSTRAINED_BASELINE: VAProfile = 13;
pub const VA_PROFILE_HEVC_MAIN: VAProfile = 17;
pub const VA_PROFILE_HEVC_MAIN10: VAProfile = 18;
pub const VA_PROFILE_VP9_PROFILE0: VAProfile = 19;
pub const VA_PROFILE_AV1_PROFILE0: VAProfile = 32;

// Entrypoints
pub const VA_ENTRYPOINT_VLD: VAEntrypoint = 1;
pub const VA_ENTRYPOINT_ENC_SLICE: VAEntrypoint = 6;
pub const VA_ENTRYPOINT_ENC_SLICE_LP: VAEntrypoint = 8;

// Config attributes
pub const VA_CONFIG_ATTRIB_RT_FORMAT: VAConfigAttribType = 0;
pub const VA_CONFIG_ATTRIB_RATE_CONTROL: VAConfigAttribType = 5;
pub const VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS: VAConfigAttribType = 10;
pub const VA_CONFIG_ATTRIB_ENC_MAX_REF_FRAMES: VAConfigAttribType = 13;
pub const VA_ATTRIB_NOT_SUPPORTED: u32 = 0x8000_0000;

// RT formats
pub const VA_RT_FORMAT_YUV420: u32 = 0x0000_0001;
pub const VA_RT_FORMAT_RGB32: u32 = 0x0002_0000;

// Rate control modes
pub const VA_RC_CQP: u32 = 0x0000_0001;
pub const VA_RC_CBR: u32 = 0x0000_0002;
pub const VA_RC_VBR: u32 = 0x0000_0004;

// Surface status
pub const VA_SURFACE_RENDERING: VASurfaceStatus = 1;
pub const VA_SURFACE_DISPLAYING: VASurfaceStatus = 2;
pub const VA_SURFACE_READY: VASurfaceStatus = 4;

// Buffer types
pub const VA_PICTURE_PARAMETER_BUFFER_TYPE: VABufferType = 0;
pub const VA_IQ_MATRIX_BUFFER_TYPE: VABufferType = 1;
pub const VA_SLICE_PARAMETER_BUFFER_TYPE: VABufferType = 4;
pub const VA_SLICE_DATA_BUFFER_TYPE: VABufferType = 5;
pub const VA_IMAGE_BUFFER_TYPE: VABufferType = 10;
pub const VA_ENC_CODED_BUFFER_TYPE: VABufferType = 21;
pub const VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE: VABufferType = 22;
pub const VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE: VABufferType = 23;
pub const VA_ENC_SLICE_PARAMETER_BUFFER_TYPE: VABufferType = 24;
pub const VA_ENC_PACKED_HEADER_PARAMETER_BUFFER_TYPE: VABufferType = 25;
pub const VA_ENC_PACKED_HEADER_DATA_BUFFER_TYPE: VABufferType = 26;
pub const VA_ENC_MISC_PARAMETER_BUFFER_TYPE: VABufferType = 27;

// Surface attribute types & flags
pub const VA_SURFACE_ATTRIB_PIXEL_FORMAT: VASurfaceAttribType = 1;
pub const VA_SURFACE_ATTRIB_MIN_WIDTH: VASurfaceAttribType = 2;
pub const VA_SURFACE_ATTRIB_MAX_WIDTH: VASurfaceAttribType = 3;
pub const VA_SURFACE_ATTRIB_MIN_HEIGHT: VASurfaceAttribType = 4;
pub const VA_SURFACE_ATTRIB_MAX_HEIGHT: VASurfaceAttribType = 5;
pub const VA_SURFACE_ATTRIB_MEMORY_TYPE: VASurfaceAttribType = 6;
pub const VA_SURFACE_ATTRIB_EXTERNAL_BUFFER_DESCRIPTOR: VASurfaceAttribType = 7;
pub const VA_SURFACE_ATTRIB_USAGE_HINT: VASurfaceAttribType = 8;

pub const VA_SURFACE_ATTRIB_GETTABLE: u32 = 0x0000_0001;
pub const VA_SURFACE_ATTRIB_SETTABLE: u32 = 0x0000_0002;

pub const VA_GENERIC_VALUE_TYPE_INTEGER: VAGenericValueType = 1;
pub const VA_GENERIC_VALUE_TYPE_FLOAT: VAGenericValueType = 2;
pub const VA_GENERIC_VALUE_TYPE_POINTER: VAGenericValueType = 3;

// Surface memory types & export flags
pub const VA_SURFACE_ATTRIB_MEM_TYPE_VA: u32 = 0x0000_0001;
pub const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME: u32 = 0x2000_0000;
pub const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;

pub const VA_EXPORT_SURFACE_READ_ONLY: u32 = 0x0001;
pub const VA_EXPORT_SURFACE_WRITE_ONLY: u32 = 0x0002;
pub const VA_EXPORT_SURFACE_SEPARATE_LAYERS: u32 = 0x0004;
pub const VA_EXPORT_SURFACE_COMPOSED_LAYERS: u32 = 0x0008;

// FourCCs
pub const VA_FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
pub const VA_FOURCC_BGRA: u32 = u32::from_le_bytes(*b"BGRA");
pub const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub const DRM_FORMAT_R8: u32 = u32::from_le_bytes(*b"R8  ");
pub const DRM_FORMAT_GR88: u32 = u32::from_le_bytes(*b"GR88");
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

pub const VA_LSB_FIRST: u32 = 1;
pub const VA_DISPLAY_MAJOR_MASK: c_ulong = 0xf0;
pub const VA_DISPLAY_DRM: c_ulong = 0x30;

// Coded buffer status flags
pub const VA_CODED_BUF_STATUS_SINGLE_NALU: u32 = 0x1000_0000;

// Padding constants from va.h
pub const VA_PADDING_LOW: usize = 4;
pub const VA_PADDING_MEDIUM: usize = 8;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAConfigAttrib {
    pub type_: VAConfigAttribType,
    pub value: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union VAGenericValueUnion {
    pub i: i32,
    pub f: f32,
    pub p: *mut c_void,
    pub fn_: Option<unsafe extern "C" fn()>,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAGenericValue {
    pub type_: VAGenericValueType,
    pub value: VAGenericValueUnion,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VASurfaceAttrib {
    pub type_: VASurfaceAttribType,
    pub flags: u32,
    pub value: VAGenericValue,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAImageFormat {
    pub fourcc: u32,
    pub byte_order: u32,
    pub bits_per_pixel: u32,
    pub depth: u32,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub alpha_mask: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAImage {
    pub image_id: VAImageID,
    pub format: VAImageFormat,
    pub buf: VABufferID,
    pub width: u16,
    pub height: u16,
    pub data_size: u32,
    pub num_planes: u32,
    pub pitches: [u32; 3],
    pub offsets: [u32; 3],
    pub num_palette_entries: i32,
    pub entry_bytes: i32,
    pub component_order: [i8; 4],
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VACodedBufferSegment {
    pub size: u32,
    pub bit_offset: u32,
    pub status: u32,
    pub reserved: u32,
    pub buf: *mut c_void,
    pub next: *mut c_void,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VARectangle {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VADisplayAttribute {
    pub type_: VADisplayAttribType,
    pub min_value: i32,
    pub max_value: i32,
    pub value: i32,
    pub flags: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VABufferInfo {
    pub handle: usize,
    pub type_: u32,
    pub mem_type: u32,
    pub mem_size: usize,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct drm_state {
    pub fd: c_int,
    pub auth_type: c_int,
    pub va_reserved: [c_int; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VADRMPRIMEObject {
    pub fd: c_int,
    pub size: u32,
    pub drm_format_modifier: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VADRMPRIMELayer {
    pub drm_format: u32,
    pub num_planes: u32,
    pub object_index: [u32; 4],
    pub offset: [u32; 4],
    pub pitch: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VADRMPRIMESurfaceDescriptor {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub num_objects: u32,
    pub objects: [VADRMPRIMEObject; 4],
    pub num_layers: u32,
    pub layers: [VADRMPRIMELayer; 4],
}

// ---------------------------------------------------------------------------
// H.264 Decode Structs
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAPictureH264 {
    pub picture_id: VASurfaceID,
    pub frame_idx: u32,
    pub flags: u32,
    pub TopFieldOrderCnt: i32,
    pub BottomFieldOrderCnt: i32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VAPictureParameterBufferH264 {
    pub CurrPic: VAPictureH264,
    pub ReferenceFrames: [VAPictureH264; 16],
    pub picture_width_in_mbs_minus1: u16,
    pub picture_height_in_mbs_minus1: u16,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames: u8,
    pub seq_fields: u32,
    pub num_slice_groups_minus1: u8,
    pub slice_group_map_type: u8,
    pub slice_group_change_rate_minus1: u16,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub pic_fields: u32,
    pub frame_num: u16,
    pub va_reserved: [u32; VA_PADDING_MEDIUM],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VASliceParameterBufferH264Prefix {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
    pub slice_data_bit_offset: u16,
    pub first_mb_in_slice: u16,
    pub slice_type: u8,
    pub direct_spatial_mv_pred_flag: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
}

pub const SIZEOF_VA_SLICE_PARAM_H264: usize = 3128;

// ---------------------------------------------------------------------------
// H.264 Encode Structs
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VAEncSequenceParameterBufferH264 {
    pub seq_parameter_set_id: u8,
    pub level_idc: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub max_num_ref_frames: u32,
    pub picture_width_in_mbs: u16,
    pub picture_height_in_mbs: u16,
    pub seq_fields: u32,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: [i32; 256],
    pub frame_cropping_flag: u8,
    pub frame_crop_left_offset: u32,
    pub frame_crop_right_offset: u32,
    pub frame_crop_top_offset: u32,
    pub frame_crop_bottom_offset: u32,
    pub vui_parameters_present_flag: u8,
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VAEncPictureParameterBufferH264 {
    pub CurrPic: VAPictureH264,
    pub ReferenceFrames: [VAPictureH264; 16],
    pub coded_buf: VABufferID,
    pub pic_parameter_set_id: u8,
    pub seq_parameter_set_id: u8,
    pub last_picture: u8,
    pub frame_num: u16,
    pub pic_init_qp: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub pic_fields: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

// ---------------------------------------------------------------------------
// VP9 Decode Structs
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VADecPictureParameterBufferVP9 {
    pub frame_width: u16,
    pub frame_height: u16,
    pub reference_frames: [VASurfaceID; 8],
    pub pic_fields: u32,
    pub filter_level: u8,
    pub sharpness_level: u8,
    pub log2_tile_rows: u8,
    pub log2_tile_columns: u8,
    pub frame_header_length_in_bytes: u8,
    pub first_partition_size: u16,
    pub mb_segment_tree_probs: [u8; 7],
    pub segment_pred_probs: [u8; 3],
    pub profile: u8,
    pub bit_depth: u8,
    pub va_reserved: [u32; VA_PADDING_MEDIUM],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VASliceParameterBufferVP9Prefix {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
}

pub const SIZEOF_VA_SLICE_PARAM_VP9: usize = 316;

// ---------------------------------------------------------------------------
// HEVC & AV1 Decode Structs
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VAPictureHEVC {
    pub picture_id: VASurfaceID,
    pub pic_order_cnt: i32,
    pub flags: u32,
    pub va_reserved: [u32; VA_PADDING_LOW],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VAPictureParameterBufferHEVC {
    pub CurrPic: VAPictureHEVC,
    pub ReferenceFrames: [VAPictureHEVC; 15],
    pub pic_width_in_luma_samples: u16,
    pub pic_height_in_luma_samples: u16,
    pub pic_fields: u32,
    pub sps_max_dec_pic_buffering_minus1: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub pcm_sample_bit_depth_luma_minus1: u8,
    pub pcm_sample_bit_depth_chroma_minus1: u8,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_transform_block_size_minus2: u8,
    pub log2_diff_max_min_transform_block_size: u8,
    pub log2_min_pcm_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_pcm_luma_coding_block_size: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub init_qp_minus26: i8,
    pub diff_cu_qp_delta_depth: u8,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    pub log2_parallel_merge_level_minus2: u8,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub column_width_minus1: [u16; 19],
    pub row_height_minus1: [u16; 21],
    pub slice_parsing_fields: u32,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub num_short_term_ref_pic_sets: u8,
    pub num_long_term_ref_pic_sps: u8,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub pps_beta_offset_div2: i8,
    pub pps_tc_offset_div2: i8,
    pub num_extra_slice_header_bits: u8,
    pub st_rps_bits: u32,
    pub va_reserved: [u32; VA_PADDING_MEDIUM],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VASliceParameterBufferHEVCPrefix {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
}

pub const SIZEOF_VA_SLICE_PARAM_HEVC: usize = 264;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VASliceParameterBufferAV1Prefix {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
}

pub const SIZEOF_VA_SLICE_PARAM_AV1: usize = 40;

// ---------------------------------------------------------------------------
// VADriverVTable & VADriverContext
// ---------------------------------------------------------------------------

pub type VADriverContextP = *mut VADriverContext;

#[repr(C)]
pub struct VADriverVTable {
    pub vaTerminate: Option<unsafe extern "C" fn(ctx: VADriverContextP) -> VAStatus>,
    pub vaQueryConfigProfiles: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            profile_list: *mut VAProfile,
            num_profiles: *mut c_int,
        ) -> VAStatus,
    >,
    pub vaQueryConfigEntrypoints: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            profile: VAProfile,
            entrypoint_list: *mut VAEntrypoint,
            num_entrypoints: *mut c_int,
        ) -> VAStatus,
    >,
    pub vaGetConfigAttributes: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            profile: VAProfile,
            entrypoint: VAEntrypoint,
            attrib_list: *mut VAConfigAttrib,
            num_attribs: c_int,
        ) -> VAStatus,
    >,
    pub vaCreateConfig: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            profile: VAProfile,
            entrypoint: VAEntrypoint,
            attrib_list: *mut VAConfigAttrib,
            num_attribs: c_int,
            config_id: *mut VAConfigID,
        ) -> VAStatus,
    >,
    pub vaDestroyConfig:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, config_id: VAConfigID) -> VAStatus>,
    pub vaQueryConfigAttributes: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            config_id: VAConfigID,
            profile: *mut VAProfile,
            entrypoint: *mut VAEntrypoint,
            attrib_list: *mut VAConfigAttrib,
            num_attribs: *mut c_int,
        ) -> VAStatus,
    >,
    pub vaCreateSurfaces: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            width: c_int,
            height: c_int,
            format: c_int,
            num_surfaces: c_int,
            surfaces: *mut VASurfaceID,
        ) -> VAStatus,
    >,
    pub vaDestroySurfaces: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            surface_list: *mut VASurfaceID,
            num_surfaces: c_int,
        ) -> VAStatus,
    >,
    pub vaCreateContext: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            config_id: VAConfigID,
            picture_width: c_int,
            picture_height: c_int,
            flag: c_int,
            render_targets: *mut VASurfaceID,
            num_render_targets: c_int,
            context: *mut VAContextID,
        ) -> VAStatus,
    >,
    pub vaDestroyContext:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, context: VAContextID) -> VAStatus>,
    pub vaCreateBuffer: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            context: VAContextID,
            type_: VABufferType,
            size: c_uint,
            num_elements: c_uint,
            data: *mut c_void,
            buf_id: *mut VABufferID,
        ) -> VAStatus,
    >,
    pub vaBufferSetNumElements: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            buf_id: VABufferID,
            num_elements: c_uint,
        ) -> VAStatus,
    >,
    pub vaMapBuffer: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            buf_id: VABufferID,
            pbuf: *mut *mut c_void,
        ) -> VAStatus,
    >,
    pub vaUnmapBuffer:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, buf_id: VABufferID) -> VAStatus>,
    pub vaDestroyBuffer:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, buffer_id: VABufferID) -> VAStatus>,
    pub vaBeginPicture: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            context: VAContextID,
            render_target: VASurfaceID,
        ) -> VAStatus,
    >,
    pub vaRenderPicture: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            context: VAContextID,
            buffers: *mut VABufferID,
            num_buffers: c_int,
        ) -> VAStatus,
    >,
    pub vaEndPicture:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, context: VAContextID) -> VAStatus>,
    pub vaSyncSurface:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, render_target: VASurfaceID) -> VAStatus>,
    pub vaQuerySurfaceStatus: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            render_target: VASurfaceID,
            status: *mut VASurfaceStatus,
        ) -> VAStatus,
    >,
    pub vaQuerySurfaceError: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            render_target: VASurfaceID,
            error_status: VAStatus,
            error_info: *mut *mut c_void,
        ) -> VAStatus,
    >,
    pub vaPutSurface: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            surface: VASurfaceID,
            draw: *mut c_void,
            srcx: c_short,
            srcy: c_short,
            srcw: c_ushort,
            srch: c_ushort,
            destx: c_short,
            desty: c_short,
            destw: c_ushort,
            desth: c_ushort,
            cliprects: *mut VARectangle,
            number_cliprects: c_uint,
            flags: c_uint,
        ) -> VAStatus,
    >,
    pub vaQueryImageFormats: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            format_list: *mut VAImageFormat,
            num_formats: *mut c_int,
        ) -> VAStatus,
    >,
    pub vaCreateImage: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            format: *mut VAImageFormat,
            width: c_int,
            height: c_int,
            image: *mut VAImage,
        ) -> VAStatus,
    >,
    pub vaDeriveImage: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            surface: VASurfaceID,
            image: *mut VAImage,
        ) -> VAStatus,
    >,
    pub vaDestroyImage:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, image: VAImageID) -> VAStatus>,
    pub vaSetImagePalette: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            image: VAImageID,
            palette: *mut u8,
        ) -> VAStatus,
    >,
    pub vaGetImage: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            surface: VASurfaceID,
            x: c_int,
            y: c_int,
            width: c_uint,
            height: c_uint,
            image: VAImageID,
        ) -> VAStatus,
    >,
    pub vaPutImage: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            surface: VASurfaceID,
            image: VAImageID,
            src_x: c_int,
            src_y: c_int,
            src_width: c_uint,
            src_height: c_uint,
            dest_x: c_int,
            dest_y: c_int,
            dest_width: c_uint,
            dest_height: c_uint,
        ) -> VAStatus,
    >,
    pub vaQuerySubpictureFormats: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            format_list: *mut VAImageFormat,
            flags: *mut c_uint,
            num_formats: *mut c_uint,
        ) -> VAStatus,
    >,
    pub vaCreateSubpicture: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            image: VAImageID,
            subpicture: *mut VASubpictureID,
        ) -> VAStatus,
    >,
    pub vaDestroySubpicture:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, subpicture: VASubpictureID) -> VAStatus>,
    pub vaSetSubpictureImage: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            subpicture: VASubpictureID,
            image: VAImageID,
        ) -> VAStatus,
    >,
    pub vaSetSubpictureChromakey: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            subpicture: VASubpictureID,
            chromakey_min: c_uint,
            chromakey_max: c_uint,
            chromakey_mask: c_uint,
        ) -> VAStatus,
    >,
    pub vaSetSubpictureGlobalAlpha: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            subpicture: VASubpictureID,
            global_alpha: f32,
        ) -> VAStatus,
    >,
    pub vaAssociateSubpicture: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            subpicture: VASubpictureID,
            target_surfaces: *mut VASurfaceID,
            num_surfaces: c_int,
            src_x: c_short,
            src_y: c_short,
            src_width: c_ushort,
            src_height: c_ushort,
            dest_x: c_short,
            dest_y: c_short,
            dest_width: c_ushort,
            dest_height: c_ushort,
            flags: c_uint,
        ) -> VAStatus,
    >,
    pub vaDeassociateSubpicture: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            subpicture: VASubpictureID,
            target_surfaces: *mut VASurfaceID,
            num_surfaces: c_int,
        ) -> VAStatus,
    >,
    pub vaQueryDisplayAttributes: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            attr_list: *mut VADisplayAttribute,
            num_attributes: *mut c_int,
        ) -> VAStatus,
    >,
    pub vaGetDisplayAttributes: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            attr_list: *mut VADisplayAttribute,
            num_attributes: c_int,
        ) -> VAStatus,
    >,
    pub vaSetDisplayAttributes: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            attr_list: *mut VADisplayAttribute,
            num_attributes: c_int,
        ) -> VAStatus,
    >,
    pub vaBufferInfo: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            buf_id: VABufferID,
            type_: *mut VABufferType,
            size: *mut c_uint,
            num_elements: *mut c_uint,
        ) -> VAStatus,
    >,
    pub vaLockSurface: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            surface: VASurfaceID,
            fourcc: *mut c_uint,
            luma_stride: *mut c_uint,
            chroma_u_stride: *mut c_uint,
            chroma_v_stride: *mut c_uint,
            luma_offset: *mut c_uint,
            chroma_u_offset: *mut c_uint,
            chroma_v_offset: *mut c_uint,
            buffer_name: *mut c_uint,
            buffer: *mut *mut c_void,
        ) -> VAStatus,
    >,
    pub vaUnlockSurface:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, surface: VASurfaceID) -> VAStatus>,
    pub vaGetSurfaceAttributes: Option<
        unsafe extern "C" fn(
            dpy: VADriverContextP,
            config: VAConfigID,
            attrib_list: *mut VASurfaceAttrib,
            num_attribs: c_uint,
        ) -> VAStatus,
    >,
    pub vaCreateSurfaces2: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            format: c_uint,
            width: c_uint,
            height: c_uint,
            surfaces: *mut VASurfaceID,
            num_surfaces: c_uint,
            attrib_list: *mut VASurfaceAttrib,
            num_attribs: c_uint,
        ) -> VAStatus,
    >,
    pub vaQuerySurfaceAttributes: Option<
        unsafe extern "C" fn(
            dpy: VADriverContextP,
            config: VAConfigID,
            attrib_list: *mut VASurfaceAttrib,
            num_attribs: *mut c_uint,
        ) -> VAStatus,
    >,
    pub vaAcquireBufferHandle: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            buf_id: VABufferID,
            buf_info: *mut VABufferInfo,
        ) -> VAStatus,
    >,
    pub vaReleaseBufferHandle:
        Option<unsafe extern "C" fn(ctx: VADriverContextP, buf_id: VABufferID) -> VAStatus>,
    pub vaCreateMFContext: Option<
        unsafe extern "C" fn(ctx: VADriverContextP, mfe_context: *mut VAMFContextID) -> VAStatus,
    >,
    pub vaMFAddContext: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            mf_context: VAMFContextID,
            context: VAContextID,
        ) -> VAStatus,
    >,
    pub vaMFReleaseContext: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            mf_context: VAMFContextID,
            context: VAContextID,
        ) -> VAStatus,
    >,
    pub vaMFSubmit: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            mf_context: VAMFContextID,
            contexts: *mut VAContextID,
            num_contexts: c_int,
        ) -> VAStatus,
    >,
    pub vaCreateBuffer2: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            context: VAContextID,
            type_: VABufferType,
            width: c_uint,
            height: c_uint,
            unit_size: *mut c_uint,
            pitch: *mut c_uint,
            buf_id: *mut VABufferID,
        ) -> VAStatus,
    >,
    pub vaQueryProcessingRate: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            config_id: VAConfigID,
            proc_buf: *mut c_void,
            processing_rate: *mut c_uint,
        ) -> VAStatus,
    >,
    pub vaExportSurfaceHandle: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            surface_id: VASurfaceID,
            mem_type: u32,
            flags: u32,
            descriptor: *mut c_void,
        ) -> VAStatus,
    >,
    pub vaSyncSurface2: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            surface: VASurfaceID,
            timeout_ns: u64,
        ) -> VAStatus,
    >,
    pub vaSyncBuffer: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            buf_id: VABufferID,
            timeout_ns: u64,
        ) -> VAStatus,
    >,
    pub vaCopy: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            dst: *mut c_void,
            src: *mut c_void,
            option: u32,
        ) -> VAStatus,
    >,
    pub vaMapBuffer2: Option<
        unsafe extern "C" fn(
            ctx: VADriverContextP,
            buf_id: VABufferID,
            pbuf: *mut *mut c_void,
            flags: u32,
        ) -> VAStatus,
    >,
    pub reserved: [c_ulong; 53],
}

#[repr(C)]
pub struct VADriverContext {
    pub pDriverData: *mut c_void,
    pub vtable: *mut VADriverVTable,
    pub vtable_glx: *mut c_void,
    pub vtable_egl: *mut c_void,
    pub vtable_tpi: *mut c_void,
    pub native_dpy: *mut c_void,
    pub x11_screen: c_int,
    pub version_major: c_int,
    pub version_minor: c_int,
    pub max_profiles: c_int,
    pub max_entrypoints: c_int,
    pub max_attributes: c_int,
    pub max_image_formats: c_int,
    pub max_subpic_formats: c_int,
    pub max_display_attributes: c_int,
    pub str_vendor: *const c_char,
    pub handle: *mut c_void,
    pub drm_state: *mut c_void,
    pub glx: *mut c_void,
    pub display_type: c_ulong,
    pub vtable_wayland: *mut c_void,
    pub vtable_vpp: *mut c_void,
    pub override_driver_name: *mut c_char,
    pub pDisplayContext: *mut c_void,
    pub error_callback: *mut c_void,
    pub info_callback: *mut c_void,
    pub vtable_prot: *mut c_void,
    pub reserved: [c_ulong; 37],
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn test_libva_abi_sizes_and_offsets() {
        assert_eq!(size_of::<VADriverContext>(), 480);
        assert_eq!(offset_of!(VADriverContext, pDriverData), 0);
        assert_eq!(offset_of!(VADriverContext, vtable), 8);
        assert_eq!(offset_of!(VADriverContext, version_major), 52);
        assert_eq!(offset_of!(VADriverContext, max_profiles), 60);
        assert_eq!(offset_of!(VADriverContext, str_vendor), 88);
        assert_eq!(offset_of!(VADriverContext, drm_state), 104);
        assert_eq!(offset_of!(VADriverContext, display_type), 120);

        assert_eq!(size_of::<VADriverVTable>(), 904);
        assert_eq!(offset_of!(VADriverVTable, vaTerminate), 0);
        assert_eq!(offset_of!(VADriverVTable, vaCreateSurfaces2), 360);
        assert_eq!(offset_of!(VADriverVTable, vaQuerySurfaceAttributes), 368);
        assert_eq!(offset_of!(VADriverVTable, vaExportSurfaceHandle), 440);
        assert_eq!(offset_of!(VADriverVTable, vaMapBuffer2), 472);

        assert_eq!(size_of::<VAConfigAttrib>(), 8);
        assert_eq!(size_of::<VASurfaceAttrib>(), 24);
        assert_eq!(size_of::<VAGenericValue>(), 16);
        assert_eq!(size_of::<VAImageFormat>(), 48);
        assert_eq!(size_of::<VAImage>(), 120);
        assert_eq!(size_of::<VACodedBufferSegment>(), 48);
        assert_eq!(size_of::<VAPictureH264>(), 36);
        assert_eq!(size_of::<VAPictureParameterBufferH264>(), 672);
        assert_eq!(size_of::<VAEncSequenceParameterBufferH264>(), 1132);
        assert_eq!(size_of::<VAEncPictureParameterBufferH264>(), 648);
        assert_eq!(size_of::<VADecPictureParameterBufferVP9>(), 92);
        assert_eq!(size_of::<VAPictureHEVC>(), 28);
        assert_eq!(size_of::<VAPictureParameterBufferHEVC>(), 604);
        assert_eq!(offset_of!(VAPictureParameterBufferHEVC, pic_width_in_luma_samples), 448);
        assert_eq!(offset_of!(VAPictureParameterBufferHEVC, pic_fields), 452);
        assert_eq!(offset_of!(VAPictureParameterBufferHEVC, init_qp_minus26), 469);
        assert_eq!(offset_of!(VAPictureParameterBufferHEVC, slice_parsing_fields), 556);
        assert_eq!(size_of::<VADRMPRIMESurfaceDescriptor>(), 312);
        assert_eq!(size_of::<drm_state>(), 40);
    }
}

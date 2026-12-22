// SPDX-License-Identifier: MIT
//! Bitstream synthesis and Access Unit assembly for VA-API H.264 and VP9 decode.

use crate::va_abi::{
    VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_HIGH, VA_PROFILE_H264_MAIN,
    VA_PROFILE_HEVC_MAIN10, VAPictureParameterBufferH264, VAPictureParameterBufferHEVC, VAProfile,
};

/// MSB-first bit writer for H.264 RBSP NAL units.
pub struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits_in_cur: u8,
}

impl BitWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(64),
            cur: 0,
            bits_in_cur: 0,
        }
    }

    pub fn write_bit(&mut self, bit: bool) {
        self.cur = (self.cur << 1) | u8::from(bit);
        self.bits_in_cur += 1;
        if self.bits_in_cur == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits_in_cur = 0;
        }
    }

    pub fn write_bits(&mut self, val: u64, count: u8) {
        let count = count.min(64);
        for shift in (0..count).rev() {
            self.write_bit(((val >> shift) & 1) != 0);
        }
    }

    /// Write unsigned Exp-Golomb code `ue(v)`.
    pub fn write_ue(&mut self, val: u32) {
        let code_num = u64::from(val) + 1;
        let bits = 64 - code_num.leading_zeros() as u8;
        let leading_zeros = bits - 1;
        for _ in 0..leading_zeros {
            self.write_bit(false);
        }
        self.write_bits(code_num, bits);
    }

    /// Write signed Exp-Golomb code `se(v)`.
    pub fn write_se(&mut self, val: i32) {
        let code_num: u32 = if val <= 0 {
            ((-i64::from(val)) * 2) as u32
        } else {
            (i64::from(val) * 2 - 1) as u32
        };
        self.write_ue(code_num);
    }

    /// Append `rbsp_trailing_bits()`: stop bit `1` followed by zero padding to byte boundary.
    pub fn finish_rbsp(mut self) -> Vec<u8> {
        self.write_bit(true);
        if self.bits_in_cur > 0 {
            self.cur <<= 8 - self.bits_in_cur;
            self.bytes.push(self.cur);
        }
        self.bytes
    }
}

impl Default for BitWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Wrap an H.264 RBSP payload in an Annex-B NAL unit (`00 00 00 01 <nal_header> <escaped rbsp>`).
#[must_use]
pub fn wrap_annex_b_nalu(nal_header: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, nal_header]);
    let mut zero_run = 0u32;
    for &b in rbsp {
        if zero_run >= 2 && b <= 0x03 {
            out.push(0x03);
            zero_run = 0;
        }
        out.push(b);
        if b == 0x00 {
            zero_run += 1;
        } else {
            zero_run = 0;
        }
    }
    out
}

/// Synthesize an H.264 Annex-B SPS NAL unit from `VAPictureParameterBufferH264`.
///
/// `coded_dims`: optional `(width_px, height_px)` when the display dimensions are smaller
/// than the macroblock-aligned dimensions, used to emit H.264 `frame_cropping_flag`.
#[must_use]
pub fn synthesize_h264_sps(
    profile: VAProfile,
    pic: &VAPictureParameterBufferH264,
    coded_dims: Option<(u32, u32)>,
) -> Vec<u8> {
    let seq = pic.seq_fields;
    let chroma_format_idc = seq & 0x3;
    let separate_colour_plane_flag = ((seq >> 2) & 1) != 0;
    let gaps_in_frame_num_allowed = ((seq >> 3) & 1) != 0;
    let frame_mbs_only_flag = ((seq >> 4) & 1) != 0;
    let mb_adaptive_frame_field_flag = ((seq >> 5) & 1) != 0;
    let direct_8x8_inference_flag = ((seq >> 6) & 1) != 0;
    let log2_max_frame_num_minus4 = (seq >> 8) & 0xF;
    let pic_order_cnt_type = (seq >> 12) & 0x3;
    let log2_max_pic_order_cnt_lsb_minus4 = (seq >> 14) & 0xF;
    let delta_pic_order_always_zero_flag = ((seq >> 18) & 1) != 0;

    let (profile_idc, constraint_flags): (u64, u64) = match profile {
        VA_PROFILE_H264_CONSTRAINED_BASELINE => (66, 0xE0),
        VA_PROFILE_H264_MAIN => (77, 0x00),
        VA_PROFILE_H264_HIGH => (100, 0x00),
        _ => (100, 0x00),
    };

    let mut w = BitWriter::new();
    w.write_bits(profile_idc, 8);
    w.write_bits(constraint_flags, 8);
    w.write_bits(51, 8); // level_idc = 5.1
    w.write_ue(0); // seq_parameter_set_id = 0

    if profile_idc == 100 {
        w.write_ue(chroma_format_idc);
        if chroma_format_idc == 3 {
            w.write_bit(separate_colour_plane_flag);
        }
        w.write_ue(u32::from(pic.bit_depth_luma_minus8));
        w.write_ue(u32::from(pic.bit_depth_chroma_minus8));
        w.write_bit(false); // qpprime_y_zero_transform_bypass_flag
        w.write_bit(false); // seq_scaling_matrix_present_flag
    }

    w.write_ue(log2_max_frame_num_minus4);
    w.write_ue(pic_order_cnt_type);
    if pic_order_cnt_type == 0 {
        w.write_ue(log2_max_pic_order_cnt_lsb_minus4);
    } else if pic_order_cnt_type == 1 {
        w.write_bit(delta_pic_order_always_zero_flag);
        w.write_se(0); // offset_for_non_ref_pic
        w.write_se(0); // offset_for_top_to_bottom_field
        w.write_ue(0); // num_ref_frames_in_pic_order_cnt_cycle
    }

    w.write_ue(u32::from(pic.num_ref_frames));
    w.write_bit(gaps_in_frame_num_allowed);
    w.write_ue(u32::from(pic.picture_width_in_mbs_minus1));
    let height_in_map_units_minus1 = if frame_mbs_only_flag {
        u32::from(pic.picture_height_in_mbs_minus1)
    } else {
        u32::from(pic.picture_height_in_mbs_minus1)
            .div_ceil(2)
            .saturating_sub(1)
    };
    w.write_ue(height_in_map_units_minus1);
    w.write_bit(frame_mbs_only_flag);
    if !frame_mbs_only_flag {
        w.write_bit(mb_adaptive_frame_field_flag);
    }
    w.write_bit(direct_8x8_inference_flag);

    // Optional frame cropping when display dimensions are smaller than MB grid
    let mb_w = (u32::from(pic.picture_width_in_mbs_minus1) + 1) * 16;
    let mb_h = (u32::from(pic.picture_height_in_mbs_minus1) + 1) * 16;
    if let Some((dw, dh)) = coded_dims
        && dw > 0
        && dh > 0
        && (dw < mb_w || dh < mb_h)
        && chroma_format_idc == 1
        && frame_mbs_only_flag
    {
        let crop_right = (mb_w.saturating_sub(dw)) / 2;
        let crop_bottom = (mb_h.saturating_sub(dh)) / 2;
        w.write_bit(true);
        w.write_ue(0); // left
        w.write_ue(crop_right);
        w.write_ue(0); // top
        w.write_ue(crop_bottom);
    } else {
        w.write_bit(false);
    }

    w.write_bit(false); // vui_parameters_present_flag
    wrap_annex_b_nalu(0x67, &w.finish_rbsp())
}

/// Synthesize an H.264 Annex-B PPS NAL unit from `VAPictureParameterBufferH264`.
#[must_use]
pub fn synthesize_h264_pps(profile: VAProfile, pic: &VAPictureParameterBufferH264) -> Vec<u8> {
    let pf = pic.pic_fields;
    let entropy_coding_mode_flag = (pf & 1) != 0;
    let weighted_pred_flag = ((pf >> 1) & 1) != 0;
    let weighted_bipred_idc = (pf >> 2) & 0x3;
    let transform_8x8_mode_flag = ((pf >> 4) & 1) != 0;
    let constrained_intra_pred_flag = ((pf >> 6) & 1) != 0;
    let bottom_field_pic_order_in_frame_present_flag = ((pf >> 7) & 1) != 0;
    let deblocking_filter_control_present_flag = ((pf >> 8) & 1) != 0;
    let redundant_pic_cnt_present_flag = ((pf >> 9) & 1) != 0;

    let mut w = BitWriter::new();
    w.write_ue(0); // pic_parameter_set_id = 0
    w.write_ue(0); // seq_parameter_set_id = 0
    w.write_bit(entropy_coding_mode_flag);
    w.write_bit(bottom_field_pic_order_in_frame_present_flag);
    w.write_ue(0); // num_slice_groups_minus1 = 0
    w.write_ue(0); // num_ref_idx_l0_default_active_minus1
    w.write_ue(0); // num_ref_idx_l1_default_active_minus1
    w.write_bit(weighted_pred_flag);
    w.write_bits(u64::from(weighted_bipred_idc), 2);
    w.write_se(i32::from(pic.pic_init_qp_minus26));
    w.write_se(i32::from(pic.pic_init_qs_minus26));
    w.write_se(i32::from(pic.chroma_qp_index_offset));
    w.write_bit(deblocking_filter_control_present_flag);
    w.write_bit(constrained_intra_pred_flag);
    w.write_bit(redundant_pic_cnt_present_flag);

    if profile == VA_PROFILE_H264_HIGH
        && (transform_8x8_mode_flag
            || pic.second_chroma_qp_index_offset != pic.chroma_qp_index_offset)
    {
        w.write_bit(transform_8x8_mode_flag);
        w.write_bit(false); // pic_scaling_matrix_present_flag
        w.write_se(i32::from(pic.second_chroma_qp_index_offset));
    }

    wrap_annex_b_nalu(0x68, &w.finish_rbsp())
}

/// Strip a leading Annex-B start code (`00 00 01` or `00 00 00 01`) if present.
#[must_use]
fn strip_start_code(nal: &[u8]) -> &[u8] {
    if nal.starts_with(&[0x00, 0x00, 0x00, 0x01]) {
        &nal[4..]
    } else if nal.starts_with(&[0x00, 0x00, 0x01]) {
        &nal[3..]
    } else {
        nal
    }
}

/// Assemble an H.264 Annex-B Access Unit from optional SPS+PPS prefix and slice NALUs.
#[must_use]
pub fn assemble_h264_access_unit(sps_pps: Option<&[u8]>, slices: &[&[u8]]) -> Vec<u8> {
    let total_slice_bytes: usize = slices.iter().map(|s| s.len() + 4).sum();
    let prefix_len = sps_pps.map_or(0, <[u8]>::len);
    let mut out = Vec::with_capacity(prefix_len + total_slice_bytes);
    if let Some(hdr) = sps_pps {
        out.extend_from_slice(hdr);
    }
    for slice in slices {
        let raw = strip_start_code(slice);
        if raw.is_empty() {
            continue;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(raw);
    }
    out
}

/// Extract a VP9 raw frame from a `VASliceDataBufferType` payload using offset and size.
#[must_use]
pub fn extract_vp9_frame(slice_data: &[u8], offset: u32, size: u32) -> Option<Vec<u8>> {
    let start = offset as usize;
    let end = start.checked_add(size as usize)?;
    if end > slice_data.len() || size == 0 {
        return None;
    }
    Some(slice_data[start..end].to_vec())
}

/// Wrap an HEVC RBSP payload in an Annex-B NAL unit (`00 00 00 01 <2-byte HEVC NAL header> <escaped rbsp>`).
#[must_use]
pub fn wrap_hevc_annex_b_nalu(nal_unit_type: u8, rbsp: &[u8]) -> Vec<u8> {
    let hdr0 = (nal_unit_type & 0x3F) << 1;
    let hdr1 = 0x01; // nuh_layer_id = 0, nuh_temporal_id_plus1 = 1
    let mut out = Vec::with_capacity(rbsp.len() + 10);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, hdr0, hdr1]);
    let mut zero_run = 0u32;
    for &b in rbsp {
        if zero_run >= 2 && b <= 0x03 {
            out.push(0x03);
            zero_run = 0;
        }
        out.push(b);
        if b == 0x00 {
            zero_run += 1;
        } else {
            zero_run = 0;
        }
    }
    out
}

fn write_hevc_profile_tier_level(w: &mut BitWriter, profile_idc: u64) {
    w.write_bits(0, 2); // general_profile_space
    w.write_bit(false); // general_tier_flag
    w.write_bits(profile_idc, 5); // 1=Main, 2=Main10
    let compat_bit = 1u64 << (31 - profile_idc.min(31));
    w.write_bits(compat_bit, 32); // general_profile_compatibility_flag[32]
    w.write_bit(true); // general_progressive_source_flag
    w.write_bit(false); // general_interlaced_source_flag
    w.write_bit(false); // general_non_packed_constraint_flag
    w.write_bit(true); // general_frame_only_constraint_flag
    w.write_bits(0, 44); // general_reserved_zero_44bits
    w.write_bits(153, 8); // general_level_idc = 5.1 (153 = 5.1 * 30)
}

/// Synthesize an HEVC Annex-B VPS NAL unit (NAL type 32).
#[must_use]
pub fn synthesize_hevc_vps(profile: VAProfile, pic: &VAPictureParameterBufferHEVC) -> Vec<u8> {
    let profile_idc = if profile == VA_PROFILE_HEVC_MAIN10 || pic.bit_depth_luma_minus8 > 0 {
        2
    } else {
        1
    };
    let mut w = BitWriter::new();
    w.write_bits(0, 4); // vps_video_parameter_set_id = 0
    w.write_bits(3, 2); // vps_base_layer_internal/available flags
    w.write_bits(0, 6); // vps_max_layers_minus1
    w.write_bits(0, 3); // vps_max_sub_layers_minus1
    w.write_bit(true); // vps_temporal_id_nesting_flag
    w.write_bits(0xFFFF, 16); // vps_reserved_0xffff_16bits
    write_hevc_profile_tier_level(&mut w, profile_idc);
    w.write_bit(false); // vps_sub_layer_ordering_info_present_flag
    w.write_ue(u32::from(pic.sps_max_dec_pic_buffering_minus1));
    w.write_ue(0); // vps_max_num_reorder_pics
    w.write_ue(0); // vps_max_latency_increase_plus1
    w.write_bits(0, 6); // vps_max_layer_id
    w.write_ue(0); // vps_num_layer_sets_minus1
    w.write_bit(false); // vps_timing_info_present_flag
    w.write_bit(false); // vps_extension_flag
    wrap_hevc_annex_b_nalu(32, &w.finish_rbsp())
}

/// Synthesize an HEVC Annex-B SPS NAL unit (NAL type 33).
#[must_use]
pub fn synthesize_hevc_sps(profile: VAProfile, pic: &VAPictureParameterBufferHEVC) -> Vec<u8> {
    let pf = pic.pic_fields;
    let spf = pic.slice_parsing_fields;
    let chroma_format_idc = pf & 0x3;
    let separate_colour_plane_flag = ((pf >> 2) & 1) != 0;
    let pcm_enabled_flag = ((pf >> 3) & 1) != 0;
    let scaling_list_enabled_flag = ((pf >> 4) & 1) != 0;
    let amp_enabled_flag = ((pf >> 6) & 1) != 0;
    let strong_intra_smoothing_enabled_flag = ((pf >> 7) & 1) != 0;
    let pcm_loop_filter_disabled_flag = ((pf >> 18) & 1) != 0;
    let long_term_ref_pics_present_flag = ((spf >> 1) & 1) != 0;
    let sps_temporal_mvp_enabled_flag = ((spf >> 2) & 1) != 0;
    let sao_enabled_flag = ((spf >> 7) & 1) != 0;

    let profile_idc = if profile == VA_PROFILE_HEVC_MAIN10 || pic.bit_depth_luma_minus8 > 0 {
        2
    } else {
        1
    };

    let mut w = BitWriter::new();
    w.write_bits(0, 4); // sps_video_parameter_set_id
    w.write_bits(0, 3); // sps_max_sub_layers_minus1
    w.write_bit(true); // sps_temporal_id_nesting_flag
    write_hevc_profile_tier_level(&mut w, profile_idc);
    w.write_ue(0); // sps_seq_parameter_set_id
    w.write_ue(chroma_format_idc);
    if chroma_format_idc == 3 {
        w.write_bit(separate_colour_plane_flag);
    }
    w.write_ue(u32::from(pic.pic_width_in_luma_samples));
    w.write_ue(u32::from(pic.pic_height_in_luma_samples));
    w.write_bit(false); // conformance_window_flag
    w.write_ue(u32::from(pic.bit_depth_luma_minus8));
    w.write_ue(u32::from(pic.bit_depth_chroma_minus8));
    w.write_ue(u32::from(pic.log2_max_pic_order_cnt_lsb_minus4));
    w.write_bit(false); // sps_sub_layer_ordering_info_present_flag
    w.write_ue(u32::from(pic.sps_max_dec_pic_buffering_minus1));
    w.write_ue(0); // sps_max_num_reorder_pics
    w.write_ue(0); // sps_max_latency_increase_plus1
    w.write_ue(u32::from(pic.log2_min_luma_coding_block_size_minus3));
    w.write_ue(u32::from(pic.log2_diff_max_min_luma_coding_block_size));
    w.write_ue(u32::from(pic.log2_min_transform_block_size_minus2));
    w.write_ue(u32::from(pic.log2_diff_max_min_transform_block_size));
    w.write_ue(u32::from(pic.max_transform_hierarchy_depth_inter));
    w.write_ue(u32::from(pic.max_transform_hierarchy_depth_intra));
    w.write_bit(scaling_list_enabled_flag);
    if scaling_list_enabled_flag {
        w.write_bit(false); // sps_scaling_list_data_present_flag
    }
    w.write_bit(amp_enabled_flag);
    w.write_bit(sao_enabled_flag);
    w.write_bit(pcm_enabled_flag);
    if pcm_enabled_flag {
        w.write_bits(u64::from(pic.pcm_sample_bit_depth_luma_minus1), 4);
        w.write_bits(u64::from(pic.pcm_sample_bit_depth_chroma_minus1), 4);
        w.write_ue(u32::from(pic.log2_min_pcm_luma_coding_block_size_minus3));
        w.write_ue(u32::from(pic.log2_diff_max_min_pcm_luma_coding_block_size));
        w.write_bit(pcm_loop_filter_disabled_flag);
    }
    w.write_ue(0); // num_short_term_ref_pic_sets (slices carry inline RPS when needed)
    w.write_bit(long_term_ref_pics_present_flag);
    if long_term_ref_pics_present_flag {
        w.write_ue(0); // num_long_term_ref_pics_sps
    }
    w.write_bit(sps_temporal_mvp_enabled_flag);
    w.write_bit(strong_intra_smoothing_enabled_flag);
    w.write_bit(false); // vui_parameters_present_flag
    w.write_bit(false); // sps_extension_present_flag
    wrap_hevc_annex_b_nalu(33, &w.finish_rbsp())
}

/// Synthesize an HEVC Annex-B PPS NAL unit (NAL type 34).
#[must_use]
pub fn synthesize_hevc_pps(pic: &VAPictureParameterBufferHEVC) -> Vec<u8> {
    let pf = pic.pic_fields;
    let spf = pic.slice_parsing_fields;
    let transform_skip_enabled_flag = ((pf >> 5) & 1) != 0;
    let sign_data_hiding_enabled_flag = ((pf >> 8) & 1) != 0;
    let constrained_intra_pred_flag = ((pf >> 9) & 1) != 0;
    let cu_qp_delta_enabled_flag = ((pf >> 10) & 1) != 0;
    let weighted_pred_flag = ((pf >> 11) & 1) != 0;
    let weighted_bipred_flag = ((pf >> 12) & 1) != 0;
    let transquant_bypass_enabled_flag = ((pf >> 13) & 1) != 0;
    let tiles_enabled_flag = ((pf >> 14) & 1) != 0;
    let entropy_coding_sync_enabled_flag = ((pf >> 15) & 1) != 0;
    let pps_loop_filter_across_slices_enabled_flag = ((pf >> 16) & 1) != 0;
    let loop_filter_across_tiles_enabled_flag = ((pf >> 17) & 1) != 0;

    let lists_modification_present_flag = (spf & 1) != 0;
    let cabac_init_present_flag = ((spf >> 3) & 1) != 0;
    let output_flag_present_flag = ((spf >> 4) & 1) != 0;
    let dependent_slice_segments_enabled_flag = ((spf >> 5) & 1) != 0;
    let pps_slice_chroma_qp_offsets_present_flag = ((spf >> 6) & 1) != 0;
    let deblocking_filter_override_enabled_flag = ((spf >> 8) & 1) != 0;
    let pps_disable_deblocking_filter_flag = ((spf >> 9) & 1) != 0;
    let slice_segment_header_extension_present_flag = ((spf >> 10) & 1) != 0;

    let mut w = BitWriter::new();
    w.write_ue(0); // pps_pic_parameter_set_id
    w.write_ue(0); // pps_seq_parameter_set_id
    w.write_bit(dependent_slice_segments_enabled_flag);
    w.write_bit(output_flag_present_flag);
    w.write_bits(u64::from(pic.num_extra_slice_header_bits), 3);
    w.write_bit(sign_data_hiding_enabled_flag);
    w.write_bit(cabac_init_present_flag);
    w.write_ue(u32::from(pic.num_ref_idx_l0_default_active_minus1));
    w.write_ue(u32::from(pic.num_ref_idx_l1_default_active_minus1));
    w.write_se(i32::from(pic.init_qp_minus26));
    w.write_bit(constrained_intra_pred_flag);
    w.write_bit(transform_skip_enabled_flag);
    w.write_bit(cu_qp_delta_enabled_flag);
    if cu_qp_delta_enabled_flag {
        w.write_ue(u32::from(pic.diff_cu_qp_delta_depth));
    }
    w.write_se(i32::from(pic.pps_cb_qp_offset));
    w.write_se(i32::from(pic.pps_cr_qp_offset));
    w.write_bit(pps_slice_chroma_qp_offsets_present_flag);
    w.write_bit(weighted_pred_flag);
    w.write_bit(weighted_bipred_flag);
    w.write_bit(transquant_bypass_enabled_flag);
    w.write_bit(tiles_enabled_flag);
    w.write_bit(entropy_coding_sync_enabled_flag);
    if tiles_enabled_flag {
        w.write_ue(u32::from(pic.num_tile_columns_minus1));
        w.write_ue(u32::from(pic.num_tile_rows_minus1));
        w.write_bit(true); // uniform_spacing_flag
        w.write_bit(loop_filter_across_tiles_enabled_flag);
    }
    w.write_bit(pps_loop_filter_across_slices_enabled_flag);
    let deblock_ctrl = deblocking_filter_override_enabled_flag
        || pps_disable_deblocking_filter_flag
        || pic.pps_beta_offset_div2 != 0
        || pic.pps_tc_offset_div2 != 0;
    w.write_bit(deblock_ctrl);
    if deblock_ctrl {
        w.write_bit(deblocking_filter_override_enabled_flag);
        w.write_bit(pps_disable_deblocking_filter_flag);
        if !pps_disable_deblocking_filter_flag {
            w.write_se(i32::from(pic.pps_beta_offset_div2));
            w.write_se(i32::from(pic.pps_tc_offset_div2));
        }
    }
    w.write_bit(false); // pps_scaling_list_data_present_flag
    w.write_bit(lists_modification_present_flag);
    w.write_ue(u32::from(pic.log2_parallel_merge_level_minus2));
    w.write_bit(slice_segment_header_extension_present_flag);
    w.write_bit(false); // pps_extension_present_flag
    wrap_hevc_annex_b_nalu(34, &w.finish_rbsp())
}

/// Extract an AV1 raw OBU payload from `VASliceDataBufferType` slice ranges.
#[must_use]
pub fn extract_av1_obus(slice_data: &[u8], slices: &[(u32, u32)]) -> Vec<u8> {
    if slices.is_empty() {
        return slice_data.to_vec();
    }
    let mut out = Vec::with_capacity(slice_data.len());
    for &(offset, size) in slices {
        let start = offset as usize;
        if let Some(end) = start.checked_add(size as usize)
            && end <= slice_data.len()
            && size > 0
        {
            out.extend_from_slice(&slice_data[start..end]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::va_abi::VAPictureH264;

    fn sample_h264_pic() -> VAPictureParameterBufferH264 {
        VAPictureParameterBufferH264 {
            CurrPic: VAPictureH264::default(),
            ReferenceFrames: [VAPictureH264::default(); 16],
            picture_width_in_mbs_minus1: 79,  // 1280px
            picture_height_in_mbs_minus1: 44, // 720px
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
            num_ref_frames: 2,
            // chroma_format_idc=1, frame_mbs_only_flag=1, direct_8x8_inference_flag=1
            seq_fields: 1 | (1 << 4) | (1 << 6),
            num_slice_groups_minus1: 0,
            slice_group_map_type: 0,
            slice_group_change_rate_minus1: 0,
            pic_init_qp_minus26: 0,
            pic_init_qs_minus26: 0,
            chroma_qp_index_offset: 0,
            second_chroma_qp_index_offset: 0,
            // entropy_coding_mode_flag=1 (CABAC), deblocking_filter_control_present_flag=1
            pic_fields: 1 | (1 << 8),
            frame_num: 0,
            va_reserved: [0; 8],
        }
    }

    #[test]
    fn test_emulation_prevention() {
        let nalu = wrap_annex_b_nalu(0x67, &[0x00, 0x00, 0x01, 0xAA, 0x00, 0x00, 0x03]);
        assert_eq!(
            nalu,
            vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x00, 0x00, 0x03, 0x01, 0xAA, 0x00, 0x00, 0x03, 0x03]
        );
    }

    #[test]
    fn test_h264_sps_pps_and_au_assembly() {
        let pic = sample_h264_pic();
        let sps = synthesize_h264_sps(VA_PROFILE_H264_HIGH, &pic, Some((1280, 720)));
        assert_eq!(&sps[0..5], &[0x00, 0x00, 0x00, 0x01, 0x67]);
        assert_eq!(sps[5], 100); // High profile_idc
        assert_eq!(sps[7], 51); // level 5.1

        let pps = synthesize_h264_pps(VA_PROFILE_H264_HIGH, &pic);
        assert_eq!(&pps[0..5], &[0x00, 0x00, 0x00, 0x01, 0x68]);

        let mut hdr = sps;
        hdr.extend_from_slice(&pps);
        let au = assemble_h264_access_unit(Some(&hdr), &[&[0x65, 0x88, 0x84]]);
        assert!(au.starts_with(&[0x00, 0x00, 0x00, 0x01, 0x67]));
        assert!(au.ends_with(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]));
    }

    #[test]
    fn test_vp9_frame_extraction() {
        let buf = [0x11, 0x22, 0x82, 0x49, 0x83, 0x42];
        assert_eq!(
            extract_vp9_frame(&buf, 2, 4),
            Some(vec![0x82, 0x49, 0x83, 0x42])
        );
        assert_eq!(extract_vp9_frame(&buf, 5, 4), None);
        assert_eq!(extract_vp9_frame(&buf, 0, 0), None);
    }
}

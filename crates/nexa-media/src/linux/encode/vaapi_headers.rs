//! Self-managed IPPP DPB reference tracker (RFI/LTR) and Annex-B packed bitstream
//! header writers (H.264 High/Main/CB and HEVC Main / RExt 4:4:4) for `VaapiBackend`.
//!
//! Strictly 0 B-frames (low-latency IPPP): keeps 4 reconstructed VA surfaces so
//! `invalidate_from(first_lost)` can reference the latest uncorrupted earlier surface
//! (`Recovery::RefInvalidated`) instead of forcing a costly IDR keyframe whenever
//! an older reference survives in the DPB.

use crate::{FrameId, Recovery};

pub const DPB_SLOTS: usize = 4;
pub const H264_MAX_FRAME_NUM: u16 = 256; // log2_max_frame_num_minus4 = 4 -> 2^8
pub const HEVC_MAX_POC_LSB: i32 = 256; // log2_max_pic_order_cnt_lsb_minus4 = 4 -> 2^8

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DpbSlot {
    pub valid: bool,
    pub frame_id: FrameId,
    pub frame_num: u16,
    pub poc: i32,
    /// Monotonic encode sequence used to pick the newest surviving ref or oldest eviction victim.
    pub order: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramePlan {
    pub is_idr: bool,
    pub idr_pic_id: u16,
    pub frame_num: u16,
    pub poc: i32,
    /// Reconstructed destination surface index in `0..DPB_SLOTS`.
    pub recon_slot: usize,
    /// Reference source surface index in `0..DPB_SLOTS` (only for P frames).
    pub ref_slot: Option<usize>,
    /// Reference picture's `frame_num` (H.264) and `poc` (HEVC).
    pub ref_frame_num: u16,
    pub ref_poc: i32,
    /// True when referencing a non-immediately-previous frame (e.g. after RFI),
    /// requiring explicit `ref_pic_list_modification` in H.264.
    pub rfi_reordered: bool,
}

/// Self-managed 4-slot IPPP Decoded Picture Buffer supporting Reference Frame Invalidation.
pub struct DpbTracker {
    slots: [DpbSlot; DPB_SLOTS],
    next_frame_num: u16,
    next_poc: i32,
    idr_pic_id: u16,
    order: u64,
    last_encoded_frame_num: u16,
    need_idr: bool,
}

impl Default for DpbTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl DpbTracker {
    pub fn new() -> Self {
        Self {
            slots: [DpbSlot::default(); DPB_SLOTS],
            next_frame_num: 0,
            next_poc: 0,
            idr_pic_id: 0,
            order: 0,
            last_encoded_frame_num: 0,
            need_idr: true,
        }
    }

    pub fn slots(&self) -> &[DpbSlot; DPB_SLOTS] {
        &self.slots
    }

    pub fn force_idr(&mut self) {
        self.need_idr = true;
    }

    /// Invalidates all DPB entries with `frame_id >= first_lost`.
    /// Returns `Recovery::RefInvalidated` if at least one older valid reference survives,
    /// otherwise arms a full IDR (`Recovery::Idr`).
    pub fn invalidate_from(&mut self, first_lost: FrameId) -> Recovery {
        for slot in &mut self.slots {
            if slot.valid && slot.frame_id >= first_lost {
                slot.valid = false;
            }
        }
        if self.slots.iter().any(|s| s.valid) {
            Recovery::RefInvalidated
        } else {
            self.need_idr = true;
            Recovery::Idr
        }
    }

    /// Plans the next IPPP frame and updates the DPB state.
    pub fn plan_frame(&mut self, frame_id: FrameId, force_key: bool) -> FramePlan {
        let best_ref = if force_key || self.need_idr {
            None
        } else {
            self.slots
                .iter()
                .enumerate()
                .filter(|(_, s)| s.valid)
                .max_by_key(|(_, s)| s.order)
                .map(|(idx, s)| (idx, *s))
        };

        self.order = self.order.wrapping_add(1);

        let Some((ref_idx, ref_entry)) = best_ref else {
            // Emit IDR into slot 0 and clear all prior references.
            for slot in &mut self.slots {
                slot.valid = false;
            }
            let idr_id = self.idr_pic_id;
            self.idr_pic_id = self.idr_pic_id.wrapping_add(1) & 0x7fff;
            self.need_idr = false;
            self.slots[0] = DpbSlot {
                valid: true,
                frame_id,
                frame_num: 0,
                poc: 0,
                order: self.order,
            };
            self.last_encoded_frame_num = 0;
            self.next_frame_num = 1;
            self.next_poc = 1;
            return FramePlan {
                is_idr: true,
                idr_pic_id: idr_id,
                frame_num: 0,
                poc: 0,
                recon_slot: 0,
                ref_slot: None,
                ref_frame_num: 0,
                ref_poc: 0,
                rfi_reordered: false,
            };
        };

        // Pick a destination slot != ref_idx (prefer invalid slot, else oldest valid slot).
        let recon_slot = self
            .slots
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != ref_idx)
            .min_by_key(|(_, s)| (s.valid as u8, s.order))
            .map(|(i, _)| i)
            .unwrap_or((ref_idx + 1) % DPB_SLOTS);

        let frame_num = self.next_frame_num % H264_MAX_FRAME_NUM;
        let poc = self.next_poc;
        // If `ref_entry.frame_num` is not the immediately previous encoded frame_num,
        // emit explicit ref_pic_list_modification so H.264 decoders select the RFI ref.
        let rfi_reordered = ref_entry.frame_num != self.last_encoded_frame_num;

        self.slots[recon_slot] = DpbSlot {
            valid: true,
            frame_id,
            frame_num,
            poc,
            order: self.order,
        };
        self.last_encoded_frame_num = frame_num;
        self.next_frame_num = (frame_num + 1) % H264_MAX_FRAME_NUM;
        self.next_poc = poc.wrapping_add(1);

        FramePlan {
            is_idr: false,
            idr_pic_id: self.idr_pic_id,
            frame_num,
            poc,
            recon_slot,
            ref_slot: Some(ref_idx),
            ref_frame_num: ref_entry.frame_num,
            ref_poc: ref_entry.poc,
            rfi_reordered,
        }
    }
}

/// Packed Annex-B bitstream writer with exact bit-length tracking and RBSP
/// emulation-prevention byte (`0x00 0x00 0x03`) escaping.
#[derive(Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    bit_pos: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bit_len(&self) -> usize {
        self.bit_pos
    }

    pub fn write_bit(&mut self, bit: bool) {
        let byte_idx = self.bit_pos / 8;
        let bit_off = 7 - (self.bit_pos % 8);
        if byte_idx >= self.bytes.len() {
            self.bytes.push(0);
        }
        if bit {
            self.bytes[byte_idx] |= 1u8 << bit_off;
        }
        self.bit_pos += 1;
    }

    pub fn write_bits(&mut self, val: u32, count: u8) {
        for i in (0..count).rev() {
            self.write_bit(((val >> i) & 1) != 0);
        }
    }

    pub fn write_ue(&mut self, val: u32) {
        let code = u64::from(val) + 1;
        let bits = 64 - code.leading_zeros();
        let leading_zeros = (bits - 1) as u8;
        for _ in 0..leading_zeros {
            self.write_bit(false);
        }
        for i in (0..bits).rev() {
            self.write_bit(((code >> i) & 1) != 0);
        }
    }

    pub fn write_se(&mut self, val: i32) {
        let mapped = if val <= 0 {
            ((-i64::from(val)) * 2) as u32
        } else {
            (i64::from(val) * 2 - 1) as u32
        };
        self.write_ue(mapped);
    }

    pub fn write_rbsp_trailing_bits(&mut self) {
        self.write_bit(true);
        while !self.bit_pos.is_multiple_of(8) {
            self.write_bit(false);
        }
    }

    /// Wraps the raw RBSP payload with a 4-byte Annex-B start code (`00 00 00 01`),
    /// NAL header bytes, and emulation-prevention `0x03` insertion.
    /// Returns `(annex_b_bytes, total_bit_length)`.
    pub fn into_annex_b(self, nal_header: &[u8]) -> (Vec<u8>, usize) {
        let mut out = Vec::with_capacity(4 + nal_header.len() + self.bytes.len() + 8);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal_header);

        let full_bytes = self.bit_pos / 8;
        let rem_bits = self.bit_pos % 8;
        let mut zeros = 0u32;
        let mut epb_count = 0usize;

        for (idx, &b) in self.bytes.iter().enumerate() {
            let is_last_partial = idx == full_bytes && rem_bits != 0;
            if !is_last_partial && zeros >= 2 && b <= 3 {
                out.push(0x03);
                epb_count += 1;
                zeros = 0;
            }
            out.push(b);
            if b == 0 {
                zeros += 1;
            } else {
                zeros = 0;
            }
        }

        let total_bits = (4 + nal_header.len() + epb_count) * 8 + self.bit_pos;
        (out, total_bits)
    }
}

// =============================================================================
// H.264 Packed Headers (IPPP, 0 B-frames, pic_order_cnt_type=2)
// =============================================================================

#[derive(Clone, Copy, Debug)]
pub struct H264HeaderParams {
    /// 66 (Constrained Baseline), 77 (Main), or 100 (High).
    pub profile_idc: u8,
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub cabac: bool,
    pub transform_8x8: bool,
    pub init_qp: i32,
}

pub fn pack_h264_sps(p: &H264HeaderParams) -> (Vec<u8>, usize) {
    let mb_w = p.width.div_ceil(16);
    let mb_h = p.height.div_ceil(16);
    let aligned_w = mb_w * 16;
    let aligned_h = mb_h * 16;
    let crop_right = (aligned_w - p.width) / 2;
    let crop_bottom = (aligned_h - p.height) / 2;
    let cropping = crop_right > 0 || crop_bottom > 0;

    let mut w = BitWriter::new();
    w.write_bits(u32::from(p.profile_idc), 8);
    // constraint_set0..5 + reserved_zero_2bits
    let constraints: u32 = match p.profile_idc {
        66 => 0b1100_0000, // constraint_set0 + constraint_set1 (Constrained Baseline)
        77 => 0b0100_0000, // constraint_set1
        _ => 0,
    };
    w.write_bits(constraints, 8);
    w.write_bits(u32::from(p.level_idc), 8);
    w.write_ue(0); // seq_parameter_set_id = 0

    if p.profile_idc == 100 {
        w.write_ue(1); // chroma_format_idc = 1 (4:2:0)
        w.write_ue(0); // bit_depth_luma_minus8
        w.write_ue(0); // bit_depth_chroma_minus8
        w.write_bit(false); // qpprime_y_zero_transform_bypass_flag
        w.write_bit(false); // seq_scaling_matrix_present_flag
    }

    w.write_ue(4); // log2_max_frame_num_minus4 = 4 (MaxFrameNum = 256)
    w.write_ue(2); // pic_order_cnt_type = 2 (no B-frames, 0 reorder)
    w.write_ue(DPB_SLOTS as u32); // max_num_ref_frames = 4
    w.write_bit(true); // gaps_in_frame_num_value_allowed_flag (required for RFI loss gaps!)
    w.write_ue(mb_w - 1);
    w.write_ue(mb_h - 1);
    w.write_bit(true); // frame_mbs_only_flag = 1
    w.write_bit(true); // direct_8x8_inference_flag = 1

    w.write_bit(cropping);
    if cropping {
        w.write_ue(0); // left
        w.write_ue(crop_right);
        w.write_ue(0); // top
        w.write_ue(crop_bottom);
    }

    // VUI parameters: BT.709 color description + low-delay bitstream restriction
    w.write_bit(true); // vui_parameters_present_flag
    w.write_bit(false); // aspect_ratio_info_present_flag
    w.write_bit(false); // overscan_info_present_flag
    w.write_bit(true); // video_signal_type_present_flag
    w.write_bits(5, 3); // video_format = Unspecified
    w.write_bit(false); // video_full_range_flag = 0 (limited range BT.709)
    w.write_bit(true); // colour_description_present_flag
    w.write_bits(1, 8); // colour_primaries = BT.709
    w.write_bits(1, 8); // transfer_characteristics = BT.709
    w.write_bits(1, 8); // matrix_coefficients = BT.709
    w.write_bit(false); // chroma_loc_info_present_flag
    w.write_bit(true); // timing_info_present_flag
    w.write_bits(1, 32); // num_units_in_tick
    w.write_bits(p.fps.max(1) * 2, 32); // time_scale
    w.write_bit(false); // fixed_frame_rate_flag
    w.write_bit(false); // nal_hrd_parameters_present_flag
    w.write_bit(false); // vcl_hrd_parameters_present_flag
    w.write_bit(false); // pic_struct_present_flag
    w.write_bit(true); // bitstream_restriction_flag
    w.write_bit(true); // motion_vectors_over_pic_boundaries_flag
    w.write_ue(0); // max_bytes_per_pic_denom
    w.write_ue(0); // max_bits_per_mb_denom
    w.write_ue(11); // log2_max_mv_length_horizontal
    w.write_ue(11); // log2_max_mv_length_vertical
    w.write_ue(0); // max_num_reorder_frames = 0 (zero-latency!)
    w.write_ue(DPB_SLOTS as u32); // max_dec_frame_buffering = 4

    w.write_rbsp_trailing_bits();
    // NAL header: nal_ref_idc = 3, nal_unit_type = 7 (SPS) -> 0x67
    w.into_annex_b(&[0x67])
}

pub fn pack_h264_pps(p: &H264HeaderParams) -> (Vec<u8>, usize) {
    let mut w = BitWriter::new();
    w.write_ue(0); // pic_parameter_set_id = 0
    w.write_ue(0); // seq_parameter_set_id = 0
    w.write_bit(p.cabac); // entropy_coding_mode_flag
    w.write_bit(false); // bottom_field_pic_order_in_frame_present_flag
    w.write_ue(0); // num_slice_groups_minus1
    w.write_ue(0); // num_ref_idx_l0_default_active_minus1 = 0 (1 active ref)
    w.write_ue(0); // num_ref_idx_l1_default_active_minus1 = 0
    w.write_bit(false); // weighted_pred_flag
    w.write_bits(0, 2); // weighted_bipred_idc
    w.write_se(p.init_qp - 26); // pic_init_qp_minus26
    w.write_se(0); // pic_init_qs_minus26
    w.write_se(0); // chroma_qp_index_offset
    w.write_bit(true); // deblocking_filter_control_present_flag
    w.write_bit(false); // constrained_intra_pred_flag
    w.write_bit(false); // redundant_pic_cnt_present_flag

    if p.profile_idc == 100 {
        w.write_bit(p.transform_8x8); // transform_8x8_mode_flag
        w.write_bit(false); // pic_scaling_matrix_present_flag
        w.write_se(0); // second_chroma_qp_index_offset
    }

    w.write_rbsp_trailing_bits();
    // NAL header: nal_ref_idc = 3, nal_unit_type = 8 (PPS) -> 0x68
    w.into_annex_b(&[0x68])
}

pub fn pack_h264_slice_header(p: &H264HeaderParams, plan: &FramePlan) -> (Vec<u8>, usize) {
    let mut w = BitWriter::new();
    w.write_ue(0); // first_mb_in_slice = 0
    w.write_ue(if plan.is_idr { 2 } else { 0 }); // slice_type: 2=I, 0=P
    w.write_ue(0); // pic_parameter_set_id = 0
    w.write_bits(u32::from(plan.frame_num), 8); // frame_num (log2_max_frame_num = 8)

    if plan.is_idr {
        w.write_ue(u32::from(plan.idr_pic_id));
    }
    // pic_order_cnt_type == 2 -> no POC fields in slice header!

    if !plan.is_idr {
        w.write_bit(false); // num_ref_idx_active_override_flag = 0 (use PPS default = 1)
        // ref_pic_list_modification(): when RFI selected an older reference frame_num,
        // explicitly place that frame_num at L0[0].
        if plan.rfi_reordered {
            let diff = ((i32::from(plan.frame_num) - i32::from(plan.ref_frame_num))
                .rem_euclid(i32::from(H264_MAX_FRAME_NUM))) as u32;
            if diff >= 1 {
                w.write_bit(true); // ref_pic_list_modification_flag_l0 = 1
                w.write_ue(0); // modification_of_pic_nums_idc = 0 (subtract abs_diff_pic_num_minus1 + 1)
                w.write_ue(diff - 1);
                w.write_ue(3); // end of modification list
            } else {
                w.write_bit(false);
            }
        } else {
            w.write_bit(false); // ref_pic_list_modification_flag_l0 = 0
        }
    }

    // dec_ref_pic_marking() (nal_ref_idc != 0)
    if plan.is_idr {
        w.write_bit(false); // no_output_of_prior_pics_flag
        w.write_bit(false); // long_term_reference_flag
    } else {
        w.write_bit(false); // adaptive_ref_pic_marking_mode_flag (sliding window, max=4)
    }

    if p.cabac && !plan.is_idr {
        w.write_ue(0); // cabac_init_idc = 0
    }

    w.write_se(0); // slice_qp_delta = 0
    // deblocking_filter_control_present_flag == 1
    w.write_ue(0); // disable_deblocking_filter_idc = 0 (enabled)
    w.write_se(0); // slice_alpha_c0_offset_div2 = 0
    w.write_se(0); // slice_beta_offset_div2 = 0

    // Note: VA-API slice header MUST NOT include rbsp_trailing_bits; driver appends slice_data!
    let nal_hdr = if plan.is_idr { 0x65 } else { 0x41 };
    w.into_annex_b(&[nal_hdr])
}

// =============================================================================
// HEVC Packed Headers (IPPP, Main 4:2:0 & RExt Main 4:4:4)
// =============================================================================

#[derive(Clone, Copy, Debug)]
pub struct HevcHeaderParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub yuv444: bool,
    pub level_idc: u8, // e.g. 120 = Level 4.0, 150 = Level 5.0
    pub init_qp: i32,
    /// Log2 CTB size (usually 5 for 32x32 or 6 for 64x64).
    pub log2_ctb_size: u8,
}

fn write_hevc_profile_tier_level(w: &mut BitWriter, yuv444: bool, level_idc: u8) {
    let profile_idc: u32 = if yuv444 { 4 } else { 1 }; // 1 = Main, 4 = Format Range Extensions
    w.write_bits(0, 2); // general_profile_space
    w.write_bit(false); // general_tier_flag = Main tier
    w.write_bits(profile_idc, 5);
    // general_profile_compatibility_flag[0..32]
    let compat: u32 = 1u32 << (31 - profile_idc);
    w.write_bits(compat, 32);
    w.write_bit(true); // general_progressive_source_flag
    w.write_bit(false); // general_interlaced_source_flag
    w.write_bit(true); // general_non_packed_constraint_flag
    w.write_bit(true); // general_frame_only_constraint_flag

    if yuv444 {
        // RExt constraint flags (Main 4:4:4 8-bit):
        // max_12bit=1, max_10bit=1, max_8bit=1, max_422=0, max_420=0, max_mono=0,
        // intra=0, one_picture_only=0, lower_bit_rate=1
        w.write_bit(true); // general_max_12bit_constraint_flag
        w.write_bit(true); // general_max_10bit_constraint_flag
        w.write_bit(true); // general_max_8bit_constraint_flag
        w.write_bit(false); // general_max_422chroma_constraint_flag
        w.write_bit(false); // general_max_420chroma_constraint_flag
        w.write_bit(false); // general_max_monochrome_constraint_flag
        w.write_bit(false); // general_intra_constraint_flag
        w.write_bit(false); // general_one_picture_only_constraint_flag
        w.write_bit(true); // general_lower_bit_rate_constraint_flag
        // remaining 35 reserved_zero bits (32 + 3)
        w.write_bits(0, 32);
        w.write_bits(0, 3);
    } else {
        // 44 reserved_zero bits (32 + 12)
        w.write_bits(0, 32);
        w.write_bits(0, 12);
    }
    w.write_bits(u32::from(level_idc), 8);
}

pub fn pack_hevc_vps(p: &HevcHeaderParams) -> (Vec<u8>, usize) {
    let mut w = BitWriter::new();
    w.write_bits(0, 4); // vps_video_parameter_set_id = 0
    w.write_bit(true); // vps_base_layer_internal_flag
    w.write_bit(true); // vps_base_layer_available_flag
    w.write_bits(0, 6); // vps_max_layers_minus1
    w.write_bits(0, 3); // vps_max_sub_layers_minus1
    w.write_bit(true); // vps_temporal_id_nesting_flag
    w.write_bits(0xffff, 16); // vps_reserved_0xffff_16bits

    write_hevc_profile_tier_level(&mut w, p.yuv444, p.level_idc);

    w.write_bit(false); // vps_sub_layer_ordering_info_present_flag
    w.write_ue(DPB_SLOTS as u32); // vps_max_dec_pic_buffering_minus1[0]
    w.write_ue(0); // vps_max_num_reorder_pics[0] = 0
    w.write_ue(0); // vps_max_latency_increase_plus1[0]
    w.write_bits(0, 6); // vps_max_layer_id
    w.write_ue(0); // vps_num_layer_sets_minus1
    w.write_bit(false); // vps_timing_info_present_flag
    w.write_bit(false); // vps_extension_flag

    w.write_rbsp_trailing_bits();
    // HEVC NAL unit type 32 (VPS): (32 << 1) = 0x40, layer=0, tid=1 -> [0x40, 0x01]
    w.into_annex_b(&[0x40, 0x01])
}

pub fn pack_hevc_sps(p: &HevcHeaderParams) -> (Vec<u8>, usize) {
    let min_cb = 8u32; // log2_min_luma_coding_block_size_minus3 = 0 -> 8x8
    let aligned_w = p.width.div_ceil(min_cb) * min_cb;
    let aligned_h = p.height.div_ceil(min_cb) * min_cb;
    let sub_w = if p.yuv444 { 1 } else { 2 };
    let sub_h = if p.yuv444 { 1 } else { 2 };
    let crop_right = (aligned_w - p.width) / sub_w;
    let crop_bottom = (aligned_h - p.height) / sub_h;
    let cropping = crop_right > 0 || crop_bottom > 0;

    let diff_max_min_cb = u32::from(p.log2_ctb_size.saturating_sub(3).min(3));

    let mut w = BitWriter::new();
    w.write_bits(0, 4); // sps_video_parameter_set_id
    w.write_bits(0, 3); // sps_max_sub_layers_minus1
    w.write_bit(true); // sps_temporal_id_nesting_flag

    write_hevc_profile_tier_level(&mut w, p.yuv444, p.level_idc);

    w.write_ue(0); // sps_seq_parameter_set_id = 0
    w.write_ue(if p.yuv444 { 3 } else { 1 }); // chroma_format_idc: 1=4:2:0, 3=4:4:4
    if p.yuv444 {
        w.write_bit(false); // separate_colour_plane_flag = 0
    }
    w.write_ue(aligned_w);
    w.write_ue(aligned_h);
    w.write_bit(cropping);
    if cropping {
        w.write_ue(0); // left
        w.write_ue(crop_right);
        w.write_ue(0); // top
        w.write_ue(crop_bottom);
    }
    w.write_ue(0); // bit_depth_luma_minus8
    w.write_ue(0); // bit_depth_chroma_minus8
    w.write_ue(4); // log2_max_pic_order_cnt_lsb_minus4 = 4 (MaxPicOrderCntLsb = 256)
    w.write_bit(false); // sps_sub_layer_ordering_info_present_flag
    w.write_ue(DPB_SLOTS as u32); // sps_max_dec_pic_buffering_minus1[0]
    w.write_ue(0); // sps_max_num_reorder_pics[0]
    w.write_ue(0); // sps_max_latency_increase_plus1[0]

    w.write_ue(0); // log2_min_luma_coding_block_size_minus3 = 0 (8x8)
    w.write_ue(diff_max_min_cb); // log2_diff_max_min_luma_coding_block_size
    w.write_ue(0); // log2_min_luma_transform_block_size_minus2 = 0 (4x4)
    w.write_ue(3); // log2_diff_max_min_luma_transform_block_size = 3 (32x32 max TB)
    w.write_ue(2); // max_transform_hierarchy_depth_inter
    w.write_ue(2); // max_transform_hierarchy_depth_intra

    w.write_bit(false); // scaling_list_enabled_flag
    w.write_bit(false); // amp_enabled_flag
    w.write_bit(false); // sample_adaptive_offset_enabled_flag
    w.write_bit(false); // pcm_enabled_flag

    w.write_ue(0); // num_short_term_ref_pic_sets = 0 (inline RPS in slice header for RFI!)
    w.write_bit(false); // long_term_ref_pics_present_flag
    w.write_bit(false); // sps_temporal_mvp_enabled_flag
    w.write_bit(false); // strong_intra_smoothing_enabled_flag

    // VUI parameters (BT.709)
    w.write_bit(true); // vui_parameters_present_flag
    w.write_bit(false); // aspect_ratio_info_present_flag
    w.write_bit(false); // overscan_info_present_flag
    w.write_bit(true); // video_signal_type_present_flag
    w.write_bits(5, 3); // video_format = Unspecified
    w.write_bit(false); // video_full_range_flag = 0
    w.write_bit(true); // colour_description_present_flag
    w.write_bits(1, 8); // colour_primaries = BT.709
    w.write_bits(1, 8); // transfer_characteristics = BT.709
    w.write_bits(1, 8); // matrix_coeffs = BT.709
    w.write_bit(false); // chroma_loc_info_present_flag
    w.write_bit(false); // neutral_chroma_indication_flag
    w.write_bit(false); // field_seq_flag
    w.write_bit(false); // frame_field_info_present_flag
    w.write_bit(false); // default_display_window_flag
    w.write_bit(true); // vui_timing_info_present_flag
    w.write_bits(1, 32); // vui_num_units_in_tick
    w.write_bits(p.fps.max(1), 32); // vui_time_scale
    w.write_bit(false); // vui_poc_proportional_to_timing_flag
    w.write_bit(false); // vui_hrd_parameters_present_flag
    w.write_bit(false); // bitstream_restriction_flag

    w.write_bit(false); // sps_extension_present_flag
    w.write_rbsp_trailing_bits();
    // HEVC NAL unit type 33 (SPS): (33 << 1) = 0x42, tid=1 -> [0x42, 0x01]
    w.into_annex_b(&[0x42, 0x01])
}

pub fn pack_hevc_pps(p: &HevcHeaderParams) -> (Vec<u8>, usize) {
    let mut w = BitWriter::new();
    w.write_ue(0); // pps_pic_parameter_set_id = 0
    w.write_ue(0); // pps_seq_parameter_set_id = 0
    w.write_bit(false); // dependent_slice_segments_enabled_flag
    w.write_bit(false); // output_flag_present_flag
    w.write_bits(0, 3); // num_extra_slice_header_bits
    w.write_bit(false); // sign_data_hiding_enabled_flag
    w.write_bit(false); // cabac_init_present_flag
    w.write_ue(0); // num_ref_idx_l0_default_active_minus1 = 0
    w.write_ue(0); // num_ref_idx_l1_default_active_minus1 = 0
    w.write_se(p.init_qp - 26); // init_qp_minus26
    w.write_bit(false); // constrained_intra_pred_flag
    w.write_bit(false); // transform_skip_enabled_flag
    w.write_bit(false); // cu_qp_delta_enabled_flag
    w.write_se(0); // pps_cb_qp_offset
    w.write_se(0); // pps_cr_qp_offset
    w.write_bit(false); // pps_slice_chroma_qp_offsets_present_flag
    w.write_bit(false); // weighted_pred_flag
    w.write_bit(false); // weighted_bipred_flag
    w.write_bit(false); // transquant_bypass_enabled_flag
    w.write_bit(false); // tiles_enabled_flag
    w.write_bit(false); // entropy_coding_sync_enabled_flag
    w.write_bit(true); // pps_loop_filter_across_slices_enabled_flag
    w.write_bit(false); // deblocking_filter_control_present_flag
    w.write_bit(false); // pps_scaling_list_data_present_flag
    w.write_bit(false); // lists_modification_present_flag
    w.write_ue(0); // log2_parallel_merge_level_minus2 = 0
    w.write_bit(false); // slice_segment_header_extension_present_flag
    w.write_bit(false); // pps_extension_present_flag
    w.write_rbsp_trailing_bits();
    // HEVC NAL unit type 34 (PPS): (34 << 1) = 0x44, tid=1 -> [0x44, 0x01]
    w.into_annex_b(&[0x44, 0x01])
}

pub fn pack_hevc_slice_header(plan: &FramePlan) -> (Vec<u8>, usize) {
    let mut w = BitWriter::new();
    w.write_bit(true); // first_slice_segment_in_pic_flag = 1
    if plan.is_idr {
        w.write_bit(false); // no_output_of_prior_pics_flag
    }
    w.write_ue(0); // slice_pic_parameter_set_id = 0
    // slice_type: 2 = I, 1 = P
    w.write_ue(if plan.is_idr { 2 } else { 1 });

    if !plan.is_idr {
        let poc_lsb = (plan.poc.rem_euclid(HEVC_MAX_POC_LSB)) as u32;
        w.write_bits(poc_lsb, 8); // slice_pic_order_cnt_lsb (log2_max_poc_lsb = 8)
        w.write_bit(false); // short_term_ref_pic_set_sps_flag = 0 (inline RPS!)
        // Inline st_ref_pic_set(0): 1 negative delta POC pointing straight at plan.ref_poc
        // (automatically handles RFI when ref_poc is older than plan.poc - 1!)
        let delta_poc = (plan.poc - plan.ref_poc).max(1) as u32;
        w.write_ue(1); // num_negative_pics = 1
        w.write_ue(0); // num_positive_pics = 0
        w.write_ue(delta_poc - 1); // delta_poc_s0_minus1[0]
        w.write_bit(true); // used_by_curr_pic_s0_flag[0] = 1
        w.write_bit(false); // num_ref_idx_active_override_flag = 0 (use PPS default = 1)
        w.write_ue(0); // five_minus_max_num_merge_cand = 0 (MaxNumMergeCand = 5)
    }

    w.write_se(0); // slice_qp_delta = 0
    w.write_bit(true); // slice_loop_filter_across_slices_enabled_flag

    // Byte alignment before slice_data is appended by hardware:
    // VA-API HEVC packed slice header carries exact bit_length (no trailing rbsp_stop_one_bit).
    let nal_type: u8 = if plan.is_idr { 19 } else { 1 }; // 19=IDR_W_RADL, 1=TRAIL_R
    w.into_annex_b(&[nal_type << 1, 0x01])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpb_rfi_selects_surviving_reference_and_falls_back_to_idr_when_all_lost() {
        let mut dpb = DpbTracker::new();

        // Frame 10 -> IDR in slot 0
        let p0 = dpb.plan_frame(10, false);
        assert!(p0.is_idr);
        assert_eq!(p0.recon_slot, 0);
        assert_eq!(p0.frame_num, 0);
        assert_eq!(p0.poc, 0);

        // Frame 11 -> P referencing slot 0 (frame_id 10)
        let p1 = dpb.plan_frame(11, false);
        assert!(!p1.is_idr);
        assert_eq!(p1.ref_slot, Some(0));
        assert!(!p1.rfi_reordered);
        assert_ne!(p1.recon_slot, 0);

        // Frame 12 -> P referencing frame 11
        let p2 = dpb.plan_frame(12, false);
        assert!(!p2.is_idr);
        assert_eq!(p2.ref_slot, Some(p1.recon_slot));
        assert!(!p2.rfi_reordered);

        // Lose frame 12 (frame 10 & 11 survive) -> RFI MUST succeed without IDR!
        assert_eq!(dpb.invalidate_from(12), Recovery::RefInvalidated);
        let p3 = dpb.plan_frame(13, false);
        assert!(!p3.is_idr, "RFI should avoid IDR when earlier ref survives");
        assert_eq!(p3.ref_slot, Some(p1.recon_slot));
        assert_eq!(p3.ref_frame_num, p1.frame_num);
        assert_eq!(p3.ref_poc, p1.poc);
        assert!(
            p3.rfi_reordered,
            "H.264 must emit ref_pic_list_modification after RFI"
        );

        // Lose from frame 10 -> no reference survives -> MUST fall back to IDR.
        assert_eq!(dpb.invalidate_from(10), Recovery::Idr);
        let p4 = dpb.plan_frame(14, false);
        assert!(p4.is_idr);
        assert_eq!(p4.frame_num, 0);
    }

    #[test]
    fn packed_h264_and_hevc_headers_have_valid_annex_b_nal_types() {
        let h264_p = H264HeaderParams {
            profile_idc: 100,
            level_idc: 41,
            width: 1920,
            height: 1080,
            fps: 60,
            cabac: true,
            transform_8x8: true,
            init_qp: 26,
        };
        let (sps, sps_bits) = pack_h264_sps(&h264_p);
        let (pps, _) = pack_h264_pps(&h264_p);
        assert_eq!(&sps[..5], &[0, 0, 0, 1, 0x67]);
        assert_eq!(sps_bits, sps.len() * 8);
        assert_eq!(&pps[..5], &[0, 0, 0, 1, 0x68]);

        let mut dpb = DpbTracker::new();
        let idr = dpb.plan_frame(1, true);
        let (idr_sl, _) = pack_h264_slice_header(&h264_p, &idr);
        assert_eq!(&idr_sl[..5], &[0, 0, 0, 1, 0x65]);

        let p_frame = dpb.plan_frame(2, false);
        let (p_sl, _) = pack_h264_slice_header(&h264_p, &p_frame);
        assert_eq!(&p_sl[..5], &[0, 0, 0, 1, 0x41]);

        // HEVC Main 4:2:0 and RExt 4:4:4
        for yuv444 in [false, true] {
            let hp = HevcHeaderParams {
                width: 1920,
                height: 1080,
                fps: 60,
                yuv444,
                level_idc: 120,
                init_qp: 26,
                log2_ctb_size: 5,
            };
            let (vps, _) = pack_hevc_vps(&hp);
            let (hsps, _) = pack_hevc_sps(&hp);
            let (hpps, _) = pack_hevc_pps(&hp);
            assert_eq!(&vps[..6], &[0, 0, 0, 1, 0x40, 0x01]);
            assert_eq!(&hsps[..6], &[0, 0, 0, 1, 0x42, 0x01]);
            assert_eq!(&hpps[..6], &[0, 0, 0, 1, 0x44, 0x01]);

            let (sl_idr, _) = pack_hevc_slice_header(&idr);
            assert_eq!(&sl_idr[..6], &[0, 0, 0, 1, 19 << 1, 0x01]);
            let (sl_p, _) = pack_hevc_slice_header(&p_frame);
            assert_eq!(&sl_p[..6], &[0, 0, 0, 1, 1 << 1, 0x01]);

            // Cross-check with our Annex-B HEVC parser and chroma 4:4:4 SPS detector!
            let mut combined = Vec::new();
            combined.extend_from_slice(&vps);
            combined.extend_from_slice(&hsps);
            combined.extend_from_slice(&hpps);
            combined.extend_from_slice(&sl_idr);
            let parsed = crate::macos_bitstream_tests::parse_access_unit(
                crate::macos_bitstream_tests::NalCodec::Hevc,
                &combined,
            )
            .expect("packed HEVC AU must parse cleanly");
            assert!(parsed.sets.is_complete(crate::macos_bitstream_tests::NalCodec::Hevc));
            assert_eq!(parsed.sets.is_hevc_yuv444(), yuv444);
            assert!(parsed.has_idr);
        }
    }
}

//! C layouts from `dxva.h` (SDK 10.0.26100, `#pragma pack(1)`).
//!
//! Rust has no C bitfields, so the bitfield unions are plain integers with the
//! named bits documented next to them. `repr(C)` is enough where natural
//! alignment already equals the packed layout; the static asserts below make
//! that a compile-time contract.

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PicEntryH264(pub u8);

impl PicEntryH264 {
    pub const INVALID: Self = Self(0xff);

    pub fn new(index: u32, associated: bool) -> Self {
        Self((index & 0x7f) as u8 | u8::from(associated) << 7)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PicParamsH264 {
    pub frame_width_in_mbs_minus1: u16,
    pub frame_height_in_mbs_minus1: u16,
    pub curr_pic: PicEntryH264,
    pub num_ref_frames: u8,
    /// bit0 field_pic_flag, bit1 MbaffFrameFlag, bit2 residual_colour_transform,
    /// bit3 sp_for_switch, bits4-5 chroma_format_idc, bit6 RefPicFlag,
    /// bit7 constrained_intra_pred, bit8 weighted_pred, bits9-10
    /// weighted_bipred_idc, bit11 MbsConsecutiveFlag, bit12 frame_mbs_only,
    /// bit13 transform_8x8, bit14 MinLumaBipredSize8x8, bit15 IntraPicFlag.
    pub bit_fields: u16,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub reserved16_bits: u16,
    pub status_report_feedback_number: u32,
    pub ref_frame_list: [PicEntryH264; 16],
    pub curr_field_order_cnt: [i32; 2],
    pub field_order_cnt_list: [[i32; 2]; 16],
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub continuation_flag: u8,
    pub pic_init_qp_minus26: i8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub reserved8_bits_a: u8,
    pub frame_num_list: [u16; 16],
    /// Two bits per reference entry: top field, bottom field.
    pub used_for_reference_flags: u32,
    pub non_existing_frame_flags: u16,
    pub frame_num: u16,
    pub log2_max_frame_num_minus4: u8,
    pub pic_order_cnt_type: u8,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub delta_pic_order_always_zero_flag: u8,
    pub direct_8x8_inference_flag: u8,
    pub entropy_coding_mode_flag: u8,
    pub pic_order_present_flag: u8,
    pub num_slice_groups_minus1: u8,
    pub slice_group_map_type: u8,
    pub deblocking_filter_control_present_flag: u8,
    pub redundant_pic_cnt_present_flag: u8,
    pub reserved8_bits_b: u8,
    pub slice_group_change_rate_minus1: u16,
    pub slice_group_map: [u8; 810],
}

impl Default for PicParamsH264 {
    fn default() -> Self {
        // SAFETY: `PicParamsH264` is a `#[repr(C)]` POD struct of integer primitives and fixed
        // arrays; an all-zero bit pattern is valid and deterministic for every field.
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C, packed(1))]
#[derive(Clone, Copy, Debug, Default)]
pub struct SliceH264Short {
    pub bsnal_unit_data_location: u32,
    pub slice_bytes_in_buffer: u32,
    pub bad_slice_chopping: u16,
}

/// Default flat H.264 scaling lists (all 16). `dxva.h` DXVA_Qmatrix_H264.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct QmatrixH264 {
    pub scaling_lists_4x4: [[u8; 16]; 6],
    pub scaling_lists_8x8: [[u8; 64]; 2],
}

impl Default for QmatrixH264 {
    fn default() -> Self {
        Self {
            scaling_lists_4x4: [[16; 16]; 6],
            scaling_lists_8x8: [[16; 64]; 2],
        }
    }
}

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PicEntryHevc(pub u8);

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PicParamsHevc {
    pub pic_width_in_min_cbs_y: u16,
    pub pic_height_in_min_cbs_y: u16,
    /// bit0-1 chroma_format_idc, bit2 separate_colour_plane, bits3-5
    /// bit_depth_luma_minus8, bits6-8 bit_depth_chroma_minus8, bits9-12
    /// log2_max_pic_order_cnt_lsb_minus4, bit13 NoPicReorderingFlag,
    /// bit14 NoBiPredFlag.
    pub format_and_sequence_info_flags: u16,
    pub curr_pic: PicEntryHevc,
    pub sps_max_dec_pic_buffering_minus1: u8,
    pub log2_min_luma_coding_block_size_minus3: u8,
    pub log2_diff_max_min_luma_coding_block_size: u8,
    pub log2_min_transform_block_size_minus2: u8,
    pub log2_diff_max_min_transform_block_size: u8,
    pub max_transform_hierarchy_depth_inter: u8,
    pub max_transform_hierarchy_depth_intra: u8,
    pub num_short_term_ref_pic_sets: u8,
    pub num_long_term_ref_pics_sps: u8,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub init_qp_minus26: i8,
    pub num_delta_pocs_of_ref_rps_idx: u8,
    pub num_bits_for_short_term_rps_in_slice: u16,
    pub reserved_bits2: u16,
    /// Tool flags, see the SDK bitfield order.
    pub coding_param_tool_flags: u32,
    /// Picture property flags, see the SDK bitfield order.
    pub coding_setting_picture_property_flags: u32,
    pub pps_cb_qp_offset: i8,
    pub pps_cr_qp_offset: i8,
    pub num_tile_columns_minus1: u8,
    pub num_tile_rows_minus1: u8,
    pub column_width_minus1: [u16; 19],
    pub row_height_minus1: [u16; 21],
    pub diff_cu_qp_delta_depth: u8,
    pub pps_beta_offset_div2: i8,
    pub pps_tc_offset_div2: i8,
    pub log2_parallel_merge_level_minus2: u8,
    pub curr_pic_order_cnt_val: i32,
    pub ref_pic_list: [PicEntryHevc; 15],
    pub reserved_bits5: u8,
    pub pic_order_cnt_val_list: [i32; 15],
    pub ref_pic_set_st_curr_before: [u8; 8],
    pub ref_pic_set_st_curr_after: [u8; 8],
    pub ref_pic_set_lt_curr: [u8; 8],
    pub reserved_bits6: u16,
    pub reserved_bits7: u16,
    pub status_report_feedback_number: u32,
}

impl PicParamsHevc {
    /// Encode `wFormatAndSequenceInfoFlags` per `DXVA_PicParams_HEVC`:
    /// - bits 0..=1: `chroma_format_idc` (1 for 4:2:0)
    /// - bit 2: `separate_colour_plane_flag` (0 for 4:2:0)
    /// - bits 3..=5: `bit_depth_luma_minus8` (0 for Main 8-bit, 2 for Main10 10-bit)
    /// - bits 6..=8: `bit_depth_chroma_minus8` (0 for Main 8-bit, 2 for Main10 10-bit)
    /// - bits 9..=12: `log2_max_pic_order_cnt_lsb_minus4`
    pub const fn encode_format_and_sequence_flags(
        chroma_format_idc: u32,
        bit_depth_luma: u32,
        bit_depth_chroma: u32,
        log2_max_poc_lsb: u32,
    ) -> u16 {
        let chroma = (chroma_format_idc as u16) & 0x03;
        let luma_minus8 = (bit_depth_luma.saturating_sub(8) as u16) & 0x07;
        let chroma_minus8 = (bit_depth_chroma.saturating_sub(8) as u16) & 0x07;
        let poc_minus4 = (log2_max_poc_lsb.saturating_sub(4) as u16) & 0x0f;
        chroma | (luma_minus8 << 3) | (chroma_minus8 << 6) | (poc_minus4 << 9)
    }
}

impl Default for PicParamsHevc {
    fn default() -> Self {
        // SAFETY: `PicParamsHevc` is a `#[repr(C)]` POD struct of integer primitives and fixed
        // arrays; an all-zero bit pattern is valid and deterministic for every field.
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C, packed(1))]
#[derive(Clone, Copy, Debug, Default)]
pub struct SliceHevcShort {
    pub bsnal_unit_data_location: u32,
    pub slice_bytes_in_buffer: u32,
    pub bad_slice_chopping: u16,
}

// SDK dxva.h is pack(1); these sizes and offsets are what the driver expects.
const _: () = assert!(core::mem::size_of::<PicEntryH264>() == 1);
const _: () = assert!(core::mem::size_of::<SliceH264Short>() == 10);
const _: () = assert!(core::mem::size_of::<QmatrixH264>() == 224);
const _: () = assert!(core::mem::size_of::<PicParamsH264>() == 1040);
const _: () = assert!(core::mem::offset_of!(PicParamsH264, bit_fields) == 6);
const _: () = assert!(core::mem::offset_of!(PicParamsH264, ref_frame_list) == 16);
const _: () = assert!(core::mem::offset_of!(PicParamsH264, field_order_cnt_list) == 40);
const _: () = assert!(core::mem::offset_of!(PicParamsH264, frame_num_list) == 176);
const _: () = assert!(core::mem::offset_of!(PicParamsH264, used_for_reference_flags) == 208);
const _: () = assert!(core::mem::offset_of!(PicParamsH264, frame_num) == 214);
const _: () = assert!(core::mem::offset_of!(PicParamsH264, slice_group_map) == 230);
const _: () = assert!(core::mem::size_of::<PicEntryHevc>() == 1);
const _: () = assert!(core::mem::size_of::<SliceHevcShort>() == 10);
const _: () = assert!(core::mem::size_of::<PicParamsHevc>() == 232);
const _: () = assert!(core::mem::offset_of!(PicParamsHevc, curr_pic) == 6);
const _: () = assert!(core::mem::offset_of!(PicParamsHevc, coding_param_tool_flags) == 24);
const _: () = assert!(core::mem::offset_of!(PicParamsHevc, ref_pic_list) == 124);
const _: () = assert!(core::mem::offset_of!(PicParamsHevc, pic_order_cnt_val_list) == 140);
const _: () = assert!(core::mem::offset_of!(PicParamsHevc, status_report_feedback_number) == 228);

pub fn guid_string(guid: &windows::core::GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        guid.data1,
        guid.data2,
        guid.data3,
        guid.data4[0],
        guid.data4[1],
        guid.data4[2],
        guid.data4[3],
        guid.data4[4],
        guid.data4[5],
        guid.data4[6],
        guid.data4[7]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_hevc_main_and_main10_format_flags() {
        // 8-bit 4:2:0, log2_max_poc_lsb = 8 (minus4 = 4)
        let main8 = PicParamsHevc::encode_format_and_sequence_flags(1, 8, 8, 8);
        assert_eq!(main8 & 0x03, 1); // chroma_format_idc = 1
        assert_eq!((main8 >> 3) & 0x07, 0); // bit_depth_luma_minus8 = 0
        assert_eq!((main8 >> 6) & 0x07, 0); // bit_depth_chroma_minus8 = 0
        assert_eq!((main8 >> 9) & 0x0f, 4); // log2_max_poc_lsb_minus4 = 4

        // 10-bit 4:2:0 Main10 (P010), log2_max_poc_lsb = 8 (minus4 = 4)
        let main10 = PicParamsHevc::encode_format_and_sequence_flags(1, 10, 10, 8);
        assert_eq!(main10 & 0x03, 1); // chroma_format_idc = 1
        assert_eq!((main10 >> 3) & 0x07, 2); // bit_depth_luma_minus8 = 2
        assert_eq!((main10 >> 6) & 0x07, 2); // bit_depth_chroma_minus8 = 2
        assert_eq!((main10 >> 9) & 0x0f, 4); // log2_max_poc_lsb_minus4 = 4
    }
}

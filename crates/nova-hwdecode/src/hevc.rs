//! Minimal HEVC parameter-set and slice-header reader for D3D11VA.
//!
//! Supports progressive 8-bit 4:2:0 HEVC Main (`NV12`) and 10-bit 4:2:0 HEVC
//! Main10 (`P010`) with explicit short-term RPS in the slice header, no tiles,
//! no scaling lists and no long-term refs. Unsupported bitstream features
//! return typed [`FallbackReason`] diagnostics so callers can cleanly fall
//! back to software decoding.

use crate::bitstream::{rbsp, BitReader};
use crate::{Error, FallbackReason, OutputFormat, Result};

#[derive(Clone, Debug, Default)]
pub struct SpsHevc {
    pub sps_id: u32,
    pub general_profile_idc: u8,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_poc_lsb: u32,
    pub max_dec_pic_buffering_minus1: u32,
    pub log2_min_cb_minus3: u32,
    pub log2_diff_max_min_cb: u32,
    pub log2_min_tb_minus2: u32,
    pub log2_diff_max_min_tb: u32,
    pub max_transform_depth_inter: u32,
    pub max_transform_depth_intra: u32,
    pub scaling_list_enabled: bool,
    pub amp_enabled: bool,
    pub sao_enabled: bool,
    pub pcm_enabled: bool,
    pub num_short_term_rps: u32,
    pub long_term_ref_pics: bool,
    pub temporal_mvp: bool,
    pub strong_intra_smoothing: bool,
    pub width: u32,
    pub height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    pub min_cb_width: u32,
    pub min_cb_height: u32,
}

impl SpsHevc {
    pub fn coded_size(&self) -> (u32, u32) {
        (self.coded_width, self.coded_height)
    }

    /// True when the SPS encodes 10-bit luma/chroma (HEVC Main10 -> P010).
    pub fn is_main10(&self) -> bool {
        self.bit_depth_luma == 10 && self.bit_depth_chroma == 10
    }

    /// DXGI surface format required by this SPS (`NV12` for 8-bit, `P010` for 10-bit).
    pub fn output_format(&self) -> OutputFormat {
        if self.is_main10() {
            OutputFormat::P010
        } else {
            OutputFormat::Nv12
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct PpsHevc {
    pub pps_id: u32,
    pub sps_id: u32,
    pub dependent_slice_segments: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u32,
    pub sign_data_hiding: bool,
    pub cabac_init_present: bool,
    pub num_ref_idx_l0_default: u32,
    pub num_ref_idx_l1_default: u32,
    pub init_qp_minus26: i32,
    pub constrained_intra_pred: bool,
    pub transform_skip: bool,
    pub cu_qp_delta_enabled: bool,
    pub diff_cu_qp_delta_depth: u32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass: bool,
    pub tiles_enabled: bool,
    pub entropy_coding_sync: bool,
    pub loop_filter_across_slices: bool,
    pub deblocking_override_enabled: bool,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub lists_modification_present: bool,
    pub log2_parallel_merge_level_minus2: u32,
    pub slice_header_extension_present: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Rps {
    pub num_negative: usize,
    pub num_positive: usize,
    pub delta_poc: Vec<i32>,
    pub used: Vec<bool>,
    pub bits: u32,
}

impl Rps {
    /// Used negative refs first, then used positive refs; POC offsets relative
    /// to the current picture.
    pub fn used_deltas(&self) -> (Vec<i32>, Vec<i32>) {
        let mut before = Vec::new();
        let mut after = Vec::new();
        for (index, &delta) in self.delta_poc.iter().enumerate() {
            if !self.used[index] {
                continue;
            }
            if index < self.num_negative {
                before.push(delta);
            } else {
                after.push(delta);
            }
        }
        (before, after)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SliceHevc {
    pub temporal_id: u8,
    pub pps_id: u32,
    pub first_slice: bool,
    pub idr: bool,
    pub irap: bool,
    pub slice_type: u32,
    pub poc_lsb: u32,
    pub rps: Rps,
    pub rps_from_sps: bool,
    pub num_ref_idx_l0: u32,
    pub num_ref_idx_l1: u32,
    pub temporal_mvp: bool,
    pub slice_qp_delta: i32,
}

impl SliceHevc {
    pub fn is_intra(&self) -> bool {
        self.slice_type == 2
    }

    pub fn is_b(&self) -> bool {
        self.slice_type == 0
    }
}

fn parse_profile_tier_level(r: &mut BitReader<'_>, max_sub_layers_minus1: u32) -> Result<u8> {
    let first = r.u(8)? as u8; // profile_space (2) + tier (1) + general_profile_idc (5)
    let general_profile_idc = first & 0x1f;
    for _ in 0..4 {
        r.u(8)?; // compatibility flags
    }
    for _ in 0..6 {
        r.u(8)?; // constraint flags
    }
    r.u(8)?; // general_level_idc
    if max_sub_layers_minus1 > 0 {
        let count = max_sub_layers_minus1 as usize;
        let mut profile_present = [false; 7];
        let mut level_present = [false; 7];
        for i in 0..count {
            profile_present[i] = r.u(1)? == 1;
            level_present[i] = r.u(1)? == 1;
        }
        let reserved = 2 * (8 - max_sub_layers_minus1 as usize);
        for _ in 0..reserved {
            r.u(1)?;
        }
        for i in 0..count {
            if profile_present[i] {
                for _ in 0..11 {
                    r.u(8)?;
                }
            }
            if level_present[i] {
                r.u(8)?;
            }
        }
    }
    Ok(general_profile_idc)
}

pub fn parse_sps(nal: &[u8]) -> Result<SpsHevc> {
    if nal.len() < 3 || (nal[0] >> 1) & 0x3f != 33 {
        return Err(Error::bitstream("not an HEVC SPS NAL"));
    }
    let payload = rbsp(&nal[2..]);
    let mut r = BitReader::new(&payload);
    let _vps_id = r.u(4)?;
    let max_sub_layers_minus1 = r.u(3)?;
    let _temporal_id_nesting = r.u(1)?;
    let general_profile_idc = parse_profile_tier_level(&mut r, max_sub_layers_minus1)?;
    let mut sps = SpsHevc {
        sps_id: r.ue()?,
        general_profile_idc,
        chroma_format_idc: r.ue()?,
        ..Default::default()
    };
    if sps.chroma_format_idc != 1 {
        return Err(Error::unsupported_with_reason(
            FallbackReason::UnsupportedChromaSubsampling,
            format!(
                "only 4:2:0 HEVC is supported (chroma_format_idc {})",
                sps.chroma_format_idc
            ),
        ));
    }
    sps.width = r.ue()?;
    sps.height = r.ue()?;
    sps.coded_width = sps.width;
    sps.coded_height = sps.height;
    if r.u(1)? == 1 {
        let left = r.ue()?;
        let right = r.ue()?;
        let top = r.ue()?;
        let bottom = r.ue()?;
        sps.width = sps.width.saturating_sub((left + right) * 2);
        sps.height = sps.height.saturating_sub((top + bottom) * 2);
    }
    sps.bit_depth_luma = 8 + r.ue()?;
    sps.bit_depth_chroma = 8 + r.ue()?;
    if !matches!(
        (sps.bit_depth_luma, sps.bit_depth_chroma),
        (8, 8) | (10, 10)
    ) {
        return Err(Error::unsupported_with_reason(
            FallbackReason::UnsupportedBitDepth,
            format!(
                "only 8-bit (NV12) and 10-bit (P010) HEVC are supported (got {}/{}-bit)",
                sps.bit_depth_luma, sps.bit_depth_chroma
            ),
        ));
    }
    sps.log2_max_poc_lsb = 4 + r.ue()?;
    let ordering_present = r.u(1)? == 1;
    let start = if ordering_present {
        0
    } else {
        max_sub_layers_minus1
    };
    for _ in start..=max_sub_layers_minus1 {
        sps.max_dec_pic_buffering_minus1 = r.ue()?;
        let _max_num_reorder = r.ue()?;
        let _max_latency = r.ue()?;
    }
    sps.log2_min_cb_minus3 = r.ue()?;
    sps.log2_diff_max_min_cb = r.ue()?;
    sps.log2_min_tb_minus2 = r.ue()?;
    sps.log2_diff_max_min_tb = r.ue()?;
    sps.max_transform_depth_inter = r.ue()?;
    sps.max_transform_depth_intra = r.ue()?;
    sps.scaling_list_enabled = r.u(1)? == 1;
    if sps.scaling_list_enabled && r.u(1)? == 1 {
        return Err(Error::unsupported_with_reason(
            FallbackReason::UnsupportedBitstreamFeature,
            "HEVC SPS scaling lists are not implemented",
        ));
    }
    sps.amp_enabled = r.u(1)? == 1;
    sps.sao_enabled = r.u(1)? == 1;
    sps.pcm_enabled = r.u(1)? == 1;
    if sps.pcm_enabled {
        let _pcm_luma = r.u(4)?;
        let _pcm_chroma = r.u(4)?;
        let _pcm_min_cb = r.ue()?;
        let _pcm_diff = r.ue()?;
        let _pcm_filter_disabled = r.u(1)?;
    }
    sps.num_short_term_rps = r.ue()?;
    if sps.num_short_term_rps > 0 {
        return Err(Error::unsupported_with_reason(
            FallbackReason::UnsupportedBitstreamFeature,
            "HEVC SPS short-term RPS tables are not implemented (slice RPS only)",
        ));
    }
    sps.long_term_ref_pics = r.u(1)? == 1;
    if sps.long_term_ref_pics {
        let count = r.ue()?;
        for _ in 0..count {
            r.u(sps.log2_max_poc_lsb)?;
            r.u(1)?;
        }
        return Err(Error::unsupported_with_reason(
            FallbackReason::UnsupportedBitstreamFeature,
            "HEVC long-term reference pictures",
        ));
    }
    sps.temporal_mvp = r.u(1)? == 1;
    sps.strong_intra_smoothing = r.u(1)? == 1;
    let min_cb = 1u32 << (sps.log2_min_cb_minus3 + 3);
    sps.min_cb_width = sps.coded_width.div_ceil(min_cb);
    sps.min_cb_height = sps.coded_height.div_ceil(min_cb);
    Ok(sps)
}

pub fn parse_pps(nal: &[u8]) -> Result<PpsHevc> {
    if nal.len() < 3 || (nal[0] >> 1) & 0x3f != 34 {
        return Err(Error::bitstream("not an HEVC PPS NAL"));
    }
    let payload = rbsp(&nal[2..]);
    let mut r = BitReader::new(&payload);
    let mut pps = PpsHevc {
        pps_id: r.ue()?,
        sps_id: r.ue()?,
        dependent_slice_segments: r.u(1)? == 1,
        output_flag_present: r.u(1)? == 1,
        num_extra_slice_header_bits: r.u(3)?,
        sign_data_hiding: r.u(1)? == 1,
        cabac_init_present: r.u(1)? == 1,
        num_ref_idx_l0_default: r.ue()? + 1,
        num_ref_idx_l1_default: r.ue()? + 1,
        init_qp_minus26: r.se()?,
        constrained_intra_pred: r.u(1)? == 1,
        transform_skip: r.u(1)? == 1,
        cu_qp_delta_enabled: r.u(1)? == 1,
        ..Default::default()
    };
    if pps.cu_qp_delta_enabled {
        pps.diff_cu_qp_delta_depth = r.ue()?;
    }
    pps.cb_qp_offset = r.se()?;
    pps.cr_qp_offset = r.se()?;
    pps.slice_chroma_qp_offsets_present = r.u(1)? == 1;
    pps.weighted_pred = r.u(1)? == 1;
    pps.weighted_bipred = r.u(1)? == 1;
    pps.transquant_bypass = r.u(1)? == 1;
    pps.tiles_enabled = r.u(1)? == 1;
    pps.entropy_coding_sync = r.u(1)? == 1;
    if pps.tiles_enabled {
        return Err(Error::unsupported_with_reason(
            FallbackReason::UnsupportedBitstreamFeature,
            "HEVC tiles are not implemented",
        ));
    }
    pps.loop_filter_across_slices = r.u(1)? == 1;
    let deblocking_present = r.u(1)? == 1;
    if deblocking_present {
        pps.deblocking_override_enabled = r.u(1)? == 1;
        pps.deblocking_disabled = r.u(1)? == 1;
        if !pps.deblocking_disabled {
            pps.beta_offset_div2 = r.se()?;
            pps.tc_offset_div2 = r.se()?;
        }
    }
    if r.u(1)? == 1 {
        return Err(Error::unsupported_with_reason(
            FallbackReason::UnsupportedBitstreamFeature,
            "HEVC PPS scaling lists are not implemented",
        ));
    }
    pps.lists_modification_present = r.u(1)? == 1;
    pps.log2_parallel_merge_level_minus2 = r.ue()?;
    pps.slice_header_extension_present = r.u(1)? == 1;
    Ok(pps)
}

/// Parse just enough of a slice header to select its PPS.
pub fn slice_pps_id(nal: &[u8]) -> Result<u32> {
    if nal.len() < 3 {
        return Err(Error::bitstream("truncated HEVC slice NAL"));
    }
    let nal_type = (nal[0] >> 1) & 0x3f;
    let payload = rbsp(&nal[2..]);
    let mut r = BitReader::new(&payload);
    let _first_slice = r.u(1)?;
    if (16..=23).contains(&nal_type) {
        let _no_output = r.u(1)?;
    }
    r.ue()
}

pub fn parse_slice(nal: &[u8], sps: &SpsHevc, pps: &PpsHevc) -> Result<SliceHevc> {
    if nal.len() < 3 {
        return Err(Error::bitstream("truncated HEVC slice NAL"));
    }
    let nal_type = (nal[0] >> 1) & 0x3f;
    let temporal_id = nal[1] & 0x07;
    if temporal_id == 0 {
        return Err(Error::bitstream("HEVC NAL with temporal_id_plus1 0"));
    }
    let payload = rbsp(&nal[2..]);
    let mut r = BitReader::new(&payload);
    let mut slice = SliceHevc {
        temporal_id: temporal_id - 1,
        first_slice: r.u(1)? == 1,
        irap: (16..=23).contains(&nal_type),
        idr: matches!(nal_type, 19 | 20),
        ..Default::default()
    };
    if slice.irap {
        let _no_output_of_prior = r.u(1)?;
    }
    let _pps_id = r.ue()?;
    slice.pps_id = _pps_id;
    if !slice.first_slice {
        return Err(Error::unsupported_with_reason(
            FallbackReason::UnsupportedBitstreamFeature,
            "HEVC multi-slice access units are not implemented",
        ));
    }
    slice.slice_type = r.ue()?;
    if slice.slice_type > 2 {
        return Err(Error::bitstream(format!(
            "invalid HEVC slice_type {}",
            slice.slice_type
        )));
    }
    if slice.idr {
        slice.poc_lsb = 0;
    } else {
        slice.poc_lsb = r.u(sps.log2_max_poc_lsb)?;
        slice.rps_from_sps = r.u(1)? == 1;
        let start_bits = r.remaining();
        if slice.rps_from_sps {
            if sps.num_short_term_rps == 0 {
                return Err(Error::bitstream("slice references an absent SPS RPS table"));
            }
            let bits = 32 - (sps.num_short_term_rps - 1).leading_zeros();
            r.u(bits)?;
            return Err(Error::unsupported_with_reason(
                FallbackReason::UnsupportedBitstreamFeature,
                "HEVC slice using an SPS short-term RPS is not implemented",
            ));
        }
        let num_negative = r.ue()? as usize;
        let num_positive = r.ue()? as usize;
        if num_negative > 8 || num_positive > 8 {
            return Err(Error::unsupported_with_reason(
                FallbackReason::UnsupportedBitstreamFeature,
                "more than 16 HEVC RPS entries",
            ));
        }
        let mut rps = Rps {
            num_negative,
            num_positive,
            ..Default::default()
        };
        let mut prev = 0i32;
        for _ in 0..rps.num_negative {
            let delta = r.ue()? as i32 + 1;
            prev -= delta;
            rps.delta_poc.push(prev);
            rps.used.push(r.u(1)? == 1);
        }
        prev = 0;
        for _ in 0..rps.num_positive {
            let delta = r.ue()? as i32 + 1;
            prev += delta;
            rps.delta_poc.push(prev);
            rps.used.push(r.u(1)? == 1);
        }
        rps.bits = (start_bits - r.remaining()) as u32;
        slice.rps = rps;
        if sps.long_term_ref_pics {
            return Err(Error::unsupported_with_reason(
                FallbackReason::UnsupportedBitstreamFeature,
                "HEVC slice long-term RPS",
            ));
        }
        slice.temporal_mvp = sps.temporal_mvp && r.u(1)? == 1;
    }
    if sps.sao_enabled {
        let _sao_luma = r.u(1)?;
        let _sao_chroma = r.u(1)?;
    }
    slice.num_ref_idx_l0 = 0;
    slice.num_ref_idx_l1 = 0;
    if !slice.is_intra() {
        slice.num_ref_idx_l0 = pps.num_ref_idx_l0_default;
        slice.num_ref_idx_l1 = pps.num_ref_idx_l1_default;
        if r.u(1)? == 1 {
            slice.num_ref_idx_l0 = r.ue()? + 1;
            if slice.is_b() {
                slice.num_ref_idx_l1 = r.ue()? + 1;
            }
        }
        if slice.num_ref_idx_l0 > 15 || slice.num_ref_idx_l1 > 15 {
            return Err(Error::unsupported_with_reason(
                FallbackReason::UnsupportedBitstreamFeature,
                "more than 15 HEVC reference indices",
            ));
        }
    }
    if slice.is_b() {
        let _mvd_l1_zero = r.u(1)?;
    }
    if slice.temporal_mvp && slice.is_b() {
        let collocated_from_l0 = r.u(1)? == 1;
        let count = if collocated_from_l0 {
            slice.num_ref_idx_l0
        } else {
            slice.num_ref_idx_l1
        };
        if count > 1 {
            let _collocated_ref_idx = r.ue()?;
        }
    }
    if !slice.is_intra() {
        let _five_minus_max_num_merge_cand = r.ue()?;
    }
    slice.slice_qp_delta = r.se()?;
    Ok(slice)
}

/// HEVC POC state, temporal-id-0 pictures only.
#[derive(Default)]
pub struct PocStateHevc {
    prev_lsb: u32,
    prev_msb: i32,
}

impl PocStateHevc {
    pub fn reset(&mut self) {
        self.prev_lsb = 0;
        self.prev_msb = 0;
    }

    pub fn compute(&self, sps: &SpsHevc, slice: &SliceHevc) -> i32 {
        if slice.idr {
            return 0;
        }
        let max_lsb = 1i32 << sps.log2_max_poc_lsb;
        let lsb = slice.poc_lsb as i32;
        let prev_lsb = self.prev_lsb as i32;
        let prev_msb = self.prev_msb;
        let msb = if lsb < prev_lsb && prev_lsb - lsb >= max_lsb / 2 {
            prev_msb + max_lsb
        } else if lsb > prev_lsb && lsb - prev_lsb > max_lsb / 2 {
            prev_msb - max_lsb
        } else {
            prev_msb
        };
        msb + lsb
    }

    pub fn commit(&mut self, sps: &SpsHevc, slice: &SliceHevc, poc: i32) {
        if slice.temporal_id == 0 {
            self.prev_lsb = slice.poc_lsb;
            self.prev_msb = poc - slice.poc_lsb as i32;
            let _ = sps;
        }
    }
}

#[derive(Debug, Default)]
pub struct Hvcc {
    pub vps: Vec<Vec<u8>>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

pub fn parse_hvcc(data: &[u8]) -> Result<Hvcc> {
    if data.len() < 23 || data[0] != 1 {
        return Err(Error::bitstream("unsupported hvcC configuration"));
    }
    match data[21] & 0x03 {
        0 | 1 | 3 => {}
        other => return Err(Error::bitstream(format!("invalid NAL length bits {other}"))),
    }
    let arrays = data[22] as usize;
    let mut pos = 23usize;
    let mut out = Hvcc::default();
    for _ in 0..arrays {
        if pos + 3 > data.len() {
            return Err(Error::bitstream("truncated hvcC array"));
        }
        let nal_type = data[pos] & 0x3f;
        pos += 1;
        let count = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        for _ in 0..count {
            if pos + 2 > data.len() {
                return Err(Error::bitstream("truncated hvcC NAL length"));
            }
            let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if len == 0 || pos + len > data.len() {
                return Err(Error::bitstream("invalid hvcC NAL length"));
            }
            let nal = data[pos..pos + len].to_vec();
            pos += len;
            match nal_type {
                32 => out.vps.push(nal),
                33 => out.sps.push(nal),
                34 => out.pps.push(nal),
                _ => {}
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct BitWriter {
        bits: Vec<bool>,
    }

    impl BitWriter {
        fn u(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.bits.push((value >> shift) & 1 == 1);
            }
        }

        fn ue(&mut self, value: u32) {
            let code = value + 1;
            let len = 32 - code.leading_zeros();
            for _ in 0..len - 1 {
                self.bits.push(false);
            }
            self.u(code, len);
        }

        fn se(&mut self, value: i32) {
            if value <= 0 {
                self.ue((-value as u32) * 2);
            } else {
                self.ue(value as u32 * 2 - 1);
            }
        }

        fn finish(mut self) -> Vec<u8> {
            self.bits.push(true);
            while !self.bits.len().is_multiple_of(8) {
                self.bits.push(false);
            }
            let mut out = Vec::with_capacity(self.bits.len() / 8);
            for chunk in self.bits.chunks(8) {
                let mut byte = 0u8;
                for &bit in chunk {
                    byte = (byte << 1) | u8::from(bit);
                }
                out.push(byte);
            }
            out
        }
    }

    fn sps_nal_with_depth(
        profile_idc: u32,
        bit_depth_minus8: u32,
        num_short_term_rps: u32,
        long_term: bool,
    ) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.u(0, 4);
        w.u(0, 3);
        w.u(1, 1);
        w.u(profile_idc & 0x1f, 8);
        for _ in 0..11 {
            w.u(120, 8);
        }
        w.ue(0);
        w.ue(1);
        w.ue(1920);
        w.ue(1088);
        w.u(1, 1);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(4);
        w.ue(bit_depth_minus8);
        w.ue(bit_depth_minus8);
        w.ue(4);
        w.u(1, 1);
        w.ue(4);
        w.ue(0);
        w.ue(0);
        w.ue(1);
        w.ue(1);
        w.ue(0);
        w.ue(3);
        w.ue(0);
        w.ue(0);
        w.u(0, 1);
        w.u(0, 1);
        w.u(0, 1);
        w.u(0, 1);
        w.ue(num_short_term_rps);
        w.u(u32::from(long_term), 1);
        if long_term {
            w.ue(0);
        }
        w.u(1, 1);
        w.u(1, 1);
        let mut nal = vec![33 << 1, 1];
        nal.extend(w.finish());
        nal
    }

    fn sps_nal(num_short_term_rps: u32, long_term: bool) -> Vec<u8> {
        sps_nal_with_depth(1, 0, num_short_term_rps, long_term)
    }

    fn pps_nal(tiles: bool) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.ue(0);
        w.ue(0);
        w.u(0, 1);
        w.u(0, 1);
        w.u(0, 3);
        w.u(0, 1);
        w.u(0, 1);
        w.ue(0);
        w.ue(0);
        w.se(0);
        w.u(0, 1);
        w.u(0, 1);
        w.u(1, 1);
        w.ue(0);
        w.se(0);
        w.se(0);
        w.u(0, 1);
        w.u(0, 1);
        w.u(0, 1);
        w.u(0, 1);
        w.u(u32::from(tiles), 1);
        w.u(1, 1);
        w.u(1, 1);
        w.u(0, 1);
        w.u(0, 1);
        w.u(0, 1);
        w.ue(0);
        w.u(0, 1);
        let mut nal = vec![34 << 1, 1];
        nal.extend(w.finish());
        nal
    }

    fn p_slice(override_l0: Option<u32>) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.u(1, 1);
        w.ue(0);
        w.ue(1);
        w.u(4, 8);
        w.u(0, 1);
        w.ue(1);
        w.ue(0);
        w.ue(3);
        w.u(1, 1);
        w.u(1, 1);
        match override_l0 {
            Some(refs) => {
                w.u(1, 1);
                w.ue(refs - 1);
            }
            None => w.u(0, 1),
        }
        w.ue(3);
        w.se(19);
        let mut nal = vec![1 << 1, 1];
        nal.extend(w.finish());
        nal
    }

    #[test]
    fn parses_hevc_sps_pps_and_slice_rps() {
        let sps = parse_sps(&sps_nal(0, false)).unwrap();
        assert_eq!(sps.general_profile_idc, 1);
        assert_eq!(sps.bit_depth_luma, 8);
        assert_eq!(sps.bit_depth_chroma, 8);
        assert!(!sps.is_main10());
        assert_eq!(sps.output_format(), OutputFormat::Nv12);
        assert_eq!(sps.coded_width, 1920);
        assert_eq!(sps.coded_height, 1088);
        assert_eq!(sps.width, 1920);
        assert_eq!(sps.height, 1080);
        assert_eq!(sps.min_cb_width, 120);
        assert_eq!(sps.min_cb_height, 68);
        let pps = parse_pps(&pps_nal(false)).unwrap();
        let slice = parse_slice(&p_slice(Some(2)), &sps, &pps).unwrap();
        assert_eq!(slice.num_ref_idx_l0, 2);
        assert_eq!(slice.poc_lsb, 4);
        assert_eq!(slice.rps.bits, 10);
        assert_eq!(slice.rps.used_deltas().0, vec![-4]);
    }

    #[test]
    fn parses_hevc_main10_10bit_sps() {
        let sps = parse_sps(&sps_nal_with_depth(2, 2, 0, false)).unwrap();
        assert_eq!(sps.general_profile_idc, 2);
        assert_eq!(sps.bit_depth_luma, 10);
        assert_eq!(sps.bit_depth_chroma, 10);
        assert!(sps.is_main10());
        assert_eq!(sps.output_format(), OutputFormat::P010);
        assert_eq!(sps.width, 1920);
        assert_eq!(sps.height, 1080);
    }

    #[test]
    fn rejects_hevc_12bit_with_fallback_reason() {
        let err = parse_sps(&sps_nal_with_depth(4, 4, 0, false)).unwrap_err();
        assert!(err.should_fallback_to_software());
        assert_eq!(
            err.fallback_reason(),
            Some(FallbackReason::UnsupportedBitDepth)
        );
    }

    #[test]
    fn hevc_poc_wraps() {
        let sps = parse_sps(&sps_nal(0, false)).unwrap();
        let pps = parse_pps(&pps_nal(false)).unwrap();
        let mut slice = parse_slice(&p_slice(None), &sps, &pps).unwrap();
        let mut state = PocStateHevc {
            prev_lsb: 250,
            prev_msb: 0,
        };
        slice.poc_lsb = 2;
        assert_eq!(state.compute(&sps, &slice), 258);
        state.commit(&sps, &slice, 258);
        assert_eq!(state.prev_lsb, 2);
        assert_eq!(state.prev_msb, 256);
    }

    #[test]
    fn rejects_hevc_truncated_and_unsupported() {
        assert!(parse_sps(&sps_nal(0, false)[..20]).is_err());
        let rps_err = parse_sps(&sps_nal(1, false)).unwrap_err();
        assert_eq!(
            rps_err.fallback_reason(),
            Some(FallbackReason::UnsupportedBitstreamFeature)
        );
        let lt_err = parse_sps(&sps_nal(0, true)).unwrap_err();
        assert_eq!(
            lt_err.fallback_reason(),
            Some(FallbackReason::UnsupportedBitstreamFeature)
        );
        let sps = parse_sps(&sps_nal(0, false)).unwrap();
        let pps = parse_pps(&pps_nal(false)).unwrap();
        let mut bad = p_slice(None);
        bad[2] = 0b0000_0110; // slice_type 3
        assert!(parse_slice(&bad, &sps, &pps).is_err());
        let tile_err = parse_pps(&pps_nal(true)).unwrap_err();
        assert_eq!(
            tile_err.fallback_reason(),
            Some(FallbackReason::UnsupportedBitstreamFeature)
        );
        assert!(parse_hvcc(&[1, 0, 0]).is_err());
    }
}

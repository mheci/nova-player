//! Minimal H.264 bitstream reader for the D3D11VA picture-parameter buffers.
//!
//! This is not a decoder: it extracts exactly the SPS/PPS/slice-header fields
//! DXVA needs. Anything outside that contract (FMO, separate colour planes,
//! 10-bit, POC type 1, MMCO forms we do not implement) is rejected instead of
//! guessed, so a bad parameter buffer never reaches the driver.

use crate::{Error, Result};

#[derive(Clone, Debug, Default)]
pub struct Sps {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub sps_id: u32,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    pub log2_max_poc_lsb: u32,
    pub delta_pic_order_always_zero: bool,
    pub max_num_ref_frames: u32,
    pub width_mbs: u32,
    pub height_mbs: u32,
    pub frame_mbs_only: bool,
    pub mb_aff: bool,
    pub direct_8x8: bool,
    pub crop_left: u32,
    pub crop_right: u32,
    pub crop_top: u32,
    pub crop_bottom: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Pps {
    pub pps_id: u32,
    pub sps_id: u32,
    pub entropy_coding: bool,
    pub bottom_field_pic_order_present: bool,
    pub l0_default: u32,
    pub l1_default: u32,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u32,
    pub pic_init_qp: i32,
    pub pic_init_qs: i32,
    pub chroma_qp_index_offset: i32,
    pub second_chroma_qp_index_offset: i32,
    pub deblocking_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mmco {
    RemoveShort(u32),
    ClearAll,
}

#[derive(Clone, Debug, Default)]
pub struct SliceHeader {
    pub first_mb_in_slice: u32,
    pub slice_type: u32,
    pub pps_id: u32,
    pub frame_num: u32,
    pub field_pic: bool,
    pub bottom_field: bool,
    pub idr: bool,
    pub nal_ref_idc: u8,
    pub poc_lsb: u32,
    pub delta_poc_bottom: i32,
    pub num_ref_idx_l0: u32,
    pub num_ref_idx_l1: u32,
    pub direct_spatial_mv_pred: bool,
    pub mmco: Vec<Mmco>,
    pub no_output_of_prior: bool,
    pub slice_qp_delta: i32,
    pub disable_deblocking: u32,
    pub alpha_offset: i32,
    pub beta_offset: i32,
}

impl SliceHeader {
    pub fn is_intra(&self) -> bool {
        matches!(self.slice_type % 5, 2 | 4)
    }

    pub fn is_b(&self) -> bool {
        self.slice_type % 5 == 1
    }
}

pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() * 8 - self.bit
    }

    /// H.264 `more_rbsp_data()`: true unless only the trailing stop bit and
    /// zero padding remain. Without this, the PPS optional block reads the
    /// stop bit as `pic_scaling_matrix_present_flag` and overruns.
    pub(crate) fn more_rbsp_data(&self) -> bool {
        let total = self.data.len() * 8;
        for position in (self.bit..total).rev() {
            let byte = self.data[position / 8];
            if (byte >> (7 - position % 8)) & 1 == 1 {
                return position > self.bit;
            }
        }
        false
    }

    pub(crate) fn u(&mut self, n: u32) -> Result<u32> {
        if n > 32 || self.remaining() < n as usize {
            return Err(Error::bitstream("truncated RBSP"));
        }
        let mut value = 0u32;
        for _ in 0..n {
            let byte = self.data[self.bit / 8];
            let shift = 7 - (self.bit % 8);
            value = (value << 1) | ((byte >> shift) & 1) as u32;
            self.bit += 1;
        }
        Ok(value)
    }

    pub(crate) fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0u32;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(Error::bitstream("Exp-Golomb value too large"));
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        Ok((1u32 << zeros) - 1 + self.u(zeros)?)
    }

    pub(crate) fn se(&mut self) -> Result<i32> {
        let code = self.ue()?;
        if code & 1 == 1 {
            Ok(code.div_ceil(2) as i32)
        } else {
            Ok(-((code / 2) as i32))
        }
    }
}

/// Remove emulation-prevention bytes (`00 00 03` -> `00 00`).
pub fn rbsp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0usize;
    for &byte in data {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Split Annex B data into NAL units, excluding start codes.
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut start = None;
    let mut i = 0usize;
    while i + 2 < data.len() {
        let sc3 = data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1;
        if sc3 {
            if let Some(s) = start {
                nals.push(&data[s..i]);
            }
            start = Some(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        if s < data.len() {
            nals.push(&data[s..]);
        }
    }
    nals
}

pub fn is_start_code(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])
}

#[derive(Debug, Default)]
pub struct Avcc {
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

/// Parse an avcC record. Annex B extradata is split into NAL units instead.
pub fn parse_avcc(data: &[u8]) -> Result<Avcc> {
    if is_start_code(data) {
        let mut out = Avcc::default();
        for nal in split_annexb(data) {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1f {
                7 => out.sps.push(nal.to_vec()),
                8 => out.pps.push(nal.to_vec()),
                _ => {}
            }
        }
        return Ok(out);
    }
    if data.len() < 7 || data[0] != 1 {
        return Err(Error::bitstream("unsupported avcC configuration"));
    }
    match data[4] & 0x03 {
        0 | 1 | 3 => {}
        other => return Err(Error::bitstream(format!("invalid NAL length bits {other}"))),
    }
    let mut pos = 5usize;
    let count_sps = (data[pos] & 0x1f) as usize;
    pos += 1;
    let sps = read_avcc_entries(data, &mut pos, count_sps)?;
    if pos >= data.len() {
        return Err(Error::bitstream("truncated avcC PPS count"));
    }
    let count_pps = data[pos] as usize;
    pos += 1;
    let pps = read_avcc_entries(data, &mut pos, count_pps)?;
    if sps.is_empty() || pps.is_empty() {
        return Err(Error::bitstream("avcC has no SPS/PPS"));
    }
    Ok(Avcc { sps, pps })
}

fn read_avcc_entries(data: &[u8], pos: &mut usize, count: usize) -> Result<Vec<Vec<u8>>> {
    let mut list = Vec::with_capacity(count);
    for _ in 0..count {
        if *pos + 2 > data.len() {
            return Err(Error::bitstream("truncated avcC entry"));
        }
        let len = u16::from_be_bytes([data[*pos], data[*pos + 1]]) as usize;
        *pos += 2;
        if len == 0 || *pos + len > data.len() {
            return Err(Error::bitstream("invalid avcC entry length"));
        }
        list.push(data[*pos..*pos + len].to_vec());
        *pos += len;
    }
    Ok(list)
}

fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Result<()> {
    let mut last = 8i32;
    let mut next = 8i32;
    for _ in 0..size {
        if next != 0 {
            let delta = r.se()?;
            next = (last + delta + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Ok(())
}

pub fn parse_sps(nal: &[u8]) -> Result<Sps> {
    if nal.len() < 4 || nal[0] & 0x1f != 7 {
        return Err(Error::bitstream("not an H.264 SPS NAL"));
    }
    let payload = rbsp(&nal[1..]);
    let mut r = BitReader::new(&payload);
    let mut sps = Sps {
        profile_idc: r.u(8)? as u8,
        ..Default::default()
    };
    let _constraint = r.u(8)?;
    sps.level_idc = r.u(8)? as u8;
    sps.sps_id = r.ue()?;
    if matches!(
        sps.profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        sps.chroma_format_idc = r.ue()?;
        if sps.chroma_format_idc == 3 {
            let _separate_colour_plane = r.u(1)?;
            return Err(Error::unsupported(
                "separate colour planes are not supported by the D3D11VA NV12 path",
            ));
        }
        sps.bit_depth_luma = 8 + r.ue()?;
        sps.bit_depth_chroma = 8 + r.ue()?;
        let _qpprime_y_zero = r.u(1)?;
        if r.u(1)? == 1 {
            let lists = if sps.chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.u(1)? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    } else {
        sps.chroma_format_idc = 1;
        sps.bit_depth_luma = 8;
        sps.bit_depth_chroma = 8;
    }
    if sps.chroma_format_idc != 1 || sps.bit_depth_luma != 8 || sps.bit_depth_chroma != 8 {
        return Err(Error::unsupported(format!(
            "only 8-bit 4:2:0 H.264 is supported (chroma {}, {}-bit)",
            sps.chroma_format_idc, sps.bit_depth_luma
        )));
    }
    sps.log2_max_frame_num = 4 + r.ue()?;
    sps.poc_type = r.ue()?;
    match sps.poc_type {
        0 => sps.log2_max_poc_lsb = 4 + r.ue()?,
        1 => {
            sps.delta_pic_order_always_zero = r.u(1)? == 1;
            let _offset_non_ref = r.se()?;
            let _offset_top_bottom = r.se()?;
            let cycle = r.ue()?;
            for _ in 0..cycle {
                let _ = r.se()?;
            }
        }
        2 => {}
        other => return Err(Error::unsupported(format!("POC type {other}"))),
    }
    sps.max_num_ref_frames = r.ue()?;
    let _gaps = r.u(1)?;
    let width_mbs_minus1 = r.ue()?;
    let height_map_units_minus1 = r.ue()?;
    sps.frame_mbs_only = r.u(1)? == 1;
    if !sps.frame_mbs_only {
        sps.mb_aff = r.u(1)? == 1;
        if sps.mb_aff {
            return Err(Error::unsupported("H.264 MBAFF is not implemented"));
        }
        return Err(Error::unsupported("interlaced H.264 is not implemented"));
    }
    sps.direct_8x8 = r.u(1)? == 1;
    sps.width_mbs = width_mbs_minus1 + 1;
    sps.height_mbs = (height_map_units_minus1 + 1) * if sps.frame_mbs_only { 1 } else { 2 };
    if r.u(1)? == 1 {
        sps.crop_left = r.ue()?;
        sps.crop_right = r.ue()?;
        sps.crop_top = r.ue()?;
        sps.crop_bottom = r.ue()?;
    }
    let crop_x = 2u32;
    let crop_y = 2u32 * if sps.frame_mbs_only { 1 } else { 2 };
    sps.width = sps.width_mbs * 16 - (sps.crop_left + sps.crop_right) * crop_x;
    sps.height = sps.height_mbs * 16 - (sps.crop_top + sps.crop_bottom) * crop_y;
    if sps.max_num_ref_frames as usize > 16 {
        return Err(Error::unsupported("more than 16 H.264 reference frames"));
    }
    Ok(sps)
}

pub fn parse_pps(nal: &[u8]) -> Result<Pps> {
    if nal.len() < 2 || nal[0] & 0x1f != 8 {
        return Err(Error::bitstream("not an H.264 PPS NAL"));
    }
    let payload = rbsp(&nal[1..]);
    let mut r = BitReader::new(&payload);
    let mut pps = Pps {
        pps_id: r.ue()?,
        sps_id: r.ue()?,
        entropy_coding: r.u(1)? == 1,
        bottom_field_pic_order_present: r.u(1)? == 1,
        ..Default::default()
    };
    let groups = r.ue()?;
    if groups != 0 {
        return Err(Error::unsupported(
            "slice groups/FMO are not supported by D3D11 H264_VLD_NOFGT",
        ));
    }
    pps.l0_default = r.ue()? + 1;
    pps.l1_default = r.ue()? + 1;
    pps.weighted_pred = r.u(1)? == 1;
    pps.weighted_bipred_idc = r.u(2)?;
    pps.pic_init_qp = 26 + r.se()?;
    pps.pic_init_qs = 26 + r.se()?;
    pps.chroma_qp_index_offset = r.se()?;
    pps.deblocking_present = r.u(1)? == 1;
    pps.constrained_intra_pred = r.u(1)? == 1;
    pps.redundant_pic_cnt_present = r.u(1)? == 1;
    pps.second_chroma_qp_index_offset = pps.chroma_qp_index_offset;
    if r.more_rbsp_data() {
        if r.u(1)? == 1 {
            let _transform_8x8 = r.u(1)?;
            if r.u(1)? == 1 {
                for i in 0..8 {
                    if r.u(1)? == 1 {
                        skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                    }
                }
            }
        }
        if r.more_rbsp_data() {
            pps.second_chroma_qp_index_offset = r.se()?;
        }
    }
    Ok(pps)
}

fn skip_ref_pic_list_modification(r: &mut BitReader<'_>, slice_type: u32) -> Result<()> {
    if matches!(slice_type % 5, 2 | 4) {
        return Ok(());
    }
    let lists = if slice_type % 5 == 1 { 2 } else { 1 };
    for _ in 0..lists {
        if r.u(1)? == 0 {
            continue;
        }
        loop {
            let idc = r.ue()?;
            if idc == 3 {
                break;
            }
            if idc > 3 {
                return Err(Error::bitstream(format!(
                    "invalid ref_pic_list_modification idc {idc}"
                )));
            }
            let _ = r.ue()?;
        }
    }
    Ok(())
}

fn skip_pred_weight_table(r: &mut BitReader<'_>, slice: &SliceHeader) -> Result<()> {
    let _luma_denom = r.ue()?;
    let _chroma_denom = r.ue()?;
    let lists = if slice.is_b() { 2 } else { 1 };
    for list in 0..lists {
        let count = if list == 0 {
            slice.num_ref_idx_l0
        } else {
            slice.num_ref_idx_l1
        };
        for _ in 0..count {
            if r.u(1)? == 1 {
                let _ = r.se()?;
                let _ = r.se()?;
            }
            if r.u(1)? == 1 {
                for _ in 0..2 {
                    let _ = r.se()?;
                    let _ = r.se()?;
                }
            }
        }
    }
    Ok(())
}

/// Parse the slice header fields the D3D11VA picture/slice buffers need.
pub fn parse_slice_header(nal: &[u8], sps: &Sps, pps: &Pps) -> Result<SliceHeader> {
    if nal.is_empty() {
        return Err(Error::bitstream("empty slice NAL"));
    }
    let metadata = nal
        .get(1..)
        .ok_or_else(|| Error::bitstream("truncated slice NAL"))?;
    let payload = rbsp(metadata);
    let mut r = BitReader::new(&payload);
    let mut slice = SliceHeader {
        first_mb_in_slice: r.ue()?,
        slice_type: r.ue()?,
        pps_id: r.ue()?,
        idr: nal[0] & 0x1f == 5,
        nal_ref_idc: (nal[0] >> 5) & 0x03,
        ..Default::default()
    };
    if slice.pps_id != pps.pps_id {
        return Err(Error::bitstream(format!(
            "slice uses PPS {} but only PPS {} was parsed",
            slice.pps_id, pps.pps_id
        )));
    }
    if slice.slice_type > 9 {
        return Err(Error::bitstream(format!(
            "invalid slice_type {}",
            slice.slice_type
        )));
    }
    let frame_num_bits = sps.log2_max_frame_num;
    slice.frame_num = r.u(frame_num_bits)?;
    if !sps.frame_mbs_only {
        slice.field_pic = r.u(1)? == 1;
        if slice.field_pic {
            slice.bottom_field = r.u(1)? == 1;
        }
    }
    if slice.idr {
        let _idr_pic_id = r.ue()?;
    }
    match sps.poc_type {
        0 => {
            slice.poc_lsb = r.u(sps.log2_max_poc_lsb)?;
            if pps.bottom_field_pic_order_present && !slice.field_pic {
                slice.delta_poc_bottom = r.se()?;
            }
        }
        1 if !sps.delta_pic_order_always_zero => {
            let _delta0 = r.se()?;
            if pps.bottom_field_pic_order_present && !slice.field_pic {
                let _delta1 = r.se()?;
            }
        }
        1 => {}
        _ => {}
    }
    if pps.redundant_pic_cnt_present {
        let _redundant = r.ue()?;
    }
    if slice.is_b() {
        slice.direct_spatial_mv_pred = r.u(1)? == 1;
    }
    slice.num_ref_idx_l0 = pps.l0_default;
    slice.num_ref_idx_l1 = pps.l1_default;
    if !slice.is_intra() && r.u(1)? == 1 {
        slice.num_ref_idx_l0 = r.ue()? + 1;
        if slice.is_b() {
            slice.num_ref_idx_l1 = r.ue()? + 1;
        }
        if slice.num_ref_idx_l0 > 32 || slice.num_ref_idx_l1 > 32 {
            return Err(Error::unsupported("more than 32 H.264 reference indices"));
        }
    }
    skip_ref_pic_list_modification(&mut r, slice.slice_type)?;
    if (pps.weighted_pred && matches!(slice.slice_type % 5, 0 | 3))
        || (pps.weighted_bipred_idc == 1 && slice.is_b())
    {
        skip_pred_weight_table(&mut r, &slice)?;
    }
    if slice.nal_ref_idc != 0 {
        if slice.idr {
            slice.no_output_of_prior = r.u(1)? == 1;
            let long_term = r.u(1)? == 1;
            if long_term {
                return Err(Error::unsupported(
                    "H.264 long-term reference (IDR long_term_reference_flag)",
                ));
            }
        } else if r.u(1)? == 1 {
            loop {
                let op = r.ue()?;
                match op {
                    0 => break,
                    1 | 3 => {
                        let diff = r.ue()?;
                        if op == 1 {
                            slice.mmco.push(Mmco::RemoveShort(diff));
                        } else {
                            let _long_idx = r.ue()?;
                            return Err(Error::unsupported(
                                "MMCO 3 (assign long-term frame index) is not implemented",
                            ));
                        }
                    }
                    2 => {
                        let _long_pic = r.ue()?;
                        return Err(Error::unsupported(
                            "MMCO 2 (unmark long-term) is not implemented",
                        ));
                    }
                    4 => {
                        let _max = r.ue()?;
                        return Err(Error::unsupported(
                            "MMCO 4 (max long-term frame index) is not implemented",
                        ));
                    }
                    5 => slice.mmco.push(Mmco::ClearAll),
                    6 => {
                        let _idx = r.ue()?;
                        return Err(Error::unsupported(
                            "MMCO 6 (current picture as long-term reference) is not implemented",
                        ));
                    }
                    other => {
                        return Err(Error::unsupported(format!(
                            "memory_management_control_operation {other}"
                        )));
                    }
                }
            }
        }
    }
    if pps.entropy_coding && !slice.is_intra() {
        let _cabac_init_idc = r.ue()?;
    }
    slice.slice_qp_delta = r.se()?;
    if matches!(slice.slice_type % 5, 3 | 4) {
        if slice.slice_type % 5 == 3 {
            let _sp_for_switch = r.u(1)?;
        }
        let _slice_qs_delta = r.se()?;
    }
    if pps.deblocking_present {
        slice.disable_deblocking = r.ue()?;
        if slice.disable_deblocking != 1 {
            slice.alpha_offset = r.se()?;
            slice.beta_offset = r.se()?;
        }
    }
    Ok(slice)
}

fn resolve_pps(nal: &[u8]) -> Result<u32> {
    if nal.len() < 2 {
        return Err(Error::bitstream("truncated slice NAL"));
    }
    let payload = rbsp(&nal[1..]);
    let mut r = BitReader::new(&payload);
    let _first_mb = r.ue()?;
    let _slice_type = r.ue()?;
    r.ue()
}

/// Parse the first three Exp-Golomb fields of a slice header, enough to pick
/// the PPS/SPS before the rest of the header can be interpreted.
pub fn slice_pps_id(nal: &[u8]) -> Result<u32> {
    resolve_pps(nal)
}

/// POC state for one H.264 stream (type 0 and 2 only).
#[derive(Default)]
pub struct PocState {
    prev_lsb: u32,
    prev_msb: i32,
}

impl PocState {
    pub fn reset(&mut self) {
        self.prev_lsb = 0;
        self.prev_msb = 0;
    }

    /// Returns (top, bottom) field order counts for a frame picture.
    pub fn compute(&self, sps: &Sps, slice: &SliceHeader) -> Result<(i32, i32)> {
        match sps.poc_type {
            0 => {
                if slice.idr {
                    return Ok((0, 0));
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
                let top = msb + lsb;
                Ok((top, top + slice.delta_poc_bottom))
            }
            2 => Ok((2 * slice.frame_num as i32, 2 * slice.frame_num as i32)),
            other => Err(Error::unsupported(format!("POC type {other}"))),
        }
    }

    pub fn commit(&mut self, slice: &SliceHeader, top: i32) {
        if slice.nal_ref_idc != 0 && !slice.idr {
            self.prev_lsb = slice.poc_lsb;
            self.prev_msb = top - slice.poc_lsb as i32;
        }
    }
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

    fn sps(
        frame_mbs_only: bool,
        mb_aff: bool,
        high_10bit: bool,
        width_mbs: u32,
        height_units: u32,
    ) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.u(if high_10bit { 100 } else { 66 }, 8);
        w.u(0, 8);
        w.u(40, 8);
        w.ue(0);
        if high_10bit {
            w.ue(1);
            w.ue(2);
            w.ue(2);
            w.u(0, 1);
            w.u(0, 1);
        }
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(1);
        w.u(0, 1);
        w.ue(width_mbs - 1);
        w.ue(height_units - 1);
        w.u(u32::from(frame_mbs_only), 1);
        if !frame_mbs_only {
            w.u(u32::from(mb_aff), 1);
        }
        w.u(1, 1);
        w.u(1, 1);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(4);
        w.u(0, 1);
        let mut nal = vec![0x67];
        nal.extend(w.finish());
        nal
    }

    fn pps() -> Vec<u8> {
        let mut w = BitWriter::default();
        w.ue(0);
        w.ue(0);
        w.u(0, 1);
        w.u(0, 1);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.u(0, 1);
        w.u(0, 2);
        w.se(0);
        w.se(0);
        w.se(0);
        w.u(0, 1);
        w.u(0, 1);
        w.u(0, 1);
        let mut nal = vec![0x68];
        nal.extend(w.finish());
        nal
    }

    fn p_slice(
        nal_ref_idc: u8,
        idr: bool,
        override_l0: Option<u32>,
        mmco6: bool,
        long_term: bool,
    ) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.ue(0);
        w.ue(if idr { 2 } else { 5 });
        w.ue(0);
        w.u(1, 4);
        if idr {
            w.ue(0);
        }
        w.u(0, 4);
        if !idr {
            if let Some(refs) = override_l0 {
                w.u(1, 1);
                w.ue(refs - 1);
            } else {
                w.u(0, 1);
            }
            w.u(0, 1);
        }
        if nal_ref_idc != 0 {
            if idr {
                w.u(0, 1);
                w.u(u32::from(long_term), 1);
            } else {
                w.u(u32::from(mmco6), 1);
                if mmco6 {
                    w.ue(6);
                    w.ue(0);
                    w.ue(0);
                }
            }
        }
        w.se(0);
        let mut nal = vec![((nal_ref_idc & 3) << 5) | if idr { 5 } else { 1 }];
        nal.extend(w.finish());
        nal
    }

    #[test]
    fn parses_h264_sps_pps_and_slice_override() {
        let sps = parse_sps(&sps(true, false, false, 120, 68)).unwrap();
        assert_eq!(sps.width_mbs, 120);
        assert_eq!(sps.height_mbs, 68);
        assert_eq!(sps.width, 1920);
        assert_eq!(sps.height, 1080);
        let pps = parse_pps(&pps()).unwrap();
        let slice =
            parse_slice_header(&p_slice(2, false, Some(2), false, false), &sps, &pps).unwrap();
        assert_eq!(slice.num_ref_idx_l0, 2);
        assert_eq!(slice.num_ref_idx_l1, 1);
        assert!(!slice.is_intra());
    }

    #[test]
    fn h264_poc_type_zero_wraps() {
        let sps = parse_sps(&sps(true, false, false, 120, 68)).unwrap();
        let pps = parse_pps(&pps()).unwrap();
        let slice = parse_slice_header(&p_slice(2, false, None, false, false), &sps, &pps).unwrap();
        let mut state = PocState {
            prev_lsb: 250,
            prev_msb: 0,
        };
        let slice = SliceHeader {
            poc_lsb: 2,
            ..slice
        };
        assert_eq!(state.compute(&sps, &slice).unwrap().0, 18);
        state.commit(&slice, 18);
        assert_eq!(state.prev_lsb, 2);
        assert_eq!(state.prev_msb, 16);
    }

    #[test]
    fn rejects_truncated_h264_sps_and_overflow() {
        let full = sps(true, false, false, 120, 68);
        assert!(parse_sps(&full[..7]).is_err());
        let mut zeros = vec![0x41];
        zeros.extend_from_slice(&[0u8; 8]);
        assert!(slice_pps_id(&zeros).is_err());
        assert!(parse_avcc(&[1, 0, 0]).is_err());
    }

    #[test]
    fn rejects_h264_10bit_and_mbaff() {
        assert!(parse_sps(&sps(true, false, true, 120, 68)).is_err());
        let interlaced = parse_sps(&sps(false, true, false, 120, 68)).unwrap_err();
        assert!(interlaced.to_string().contains("MBAFF"));
        let interlaced = parse_sps(&sps(false, false, false, 120, 68)).unwrap_err();
        assert!(interlaced.to_string().contains("interlaced"));
    }

    #[test]
    fn rejects_h264_long_term_references() {
        let sps = parse_sps(&sps(true, false, false, 120, 68)).unwrap();
        let pps = parse_pps(&pps()).unwrap();
        assert!(parse_slice_header(&p_slice(3, true, None, false, true), &sps, &pps).is_err());
        assert!(parse_slice_header(&p_slice(2, false, None, true, false), &sps, &pps).is_err());
    }
}

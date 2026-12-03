use crate::error::MediaError;

#[cfg(test)]
#[path = "../../../tools/fuzz_harness.rs"]
mod harness;

pub type AvccInfo = (usize, Vec<Vec<u8>>, Vec<Vec<u8>>);
pub type HvccInfo = (usize, Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>);

/// NAL length field size from avcC/hvcC (`lengthSizeMinusOne + 1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NalLengthSize {
    One,
    Two,
    Four,
}

impl NalLengthSize {
    pub fn from_bits(bits: u8) -> Result<Self, MediaError> {
        match bits & 0x03 {
            0 => Ok(Self::One),
            1 => Ok(Self::Two),
            3 => Ok(Self::Four),
            other => Err(MediaError::Bitstream(format!(
                "invalid NAL length size bits {other}"
            ))),
        }
    }

    pub fn from_bytes(bytes: usize) -> Result<Self, MediaError> {
        match bytes {
            1 => Ok(Self::One),
            2 => Ok(Self::Two),
            4 => Ok(Self::Four),
            other => Err(MediaError::Bitstream(format!(
                "invalid NAL length size {other}"
            ))),
        }
    }

    pub fn bytes(self) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Four => 4,
        }
    }
}

/// Bitstream layout. This comes from the container/codec configuration, never
/// from guessing at packet bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitstreamFormat {
    LengthPrefixed(NalLengthSize),
    AnnexB,
}

pub fn contains_start_code(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])
}

/// Which NAL header layout to validate. HEVC type 0 is TRAIL_N (valid); H.264
/// type 0 is undefined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NalSyntax {
    H264,
    H265,
    Any,
}

fn valid_nal(nal: &[u8], syntax: NalSyntax) -> bool {
    if nal.is_empty() || nal[0] & 0x80 != 0 {
        return false;
    }
    match syntax {
        NalSyntax::H264 => nal[0] & 0x1f != 0,
        NalSyntax::H265 | NalSyntax::Any => true,
    }
}

fn validate_annexb(data: &[u8], syntax: NalSyntax) -> Result<(), MediaError> {
    let mut pos = 0usize;
    let mut found = false;
    while pos + 2 < data.len() {
        if data[pos] == 0 && data[pos + 1] == 0 && data[pos + 2] == 1 {
            found = true;
            let start = pos + 3;
            let mut end = start;
            while end + 2 < data.len()
                && !(data[end] == 0 && data[end + 1] == 0 && data[end + 2] == 1)
            {
                end += 1;
            }
            let nal = &data[start..end];
            if nal.iter().all(|&b| b == 0) {
                pos = start;
                continue;
            }
            if !valid_nal(nal, syntax) {
                return Err(MediaError::Bitstream(format!(
                    "invalid NAL header 0x{:02x} in Annex B stream",
                    nal[0]
                )));
            }
            pos = end;
        } else {
            pos += 1;
        }
    }
    if !found {
        return Err(MediaError::Bitstream(
            "ambiguous bitstream: explicit Annex B format but no start code".into(),
        ));
    }
    Ok(())
}

fn convert_length_prefixed(
    data: &[u8],
    length_size: usize,
    syntax: NalSyntax,
) -> Result<Vec<u8>, MediaError> {
    let length_size = NalLengthSize::from_bytes(length_size)?.bytes();
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(data.len() + data.len() / 16 + 16);
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + length_size > data.len() {
            return Err(MediaError::Bitstream(
                "truncated packet: not enough bytes for NAL length".into(),
            ));
        }
        let mut len: usize = 0;
        for i in 0..length_size {
            len = (len << 8) | data[pos + i] as usize;
        }
        pos += length_size;
        if len == 0 {
            return Err(MediaError::Bitstream("zero-length NAL unit".into()));
        }
        // Bounded allocation: declared length must fit in the remaining packet.
        let remaining = data.len().saturating_sub(pos);
        if len > remaining {
            return Err(MediaError::Bitstream(format!(
                "declared NAL length {len} exceeds remaining packet bytes {remaining}"
            )));
        }
        let nal = &data[pos..pos + len];
        if !valid_nal(nal, syntax) {
            return Err(MediaError::Bitstream(format!(
                "invalid NAL header 0x{:02x} in length-prefixed packet: ambiguous bitstream format",
                nal[0]
            )));
        }
        out.extend_from_slice(&[0u8, 0, 0, 1]);
        out.extend_from_slice(nal);
        pos += len;
    }
    Ok(out)
}

/// Convert a packet using the format declared by the container. No heuristic:
/// a length-looking Annex B prefix is only interpreted when the config says so.
pub fn to_annexb_with_format(
    data: &[u8],
    format: BitstreamFormat,
    syntax: NalSyntax,
) -> Result<Vec<u8>, MediaError> {
    match format {
        BitstreamFormat::LengthPrefixed(ls) => convert_length_prefixed(data, ls.bytes(), syntax),
        BitstreamFormat::AnnexB => {
            validate_annexb(data, syntax)?;
            Ok(data.to_vec())
        }
    }
}

/// True when the packet contains an IDR/IRAP NAL, i.e. a frame a fresh decoder
/// can start from. Used to pick the preroll point for a seek.
pub fn is_keyframe_packet(data: &[u8], format: BitstreamFormat, syntax: NalSyntax) -> bool {
    let Ok(annexb) = to_annexb_with_format(data, format, syntax) else {
        return false;
    };
    let mut pos = 0usize;
    while pos + 2 < annexb.len() {
        if annexb[pos] == 0 && annexb[pos + 1] == 0 && annexb[pos + 2] == 1 {
            let start = pos + 3;
            pos = start;
            while pos + 2 < annexb.len()
                && !(annexb[pos] == 0 && annexb[pos + 1] == 0 && annexb[pos + 2] == 1)
            {
                pos += 1;
            }
            // A trailing start code has no NAL header; skip it.
            let Some(&header) = annexb.get(start) else {
                continue;
            };
            let ty = match syntax {
                NalSyntax::H265 => (header >> 1) & 0x3f,
                NalSyntax::H264 | NalSyntax::Any => header & 0x1f,
            };
            let irap = match syntax {
                NalSyntax::H265 => (16..=21).contains(&ty),
                NalSyntax::H264 | NalSyntax::Any => ty == 5,
            };
            if irap {
                return true;
            }
        } else {
            pos += 1;
        }
    }
    false
}

/// Convert an explicitly length-prefixed packet to Annex B, with generic NAL
/// header validation. Codec-aware callers should use `to_annexb_with_format`.
pub fn to_annexb(data: &[u8], length_size: usize) -> Result<Vec<u8>, MediaError> {
    convert_length_prefixed(data, length_size, NalSyntax::Any)
}

/// Parse an avcC (AVCDecoderConfigurationRecord) payload.
/// Returns (length_size, sps_list, pps_list).
pub fn parse_avcc(data: &[u8]) -> Result<AvccInfo, MediaError> {
    if data.len() < 7 {
        return Err(MediaError::Bitstream("avcC too short".into()));
    }
    if data[0] != 1 {
        return Err(MediaError::Bitstream(format!(
            "unexpected avcC configuration version {}",
            data[0]
        )));
    }
    let length_size = NalLengthSize::from_bits(data[4])?.bytes();
    let mut pos = 5usize;
    let num_sps = (data[pos] & 0x1f) as usize;
    pos += 1;
    let mut sps_list = Vec::new();
    for _ in 0..num_sps {
        if pos + 2 > data.len() {
            return Err(MediaError::Bitstream("truncated avcC SPS entry".into()));
        }
        let size = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if size == 0 || pos + size > data.len() {
            return Err(MediaError::Bitstream("invalid avcC SPS length".into()));
        }
        sps_list.push(data[pos..pos + size].to_vec());
        pos += size;
    }
    if pos >= data.len() {
        return Err(MediaError::Bitstream("truncated avcC PPS count".into()));
    }
    let num_pps = data[pos] as usize;
    pos += 1;
    let mut pps_list = Vec::new();
    for _ in 0..num_pps {
        if pos + 2 > data.len() {
            return Err(MediaError::Bitstream("truncated avcC PPS entry".into()));
        }
        let size = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        if size == 0 || pos + size > data.len() {
            return Err(MediaError::Bitstream("invalid avcC PPS length".into()));
        }
        pps_list.push(data[pos..pos + size].to_vec());
        pos += size;
    }
    Ok((length_size, sps_list, pps_list))
}

/// Parse an hvcC (HEVCDecoderConfigurationRecord) payload.
/// Returns (length_size, vps_list, sps_list, pps_list).
pub fn parse_hvcc(data: &[u8]) -> Result<HvccInfo, MediaError> {
    if data.len() < 22 {
        return Err(MediaError::Bitstream("hvcC too short".into()));
    }
    if data[0] != 1 {
        return Err(MediaError::Bitstream(format!(
            "unexpected hvcC configuration version {}",
            data[0]
        )));
    }
    // lengthSizeMinusOne lives in the low two bits of byte 21.
    let mut pos = 21usize;
    let byte = data[pos];
    pos += 1;
    let length_size = NalLengthSize::from_bits(byte & 0x03)?.bytes();
    if pos >= data.len() {
        return Err(MediaError::Bitstream("hvcC missing array count".into()));
    }
    let num_arrays = data[pos] as usize;
    pos += 1;
    let mut vps_list = Vec::new();
    let mut sps_list = Vec::new();
    let mut pps_list = Vec::new();
    for _ in 0..num_arrays {
        if pos >= data.len() {
            return Err(MediaError::Bitstream("truncated hvcC array header".into()));
        }
        let nal_type = data[pos] & 0x3f;
        pos += 1;
        if pos + 2 > data.len() {
            return Err(MediaError::Bitstream("truncated hvcC array count".into()));
        }
        let num_nals = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2;
        for _ in 0..num_nals {
            if pos + 2 > data.len() {
                return Err(MediaError::Bitstream("truncated hvcC NAL length".into()));
            }
            let nal_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
            pos += 2;
            if nal_len == 0 || pos + nal_len > data.len() {
                return Err(MediaError::Bitstream("invalid hvcC NAL length".into()));
            }
            let nal = data[pos..pos + nal_len].to_vec();
            pos += nal_len;
            match nal_type {
                32 => vps_list.push(nal), // VPS
                33 => sps_list.push(nal), // SPS
                34 => pps_list.push(nal), // PPS
                _ => {}
            }
        }
    }
    Ok((length_size, vps_list, sps_list, pps_list))
}

/// Build an Annex B parameter-set blob for H.264 from avcC payload.
pub fn avcc_param_sets(data: &[u8]) -> Result<Vec<u8>, MediaError> {
    let (_ls, sps_list, pps_list) = parse_avcc(data)?;
    let mut out = Vec::new();
    for sps in &sps_list {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(sps);
    }
    for pps in &pps_list {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(pps);
    }
    Ok(out)
}

/// Build an Annex B parameter-set blob for HEVC from hvcC payload.
pub fn hvcc_param_sets(data: &[u8]) -> Result<Vec<u8>, MediaError> {
    let (_ls, vps_list, sps_list, pps_list) = parse_hvcc(data)?;
    let mut out = Vec::new();
    for vps in &vps_list {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(vps);
    }
    for sps in &sps_list {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(sps);
    }
    for pps in &pps_list {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(pps);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframe_detection_uses_nal_type() {
        let format = BitstreamFormat::LengthPrefixed(NalLengthSize::Four);
        let idr = [0, 0, 0, 2, 0x65, 0x80];
        let non_idr = [0, 0, 0, 2, 0x41, 0x80];
        assert!(is_keyframe_packet(&idr, format, NalSyntax::H264));
        assert!(!is_keyframe_packet(&non_idr, format, NalSyntax::H264));
        let irap = [0, 0, 0, 2, 0x26, 0x80];
        assert!(is_keyframe_packet(&irap, format, NalSyntax::H265));
        assert!(!is_keyframe_packet(&non_idr, format, NalSyntax::H265));
    }

    #[test]
    fn to_annexb_multi_nal() {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&[0, 0, 0, 3]);
        pkt.extend_from_slice(&[1, 2, 3]);
        pkt.extend_from_slice(&[0, 0, 0, 4]);
        pkt.extend_from_slice(&[4, 5, 6, 7]);
        let out = to_annexb(&pkt, 4).unwrap();
        assert_eq!(out, vec![0, 0, 0, 1, 1, 2, 3, 0, 0, 0, 1, 4, 5, 6, 7]);
    }

    #[test]
    fn to_annexb_one_and_two_byte_lengths() {
        let mut p2 = Vec::new();
        p2.extend_from_slice(&[0, 2]);
        p2.extend_from_slice(&[10, 20]);
        assert_eq!(to_annexb(&p2, 2).unwrap(), vec![0, 0, 0, 1, 10, 20]);
        let mut p1 = Vec::new();
        p1.push(2);
        p1.extend_from_slice(&[30, 40]);
        assert_eq!(to_annexb(&p1, 1).unwrap(), vec![0, 0, 0, 1, 30, 40]);
    }

    #[test]
    fn to_annexb_malformed_length_errors() {
        let pkt = [0u8, 0, 0, 10, 1, 2].to_vec();
        assert!(to_annexb(&pkt, 4).is_err());
    }

    #[test]
    fn to_annexb_zero_length_nal_errors() {
        let pkt = [0u8, 0, 0, 0].to_vec();
        assert!(to_annexb(&pkt, 4).is_err());
    }

    #[test]
    fn to_annexb_truncated_packet_errors() {
        let pkt = [0u8, 0].to_vec();
        assert!(to_annexb(&pkt, 4).is_err());
    }

    #[test]
    fn length_prefixed_never_passes_through_start_codes() {
        // A genuine Annex B packet must not be reinterpreted as a length prefix
        // when the caller declared length-prefixed; it is rejected instead.
        let data = vec![0, 0, 0, 1, 0x65, 0x88];
        assert!(to_annexb(&data, 4).is_err());
    }

    #[test]
    fn explicit_annexb_preserves_length_looking_prefix() {
        // 00 00 00 01 is both a start code and a 4-byte length of one.
        let data = vec![0, 0, 0, 1, 0x65, 1, 2, 3, 0, 0, 0, 1, 0x41];
        let out = to_annexb_with_format(&data, BitstreamFormat::AnnexB, NalSyntax::H264).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn explicit_length_prefixed_with_start_code_looking_prefix() {
        let mut pkt = vec![0, 0, 0, 4];
        pkt.extend_from_slice(&[0x65, 1, 2, 3]);
        let out = to_annexb_with_format(
            &pkt,
            BitstreamFormat::LengthPrefixed(NalLengthSize::Four),
            NalSyntax::H264,
        )
        .unwrap();
        assert_eq!(out, vec![0, 0, 0, 1, 0x65, 1, 2, 3]);
    }

    #[test]
    fn ambiguous_format_errors() {
        let err = to_annexb_with_format(&[0x65, 1, 2], BitstreamFormat::AnnexB, NalSyntax::H264)
            .unwrap_err();
        assert!(err.to_string().contains("ambiguous"));
        let err = to_annexb_with_format(
            &[0, 0, 0, 1, 0, 2, 3],
            BitstreamFormat::LengthPrefixed(NalLengthSize::Four),
            NalSyntax::H264,
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid NAL header"));
    }

    #[test]
    fn hevc_trail_n_type_zero_is_valid() {
        // HEVC nal_unit_type 0 is TRAIL_N; H.264 type 0 is undefined.
        let pkt = [0, 0, 0, 2, 0x00, 0x80];
        assert!(to_annexb_with_format(
            &pkt,
            BitstreamFormat::LengthPrefixed(NalLengthSize::Four),
            NalSyntax::H265
        )
        .is_ok());
        assert!(to_annexb_with_format(
            &pkt,
            BitstreamFormat::LengthPrefixed(NalLengthSize::Four),
            NalSyntax::H264
        )
        .is_err());
    }

    #[test]
    fn to_annexb_bounded_allocation_large_length() {
        let mut pkt = vec![0xff, 0xff, 0xff, 0xff];
        pkt.push(1);
        assert!(to_annexb(&pkt, 4).is_err());
    }

    #[test]
    fn to_annexb_empty_input() {
        assert_eq!(to_annexb(&[], 4).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn parse_avcc_basic() {
        let mut d = vec![1, 0x42, 0, 0x1e, 0xff, 0xe1];
        d.extend_from_slice(&[0, 3, 1, 2, 3]);
        d.push(1);
        d.extend_from_slice(&[0, 2, 4, 5]);
        let (ls, sps, pps) = parse_avcc(&d).unwrap();
        assert_eq!(ls, 4);
        assert_eq!(sps, vec![vec![1, 2, 3]]);
        assert_eq!(pps, vec![vec![4, 5]]);
    }

    #[test]
    fn parse_hvcc_length_size() {
        let mut d = vec![0u8; 21];
        d[0] = 1;
        d.push(3);
        d.push(1);
        d.push(0x20);
        d.extend_from_slice(&[0, 1]);
        d.extend_from_slice(&[0, 3]);
        d.extend_from_slice(&[10, 20, 30]);
        let (ls, vps, _sps, _pps) = parse_hvcc(&d).unwrap();
        assert_eq!(ls, 4);
        assert_eq!(vps, vec![vec![10, 20, 30]]);
    }

    // Regression seed: a trailing Annex B start code has no NAL header to read.
    // `validate_annexb` accepts it, so keyframe detection must tolerate it too.
    #[test]
    fn trailing_start_code_is_not_a_panic() {
        std::env::set_var("NOVA_MUTE", "1");
        for data in [&b"\x00\x00\x01"[..], &b"\x00\x00\x00\x01"[..]] {
            for syntax in [NalSyntax::H264, NalSyntax::H265, NalSyntax::Any] {
                assert!(!is_keyframe_packet(data, BitstreamFormat::AnnexB, syntax));
            }
        }
    }

    #[test]
    fn malformed_packets_never_panic_or_oversize() {
        std::env::set_var("NOVA_MUTE", "1");
        for &seed in harness::SEEDS {
            for &len in harness::LENGTHS {
                for input in [harness::bytes(seed, len), harness::raw(seed, len)] {
                    for format in [
                        BitstreamFormat::LengthPrefixed(NalLengthSize::One),
                        BitstreamFormat::LengthPrefixed(NalLengthSize::Two),
                        BitstreamFormat::LengthPrefixed(NalLengthSize::Four),
                        BitstreamFormat::AnnexB,
                    ] {
                        for syntax in [NalSyntax::H264, NalSyntax::H265, NalSyntax::Any] {
                            if let Ok(out) = to_annexb_with_format(&input, format, syntax) {
                                // One start code per NAL, at least one NAL byte each.
                                assert!(out.len() <= input.len().saturating_mul(5) + 16);
                            }
                            let _ = is_keyframe_packet(&input, format, syntax);
                        }
                    }
                    for length_size in [1, 2, 4] {
                        if let Ok(out) = to_annexb(&input, length_size) {
                            assert!(out.len() <= input.len().saturating_mul(5) + 16);
                        }
                    }
                    if let Ok((_, sps, pps)) = parse_avcc(&input) {
                        let copied: usize = sps.iter().chain(&pps).map(Vec::len).sum();
                        assert!(copied <= input.len());
                    }
                    if let Ok((_, vps, sps, pps)) = parse_hvcc(&input) {
                        let copied: usize = vps.iter().chain(&sps).chain(&pps).map(Vec::len).sum();
                        assert!(copied <= input.len());
                    }
                    for out in [avcc_param_sets(&input), hvcc_param_sets(&input)]
                        .into_iter()
                        .flatten()
                    {
                        assert!(out.len() <= input.len().saturating_mul(2) + 16);
                    }
                }
            }
        }
    }
}

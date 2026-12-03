use crate::error::MediaError;

pub type AvccInfo = (usize, Vec<Vec<u8>>, Vec<Vec<u8>>);
pub type HvccInfo = (usize, Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>);

pub fn contains_start_code(data: &[u8]) -> bool {
    // A buffer is Annex B only if it starts with a start code. This is used as
    // a fallback when length-prefixed parsing fails.
    data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1])
}

fn length_prefixed_consumes(data: &[u8], length_size: usize) -> bool {
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + length_size > data.len() {
            return false;
        }
        let mut len = 0usize;
        for i in 0..length_size {
            len = (len << 8) | data[pos + i] as usize;
        }
        pos += length_size;
        if len == 0 {
            return false;
        }
        let remaining = data.len() - pos;
        if len > remaining {
            return false;
        }
        pos += len;
    }
    pos == data.len()
}

/// Convert a length-prefixed (MP4/MKV style) NAL unit buffer into Annex B.
/// If `data` already contains start codes it is returned unchanged.
pub fn to_annexb(data: &[u8], length_size: usize) -> Result<Vec<u8>, MediaError> {
    if length_size != 1 && length_size != 2 && length_size != 4 {
        return Err(MediaError::Bitstream(format!(
            "invalid NAL length size {length_size}"
        )));
    }
    if data.is_empty() {
        return Ok(Vec::new());
    }
    // Prefer length-prefixed parsing when it cleanly consumes the whole packet.
    if length_prefixed_consumes(data, length_size) {
        // fall through to conversion below
    } else if contains_start_code(data) {
        return Ok(data.to_vec());
    } else {
        return Err(MediaError::Bitstream(
            "packet is neither Annex B nor length-prefixed".into(),
        ));
    }
    let mut out = Vec::new();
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
        out.extend_from_slice(&[0u8, 0, 0, 1]);
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
    }
    Ok(out)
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
    let length_size = (data[4] & 0x03) as usize + 1;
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
    // Skip to numTemporalLayers / lengthSizeMinusOne byte.
    // Layout: version(1)+profile(1)+compat(4)+constraint(6)+level(1)+minspatial(2)+parallelism(1)+chroma(1)+bitdepthLuma(1)+bitdepthChroma(1)+avgFrameRate(2) = 22 bytes before that field? Let's compute: 1+1+4+6+1+2+1+1+1+1+2 = 21, so field at index 21.
    let mut pos = 21usize;
    if pos >= data.len() {
        return Err(MediaError::Bitstream("hvcC too short".into()));
    }
    let byte = data[pos];
    pos += 1;
    let length_size = (byte & 0x03) as usize + 1;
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
    fn to_annexb_multi_nal() {
        // two NALs: lengths 3 and 4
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
        let _ = [0u8, 2, 9, 9, 0, 1, 7, 1, 2, 3];
        // test 2-byte
        let mut p2 = Vec::new();
        p2.extend_from_slice(&[0, 2]);
        p2.extend_from_slice(&[10, 20]);
        assert_eq!(to_annexb(&p2, 2).unwrap(), vec![0, 0, 0, 1, 10, 20]);
        // test 1-byte
        let mut p1 = Vec::new();
        p1.push(2);
        p1.extend_from_slice(&[30, 40]);
        assert_eq!(to_annexb(&p1, 1).unwrap(), vec![0, 0, 0, 1, 30, 40]);
    }

    #[test]
    fn to_annexb_malformed_length_errors() {
        // declared length 10 > remaining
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
        // only 2 bytes for 4-byte length
        let pkt = [0u8, 0].to_vec();
        assert!(to_annexb(&pkt, 4).is_err());
    }

    #[test]
    fn to_annexb_passthrough_start_code() {
        let data = vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 0, 1, 0x68];
        assert_eq!(to_annexb(&data, 4).unwrap(), data);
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
        // minimal avcC: version1, profile, compat, level, lengthSizeMinusOne=3 (4 bytes), 1 sps len 3, 1 pps len 2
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
        // Build minimal hvcC with length size 4 and one VPS
        let mut d = vec![0u8; 21];
        d[0] = 1;
        // field at index 21: numTemporalLayers(3 bits)<<5 | temporalIdNested(1)<<4 | lengthSizeMinusOne(2)<<2? Actually length_size bits are lowest 2 bits. Set lengthSizeMinusOne=3 -> +3? We'll set byte = 0x0f? Let's set low 2 bits = 3.
        d.push(3); // lengthSizeMinusOne=3 => 4 bytes, num_arrays follows
                   // num_arrays = 1
        d.push(1);
        // array header: nal_type VPS (32) -> 0x20? lower 6 bits 32 = 0x20
        d.push(0x20);
        // num_nals = 1
        d.extend_from_slice(&[0, 1]);
        // nal length 3
        d.extend_from_slice(&[0, 3]);
        d.extend_from_slice(&[10, 20, 30]);
        // ensure length >=22: currently 21+... ok
        let (ls, vps, _sps, _pps) = parse_hvcc(&d).unwrap();
        assert_eq!(ls, 4);
        assert_eq!(vps, vec![vec![10, 20, 30]]);
    }
}

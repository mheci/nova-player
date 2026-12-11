//! Pure-Rust Blu-ray PGS (Presentation Graphic Stream, `.sup`) bitmap subtitle decoder.
//!
//! Decodes binary HDMV PGS streams into timestamped RGBA8 [`BitmapSubtitleCue`]
//! overlays with zero C/C++ dependencies:
//! - `PCS` (`0x16`): Presentation Composition Segment (canvas size, composition objects, crops)
//! - `WDS` (`0x17`): Window Definition Segment (window regions)
//! - `PDS` (`0x14`): Palette Definition Segment (BT.709 / BT.601 YCrCb → straight-alpha RGBA8)
//! - `ODS` (`0x15`): Object Definition Segment (single-segment & multi-fragment RLE bitmaps)
//! - `END` (`0x80`): End of Display Set Segment (commits visible cue / terminates previous cue)

use std::collections::HashMap;

use crate::model::{ParseError, Rgba};

/// Magic 2-byte prefix on every segment inside a `.sup` file.
pub const PGS_SUP_MAGIC: [u8; 2] = *b"PG";

/// 90 kHz MPEG-TS clock frequency used by PGS PTS/DTS timestamps.
pub const PGS_TIMEBASE: f64 = 90_000.0;

/// Fallback display duration when the final cue has no trailing clear-screen PCS.
const DEFAULT_TRAILING_DURATION_SECS: f64 = 5.0;

/// Safety cap for decoded PGS object dimensions (prevents OOM on malformed streams).
const MAX_OBJECT_DIM: u32 = 4096;

/// Safety cap for accumulated multi-fragment RLE payload per object (16 MiB).
const MAX_OBJECT_RLE_BYTES: usize = 16 * 1024 * 1024;

/// HDMV PGS segment type identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgsSegmentType {
    /// `0x14` — Palette Definition Segment.
    Pds,
    /// `0x15` — Object Definition Segment.
    Ods,
    /// `0x16` — Presentation Composition Segment.
    Pcs,
    /// `0x17` — Window Definition Segment.
    Wds,
    /// `0x80` — End of Display Set Segment.
    End,
}

impl PgsSegmentType {
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x14 => Some(Self::Pds),
            0x15 => Some(Self::Ods),
            0x16 => Some(Self::Pcs),
            0x17 => Some(Self::Wds),
            0x80 => Some(Self::End),
            _ => None,
        }
    }

    pub fn as_byte(self) -> u8 {
        match self {
            Self::Pds => 0x14,
            Self::Ods => 0x15,
            Self::Pcs => 0x16,
            Self::Wds => 0x17,
            Self::End => 0x80,
        }
    }
}

/// One positioned straight-alpha RGBA8 bitmap rectangle inside a PGS cue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitmapSubtitleRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// One timestamped bitmap subtitle cue decoded from a PGS Display Set.
#[derive(Clone, Debug, PartialEq)]
pub struct BitmapSubtitleCue {
    pub start: f64,
    pub end: f64,
    pub video_width: u32,
    pub video_height: u32,
    pub rects: Vec<BitmapSubtitleRect>,
}

impl BitmapSubtitleCue {
    pub fn is_active(&self, seconds: f64) -> bool {
        self.start <= seconds && seconds < self.end
    }
}

/// A decoded Blu-ray PGS bitmap subtitle track.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PgsTrack {
    pub video_width: u32,
    pub video_height: u32,
    pub cues: Vec<BitmapSubtitleCue>,
}

impl PgsTrack {
    pub fn cues(&self) -> &[BitmapSubtitleCue] {
        &self.cues
    }

    pub fn active_at(&self, seconds: f64) -> Vec<&BitmapSubtitleCue> {
        self.cues
            .iter()
            .filter(|cue| cue.is_active(seconds))
            .collect()
    }

    pub(crate) fn active_indices_at(&self, seconds: f64) -> Vec<usize> {
        self.cues
            .iter()
            .enumerate()
            .filter_map(|(i, cue)| cue.is_active(seconds).then_some(i))
            .collect()
    }
}

#[derive(Clone, Copy, Debug)]
struct CompositionObject {
    object_id: u16,
    window_id: u8,
    x: u16,
    y: u16,
    crop: Option<(u16, u16, u16, u16)>,
}

#[derive(Clone, Debug)]
struct PendingPcs {
    pts: f64,
    video_width: u16,
    video_height: u16,
    palette_id: u8,
    objects: Vec<CompositionObject>,
}

#[derive(Clone, Copy, Debug)]
struct WindowRect {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

#[derive(Clone, Debug)]
struct ObjectBuffer {
    width: u16,
    height: u16,
    expected_len: usize,
    rle: Vec<u8>,
    complete: bool,
}

/// Streaming HDMV PGS display-set decoder (usable for both `.sup` files and
/// demuxed container PGS packets).
#[derive(Clone, Debug, Default)]
pub struct PgsDecoder {
    palettes: HashMap<u8, [Rgba; 256]>,
    windows: HashMap<u8, WindowRect>,
    objects: HashMap<u16, ObjectBuffer>,
    pending_pcs: Option<PendingPcs>,
    video_width: u32,
    video_height: u32,
    cues: Vec<BitmapSubtitleCue>,
    open_cue_index: Option<usize>,
}

impl PgsDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a single PGS segment (without the 13-byte `.sup` header) into the decoder.
    pub fn push_segment(
        &mut self,
        pts_secs: f64,
        segment_type: PgsSegmentType,
        payload: &[u8],
    ) -> Result<(), ParseError> {
        match segment_type {
            PgsSegmentType::Pcs => self.handle_pcs(pts_secs, payload),
            PgsSegmentType::Wds => self.handle_wds(payload),
            PgsSegmentType::Pds => self.handle_pds(payload),
            PgsSegmentType::Ods => self.handle_ods(payload),
            PgsSegmentType::End => {
                self.commit_display_set();
                Ok(())
            }
        }
    }

    /// Finalize the decoder and return the assembled [`PgsTrack`].
    pub fn finish(mut self) -> PgsTrack {
        if self.pending_pcs.is_some() {
            self.commit_display_set();
        }
        if let Some(open_idx) = self.open_cue_index.take() {
            if let Some(cue) = self.cues.get_mut(open_idx) {
                cue.end = cue.start + DEFAULT_TRAILING_DURATION_SECS;
            }
        }
        PgsTrack {
            video_width: self.video_width,
            video_height: self.video_height,
            cues: self.cues,
        }
    }

    fn handle_pcs(&mut self, pts_secs: f64, payload: &[u8]) -> Result<(), ParseError> {
        if payload.len() < 11 {
            return Err(ParseError::new(0, "PGS PCS segment truncated (< 11 bytes)"));
        }
        let video_width = read_be_u16(payload, 0);
        let video_height = read_be_u16(payload, 2);
        let _frame_rate = payload[4];
        let _composition_number = read_be_u16(payload, 5);
        let composition_state = payload[7];
        let _palette_update_flag = payload[8];
        let palette_id = payload[9];
        let num_objects = payload[10] as usize;

        if video_width > 0 && video_height > 0 {
            self.video_width = video_width as u32;
            self.video_height = video_height as u32;
        }

        // Epoch Start (`0x80`) resets decoder state per Blu-ray HDMV PGS specification.
        if composition_state == 0x80 {
            self.palettes.clear();
            self.windows.clear();
            self.objects.clear();
        }

        let mut offset = 11;
        let mut objects = Vec::with_capacity(num_objects);
        for _ in 0..num_objects {
            if offset + 8 > payload.len() {
                return Err(ParseError::new(
                    0,
                    "PGS PCS composition object entry truncated",
                ));
            }
            let object_id = read_be_u16(payload, offset);
            let window_id = payload[offset + 2];
            let cropped_flag = payload[offset + 3];
            let x = read_be_u16(payload, offset + 4);
            let y = read_be_u16(payload, offset + 6);
            offset += 8;

            let crop = if (cropped_flag & 0x40) != 0 {
                if offset + 8 > payload.len() {
                    return Err(ParseError::new(0, "PGS PCS crop rectangle truncated"));
                }
                let cx = read_be_u16(payload, offset);
                let cy = read_be_u16(payload, offset + 2);
                let cw = read_be_u16(payload, offset + 4);
                let ch = read_be_u16(payload, offset + 6);
                offset += 8;
                Some((cx, cy, cw, ch))
            } else {
                None
            };

            objects.push(CompositionObject {
                object_id,
                window_id,
                x,
                y,
                crop,
            });
        }

        self.pending_pcs = Some(PendingPcs {
            pts: pts_secs,
            video_width,
            video_height,
            palette_id,
            objects,
        });
        Ok(())
    }

    fn handle_wds(&mut self, payload: &[u8]) -> Result<(), ParseError> {
        if payload.is_empty() {
            return Err(ParseError::new(0, "PGS WDS segment is empty"));
        }
        let count = payload[0] as usize;
        let mut offset = 1;
        for _ in 0..count {
            if offset + 9 > payload.len() {
                return Err(ParseError::new(0, "PGS WDS window entry truncated"));
            }
            let window_id = payload[offset];
            let x = read_be_u16(payload, offset + 1);
            let y = read_be_u16(payload, offset + 3);
            let width = read_be_u16(payload, offset + 5);
            let height = read_be_u16(payload, offset + 7);
            offset += 9;
            self.windows.insert(
                window_id,
                WindowRect {
                    x,
                    y,
                    width,
                    height,
                },
            );
        }
        Ok(())
    }

    fn handle_pds(&mut self, payload: &[u8]) -> Result<(), ParseError> {
        if payload.len() < 2 {
            return Err(ParseError::new(0, "PGS PDS segment truncated (< 2 bytes)"));
        }
        let palette_id = payload[0];
        let _palette_version = payload[1];
        let use_bt709 = self.video_height == 0 || self.video_height >= 720;

        let entry_table = self
            .palettes
            .entry(palette_id)
            .or_insert([Rgba::TRANSPARENT; 256]);
        for chunk in payload[2..].as_chunks::<5>().0 {
            let id = chunk[0] as usize;
            let y = chunk[1];
            let cr = chunk[2];
            let cb = chunk[3];
            let alpha = chunk[4];
            entry_table[id] = ycrcb_to_rgba(y, cr, cb, alpha, use_bt709);
        }
        Ok(())
    }

    fn handle_ods(&mut self, payload: &[u8]) -> Result<(), ParseError> {
        if payload.len() < 4 {
            return Err(ParseError::new(0, "PGS ODS segment truncated (< 4 bytes)"));
        }
        let object_id = read_be_u16(payload, 0);
        let _object_version = payload[2];
        let seq_flag = payload[3];
        let is_first = (seq_flag & 0x80) != 0;
        let is_last = (seq_flag & 0x40) != 0;

        if is_first {
            if payload.len() < 11 {
                return Err(ParseError::new(
                    0,
                    "PGS first ODS fragment truncated (< 11 bytes)",
                ));
            }
            let total_data_len = ((payload[4] as usize) << 16)
                | ((payload[5] as usize) << 8)
                | (payload[6] as usize);
            let width = read_be_u16(payload, 7);
            let height = read_be_u16(payload, 9);
            if width as u32 > MAX_OBJECT_DIM || height as u32 > MAX_OBJECT_DIM {
                return Err(ParseError::new(
                    0,
                    format!("PGS object dimensions {width}x{height} exceed safety limit"),
                ));
            }
            let expected_rle = total_data_len.saturating_sub(4);
            if expected_rle > MAX_OBJECT_RLE_BYTES {
                return Err(ParseError::new(
                    0,
                    "PGS object RLE length exceeds safety limit",
                ));
            }
            let fragment = &payload[11..];
            let mut rle = Vec::with_capacity(expected_rle.min(fragment.len().max(256)));
            rle.extend_from_slice(fragment);
            self.objects.insert(
                object_id,
                ObjectBuffer {
                    width,
                    height,
                    expected_len: expected_rle,
                    rle,
                    complete: is_last,
                },
            );
        } else if let Some(obj) = self.objects.get_mut(&object_id) {
            let fragment = &payload[4..];
            if obj.rle.len().saturating_add(fragment.len()) > MAX_OBJECT_RLE_BYTES {
                return Err(ParseError::new(
                    0,
                    "PGS multi-fragment RLE payload exceeds safety limit",
                ));
            }
            obj.rle.extend_from_slice(fragment);
            if is_last || (obj.expected_len > 0 && obj.rle.len() >= obj.expected_len) {
                obj.complete = true;
            }
        }
        Ok(())
    }

    fn commit_display_set(&mut self) {
        let Some(pcs) = self.pending_pcs.take() else {
            return;
        };

        // Close any previously open cue at this display set's PTS.
        if let Some(open_idx) = self.open_cue_index.take() {
            if let Some(prev) = self.cues.get_mut(open_idx) {
                prev.end = pcs.pts.max(prev.start);
            }
        }

        if pcs.objects.is_empty() {
            return;
        }

        let palette = self
            .palettes
            .get(&pcs.palette_id)
            .copied()
            .unwrap_or([Rgba::TRANSPARENT; 256]);

        let mut rects = Vec::new();
        for comp in &pcs.objects {
            let Some(obj) = self.objects.get(&comp.object_id) else {
                continue;
            };
            if obj.width == 0 || obj.height == 0 {
                continue;
            }
            let indices = decode_pgs_rle(&obj.rle, obj.width as usize, obj.height as usize);
            let full_w = obj.width as usize;
            let full_h = obj.height as usize;

            let (crop_x, crop_y, out_w, out_h) = if let Some((cx, cy, cw, ch)) = comp.crop {
                let cx = (cx as usize).min(full_w);
                let cy = (cy as usize).min(full_h);
                let cw = (cw as usize).min(full_w.saturating_sub(cx));
                let ch = (ch as usize).min(full_h.saturating_sub(cy));
                (cx, cy, cw, ch)
            } else {
                (0, 0, full_w, full_h)
            };

            if out_w == 0 || out_h == 0 {
                continue;
            }

            // Clamp against the referenced WDS window if present and valid.
            let (win_x, win_y, win_max_x, win_max_y) =
                if let Some(win) = self.windows.get(&comp.window_id) {
                    (
                        win.x as i32,
                        win.y as i32,
                        win.x as i32 + win.width as i32,
                        win.y as i32 + win.height as i32,
                    )
                } else {
                    (0, 0, i32::MAX, i32::MAX)
                };

            let mut rgba = vec![0u8; out_w * out_h * 4];
            let mut has_visible = false;
            for row in 0..out_h {
                let src_row = (crop_y + row) * full_w;
                let dst_row = row * out_w * 4;
                let screen_y = comp.y as i32 + row as i32;
                let y_in_window = screen_y >= win_y && screen_y < win_max_y;
                for col in 0..out_w {
                    if !y_in_window {
                        continue;
                    }
                    let screen_x = comp.x as i32 + col as i32;
                    if screen_x < win_x || screen_x >= win_max_x {
                        continue;
                    }
                    let color_idx = indices[src_row + crop_x + col] as usize;
                    let c = palette[color_idx];
                    if c.a > 0 {
                        has_visible = true;
                        let off = dst_row + col * 4;
                        rgba[off] = c.r;
                        rgba[off + 1] = c.g;
                        rgba[off + 2] = c.b;
                        rgba[off + 3] = c.a;
                    }
                }
            }

            if has_visible {
                rects.push(BitmapSubtitleRect {
                    x: comp.x as i32,
                    y: comp.y as i32,
                    width: out_w as u32,
                    height: out_h as u32,
                    rgba,
                });
            }
        }

        if !rects.is_empty() {
            let cue_index = self.cues.len();
            self.cues.push(BitmapSubtitleCue {
                start: pcs.pts,
                end: pcs.pts + DEFAULT_TRAILING_DURATION_SECS,
                video_width: pcs.video_width.max(1) as u32,
                video_height: pcs.video_height.max(1) as u32,
                rects,
            });
            self.open_cue_index = Some(cue_index);
        }
    }
}

/// Parse a complete Blu-ray PGS (`.sup`) binary byte slice into a [`PgsTrack`].
pub fn parse_pgs(data: &[u8]) -> Result<PgsTrack, ParseError> {
    let mut decoder = PgsDecoder::new();
    let mut offset = 0usize;
    let mut segment_index = 0usize;

    while offset < data.len() {
        segment_index += 1;
        if offset + 13 > data.len() {
            return Err(ParseError::new(
                segment_index,
                "truncated PGS segment header (< 13 bytes)",
            ));
        }
        if data[offset..offset + 2] != PGS_SUP_MAGIC {
            return Err(ParseError::new(
                segment_index,
                format!(
                    "invalid PGS magic bytes: {:02x} {:02x} (expected 'PG')",
                    data[offset],
                    data[offset + 1]
                ),
            ));
        }

        let pts_ticks = read_be_u32(data, offset + 2);
        let _dts_ticks = read_be_u32(data, offset + 6);
        let seg_type_byte = data[offset + 10];
        let seg_size = read_be_u16(data, offset + 11) as usize;
        offset += 13;

        if offset + seg_size > data.len() {
            return Err(ParseError::new(
                segment_index,
                format!(
                    "truncated PGS segment payload (needed {seg_size} bytes, {} remaining)",
                    data.len() - offset
                ),
            ));
        }

        let payload = &data[offset..offset + seg_size];
        offset += seg_size;

        if let Some(seg_type) = PgsSegmentType::from_byte(seg_type_byte) {
            let pts_secs = pts_ticks as f64 / PGS_TIMEBASE;
            decoder.push_segment(pts_secs, seg_type, payload)?;
        }
    }

    Ok(decoder.finish())
}

/// Convert studio-swing YCrCb + Alpha (Blu-ray PGS PDS entry) into straight-alpha RGBA8.
pub fn ycrcb_to_rgba(y: u8, cr: u8, cb: u8, alpha: u8, bt709: bool) -> Rgba {
    let yf = 1.164_383_6 * (y as f32 - 16.0);
    let cbf = cb as f32 - 128.0;
    let crf = cr as f32 - 128.0;

    let (r, g, b) = if bt709 {
        (
            yf + 1.792_741 * crf,
            yf - 0.213_249 * cbf - 0.532_909 * crf,
            yf + 2.112_402 * cbf,
        )
    } else {
        (
            yf + 1.596_027 * crf,
            yf - 0.391_762 * cbf - 0.812_968 * crf,
            yf + 2.017_232 * cbf,
        )
    };

    Rgba {
        r: r.round().clamp(0.0, 255.0) as u8,
        g: g.round().clamp(0.0, 255.0) as u8,
        b: b.round().clamp(0.0, 255.0) as u8,
        a: alpha,
    }
}

/// Decode HDMV PGS run-length encoded palette indices into a `width * height` index buffer.
pub fn decode_pgs_rle(rle: &[u8], width: usize, height: usize) -> Vec<u8> {
    let total = width.saturating_mul(height);
    let mut out = vec![0u8; total];
    if total == 0 {
        return out;
    }

    let mut pos = 0usize;
    let mut row = 0usize;
    let mut col = 0usize;

    while pos < rle.len() && row < height {
        let b = rle[pos];
        pos += 1;

        if b != 0 {
            if col < width {
                out[row * width + col] = b;
            }
            col += 1;
            continue;
        }

        if pos >= rle.len() {
            break;
        }
        let flag = rle[pos];
        pos += 1;

        if flag == 0x00 {
            // End of line.
            row += 1;
            col = 0;
            continue;
        }

        let (run_len, color) = match flag & 0xC0 {
            0x00 => ((flag & 0x3F) as usize, 0u8),
            0x40 => {
                if pos >= rle.len() {
                    break;
                }
                let lo = rle[pos] as usize;
                pos += 1;
                ((((flag & 0x3F) as usize) << 8) | lo, 0u8)
            }
            0x80 => {
                if pos >= rle.len() {
                    break;
                }
                let color = rle[pos];
                pos += 1;
                ((flag & 0x3F) as usize, color)
            }
            _ => {
                if pos + 1 >= rle.len() {
                    break;
                }
                let lo = rle[pos] as usize;
                let color = rle[pos + 1];
                pos += 2;
                ((((flag & 0x3F) as usize) << 8) | lo, color)
            }
        };

        let row_base = row * width;
        let end_col = (col + run_len).min(width);
        if color != 0 {
            for c in col..end_col {
                out[row_base + c] = color;
            }
        }
        col += run_len;
    }

    out
}

fn read_be_u16(data: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([data[offset], data[offset + 1]])
}

fn read_be_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_sup_segment(buf: &mut Vec<u8>, pts_secs: f64, seg_type: u8, payload: &[u8]) {
        let pts = (pts_secs * PGS_TIMEBASE).round() as u32;
        buf.extend_from_slice(&PGS_SUP_MAGIC);
        buf.extend_from_slice(&pts.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.push(seg_type);
        buf.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        buf.extend_from_slice(payload);
    }

    #[test]
    fn decodes_all_pgs_rle_escape_forms() {
        // 8x2 image:
        // Row 0: [1, 0, 0, 2, 2, 2, 0, 0] via literal 1, short zero run (2), short color run (3x2), long zero run (2), EOL
        // Row 1: long color run (8x3), EOL
        let rle = [
            1, // literal 1
            0x00, 0x02, // 2 zeros
            0x00, 0x83, 0x02, // 3 pixels of color 2
            0x00, 0x40, 0x02, // 2 zeros (14-bit form)
            0x00, 0x00, // EOL
            0x00, 0xC0, 0x08, 0x03, // 8 pixels of color 3 (14-bit form)
            0x00, 0x00, // EOL
        ];
        let decoded = decode_pgs_rle(&rle, 8, 2);
        assert_eq!(&decoded[0..8], &[1, 0, 0, 2, 2, 2, 0, 0]);
        assert_eq!(&decoded[8..16], &[3, 3, 3, 3, 3, 3, 3, 3]);
    }

    #[test]
    fn converts_bt709_ycrcb_white_black_and_red() {
        // Studio white: Y=235, Cr=128, Cb=128
        let white = ycrcb_to_rgba(235, 128, 128, 255, true);
        assert_eq!(white, Rgba::WHITE);

        // Studio black: Y=16, Cr=128, Cb=128
        let black = ycrcb_to_rgba(16, 128, 128, 200, true);
        assert_eq!(black, Rgba::with_alpha(0, 0, 0, 200));

        // BT.709 red-ish: Y=63, Cr=240, Cb=102 -> high R, low G/B
        let red = ycrcb_to_rgba(63, 240, 102, 255, true);
        assert!(red.r > 230 && red.g < 20 && red.b < 20);
    }

    #[test]
    fn parses_synthetic_multi_fragment_sup_stream_with_clear_set() {
        let mut sup = Vec::new();

        // Display Set 1 @ 1.0s: 1920x1080, 1 object (id=1) at (100, 900), Epoch Start
        let mut pcs1 = Vec::new();
        pcs1.extend_from_slice(&1920u16.to_be_bytes());
        pcs1.extend_from_slice(&1080u16.to_be_bytes());
        pcs1.push(0x10); // frame rate
        pcs1.extend_from_slice(&1u16.to_be_bytes()); // composition number
        pcs1.push(0x80); // epoch start
        pcs1.push(0x00); // palette update flag
        pcs1.push(0x00); // palette id 0
        pcs1.push(0x01); // 1 composition object
        pcs1.extend_from_slice(&1u16.to_be_bytes()); // object id 1
        pcs1.push(0x00); // window id 0
        pcs1.push(0x00); // not cropped
        pcs1.extend_from_slice(&100u16.to_be_bytes()); // x
        pcs1.extend_from_slice(&900u16.to_be_bytes()); // y
        push_sup_segment(&mut sup, 1.0, 0x16, &pcs1);

        // WDS: window 0 covers (0, 0, 1920, 1080)
        let mut wds = vec![1, 0];
        wds.extend_from_slice(&0u16.to_be_bytes());
        wds.extend_from_slice(&0u16.to_be_bytes());
        wds.extend_from_slice(&1920u16.to_be_bytes());
        wds.extend_from_slice(&1080u16.to_be_bytes());
        push_sup_segment(&mut sup, 1.0, 0x17, &wds);

        // PDS: palette 0, entry 1 = opaque white, entry 2 = semi-transparent red
        let pds = vec![
            0, 0, // palette id 0, version 0
            1, 235, 128, 128, 255, // white
            2, 63, 240, 102, 180, // red alpha 180
        ];
        push_sup_segment(&mut sup, 1.0, 0x14, &pds);

        // ODS split across 2 fragments: 4x2 bitmap (row 0 = 4x white, row 1 = 4x red)
        let rle_part1 = [0x00, 0x84, 0x01, 0x00, 0x00];
        let rle_part2 = [0x00, 0x84, 0x02, 0x00, 0x00];
        let total_len = 4 + rle_part1.len() + rle_part2.len();

        let mut ods1 = Vec::new();
        ods1.extend_from_slice(&1u16.to_be_bytes()); // object id
        ods1.push(0); // version
        ods1.push(0x80); // first fragment only
        ods1.push(((total_len >> 16) & 0xff) as u8);
        ods1.push(((total_len >> 8) & 0xff) as u8);
        ods1.push((total_len & 0xff) as u8);
        ods1.extend_from_slice(&4u16.to_be_bytes()); // width
        ods1.extend_from_slice(&2u16.to_be_bytes()); // height
        ods1.extend_from_slice(&rle_part1);
        push_sup_segment(&mut sup, 1.0, 0x15, &ods1);

        let mut ods2 = Vec::new();
        ods2.extend_from_slice(&1u16.to_be_bytes());
        ods2.push(0);
        ods2.push(0x40); // last fragment
        ods2.extend_from_slice(&rle_part2);
        push_sup_segment(&mut sup, 1.0, 0x15, &ods2);

        // END of Display Set 1
        push_sup_segment(&mut sup, 1.0, 0x80, &[]);

        // Display Set 2 @ 3.5s: Clear screen (0 composition objects)
        let mut pcs2 = Vec::new();
        pcs2.extend_from_slice(&1920u16.to_be_bytes());
        pcs2.extend_from_slice(&1080u16.to_be_bytes());
        pcs2.push(0x10);
        pcs2.extend_from_slice(&2u16.to_be_bytes());
        pcs2.push(0x00); // normal
        pcs2.push(0x00);
        pcs2.push(0x00);
        pcs2.push(0x00); // 0 objects -> clear
        push_sup_segment(&mut sup, 3.5, 0x16, &pcs2);
        push_sup_segment(&mut sup, 3.5, 0x80, &[]);

        let track = parse_pgs(&sup).unwrap();
        assert_eq!((track.video_width, track.video_height), (1920, 1080));
        assert_eq!(track.cues.len(), 1);

        let cue = &track.cues[0];
        assert!((cue.start - 1.0).abs() < 1e-4);
        assert!((cue.end - 3.5).abs() < 1e-4);
        assert_eq!(cue.rects.len(), 1);
        let rect = &cue.rects[0];
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (100, 900, 4, 2));
        // Row 0 pixel 0: white opaque
        assert_eq!(&rect.rgba[0..4], &[255, 255, 255, 255]);
        // Row 1 pixel 0: red alpha 180
        let row1 = 4 * 4;
        assert!(rect.rgba[row1] > 230);
        assert!(rect.rgba[row1 + 1] < 20);
        assert_eq!(rect.rgba[row1 + 3], 180);

        assert!(track.active_at(0.5).is_empty());
        assert_eq!(track.active_at(2.0).len(), 1);
        assert!(track.active_at(3.5).is_empty());
    }

    #[test]
    fn rejects_invalid_magic_and_truncated_segments() {
        assert!(parse_pgs(b"XX0000000000000").is_err());
        assert!(parse_pgs(b"PG\x00\x00").is_err());
        // Valid header claiming 100 bytes payload but none present.
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&PGS_SUP_MAGIC);
        truncated.extend_from_slice(&[0; 8]);
        truncated.push(0x16);
        truncated.extend_from_slice(&100u16.to_be_bytes());
        assert!(parse_pgs(&truncated).is_err());
    }
}

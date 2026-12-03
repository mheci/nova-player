//! Channel layout handling and downmix matrices.
//!
//! Downmix matrix (5.1 -> stereo), coefficients clamped to [-1, 1] output:
//! ```text
//! L = 1.0*L + 0.7071*C + 0.7071*Ls
//! R = 1.0*R + 0.7071*C + 0.7071*Rs
//! ```
//! 7.1 -> stereo:
//! ```text
//! L = 1.0*FL + 0.7071*FC + 0.5*SL + 0.5*BL
//! R = 1.0*FR + 0.7071*FC + 0.5*SR + 0.5*BR
//! ```
//! LFE is excluded (coefficient 0), matching FFmpeg's default downmix and ITU
//! guidance. The matrix is a simplified common form, not strictly
//! energy-preserving; full-scale correlated input is hard-clamped to [-1, 1].

/// Supported input channel layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelLayout {
    Mono,
    Stereo,
    Surround51,
    Surround71,
}

impl ChannelLayout {
    pub fn channels(self) -> usize {
        match self {
            ChannelLayout::Mono => 1,
            ChannelLayout::Stereo => 2,
            ChannelLayout::Surround51 => 6,
            ChannelLayout::Surround71 => 8,
        }
    }
}

/// Clamp a sample to [-1, 1].
pub fn clamp_sample(x: f32) -> f32 {
    x.clamp(-1.0, 1.0)
}

/// Downmix a single frame (interleaved input slice of `in_ch` samples) to stereo.
/// Coefficients are clamped to documented values and output is clamped.
pub fn downmix_frame(input: &[f32], layout: ChannelLayout) -> [f32; 2] {
    match layout {
        ChannelLayout::Mono => {
            let v = clamp_sample(input.first().copied().unwrap_or(0.0));
            [v, v]
        }
        ChannelLayout::Stereo => [
            clamp_sample(input.first().copied().unwrap_or(0.0)),
            clamp_sample(input.get(1).copied().unwrap_or(0.0)),
        ],
        // 5.1 order: L, R, C, LFE, Ls, Rs
        ChannelLayout::Surround51 => {
            let l = *input.first().unwrap_or(&0.0);
            let r = *input.get(1).unwrap_or(&0.0);
            let c = *input.get(2).unwrap_or(&0.0);
            let _lfe = *input.get(3).unwrap_or(&0.0);
            let ls = *input.get(4).unwrap_or(&0.0);
            let rs = *input.get(5).unwrap_or(&0.0);
            // FFmpeg/ITU-style: center/surround at 1/sqrt(2), LFE excluded.
            let left =
                l + std::f32::consts::FRAC_1_SQRT_2 * c + std::f32::consts::FRAC_1_SQRT_2 * ls;
            let right =
                r + std::f32::consts::FRAC_1_SQRT_2 * c + std::f32::consts::FRAC_1_SQRT_2 * rs;
            [clamp_sample(left), clamp_sample(right)]
        }
        // FFmpeg 7.1 order: FL, FR, FC, LFE, BL, BR, SL, SR
        ChannelLayout::Surround71 => {
            let fl = *input.first().unwrap_or(&0.0);
            let fr = *input.get(1).unwrap_or(&0.0);
            let fc = *input.get(2).unwrap_or(&0.0);
            let _lfe = *input.get(3).unwrap_or(&0.0);
            let bl = *input.get(4).unwrap_or(&0.0);
            let br = *input.get(5).unwrap_or(&0.0);
            let sl = *input.get(6).unwrap_or(&0.0);
            let sr = *input.get(7).unwrap_or(&0.0);
            let left = fl + std::f32::consts::FRAC_1_SQRT_2 * fc + 0.5 * sl + 0.5 * bl;
            let right = fr + std::f32::consts::FRAC_1_SQRT_2 * fc + 0.5 * sr + 0.5 * br;
            [clamp_sample(left), clamp_sample(right)]
        }
    }
}

/// Downmix an interleaved buffer of `in_ch`-channel frames to stereo interleaved.
pub fn downmix_interleaved(input: &[f32], in_ch: usize, layout: ChannelLayout) -> Vec<f32> {
    if in_ch == 0 {
        return Vec::new();
    }
    let frames = input.len() / in_ch;
    let mut out = Vec::with_capacity(frames * 2);
    for f in 0..frames {
        let frame = &input[f * in_ch..(f + 1) * in_ch];
        let s = downmix_frame(frame, layout);
        out.push(s[0]);
        out.push(s[1]);
    }
    out
}

/// Map interleaved input of `in_ch` channels to `out_ch` channels using the
/// documented downmix matrices. This is the conversion the `Feeder` applies
/// after resampling; it never duplicates front-left for surround input.
///
/// - Stereo output: 5.1/7.1 use the matrix above; mono is duplicated.
/// - Mono output: the downmixed stereo pair is averaged (L+R)/2.
/// - More than two output channels: L/R occupy the first two channels, the
///   rest are zeroed (the spike does not upmix to surround).
pub fn to_output_channels(input: &[f32], in_ch: usize, out_ch: usize) -> Vec<f32> {
    if in_ch == 0 || out_ch == 0 {
        return Vec::new();
    }
    if in_ch == out_ch {
        return input.to_vec();
    }
    let stereo = match in_ch {
        1 => downmix_interleaved(input, 1, ChannelLayout::Mono),
        2 => downmix_interleaved(input, 2, ChannelLayout::Stereo),
        6 => downmix_interleaved(input, 6, ChannelLayout::Surround51),
        8 => downmix_interleaved(input, 8, ChannelLayout::Surround71),
        _ => {
            // Unknown layout: treat the first two channels as L/R.
            let frames = input.len() / in_ch;
            let mut s = Vec::with_capacity(frames * 2);
            for f in 0..frames {
                s.push(clamp_sample(input[f * in_ch]));
                s.push(clamp_sample(input[f * in_ch + 1.min(in_ch - 1)]));
            }
            s
        }
    };
    match out_ch {
        1 => stereo
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| clamp_sample(0.5 * (p[0] + p[1])))
            .collect(),
        2 => stereo,
        _ => {
            let frames = stereo.len() / 2;
            let mut out = vec![0.0f32; frames * out_ch];
            for f in 0..frames {
                out[f * out_ch] = stereo[f * 2];
                out[f * out_ch + 1] = stereo[f * 2 + 1];
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_passthrough() {
        let out = downmix_interleaved(&[0.1, 0.2, 0.3, 0.4], 2, ChannelLayout::Stereo);
        assert_eq!(out, vec![0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn mono_duplicates() {
        let out = downmix_interleaved(&[0.5, -0.25], 1, ChannelLayout::Mono);
        assert_eq!(out, vec![0.5, 0.5, -0.25, -0.25]);
    }

    #[test]
    fn five_one_center() {
        // center channel only -> both outputs std::f32::consts::FRAC_1_SQRT_2
        let mut frame = vec![0.0f32; 6];
        frame[2] = 1.0;
        let out = downmix_frame(&frame, ChannelLayout::Surround51);
        assert!((out[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4);
        assert!((out[1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4);
    }

    #[test]
    fn clamp_coefficients() {
        // all channels max -> clamped to 1
        let frame = vec![1.0f32; 6];
        let out = downmix_frame(&frame, ChannelLayout::Surround51);
        assert_eq!(out, [1.0, 1.0]);
    }

    #[test]
    fn seven_one() {
        let mut frame = vec![0.0f32; 8];
        frame[6] = 1.0; // left back
        let out = downmix_frame(&frame, ChannelLayout::Surround71);
        assert!(out[0] > 0.4 && out[0] < 0.6);
        assert_eq!(out[1], 0.0);
    }

    #[test]
    fn clipping_full_scale() {
        let frame = vec![1.0f32; 6];
        let out = downmix_frame(&frame, ChannelLayout::Surround51);
        assert_eq!(out, [1.0, 1.0]);
        // not NaN/wrapped
        assert!(out[0].is_finite() && out[1].is_finite());
    }

    #[test]
    fn to_stereo_center_and_surround() {
        let mut frame = vec![0.0f32; 6];
        frame[2] = 1.0; // center only
        let out = to_output_channels(&frame, 6, 2);
        assert_eq!(out.len(), 2);
        assert!((out[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4);
        assert!((out[1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4);

        let mut frame = vec![0.0f32; 6];
        frame[4] = 1.0; // left surround only
        let out = to_output_channels(&frame, 6, 2);
        assert!((out[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-4);
        assert_eq!(out[1], 0.0);
    }

    #[test]
    fn to_stereo_seven_one_does_not_duplicate_front_left() {
        let mut frame = vec![0.0f32; 8];
        frame[0] = 0.5; // FL
        frame[1] = -0.5; // FR
        frame[2] = 0.25; // FC
        frame[6] = 0.5; // SL
        let out = to_output_channels(&frame, 8, 2);
        assert_eq!(out.len(), 2);
        assert!(out[0] > out[1]);
        assert!((out[0] - (0.5 + std::f32::consts::FRAC_1_SQRT_2 * 0.25 + 0.25)).abs() < 1e-4);
    }

    #[test]
    fn to_mono_averages_stereo() {
        let out = to_output_channels(&[1.0, 0.0], 2, 1);
        assert_eq!(out, vec![0.5]);
    }
}

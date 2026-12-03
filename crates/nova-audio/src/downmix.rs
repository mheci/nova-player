//! Channel layout handling and downmix matrices.
//!
//! Downmix matrix (5.1 -> stereo), coefficients clamped to [-1, 1] output:
//! ```text
//! L = 1.0*L + 0.7071*C + 0.7071*Ls + 0.5*LFE
//! R = 1.0*R + 0.7071*C + 0.7071*Rs + 0.5*LFE
//! ```
//! 7.1 -> stereo:
//! ```text
//! L = 1.0*L + 0.7071*C + 0.5*Ls + 0.5*Lb + 0.5*LFE
//! R = 1.0*R + 0.7071*C + 0.5*Rs + 0.5*Rb + 0.5*LFE
//! ```
//! This follows the common ITU-R BS.775-style energy-preserving sum with
//! 0.7071 = 1/sqrt(2) for center/surround. It is a simplified matrix: FFmpeg
//! may apply additional LFE attenuation or phase terms; differences are bounded
//! and output is hard-clamped to [-1, 1].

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
            let lfe = *input.get(3).unwrap_or(&0.0);
            let ls = *input.get(4).unwrap_or(&0.0);
            let rs = *input.get(5).unwrap_or(&0.0);
            // Documented matrix (ITU-ish): 0.707 center/surround, 0.5 LFE
            let left = l
                + std::f32::consts::FRAC_1_SQRT_2 * c
                + std::f32::consts::FRAC_1_SQRT_2 * ls
                + 0.5 * lfe;
            let right = r
                + std::f32::consts::FRAC_1_SQRT_2 * c
                + std::f32::consts::FRAC_1_SQRT_2 * rs
                + 0.5 * lfe;
            [clamp_sample(left), clamp_sample(right)]
        }
        // 7.1 order: L, R, C, LFE, Ls, Rs, Lb, Rb
        ChannelLayout::Surround71 => {
            let l = *input.first().unwrap_or(&0.0);
            let r = *input.get(1).unwrap_or(&0.0);
            let c = *input.get(2).unwrap_or(&0.0);
            let lfe = *input.get(3).unwrap_or(&0.0);
            let ls = *input.get(4).unwrap_or(&0.0);
            let rs = *input.get(5).unwrap_or(&0.0);
            let lb = *input.get(6).unwrap_or(&0.0);
            let rb = *input.get(7).unwrap_or(&0.0);
            let left = l + std::f32::consts::FRAC_1_SQRT_2 * c + 0.5 * ls + 0.5 * lb + 0.5 * lfe;
            let right = r + std::f32::consts::FRAC_1_SQRT_2 * c + 0.5 * rs + 0.5 * rb + 0.5 * lfe;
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
}

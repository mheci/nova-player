//! Channel layout handling and ITU-R BS.775-3 downmix matrices.
//!
//! Default ITU-R BS.775 downmix matrix (5.1 -> stereo), coefficients clamped to [-1, 1] output:
//! ```text
//! L = 1.0*L + 0.7071*C + 0.7071*Ls (+ lfe_mix * LFE)
//! R = 1.0*R + 0.7071*C + 0.7071*Rs (+ lfe_mix * LFE)
//! ```
//! 7.1 -> stereo:
//! ```text
//! L = 1.0*FL + 0.7071*FC + 0.5*SL + 0.5*BL (+ lfe_mix * LFE)
//! R = 1.0*FR + 0.7071*FC + 0.5*SR + 0.5*BR (+ lfe_mix * LFE)
//! ```
//! By default LFE is excluded (`lfe_mix = 0.0`) and `dialogue_boost_db = 0.0`,
//! matching FFmpeg's default downmix and ITU-R BS.775 guidance. Callers can
//! customize LFE fold-in, center dialogue boost, and peak-preserving
//! normalization via [`DownmixConfig`].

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

/// Configurable ITU-R BS.775 5.1/7.1 -> 2.0 downmix parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DownmixConfig {
    /// Base center channel coefficient (default `1/sqrt(2)` = -3.01 dB per ITU-R BS.775).
    pub center_gain: f32,
    /// Surround channel coefficient for 5.1 Ls/Rs (default `1/sqrt(2)` = -3.01 dB).
    /// For 7.1, side and back channels each receive `surround_gain * FRAC_1_SQRT_2`
    /// (= 0.5 when `surround_gain == FRAC_1_SQRT_2`) so total surround energy matches 5.1.
    pub surround_gain: f32,
    /// LFE channel fold-in coefficient applied equally to L and R (default `0.0`,
    /// clamped to `[0.0, 1.0]`).
    pub lfe_mix: f32,
    /// Additional dialogue boost in dB applied to the center channel
    /// (default `0.0` dB, clamped to `[-12.0, +12.0]` dB).
    pub dialogue_boost_db: f32,
    /// When `true`, divide each channel sum by the sum of active matrix weights
    /// so correlated full-scale surround input never clips.
    pub normalize: bool,
}

impl Default for DownmixConfig {
    fn default() -> Self {
        Self::itu_bs775()
    }
}

impl DownmixConfig {
    /// Standard ITU-R BS.775-3 downmix (center -3 dB, surround -3 dB, LFE excluded).
    pub const fn itu_bs775() -> Self {
        Self {
            center_gain: std::f32::consts::FRAC_1_SQRT_2,
            surround_gain: std::f32::consts::FRAC_1_SQRT_2,
            lfe_mix: 0.0,
            dialogue_boost_db: 0.0,
            normalize: false,
        }
    }

    /// ITU-R BS.775 downmix with LFE folded in at `lfe_mix` (clamped `[0.0, 1.0]`).
    pub fn with_lfe(mut self, lfe_mix: f32) -> Self {
        self.lfe_mix = if lfe_mix.is_finite() {
            lfe_mix.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self
    }

    /// Apply a center-channel dialogue boost in dB (clamped `[-12.0, +12.0]`).
    pub fn with_dialogue_boost_db(mut self, boost_db: f32) -> Self {
        self.dialogue_boost_db = if boost_db.is_finite() {
            boost_db.clamp(-12.0, 12.0)
        } else {
            0.0
        };
        self
    }

    /// Enable or disable weight-sum normalization (prevents correlated full-scale clipping).
    pub const fn with_normalize(mut self, normalize: bool) -> Self {
        self.normalize = normalize;
        self
    }

    /// Night / clear-dialogue preset: +3 dB center boost, LFE excluded, normalized.
    pub const fn night_dialogue() -> Self {
        Self {
            center_gain: std::f32::consts::FRAC_1_SQRT_2,
            surround_gain: std::f32::consts::FRAC_1_SQRT_2,
            lfe_mix: 0.0,
            dialogue_boost_db: 3.0,
            normalize: true,
        }
    }

    #[inline]
    fn effective_center_gain(self) -> f32 {
        let base = if self.center_gain.is_finite() {
            self.center_gain.clamp(0.0, 2.0)
        } else {
            std::f32::consts::FRAC_1_SQRT_2
        };
        let boost_db = if self.dialogue_boost_db.is_finite() {
            self.dialogue_boost_db.clamp(-12.0, 12.0)
        } else {
            0.0
        };
        if boost_db.abs() < 1e-6 {
            base
        } else {
            base * 10.0_f32.powf(boost_db / 20.0)
        }
    }

    #[inline]
    fn effective_surround_gain(self) -> f32 {
        if self.surround_gain.is_finite() {
            self.surround_gain.clamp(0.0, 2.0)
        } else {
            std::f32::consts::FRAC_1_SQRT_2
        }
    }

    #[inline]
    fn effective_lfe_mix(self) -> f32 {
        if self.lfe_mix.is_finite() {
            self.lfe_mix.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// Clamp a sample to [-1, 1].
pub fn clamp_sample(x: f32) -> f32 {
    x.clamp(-1.0, 1.0)
}

/// Downmix a single frame (interleaved input slice of `in_ch` samples) to stereo
/// using the default ITU-R BS.775 matrix.
pub fn downmix_frame(input: &[f32], layout: ChannelLayout) -> [f32; 2] {
    downmix_frame_with_config(input, layout, DownmixConfig::itu_bs775())
}

/// Downmix a single frame (interleaved input slice of `in_ch` samples) to stereo
/// using custom ITU-R BS.775 parameters (`lfe_mix`, `dialogue_boost_db`, `normalize`).
pub fn downmix_frame_with_config(
    input: &[f32],
    layout: ChannelLayout,
    config: DownmixConfig,
) -> [f32; 2] {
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

            let cg = config.effective_center_gain();
            let sg = config.effective_surround_gain();
            let lg = config.effective_lfe_mix();
            let norm = if config.normalize {
                1.0 / (1.0 + cg + sg + lg)
            } else {
                1.0
            };

            let left = (l + cg * c + sg * ls + lg * lfe) * norm;
            let right = (r + cg * c + sg * rs + lg * lfe) * norm;
            [clamp_sample(left), clamp_sample(right)]
        }
        // FFmpeg/SMPTE 7.1 order: FL, FR, FC, LFE, BL, BR, SL, SR
        ChannelLayout::Surround71 => {
            let fl = *input.first().unwrap_or(&0.0);
            let fr = *input.get(1).unwrap_or(&0.0);
            let fc = *input.get(2).unwrap_or(&0.0);
            let lfe = *input.get(3).unwrap_or(&0.0);
            let bl = *input.get(4).unwrap_or(&0.0);
            let br = *input.get(5).unwrap_or(&0.0);
            let sl = *input.get(6).unwrap_or(&0.0);
            let sr = *input.get(7).unwrap_or(&0.0);

            let cg = config.effective_center_gain();
            // Split surround gain equally in power across side + back (0.5 each when sg == 1/sqrt(2)).
            let s_each = config.effective_surround_gain() * std::f32::consts::FRAC_1_SQRT_2;
            let lg = config.effective_lfe_mix();
            let norm = if config.normalize {
                1.0 / (1.0 + cg + 2.0 * s_each + lg)
            } else {
                1.0
            };

            let left = (fl + cg * fc + s_each * sl + s_each * bl + lg * lfe) * norm;
            let right = (fr + cg * fc + s_each * sr + s_each * br + lg * lfe) * norm;
            [clamp_sample(left), clamp_sample(right)]
        }
    }
}

/// Downmix an interleaved buffer of `in_ch`-channel frames to stereo interleaved.
pub fn downmix_interleaved(input: &[f32], in_ch: usize, layout: ChannelLayout) -> Vec<f32> {
    downmix_interleaved_with_config(input, in_ch, layout, DownmixConfig::itu_bs775())
}

/// Downmix an interleaved buffer of `in_ch`-channel frames to stereo interleaved
/// with custom ITU-R BS.775 parameters.
pub fn downmix_interleaved_with_config(
    input: &[f32],
    in_ch: usize,
    layout: ChannelLayout,
    config: DownmixConfig,
) -> Vec<f32> {
    if in_ch == 0 {
        return Vec::new();
    }
    let frames = input.len() / in_ch;
    let mut out = Vec::with_capacity(frames * 2);
    for f in 0..frames {
        let frame = &input[f * in_ch..(f + 1) * in_ch];
        let s = downmix_frame_with_config(frame, layout, config);
        out.push(s[0]);
        out.push(s[1]);
    }
    out
}

/// Map interleaved input of `in_ch` channels to `out_ch` channels using the
/// documented default ITU-R BS.775 downmix matrices.
pub fn to_output_channels(input: &[f32], in_ch: usize, out_ch: usize) -> Vec<f32> {
    to_output_channels_with_config(input, in_ch, out_ch, DownmixConfig::itu_bs775())
}

/// Map interleaved input of `in_ch` channels to `out_ch` channels using custom
/// ITU-R BS.775 downmix settings.
pub fn to_output_channels_with_config(
    input: &[f32],
    in_ch: usize,
    out_ch: usize,
    config: DownmixConfig,
) -> Vec<f32> {
    if in_ch == 0 || out_ch == 0 {
        return Vec::new();
    }
    if in_ch == out_ch {
        return input.to_vec();
    }
    let stereo = match in_ch {
        1 => downmix_interleaved_with_config(input, 1, ChannelLayout::Mono, config),
        2 => downmix_interleaved_with_config(input, 2, ChannelLayout::Stereo, config),
        6 => downmix_interleaved_with_config(input, 6, ChannelLayout::Surround51, config),
        8 => downmix_interleaved_with_config(input, 8, ChannelLayout::Surround71, config),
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

    #[test]
    fn configurable_lfe_mix_adds_equally_to_left_and_right() {
        // 5.1 with LFE-only signal
        let mut frame = [0.0f32; 6];
        frame[3] = 0.8;
        let default_out = downmix_frame_with_config(
            &frame,
            ChannelLayout::Surround51,
            DownmixConfig::itu_bs775(),
        );
        assert_eq!(default_out, [0.0, 0.0]);

        let lfe_cfg = DownmixConfig::itu_bs775().with_lfe(0.5);
        let lfe_out = downmix_frame_with_config(&frame, ChannelLayout::Surround51, lfe_cfg);
        assert!((lfe_out[0] - 0.4).abs() < 1e-5);
        assert!((lfe_out[1] - 0.4).abs() < 1e-5);

        // 7.1 with LFE-only signal
        let mut frame71 = [0.0f32; 8];
        frame71[3] = 0.6;
        let out71 = downmix_frame_with_config(&frame71, ChannelLayout::Surround71, lfe_cfg);
        assert!((out71[0] - 0.3).abs() < 1e-5);
        assert!((out71[1] - 0.3).abs() < 1e-5);
    }

    #[test]
    fn dialogue_boost_increases_center_channel_gain() {
        let mut frame = [0.0f32; 6];
        frame[2] = 0.25; // center only
        let base = downmix_frame_with_config(
            &frame,
            ChannelLayout::Surround51,
            DownmixConfig::itu_bs775(),
        );
        let boosted = downmix_frame_with_config(
            &frame,
            ChannelLayout::Surround51,
            DownmixConfig::itu_bs775().with_dialogue_boost_db(6.0),
        );
        // +6 dB is ~1.995x amplitude
        let ratio = boosted[0] / base[0];
        assert!(
            (ratio - 1.995_26).abs() < 0.02,
            "unexpected boost ratio {ratio}"
        );
        assert!((boosted[0] - boosted[1]).abs() < 1e-6);
    }

    #[test]
    fn normalized_downmix_prevents_full_scale_correlated_clipping() {
        let cfg = DownmixConfig::itu_bs775()
            .with_lfe(0.5)
            .with_normalize(true);
        let full51 = [1.0f32; 6];
        let out51 = downmix_frame_with_config(&full51, ChannelLayout::Surround51, cfg);
        assert!((out51[0] - 1.0).abs() < 1e-5);
        assert!((out51[1] - 1.0).abs() < 1e-5);

        // Half-scale correlated input stays at 0.5 (linear, no hard-clip distortion).
        let half51 = [0.5f32; 6];
        let out_half = downmix_frame_with_config(&half51, ChannelLayout::Surround51, cfg);
        assert!((out_half[0] - 0.5).abs() < 1e-5);
        assert!((out_half[1] - 0.5).abs() < 1e-5);

        let half71 = [0.5f32; 8];
        let out71 = downmix_frame_with_config(&half71, ChannelLayout::Surround71, cfg);
        assert!((out71[0] - 0.5).abs() < 1e-5);
        assert!((out71[1] - 0.5).abs() < 1e-5);
    }
}

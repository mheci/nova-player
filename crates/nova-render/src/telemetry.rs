//! Zero-allocation MPV-grade render performance telemetry (`Shift+I` foundation).

use std::time::Duration;

use crate::quality::{
    ColorMatrix, ColorRange, DebandConfig, DitherMode, HdrMode, QualityConfig, ScalerKind,
};

/// Selectable multi-renderer backend identifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RendererKind {
    /// Automatic selection based on probed host capabilities.
    #[default]
    Auto,
    /// High-quality wgpu shader pipeline (Bicubic/Lanczos3/Spline36, colorimetry, EQ, deband, dither).
    WgpuHighQuality,
    /// Minimal-overhead wgpu bilinear path for maximum battery and FPS.
    WgpuFast,
    /// Native Windows 11 Direct3D 11 `ID3D11VideoProcessor` / DXGI 1.6 Flip Model backend.
    D3D11Native,
    /// Pure-CPU / WARP compatibility renderer for headless, RDP, or broken GPU drivers.
    SoftwareFallback,
}

impl RendererKind {
    /// True for concrete backends (everything except [`Self::Auto`]).
    pub const fn is_concrete(self) -> bool {
        !matches!(self, Self::Auto)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::WgpuHighQuality => "wgpu-high-quality",
            Self::WgpuFast => "wgpu-fast",
            Self::D3D11Native => "d3d11-native",
            Self::SoftwareFallback => "software-fallback",
        }
    }
}

/// Present mode label reported in telemetry (covers both wgpu and DXGI 1.6 modes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PresentModeLabel {
    #[default]
    Fifo,
    FifoRelaxed,
    Mailbox,
    Immediate,
    DxgiFlipDiscard,
    DxgiFlipTearing,
    Software,
}

impl PresentModeLabel {
    pub const fn from_wgpu(mode: wgpu::PresentMode) -> Self {
        match mode {
            wgpu::PresentMode::Fifo => Self::Fifo,
            wgpu::PresentMode::FifoRelaxed => Self::FifoRelaxed,
            wgpu::PresentMode::Mailbox => Self::Mailbox,
            wgpu::PresentMode::Immediate => Self::Immediate,
            wgpu::PresentMode::AutoVsync => Self::Fifo,
            wgpu::PresentMode::AutoNoVsync => Self::Immediate,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Fifo => "fifo-vsync",
            Self::FifoRelaxed => "fifo-relaxed",
            Self::Mailbox => "mailbox",
            Self::Immediate => "immediate",
            Self::DxgiFlipDiscard => "dxgi-flip-discard",
            Self::DxgiFlipTearing => "dxgi-flip-tearing",
            Self::Software => "software",
        }
    }
}

/// Zero-allocation, `Copy` snapshot of renderer performance and quality state
/// suitable for a per-frame `Shift+I` telemetry HUD.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RenderTelemetry {
    pub renderer: RendererKind,
    pub scaler: ScalerKind,
    pub color_matrix: ColorMatrix,
    pub color_range: ColorRange,
    pub hdr_mode: HdrMode,
    pub dither: DitherMode,
    pub deband_enabled: bool,
    pub present_mode: PresentModeLabel,
    /// True when Windows DirectComposition / DXGI hardware overlay (MPO) is active.
    pub mpo_active: bool,
    pub source_width: u32,
    pub source_height: u32,
    pub target_width: u32,
    pub target_height: u32,
    /// Last frame upload duration in microseconds.
    pub upload_us: u64,
    /// Last frame shader / processing duration in microseconds.
    pub render_us: u64,
    /// Last frame present / submit duration in microseconds.
    pub present_us: u64,
    /// Sum of last frame's upload + render + present microseconds.
    pub total_frame_us: u64,
    /// Exponential moving average upload time in microseconds.
    pub avg_upload_us: u64,
    /// Exponential moving average render time in microseconds.
    pub avg_render_us: u64,
    /// Exponential moving average present time in microseconds.
    pub avg_present_us: u64,
    pub presented_frames: u64,
    pub dropped_frames: u64,
    pub delayed_frames: u64,
    /// Number of surface / pipeline / backend rebuilds.
    pub rebuilds: u64,
}

impl Default for RenderTelemetry {
    fn default() -> Self {
        Self {
            renderer: RendererKind::SoftwareFallback,
            scaler: ScalerKind::Bilinear,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            hdr_mode: HdrMode::Sdr,
            dither: DitherMode::None,
            deband_enabled: false,
            present_mode: PresentModeLabel::Fifo,
            mpo_active: false,
            source_width: 0,
            source_height: 0,
            target_width: 0,
            target_height: 0,
            upload_us: 0,
            render_us: 0,
            present_us: 0,
            total_frame_us: 0,
            avg_upload_us: 0,
            avg_render_us: 0,
            avg_present_us: 0,
            presented_frames: 0,
            dropped_frames: 0,
            delayed_frames: 0,
            rebuilds: 0,
        }
    }
}

/// Zero-allocation per-renderer telemetry accumulator.
#[derive(Clone, Copy, Debug)]
pub struct TelemetryTracker {
    snapshot: RenderTelemetry,
    upload_samples: u64,
    render_samples: u64,
    present_samples: u64,
}

impl TelemetryTracker {
    pub fn new(
        renderer: RendererKind,
        quality: QualityConfig,
        present_mode: PresentModeLabel,
        source_width: u32,
        source_height: u32,
    ) -> Self {
        let mut tracker = Self {
            snapshot: RenderTelemetry {
                renderer,
                present_mode,
                source_width,
                source_height,
                ..RenderTelemetry::default()
            },
            upload_samples: 0,
            render_samples: 0,
            present_samples: 0,
        };
        tracker.apply_quality(quality);
        tracker
    }

    pub fn apply_quality(&mut self, quality: QualityConfig) {
        self.snapshot.scaler = quality.scaler;
        self.snapshot.color_matrix = quality.color_matrix;
        self.snapshot.color_range = quality.color_range;
        self.snapshot.hdr_mode = quality.hdr_mode;
        self.snapshot.dither = quality.dither;
        self.snapshot.deband_enabled = quality.deband.enabled;
    }

    pub fn set_deband(&mut self, deband: DebandConfig) {
        self.snapshot.deband_enabled = deband.enabled;
    }

    pub fn set_source_size(&mut self, width: u32, height: u32) {
        self.snapshot.source_width = width;
        self.snapshot.source_height = height;
    }

    pub fn set_target_size(&mut self, width: u32, height: u32) {
        self.snapshot.target_width = width;
        self.snapshot.target_height = height;
    }

    pub fn set_present_mode(&mut self, present_mode: PresentModeLabel) {
        self.snapshot.present_mode = present_mode;
    }

    pub fn set_mpo_active(&mut self, active: bool) {
        self.snapshot.mpo_active = active;
    }

    pub fn record_upload(&mut self, elapsed: Duration) {
        let us = duration_to_us(elapsed);
        self.snapshot.upload_us = us;
        self.snapshot.avg_upload_us =
            ema_update(self.snapshot.avg_upload_us, us, self.upload_samples);
        self.upload_samples = self.upload_samples.saturating_add(1);
        self.refresh_total();
    }

    pub fn record_render(&mut self, elapsed: Duration) {
        let us = duration_to_us(elapsed);
        self.snapshot.render_us = us;
        self.snapshot.avg_render_us =
            ema_update(self.snapshot.avg_render_us, us, self.render_samples);
        self.render_samples = self.render_samples.saturating_add(1);
        self.refresh_total();
    }

    pub fn record_present(&mut self, elapsed: Duration) {
        let us = duration_to_us(elapsed);
        self.snapshot.present_us = us;
        self.snapshot.avg_present_us =
            ema_update(self.snapshot.avg_present_us, us, self.present_samples);
        self.present_samples = self.present_samples.saturating_add(1);
        self.snapshot.presented_frames = self.snapshot.presented_frames.saturating_add(1);
        self.refresh_total();
    }

    pub fn record_dropped(&mut self) {
        self.snapshot.dropped_frames = self.snapshot.dropped_frames.saturating_add(1);
    }

    pub fn record_delayed(&mut self) {
        self.snapshot.delayed_frames = self.snapshot.delayed_frames.saturating_add(1);
    }

    pub fn record_rebuild(&mut self) {
        self.snapshot.rebuilds = self.snapshot.rebuilds.saturating_add(1);
    }

    /// Carry forward cumulative frame counters across a runtime renderer switch.
    pub fn carry_counters_from(&mut self, prev: RenderTelemetry) {
        self.snapshot.presented_frames = self
            .snapshot
            .presented_frames
            .saturating_add(prev.presented_frames);
        self.snapshot.dropped_frames = self
            .snapshot
            .dropped_frames
            .saturating_add(prev.dropped_frames);
        self.snapshot.delayed_frames = self
            .snapshot
            .delayed_frames
            .saturating_add(prev.delayed_frames);
        self.snapshot.rebuilds = self
            .snapshot
            .rebuilds
            .saturating_add(prev.rebuilds)
            .saturating_add(1);
    }

    /// Zero-allocation telemetry snapshot.
    pub const fn snapshot(&self) -> RenderTelemetry {
        self.snapshot
    }

    fn refresh_total(&mut self) {
        self.snapshot.total_frame_us = self
            .snapshot
            .upload_us
            .saturating_add(self.snapshot.render_us)
            .saturating_add(self.snapshot.present_us);
    }
}

fn duration_to_us(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}

fn ema_update(prev: u64, sample: u64, seen: u64) -> u64 {
    if seen == 0 {
        sample
    } else {
        // 1/8 exponential moving average without floating-point drift.
        (prev.saturating_mul(7).saturating_add(sample) + 4) / 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_records_stage_timings_ema_and_counters() {
        let mut tracker = TelemetryTracker::new(
            RendererKind::WgpuHighQuality,
            QualityConfig::high_quality(),
            PresentModeLabel::Fifo,
            1920,
            1080,
        );
        tracker.set_target_size(3840, 2160);
        tracker.record_upload(Duration::from_micros(200));
        tracker.record_render(Duration::from_micros(600));
        tracker.record_present(Duration::from_micros(100));

        let snap = tracker.snapshot();
        assert_eq!(snap.renderer, RendererKind::WgpuHighQuality);
        assert_eq!(snap.scaler, ScalerKind::Spline36);
        assert_eq!(snap.source_width, 1920);
        assert_eq!(snap.target_width, 3840);
        assert_eq!(snap.upload_us, 200);
        assert_eq!(snap.render_us, 600);
        assert_eq!(snap.present_us, 100);
        assert_eq!(snap.total_frame_us, 900);
        assert_eq!(snap.avg_upload_us, 200);
        assert_eq!(snap.presented_frames, 1);

        // Second sample pulls EMA smoothly toward new values.
        tracker.record_upload(Duration::from_micros(1000));
        tracker.record_dropped();
        tracker.record_delayed();
        tracker.record_rebuild();
        let snap2 = tracker.snapshot();
        assert_eq!(snap2.upload_us, 1000);
        assert_eq!(snap2.avg_upload_us, 300); // (200*7 + 1000 + 4) / 8 = 300
        assert_eq!(snap2.dropped_frames, 1);
        assert_eq!(snap2.delayed_frames, 1);
        assert_eq!(snap2.rebuilds, 1);
    }

    #[test]
    fn carry_counters_preserves_history_across_backend_switch() {
        let mut a = TelemetryTracker::new(
            RendererKind::WgpuHighQuality,
            QualityConfig::high_quality(),
            PresentModeLabel::Fifo,
            1280,
            720,
        );
        a.record_present(Duration::from_micros(400));
        a.record_present(Duration::from_micros(400));
        a.record_dropped();
        a.record_delayed();

        let mut b = TelemetryTracker::new(
            RendererKind::WgpuFast,
            QualityConfig::fast(),
            PresentModeLabel::Mailbox,
            1280,
            720,
        );
        b.carry_counters_from(a.snapshot());
        let snap = b.snapshot();
        assert_eq!(snap.presented_frames, 2);
        assert_eq!(snap.dropped_frames, 1);
        assert_eq!(snap.delayed_frames, 1);
        assert_eq!(snap.rebuilds, 1);
    }
}

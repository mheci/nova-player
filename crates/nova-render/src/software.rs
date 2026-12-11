//! Pure-CPU fallback renderer for headless CI, RDP, or broken GPU drivers.
//!
//! Implements the full [`crate::quality::QualityConfig`] pipeline (Bilinear,
//! Bicubic Catmull-Rom, Lanczos3, Spline36, BT.601/709/2020 x Limited/Full,
//! Video EQ with exact neutral bypass, lightweight debanding, and 4x4 Bayer /
//! triangular dithering) without requiring any GPU adapter.

use std::time::Instant;

use crate::gpu::{plane_dimensions, validate_dimensions, PlaneDimensions, RenderError};
use crate::hq_surface::validate_plane;
use crate::offscreen::MAX_PIXELS;
use crate::quality::{
    bayer_4x4, catmull_rom_weight, lanczos3_weight, spline36_weight, triangular_noise, yuv_to_rgb,
    DitherMode, QualityConfig, ScalerKind,
};
use crate::renderer::{RendererCapabilities, VideoRenderer};
use crate::telemetry::{PresentModeLabel, RenderTelemetry, RendererKind, TelemetryTracker};
use crate::video_surface::Yuv420pPlanes;

const SOFTWARE_MAX_DIM: u32 = 8192;

/// Pure-Rust CPU video renderer implementing [`VideoRenderer`].
pub struct SoftwareFallbackRenderer {
    dims: PlaneDimensions,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    has_upload: bool,
    quality: QualityConfig,
    frame_index: u32,
    caps: RendererCapabilities,
    telemetry: TelemetryTracker,
}

impl SoftwareFallbackRenderer {
    pub fn new(width: u32, height: u32, quality: QualityConfig) -> Result<Self, RenderError> {
        validate_software_size(width, height)?;
        let dims = plane_dimensions(width, height);
        let y_len = dims.y_width as usize * dims.y_height as usize;
        let uv_len = dims.uv_width as usize * dims.uv_height as usize;
        let caps = Self::static_capabilities();
        let telemetry = TelemetryTracker::new(
            RendererKind::SoftwareFallback,
            quality,
            PresentModeLabel::Software,
            width,
            height,
        );
        Ok(Self {
            dims,
            y: vec![0u8; y_len],
            u: vec![128u8; uv_len],
            v: vec![128u8; uv_len],
            has_upload: false,
            quality,
            frame_index: 0,
            caps,
            telemetry,
        })
    }

    pub fn static_capabilities() -> RendererCapabilities {
        RendererCapabilities {
            kind: RendererKind::SoftwareFallback,
            name: "Software CPU Fallback (Pure Rust)".into(),
            supports_hq_scalers: true,
            supports_hdr10_passthrough: false,
            supports_d3d11_video_processor: false,
            supports_dxgi_flip_model: false,
            supports_tearing: false,
            supports_zero_copy_nv12: false,
            max_texture_dimension: SOFTWARE_MAX_DIM,
        }
    }
}

impl VideoRenderer for SoftwareFallbackRenderer {
    fn kind(&self) -> RendererKind {
        RendererKind::SoftwareFallback
    }

    fn capabilities(&self) -> &RendererCapabilities {
        &self.caps
    }

    fn source_size(&self) -> (u32, u32) {
        (self.dims.y_width, self.dims.y_height)
    }

    fn resize_source(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        validate_software_size(width, height)?;
        if width == self.dims.y_width && height == self.dims.y_height {
            return Ok(());
        }
        let dims = plane_dimensions(width, height);
        self.y
            .resize(dims.y_width as usize * dims.y_height as usize, 0);
        self.u
            .resize(dims.uv_width as usize * dims.uv_height as usize, 128);
        self.v
            .resize(dims.uv_width as usize * dims.uv_height as usize, 128);
        self.dims = dims;
        self.has_upload = false;
        self.telemetry.set_source_size(width, height);
        self.telemetry.record_rebuild();
        Ok(())
    }

    fn upload_yuv420p(&mut self, frame: Yuv420pPlanes<'_>) -> Result<(), RenderError> {
        let start = Instant::now();
        let dims = self.dims;
        validate_plane(frame.y, dims.y_width, dims.y_height, frame.y_stride, "luma")?;
        validate_plane(frame.u, dims.uv_width, dims.uv_height, frame.u_stride, "U")?;
        validate_plane(frame.v, dims.uv_width, dims.uv_height, frame.v_stride, "V")?;

        copy_plane(
            frame.y,
            frame.y_stride,
            dims.y_width,
            dims.y_height,
            &mut self.y,
        );
        copy_plane(
            frame.u,
            frame.u_stride,
            dims.uv_width,
            dims.uv_height,
            &mut self.u,
        );
        copy_plane(
            frame.v,
            frame.v_stride,
            dims.uv_width,
            dims.uv_height,
            &mut self.v,
        );
        self.has_upload = true;
        self.frame_index = self.frame_index.wrapping_add(1);
        self.telemetry.record_upload(start.elapsed());
        Ok(())
    }

    fn set_quality(&mut self, quality: QualityConfig) -> Result<(), RenderError> {
        self.quality = quality;
        self.telemetry.apply_quality(quality);
        Ok(())
    }

    fn quality(&self) -> QualityConfig {
        self.quality
    }

    fn render_wgpu(
        &mut self,
        _encoder: &mut wgpu::CommandEncoder,
        _target: &wgpu::TextureView,
        _target_width: u32,
        _target_height: u32,
    ) -> Result<(), RenderError> {
        Err(RenderError::UnsupportedBackend(
            "SoftwareFallback does not render into a wgpu::TextureView; use render_rgba".into(),
        ))
    }

    fn render_rgba(
        &mut self,
        target_width: u32,
        target_height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        validate_software_size(target_width, target_height)?;
        self.telemetry.set_target_size(target_width, target_height);

        let render_start = Instant::now();
        let total_pixels = target_width as usize * target_height as usize;
        let mut out = vec![0u8; total_pixels * 4];
        if !self.has_upload {
            for px in out.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            self.telemetry.record_render(render_start.elapsed());
            self.telemetry.record_present(std::time::Duration::ZERO);
            return Ok(out);
        }

        let quality = self.quality;
        let deband = quality.deband.clamped();
        let tw = target_width as f32;
        let th = target_height as f32;

        for ty in 0..target_height {
            let v = (ty as f32 + 0.5) / th;
            for tx in 0..target_width {
                let u = (tx as f32 + 0.5) / tw;
                let y = sample_plane_cpu(
                    &self.y,
                    self.dims.y_width,
                    self.dims.y_height,
                    u,
                    v,
                    quality.scaler,
                );
                let cb = sample_plane_cpu(
                    &self.u,
                    self.dims.uv_width,
                    self.dims.uv_height,
                    u,
                    v,
                    quality.scaler,
                );
                let cr = sample_plane_cpu(
                    &self.v,
                    self.dims.uv_width,
                    self.dims.uv_height,
                    u,
                    v,
                    quality.scaler,
                );
                let mut rgb = yuv_to_rgb(y, cb, cr, quality.color_matrix, quality.color_range);

                if deband.enabled {
                    rgb = apply_deband_cpu(
                        rgb,
                        &self.y,
                        &self.u,
                        &self.v,
                        self.dims,
                        u,
                        v,
                        deband.radius,
                        deband.threshold,
                        quality,
                    );
                }

                rgb = quality.video_eq.apply_rgb(rgb, quality.color_matrix);

                let dither = match quality.dither {
                    DitherMode::None => 0.0,
                    DitherMode::OrderedBayer4x4 => bayer_4x4(tx, ty) / 255.0,
                    DitherMode::Triangular => triangular_noise(tx, ty, self.frame_index) / 255.0,
                };
                let idx = (ty as usize * target_width as usize + tx as usize) * 4;
                out[idx] = ((rgb[0] + dither).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[idx + 1] = ((rgb[1] + dither).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[idx + 2] = ((rgb[2] + dither).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[idx + 3] = 255;
            }
        }

        self.telemetry.record_render(render_start.elapsed());
        self.telemetry.record_present(std::time::Duration::ZERO);
        Ok(out)
    }

    fn record_dropped_frame(&mut self) {
        self.telemetry.record_dropped();
    }

    fn record_delayed_frame(&mut self) {
        self.telemetry.record_delayed();
    }

    fn telemetry(&self) -> RenderTelemetry {
        self.telemetry.snapshot()
    }

    fn carry_telemetry_from(&mut self, prev: RenderTelemetry) {
        self.telemetry.carry_counters_from(prev);
    }
}

fn validate_software_size(width: u32, height: u32) -> Result<(), RenderError> {
    validate_dimensions(width, height)?;
    if width > SOFTWARE_MAX_DIM
        || height > SOFTWARE_MAX_DIM
        || u64::from(width) * u64::from(height) > u64::from(MAX_PIXELS)
    {
        return Err(RenderError::InvalidPlane(
            "dimensions exceed software renderer cap".into(),
        ));
    }
    Ok(())
}

fn copy_plane(src: &[u8], stride: usize, width: u32, height: u32, dst: &mut [u8]) {
    let w = width as usize;
    let h = height as usize;
    for row in 0..h {
        let s = row * stride;
        let d = row * w;
        dst[d..d + w].copy_from_slice(&src[s..s + w]);
    }
}

fn sample_plane_cpu(
    plane: &[u8],
    width: u32,
    height: u32,
    u: f32,
    v: f32,
    scaler: ScalerKind,
) -> f32 {
    let w = width as i32;
    let h = height as i32;
    let px = u * w as f32 - 0.5;
    let py = v * h as f32 - 0.5;
    let bx = px.floor() as i32;
    let by = py.floor() as i32;
    let fx = px - bx as f32;
    let fy = py - by as f32;

    let fetch = |x: i32, y: i32| -> f32 {
        let cx = x.clamp(0, w - 1) as usize;
        let cy = y.clamp(0, h - 1) as usize;
        f32::from(plane[cy * width as usize + cx]) / 255.0
    };

    match scaler {
        ScalerKind::Bilinear => {
            let s00 = fetch(bx, by);
            let s10 = fetch(bx + 1, by);
            let s01 = fetch(bx, by + 1);
            let s11 = fetch(bx + 1, by + 1);
            let top = s00 + (s10 - s00) * fx;
            let bot = s01 + (s11 - s01) * fx;
            (top + (bot - top) * fy).clamp(0.0, 1.0)
        }
        ScalerKind::BicubicCatmullRom => {
            let mut sum = 0.0f32;
            let mut wsum = 0.0f32;
            for dy in -1..=2 {
                let wy = catmull_rom_weight(fy - dy as f32);
                for dx in -1..=2 {
                    let wt = catmull_rom_weight(fx - dx as f32) * wy;
                    sum += fetch(bx + dx, by + dy) * wt;
                    wsum += wt;
                }
            }
            (sum / wsum.max(1e-6)).clamp(0.0, 1.0)
        }
        ScalerKind::Lanczos3 | ScalerKind::Spline36 => {
            let kernel = if scaler == ScalerKind::Lanczos3 {
                lanczos3_weight
            } else {
                spline36_weight
            };
            let mut sum = 0.0f32;
            let mut wsum = 0.0f32;
            for dy in -2..=3 {
                let wy = kernel(fy - dy as f32);
                for dx in -2..=3 {
                    let wt = kernel(fx - dx as f32) * wy;
                    sum += fetch(bx + dx, by + dy) * wt;
                    wsum += wt;
                }
            }
            (sum / wsum.max(1e-6)).clamp(0.0, 1.0)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_deband_cpu(
    rgb: [f32; 3],
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    dims: PlaneDimensions,
    u: f32,
    v: f32,
    radius: f32,
    threshold: f32,
    quality: QualityConfig,
) -> [f32; 3] {
    let dx = radius / dims.y_width.max(1) as f32;
    let dy = radius / dims.y_height.max(1) as f32;
    let offsets = [(dx, dy), (-dx, -dy), (-dx, dy), (dx, -dy)];
    let mut avg = [0.0f32; 3];
    for (ox, oy) in offsets {
        let su = (u + ox).clamp(0.0, 1.0);
        let sv = (v + oy).clamp(0.0, 1.0);
        let y = sample_plane_cpu(
            y_plane,
            dims.y_width,
            dims.y_height,
            su,
            sv,
            ScalerKind::Bilinear,
        );
        let cb = sample_plane_cpu(
            u_plane,
            dims.uv_width,
            dims.uv_height,
            su,
            sv,
            ScalerKind::Bilinear,
        );
        let cr = sample_plane_cpu(
            v_plane,
            dims.uv_width,
            dims.uv_height,
            su,
            sv,
            ScalerKind::Bilinear,
        );
        let s = yuv_to_rgb(y, cb, cr, quality.color_matrix, quality.color_range);
        for c in 0..3 {
            avg[c] += 0.25 * s[c];
        }
    }
    let max_diff = (rgb[0] - avg[0])
        .abs()
        .max((rgb[1] - avg[1]).abs())
        .max((rgb[2] - avg[2]).abs());
    if max_diff < threshold {
        let strength = (1.0 - max_diff / threshold.max(1e-5)) * 0.75;
        [
            rgb[0] + (avg[0] - rgb[0]) * strength,
            rgb[1] + (avg[1] - rgb[1]) * strength,
            rgb[2] + (avg[2] - rgb[2]) * strength,
        ]
    } else {
        rgb
    }
}

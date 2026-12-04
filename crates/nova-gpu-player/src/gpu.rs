//! Surface-backed presenter built on `nova-render`'s persistent
//! [`GpuVideoSurface`].
//!
//! The surface owns the R8 luma and Rg8 chroma textures and is rebuilt only
//! when the source resolution changes. Uploading writes the decoder planes
//! through `Queue::write_texture`; rendering draws the surface's own WGSL pass
//! into the acquired swapchain view. The player never converts, scales or
//! reads back pixels on the CPU.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nova_playback::VideoFrame;
use nova_render::video_surface::PoolStats;
use nova_render::{GpuVideoSurface, Yuv420pPlanes};
use winit::dpi::PhysicalSize;
use winit::window::Window;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuError(pub String);

impl std::fmt::Display for GpuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GpuError {}

impl From<wgpu::CreateSurfaceError> for GpuError {
    fn from(value: wgpu::CreateSurfaceError) -> Self {
        Self(value.to_string())
    }
}

impl From<wgpu::RequestAdapterError> for GpuError {
    fn from(value: wgpu::RequestAdapterError) -> Self {
        Self(value.to_string())
    }
}

impl From<wgpu::RequestDeviceError> for GpuError {
    fn from(value: wgpu::RequestDeviceError) -> Self {
        Self(value.to_string())
    }
}

impl From<nova_render::gpu::RenderError> for GpuError {
    fn from(value: nova_render::gpu::RenderError) -> Self {
        Self(value.to_string())
    }
}

#[derive(Clone, Debug)]
pub struct RendererInfo {
    pub adapter: String,
    pub backend: String,
    pub driver: String,
    pub format: wgpu::TextureFormat,
    pub present_mode: wgpu::PresentMode,
    pub surface_size: PhysicalSize<u32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FrameTiming {
    pub acquire: Duration,
    pub present: Duration,
    pub presented: bool,
}

/// Aspect-preserving destination rectangle in physical target pixels. The
/// render pass clears the whole target black and draws the video only inside
/// this viewport, so a non-matching window letterboxes or pillarboxes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Viewport {
    pub fn is_zero(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    pub fn fills(&self, width: u32, height: u32, tolerance: f32) -> bool {
        self.x.abs() <= tolerance
            && self.y.abs() <= tolerance
            && (self.width - width as f32).abs() <= tolerance
            && (self.height - height as f32).abs() <= tolerance
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoGeometry {
    pub target: (u32, u32),
    pub video: (u32, u32),
    pub viewport: Viewport,
    pub full: bool,
}

/// Fit `video` inside `target` without stretching. The returned rectangle is
/// centred; the whole target is cleared black around it by the caller.
fn fit_viewport(
    target_width: u32,
    target_height: u32,
    video_width: u32,
    video_height: u32,
) -> Viewport {
    if target_width == 0 || target_height == 0 {
        return Viewport::default();
    }
    if video_width == 0 || video_height == 0 {
        return Viewport {
            x: 0.0,
            y: 0.0,
            width: target_width as f32,
            height: target_height as f32,
        };
    }
    let target_aspect = f64::from(target_width) / f64::from(target_height);
    let video_aspect = f64::from(video_width) / f64::from(video_height);
    if video_aspect >= target_aspect {
        // Full width; bars above and below.
        let height = (f64::from(target_width) / video_aspect).clamp(1.0, f64::from(target_height));
        Viewport {
            x: 0.0,
            y: ((f64::from(target_height) - height) / 2.0) as f32,
            width: target_width as f32,
            height: height as f32,
        }
    } else {
        // Full height; bars left and right.
        let width = (f64::from(target_height) * video_aspect).clamp(1.0, f64::from(target_width));
        Viewport {
            x: ((f64::from(target_width) - width) / 2.0) as f32,
            y: 0.0,
            width: width as f32,
            height: target_height as f32,
        }
    }
}

/// Surface-backed presenter. It owns the swapchain and the persistent video
/// surface; a frame upload only writes the surface's plane textures.
pub struct SurfaceRenderer {
    instance: wgpu::Instance,
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    video: GpuVideoSurface,
    info: RendererInfo,
    needs_reconfigure: bool,
    device_lost: Arc<AtomicBool>,
}

impl SurfaceRenderer {
    pub fn new(window: Arc<Window>) -> Result<Self, GpuError> {
        let size = window.inner_size();
        let instance = wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(window.clone())),
        );
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))?;
        let adapter_info = adapter.get_info();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("nova-gpu-player"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            }))?;
        let device_lost = Arc::new(AtomicBool::new(false));
        let flag = device_lost.clone();
        device.set_device_lost_callback(move |_reason, message| {
            eprintln!("nova-gpu-player: device lost: {message}");
            flag.store(true, Ordering::SeqCst);
        });

        let capabilities = surface.get_capabilities(&adapter);
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| *format == wgpu::TextureFormat::Bgra8Unorm)
            .or_else(|| {
                capabilities
                    .formats
                    .iter()
                    .copied()
                    .find(|format| *format == wgpu::TextureFormat::Rgba8Unorm)
            })
            .ok_or_else(|| GpuError("surface reports no 8-bit unorm format".into()))?;
        if !capabilities
            .present_modes
            .contains(&wgpu::PresentMode::Fifo)
        {
            return Err(GpuError("surface does not support Fifo".into()));
        }
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode: capabilities
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        // Placeholder 2x2 black frame until the first decoded frame arrives;
        // the first real frame resizes the persistent surface once.
        let mut video = GpuVideoSurface::new(&device, &queue, 2, 2, format)?;
        video.upload(Yuv420pPlanes {
            y: &[16, 16, 16, 16],
            u: &[128],
            v: &[128],
            y_stride: 2,
            u_stride: 1,
            v_stride: 1,
        })?;

        let info = RendererInfo {
            adapter: adapter_info.name,
            backend: format!("{:?}", adapter_info.backend),
            driver: format!("{} {}", adapter_info.driver, adapter_info.driver_info)
                .trim()
                .to_owned(),
            format,
            present_mode: wgpu::PresentMode::Fifo,
            surface_size: PhysicalSize::new(config.width, config.height),
        };
        Ok(Self {
            instance,
            window,
            surface,
            device,
            queue,
            config,
            video,
            info,
            needs_reconfigure: false,
            device_lost,
        })
    }

    pub fn info(&self) -> &RendererInfo {
        &self.info
    }

    /// Persistent video-surface counters: rebuilds only on source dimension
    /// change, and one upload per accepted frame.
    pub fn video_stats(&self) -> PoolStats {
        self.video.stats()
    }

    /// Current aspect-fit geometry for the surface and decoded source.
    pub fn video_geometry(&self) -> VideoGeometry {
        let target = (self.config.width, self.config.height);
        let video = (self.video.width(), self.video.height());
        let viewport = fit_viewport(target.0, target.1, video.0, video.1);
        VideoGeometry {
            target,
            video,
            viewport,
            full: viewport.fills(target.0, target.1, 0.5),
        }
    }

    pub fn is_device_lost(&self) -> bool {
        self.device_lost.load(Ordering::SeqCst)
    }

    /// Reconfigure the swapchain only. The video surface is resized when the
    /// decoded source resolution changes, not when the window changes.
    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
        self.info.surface_size = size;
        self.needs_reconfigure = false;
    }

    pub fn upload_frame(&mut self, frame: &VideoFrame) -> Result<(), GpuError> {
        let width =
            u32::try_from(frame.width).map_err(|_| GpuError("frame width overflows u32".into()))?;
        let height = u32::try_from(frame.height)
            .map_err(|_| GpuError("frame height overflows u32".into()))?;
        if self.video.width() != width || self.video.height() != height {
            self.video.resize(width, height)?;
        }
        self.video.upload(Yuv420pPlanes {
            y: &frame.y,
            u: &frame.u,
            v: &frame.v,
            y_stride: frame.stride,
            u_stride: frame.width / 2,
            v_stride: frame.width / 2,
        })?;
        Ok(())
    }

    pub fn render(&mut self) -> Result<FrameTiming, GpuError> {
        if self.is_device_lost() {
            return Err(GpuError("device lost".into()));
        }
        if self.needs_reconfigure {
            self.surface.configure(&self.device, &self.config);
            self.needs_reconfigure = false;
        }

        let acquire_start = Instant::now();
        let acquired = self.surface.get_current_texture();
        let acquire = acquire_start.elapsed();
        let surface_texture = match acquired {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
                self.needs_reconfigure = true;
                texture
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(FrameTiming {
                    acquire,
                    present: Duration::ZERO,
                    presented: false,
                });
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(FrameTiming {
                    acquire,
                    present: Duration::ZERO,
                    presented: false,
                });
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                self.surface = self.instance.create_surface(self.window.clone())?;
                self.surface.configure(&self.device, &self.config);
                return Ok(FrameTiming {
                    acquire,
                    present: Duration::ZERO,
                    presented: false,
                });
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(GpuError("surface acquisition failed validation".into()));
            }
        };

        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        let geometry = self.video_geometry();
        if geometry.full || geometry.viewport.is_zero() {
            self.video.render(&mut encoder, &view);
        } else {
            // The surface's own pipeline/bind group, drawn into the fitted
            // viewport. The pass clears the whole target black first, so the
            // bars never contain stale pixels.
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("video-letterbox"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(self.video.pipeline());
            pass.set_bind_group(0, self.video.bind_group(), &[]);
            pass.set_viewport(
                geometry.viewport.x,
                geometry.viewport.y,
                geometry.viewport.width,
                geometry.viewport.height,
                0.0,
                1.0,
            );
            pass.draw(0..3, 0..1);
        }
        drop(view);

        let present_start = Instant::now();
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(surface_texture);
        let present = present_start.elapsed();
        Ok(FrameTiming {
            acquire,
            present,
            presented: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f32, expected: f32) -> bool {
        (actual - expected).abs() < 1e-4
    }

    #[test]
    fn aspect_fit_letterboxes_16_9_in_4_3() {
        let viewport = fit_viewport(1024, 768, 1920, 1080);
        assert!(close(viewport.x, 0.0));
        assert!(close(viewport.y, 96.0));
        assert!(close(viewport.width, 1024.0));
        assert!(close(viewport.height, 576.0));
        assert!(!viewport.fills(1024, 768, 0.5));
    }

    #[test]
    fn aspect_fit_pillarboxes_4_3_in_16_9() {
        let viewport = fit_viewport(1920, 1080, 1024, 768);
        assert!(close(viewport.x, 240.0));
        assert!(close(viewport.y, 0.0));
        assert!(close(viewport.width, 1440.0));
        assert!(close(viewport.height, 1080.0));
        assert!(!viewport.fills(1920, 1080, 0.5));
    }

    #[test]
    fn aspect_fit_same_aspect_uses_the_full_window() {
        let viewport = fit_viewport(1280, 720, 1920, 1080);
        assert!(viewport.fills(1280, 720, 0.5));
        let exact = fit_viewport(1920, 1080, 1920, 1080);
        assert!(exact.fills(1920, 1080, 0.5));

        let square = fit_viewport(1000, 1000, 1920, 1080);
        assert!(close(square.x, 0.0));
        assert!(close(square.y, 218.75));
        assert!(close(square.width, 1000.0));
        assert!(close(square.height, 562.5));
        assert!(!square.fills(1000, 1000, 0.5));
    }

    #[test]
    fn aspect_fit_handles_zero_and_odd_dimensions() {
        assert!(fit_viewport(0, 0, 1920, 1080).is_zero());
        assert!(fit_viewport(1920, 0, 1920, 1080).is_zero());

        // Zero video dimensions fall back to the full target rather than NaN.
        let zero_video = fit_viewport(100, 100, 0, 1080);
        assert!(zero_video.fills(100, 100, 0.5));

        // 5x3 in 100x100: full width, 60 px high, 20 px bars.
        let odd = fit_viewport(100, 100, 5, 3);
        assert!(close(odd.x, 0.0));
        assert!(close(odd.y, 20.0));
        assert!(close(odd.width, 100.0));
        assert!(close(odd.height, 60.0));

        // An odd target keeps a finite rect inside the target.
        let odd_target = fit_viewport(7, 5, 1920, 1080);
        assert!(odd_target.x >= 0.0 && odd_target.y >= 0.0);
        assert!(odd_target.x + odd_target.width <= 7.0 + 1e-4);
        assert!(odd_target.y + odd_target.height <= 5.0 + 1e-4);
    }
}

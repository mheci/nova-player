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
        self.video.render(&mut encoder, &view);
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

#![forbid(unsafe_code)]
//! One-shot, 10 s windowed probe: real 1080p YUV420p frames -> wgpu planes ->
//! WGSL conversion -> swapchain. Nothing here feeds the app's default path.
//!
//! GPUI cannot host this surface (see README.md); this is the winit+wgpu shell
//! that a GPU video surface would need.

use std::io::{Read, Result as IoResult};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ffmpeg_sidecar::child::FfmpegChild;
use ffmpeg_sidecar::command::FfmpegCommand;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize, Position};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1080;
/// DP-2: x=2560 y=217, 1920x1080, 180 Hz. Windowed only; no display changes.
const POSITION: (i32, i32) = (2560, 217);
const SECONDS: f64 = 10.0;
/// h264_1080p_3s.mp4 is 24 fps; present at the source cadence, not as fast as
/// ffmpeg can drain the pipe.
const SOURCE_FPS: f64 = 24.0;
const Y_SIZE: usize = (WIDTH * HEIGHT) as usize;
const UV_SIZE: usize = ((WIDTH / 2) * (HEIGHT / 2)) as usize;
const FRAME_SIZE: usize = Y_SIZE + 2 * UV_SIZE;
const DEFAULT_SOURCE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../nova-e2e/tests/data/h264_1080p_3s.mp4"
);

struct Args {
    source: PathBuf,
    seconds: f64,
}

impl Args {
    fn parse() -> Self {
        let mut args = std::env::args().skip(1);
        Self {
            source: args
                .next()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_SOURCE)),
            seconds: args
                .next()
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(SECONDS),
        }
    }
}

struct Decoder {
    child: FfmpegChild,
    stdout: std::process::ChildStdout,
    frame: Vec<u8>,
}

impl Decoder {
    fn new(source: &PathBuf) -> IoResult<Self> {
        let mut command = FfmpegCommand::new();
        command.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostats",
            "-stream_loop",
            "-1",
            "-i",
        ]);
        command.arg(source);
        command.args([
            "-an",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
        ]);
        command.pipe_stdout();
        let mut child = command.spawn()?;
        let stdout = child.take_stdout().expect("stdout was piped");
        Ok(Self {
            child,
            stdout,
            frame: vec![0; FRAME_SIZE],
        })
    }

    /// Raw Y, then U, then V. No BGRA buffer is ever allocated.
    fn read_frame(&mut self) -> IoResult<()> {
        self.stdout.read_exact(&mut self.frame)
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy, Default)]
struct FrameTiming {
    acquire: Duration,
    present: Duration,
}

struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    planes: [wgpu::Texture; 3],
    reconfigure: bool,
    info: Info,
}

#[derive(Clone, Copy)]
struct Info {
    format: wgpu::TextureFormat,
    present_mode: wgpu::PresentMode,
    width: u32,
    height: u32,
}

impl Renderer {
    fn new(window: Arc<Window>) -> Result<Self, String> {
        let instance = wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(window.clone())),
        );
        let surface = instance
            .create_surface(window)
            .map_err(|error| format!("create_surface: {error}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .map_err(|error| format!("request_adapter: {error}"))?;
        let adapter_info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("gpui-surface-probe"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        }))
        .map_err(|error| format!("request_device: {error}"))?;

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
            .or_else(|| capabilities.formats.first().copied())
            .ok_or_else(|| "surface has no supported format".to_owned())?;
        let present_mode = wgpu::PresentMode::Fifo;
        if !capabilities.present_modes.contains(&present_mode) {
            return Err(format!("surface does not support {present_mode:?}"));
        }
        let size = PhysicalSize::new(WIDTH, HEIGHT);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width,
            height: size.height,
            present_mode,
            desired_maximum_frame_latency: 1,
            alpha_mode: capabilities
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let planes = [
            plane_texture(&device, "y", WIDTH, HEIGHT),
            plane_texture(&device, "u", WIDTH / 2, HEIGHT / 2),
            plane_texture(&device, "v", WIDTH / 2, HEIGHT / 2),
        ];
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv-planes"),
            entries: &[
                plane_entry(0),
                plane_entry(1),
                plane_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("yuv-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let views: Vec<_> = planes
            .iter()
            .map(|texture| texture.create_view(&Default::default()))
            .collect();
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv-planes"),
            layout: &layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&views[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&views[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&views[2]),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv-wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../yuv.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        println!(
            "adapter: {} | backend {:?} | driver {} {}",
            adapter_info.name, adapter_info.backend, adapter_info.driver, adapter_info.driver_info
        );
        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            bind_group,
            planes,
            reconfigure: false,
            info: Info {
                format,
                present_mode,
                width: size.width,
                height: size.height,
            },
        })
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
        self.info.width = size.width;
        self.info.height = size.height;
    }

    /// The only per-frame CPU work: copy raw Y/U/V bytes into GPU textures.
    fn upload(&self, frame: &[u8]) {
        debug_assert_eq!(frame.len(), FRAME_SIZE);
        write_plane(
            &self.queue,
            &self.planes[0],
            &frame[..Y_SIZE],
            WIDTH,
            HEIGHT,
        );
        write_plane(
            &self.queue,
            &self.planes[1],
            &frame[Y_SIZE..Y_SIZE + UV_SIZE],
            WIDTH / 2,
            HEIGHT / 2,
        );
        write_plane(
            &self.queue,
            &self.planes[2],
            &frame[Y_SIZE + UV_SIZE..],
            WIDTH / 2,
            HEIGHT / 2,
        );
    }

    fn render(&mut self) -> Result<Option<FrameTiming>, String> {
        if self.reconfigure {
            self.surface.configure(&self.device, &self.config);
            self.reconfigure = false;
        }
        let started = Instant::now();
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
                self.reconfigure = true;
                texture
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(None)
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(None);
            }
            other => return Err(format!("surface acquisition failed: {other:?}")),
        };
        let acquire = started.elapsed();
        let view = texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("yuv-frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("yuv-frame"),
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
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        let present_started = Instant::now();
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(texture);
        Ok(Some(FrameTiming {
            acquire,
            present: present_started.elapsed(),
        }))
    }
}

fn plane_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn plane_texture(device: &wgpu::Device, label: &str, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn write_plane(queue: &wgpu::Queue, texture: &wgpu::Texture, data: &[u8], width: u32, height: u32) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

#[derive(Default)]
struct Stats {
    started: Option<Instant>,
    presented: usize,
    decoded: usize,
    present_times_ms: Vec<f64>,
    decode_ms: Vec<f64>,
    upload_ms: Vec<f64>,
    acquire_ms: Vec<f64>,
    present_ms: Vec<f64>,
}

impl Stats {
    fn record(&mut self, decode: Duration, upload: Duration, timing: FrameTiming, now: Instant) {
        let start = *self.started.get_or_insert(now);
        self.decoded += 1;
        self.decode_ms.push(decode.as_secs_f64() * 1000.0);
        self.upload_ms.push(upload.as_secs_f64() * 1000.0);
        self.acquire_ms.push(timing.acquire.as_secs_f64() * 1000.0);
        self.present_ms.push(timing.present.as_secs_f64() * 1000.0);
        // Times are absolute; pairwise_deltas turns them into intervals.
        self.present_times_ms
            .push(now.duration_since(start).as_secs_f64() * 1000.0);
        self.presented += 1;
    }

    fn print(&self, info: Info) {
        let elapsed = self.present_times_ms.last().copied().unwrap_or_default();
        let intervals = pairwise_deltas(&self.present_times_ms);
        let fps = if elapsed > 0.0 {
            self.presented as f64 / (elapsed / 1000.0)
        } else {
            0.0
        };
        println!();
        println!("--- gpui-surface spike summary ---");
        println!(
            "surface: {}x{} {:?}, present {:?}",
            info.width, info.height, info.format, info.present_mode
        );
        println!("elapsed: {:.3} s", elapsed / 1000.0);
        println!(
            "decoded frames: {} | presented frames: {} | {:.2} present/s",
            self.decoded, self.presented, fps
        );
        println!("present interval ms: {}", summary(&intervals));
        println!("ffmpeg read ms/frame: {}", summary(&self.decode_ms));
        println!("YUV upload ms/frame: {}", summary(&self.upload_ms));
        println!("surface acquire ms: {}", summary(&self.acquire_ms));
        println!("submit+present ms: {}", summary(&self.present_ms));
        println!("cpu yuv->bgra frames: 0 | conversion: WGSL textureSample(y,u,v)");
    }
}

fn pairwise_deltas(times: &[f64]) -> Vec<f64> {
    times.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

fn summary(values: &[f64]) -> String {
    if values.is_empty() {
        return "n/a".to_owned();
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    format!(
        "n={} mean={:.3} p50={:.3} p95={:.3} min={:.3} max={:.3}",
        values.len(),
        mean,
        sorted[sorted.len() / 2],
        sorted[(sorted.len() * 95 / 100).min(sorted.len() - 1)],
        sorted[0],
        sorted[sorted.len() - 1],
    )
}

struct Probe {
    args: Args,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    decoder: Option<Decoder>,
    stats: Stats,
}

impl Probe {
    fn new(args: Args) -> Self {
        Self {
            args,
            window: None,
            renderer: None,
            decoder: None,
            stats: Stats::default(),
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let Some(decoder) = self.decoder.as_mut() else {
            return;
        };
        let decode_started = Instant::now();
        if let Err(error) = decoder.read_frame() {
            eprintln!("decode failed (source must be 1920x1080 yuv420p): {error}");
            event_loop.exit();
            return;
        }
        let decode = decode_started.elapsed();

        let upload_started = Instant::now();
        renderer.upload(&decoder.frame);
        let upload = upload_started.elapsed();

        match renderer.render() {
            Ok(Some(timing)) => {
                let now = Instant::now();
                self.stats.record(decode, upload, timing, now);
                if let Some(start) = self.stats.started {
                    if now.duration_since(start) >= Duration::from_secs_f64(self.args.seconds) {
                        if let Some(info) = self.renderer.as_ref().map(|renderer| renderer.info) {
                            self.stats.print(info);
                        }
                        if let Some(decoder) = self.decoder.as_mut() {
                            decoder.stop();
                        }
                        event_loop.exit();
                        return;
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("render failed: {error}");
                event_loop.exit();
                return;
            }
        }
        // One-shot probe: sleep to the source frame deadline directly.
        // `request_redraw` wakes WaitUntil immediately, so pacing is explicit.
        let base = self.stats.started.unwrap_or_else(Instant::now);
        let due = base + Duration::from_secs_f64(self.stats.presented as f64 / SOURCE_FPS);
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        event_loop.set_control_flow(ControlFlow::Wait);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }
}

impl ApplicationHandler for Probe {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title("Nova GPU surface spike (winit+wgpu)")
            .with_inner_size(PhysicalSize::new(WIDTH, HEIGHT))
            .with_position(Position::Physical(PhysicalPosition::new(
                POSITION.0, POSITION.1,
            )));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .expect("create window at DP-2 position"),
        );
        match Renderer::new(window.clone()) {
            Ok(renderer) => self.renderer = Some(renderer),
            Err(error) => {
                eprintln!("renderer init failed: {error}");
                event_loop.exit();
                return;
            }
        }
        match Decoder::new(&self.args.source) {
            Ok(decoder) => self.decoder = Some(decoder),
            Err(error) => {
                eprintln!("ffmpeg init failed: {error}");
                event_loop.exit();
                return;
            }
        }
        self.window = Some(window);
        event_loop.set_control_flow(ControlFlow::Wait);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size);
                }
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            _ => {}
        }
    }
}

fn main() {
    let args = Args::parse();
    println!(
        "source: {} | target: {}x{} yuv420p @ ({},{}) | duration: {} s | conversion: GPU/WGSL",
        args.source.display(),
        WIDTH,
        HEIGHT,
        POSITION.0,
        POSITION.1,
        args.seconds
    );
    let event_loop = EventLoop::new().expect("event loop");
    let mut probe = Probe::new(args);
    event_loop.run_app(&mut probe).expect("run app");
}

#![forbid(unsafe_code)]
//! Headless HDR/10-bit GPU renderer.
//!
//! Uploads 10-bit P010 or yuv420p10le YCbCr planes as integer textures and
//! renders BT.2020 PQ/HLG (or SDR BT.709/BT.2020) to a tone-mapped, sRGB
//! encoded `Rgba8Unorm` texture. Color conversion and tone mapping run in
//! WGSL; the Rust side only validates strides and schedules the uploads.
//!
//! There is no window, surface or display handle. After [`HdrRenderer::render`]
//! returns, the caller owns a texture it can bind or blit; the player path never
//! reads pixels back to the CPU. Row 0 of every input plane and of the output
//! texture is the top row.
//!
//! Colorimetry (checked 2026-12-03):
//! - PQ constants: SMPTE ST 2084:2014 / ITU-R BT.2100.
//! - HLG OETF inverse, OOTF and BT.2020 luminance weights: ITU-R BT.2100.
//! - BT.2020 -> BT.709 primaries matrix: ITU-R BT.2407-0 section 2.2.
//! - P010 packing: 10 bits in the high bits, low 6 zero (Microsoft P010 /
//!   FFmpeg `AV_PIX_FMT_P010LE`); yuv420p10le uses the low 10 bits.

use std::cell::RefCell;

/// Cap input at 16 M luma samples so bad callers cannot drive an unbounded
/// texture or target allocation. 4K (8.3 M) fits; 8K does not.
const MAX_PIXELS: u32 = 16 * 1024 * 1024;

/// Errors from device creation or frame validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HdrError {
    /// No GPU adapter was available for a headless device.
    NoAdapter,
    /// Dimensions, strides or plane lengths are invalid.
    InvalidFrame(String),
    /// A wgpu call failed in a way without a dedicated variant.
    Gpu(String),
}

impl std::fmt::Display for HdrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAdapter => write!(f, "no GPU adapter is available"),
            Self::InvalidFrame(message) => write!(f, "invalid HDR frame: {message}"),
            Self::Gpu(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for HdrError {}

impl From<wgpu::RequestDeviceError> for HdrError {
    fn from(value: wgpu::RequestDeviceError) -> Self {
        Self::Gpu(value.to_string())
    }
}

/// Transfer function carried by the YCbCr samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Transfer {
    /// SDR, BT.709 OETF (also used by BT.2020 SDR).
    #[default]
    Sdr,
    /// SMPTE ST 2084 / BT.2100 PQ.
    Pq,
    /// BT.2100 HLG at the 1000 cd/m2 nominal peak.
    Hlg,
}

/// YCbCr matrix / source primaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Matrix {
    #[default]
    Bt709,
    Bt2020,
}

/// One plane with a byte stride. Data may be padded; only `width * 2` bytes
/// per row (four bytes per chroma pair for P010 UV) are read.
#[derive(Clone, Copy, Debug)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

impl<'a> Plane<'a> {
    pub const fn new(data: &'a [u8], stride: usize) -> Self {
        Self { data, stride }
    }
}

/// 10-bit 4:2:0 input layouts accepted by [`HdrRenderer`].
#[derive(Clone, Copy, Debug)]
pub enum Planes<'a> {
    /// Planar yuv420p10le: separate Y, U and V planes, 10 bits in the low bits.
    Planar10 {
        y: Plane<'a>,
        u: Plane<'a>,
        v: Plane<'a>,
    },
    /// Semi-planar P010: Y plane plus interleaved UV, 10 bits in the high bits.
    P010 { y: Plane<'a>, uv: Plane<'a> },
}

impl Planes<'_> {
    fn format(self) -> PixelFormat {
        match self {
            Self::Planar10 { .. } => PixelFormat::Planar10,
            Self::P010 { .. } => PixelFormat::P010,
        }
    }
}

/// One 10-bit 4:2:0 frame, top-down, limited range.
#[derive(Clone, Copy, Debug)]
pub struct HdrFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub transfer: Transfer,
    pub matrix: Matrix,
    pub planes: Planes<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixelFormat {
    Planar10,
    P010,
}

impl PixelFormat {
    fn index(self) -> usize {
        match self {
            Self::Planar10 => 0,
            Self::P010 => 1,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Config {
    transfer: u32,
    matrix: u32,
    pad: [u32; 2],
}

/// A wgpu device/queue pair with both 10-bit input pipelines.
pub struct HdrRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipelines: [wgpu::RenderPipeline; 2],
    layouts: [wgpu::BindGroupLayout; 2],
    uniform: wgpu::Buffer,
    cache: RefCell<Option<CachedFrame>>,
}

struct CachedFrame {
    width: u32,
    height: u32,
    format: PixelFormat,
    planes: Vec<wgpu::Texture>,
    bind_group: wgpu::BindGroup,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
}

impl HdrRenderer {
    /// Create a headless device from the default adapter.
    pub fn new() -> Result<Self, HdrError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .map_err(|_| HdrError::NoAdapter)?;
        Self::new_with_adapter(adapter)
    }

    /// Create a headless device from an adapter the caller already selected.
    pub fn new_with_adapter(adapter: wgpu::Adapter) -> Result<Self, HdrError> {
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("nova-hdr"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            }))?;

        let bounds = [
            (PixelFormat::Planar10, "hdr-planar-layout"),
            (PixelFormat::P010, "hdr-p010-layout"),
        ];
        let layouts = bounds.map(|(format, label)| build_layout(&device, format, label));
        let sources = [
            (
                PixelFormat::Planar10,
                concat!(include_str!("color.wgsl"), include_str!("planar.wgsl")),
                "hdr-planar-pipeline",
            ),
            (
                PixelFormat::P010,
                concat!(include_str!("color.wgsl"), include_str!("p010.wgsl")),
                "hdr-p010-pipeline",
            ),
        ];
        let pipelines = std::array::from_fn(|index| {
            let (_, source, label) = sources[index];
            build_pipeline(&device, &layouts[index], source, label)
        });

        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("hdr-config"),
            size: std::mem::size_of::<Config>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            device,
            queue,
            pipelines,
            layouts,
            uniform,
            cache: RefCell::new(None),
        })
    }

    /// Render one frame into the cached `Rgba8Unorm` target and return it.
    ///
    /// The texture is reused for the next frame of the same size and format,
    /// so present or copy it before calling `render` again. No CPU readback
    /// happens on this path.
    pub fn render(&self, frame: &HdrFrame<'_>) -> Result<wgpu::Texture, HdrError> {
        self.validate(frame)?;
        self.ensure_frame(frame);

        let config = Config {
            transfer: match frame.transfer {
                Transfer::Sdr => 0,
                Transfer::Pq => 1,
                Transfer::Hlg => 2,
            },
            matrix: match frame.matrix {
                Matrix::Bt709 => 0,
                Matrix::Bt2020 => 1,
            },
            pad: [0; 2],
        };
        self.queue
            .write_buffer(&self.uniform, 0, bytemuck::bytes_of(&config));

        let mut cache = self.cache.borrow_mut();
        let cached = cache
            .as_mut()
            .ok_or_else(|| HdrError::Gpu("frame cache missing".into()))?;

        let chroma_width = frame.width.div_ceil(2);
        let chroma_height = frame.height.div_ceil(2);
        match &frame.planes {
            Planes::Planar10 { y, u, v } => {
                upload_plane(&self.queue, &cached.planes[0], y, frame.width, frame.height);
                upload_plane(
                    &self.queue,
                    &cached.planes[1],
                    u,
                    chroma_width,
                    chroma_height,
                );
                upload_plane(
                    &self.queue,
                    &cached.planes[2],
                    v,
                    chroma_width,
                    chroma_height,
                );
            }
            Planes::P010 { y, uv } => {
                upload_plane(&self.queue, &cached.planes[0], y, frame.width, frame.height);
                upload_plane(
                    &self.queue,
                    &cached.planes[1],
                    uv,
                    chroma_width,
                    chroma_height,
                );
            }
        }

        let view = &cached.target_view;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("hdr-frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("hdr-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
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
            pass.set_pipeline(&self.pipelines[cached.format.index()]);
            pass.set_bind_group(0, &cached.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        // No copy_texture_to_buffer or map_async here: the player samples the
        // returned texture directly, and only tests read pixels back.
        self.queue.submit(Some(encoder.finish()));
        Ok(cached.target.clone())
    }

    fn validate(&self, frame: &HdrFrame<'_>) -> Result<(), HdrError> {
        let (width, height) = (frame.width, frame.height);
        if width == 0 || height == 0 {
            return Err(HdrError::InvalidFrame(
                "width and height must be non-zero".into(),
            ));
        }
        let limit = self.device.limits().max_texture_dimension_2d;
        if width > limit
            || height > limit
            || u64::from(width) * u64::from(height) > u64::from(MAX_PIXELS)
        {
            return Err(HdrError::InvalidFrame(
                "dimensions exceed the texture limit or allocation cap".into(),
            ));
        }
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        match frame.planes {
            Planes::Planar10 { y, u, v } => {
                check_plane("Y", y, width, height, 2)?;
                check_plane("U", u, chroma_width, chroma_height, 2)?;
                check_plane("V", v, chroma_width, chroma_height, 2)?;
            }
            Planes::P010 { y, uv } => {
                check_plane("Y", y, width, height, 2)?;
                check_plane("UV", uv, chroma_width, chroma_height, 4)?;
            }
        }
        Ok(())
    }

    fn ensure_frame(&self, frame: &HdrFrame<'_>) {
        let format = frame.planes.format();
        let mut cache = self.cache.borrow_mut();
        if cache.as_ref().is_some_and(|cached| {
            cached.width == frame.width && cached.height == frame.height && cached.format == format
        }) {
            return;
        }

        let (width, height) = (frame.width, frame.height);
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        let (planes, uniform_binding_index) = match format {
            PixelFormat::Planar10 => {
                let planes = vec![
                    plane_texture(
                        &self.device,
                        "hdr-y",
                        wgpu::TextureFormat::R16Uint,
                        width,
                        height,
                    ),
                    plane_texture(
                        &self.device,
                        "hdr-u",
                        wgpu::TextureFormat::R16Uint,
                        chroma_width,
                        chroma_height,
                    ),
                    plane_texture(
                        &self.device,
                        "hdr-v",
                        wgpu::TextureFormat::R16Uint,
                        chroma_width,
                        chroma_height,
                    ),
                ];
                (planes, 3)
            }
            PixelFormat::P010 => {
                let planes = vec![
                    plane_texture(
                        &self.device,
                        "hdr-p010-y",
                        wgpu::TextureFormat::R16Uint,
                        width,
                        height,
                    ),
                    plane_texture(
                        &self.device,
                        "hdr-p010-uv",
                        wgpu::TextureFormat::Rg16Uint,
                        chroma_width,
                        chroma_height,
                    ),
                ];
                (planes, 2)
            }
        };
        let views: Vec<_> = planes
            .iter()
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()))
            .collect();
        let mut entries: Vec<_> = views
            .iter()
            .enumerate()
            .map(|(index, view)| texture_binding(index as u32, view))
            .collect();
        entries.push(uniform_binding(uniform_binding_index, &self.uniform));
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("hdr-bind-group"),
            layout: &self.layouts[format.index()],
            entries: &entries,
        });
        let target = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("hdr-target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        *cache = Some(CachedFrame {
            width,
            height,
            format,
            planes,
            bind_group,
            target,
            target_view,
        });
    }
}

fn build_layout(device: &wgpu::Device, format: PixelFormat, label: &str) -> wgpu::BindGroupLayout {
    let mut entries = vec![
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
    ];
    let uniform_binding = match format {
        PixelFormat::Planar10 => 3,
        PixelFormat::P010 => 2,
    };
    if format == PixelFormat::Planar10 {
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        });
    }
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: uniform_binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    });
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &entries,
    })
}

fn build_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    source: &str,
    label: &str,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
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
                format: wgpu::TextureFormat::Rgba8Unorm,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn plane_texture(
    device: &wgpu::Device,
    label: &'static str,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) -> wgpu::Texture {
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
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn texture_binding<'a>(binding: u32, view: &'a wgpu::TextureView) -> wgpu::BindGroupEntry<'a> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn uniform_binding(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn upload_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    plane: &Plane<'_>,
    width: u32,
    height: u32,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        plane.data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(plane.stride as u32),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

fn check_plane(
    label: &str,
    plane: Plane<'_>,
    width: u32,
    height: u32,
    bytes_per_texel: u32,
) -> Result<(), HdrError> {
    let row_bytes = (width as usize)
        .checked_mul(bytes_per_texel as usize)
        .ok_or_else(|| HdrError::InvalidFrame(format!("{label} row size overflows usize")))?;
    if plane.stride < row_bytes {
        return Err(HdrError::InvalidFrame(format!(
            "{label} stride {} is smaller than the {row_bytes}-byte row",
            plane.stride
        )));
    }
    if !plane.stride.is_multiple_of(bytes_per_texel as usize) {
        return Err(HdrError::InvalidFrame(format!(
            "{label} stride {} is not a multiple of {bytes_per_texel}",
            plane.stride
        )));
    }
    let needed = plane
        .stride
        .checked_mul(height as usize)
        .ok_or_else(|| HdrError::InvalidFrame(format!("{label} plane size overflows usize")))?;
    if plane.data.len() < needed {
        return Err(HdrError::InvalidFrame(format!(
            "{label} plane needs {needed} bytes, got {}",
            plane.data.len()
        )));
    }
    if u32::try_from(plane.stride).is_err() {
        return Err(HdrError::InvalidFrame(format!(
            "{label} stride exceeds u32"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests;

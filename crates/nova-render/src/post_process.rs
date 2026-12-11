//! Composable WGSL post-processing shader chain (`ShaderChain` / `PostProcessPass`)
//! over [`crate::HqVideoSurface`] or any offscreen RGBA texture.
//!
//! Built-in passes:
//! - **Deinterlace Bob / Weave** ([`DeinterlaceMode`]) for interlaced broadcast,
//!   DVD, and Blu-ray streams.
//! - **CAS (Contrast Adaptive Sharpening)** ([`CasConfig`]) inspired by AMD
//!   FidelityFX CAS with halo-free local contrast clamping and exact neutral
//!   bypass at `sharpness == 0.0`.
//! - **Custom User `.wgsl` Hooks** ([`CustomShaderPass`]) with entry-point and
//!   bind-group contract validation plus non-panicking GPU validation via wgpu
//!   error scopes.

use std::fmt;
use std::path::Path;

use bytemuck::{Pod, Zeroable};

use crate::gpu::{validate_dimensions, RenderError};
use crate::hq_surface::HqVideoSurface;
use crate::offscreen::{readback_buffer, MAX_PIXELS};

const COPY_ALIGNMENT: u32 = 256;
/// Cap custom user WGSL hook source size at 512 KiB.
const MAX_CUSTOM_SHADER_BYTES: usize = 512 * 1024;

/// Built-in fullscreen triangle vertex shader prepended automatically when a
/// custom user `.wgsl` hook omits `@vertex fn vs_main`.
const DEFAULT_HOOK_VERTEX_WGSL: &str = r#"
struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    let x = f32((idx & 1u) << 2u) - 1.0;
    let y = f32((idx & 2u) << 1u) - 1.0;
    var out: VertexOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, (1.0 - y) * 0.5);
    return out;
}
"#;

/// Deinterlacing strategy for interlaced broadcast, DVD, and Blu-ray sources.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DeinterlaceMode {
    /// Disabled: progressive pass-through (zero extra GPU pass).
    #[default]
    Off,
    /// Bob top field: preserve even scanlines (`y % 2 == 0`) and vertically
    /// interpolate odd scanlines from adjacent even scanlines.
    BobTopField,
    /// Bob bottom field: preserve odd scanlines (`y % 2 == 1`) and vertically
    /// interpolate even scanlines from adjacent odd scanlines.
    BobBottomField,
    /// Weave both fields intact (explicit progressive weave pass-through).
    Weave,
}

impl DeinterlaceMode {
    /// Uniform discriminator matching `post_deinterlace.wgsl`.
    pub const fn shader_id(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::BobTopField => 1,
            Self::BobBottomField => 2,
            Self::Weave => 3,
        }
    }

    /// True when this mode modifies pixels (Bob modes). `Off` and `Weave` are
    /// pass-through and can be skipped in the shader chain.
    pub const fn is_active(self) -> bool {
        matches!(self, Self::BobTopField | Self::BobBottomField)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::BobTopField => "bob-top-field",
            Self::BobBottomField => "bob-bottom-field",
            Self::Weave => "weave",
        }
    }
}

/// AMD FidelityFX CAS-inspired Contrast Adaptive Sharpening configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CasConfig {
    /// Sharpening strength in `0.0..=1.0`. `0.0` is an exact neutral bypass.
    pub sharpness: f32,
}

impl Default for CasConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

impl CasConfig {
    pub const fn disabled() -> Self {
        Self { sharpness: 0.0 }
    }

    pub const fn new(sharpness: f32) -> Self {
        Self { sharpness }
    }

    /// Clamp sharpness to finite `0.0..=1.0`.
    pub fn clamped(self) -> Self {
        let s = if self.sharpness.is_finite() {
            self.sharpness.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self { sharpness: s }
    }

    /// True when sharpness is effectively zero (exact neutral bypass).
    pub fn is_neutral(self) -> bool {
        self.clamped().sharpness <= 1e-6
    }
}

/// Standard 32-byte uniform provided at `@group(0) @binding(2)` to every custom
/// user `.wgsl` hook pass.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct CustomHookUniform {
    /// Target render resolution `[width, height]` in pixels.
    pub resolution: [f32; 2],
    /// Reciprocal resolution `[1.0 / width, 1.0 / height]`.
    pub texel_size: [f32; 2],
    /// Monotonic frame counter incremented per chain execution.
    pub frame_index: u32,
    /// Optional user-defined timestamp in seconds.
    pub time_secs: f32,
    /// Custom scalar parameter 0 (user-configurable).
    pub param0: f32,
    /// Custom scalar parameter 1 (user-configurable).
    pub param1: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct CasUniform {
    sharpness: f32,
    _pad: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct DeinterlaceUniform {
    mode: u32,
    _pad: [u32; 3],
}

/// Structured error returned when loading or validating a custom `.wgsl` hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomShaderError {
    /// Reading a `.wgsl` file from disk failed.
    Io(String),
    /// Shader source was empty or whitespace-only.
    EmptySource,
    /// Shader source exceeded [`MAX_CUSTOM_SHADER_BYTES`].
    SourceTooLarge { bytes: usize, max_bytes: usize },
    /// Required `@fragment` `fn fs_main` entry point was missing.
    MissingFragmentEntry,
    /// Custom shader declared `@vertex` without a matching `fn vs_main`.
    MissingVertexEntry,
    /// Shader referenced a bind group or binding outside Nova's hook contract
    /// (`@group(0)` bindings `0` texture, `1` sampler, `2` optional uniform).
    InvalidBindings(String),
    /// WGSL compilation failed inside wgpu / naga.
    Compilation(String),
    /// Render pipeline layout / bind-group validation failed inside wgpu.
    PipelineValidation(String),
}

impl fmt::Display for CustomShaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "failed to read custom WGSL shader: {msg}"),
            Self::EmptySource => write!(f, "custom WGSL shader source is empty"),
            Self::SourceTooLarge { bytes, max_bytes } => write!(
                f,
                "custom WGSL shader is too large ({bytes} bytes, max {max_bytes} bytes)"
            ),
            Self::MissingFragmentEntry => write!(
                f,
                "custom WGSL shader must define `@fragment` entry point `fn fs_main`"
            ),
            Self::MissingVertexEntry => write!(
                f,
                "custom WGSL shader declares `@vertex` but is missing `fn vs_main`"
            ),
            Self::InvalidBindings(msg) => write!(f, "invalid custom WGSL bindings: {msg}"),
            Self::Compilation(msg) => write!(f, "WGSL compilation error: {msg}"),
            Self::PipelineValidation(msg) => {
                write!(f, "WGSL pipeline/bind-group validation error: {msg}")
            }
        }
    }
}

impl std::error::Error for CustomShaderError {}

/// Static pre-validation report for a custom WGSL hook source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CustomShaderValidation {
    pub has_custom_vertex: bool,
    pub uses_hook_uniform: bool,
}

/// Validated, compiled user-supplied WGSL post-processing pass.
///
/// Hook contract (`@group(0)`):
/// - `@binding(0)` — `texture_2d<f32>` (previous pass RGBA output)
/// - `@binding(1)` — `sampler` (linear clamp-to-edge)
/// - `@binding(2)` — optional `var<uniform>` matching [`CustomHookUniform`] (32 bytes)
/// - `@fragment fn fs_main(...) -> @location(0) vec4<f32>` (required)
/// - `@vertex fn vs_main(...)` (optional; if omitted, Nova's fullscreen triangle
///   vertex shader with `VertexOut { @builtin(position) pos, @location(0) uv }`
///   is prepended automatically).
pub struct CustomShaderPass {
    name: String,
    source: String,
    pipeline: wgpu::RenderPipeline,
    uniform: wgpu::Buffer,
    param0: f32,
    param1: f32,
}

impl fmt::Debug for CustomShaderPass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CustomShaderPass")
            .field("name", &self.name)
            .field("source_bytes", &self.source.len())
            .field("param0", &self.param0)
            .field("param1", &self.param1)
            .finish()
    }
}

impl CustomShaderPass {
    /// Statically validate WGSL source against Nova's hook entry-point and
    /// bind-group contract without requiring a GPU device.
    pub fn validate_source(source: &str) -> Result<CustomShaderValidation, CustomShaderError> {
        if source.trim().is_empty() {
            return Err(CustomShaderError::EmptySource);
        }
        if source.len() > MAX_CUSTOM_SHADER_BYTES {
            return Err(CustomShaderError::SourceTooLarge {
                bytes: source.len(),
                max_bytes: MAX_CUSTOM_SHADER_BYTES,
            });
        }
        let cleaned = strip_wgsl_comments(source);

        if !cleaned.contains("@fragment") || !contains_fn_decl(&cleaned, "fs_main") {
            return Err(CustomShaderError::MissingFragmentEntry);
        }

        let has_custom_vertex = cleaned.contains("@vertex");
        if has_custom_vertex && !contains_fn_decl(&cleaned, "vs_main") {
            return Err(CustomShaderError::MissingVertexEntry);
        }

        let groups = extract_attr_numbers(&cleaned, "@group");
        let bindings = extract_attr_numbers(&cleaned, "@binding");

        if groups.is_empty() || bindings.is_empty() {
            return Err(CustomShaderError::InvalidBindings(
                "shader must bind the source texture at `@group(0) @binding(0)`".into(),
            ));
        }
        for group in &groups {
            if *group != 0 {
                return Err(CustomShaderError::InvalidBindings(format!(
                    "unsupported `@group({group})`; Nova hooks only expose `@group(0)`"
                )));
            }
        }
        let mut saw_binding_0 = false;
        let mut uses_hook_uniform = false;
        for binding in &bindings {
            match *binding {
                0 => saw_binding_0 = true,
                1 => {}
                2 => uses_hook_uniform = true,
                other => {
                    return Err(CustomShaderError::InvalidBindings(format!(
                        "unsupported `@binding({other})`; Nova hooks expose bindings 0 (texture), 1 (sampler), and 2 (optional uniform)"
                    )));
                }
            }
        }
        if !saw_binding_0 {
            return Err(CustomShaderError::InvalidBindings(
                "missing `@binding(0)` source texture binding".into(),
            ));
        }

        Ok(CustomShaderValidation {
            has_custom_vertex,
            uses_hook_uniform,
        })
    }

    /// Validate and compile a custom WGSL shader from source text into a GPU
    /// render pipeline targeting `target_format`.
    pub fn from_wgsl_source(
        device: &wgpu::Device,
        name: impl Into<String>,
        source: &str,
        target_format: wgpu::TextureFormat,
    ) -> Result<Self, CustomShaderError> {
        let name = name.into();
        let validation = Self::validate_source(source)?;
        let full_source = if validation.has_custom_vertex {
            source.to_owned()
        } else {
            format!("{DEFAULT_HOOK_VERTEX_WGSL}\n{source}")
        };

        let bind_group_layout = create_post_bind_group_layout(device, "custom-shader-bgl");
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("custom-shader-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        // Compile shader inside a validation error scope so invalid WGSL never panics.
        let compile_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(&name),
            source: wgpu::ShaderSource::Wgsl(full_source.clone().into()),
        });
        if let Some(err) = pollster::block_on(compile_scope.pop()) {
            return Err(CustomShaderError::Compilation(err.to_string()));
        }

        // Validate pipeline creation (entry points + bind group compatibility).
        let pipeline_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&name),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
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
        if let Some(err) = pollster::block_on(pipeline_scope.pop()) {
            return Err(CustomShaderError::PipelineValidation(err.to_string()));
        }

        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("custom-shader-uniform"),
            size: std::mem::size_of::<CustomHookUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            name,
            source: source.to_owned(),
            pipeline,
            uniform,
            param0: 0.0,
            param1: 0.0,
        })
    }

    /// Load, validate, and compile a custom `.wgsl` hook file from disk.
    pub fn from_file(
        device: &wgpu::Device,
        path: impl AsRef<Path>,
        target_format: wgpu::TextureFormat,
    ) -> Result<Self, CustomShaderError> {
        let path = path.as_ref();
        let meta = std::fs::metadata(path)
            .map_err(|err| CustomShaderError::Io(format!("{}: {err}", path.display())))?;
        if meta.len() as usize > MAX_CUSTOM_SHADER_BYTES {
            return Err(CustomShaderError::SourceTooLarge {
                bytes: meta.len() as usize,
                max_bytes: MAX_CUSTOM_SHADER_BYTES,
            });
        }
        let source = std::fs::read_to_string(path)
            .map_err(|err| CustomShaderError::Io(format!("{}: {err}", path.display())))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("custom-hook")
            .to_owned();
        Self::from_wgsl_source(device, name, &source, target_format)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// Set the two optional scalar parameters exposed in [`CustomHookUniform`].
    pub fn set_params(&mut self, param0: f32, param1: f32) {
        self.param0 = if param0.is_finite() { param0 } else { 0.0 };
        self.param1 = if param1.is_finite() { param1 } else { 0.0 };
    }
}

/// One stage in a [`ShaderChain`].
#[derive(Debug)]
pub enum PostProcessPass {
    Deinterlace(DeinterlaceMode),
    Cas(CasConfig),
    Custom(CustomShaderPass),
}

impl PostProcessPass {
    /// True when this pass performs visible GPU work (non-neutral).
    pub fn is_active(&self) -> bool {
        match self {
            Self::Deinterlace(mode) => mode.is_active(),
            Self::Cas(cas) => !cas.is_neutral(),
            Self::Custom(_) => true,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Deinterlace(mode) => mode.name(),
            Self::Cas(_) => "cas",
            Self::Custom(custom) => custom.name(),
        }
    }
}

struct PingPongTargets {
    width: u32,
    height: u32,
    _textures: [wgpu::Texture; 2],
    views: [wgpu::TextureView; 2],
    readback: wgpu::Buffer,
    row_bytes: u32,
    padded_bytes: u32,
}

/// Composable GPU post-processing pipeline managing built-in CAS sharpening,
/// Bob/Weave deinterlacing, and arbitrary custom `.wgsl` hooks with lazy
/// ping-pong intermediate textures.
pub struct ShaderChain {
    device: wgpu::Device,
    queue: wgpu::Queue,
    target_format: wgpu::TextureFormat,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    cas_pipeline: wgpu::RenderPipeline,
    cas_uniform: wgpu::Buffer,
    deinterlace_pipeline: wgpu::RenderPipeline,
    deinterlace_uniform: wgpu::Buffer,
    passes: Vec<PostProcessPass>,
    frame_index: u32,
    ping_pong: Option<PingPongTargets>,
}

impl ShaderChain {
    /// Create an empty post-processing shader chain sharing `device` and `queue`.
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target_format: wgpu::TextureFormat,
    ) -> Result<Self, RenderError> {
        match target_format {
            wgpu::TextureFormat::Rgba8UnormSrgb | wgpu::TextureFormat::Bgra8UnormSrgb => {
                return Err(RenderError::UnsupportedTargetFormat(target_format));
            }
            _ => {}
        }

        let bind_group_layout = create_post_bind_group_layout(device, "post-process-bgl");
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("post-process-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("post-process-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let cas_pipeline = build_builtin_pipeline(
            device,
            &pipeline_layout,
            "post-cas",
            include_str!("post_cas.wgsl"),
            target_format,
        );
        let deinterlace_pipeline = build_builtin_pipeline(
            device,
            &pipeline_layout,
            "post-deinterlace",
            include_str!("post_deinterlace.wgsl"),
            target_format,
        );

        let cas_uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("post-cas-uniform"),
            size: std::mem::size_of::<CasUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let deinterlace_uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("post-deinterlace-uniform"),
            size: std::mem::size_of::<DeinterlaceUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            device: device.clone(),
            queue: queue.clone(),
            target_format,
            bind_group_layout,
            sampler,
            cas_pipeline,
            cas_uniform,
            deinterlace_pipeline,
            deinterlace_uniform,
            passes: Vec::new(),
            frame_index: 0,
            ping_pong: None,
        })
    }

    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.target_format
    }

    /// Append a [`PostProcessPass`] to the end of the chain.
    pub fn push_pass(&mut self, pass: PostProcessPass) {
        self.passes.push(pass);
    }

    /// Replace all passes in the chain.
    pub fn set_passes(&mut self, passes: Vec<PostProcessPass>) {
        self.passes = passes;
    }

    /// Convenience helper: configure or update a single [`DeinterlaceMode`] pass
    /// (inserts at the front of the chain if none exists yet).
    pub fn set_deinterlace(&mut self, mode: DeinterlaceMode) {
        for pass in &mut self.passes {
            if let PostProcessPass::Deinterlace(existing) = pass {
                *existing = mode;
                return;
            }
        }
        self.passes.insert(0, PostProcessPass::Deinterlace(mode));
    }

    /// Convenience helper: configure or update a single [`CasConfig`] pass.
    pub fn set_cas(&mut self, cas: CasConfig) {
        for pass in &mut self.passes {
            if let PostProcessPass::Cas(existing) = pass {
                *existing = cas;
                return;
            }
        }
        self.passes.push(PostProcessPass::Cas(cas));
    }

    /// Convenience helper: compile and append a custom WGSL hook from source.
    pub fn add_custom_wgsl(
        &mut self,
        name: impl Into<String>,
        source: &str,
    ) -> Result<(), CustomShaderError> {
        let pass =
            CustomShaderPass::from_wgsl_source(&self.device, name, source, self.target_format)?;
        self.passes.push(PostProcessPass::Custom(pass));
        Ok(())
    }

    /// Convenience helper: load, validate, compile, and append a custom `.wgsl`
    /// hook file from disk.
    pub fn add_custom_wgsl_file(
        &mut self,
        path: impl AsRef<Path>,
    ) -> Result<(), CustomShaderError> {
        let pass = CustomShaderPass::from_file(&self.device, path, self.target_format)?;
        self.passes.push(PostProcessPass::Custom(pass));
        Ok(())
    }

    /// Remove all passes from the chain.
    pub fn clear(&mut self) {
        self.passes.clear();
    }

    /// Remove only custom passes while keeping built-in deinterlace/CAS passes.
    pub fn clear_custom_passes(&mut self) {
        self.passes
            .retain(|pass| !matches!(pass, PostProcessPass::Custom(_)));
    }

    /// Total configured passes (including neutral/bypassed passes).
    pub fn pass_count(&self) -> usize {
        self.passes.len()
    }

    /// Number of passes that will actively execute on the GPU.
    pub fn active_pass_count(&self) -> usize {
        self.passes.iter().filter(|p| p.is_active()).count()
    }

    pub fn passes(&self) -> &[PostProcessPass] {
        &self.passes
    }

    /// Compose [`HqVideoSurface`] followed by every active pass in this chain,
    /// writing the final image into `target`.
    ///
    /// When [`Self::active_pass_count`] is `0`, `surface` renders directly into
    /// `target` with zero extra GPU passes or intermediate textures.
    pub fn render_hq_surface(
        &mut self,
        surface: &HqVideoSurface,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        validate_size(&self.device, width, height)?;
        if self.active_pass_count() == 0 {
            surface.render(encoder, target);
            return Ok(());
        }
        self.ensure_ping_pong(width, height);
        {
            let pp = self
                .ping_pong
                .as_ref()
                .expect("ping-pong targets allocated");
            surface.render(encoder, &pp.views[0]);
        }
        self.execute_from_ping_pong_zero(encoder, target, width, height)
    }

    /// Render [`HqVideoSurface`] through this chain into a tightly packed RGBA8
    /// CPU buffer (for offscreen verification and screenshots).
    pub fn render_hq_surface_rgba(
        &mut self,
        surface: &HqVideoSurface,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        validate_size(&self.device, width, height)?;
        self.ensure_ping_pong(width, height);

        // Final output lands in a dedicated render target (or ping_pong slot) so
        // it never aliases the last pass's input view.
        let final_tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("post-chain-final-rgba"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let final_view = final_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("post-chain-offscreen"),
            });
        self.render_hq_surface(surface, &mut encoder, &final_view, width, height)?;

        let pp = self
            .ping_pong
            .as_ref()
            .expect("ping-pong targets allocated");
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &final_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &pp.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pp.padded_bytes),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));

        let mut rgba = readback_buffer(
            &self.device,
            &pp.readback,
            height as usize,
            pp.row_bytes as usize,
            pp.padded_bytes as usize,
        )?;
        if self.target_format == wgpu::TextureFormat::Bgra8Unorm {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(rgba)
    }

    /// Execute this post-processing chain over an already-rendered source
    /// texture view, writing the final result into `target`.
    ///
    /// If no pass is active, copies via the neutral CAS bypass pass into
    /// `target` so the caller always observes the source image in `target`.
    pub fn execute(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        source_view: &wgpu::TextureView,
        target: &wgpu::TextureView,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        validate_size(&self.device, width, height)?;
        let active_indices: Vec<usize> = self
            .passes
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| p.is_active().then_some(idx))
            .collect();

        if active_indices.is_empty() {
            // Exact pass-through via CAS sharpness=0.0 so `target` always receives source.
            let neutral = CasUniform {
                sharpness: 0.0,
                _pad: [0.0; 3],
            };
            self.queue
                .write_buffer(&self.cas_uniform, 0, bytemuck::bytes_of(&neutral));
            let bg = self.make_bind_group(source_view, &self.cas_uniform);
            draw_fullscreen(encoder, target, &self.cas_pipeline, &bg, "post-passthrough");
            return Ok(());
        }

        if active_indices.len() == 1 {
            self.run_single_pass(
                encoder,
                active_indices[0],
                source_view,
                target,
                width,
                height,
            );
            self.frame_index = self.frame_index.wrapping_add(1);
            return Ok(());
        }

        self.ensure_ping_pong(width, height);
        let first_idx = active_indices[0];
        {
            let first_target = &self.ping_pong.as_ref().expect("ping-pong").views[0];
            let first_uniform_bg =
                self.prepare_pass_bind_group(first_idx, source_view, width, height);
            let pipeline = self.pass_pipeline(first_idx);
            let label = self.passes[first_idx].name();
            draw_fullscreen(encoder, first_target, pipeline, &first_uniform_bg, label);
        }

        let mut src_slot = 0usize;
        for (pos, &pass_idx) in active_indices[1..].iter().enumerate() {
            let is_last = pos + 1 == active_indices.len() - 1;
            let dst_slot = 1 - src_slot;
            let bg = {
                let src_view = &self.ping_pong.as_ref().expect("ping-pong").views[src_slot];
                self.prepare_pass_bind_group(pass_idx, src_view, width, height)
            };
            let pipeline = self.pass_pipeline(pass_idx);
            let label = self.passes[pass_idx].name();
            if is_last {
                draw_fullscreen(encoder, target, pipeline, &bg, label);
            } else {
                let dst_view = &self.ping_pong.as_ref().expect("ping-pong").views[dst_slot];
                draw_fullscreen(encoder, dst_view, pipeline, &bg, label);
            }
            src_slot = dst_slot;
        }
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(())
    }

    fn execute_from_ping_pong_zero(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        let active_indices: Vec<usize> = self
            .passes
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| p.is_active().then_some(idx))
            .collect();
        let mut src_slot = 0usize;
        for (pos, &pass_idx) in active_indices.iter().enumerate() {
            let is_last = pos + 1 == active_indices.len();
            let dst_slot = 1 - src_slot;
            let bg = {
                let src_view = &self.ping_pong.as_ref().expect("ping-pong").views[src_slot];
                self.prepare_pass_bind_group(pass_idx, src_view, width, height)
            };
            let pipeline = self.pass_pipeline(pass_idx);
            let label = self.passes[pass_idx].name();
            if is_last {
                draw_fullscreen(encoder, target, pipeline, &bg, label);
            } else {
                let dst_view = &self.ping_pong.as_ref().expect("ping-pong").views[dst_slot];
                draw_fullscreen(encoder, dst_view, pipeline, &bg, label);
            }
            src_slot = dst_slot;
        }
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(())
    }

    fn run_single_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pass_idx: usize,
        src_view: &wgpu::TextureView,
        dst_view: &wgpu::TextureView,
        width: u32,
        height: u32,
    ) {
        let bg = self.prepare_pass_bind_group(pass_idx, src_view, width, height);
        let pipeline = self.pass_pipeline(pass_idx);
        let label = self.passes[pass_idx].name();
        draw_fullscreen(encoder, dst_view, pipeline, &bg, label);
    }

    fn prepare_pass_bind_group(
        &self,
        pass_idx: usize,
        src_view: &wgpu::TextureView,
        width: u32,
        height: u32,
    ) -> wgpu::BindGroup {
        match &self.passes[pass_idx] {
            PostProcessPass::Deinterlace(mode) => {
                let uniform = DeinterlaceUniform {
                    mode: mode.shader_id(),
                    _pad: [0; 3],
                };
                self.queue
                    .write_buffer(&self.deinterlace_uniform, 0, bytemuck::bytes_of(&uniform));
                self.make_bind_group(src_view, &self.deinterlace_uniform)
            }
            PostProcessPass::Cas(cas) => {
                let uniform = CasUniform {
                    sharpness: cas.clamped().sharpness,
                    _pad: [0.0; 3],
                };
                self.queue
                    .write_buffer(&self.cas_uniform, 0, bytemuck::bytes_of(&uniform));
                self.make_bind_group(src_view, &self.cas_uniform)
            }
            PostProcessPass::Custom(custom) => {
                let uniform = CustomHookUniform {
                    resolution: [width as f32, height as f32],
                    texel_size: [1.0 / width.max(1) as f32, 1.0 / height.max(1) as f32],
                    frame_index: self.frame_index,
                    time_secs: self.frame_index as f32 / 60.0,
                    param0: custom.param0,
                    param1: custom.param1,
                };
                self.queue
                    .write_buffer(&custom.uniform, 0, bytemuck::bytes_of(&uniform));
                self.make_bind_group(src_view, &custom.uniform)
            }
        }
    }

    fn pass_pipeline(&self, pass_idx: usize) -> &wgpu::RenderPipeline {
        match &self.passes[pass_idx] {
            PostProcessPass::Deinterlace(_) => &self.deinterlace_pipeline,
            PostProcessPass::Cas(_) => &self.cas_pipeline,
            PostProcessPass::Custom(custom) => &custom.pipeline,
        }
    }

    fn make_bind_group(
        &self,
        src_view: &wgpu::TextureView,
        uniform: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("post-process-bg"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                },
            ],
        })
    }

    fn ensure_ping_pong(&mut self, width: u32, height: u32) {
        if self
            .ping_pong
            .as_ref()
            .is_some_and(|pp| pp.width == width && pp.height == height)
        {
            return;
        }
        let make_tex = |label: &'static str| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.target_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let tex0 = make_tex("post-ping-pong-0");
        let tex1 = make_tex("post-ping-pong-1");
        let view0 = tex0.create_view(&wgpu::TextureViewDescriptor::default());
        let view1 = tex1.create_view(&wgpu::TextureViewDescriptor::default());
        let row_bytes = width * 4;
        let padded_bytes = row_bytes.div_ceil(COPY_ALIGNMENT) * COPY_ALIGNMENT;
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("post-chain-readback"),
            size: u64::from(padded_bytes) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        self.ping_pong = Some(PingPongTargets {
            width,
            height,
            _textures: [tex0, tex1],
            views: [view0, view1],
            readback,
            row_bytes,
            padded_bytes,
        });
    }
}

fn create_post_bind_group_layout(
    device: &wgpu::Device,
    label: &'static str,
) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(label),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    })
}

fn build_builtin_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    label: &'static str,
    wgsl: &str,
    target_format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(wgsl.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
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
                format: target_format,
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

fn draw_fullscreen(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    bind_group: &wgpu::BindGroup,
    label: &str,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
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
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    pass.draw(0..3, 0..1);
}

fn validate_size(device: &wgpu::Device, width: u32, height: u32) -> Result<(), RenderError> {
    validate_dimensions(width, height)?;
    let limit = device.limits().max_texture_dimension_2d;
    if width > limit
        || height > limit
        || u64::from(width) * u64::from(height) > u64::from(MAX_PIXELS)
    {
        return Err(RenderError::InvalidPlane(
            "dimensions exceed the texture limit or allocation cap".into(),
        ));
    }
    Ok(())
}

/// Remove `//` line comments and `/* ... */` block comments for static hook
/// contract scanning.
fn strip_wgsl_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut block_depth = 0u32;
    while i < bytes.len() {
        if block_depth == 0 && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth += 1;
            i += 2;
            continue;
        }
        if block_depth > 0 && i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
            block_depth -= 1;
            i += 2;
            continue;
        }
        if block_depth == 0 {
            out.push(bytes[i] as char);
        }
        i += 1;
    }
    out
}

fn contains_fn_decl(cleaned: &str, name: &str) -> bool {
    let bytes = cleaned.as_bytes();
    let target = name.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'f'
            && bytes[i + 1] == b'n'
            && (i == 0 || !is_ident_char(bytes[i - 1]))
            && bytes[i + 2].is_ascii_whitespace()
        {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j..j + target.len()) == Some(target) {
                let after = j + target.len();
                if after < bytes.len() && !is_ident_char(bytes[after]) {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn extract_attr_numbers(cleaned: &str, attr: &str) -> Vec<u32> {
    let mut result = Vec::new();
    let mut rest = cleaned;
    while let Some(pos) = rest.find(attr) {
        rest = &rest[pos + attr.len()..];
        let trimmed = rest.trim_start();
        if let Some(after_lparen) = trimmed.strip_prefix('(') {
            if let Some(rparen) = after_lparen.find(')') {
                let inner = after_lparen[..rparen].trim().trim_end_matches(['u', 'i']);
                if let Ok(num) = inner.parse::<u32>() {
                    result.push(num);
                }
            }
        }
    }
    result
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::{ColorMatrix, ColorRange, DitherMode, QualityConfig, ScalerKind};
    use crate::test_support::{gpu_test_lock, require_device};
    use crate::video_surface::Yuv420pPlanes;

    const INVERT_CUSTOM_WGSL: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let c = textureSample(src_tex, src_sampler, in.uv);
    return vec4<f32>(vec3<f32>(1.0) - c.rgb, c.a);
}
"#;

    fn luma_planes(y: Vec<u8>, width: u32, height: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let cw = width.div_ceil(2) as usize;
        let ch = height.div_ceil(2) as usize;
        (y, vec![128u8; cw * ch], vec![128u8; cw * ch])
    }

    #[test]
    fn custom_shader_static_validator_checks_entry_and_bindings() {
        assert_eq!(
            CustomShaderPass::validate_source("   "),
            Err(CustomShaderError::EmptySource)
        );
        assert_eq!(
            CustomShaderPass::validate_source("@group(0) @binding(0) var t: texture_2d<f32>;"),
            Err(CustomShaderError::MissingFragmentEntry)
        );
        assert_eq!(
            CustomShaderPass::validate_source(
                "@vertex fn other() {} @fragment fn fs_main() -> @location(0) vec4<f32> { return vec4<f32>(0.0); }"
            ),
            Err(CustomShaderError::MissingVertexEntry)
        );
        assert!(matches!(
            CustomShaderPass::validate_source(
                "@group(1) @binding(0) var t: texture_2d<f32>; @fragment fn fs_main() -> @location(0) vec4<f32> { return vec4<f32>(0.0); }"
            ),
            Err(CustomShaderError::InvalidBindings(_))
        ));
        assert!(matches!(
            CustomShaderPass::validate_source(
                "@group(0) @binding(0) var t: texture_2d<f32>; @group(0) @binding(5) var s: sampler; @fragment fn fs_main() -> @location(0) vec4<f32> { return vec4<f32>(0.0); }"
            ),
            Err(CustomShaderError::InvalidBindings(_))
        ));
        let ok = CustomShaderPass::validate_source(INVERT_CUSTOM_WGSL).unwrap();
        assert!(!ok.has_custom_vertex);
        assert!(!ok.uses_hook_uniform);
    }

    #[test]
    fn cas_neutral_is_exact_bypass_and_sharpness_enhances_edge_contrast() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let (w, h) = (16u32, 16u32);

        // Soft vertical edge: left half grey (Y=100), middle transition (Y=130), right half bright (Y=200).
        let mut y = vec![100u8; (w * h) as usize];
        for row in 0..h as usize {
            y[row * w as usize + 7] = 120;
            y[row * w as usize + 8] = 150;
            for col in 9..w as usize {
                y[row * w as usize + col] = 200;
            }
        }
        let (y, u, v) = luma_planes(y, w, h);
        let quality = QualityConfig {
            scaler: ScalerKind::Bilinear,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Full,
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        };

        let mut surface = HqVideoSurface::new(
            &device,
            &queue,
            w,
            h,
            wgpu::TextureFormat::Rgba8Unorm,
            quality,
        )
        .unwrap();
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: w as usize,
                u_stride: w.div_ceil(2) as usize,
                v_stride: w.div_ceil(2) as usize,
            })
            .unwrap();

        let base = surface.render_rgba(w, h).unwrap();

        let mut chain = ShaderChain::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        chain.set_cas(CasConfig::new(0.0));
        assert_eq!(chain.active_pass_count(), 0);
        let bypass = chain.render_hq_surface_rgba(&surface, w, h).unwrap();
        assert_eq!(bypass, base, "CAS sharpness=0.0 must be an exact bypass");

        chain.set_cas(CasConfig::new(0.9));
        assert_eq!(chain.active_pass_count(), 1);
        let sharp = chain.render_hq_surface_rgba(&surface, w, h).unwrap();

        // Across the edge (col 7 vs col 8 on row 8), CAS should increase local contrast.
        let idx7 = (8 * w as usize + 7) * 4;
        let idx8 = (8 * w as usize + 8) * 4;
        let base_diff = (base[idx8] as i32 - base[idx7] as i32).abs();
        let sharp_diff = (sharp[idx8] as i32 - sharp[idx7] as i32).abs();
        assert!(
            sharp_diff > base_diff,
            "CAS sharpening should boost edge contrast: base_diff={base_diff}, sharp_diff={sharp_diff}"
        );
        // Flat region far from edge (col 2, row 8) remains unchanged.
        let flat_idx = (8 * w as usize + 2) * 4;
        assert!(
            sharp[flat_idx].abs_diff(base[flat_idx]) <= 1,
            "CAS must preserve flat regions: base={}, sharp={}",
            base[flat_idx],
            sharp[flat_idx]
        );
    }

    #[test]
    fn deinterlace_bob_eliminates_interlaced_combing() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();
        let (w, h) = (8u32, 8u32);

        // Interlaced combing test pattern: even rows (top field) = bright (220),
        // odd rows (bottom field) = dark (30).
        let mut y = vec![0u8; (w * h) as usize];
        for row in 0..h as usize {
            let val = if row % 2 == 0 { 220 } else { 30 };
            y[row * w as usize..(row + 1) * w as usize].fill(val);
        }
        let (y, u, v) = luma_planes(y, w, h);
        let quality = QualityConfig {
            scaler: ScalerKind::Bilinear,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Full,
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        };

        let mut surface = HqVideoSurface::new(
            &device,
            &queue,
            w,
            h,
            wgpu::TextureFormat::Rgba8Unorm,
            quality,
        )
        .unwrap();
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: w as usize,
                u_stride: w.div_ceil(2) as usize,
                v_stride: w.div_ceil(2) as usize,
            })
            .unwrap();

        let mut chain = ShaderChain::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm).unwrap();

        // BobTopField: keeps even rows (220) and interpolates odd rows from even rows (~220).
        chain.set_deinterlace(DeinterlaceMode::BobTopField);
        let top_out = chain.render_hq_surface_rgba(&surface, w, h).unwrap();
        for row in 0..h as usize {
            let px = top_out[(row * w as usize + 3) * 4];
            assert!(
                px.abs_diff(220) <= 3,
                "BobTopField row {row} expected ~220, got {px}"
            );
        }

        // BobBottomField: keeps odd rows (30) and interpolates even rows from odd rows (~30).
        chain.set_deinterlace(DeinterlaceMode::BobBottomField);
        let bot_out = chain.render_hq_surface_rgba(&surface, w, h).unwrap();
        for row in 0..h as usize {
            let px = bot_out[(row * w as usize + 3) * 4];
            assert!(
                px.abs_diff(30) <= 3,
                "BobBottomField row {row} expected ~30, got {px}"
            );
        }

        // Weave preserves alternating scanlines intact.
        chain.set_deinterlace(DeinterlaceMode::Weave);
        assert_eq!(chain.active_pass_count(), 0);
        let weave_out = chain.render_hq_surface_rgba(&surface, w, h).unwrap();
        assert!(weave_out[(2 * w as usize + 3) * 4].abs_diff(220) <= 3);
        assert!(weave_out[(3 * w as usize + 3) * 4].abs_diff(30) <= 3);
    }

    #[test]
    fn custom_wgsl_shader_compiles_rejects_broken_code_and_executes() {
        let _gpu = gpu_test_lock();
        let (device, queue) = require_device();

        // Broken WGSL syntax must return Err(Compilation(_)) cleanly without panicking.
        let broken = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    return this_symbol_does_not_exist;
}
"#;
        let err = CustomShaderPass::from_wgsl_source(
            &device,
            "broken",
            broken,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .unwrap_err();
        assert!(
            matches!(err, CustomShaderError::Compilation(_)),
            "expected Compilation error, got {err:?}"
        );

        // Valid custom WGSL hook loaded from a temporary `.wgsl` file executes in ShaderChain.
        let temp_path = std::env::temp_dir().join("nova_test_invert_hook.wgsl");
        std::fs::write(&temp_path, INVERT_CUSTOM_WGSL).unwrap();
        let mut chain = ShaderChain::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        chain.add_custom_wgsl_file(&temp_path).unwrap();
        let _ = std::fs::remove_file(&temp_path);

        let (w, h) = (8u32, 8u32);
        let (y, u, v) = luma_planes(vec![40u8; (w * h) as usize], w, h);
        let quality = QualityConfig {
            scaler: ScalerKind::Bilinear,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Full,
            dither: DitherMode::None,
            ..QualityConfig::high_quality()
        };
        let mut surface = HqVideoSurface::new(
            &device,
            &queue,
            w,
            h,
            wgpu::TextureFormat::Rgba8Unorm,
            quality,
        )
        .unwrap();
        surface
            .upload(Yuv420pPlanes {
                y: &y,
                u: &u,
                v: &v,
                y_stride: w as usize,
                u_stride: w.div_ceil(2) as usize,
                v_stride: w.div_ceil(2) as usize,
            })
            .unwrap();

        let out = chain.render_hq_surface_rgba(&surface, w, h).unwrap();
        // Inverted grey 40 -> 255 - 40 = 215.
        let px = out[(4 * w as usize + 4) * 4];
        assert!(
            px.abs_diff(215) <= 3,
            "custom invert WGSL expected ~215, got {px}"
        );
    }
}

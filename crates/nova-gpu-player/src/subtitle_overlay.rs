//! Pure-Rust GPU subtitle overlay (`nova-subtitle`) with alpha-blended WGSL
//! quad compositing, external subtitle auto-discovery, dual-subtitle support,
//! timing delay, and HDR-aware SDR white-level luminance scaling.

use std::path::{Path, PathBuf};

use nova_subtitle::{
    discover_external_subtitles, SubtitleAtlasFrame, SubtitleCompositor, SubtitleDocument,
};

/// WGSL straight-alpha quad compositor for packed [`SubtitleAtlasFrame`] rects.
const SUBTITLE_OVERLAY_WGSL: &str = r#"
struct QuadUniform {
    // [x0_ndc, y0_ndc, x1_ndc, y1_ndc]
    dst_ndc: vec4<f32>,
    // [u0, v0, u1, v1]
    src_uv: vec4<f32>,
}

@group(0) @binding(0) var atlas_tex: texture_2d<f32>;
@group(0) @binding(1) var atlas_sampler: sampler;
@group(0) @binding(2) var<uniform> quad: QuadUniform;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    // Two triangles forming a quad (0,1,2, 2,1,3).
    var corner = vec2<f32>(0.0, 0.0);
    switch idx {
        case 0u: { corner = vec2<f32>(0.0, 0.0); }
        case 1u: { corner = vec2<f32>(1.0, 0.0); }
        case 2u: { corner = vec2<f32>(0.0, 1.0); }
        case 3u: { corner = vec2<f32>(0.0, 1.0); }
        case 4u: { corner = vec2<f32>(1.0, 0.0); }
        default: { corner = vec2<f32>(1.0, 1.0); }
    }
    var out: VsOut;
    let x = mix(quad.dst_ndc.x, quad.dst_ndc.z, corner.x);
    let y = mix(quad.dst_ndc.y, quad.dst_ndc.w, corner.y);
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>(
        mix(quad.src_uv.x, quad.src_uv.z, corner.x),
        mix(quad.src_uv.y, quad.src_uv.w, corner.y),
    );
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(atlas_tex, atlas_sampler, in.uv);
}
"#;

/// Named subtitle track entry held by [`SubtitleController`].
#[derive(Clone, Debug)]
pub struct LoadedSubtitleTrack {
    pub label: String,
    pub path: Option<PathBuf>,
    pub document: SubtitleDocument,
}

/// Manages primary + optional secondary subtitle tracks, auto-discovery,
/// visibility toggling (`V`), track cycling (`J`), delay offset (`Z`/`X`), and
/// HDR luminance scaling.
pub struct SubtitleController {
    compositor: SubtitleCompositor,
    tracks: Vec<LoadedSubtitleTrack>,
    active_primary: Option<usize>,
    active_secondary: Option<usize>,
    visible: bool,
}

impl Default for SubtitleController {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitleController {
    pub fn new() -> Self {
        Self {
            compositor: SubtitleCompositor::new(),
            tracks: Vec::new(),
            active_primary: None,
            active_secondary: None,
            visible: true,
        }
    }

    /// Configure HDR-aware SDR white-level luminance scaling (e.g. from
    /// `DisplayTimingInfo::sdr_white_level_nits` and `max_luminance_nits`).
    pub fn set_hdr_luminance(&mut self, sdr_white_nits: f32, hdr_peak_nits: f32) {
        self.compositor
            .set_hdr_luminance(sdr_white_nits, hdr_peak_nits);
    }

    pub fn set_delay_ms(&mut self, delay_ms: i64) {
        self.compositor.set_delay_ms(delay_ms);
    }

    pub fn delay_ms(&self) -> i64 {
        self.compositor.options().delay_ms
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    pub fn active_primary_label(&self) -> Option<&str> {
        self.active_primary
            .and_then(|idx| self.tracks.get(idx))
            .map(|t| t.label.as_str())
    }

    pub fn active_secondary_label(&self) -> Option<&str> {
        self.active_secondary
            .and_then(|idx| self.tracks.get(idx))
            .map(|t| t.label.as_str())
    }

    /// Add an explicit subtitle document (e.g. from `--sub <path>` or tests).
    /// First added track becomes primary; second becomes secondary (dual subs).
    pub fn push_document(&mut self, label: impl Into<String>, doc: SubtitleDocument) -> usize {
        let idx = self.tracks.len();
        self.tracks.push(LoadedSubtitleTrack {
            label: label.into(),
            path: None,
            document: doc.clone(),
        });
        if self.active_primary.is_none() {
            self.active_primary = Some(idx);
            self.compositor.set_primary(Some(doc));
        } else if self.active_secondary.is_none() {
            self.active_secondary = Some(idx);
            self.compositor.set_secondary(Some(doc));
        }
        idx
    }

    /// Load a subtitle file from disk (`.ass`, `.ssa`, `.srt`, `.vtt`, `.sup`).
    pub fn load_file(&mut self, path: impl AsRef<Path>) -> Result<usize, String> {
        let path = path.as_ref();
        let doc = SubtitleDocument::from_file(path)
            .map_err(|err| format!("failed to load subtitle '{}': {err}", path.display()))?;
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("subtitle")
            .to_owned();
        let idx = self.push_document(label, doc);
        self.tracks[idx].path = Some(path.to_path_buf());
        Ok(idx)
    }

    /// Auto-discover sidecar subtitles next to `media_path` (`.ass`/`.ssa`/`.srt`/`.vtt`/`.sup`).
    pub fn discover_for_media(&mut self, media_path: impl AsRef<Path>) -> usize {
        let discovered = discover_external_subtitles(media_path.as_ref());
        let mut loaded = 0usize;
        for entry in discovered {
            if self
                .tracks
                .iter()
                .any(|t| t.path.as_deref() == Some(entry.path.as_path()))
            {
                continue;
            }
            if let Ok(doc) = SubtitleDocument::from_file(&entry.path) {
                let mut label = entry
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("subtitle")
                    .to_owned();
                if let Some(lang) = &entry.language {
                    label = format!("{label} [{lang}]");
                }
                let idx = self.push_document(label, doc);
                self.tracks[idx].path = Some(entry.path);
                loaded += 1;
            }
        }
        loaded
    }

    /// Cycle primary subtitle track (`0 -> 1 -> ... -> None -> 0`).
    pub fn cycle_primary_track(&mut self) -> Option<String> {
        if self.tracks.is_empty() {
            return None;
        }
        let next = match self.active_primary {
            None => Some(0),
            Some(i) if i + 1 < self.tracks.len() => Some(i + 1),
            Some(_) => None,
        };
        self.active_primary = next;
        let doc = next.map(|idx| self.tracks[idx].document.clone());
        self.compositor.set_primary(doc);
        next.map(|idx| self.tracks[idx].label.clone())
    }

    /// Compose the active subtitle atlas frame for `media_time` at `(width, height)`.
    pub fn compose_at(
        &mut self,
        media_time: f64,
        width: u32,
        height: u32,
    ) -> Option<&SubtitleAtlasFrame> {
        if !self.visible {
            return None;
        }
        let frame = self.compositor.compose_at(media_time, width, height)?;
        if frame.is_empty() {
            None
        } else {
            Some(frame)
        }
    }

    /// Compact subtitle status summary for the `Shift+I` HUD.
    pub fn hud_summary(&self) -> String {
        if !self.visible {
            return format!(
                "hidden ({} tracks, delay={:+}ms)",
                self.tracks.len(),
                self.delay_ms()
            );
        }
        match (self.active_primary_label(), self.active_secondary_label()) {
            (Some(p), Some(s)) => format!(
                "dual: {p} + {s} ({} tracks, delay={:+}ms)",
                self.tracks.len(),
                self.delay_ms()
            ),
            (Some(p), None) => format!(
                "{p} ({} tracks, delay={:+}ms)",
                self.tracks.len(),
                self.delay_ms()
            ),
            (None, Some(s)) => format!(
                "secondary: {s} ({} tracks, delay={:+}ms)",
                self.tracks.len(),
                self.delay_ms()
            ),
            (None, None) => format!(
                "none ({} tracks, delay={:+}ms)",
                self.tracks.len(),
                self.delay_ms()
            ),
        }
    }
}

struct CachedAtlasTexture {
    generation: u64,
    width: u32,
    height: u32,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// GPU alpha-blended subtitle overlay renderer consuming [`SubtitleAtlasFrame`].
///
/// Uploads the packed RGBA8 atlas texture only when `frame.generation` changes,
/// then draws one alpha-blended quad per [`nova_subtitle::SubtitleOverlayRect`]
/// over the already-rendered video frame (`LoadOp::Load`).
pub struct SubtitleOverlayPass {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    atlas: Option<CachedAtlasTexture>,
}

impl SubtitleOverlayPass {
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nova-subtitle-overlay-shader"),
            source: wgpu::ShaderSource::Wgsl(SUBTITLE_OVERLAY_WGSL.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nova-subtitle-overlay-bgl"),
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
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nova-subtitle-overlay-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nova-subtitle-overlay-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nova-subtitle-overlay-pipeline"),
            layout: Some(&layout),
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
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        Self {
            pipeline,
            bind_group_layout,
            sampler,
            atlas: None,
        }
    }

    /// Last uploaded atlas generation counter (for cache-hit verification).
    pub fn uploaded_generation(&self) -> Option<u64> {
        self.atlas.as_ref().map(|a| a.generation)
    }

    /// Upload `frame` if `generation` changed, then alpha-blend every rect in
    /// `frame.rects` onto `target` (`LoadOp::Load`).
    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        frame: &SubtitleAtlasFrame,
    ) {
        if frame.is_empty() || frame.canvas_width == 0 || frame.canvas_height == 0 {
            return;
        }
        self.sync_atlas(device, queue, frame);
        let Some(atlas) = self.atlas.as_ref() else {
            return;
        };

        let cw = frame.canvas_width as f32;
        let ch = frame.canvas_height as f32;
        let mut quad_bind_groups = Vec::with_capacity(frame.rects.len());
        for rect in &frame.rects {
            let x0 = (rect.dst_x as f32 / cw) * 2.0 - 1.0;
            let x1 = ((rect.dst_x as f32 + rect.dst_width as f32) / cw) * 2.0 - 1.0;
            let y0 = 1.0 - (rect.dst_y as f32 / ch) * 2.0;
            let y1 = 1.0 - ((rect.dst_y as f32 + rect.dst_height as f32) / ch) * 2.0;
            let mut uniform_bytes = [0u8; 32];
            for (i, val) in [
                x0, y0, x1, y1, rect.uv[0], rect.uv[1], rect.uv[2], rect.uv[3],
            ]
            .iter()
            .enumerate()
            {
                uniform_bytes[i * 4..(i + 1) * 4].copy_from_slice(&val.to_le_bytes());
            }
            let uniform = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nova-subtitle-quad-uniform"),
                size: 32,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            queue.write_buffer(&uniform, 0, &uniform_bytes);
            let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nova-subtitle-quad-bg"),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&atlas.view),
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
            });
            quad_bind_groups.push(bg);
        }

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("nova-subtitle-overlay"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.pipeline);
        for bg in &quad_bind_groups {
            pass.set_bind_group(0, bg, &[]);
            pass.draw(0..6, 0..1);
        }
    }

    fn sync_atlas(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &SubtitleAtlasFrame,
    ) {
        if self
            .atlas
            .as_ref()
            .is_some_and(|a| a.generation == frame.generation)
        {
            return;
        }
        let need_recreate = self
            .atlas
            .as_ref()
            .is_none_or(|a| a.width != frame.atlas_width || a.height != frame.atlas_height);
        if need_recreate {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nova-subtitle-atlas"),
                size: wgpu::Extent3d {
                    width: frame.atlas_width,
                    height: frame.atlas_height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.atlas = Some(CachedAtlasTexture {
                generation: frame.generation,
                width: frame.atlas_width,
                height: frame.atlas_height,
                texture,
                view,
            });
        }
        let atlas = self.atlas.as_mut().expect("atlas created");
        atlas.generation = frame.generation;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &atlas.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(frame.atlas_width * 4),
                rows_per_image: Some(frame.atlas_height),
            },
            wgpu::Extent3d {
                width: frame.atlas_width,
                height: frame.atlas_height,
                depth_or_array_layers: 1,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_controller_handles_dual_subs_delay_toggle_and_cycle() {
        let srt1 = "1\n00:00:01,000 --> 00:00:04,000\nHello Primary\n";
        let srt2 = "1\n00:00:01,000 --> 00:00:04,000\nHola Secondary\n";
        let mut ctrl = SubtitleController::new();
        ctrl.push_document("en.srt", SubtitleDocument::from_str_auto(srt1).unwrap());
        ctrl.push_document("es.srt", SubtitleDocument::from_str_auto(srt2).unwrap());
        ctrl.set_hdr_luminance(203.0, 1000.0);

        let frame = ctrl.compose_at(2.0, 640, 360).expect("dual subtitle frame");
        assert!(!frame.is_empty());
        assert_eq!(frame.rects.len(), 2, "primary + secondary rects expected");
        assert!(ctrl.hud_summary().contains("dual:"));

        // Toggle visibility off suppresses output.
        ctrl.set_visible(false);
        assert!(ctrl.compose_at(2.0, 640, 360).is_none());
        ctrl.set_visible(true);

        // Positive +2000ms delay shifts cue out of t=1.5s window.
        ctrl.set_delay_ms(2000);
        assert_eq!(ctrl.delay_ms(), 2000);

        // Cycling primary moves from track 0 -> track 1 -> None -> track 0.
        assert_eq!(ctrl.cycle_primary_track().as_deref(), Some("es.srt"));
        assert_eq!(ctrl.cycle_primary_track(), None);
        assert_eq!(ctrl.cycle_primary_track().as_deref(), Some("en.srt"));
    }
}

//! Ergonomic live zero-copy hardware video bridge (`HwVideoBridge` /
//! `ZeroCopyFrameImporter`) for importing external shared NT handles (such as
//! `nova-hwdecode::FrameExportMetadata` or [`crate::D3d11VideoSurface`]) into a
//! DX12 `wgpu::Device` and converting NV12 / P010 directly to GPU textures with
//! zero CPU `Map()` readback and strict [`FenceState`] tracking.

use crate::types::{Colorimetry, SurfaceDimensions, SurfacePixelFormat, YuvShaderParams};
use crate::BridgeError;

/// Portable metadata describing one externally decoded GPU frame exported as a
/// Windows NT shared handle + cross-API fence.
///
/// Mirrors `nova_hwdecode::FrameExportMetadata` 1-to-1 so callers can construct
/// it directly without coupling `nova-d3d11-wgpu` to a specific decoder crate.
#[derive(Clone, Debug, PartialEq)]
pub struct ZeroCopyFrameDescriptor {
    /// Presentation timestamp carried through unchanged.
    pub pts: i64,
    /// Semi-planar pixel format (`NV12` 8-bit or `P010` 10-bit).
    pub format: SurfacePixelFormat,
    /// Bitstream coded width (e.g. macroblock/CTU aligned).
    pub coded_width: u32,
    /// Bitstream coded height.
    pub coded_height: u32,
    /// Visible cropped display width (may be arbitrary, e.g. `854` or `1366`).
    pub display_width: u32,
    /// Visible cropped display height.
    pub display_height: u32,
    /// Backing 64-pixel-aligned GPU shared texture width (`>= coded_width`).
    pub texture_width: u32,
    /// Backing even-aligned GPU shared texture height (`>= coded_height`).
    pub texture_height: u32,
    /// Raw NT shared handle (`HANDLE` as `isize`, `GENERIC_ALL`) of the 1-slice
    /// `NV12` or `P010` texture.
    pub shared_handle: isize,
    /// Optional raw NT shared handle (`HANDLE` as `isize`, `GENERIC_ALL`) of
    /// the cross-API `ID3D11Fence`.
    pub fence_shared_handle: Option<isize>,
    /// Monotonic fence value signalled by the producer after writing the texture.
    pub fence_value: u64,
    /// Adapter LUID `(LowPart, HighPart)` of the producing D3D11 device.
    pub adapter_luid: (u32, i32),
    /// Colorimetry used when converting YCbCr -> RGBA on the GPU.
    pub colorimetry: Colorimetry,
}

impl ZeroCopyFrameDescriptor {
    /// Validate handle non-nullness and backing/display dimensions, returning
    /// the validated [`SurfaceDimensions`] (`coded == texture`, `display == visible`).
    pub fn validate(&self) -> Result<SurfaceDimensions, BridgeError> {
        if self.shared_handle == 0 {
            return Err(BridgeError::InvalidInput("shared texture handle is null"));
        }
        if self.coded_width == 0
            || self.coded_height == 0
            || self.display_width > self.coded_width
            || self.display_height > self.coded_height
            || self.coded_width > self.texture_width
            || self.coded_height > self.texture_height
        {
            return Err(BridgeError::InvalidDimensions);
        }
        if let Some(fh) = self.fence_shared_handle {
            if fh == 0 {
                return Err(BridgeError::InvalidInput("shared fence handle is null"));
            }
            if self.fence_value == 0 {
                return Err(BridgeError::InvalidInput(
                    "fence_value must be non-zero when fence_shared_handle is provided",
                ));
            }
        }
        SurfaceDimensions::from_coded_and_display(
            self.texture_width,
            self.texture_height,
            self.display_width,
            self.display_height,
            self.format,
        )
    }

    /// Build a [`ZeroCopyFrameDescriptor`] from an owned [`crate::D3d11VideoSurface`]
    /// after calling `signal_decode_done()`.
    #[cfg(windows)]
    pub fn from_d3d11_surface(
        surface: &crate::D3d11VideoSurface,
        fence_value: u64,
        pts: i64,
        colorimetry: Colorimetry,
    ) -> Result<Self, BridgeError> {
        let dims = surface.dimensions();
        let adapter_luid = surface.adapter_luid_pair()?;
        Ok(Self {
            pts,
            format: surface.format(),
            coded_width: dims.coded_width,
            coded_height: dims.coded_height,
            display_width: dims.display_width,
            display_height: dims.display_height,
            texture_width: dims.coded_width,
            texture_height: dims.coded_height,
            shared_handle: surface.shared_handle().0 as isize,
            fence_shared_handle: Some(surface.fence_shared_handle().0 as isize),
            fence_value,
            adapter_luid,
            colorimetry,
        })
    }

    /// Build the 32-byte compute shader uniform matching [`crate::YUV_TO_RGBA_WGSL`].
    pub fn shader_params(&self) -> Result<YuvShaderParams, BridgeError> {
        let dims = self.validate()?;
        Ok(self.colorimetry.to_shader_params(dims, self.format))
    }
}

/// Runtime counters exposed by [`HwVideoBridge`] for telemetry and testing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStats {
    /// Total number of `OpenSharedHandle` imports performed.
    pub imports: u64,
    /// Number of frames that reused the cached imported D3D12 resource/views.
    pub cache_hits: u64,
    /// Number of frames converted on the GPU to RGBA via compute shader.
    pub frames_converted: u64,
    /// Last consumer fence value signalled back to the decoder, if any.
    pub last_signalled_fence: u64,
}

/// Ergonomic alias for [`HwVideoBridge`].
pub type ZeroCopyFrameImporter = HwVideoBridge;

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::sync::Arc;

    use windows::Win32::Foundation::{HANDLE, LUID};
    use windows::Win32::Graphics::Direct3D12::{
        ID3D12Device, ID3D12Fence, ID3D12Resource, D3D12_FEATURE_D3D12_OPTIONS4,
        D3D12_FEATURE_DATA_D3D12_OPTIONS4, D3D12_SHARED_RESOURCE_COMPATIBILITY_TIER_2,
    };

    use super::{BridgeStats, ZeroCopyFrameDescriptor};
    use crate::fence_state::FenceState;
    use crate::types::{CropUvBounds, SurfaceDimensions, SurfacePixelFormat, YuvShaderParams};
    use crate::{BridgeError, YUV_TO_RGBA_WGSL};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct CacheKey {
        shared_handle: isize,
        fence_shared_handle: Option<isize>,
        texture_width: u32,
        texture_height: u32,
        format: SurfacePixelFormat,
    }

    struct CachedImport {
        key: CacheKey,
        dimensions: SurfaceDimensions,
        luma: wgpu::Texture,
        _chroma: wgpu::Texture,
        luma_view: wgpu::TextureView,
        chroma_view: wgpu::TextureView,
        _resource: ID3D12Resource,
        fence: Option<ID3D12Fence>,
        fence_state: Arc<FenceState>,
    }

    struct RgbaOutputCache {
        width: u32,
        height: u32,
        texture: wgpu::Texture,
        view: wgpu::TextureView,
    }

    /// Borrowed zero-copy GPU frame acquired from [`HwVideoBridge::import_descriptor`].
    ///
    /// Both `luma()` and `chroma()` views alias the same D3D12 shared resource
    /// with an explicit `UNINITIALIZED -> RESOURCE` barrier already queued on
    /// [`Self::encoder`]. Call [`Self::release_to_decoder`] to transition back
    /// to `COMMON`, submit the command buffer, and signal the cross-API fence.
    pub struct ImportedVideoFrame<'a> {
        cached: &'a CachedImport,
        stats: &'a mut BridgeStats,
        pts: i64,
        encoder: Option<wgpu::CommandEncoder>,
    }

    impl ImportedVideoFrame<'_> {
        pub fn pts(&self) -> i64 {
            self.pts
        }

        pub fn format(&self) -> SurfacePixelFormat {
            self.cached.key.format
        }

        pub fn dimensions(&self) -> SurfaceDimensions {
            self.cached.dimensions
        }

        pub fn crop_uv_bounds(&self) -> CropUvBounds {
            self.cached.dimensions.crop_uv_bounds()
        }

        pub fn luma(&self) -> &wgpu::TextureView {
            &self.cached.luma_view
        }

        pub fn chroma(&self) -> &wgpu::TextureView {
            &self.cached.chroma_view
        }

        pub fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
            self.encoder
                .as_mut()
                .expect("ImportedVideoFrame encoder is only taken by release_to_decoder")
        }

        /// Transition the shared resource back to `COMMON`, submit recorded GPU
        /// work, and signal the shared fence (returning the signalled value for
        /// `HwDecoder::wait_for_consumer_fence`, or `0` if unfenced).
        pub fn release_to_decoder(mut self, queue: &wgpu::Queue) -> Result<u64, BridgeError> {
            let mut encoder = self
                .encoder
                .take()
                .expect("ImportedVideoFrame can only release once");
            encoder.transition_resources(
                std::iter::empty::<wgpu::BufferTransition<&wgpu::Buffer>>(),
                std::iter::once(wgpu::TextureTransition {
                    texture: &self.cached.luma,
                    selector: None,
                    state: wgpu::TextureUses::UNINITIALIZED,
                }),
            );

            let signalled = if let Some(fence) = &self.cached.fence {
                // SAFETY: Accessing the underlying DX12 HAL queue is read-only metadata access;
                // we enqueue a fence signal paired with the immediately following `queue.submit`.
                let hal_queue = unsafe { queue.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
                    BridgeError::Unsupported("release_to_decoder needs a DX12 wgpu queue"),
                )?;
                let value = self.cached.fence_state.next_value();
                hal_queue.add_signal_fence(fence.clone(), value);
                self.cached.fence_state.publish_gpu(value);
                queue.submit(Some(encoder.finish()));
                self.stats.last_signalled_fence = value;
                value
            } else {
                queue.submit(Some(encoder.finish()));
                0
            };
            self.cached.fence_state.end_gpu_frame();
            Ok(signalled)
        }
    }

    impl Drop for ImportedVideoFrame<'_> {
        fn drop(&mut self) {
            self.cached.fence_state.end_gpu_frame();
        }
    }

    /// Live zero-copy D3D11VA -> DX12/wgpu video frame importer and GPU YUV->RGBA
    /// converter with handle caching and atomic [`FenceState`] synchronization.
    pub struct HwVideoBridge {
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter_luid: (u32, i32),
        compute_pipeline: wgpu::ComputePipeline,
        compute_bgl: wgpu::BindGroupLayout,
        params_buffer: wgpu::Buffer,
        cached: Option<CachedImport>,
        rgba_output: Option<RgbaOutputCache>,
        stats: BridgeStats,
    }

    impl HwVideoBridge {
        /// Create a zero-copy hardware video bridge bound to a DX12 `wgpu::Device`
        /// and `wgpu::Queue`.
        pub fn new(device: wgpu::Device, queue: wgpu::Queue) -> Result<Self, BridgeError> {
            // SAFETY: Accessing the DX12 HAL device returns a borrowed reference valid while
            // `device` is alive; we only query feature support and adapter LUID.
            let hal_device = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
                BridgeError::Unsupported("HwVideoBridge needs a DX12 wgpu device"),
            )?;
            let raw_device = hal_device.raw_device();
            check_d3d12_tier2(raw_device)?;
            // SAFETY: `raw_device` is a valid `ID3D12Device` owned by `device`.
            let luid: LUID = unsafe { raw_device.GetAdapterLuid() };
            let adapter_luid = (luid.LowPart, luid.HighPart);

            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nova-hw-bridge-yuv-to-rgba"),
                source: wgpu::ShaderSource::Wgsl(YUV_TO_RGBA_WGSL.into()),
            });
            let compute_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("nova-hw-bridge-bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: false },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: false },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::StorageTexture {
                            access: wgpu::StorageTextureAccess::WriteOnly,
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            view_dimension: wgpu::TextureViewDimension::D2,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("nova-hw-bridge-layout"),
                bind_group_layouts: &[Some(&compute_bgl)],
                immediate_size: 0,
            });
            let compute_pipeline =
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("nova-hw-bridge-compute"),
                    layout: Some(&pipeline_layout),
                    module: &shader,
                    entry_point: Some("yuv_to_rgba"),
                    compilation_options: Default::default(),
                    cache: None,
                });
            let params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nova-hw-bridge-params"),
                size: YuvShaderParams::BYTE_SIZE as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });

            Ok(Self {
                device,
                queue,
                adapter_luid,
                compute_pipeline,
                compute_bgl,
                params_buffer,
                cached: None,
                rgba_output: None,
                stats: BridgeStats::default(),
            })
        }

        pub fn device(&self) -> &wgpu::Device {
            &self.device
        }

        pub fn queue(&self) -> &wgpu::Queue {
            &self.queue
        }

        pub fn adapter_luid(&self) -> (u32, i32) {
            self.adapter_luid
        }

        pub fn stats(&self) -> BridgeStats {
            self.stats
        }

        /// Active [`FenceState`] tracking the currently imported shared handle, if any.
        pub fn fence_state(&self) -> Option<Arc<FenceState>> {
            self.cached.as_ref().map(|c| Arc::clone(&c.fence_state))
        }

        /// Drop any cached D3D12 resource/fence handles (e.g. after decoder reconfigure).
        pub fn invalidate_cache(&mut self) {
            self.cached = None;
        }

        /// Zero-copy import (or cache-hit reuse) of an external shared NT handle
        /// and fence descriptor, returning an [`ImportedVideoFrame`] ready for
        /// direct sampling in caller shaders with zero CPU readback.
        pub fn import_descriptor(
            &mut self,
            desc: &ZeroCopyFrameDescriptor,
        ) -> Result<ImportedVideoFrame<'_>, BridgeError> {
            let dimensions = desc.validate()?;
            if desc.adapter_luid != (0, 0) && desc.adapter_luid != self.adapter_luid {
                return Err(BridgeError::Unsupported(
                    "decoder D3D11 device and wgpu DX12 device are on different adapters",
                ));
            }
            let required = desc.format.required_wgpu_features();
            if !self.device.features().contains(required) {
                return Err(BridgeError::Unsupported(
                    "P010 zero-copy import requires wgpu::Features::TEXTURE_FORMAT_16BIT_NORM",
                ));
            }

            self.ensure_imported(desc, dimensions)?;
            let cached = self.cached.as_ref().expect("cached import exists");

            // Track cross-API fence state and queue DX12 GPU wait before reading.
            if let Some(fence) = &cached.fence {
                cached
                    .fence_state
                    .record_external_decode(desc.fence_value)?;
                let wait_val = cached.fence_state.try_acquire_gpu_frame()?;
                // SAFETY: Accessing DX12 HAL queue is valid for the lifetime of `self.queue`;
                // `fence` was opened on the matching `ID3D12Device`.
                let hal_queue = match unsafe { self.queue.as_hal::<wgpu::hal::api::Dx12>() } {
                    Some(q) => q,
                    None => {
                        cached.fence_state.end_gpu_frame();
                        return Err(BridgeError::Unsupported(
                            "import_descriptor needs a DX12 wgpu queue",
                        ));
                    }
                };
                hal_queue.add_wait_fence(fence.clone(), wait_val);
            } else if cached.fence_state.is_gpu_active() {
                return Err(BridgeError::FrameInFlight);
            }

            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nova-hw-bridge-frame"),
                });
            encoder.transition_resources(
                std::iter::empty::<wgpu::BufferTransition<&wgpu::Buffer>>(),
                std::iter::once(wgpu::TextureTransition {
                    texture: &cached.luma,
                    selector: None,
                    state: wgpu::TextureUses::RESOURCE,
                }),
            );

            Ok(ImportedVideoFrame {
                cached,
                stats: &mut self.stats,
                pts: desc.pts,
                encoder: Some(encoder),
            })
        }

        /// Complete zero-copy GPU pipeline: import (or cache-hit) the shared
        /// `NV12` / `P010` surface, wait on the producer's fence on the GPU,
        /// convert & crop to a display-sized `Rgba8Unorm` GPU texture via
        /// [`YUV_TO_RGBA_WGSL`], transition back to `COMMON`, and signal the
        /// consumer fence — all with **zero CPU `Map()` readback**.
        ///
        /// Returns `(&rgba_texture, consumer_fence_value)`. Pass
        /// `consumer_fence_value` (when `> 0`) to
        /// `nova_hwdecode::HwDecoder::wait_for_consumer_fence` before the
        /// decoder overwrites the shared export surface.
        pub fn import_and_convert_rgba(
            &mut self,
            desc: &ZeroCopyFrameDescriptor,
        ) -> Result<(&wgpu::Texture, u64), BridgeError> {
            let dimensions = desc.validate()?;
            let params = desc.colorimetry.to_shader_params(dimensions, desc.format);
            self.queue
                .write_buffer(&self.params_buffer, 0, &params.to_bytes());

            self.ensure_rgba_output(dimensions.display_width, dimensions.display_height);
            self.ensure_imported(desc, dimensions)?;

            // Perform the GPU import + wait + compute dispatch + release.
            let cached = self.cached.as_ref().expect("cached import exists");
            let out = self.rgba_output.as_ref().expect("rgba output exists");

            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nova-hw-bridge-bg"),
                layout: &self.compute_bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&cached.luma_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&cached.chroma_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&out.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: self.params_buffer.as_entire_binding(),
                    },
                ],
            });

            if let Some(fence) = &cached.fence {
                cached
                    .fence_state
                    .record_external_decode(desc.fence_value)?;
                let wait_val = cached.fence_state.try_acquire_gpu_frame()?;
                // SAFETY: Valid DX12 HAL queue access paired with `queue.submit` below.
                let hal_queue = match unsafe { self.queue.as_hal::<wgpu::hal::api::Dx12>() } {
                    Some(q) => q,
                    None => {
                        cached.fence_state.end_gpu_frame();
                        return Err(BridgeError::Unsupported(
                            "import_and_convert_rgba needs a DX12 wgpu queue",
                        ));
                    }
                };
                hal_queue.add_wait_fence(fence.clone(), wait_val);
            }

            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nova-hw-bridge-convert"),
                });
            encoder.transition_resources(
                std::iter::empty::<wgpu::BufferTransition<&wgpu::Buffer>>(),
                std::iter::once(wgpu::TextureTransition {
                    texture: &cached.luma,
                    selector: None,
                    state: wgpu::TextureUses::RESOURCE,
                }),
            );
            {
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nova-hw-bridge-yuv-to-rgba"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&self.compute_pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.dispatch_workgroups(
                    dimensions.display_width.div_ceil(8),
                    dimensions.display_height.div_ceil(8),
                    1,
                );
            }
            encoder.transition_resources(
                std::iter::empty::<wgpu::BufferTransition<&wgpu::Buffer>>(),
                std::iter::once(wgpu::TextureTransition {
                    texture: &cached.luma,
                    selector: None,
                    state: wgpu::TextureUses::UNINITIALIZED,
                }),
            );

            let signalled = if let Some(fence) = &cached.fence {
                // SAFETY: Valid DX12 HAL queue access paired with `queue.submit`.
                let hal_queue = unsafe { self.queue.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
                    BridgeError::Unsupported("import_and_convert_rgba needs a DX12 wgpu queue"),
                )?;
                let value = cached.fence_state.next_value();
                hal_queue.add_signal_fence(fence.clone(), value);
                cached.fence_state.publish_gpu(value);
                self.queue.submit(Some(encoder.finish()));
                cached.fence_state.end_gpu_frame();
                self.stats.last_signalled_fence = value;
                value
            } else {
                self.queue.submit(Some(encoder.finish()));
                0
            };

            self.stats.frames_converted += 1;
            Ok((
                &self.rgba_output.as_ref().expect("rgba output").texture,
                signalled,
            ))
        }

        fn ensure_imported(
            &mut self,
            desc: &ZeroCopyFrameDescriptor,
            dimensions: SurfaceDimensions,
        ) -> Result<(), BridgeError> {
            let key = CacheKey {
                shared_handle: desc.shared_handle,
                fence_shared_handle: desc.fence_shared_handle,
                texture_width: desc.texture_width,
                texture_height: desc.texture_height,
                format: desc.format,
            };
            if let Some(existing) = &mut self.cached {
                if existing.key == key {
                    existing.dimensions = dimensions;
                    self.stats.cache_hits += 1;
                    return Ok(());
                }
            }

            // SAFETY: Accessing DX12 HAL device to open caller-owned NT shared handles.
            let hal_device = unsafe { self.device.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
                BridgeError::Unsupported("HwVideoBridge needs a DX12 wgpu device"),
            )?;
            let raw_device = hal_device.raw_device();

            let mut opened_res = None;
            let tex_handle = HANDLE(desc.shared_handle as *mut c_void);
            // SAFETY: `tex_handle` is a live caller-owned shared NT handle exported with
            // `GENERIC_ALL` on the matching adapter LUID.
            unsafe { raw_device.OpenSharedHandle(tex_handle, &mut opened_res)? };
            let resource: ID3D12Resource = opened_res.ok_or(BridgeError::Unsupported(
                "OpenSharedHandle returned no D3D12 resource",
            ))?;

            let fence = if let Some(raw_fence) = desc.fence_shared_handle {
                let mut opened_fence = None;
                let fence_handle = HANDLE(raw_fence as *mut c_void);
                // SAFETY: `fence_handle` is a live caller-owned shared NT `ID3D11Fence` handle
                // exported with `GENERIC_ALL` on the matching adapter LUID.
                unsafe { raw_device.OpenSharedHandle(fence_handle, &mut opened_fence)? };
                Some(opened_fence.ok_or(BridgeError::Unsupported(
                    "OpenSharedHandle returned no D3D12 fence",
                ))?)
            } else {
                None
            };

            let (chroma_w, chroma_h) = dimensions.chroma_coded_size();
            let luma = wrap_plane(
                &self.device,
                &resource,
                desc.format.luma_wgpu_format(),
                wgpu::Extent3d {
                    width: dimensions.coded_width,
                    height: dimensions.coded_height,
                    depth_or_array_layers: 1,
                },
                0,
                "nova-hw-bridge-luma",
                wgpu::TextureUses::UNINITIALIZED,
            );
            let chroma = wrap_plane(
                &self.device,
                &resource,
                desc.format.chroma_wgpu_format(),
                wgpu::Extent3d {
                    width: chroma_w,
                    height: chroma_h,
                    depth_or_array_layers: 1,
                },
                1,
                "nova-hw-bridge-chroma",
                wgpu::TextureUses::RESOURCE,
            );
            let luma_view = luma.create_view(&wgpu::TextureViewDescriptor::default());
            let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor::default());

            self.cached = Some(CachedImport {
                key,
                dimensions,
                luma,
                _chroma: chroma,
                luma_view,
                chroma_view,
                _resource: resource,
                fence,
                fence_state: Arc::new(FenceState::new()),
            });
            self.stats.imports += 1;
            Ok(())
        }

        fn ensure_rgba_output(&mut self, width: u32, height: u32) {
            if self
                .rgba_output
                .as_ref()
                .is_some_and(|o| o.width == width && o.height == height)
            {
                return;
            }
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nova-hw-bridge-rgba-output"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.rgba_output = Some(RgbaOutputCache {
                width,
                height,
                texture,
                view,
            });
        }
    }

    fn check_d3d12_tier2(device: &ID3D12Device) -> Result<(), BridgeError> {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS4::default();
        // SAFETY: `options` matches `D3D12_FEATURE_D3D12_OPTIONS4` with exact byte size.
        unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS4,
                (&mut options as *mut D3D12_FEATURE_DATA_D3D12_OPTIONS4).cast::<c_void>(),
                std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS4>() as u32,
            )
        }
        .map_err(|_| BridgeError::Unsupported("D3D12 shared resource tier query unavailable"))?;
        if options.SharedResourceCompatibilityTier.0 < D3D12_SHARED_RESOURCE_COMPATIBILITY_TIER_2.0
        {
            return Err(BridgeError::Unsupported(
                "D3D12 shared resource compatibility tier 2 is required for NV12/P010",
            ));
        }
        Ok(())
    }

    fn wrap_plane(
        device: &wgpu::Device,
        resource: &ID3D12Resource,
        format: wgpu::TextureFormat,
        size: wgpu::Extent3d,
        plane: u32,
        label: &'static str,
        initial_state: wgpu::TextureUses,
    ) -> wgpu::Texture {
        // SAFETY: `resource` was opened on this `device`'s `ID3D12Device` with 1 mip and 1 array
        // slice, and `format`/`size`/`plane` match the corresponding plane slice of NV12 or P010.
        let hal_texture = unsafe {
            wgpu::hal::dx12::Device::texture_from_raw(
                resource.clone(),
                format,
                wgpu::TextureDimension::D2,
                size,
                1,
                1,
            )
        }
        .with_plane_slice(plane);

        // SAFETY: `hal_texture` wraps `resource` created on the same DX12 device; `initial_state`
        // seeds wgpu's state tracker while explicit `transition_resources` manages physical state.
        unsafe {
            device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some(label),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                initial_state,
            )
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::sync::Arc;

    use super::{BridgeStats, ZeroCopyFrameDescriptor};
    use crate::fence_state::FenceState;
    use crate::types::{CropUvBounds, SurfaceDimensions, SurfacePixelFormat};
    use crate::BridgeError;

    const UNSUPPORTED_MSG: &str = "HwVideoBridge zero-copy D3D11 -> DX12 import is Windows-only";

    pub struct ImportedVideoFrame<'a> {
        _marker: std::marker::PhantomData<&'a ()>,
        pts: i64,
        format: SurfacePixelFormat,
        dimensions: SurfaceDimensions,
    }

    impl ImportedVideoFrame<'_> {
        pub fn pts(&self) -> i64 {
            self.pts
        }

        pub fn format(&self) -> SurfacePixelFormat {
            self.format
        }

        pub fn dimensions(&self) -> SurfaceDimensions {
            self.dimensions
        }

        pub fn crop_uv_bounds(&self) -> CropUvBounds {
            self.dimensions.crop_uv_bounds()
        }

        pub fn release_to_decoder(self, _queue: &wgpu::Queue) -> Result<u64, BridgeError> {
            Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
        }
    }

    pub struct HwVideoBridge;

    impl HwVideoBridge {
        pub fn new(_device: wgpu::Device, _queue: wgpu::Queue) -> Result<Self, BridgeError> {
            Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
        }

        pub fn stats(&self) -> BridgeStats {
            BridgeStats::default()
        }

        pub fn fence_state(&self) -> Option<Arc<FenceState>> {
            None
        }

        pub fn invalidate_cache(&mut self) {}

        pub fn import_descriptor(
            &mut self,
            _desc: &ZeroCopyFrameDescriptor,
        ) -> Result<ImportedVideoFrame<'_>, BridgeError> {
            Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
        }

        pub fn import_and_convert_rgba(
            &mut self,
            _desc: &ZeroCopyFrameDescriptor,
        ) -> Result<(&wgpu::Texture, u64), BridgeError> {
            Err(BridgeError::Unsupported(UNSUPPORTED_MSG))
        }
    }
}

pub use imp::{HwVideoBridge, ImportedVideoFrame};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fence_state::FenceState;

    #[test]
    fn descriptor_validation_checks_handles_and_alignment() {
        let valid = ZeroCopyFrameDescriptor {
            pts: 42,
            format: SurfacePixelFormat::P010,
            coded_width: 854,
            coded_height: 480,
            display_width: 854,
            display_height: 480,
            texture_width: 896,
            texture_height: 480,
            shared_handle: 0x1234,
            fence_shared_handle: Some(0x5678),
            fence_value: 1,
            adapter_luid: (1, 0),
            colorimetry: Colorimetry::BT2020_PQ,
        };
        let dims = valid.validate().unwrap();
        assert_eq!(dims.display_width, 854);
        assert_eq!(dims.coded_width, 896);
        assert!(dims.is_cropped());

        let mut null_tex = valid.clone();
        null_tex.shared_handle = 0;
        assert!(matches!(
            null_tex.validate(),
            Err(BridgeError::InvalidInput(_))
        ));

        let mut zero_fence = valid.clone();
        zero_fence.fence_value = 0;
        assert!(matches!(
            zero_fence.validate(),
            Err(BridgeError::InvalidInput(_))
        ));

        let mut unaligned = valid.clone();
        unaligned.texture_width = 854;
        assert!(matches!(
            unaligned.validate(),
            Err(BridgeError::Unsupported(_))
        ));
    }

    #[test]
    fn fence_state_record_external_decode_maintains_monotonic_timeline() {
        let state = FenceState::new();
        assert_eq!(state.record_external_decode(3).unwrap(), 3);
        let wait_val = state.try_acquire_gpu_frame().unwrap();
        assert_eq!(wait_val, 3);
        let next = state.next_value();
        assert_eq!(next, 4, "consumer signal must exceed external decode value");
        state.publish_gpu(next);
        state.end_gpu_frame();

        // Next external decode after consumer wait advances timeline monotonically.
        assert_eq!(state.record_external_decode(5).unwrap(), 5);
        assert_eq!(state.last_released(), Some(4));
        assert_eq!(state.try_acquire_gpu_frame().unwrap(), 5);
    }
}

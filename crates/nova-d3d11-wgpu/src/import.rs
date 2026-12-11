//! Zero-copy D3D11 shared NT handle -> DX12 `wgpu` bi-planar texture import
//! supporting both 8-bit `NV12` (`R8Unorm` / `Rg8Unorm`) and 10-bit `P010`
//! (`R16Unorm` / `Rg16Unorm`) with explicit cross-API fence synchronization.

use std::ffi::c_void;
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D12::{
    ID3D12Device, ID3D12Fence, ID3D12Resource, D3D12_FEATURE_D3D12_OPTIONS4,
    D3D12_FEATURE_DATA_D3D12_OPTIONS4, D3D12_SHARED_RESOURCE_COMPATIBILITY_TIER_2,
};

use crate::d3d11::{D3d11Nv12Texture, D3d11VideoSurface};
use crate::fence_state::FenceState;
use crate::types::{CropUvBounds, SurfaceDimensions, SurfacePixelFormat};
use crate::BridgeError;

/// The two single-plane wgpu textures that alias one D3D11 `NV12` or `P010`
/// allocation.
///
/// Luma and chroma wrap the same `ID3D12Resource`; wgpu's state tracker sees
/// two independent textures. The aliasing contract is enforced by
/// [`Self::wait_on_gpu`]/[`VideoFrame::release_to_decoder`] (and by
/// [`Self::sample_frame`], which combines them): both planes are handed out
/// only from one [`VideoFrame`], the frame owns the only command encoder, and
/// `release_to_decoder` is the only method that submits it.
pub struct VideoPlanes {
    format: SurfacePixelFormat,
    dimensions: SurfaceDimensions,
    luma: wgpu::Texture,
    _chroma: wgpu::Texture,
    luma_view: wgpu::TextureView,
    chroma_view: wgpu::TextureView,
    // Keeps the D3D12 import alive independently of wgpu's internal references.
    _resource: ID3D12Resource,
    fence: ID3D12Fence,
    fence_state: Arc<FenceState>,
    // Dropped last: the wgpu device outlives every texture and view above.
    device: wgpu::Device,
}

/// One submission's access to both aliased planes.
///
/// Created by [`VideoPlanes::wait_on_gpu`]; the decode fence wait and the
/// `COMMON -> shader-resource` transition are already queued on wgpu's next
/// submission. [`Self::encoder`] is the only encoder for this frame. Consume it
/// with [`Self::release_to_decoder`] to transition the allocation back to
/// `COMMON`, submit, and signal the GPU fence for the decoder.
pub struct VideoFrame<'a> {
    planes: &'a VideoPlanes,
    encoder: Option<wgpu::CommandEncoder>,
}

/// Backwards-compatible alias for [`VideoPlanes`].
pub type Nv12Planes = VideoPlanes;

/// Backwards-compatible alias for [`VideoFrame`].
pub type Nv12Frame<'a> = VideoFrame<'a>;

impl VideoFrame<'_> {
    /// Pixel format (`NV12` or `P010`).
    pub fn format(&self) -> SurfacePixelFormat {
        self.planes.format
    }

    /// Coded and visible display dimensions of this frame.
    pub fn dimensions(&self) -> SurfaceDimensions {
        self.planes.dimensions
    }

    /// Luma plane view (`R8Unorm` for NV12, `R16Unorm` for P010; full coded resolution).
    pub fn luma(&self) -> &wgpu::TextureView {
        &self.planes.luma_view
    }

    /// Chroma plane view (`Rg8Unorm` for NV12, `Rg16Unorm` for P010; half coded resolution).
    pub fn chroma(&self) -> &wgpu::TextureView {
        &self.planes.chroma_view
    }

    /// The single command encoder for this frame. Record all work that samples
    /// either plane here; `release_to_decoder` submits it exactly once.
    pub fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.encoder
            .as_mut()
            .expect("VideoFrame encoder is only taken by release_to_decoder")
    }

    fn encode<R>(
        &mut self,
        record: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::TextureView, &wgpu::TextureView) -> R,
    ) -> R {
        let planes = self.planes;
        record(self.encoder(), &planes.luma_view, &planes.chroma_view)
    }

    /// Transition the shared allocation back to `COMMON` (`TextureUses::
    /// UNINITIALIZED` in wgpu terms), submit this frame's single command
    /// buffer, and signal the shared fence after the submit.
    pub fn release_to_decoder(mut self, queue: &wgpu::Queue) -> Result<(), BridgeError> {
        let mut encoder = self
            .encoder
            .take()
            .expect("VideoFrame can only release once");
        encoder.transition_resources(
            std::iter::empty::<wgpu::BufferTransition<&wgpu::Buffer>>(),
            std::iter::once(wgpu::TextureTransition {
                texture: &self.planes.luma,
                selector: None,
                state: wgpu::TextureUses::UNINITIALIZED,
            }),
        );

        // SAFETY: Accessing the underlying DX12 HAL queue is read-only metadata access; we only
        // enqueue a fence signal paired with the immediately following `queue.submit`.
        let hal_queue = unsafe { queue.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
            BridgeError::Unsupported("release_to_decoder needs a DX12 wgpu queue"),
        )?;
        let value = self.planes.fence_state.next_value();
        hal_queue.add_signal_fence(self.planes.fence.clone(), value);
        // Publish before submit so the decoder may queue its D3D11 wait now.
        self.planes.fence_state.publish_gpu(value);
        queue.submit(Some(encoder.finish()));
        self.planes.fence_state.end_gpu_frame();
        Ok(())
    }
}

impl Drop for VideoFrame<'_> {
    fn drop(&mut self) {
        // Dropping without release drops the encoder without submitting; the
        // allocation stays in COMMON and the next frame may start.
        self.planes.fence_state.end_gpu_frame();
    }
}

impl VideoPlanes {
    /// Pixel format (`NV12` or `P010`).
    pub fn format(&self) -> SurfacePixelFormat {
        self.format
    }

    /// Coded and display dimensions.
    pub fn dimensions(&self) -> SurfaceDimensions {
        self.dimensions
    }

    /// Visible display width.
    pub fn display_width(&self) -> u32 {
        self.dimensions.display_width
    }

    /// Visible display height.
    pub fn display_height(&self) -> u32 {
        self.dimensions.display_height
    }

    /// GPU-allocated coded width.
    pub fn coded_width(&self) -> u32 {
        self.dimensions.coded_width
    }

    /// GPU-allocated coded height.
    pub fn coded_height(&self) -> u32 {
        self.dimensions.coded_height
    }

    /// Normalized UV crop bounds for bilinear sampling shaders.
    pub fn crop_uv_bounds(&self) -> CropUvBounds {
        self.dimensions.crop_uv_bounds()
    }

    /// Wait for the decoder's latest `signal_decode_done` on wgpu's next
    /// submission and return this frame's single encoder.
    ///
    /// Only one frame may be active at a time; a second call before
    /// [`VideoFrame::release_to_decoder`] fails with [`BridgeError::FrameInFlight`].
    pub fn wait_on_gpu(&self, queue: &wgpu::Queue) -> Result<VideoFrame<'_>, BridgeError> {
        let decode = self.fence_state.try_acquire_gpu_frame()?;
        match self.begin_frame(queue, decode) {
            Ok(frame) => Ok(frame),
            Err(error) => {
                self.fence_state.end_gpu_frame();
                Err(error)
            }
        }
    }

    fn begin_frame(&self, queue: &wgpu::Queue, decode: u64) -> Result<VideoFrame<'_>, BridgeError> {
        // SAFETY: Accessing the underlying DX12 HAL queue is valid for the lifetime of `queue`; we
        // enqueue a GPU wait on the shared fence value already signalled by D3D11.
        let hal_queue = unsafe { queue.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
            BridgeError::Unsupported("wait_on_gpu needs a DX12 wgpu queue"),
        )?;
        hal_queue.add_wait_fence(self.fence.clone(), decode);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("nova-d3d11-video-frame"),
            });
        // Explicit transition before sampling. The hal expands the luma
        // wrapper's full-resource barrier to every subresource, including
        // plane 1, so chroma is never promoted implicitly.
        encoder.transition_resources(
            std::iter::empty::<wgpu::BufferTransition<&wgpu::Buffer>>(),
            std::iter::once(wgpu::TextureTransition {
                texture: &self.luma,
                selector: None,
                state: wgpu::TextureUses::RESOURCE,
            }),
        );
        Ok(VideoFrame {
            planes: self,
            encoder: Some(encoder),
        })
    }

    /// Record one submission that samples both planes and release the surface
    /// back to the decoder.
    pub fn sample_frame<R>(
        &self,
        queue: &wgpu::Queue,
        record: impl FnOnce(&mut wgpu::CommandEncoder, &wgpu::TextureView, &wgpu::TextureView) -> R,
    ) -> Result<R, BridgeError> {
        let mut frame = self.wait_on_gpu(queue)?;
        let result = frame.encode(record);
        frame.release_to_decoder(queue)?;
        Ok(result)
    }
}

/// Import a D3D11 `NV12` or `P010` shared video surface into a **DX12-backend**
/// `wgpu::Device` with zero CPU readback or pixel copies.
///
/// For `P010` surfaces, the `wgpu::Device` must have been requested with
/// [`wgpu::Features::TEXTURE_FORMAT_16BIT_NORM`].
pub fn import_surface(
    device: &wgpu::Device,
    source: &D3d11VideoSurface,
) -> Result<VideoPlanes, BridgeError> {
    let format = source.format();
    let required = format.required_wgpu_features();
    if !device.features().contains(required) {
        return Err(BridgeError::Unsupported(
            "P010 zero-copy import requires wgpu::Features::TEXTURE_FORMAT_16BIT_NORM",
        ));
    }

    // SAFETY: Accessing the DX12 HAL device returns a borrowed reference valid while `device` is
    // alive; we only query capabilities, compare adapter LUIDs, and open shared NT handles.
    let hal_device = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
        BridgeError::Unsupported("import_surface needs a DX12 wgpu device"),
    )?;
    let raw_device = hal_device.raw_device();
    check_d3d12_capabilities(raw_device)?;
    // SAFETY: `raw_device` is a valid `ID3D12Device` owned by `device`.
    if unsafe { raw_device.GetAdapterLuid() } != source.adapter_luid()? {
        return Err(BridgeError::Unsupported(
            "D3D11 device and wgpu device are on different adapters",
        ));
    }

    let mut opened = None;
    // SAFETY: `source.shared_handle()` is a live NT shared handle exported with `GENERIC_ALL`
    // from a tier-2-compatible D3D11 NV12/P010 texture on the same adapter LUID.
    unsafe { raw_device.OpenSharedHandle(source.shared_handle(), &mut opened)? };
    let resource: ID3D12Resource = opened.ok_or(BridgeError::Unsupported(
        "OpenSharedHandle returned no resource",
    ))?;
    let fence = source.open_d3d12_fence(raw_device)?;

    let dimensions = source.dimensions();
    let (chroma_w, chroma_h) = dimensions.chroma_coded_size();
    let (luma_label, chroma_label, luma_view_label, chroma_view_label) = match format {
        SurfacePixelFormat::Nv12 => (
            "nova-d3d11-nv12-luma",
            "nova-d3d11-nv12-chroma",
            "nova-d3d11-nv12-luma-view",
            "nova-d3d11-nv12-chroma-view",
        ),
        SurfacePixelFormat::P010 => (
            "nova-d3d11-p010-luma",
            "nova-d3d11-p010-chroma",
            "nova-d3d11-p010-luma-view",
            "nova-d3d11-p010-chroma-view",
        ),
    };

    let luma = wrap_plane(
        device,
        &resource,
        format.luma_wgpu_format(),
        wgpu::Extent3d {
            width: dimensions.coded_width,
            height: dimensions.coded_height,
            depth_or_array_layers: 1,
        },
        0,
        luma_label,
        // Owned by the frame's explicit transition_resources calls.
        wgpu::TextureUses::UNINITIALIZED,
    );
    let chroma = wrap_plane(
        device,
        &resource,
        format.chroma_wgpu_format(),
        wgpu::Extent3d {
            width: chroma_w,
            height: chroma_h,
            depth_or_array_layers: 1,
        },
        1,
        chroma_label,
        // Pinned at RESOURCE: the luma wrapper's all-subresource barrier
        // covers plane 1, and a second barrier from this wrapper would conflict.
        wgpu::TextureUses::RESOURCE,
    );

    let luma_view = luma.create_view(&wgpu::TextureViewDescriptor {
        label: Some(luma_view_label),
        ..Default::default()
    });
    let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor {
        label: Some(chroma_view_label),
        ..Default::default()
    });

    Ok(VideoPlanes {
        format,
        dimensions,
        device: device.clone(),
        luma,
        _chroma: chroma,
        luma_view,
        chroma_view,
        _resource: resource,
        fence,
        fence_state: source.fence_state(),
    })
}

/// Import a D3D11 NV12 texture into a **DX12-backend** wgpu device with no CPU
/// readback or pixel copy.
///
/// Backwards-compatible convenience wrapper around [`import_surface`].
pub fn import_nv12(
    device: &wgpu::Device,
    source: &D3d11Nv12Texture,
) -> Result<Nv12Planes, BridgeError> {
    import_surface(device, source.as_surface())
}

fn check_d3d12_capabilities(device: &ID3D12Device) -> Result<(), BridgeError> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS4::default();
    // SAFETY: `options` matches `D3D12_FEATURE_D3D12_OPTIONS4` and `size_of_val(&options)` is exact.
    unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS4,
            &mut options as *mut _ as *mut c_void,
            size_of_val(&options) as u32,
        )
    }
    .map_err(|_| BridgeError::Unsupported("D3D12 shared resource tier query is unavailable"))?;
    if options.SharedResourceCompatibilityTier.0 < D3D12_SHARED_RESOURCE_COMPATIBILITY_TIER_2.0 {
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
    // SAFETY: `resource` was opened on this `device`'s `ID3D12Device`, has 1 mip and 1 array
    // layer, and `format`/`size`/`plane` match the corresponding plane slice of the DXGI
    // multi-planar surface (`NV12` or `P010`).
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

    // SAFETY: `hal_texture` wraps `resource` created on the same DX12 device with matching
    // descriptor. `initial_state` seeds wgpu's barrier tracker; the frame's luma all-subresource
    // transition establishes the physical state for both planes before any view is exposed.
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

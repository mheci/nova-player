use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D12::{
    ID3D12Device, ID3D12Fence, ID3D12Resource, D3D12_FEATURE_D3D12_OPTIONS4,
    D3D12_FEATURE_DATA_D3D12_OPTIONS4, D3D12_SHARED_RESOURCE_COMPATIBILITY_TIER_2,
};

use crate::fence::FenceState;
use crate::{BridgeError, D3d11Nv12Texture};

/// The two single-plane wgpu textures that alias one D3D11 NV12 allocation.
///
/// Luma and chroma wrap the same `ID3D12Resource`; wgpu's state tracker sees
/// two independent textures. The aliasing contract is enforced by
/// [`Self::wait_on_gpu`]/[`Nv12Frame::release_to_decoder`] (and by
/// [`Self::sample_frame`], which combines them): both planes are handed out
/// only from one [`Nv12Frame`], the frame owns the only command encoder, and
/// `release_to_decoder` is the only method that submits it. Do not create a
/// second submission (or a second frame) while a frame is active.
pub struct Nv12Planes {
    luma: wgpu::Texture,
    _chroma: wgpu::Texture,
    luma_view: wgpu::TextureView,
    chroma_view: wgpu::TextureView,
    // Keeps the D3D12 import alive independently of wgpu's internal references.
    _resource: ID3D12Resource,
    fence: ID3D12Fence,
    fence_state: Arc<FenceState>,
    frame_active: AtomicBool,
    // Dropped last: the wgpu device outlives every texture and view above.
    device: wgpu::Device,
}

/// One submission's access to both aliased planes.
///
/// Created by [`Nv12Planes::wait_on_gpu`]; the decode fence wait and the
/// COMMON -> shader-resource transition are already queued on wgpu's next
/// submission. [`Self::encoder`] is the only encoder for this frame. Consume it
/// with [`Self::release_to_decoder`] to transition the allocation back to
/// COMMON, submit, and signal the GPU fence for the decoder.
pub struct Nv12Frame<'a> {
    planes: &'a Nv12Planes,
    encoder: Option<wgpu::CommandEncoder>,
}

impl Nv12Frame<'_> {
    /// Luma plane view (`R8Unorm`, full resolution).
    pub fn luma(&self) -> &wgpu::TextureView {
        &self.planes.luma_view
    }

    /// Chroma plane view (`Rg8Unorm`, half resolution, interleaved Cb/Cr).
    pub fn chroma(&self) -> &wgpu::TextureView {
        &self.planes.chroma_view
    }

    /// The single command encoder for this frame. Record all work that samples
    /// either plane here; `release_to_decoder` submits it exactly once.
    pub fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.encoder
            .as_mut()
            .expect("Nv12Frame encoder is only taken by release_to_decoder")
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
    ///
    /// `transition_resources` on the luma wrapper emits a full-resource
    /// (all-subresource) D3D12 barrier, so subresource 1 (chroma) is
    /// transitioned in the same barrier as subresource 0. The chroma wrapper is
    /// pinned at `RESOURCE` at import time so wgpu never emits a second,
    /// conflicting barrier for the same allocation.
    pub fn release_to_decoder(mut self, queue: &wgpu::Queue) -> Result<(), BridgeError> {
        let mut encoder = self
            .encoder
            .take()
            .expect("Nv12Frame can only release once");
        encoder.transition_resources(
            std::iter::empty::<wgpu::BufferTransition<&wgpu::Buffer>>(),
            std::iter::once(wgpu::TextureTransition {
                texture: &self.planes.luma,
                selector: None,
                state: wgpu::TextureUses::UNINITIALIZED,
            }),
        );

        let hal_queue = unsafe { queue.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
            BridgeError::Unsupported("release_to_decoder needs a DX12 wgpu queue"),
        )?;
        let value = self.planes.fence_state.next_value();
        hal_queue.add_signal_fence(self.planes.fence.clone(), value);
        // Publish before submit so the decoder may queue its D3D11 wait now.
        self.planes.fence_state.publish_gpu(value);
        queue.submit(Some(encoder.finish()));
        self.planes.fence_state.end_gpu_frame();
        self.planes.frame_active.store(false, Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for Nv12Frame<'_> {
    fn drop(&mut self) {
        // Dropping without release drops the encoder without submitting; the
        // allocation stays in COMMON and the next frame may start.
        self.planes.fence_state.end_gpu_frame();
        self.planes.frame_active.store(false, Ordering::SeqCst);
    }
}

impl Nv12Planes {
    /// Wait for the decoder's latest [`D3d11Nv12Texture::signal_decode_done`]
    /// on wgpu's next submission and return this frame's single encoder.
    ///
    /// Only one frame may be active at a time; a second call before
    /// [`Nv12Frame::release_to_decoder`] fails with [`BridgeError::FrameInFlight`].
    pub fn wait_on_gpu(&self, queue: &wgpu::Queue) -> Result<Nv12Frame<'_>, BridgeError> {
        if self
            .frame_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(BridgeError::FrameInFlight);
        }
        self.fence_state.begin_gpu_frame();
        match self.begin_frame(queue) {
            Ok(frame) => Ok(frame),
            Err(error) => {
                self.fence_state.end_gpu_frame();
                self.frame_active.store(false, Ordering::SeqCst);
                Err(error)
            }
        }
    }

    fn begin_frame(&self, queue: &wgpu::Queue) -> Result<Nv12Frame<'_>, BridgeError> {
        let decode = self
            .fence_state
            .last_decode()
            .ok_or(BridgeError::OutOfOrder(
                "decoder has not signalled a completed copy",
            ))?;
        let hal_queue = unsafe { queue.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
            BridgeError::Unsupported("wait_on_gpu needs a DX12 wgpu queue"),
        )?;
        hal_queue.add_wait_fence(self.fence.clone(), decode);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("nova-d3d11-nv12-frame"),
            });
        // Explicit transition before sampling. The hal expands the luma
        // wrapper's full-resource barrier to every NV12 subresource, including
        // plane 1, so chroma is never promoted implicitly.
        encoder.transition_resources(
            std::iter::empty::<wgpu::BufferTransition<&wgpu::Buffer>>(),
            std::iter::once(wgpu::TextureTransition {
                texture: &self.luma,
                selector: None,
                state: wgpu::TextureUses::RESOURCE,
            }),
        );
        Ok(Nv12Frame {
            planes: self,
            encoder: Some(encoder),
        })
    }

    /// Record one submission that samples both planes and release the surface
    /// back to the decoder. This is the enforced path: the wait, the encoder,
    /// the COMMON transition and the GPU signal all belong to one frame.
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

/// Import a D3D11 NV12 texture into a **DX12-backend** wgpu device with no CPU
/// readback or pixel copy.
///
/// Gates: the D3D12 device must report shared-resource compatibility tier 2
/// (NV12) and must be on the same LUID as the D3D11 device. The D3D11 side must
/// report `ExtendedNV12SharedTextureSupported` and shared-resource tier 2.
///
/// The D3D12 device opens the shared NT handle (`OpenSharedHandle`). The same
/// `ID3D12Resource` is then wrapped twice with `texture_from_raw`: plane 0 as
/// `R8Unorm` at full resolution, plane 1 as `Rg8Unorm` at half resolution.
/// `with_plane_slice(0/1)` pins `D3D12_TEX2D_SRV::PlaneSlice` on the views wgpu
/// creates, and also pins the plane used by copies.
pub fn import_nv12(
    device: &wgpu::Device,
    source: &D3d11Nv12Texture,
) -> Result<Nv12Planes, BridgeError> {
    let hal_device = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.ok_or(
        BridgeError::Unsupported("import_nv12 needs a DX12 wgpu device"),
    )?;
    let raw_device = hal_device.raw_device();
    check_d3d12_capabilities(raw_device)?;
    if unsafe { raw_device.GetAdapterLuid() } != source.adapter_luid()? {
        return Err(BridgeError::Unsupported(
            "D3D11 device and wgpu device are on different adapters",
        ));
    }

    let mut opened = None;
    unsafe { raw_device.OpenSharedHandle(source.shared_handle(), &mut opened)? };
    let resource: ID3D12Resource = opened.ok_or(BridgeError::Unsupported(
        "OpenSharedHandle returned no resource",
    ))?;
    let fence = source.open_d3d12_fence(raw_device)?;

    let width = source.width();
    let height = source.height();
    let luma = wrap_plane(
        device,
        &resource,
        wgpu::TextureFormat::R8Unorm,
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        0,
        "nova-d3d11-nv12-luma",
        // Owned by the frame's explicit transition_resources calls.
        wgpu::TextureUses::UNINITIALIZED,
    );
    let chroma = wrap_plane(
        device,
        &resource,
        wgpu::TextureFormat::Rg8Unorm,
        wgpu::Extent3d {
            width: width / 2,
            height: height / 2,
            depth_or_array_layers: 1,
        },
        1,
        "nova-d3d11-nv12-chroma",
        // Pinned at RESOURCE: the luma wrapper's all-subresource barrier
        // covers plane 1, and a second barrier from this wrapper would conflict.
        wgpu::TextureUses::RESOURCE,
    );

    let luma_view = luma.create_view(&wgpu::TextureViewDescriptor {
        label: Some("nova-d3d11-nv12-luma-view"),
        ..Default::default()
    });
    let chroma_view = chroma.create_view(&wgpu::TextureViewDescriptor {
        label: Some("nova-d3d11-nv12-chroma-view"),
        ..Default::default()
    });

    Ok(Nv12Planes {
        device: device.clone(),
        luma,
        _chroma: chroma,
        luma_view,
        chroma_view,
        _resource: resource,
        fence,
        fence_state: source.fence_state(),
        frame_active: AtomicBool::new(false),
    })
}

fn check_d3d12_capabilities(device: &ID3D12Device) -> Result<(), BridgeError> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS4::default();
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
            "D3D12 shared resource compatibility tier 2 is required for NV12",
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

    // SAFETY: the resource comes from this device's D3D12 device and the wgpu
    // descriptor matches the wrapped resource. `initial_state` seeds wgpu's
    // barrier tracker; the frame's luma all-subresource transition establishes
    // the physical state for both planes before any view is exposed.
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

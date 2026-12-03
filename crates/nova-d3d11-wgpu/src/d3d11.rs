use std::ffi::c_void;
use std::ptr;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Device1, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoDevice, D3D11_BIND_DECODER, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_FEATURE_D3D11_OPTIONS, D3D11_FEATURE_D3D11_OPTIONS4, D3D11_FEATURE_D3D11_OPTIONS5,
    D3D11_FEATURE_DATA_D3D11_OPTIONS, D3D11_FEATURE_DATA_D3D11_OPTIONS4,
    D3D11_FEATURE_DATA_D3D11_OPTIONS5, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION,
    D3D11_SHARED_RESOURCE_TIER_2, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice, IDXGIResource1};

use crate::fence::{D3d11Fence, FenceState};
use crate::BridgeError;

/// An NV12 D3D11 texture with an NT shared handle, ready for zero-copy import.
///
/// The texture is created with `D3D11_BIND_DECODER` so an `ID3D11VideoDecoder`
/// can write into it: create an `ID3D11VideoDecoderOutputView` for this texture
/// and pass it to `ID3D11VideoContext::DecoderBeginFrame`. Sharing requires
/// `D3D11_SHARED_RESOURCE_TIER_2` and
/// `D3D11_FEATURE_DATA_D3D11_OPTIONS4::ExtendedNV12SharedTextureSupported`.
///
/// `D3D11_RESOURCE_MISC_SHARED_NTHANDLE` gives a real NT handle via
/// `IDXGIResource1::CreateSharedHandle`; `D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX`
/// is deliberately *not* set because it is mutually exclusive with `SHARED`.
///
/// Synchronization is part of the API: after the decoder copy call
/// [`Self::signal_decode_done`]; before the decoder writes the surface again
/// call [`Self::wait_for_gpu`]. [`crate::Nv12Planes::wait_on_gpu`] consumes the
/// decode signal and [`crate::Nv12Frame::release_to_decoder`] publishes the GPU
/// signal.
pub struct D3d11Nv12Texture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    handle: HANDLE,
    fence: D3d11Fence,
    width: u32,
    height: u32,
}

impl D3d11Nv12Texture {
    /// Create a shareable NV12 texture with its own `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`
    /// device. Width must be a multiple of 64 and height must be even.
    pub fn new(width: u32, height: u32) -> Result<Self, BridgeError> {
        validate_dimensions(width, height)?;
        let (device, context) = create_device()?;
        let texture = create_shareable_texture(&device, width, height)?;
        Self::from_texture(&device, &context, texture)
    }

    /// Wrap a caller-owned NV12 texture. The texture must have been created
    /// with `D3D11_RESOURCE_MISC_SHARED_NTHANDLE`, its width must be a multiple
    /// of 64, and the device must have been created with
    /// `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` so a decoder can write into it. The
    /// bridge keeps its own reference; the allocation is not copied.
    pub fn from_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: ID3D11Texture2D,
    ) -> Result<Self, BridgeError> {
        if device.cast::<ID3D11VideoDevice>().is_err() {
            return Err(BridgeError::Unsupported(
                "D3D11 device must be created with D3D11_CREATE_DEVICE_VIDEO_SUPPORT",
            ));
        }
        check_capabilities(device)?;

        let desc = texture_desc(&texture);
        validate_dimensions(desc.Width, desc.Height)?;
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(BridgeError::InvalidInput("texture format must be NV12"));
        }
        if desc.MipLevels != 1 || desc.ArraySize != 1 || desc.SampleDesc.Count != 1 {
            return Err(BridgeError::InvalidInput(
                "NV12 texture must have one mip, one array slice and one sample",
            ));
        }
        if desc.Usage != D3D11_USAGE_DEFAULT {
            return Err(BridgeError::InvalidInput(
                "NV12 texture must use D3D11_USAGE_DEFAULT",
            ));
        }
        if desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32 == 0 {
            return Err(BridgeError::Unsupported(
                "NV12 texture was not created with D3D11_RESOURCE_MISC_SHARED_NTHANDLE",
            ));
        }

        let fence = D3d11Fence::new(device)?;
        let dxgi = texture.cast::<IDXGIResource1>()?;
        // GENERIC_ALL is the only access D3D12's OpenSharedHandle accepts.
        let handle = unsafe { dxgi.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())? };

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            texture,
            handle,
            fence,
            width: desc.Width,
            height: desc.Height,
        })
    }

    /// Open a caller's shared NT handle (`nova-hwdecode` returns one as
    /// `Option<isize>`; cast it to `HANDLE`) and wrap it without a CPU copy.
    /// The original handle stays owned by the caller.
    ///
    /// Pass the decoder's device and immediate context, not a separate
    /// consumer device: the shared fence is created on this device, so
    /// [`Self::signal_decode_done`] orders that context's queue.
    pub fn from_shared_handle(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        handle: HANDLE,
    ) -> Result<Self, BridgeError> {
        let device1 = device.cast::<ID3D11Device1>()?;
        let texture: ID3D11Texture2D = unsafe { device1.OpenSharedResource1(handle)? };
        Self::from_texture(device, context, texture)
    }

    /// Width of the luma plane.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height of the luma plane; chroma is half this.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The NT shared handle. The D3D12 importer duplicates it; this object
    /// retains ownership and closes it on drop.
    pub fn shared_handle(&self) -> HANDLE {
        self.handle
    }

    /// Signal the D3D11 fence after the decoder's copy. This is the signal the
    /// D3D12 queue waits on in [`crate::Nv12Planes::wait_on_gpu`]; no separate
    /// `Flush` is needed (this method flushes after queueing the signal).
    pub fn signal_decode_done(&self) -> Result<u64, BridgeError> {
        self.fence.signal_decode_done(&self.context)
    }

    /// Queue a D3D11 wait for the last signal from
    /// [`crate::Nv12Frame::release_to_decoder`]. Call this before the decoder
    /// writes the surface again; calling [`Self::signal_decode_done`] first is
    /// an [`BridgeError::OutOfOrder`].
    pub fn wait_for_gpu(&self) -> Result<u64, BridgeError> {
        self.fence.wait_for_gpu(&self.context)
    }

    /// Test-only: reserve a decode fence value without signalling it. A GPU
    /// frame that waits on this value must block until
    /// [`Self::debug_release_decode_signal`].
    #[doc(hidden)]
    pub fn debug_hold_decode_signal(&self) -> Result<u64, BridgeError> {
        self.fence.hold_decode()
    }

    /// Test-only: signal a fresh, higher fence value, releasing a GPU wait
    /// parked by [`Self::debug_hold_decode_signal`].
    #[doc(hidden)]
    pub fn debug_release_decode_signal(&self) -> Result<u64, BridgeError> {
        self.fence.signal_next(&self.context)
    }

    /// Test-only: reopen this texture's NT handle through
    /// [`Self::from_shared_handle`] on the same device.
    #[doc(hidden)]
    pub fn debug_reopen_shared_handle(&self) -> Result<Self, BridgeError> {
        Self::from_shared_handle(&self.device, &self.context, self.handle)
    }

    /// Fill the surface with a solid NV12 pattern through a staging texture.
    ///
    /// This is a test/debug producer, not the decoder path. No pixels are read
    /// back to the CPU.
    pub fn fill_solid(&self, y: u8, u: u8, v: u8) -> Result<(), BridgeError> {
        let luma = vec![y; (self.width * self.height) as usize];
        let uv = [u, v].repeat(((self.width / 2) * (self.height / 2)) as usize);
        self.write_nv12(&luma, &uv)
    }

    /// Upload tightly packed NV12 planes (luma `width * height`, chroma
    /// `width * height / 2` as interleaved U/V pairs) through a staging
    /// texture. Debug/test producer only; the GPU copy is left queued for
    /// [`Self::signal_decode_done`].
    pub fn write_nv12(&self, luma: &[u8], chroma: &[u8]) -> Result<(), BridgeError> {
        let luma_len = (self.width * self.height) as usize;
        let chroma_len = luma_len / 2;
        if luma.len() < luma_len || chroma.len() < chroma_len {
            return Err(BridgeError::InvalidInput(
                "NV12 upload needs width*height luma bytes and width*height/2 chroma bytes",
            ));
        }

        let staging = create_staging_texture(&self.device, self.width, self.height)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;
        }
        let stride = mapped.RowPitch as usize;
        let pixels = mapped.pData as *mut u8;
        unsafe {
            // D3D11 maps both NV12 planes into one subresource: chroma starts
            // after the luma rows, with interleaved U/V at half resolution.
            for row in 0..self.height as usize {
                let src = &luma[row * self.width as usize..(row + 1) * self.width as usize];
                ptr::copy_nonoverlapping(src.as_ptr(), pixels.add(row * stride), src.len());
            }
            let chroma_base = pixels.add(stride * self.height as usize);
            for row in 0..self.height as usize / 2 {
                let start = row * self.width as usize;
                let src = &chroma[start..start + self.width as usize];
                ptr::copy_nonoverlapping(src.as_ptr(), chroma_base.add(row * stride), src.len());
            }
            self.context.Unmap(&staging, 0);
            self.context.CopyResource(&self.texture, &staging);
        }
        Ok(())
    }

    pub(crate) fn adapter_luid(&self) -> Result<LUID, BridgeError> {
        adapter_luid(&self.device)
    }

    pub(crate) fn open_d3d12_fence(
        &self,
        device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    ) -> Result<windows::Win32::Graphics::Direct3D12::ID3D12Fence, BridgeError> {
        self.fence.open_d3d12(device)
    }

    pub(crate) fn fence_state(&self) -> std::sync::Arc<FenceState> {
        self.fence.state()
    }
}

impl Drop for D3d11Nv12Texture {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), BridgeError> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(BridgeError::InvalidDimensions);
    }
    // D3D12's NV12 plane views use a 64-byte-aligned luma pitch while D3D11's
    // shared NV12 allocation is tight-pitched (verified on NVIDIA 32.0.16.2140:
    // width 96 reads at pitch 128, width 160 at 192, width 64/128/192 match).
    // Reject the mismatch instead of silently sampling the wrong rows.
    if !width.is_multiple_of(64) {
        return Err(BridgeError::Unsupported(
            "NV12 shared width must be a multiple of 64 for D3D12 plane-view pitch",
        ));
    }
    Ok(())
}

fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    desc
}

fn adapter_luid(device: &ID3D11Device) -> Result<LUID, BridgeError> {
    let dxgi_device = device.cast::<IDXGIDevice>()?;
    let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter()? };
    let desc = unsafe { adapter.GetDesc()? };
    Ok(desc.AdapterLuid)
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext), BridgeError> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    let mut selected = D3D_FEATURE_LEVEL::default();
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut selected),
            Some(&mut context),
        )?;
    }
    let device = device.ok_or(BridgeError::Unsupported("D3D11 device missing"))?;
    let context = context.ok_or(BridgeError::Unsupported("D3D11 context missing"))?;
    let _ = selected;
    Ok((device, context))
}

fn create_shareable_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, BridgeError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_DECODER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32
            | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.ok_or(BridgeError::Unsupported(
        "CreateTexture2D returned no texture",
    ))
}

fn create_staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, BridgeError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32 | D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
    staging.ok_or(BridgeError::Unsupported("staging texture missing"))
}

fn check_capabilities(device: &ID3D11Device) -> Result<(), BridgeError> {
    let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
    unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS,
            &mut options as *mut _ as *mut c_void,
            size_of_val(&options) as u32,
        )?;
    }
    if !options.ExtendedResourceSharing.as_bool() {
        return Err(BridgeError::Unsupported(
            "D3D11 extended resource sharing is required to share NV12",
        ));
    }

    let mut options4 = D3D11_FEATURE_DATA_D3D11_OPTIONS4::default();
    unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS4,
            &mut options4 as *mut _ as *mut c_void,
            size_of_val(&options4) as u32,
        )
    }
    .map_err(|_| BridgeError::Unsupported("D3D11 ExtendedNV12 query is unavailable"))?;
    if !options4.ExtendedNV12SharedTextureSupported.as_bool() {
        return Err(BridgeError::Unsupported(
            "D3D11 ExtendedNV12SharedTextureSupported is required",
        ));
    }

    let mut options5 = D3D11_FEATURE_DATA_D3D11_OPTIONS5::default();
    unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS5,
            &mut options5 as *mut _ as *mut c_void,
            size_of_val(&options5) as u32,
        )
    }
    .map_err(|_| BridgeError::Unsupported("D3D11 shared resource tier query is unavailable"))?;
    if options5.SharedResourceTier.0 < D3D11_SHARED_RESOURCE_TIER_2.0 {
        return Err(BridgeError::Unsupported(
            "D3D11 shared resource tier 2 is required for NV12 interop",
        ));
    }
    Ok(())
}

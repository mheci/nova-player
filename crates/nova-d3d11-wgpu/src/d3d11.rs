//! Windows D3D11 shared video surface wrapper supporting both 8-bit `NV12`
//! and 10-bit `P010` with arbitrary visible display dimensions backed by
//! D3D12-pitch-aligned coded textures.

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
    D3D11_FEATURE_DATA_D3D11_OPTIONS5, D3D11_FORMAT_SUPPORT_TEXTURE2D, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_WRITE, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
    D3D11_SDK_VERSION, D3D11_SHARED_RESOURCE_TIER_2, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice, IDXGIResource1};

use crate::fence::D3d11Fence;
use crate::fence_state::FenceState;
use crate::types::{pack_p010_sample, SurfaceDimensions, SurfacePixelFormat};
use crate::BridgeError;

/// A shareable D3D11 4:2:0 semi-planar video surface (`NV12` or `P010`) with
/// an exported NT shared handle and cross-API shared fence, ready for
/// zero-copy import into a DX12 `wgpu::Device`.
///
/// Arbitrary display sizes (such as `854x480` or `1366x768`) are supported by
/// allocating an aligned coded surface (`coded_width % 64 == 0`,
/// `coded_height % 2 == 0`) while tracking exact visible crop dimensions
/// (`display_width`, `display_height`).
pub struct D3d11VideoSurface {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    handle: HANDLE,
    fence: D3d11Fence,
    format: SurfacePixelFormat,
    dimensions: SurfaceDimensions,
}

impl D3d11VideoSurface {
    /// Create a shareable `NV12` or `P010` surface with its own
    /// `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` device for arbitrary nonzero
    /// `display_width x display_height`.
    pub fn new(
        display_width: u32,
        display_height: u32,
        format: SurfacePixelFormat,
    ) -> Result<Self, BridgeError> {
        let dims = SurfaceDimensions::for_display(display_width, display_height, format)?;
        let (device, context) = create_device()?;
        check_capabilities(&device, format)?;
        let texture =
            create_shareable_texture(&device, dims.coded_width, dims.coded_height, format)?;
        Self::from_texture_with_display_size(
            &device,
            &context,
            texture,
            dims.display_width,
            dims.display_height,
        )
    }

    /// Wrap a caller-owned `NV12` or `P010` texture whose entire coded area is
    /// visible (`display == coded`).
    pub fn from_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: ID3D11Texture2D,
    ) -> Result<Self, BridgeError> {
        let desc = texture_desc(&texture);
        Self::from_texture_with_display_size(device, context, texture, desc.Width, desc.Height)
    }

    /// Wrap a caller-owned `NV12` or `P010` texture with explicit visible crop
    /// dimensions (`display_width <= desc.Width`, `display_height <= desc.Height`).
    ///
    /// The texture must have `D3D11_RESOURCE_MISC_SHARED_NTHANDLE`, a
    /// 64-pixel-aligned coded width (for D3D12 plane-view pitch compatibility),
    /// and a device created with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`.
    pub fn from_texture_with_display_size(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: ID3D11Texture2D,
        display_width: u32,
        display_height: u32,
    ) -> Result<Self, BridgeError> {
        if device.cast::<ID3D11VideoDevice>().is_err() {
            return Err(BridgeError::Unsupported(
                "D3D11 device must be created with D3D11_CREATE_DEVICE_VIDEO_SUPPORT",
            ));
        }
        let desc = texture_desc(&texture);
        let format =
            SurfacePixelFormat::from_dxgi_format(desc.Format).ok_or(BridgeError::InvalidInput(
                "texture format must be DXGI_FORMAT_NV12 or DXGI_FORMAT_P010",
            ))?;
        check_capabilities(device, format)?;

        let dimensions = SurfaceDimensions::from_coded_and_display(
            desc.Width,
            desc.Height,
            display_width,
            display_height,
            format,
        )?;
        if desc.MipLevels != 1 || desc.ArraySize != 1 || desc.SampleDesc.Count != 1 {
            return Err(BridgeError::InvalidInput(
                "shared video texture must have one mip, one array slice and one sample",
            ));
        }
        if desc.Usage != D3D11_USAGE_DEFAULT {
            return Err(BridgeError::InvalidInput(
                "shared video texture must use D3D11_USAGE_DEFAULT",
            ));
        }
        if desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32 == 0 {
            return Err(BridgeError::Unsupported(
                "shared video texture was not created with D3D11_RESOURCE_MISC_SHARED_NTHANDLE",
            ));
        }

        let fence = D3d11Fence::new(device)?;
        let dxgi = texture.cast::<IDXGIResource1>()?;
        // GENERIC_ALL is the only access D3D12's OpenSharedHandle accepts.
        // SAFETY: `dxgi` is a valid `IDXGIResource1` backed by a `SHARED_NTHANDLE` texture;
        // the returned NT handle is owned by `Self` and closed in `Drop`.
        let handle = unsafe { dxgi.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())? };

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            texture,
            handle,
            fence,
            format,
            dimensions,
        })
    }

    /// Open a caller's shared NT handle and wrap it without a CPU copy
    /// (`display == coded`).
    pub fn from_shared_handle(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        handle: HANDLE,
    ) -> Result<Self, BridgeError> {
        let device1 = device.cast::<ID3D11Device1>()?;
        // SAFETY: `device1` is a valid `ID3D11Device1` and `handle` is a live caller-owned
        // shared NT texture handle; `OpenSharedResource1` duplicates its own reference.
        let texture: ID3D11Texture2D = unsafe { device1.OpenSharedResource1(handle)? };
        Self::from_texture(device, context, texture)
    }

    /// Open a caller's shared NT handle and wrap it with explicit visible crop
    /// dimensions (`display_width`, `display_height`) without a CPU copy.
    pub fn from_shared_handle_with_display_size(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        handle: HANDLE,
        display_width: u32,
        display_height: u32,
    ) -> Result<Self, BridgeError> {
        let device1 = device.cast::<ID3D11Device1>()?;
        // SAFETY: `device1` is a valid `ID3D11Device1` and `handle` is a live caller-owned
        // shared NT texture handle; `OpenSharedResource1` duplicates its own reference.
        let texture: ID3D11Texture2D = unsafe { device1.OpenSharedResource1(handle)? };
        Self::from_texture_with_display_size(
            device,
            context,
            texture,
            display_width,
            display_height,
        )
    }

    /// Convenience wrapper accepting a raw `isize` NT handle (as exported by
    /// `nova-hwdecode`) with explicit visible display dimensions.
    pub fn from_shared_handle_isize(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        raw_handle: isize,
        display_width: u32,
        display_height: u32,
    ) -> Result<Self, BridgeError> {
        if raw_handle == 0 {
            return Err(BridgeError::InvalidInput("shared handle is null"));
        }
        Self::from_shared_handle_with_display_size(
            device,
            context,
            HANDLE(raw_handle as *mut c_void),
            display_width,
            display_height,
        )
    }

    /// Pixel format (`NV12` or `P010`).
    pub fn format(&self) -> SurfacePixelFormat {
        self.format
    }

    /// Both coded (GPU-allocated) and display (visible cropped) dimensions.
    pub fn dimensions(&self) -> SurfaceDimensions {
        self.dimensions
    }

    /// Visible display width of the luma plane.
    pub fn display_width(&self) -> u32 {
        self.dimensions.display_width
    }

    /// Visible display height of the luma plane.
    pub fn display_height(&self) -> u32 {
        self.dimensions.display_height
    }

    /// GPU-allocated coded width (64-pixel aligned).
    pub fn coded_width(&self) -> u32 {
        self.dimensions.coded_width
    }

    /// GPU-allocated coded height (even-aligned).
    pub fn coded_height(&self) -> u32 {
        self.dimensions.coded_height
    }

    /// Visible luma width (alias for [`Self::display_width`]).
    pub fn width(&self) -> u32 {
        self.dimensions.display_width
    }

    /// Visible luma height (alias for [`Self::display_height`]).
    pub fn height(&self) -> u32 {
        self.dimensions.display_height
    }

    /// The NT shared handle for the video texture. Retained and closed on drop.
    pub fn shared_handle(&self) -> HANDLE {
        self.handle
    }

    /// The NT shared handle for the cross-API `ID3D11Fence`. Retained and
    /// closed on drop.
    pub fn fence_shared_handle(&self) -> HANDLE {
        self.fence.shared_handle()
    }

    /// Adapter LUID `(LowPart, HighPart)` of the owning D3D11 device.
    pub fn adapter_luid_pair(&self) -> Result<(u32, i32), BridgeError> {
        let luid = adapter_luid(&self.device)?;
        Ok((luid.LowPart, luid.HighPart))
    }

    /// Signal the D3D11 fence after the decoder's copy.
    pub fn signal_decode_done(&self) -> Result<u64, BridgeError> {
        self.fence.signal_decode_done(&self.context)
    }

    /// Queue a D3D11 wait for the last GPU signal from
    /// [`crate::VideoFrame::release_to_decoder`].
    pub fn wait_for_gpu(&self) -> Result<u64, BridgeError> {
        self.fence.wait_for_gpu(&self.context)
    }

    #[doc(hidden)]
    pub fn debug_hold_decode_signal(&self) -> Result<u64, BridgeError> {
        self.fence.hold_decode()
    }

    #[doc(hidden)]
    pub fn debug_release_decode_signal(&self) -> Result<u64, BridgeError> {
        self.fence.signal_next(&self.context)
    }

    #[doc(hidden)]
    pub fn debug_reopen_shared_handle(&self) -> Result<Self, BridgeError> {
        Self::from_shared_handle_with_display_size(
            &self.device,
            &self.context,
            self.handle,
            self.dimensions.display_width,
            self.dimensions.display_height,
        )
    }

    /// Fill an `NV12` surface with a solid 8-bit `(y, u, v)` value.
    pub fn fill_solid_nv12(&self, y: u8, u: u8, v: u8) -> Result<(), BridgeError> {
        if self.format != SurfacePixelFormat::Nv12 {
            return Err(BridgeError::InvalidInput(
                "fill_solid_nv12 requires an NV12 surface",
            ));
        }
        let luma =
            vec![y; (self.dimensions.display_width * self.dimensions.display_height) as usize];
        let (cw, ch) = self.dimensions.chroma_display_size();
        let chroma = [u, v].repeat((cw * ch) as usize);
        self.write_nv12(&luma, &chroma)
    }

    /// Fill a `P010` surface with a solid 10-bit `(y10, u10, v10)` value
    /// (each sample in `0..=1023`, automatically packed into Microsoft P010
    /// MSB-aligned `u16` layout).
    pub fn fill_solid_p010(&self, y10: u16, u10: u16, v10: u16) -> Result<(), BridgeError> {
        if self.format != SurfacePixelFormat::P010 {
            return Err(BridgeError::InvalidInput(
                "fill_solid_p010 requires a P010 surface",
            ));
        }
        let y_word = pack_p010_sample(y10);
        let u_word = pack_p010_sample(u10);
        let v_word = pack_p010_sample(v10);
        let luma =
            vec![y_word; (self.dimensions.display_width * self.dimensions.display_height) as usize];
        let (cw, ch) = self.dimensions.chroma_display_size();
        let chroma = [u_word, v_word].repeat((cw * ch) as usize);
        self.write_p010(&luma, &chroma)
    }

    /// Upload tightly packed display-sized `NV12` planes (`display_width *
    /// display_height` luma bytes, `chroma_display_w * 2 * chroma_display_h`
    /// interleaved U/V bytes) through a staging texture.
    ///
    /// Padding columns `[display_width..coded_width]` and padding rows
    /// `[display_height..coded_height]` are edge-clamped from the last visible
    /// pixel to prevent edge artifacts even under bilinear filtering.
    pub fn write_nv12(&self, luma: &[u8], chroma: &[u8]) -> Result<(), BridgeError> {
        self.write_nv12_inner(luma, chroma, None)
    }

    /// Test-only: upload display-sized `NV12` planes while filling the coded
    /// padding region `[display..coded]` with explicit sentinel `(pad_y, pad_u,
    /// pad_v)` values (e.g. bright green) to prove zero padding bleed.
    #[doc(hidden)]
    pub fn debug_write_nv12_with_padding(
        &self,
        luma: &[u8],
        chroma: &[u8],
        pad_y: u8,
        pad_u: u8,
        pad_v: u8,
    ) -> Result<(), BridgeError> {
        self.write_nv12_inner(luma, chroma, Some((pad_y, pad_u, pad_v)))
    }

    fn write_nv12_inner(
        &self,
        luma: &[u8],
        chroma: &[u8],
        pad_sentinel: Option<(u8, u8, u8)>,
    ) -> Result<(), BridgeError> {
        if self.format != SurfacePixelFormat::Nv12 {
            return Err(BridgeError::InvalidInput(
                "write_nv12 requires an NV12 surface",
            ));
        }
        let dw = self.dimensions.display_width as usize;
        let dh = self.dimensions.display_height as usize;
        let cw = self.dimensions.coded_width as usize;
        let ch = self.dimensions.coded_height as usize;
        let (chroma_dw, chroma_dh) = self.dimensions.chroma_display_size();
        let chroma_dw = chroma_dw as usize;
        let chroma_dh = chroma_dh as usize;
        let chroma_row_bytes = chroma_dw * 2;
        let coded_chroma_pairs = cw / 2;
        let coded_chroma_rows = ch / 2;

        if luma.len() < dw * dh || chroma.len() < chroma_row_bytes * chroma_dh {
            return Err(BridgeError::InvalidInput(
                "NV12 upload needs display_width*display_height luma bytes and chroma_w*2*chroma_h chroma bytes",
            ));
        }

        let staging = create_staging_texture(
            &self.device,
            self.dimensions.coded_width,
            self.dimensions.coded_height,
            SurfacePixelFormat::Nv12,
        )?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a `D3D11_USAGE_STAGING` texture created with `CPU_ACCESS_WRITE`
        // on `self.device`; mapping subresource 0 returns a valid writable buffer of size
        // `RowPitch * (coded_height + coded_height / 2)`.
        unsafe {
            self.context
                .Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;
        }
        let stride = mapped.RowPitch as usize;
        let pixels = mapped.pData as *mut u8;
        // SAFETY: `pixels` is valid for `stride * (ch + coded_chroma_rows)` bytes until `Unmap`.
        // Every row index is strictly bounded by `ch` / `coded_chroma_rows`, and every column
        // offset is strictly bounded by `cw <= stride`.
        unsafe {
            for row in 0..ch {
                let dst = pixels.add(row * stride);
                if row < dh {
                    let src = &luma[row * dw..(row + 1) * dw];
                    ptr::copy_nonoverlapping(src.as_ptr(), dst, dw);
                    let fill = pad_sentinel.map_or(src[dw - 1], |(py, _, _)| py);
                    for col in dw..cw {
                        *dst.add(col) = fill;
                    }
                } else {
                    match pad_sentinel {
                        Some((py, _, _)) => ptr::write_bytes(dst, py, cw),
                        None => {
                            let prev = pixels.add((dh - 1) * stride);
                            ptr::copy_nonoverlapping(prev, dst, cw);
                        }
                    }
                }
            }
            let chroma_base = pixels.add(stride * ch);
            for row in 0..coded_chroma_rows {
                let dst = chroma_base.add(row * stride);
                if row < chroma_dh {
                    let src = &chroma[row * chroma_row_bytes..(row + 1) * chroma_row_bytes];
                    ptr::copy_nonoverlapping(src.as_ptr(), dst, chroma_row_bytes);
                    let (fill_u, fill_v) = pad_sentinel.map_or(
                        (src[chroma_row_bytes - 2], src[chroma_row_bytes - 1]),
                        |(_, pu, pv)| (pu, pv),
                    );
                    for pair in chroma_dw..coded_chroma_pairs {
                        *dst.add(pair * 2) = fill_u;
                        *dst.add(pair * 2 + 1) = fill_v;
                    }
                } else {
                    match pad_sentinel {
                        Some((_, pu, pv)) => {
                            for pair in 0..coded_chroma_pairs {
                                *dst.add(pair * 2) = pu;
                                *dst.add(pair * 2 + 1) = pv;
                            }
                        }
                        None => {
                            let prev = chroma_base.add((chroma_dh - 1) * stride);
                            ptr::copy_nonoverlapping(prev, dst, coded_chroma_pairs * 2);
                        }
                    }
                }
            }
            self.context.Unmap(&staging, 0);
            self.context.CopyResource(&self.texture, &staging);
        }
        Ok(())
    }

    /// Upload tightly packed display-sized `P010` planes (`display_width *
    /// display_height` MSB-aligned `u16` luma samples, `chroma_display_w * 2 *
    /// chroma_display_h` interleaved `u16` U/V samples) through a staging
    /// texture.
    pub fn write_p010(&self, luma: &[u16], chroma: &[u16]) -> Result<(), BridgeError> {
        self.write_p010_inner(luma, chroma, None)
    }

    /// Test-only: upload display-sized `P010` planes while filling the coded
    /// padding region `[display..coded]` with explicit 10-bit sentinel
    /// `(pad_y10, pad_u10, pad_v10)` values to prove zero padding bleed.
    #[doc(hidden)]
    pub fn debug_write_p010_with_padding(
        &self,
        luma: &[u16],
        chroma: &[u16],
        pad_y10: u16,
        pad_u10: u16,
        pad_v10: u16,
    ) -> Result<(), BridgeError> {
        self.write_p010_inner(
            luma,
            chroma,
            Some((
                pack_p010_sample(pad_y10),
                pack_p010_sample(pad_u10),
                pack_p010_sample(pad_v10),
            )),
        )
    }

    fn write_p010_inner(
        &self,
        luma: &[u16],
        chroma: &[u16],
        pad_sentinel: Option<(u16, u16, u16)>,
    ) -> Result<(), BridgeError> {
        if self.format != SurfacePixelFormat::P010 {
            return Err(BridgeError::InvalidInput(
                "write_p010 requires a P010 surface",
            ));
        }
        let dw = self.dimensions.display_width as usize;
        let dh = self.dimensions.display_height as usize;
        let cw = self.dimensions.coded_width as usize;
        let ch = self.dimensions.coded_height as usize;
        let (chroma_dw, chroma_dh) = self.dimensions.chroma_display_size();
        let chroma_dw = chroma_dw as usize;
        let chroma_dh = chroma_dh as usize;
        let chroma_row_words = chroma_dw * 2;
        let coded_chroma_pairs = cw / 2;
        let coded_chroma_rows = ch / 2;

        if luma.len() < dw * dh || chroma.len() < chroma_row_words * chroma_dh {
            return Err(BridgeError::InvalidInput(
                "P010 upload needs display_width*display_height luma u16s and chroma_w*2*chroma_h chroma u16s",
            ));
        }

        let staging = create_staging_texture(
            &self.device,
            self.dimensions.coded_width,
            self.dimensions.coded_height,
            SurfacePixelFormat::P010,
        )?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a `D3D11_USAGE_STAGING` P010 texture created with `CPU_ACCESS_WRITE`
        // on `self.device`; mapping subresource 0 returns a valid writable buffer of size
        // `RowPitch * (coded_height + coded_height / 2)`.
        unsafe {
            self.context
                .Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;
        }
        let stride = mapped.RowPitch as usize;
        let pixels = mapped.pData as *mut u8;
        // SAFETY: `pixels` is valid for `stride * (ch + coded_chroma_rows)` bytes until `Unmap`.
        // P010 uses 2 bytes per sample (`cw * 2 <= stride`). We copy bytes with `copy_nonoverlapping`
        // and write little-endian `u16` bytes without assuming pointer alignment.
        unsafe {
            for row in 0..ch {
                let dst = pixels.add(row * stride);
                if row < dh {
                    let src = &luma[row * dw..(row + 1) * dw];
                    ptr::copy_nonoverlapping(src.as_ptr() as *const u8, dst, dw * 2);
                    let fill = pad_sentinel
                        .map_or(src[dw - 1], |(py, _, _)| py)
                        .to_le_bytes();
                    for col in dw..cw {
                        ptr::copy_nonoverlapping(fill.as_ptr(), dst.add(col * 2), 2);
                    }
                } else {
                    match pad_sentinel {
                        Some((py, _, _)) => {
                            let bytes = py.to_le_bytes();
                            for col in 0..cw {
                                ptr::copy_nonoverlapping(bytes.as_ptr(), dst.add(col * 2), 2);
                            }
                        }
                        None => {
                            let prev = pixels.add((dh - 1) * stride);
                            ptr::copy_nonoverlapping(prev, dst, cw * 2);
                        }
                    }
                }
            }
            let chroma_base = pixels.add(stride * ch);
            for row in 0..coded_chroma_rows {
                let dst = chroma_base.add(row * stride);
                if row < chroma_dh {
                    let src = &chroma[row * chroma_row_words..(row + 1) * chroma_row_words];
                    ptr::copy_nonoverlapping(src.as_ptr() as *const u8, dst, chroma_row_words * 2);
                    let (fill_u, fill_v) = pad_sentinel.map_or(
                        (src[chroma_row_words - 2], src[chroma_row_words - 1]),
                        |(_, pu, pv)| (pu, pv),
                    );
                    let u_bytes = fill_u.to_le_bytes();
                    let v_bytes = fill_v.to_le_bytes();
                    for pair in chroma_dw..coded_chroma_pairs {
                        ptr::copy_nonoverlapping(u_bytes.as_ptr(), dst.add(pair * 4), 2);
                        ptr::copy_nonoverlapping(v_bytes.as_ptr(), dst.add(pair * 4 + 2), 2);
                    }
                } else {
                    match pad_sentinel {
                        Some((_, pu, pv)) => {
                            let u_bytes = pu.to_le_bytes();
                            let v_bytes = pv.to_le_bytes();
                            for pair in 0..coded_chroma_pairs {
                                ptr::copy_nonoverlapping(u_bytes.as_ptr(), dst.add(pair * 4), 2);
                                ptr::copy_nonoverlapping(
                                    v_bytes.as_ptr(),
                                    dst.add(pair * 4 + 2),
                                    2,
                                );
                            }
                        }
                        None => {
                            let prev = chroma_base.add((chroma_dh - 1) * stride);
                            ptr::copy_nonoverlapping(prev, dst, coded_chroma_pairs * 4);
                        }
                    }
                }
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

impl Drop for D3d11VideoSurface {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is exclusively owned by this `D3d11VideoSurface` and was created
        // via `IDXGIResource1::CreateSharedHandle`; closing it once on drop prevents kernel handle
        // leaks.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// An NV12 D3D11 texture with an NT shared handle, ready for zero-copy import.
///
/// Backwards-compatible wrapper around [`D3d11VideoSurface`] fixed to
/// [`SurfacePixelFormat::Nv12`], now supporting arbitrary nonzero display
/// dimensions (aligned internally to 64-pixel coded width with exact visible
/// crop metadata).
pub struct D3d11Nv12Texture {
    inner: D3d11VideoSurface,
}

impl D3d11Nv12Texture {
    /// Create a shareable NV12 texture with its own
    /// `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` device for any nonzero
    /// `width x height` (aligned internally to 64-pixel coded width).
    pub fn new(width: u32, height: u32) -> Result<Self, BridgeError> {
        Ok(Self {
            inner: D3d11VideoSurface::new(width, height, SurfacePixelFormat::Nv12)?,
        })
    }

    /// Wrap a caller-owned NV12 texture (`display == coded`).
    pub fn from_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: ID3D11Texture2D,
    ) -> Result<Self, BridgeError> {
        let inner = D3d11VideoSurface::from_texture(device, context, texture)?;
        if inner.format() != SurfacePixelFormat::Nv12 {
            return Err(BridgeError::InvalidInput("texture format must be NV12"));
        }
        Ok(Self { inner })
    }

    /// Wrap a caller-owned NV12 texture with explicit visible crop dimensions.
    pub fn from_texture_with_display_size(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: ID3D11Texture2D,
        display_width: u32,
        display_height: u32,
    ) -> Result<Self, BridgeError> {
        let inner = D3d11VideoSurface::from_texture_with_display_size(
            device,
            context,
            texture,
            display_width,
            display_height,
        )?;
        if inner.format() != SurfacePixelFormat::Nv12 {
            return Err(BridgeError::InvalidInput("texture format must be NV12"));
        }
        Ok(Self { inner })
    }

    /// Open a caller's shared NT handle and wrap it without a CPU copy.
    pub fn from_shared_handle(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        handle: HANDLE,
    ) -> Result<Self, BridgeError> {
        let inner = D3d11VideoSurface::from_shared_handle(device, context, handle)?;
        if inner.format() != SurfacePixelFormat::Nv12 {
            return Err(BridgeError::InvalidInput("texture format must be NV12"));
        }
        Ok(Self { inner })
    }

    /// Open a caller's shared NT handle with explicit visible crop dimensions.
    pub fn from_shared_handle_with_display_size(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        handle: HANDLE,
        display_width: u32,
        display_height: u32,
    ) -> Result<Self, BridgeError> {
        let inner = D3d11VideoSurface::from_shared_handle_with_display_size(
            device,
            context,
            handle,
            display_width,
            display_height,
        )?;
        if inner.format() != SurfacePixelFormat::Nv12 {
            return Err(BridgeError::InvalidInput("texture format must be NV12"));
        }
        Ok(Self { inner })
    }

    /// Pixel format (`SurfacePixelFormat::Nv12`).
    pub fn format(&self) -> SurfacePixelFormat {
        self.inner.format()
    }

    /// Coded and display dimensions.
    pub fn dimensions(&self) -> SurfaceDimensions {
        self.inner.dimensions()
    }

    /// Visible display width of the luma plane.
    pub fn display_width(&self) -> u32 {
        self.inner.display_width()
    }

    /// Visible display height of the luma plane.
    pub fn display_height(&self) -> u32 {
        self.inner.display_height()
    }

    /// GPU-allocated coded width (64-pixel aligned).
    pub fn coded_width(&self) -> u32 {
        self.inner.coded_width()
    }

    /// GPU-allocated coded height (even-aligned).
    pub fn coded_height(&self) -> u32 {
        self.inner.coded_height()
    }

    /// Visible width of the luma plane.
    pub fn width(&self) -> u32 {
        self.inner.width()
    }

    /// Visible height of the luma plane; chroma is half this.
    pub fn height(&self) -> u32 {
        self.inner.height()
    }

    /// The NT shared handle.
    pub fn shared_handle(&self) -> HANDLE {
        self.inner.shared_handle()
    }

    /// Borrow the underlying [`D3d11VideoSurface`].
    pub fn as_surface(&self) -> &D3d11VideoSurface {
        &self.inner
    }

    /// Consume into the underlying [`D3d11VideoSurface`].
    pub fn into_surface(self) -> D3d11VideoSurface {
        self.inner
    }

    pub fn signal_decode_done(&self) -> Result<u64, BridgeError> {
        self.inner.signal_decode_done()
    }

    pub fn wait_for_gpu(&self) -> Result<u64, BridgeError> {
        self.inner.wait_for_gpu()
    }

    #[doc(hidden)]
    pub fn debug_hold_decode_signal(&self) -> Result<u64, BridgeError> {
        self.inner.debug_hold_decode_signal()
    }

    #[doc(hidden)]
    pub fn debug_release_decode_signal(&self) -> Result<u64, BridgeError> {
        self.inner.debug_release_decode_signal()
    }

    #[doc(hidden)]
    pub fn debug_reopen_shared_handle(&self) -> Result<Self, BridgeError> {
        Ok(Self {
            inner: self.inner.debug_reopen_shared_handle()?,
        })
    }

    pub fn fill_solid(&self, y: u8, u: u8, v: u8) -> Result<(), BridgeError> {
        self.inner.fill_solid_nv12(y, u, v)
    }

    pub fn write_nv12(&self, luma: &[u8], chroma: &[u8]) -> Result<(), BridgeError> {
        self.inner.write_nv12(luma, chroma)
    }

    #[doc(hidden)]
    pub fn debug_write_nv12_with_padding(
        &self,
        luma: &[u8],
        chroma: &[u8],
        pad_y: u8,
        pad_u: u8,
        pad_v: u8,
    ) -> Result<(), BridgeError> {
        self.inner
            .debug_write_nv12_with_padding(luma, chroma, pad_y, pad_u, pad_v)
    }
}

fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` is a valid `ID3D11Texture2D` COM interface and `desc` is a valid out-pointer.
    unsafe { texture.GetDesc(&mut desc) };
    desc
}

fn adapter_luid(device: &ID3D11Device) -> Result<LUID, BridgeError> {
    let dxgi_device = device.cast::<IDXGIDevice>()?;
    // SAFETY: `dxgi_device` is a valid `IDXGIDevice` COM interface.
    let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter()? };
    // SAFETY: `adapter` is a valid `IDXGIAdapter` COM interface.
    let desc = unsafe { adapter.GetDesc()? };
    Ok(desc.AdapterLuid)
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext), BridgeError> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    let mut context = None;
    let mut selected = D3D_FEATURE_LEVEL::default();
    // SAFETY: All pointers passed to `D3D11CreateDevice` are valid stack references or null
    // optional adapters; output interfaces are managed by `windows::core::Interface` RAII.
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
    coded_width: u32,
    coded_height: u32,
    format: SurfacePixelFormat,
) -> Result<ID3D11Texture2D, BridgeError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: coded_width,
        Height: coded_height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format.dxgi_format(),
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
    // SAFETY: `device` is a valid `ID3D11Device`; `desc` describes a valid single-slice default
    // texture and `texture` is a valid out-pointer.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.ok_or(BridgeError::Unsupported(
        "CreateTexture2D returned no texture",
    ))
}

fn create_staging_texture(
    device: &ID3D11Device,
    coded_width: u32,
    coded_height: u32,
    format: SurfacePixelFormat,
) -> Result<ID3D11Texture2D, BridgeError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: coded_width,
        Height: coded_height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format.dxgi_format(),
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
    // SAFETY: `device` is a valid `ID3D11Device`; `desc` describes a valid staging texture and
    // `staging` is a valid out-pointer.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
    staging.ok_or(BridgeError::Unsupported("staging texture missing"))
}

fn check_capabilities(
    device: &ID3D11Device,
    format: SurfacePixelFormat,
) -> Result<(), BridgeError> {
    let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
    // SAFETY: `options` matches `D3D11_FEATURE_D3D11_OPTIONS` and `size_of_val(&options)` is exact.
    unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS,
            &mut options as *mut _ as *mut c_void,
            size_of_val(&options) as u32,
        )?;
    }
    if !options.ExtendedResourceSharing.as_bool() {
        return Err(BridgeError::Unsupported(
            "D3D11 extended resource sharing is required to share NV12/P010",
        ));
    }

    let mut options4 = D3D11_FEATURE_DATA_D3D11_OPTIONS4::default();
    // SAFETY: `options4` matches `D3D11_FEATURE_D3D11_OPTIONS4` and `size_of_val(&options4)` is exact.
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
    // SAFETY: `options5` matches `D3D11_FEATURE_D3D11_OPTIONS5` and `size_of_val(&options5)` is exact.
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
            "D3D11 shared resource tier 2 is required for NV12/P010 interop",
        ));
    }

    if format == SurfacePixelFormat::P010 {
        // SAFETY: `device` is a valid `ID3D11Device`; `CheckFormatSupport` queries support flags
        // for `DXGI_FORMAT_P010`.
        let support = unsafe { device.CheckFormatSupport(format.dxgi_format()) }
            .map_err(|_| BridgeError::Unsupported("D3D11 DXGI_FORMAT_P010 is unsupported"))?;
        if support & (D3D11_FORMAT_SUPPORT_TEXTURE2D.0 as u32) == 0 {
            return Err(BridgeError::Unsupported(
                "D3D11 adapter does not support Texture2D for DXGI_FORMAT_P010",
            ));
        }
    }
    Ok(())
}

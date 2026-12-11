//! Direct D3D11VA decode: D3D11 device, ID3D11VideoDevice decoder, DXVA picture
//! and slice buffers, `NV12` (8-bit) and `P010` (10-bit) output texture arrays,
//! hardware capability probing, dynamic reconfiguration, and zero-copy shared
//! NT handle + `ID3D11Fence` export.
//!
//! The decode path is synchronous: one Annex B access unit in, one picture in
//! one array slice out. Output array slices are decoder-owned; copy or export
//! them on the GPU before decoding enough frames to wrap the 17-slice pool.
//! Zero CPU `Map()` readback occurs on the hot decode -> export -> render path.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Device5, ID3D11DeviceContext, ID3D11DeviceContext4,
    ID3D11Fence, ID3D11Multithread, ID3D11Query, ID3D11Resource, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDecoder, ID3D11VideoDecoderOutputView, ID3D11VideoDevice,
    D3D11_BIND_DECODER, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, D3D11_DECODER_PROFILE_AV1_VLD_PROFILE1,
    D3D11_DECODER_PROFILE_H264_VLD_NOFGT, D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
    D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10, D3D11_DECODER_PROFILE_VP9_VLD_10BIT_PROFILE2,
    D3D11_DECODER_PROFILE_VP9_VLD_PROFILE0, D3D11_FEATURE_D3D11_OPTIONS,
    D3D11_FEATURE_D3D11_OPTIONS4, D3D11_FEATURE_D3D11_OPTIONS5, D3D11_FEATURE_DATA_D3D11_OPTIONS,
    D3D11_FEATURE_DATA_D3D11_OPTIONS4, D3D11_FEATURE_DATA_D3D11_OPTIONS5, D3D11_FENCE_FLAG_SHARED,
    D3D11_FORMAT_SUPPORT_TEXTURE2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, D3D11_QUERY_DESC, D3D11_QUERY_TIMESTAMP,
    D3D11_QUERY_TIMESTAMP_DISJOINT, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_SHARED_RESOURCE_TIER_2,
    D3D11_TEX2D_VDOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VDOV_DIMENSION_TEXTURE2D, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
    D3D11_VIDEO_DECODER_BUFFER_DESC, D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
    D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
    D3D11_VIDEO_DECODER_CONFIG, D3D11_VIDEO_DECODER_DESC, D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIResource1, DXGI_SHARED_RESOURCE_READ,
    DXGI_SHARED_RESOURCE_WRITE,
};

use crate::bitstream::{
    self, parse_slice_header, slice_pps_id, Mmco, PocState, Pps, SliceHeader, Sps,
};
use crate::dxva::{
    guid_string, PicEntryH264, PicEntryHevc, PicParamsH264, PicParamsHevc, QmatrixH264,
    SliceH264Short, SliceHevcShort,
};
use crate::hevc::{self, PpsHevc, SliceHevc, SpsHevc};
use crate::{
    align_surface_dimensions, Codec, DecodedFrame, Error, FallbackReason, FrameExportMetadata,
    HwDecodeCapabilities, LumaPlane, LumaPlane16, OutputFormat, ProbeInfo, ProfileSupport,
    ReconfigureRequest, Result, SharedSurfaceExport,
};

/// One current picture plus all 16 H.264 references the DXVA picture list can
/// address.
const ARRAY_SIZE: usize = 17;

fn dxgi_format_for(format: OutputFormat) -> DXGI_FORMAT {
    match format {
        OutputFormat::Nv12 => DXGI_FORMAT_NV12,
        OutputFormat::P010 => DXGI_FORMAT_P010,
    }
}

#[derive(Debug, Default)]
pub(crate) struct SlotState {
    in_flight: [bool; ARRAY_SIZE],
}

impl SlotState {
    fn acquire(&mut self, busy: &[u32], last: &mut u32) -> Option<u32> {
        for _ in 0..ARRAY_SIZE {
            *last = (*last + 1) % ARRAY_SIZE as u32;
            let slot = *last as usize;
            if !self.in_flight[slot] && !busy.contains(last) {
                self.in_flight[slot] = true;
                return Some(*last);
            }
        }
        None
    }

    fn release(&mut self, slot: u32) {
        if let Some(entry) = self.in_flight.get_mut(slot as usize) {
            *entry = false;
        }
    }

    fn reset(&mut self) {
        self.in_flight = [false; ARRAY_SIZE];
    }
}

/// Owns one output slot for as long as the caller holds the decoded frame.
#[derive(Debug)]
pub(crate) struct FrameLease {
    slot: u32,
    pool: Arc<Mutex<SlotState>>,
}

impl Drop for FrameLease {
    fn drop(&mut self) {
        if let Ok(mut state) = self.pool.lock() {
            state.release(self.slot);
        }
    }
}

/// Releases a slot unless the decode committed it into a `FrameLease`.
struct SlotReservation {
    slot: u32,
    pool: Arc<Mutex<SlotState>>,
    committed: bool,
}

impl SlotReservation {
    fn commit(mut self) -> FrameLease {
        self.committed = true;
        FrameLease {
            slot: self.slot,
            pool: Arc::clone(&self.pool),
        }
    }
}

impl Drop for SlotReservation {
    fn drop(&mut self) {
        if !self.committed {
            if let Ok(mut state) = self.pool.lock() {
                state.release(self.slot);
            }
        }
    }
}

/// Ends a DXVA frame even when upload/submit returns early with `?`.
struct FrameGuard<'a> {
    context: &'a ID3D11VideoContext,
    decoder: ID3D11VideoDecoder,
    active: bool,
}

impl<'a> FrameGuard<'a> {
    fn new(context: &'a ID3D11VideoContext, decoder: &ID3D11VideoDecoder) -> Self {
        Self {
            context,
            decoder: decoder.clone(),
            active: true,
        }
    }

    fn end(mut self) -> Result<()> {
        self.active = false;
        // SAFETY: `self.context` and `self.decoder` are valid COM interfaces paired with a
        // matching `DecoderBeginFrame` call.
        unsafe { self.context.DecoderEndFrame(&self.decoder) }?;
        Ok(())
    }
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: `self.active` guarantees `DecoderBeginFrame` succeeded and `DecoderEndFrame`
            // has not yet been called for this frame.
            let _ = unsafe { self.context.DecoderEndFrame(&self.decoder) };
        }
    }
}

/// Leak-free RAII wrapper for a shared cross-API `ID3D11Fence` + NT handle.
struct SharedFence {
    fence: ID3D11Fence,
    handle: HANDLE,
    value: std::sync::atomic::AtomicU64,
}

impl SharedFence {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let device5 = device.cast::<ID3D11Device5>().map_err(|e| {
            Error::device(format!("ID3D11Device5 unavailable for shared fence: {e}"))
        })?;
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: `device5` is a valid `ID3D11Device5` COM interface; `fence` is a valid
        // out-pointer.
        unsafe {
            device5
                .CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)
                .map_err(|e| Error::device(format!("CreateFence(SHARED): {e}")))?;
        }
        let fence = fence.ok_or_else(|| Error::device("CreateFence returned no fence"))?;
        // SAFETY: `fence` was created with `D3D11_FENCE_FLAG_SHARED`; `GENERIC_ALL` is required by
        // D3D12 `OpenSharedHandle`. The NT handle is owned by `SharedFence` and closed on `Drop`.
        let handle = unsafe {
            fence
                .CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())
                .map_err(|e| Error::device(format!("ID3D11Fence::CreateSharedHandle: {e}")))?
        };
        Ok(Self {
            fence,
            handle,
            value: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn signal(&mut self, context: &ID3D11DeviceContext) -> Result<u64> {
        let context4 = context
            .cast::<ID3D11DeviceContext4>()
            .map_err(|e| Error::device(format!("ID3D11DeviceContext4 unavailable: {e}")))?;
        let next = self
            .value
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .saturating_add(1);
        // SAFETY: `context4` and `self.fence` belong to the same D3D11 device; `next` is
        // strictly monotonic across both decoder and consumer signals. `Flush` publishes queued
        // GPU copies/signals for D3D12 consumption.
        unsafe {
            context4
                .Signal(&self.fence, next)
                .map_err(|e| Error::device(format!("ID3D11DeviceContext4::Signal: {e}")))?;
            context.Flush();
        }
        Ok(next)
    }

    fn wait(&self, context: &ID3D11DeviceContext, value: u64) -> Result<()> {
        let context4 = context
            .cast::<ID3D11DeviceContext4>()
            .map_err(|e| Error::device(format!("ID3D11DeviceContext4 unavailable: {e}")))?;
        // Advance timeline watermark so the next decoder signal strictly exceeds `value`.
        self.value
            .fetch_max(value, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: `context4` and `self.fence` belong to the same D3D11 device.
        unsafe {
            context4
                .Wait(&self.fence, value)
                .map_err(|e| Error::device(format!("ID3D11DeviceContext4::Wait: {e}")))?;
        }
        Ok(())
    }

    fn raw_handle(&self) -> isize {
        self.handle.0 as isize
    }
}

impl Drop for SharedFence {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is exclusively owned by `SharedFence` and closed exactly once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Leak-free RAII wrapper for a single-slice 64-aligned shareable GPU export
/// texture (`ArraySize = 1`) ready for D3D12/wgpu `OpenSharedHandle`.
struct SharedExportTexture {
    _texture: ID3D11Texture2D,
    resource: ID3D11Resource,
    handle: HANDLE,
    width: u32,
    height: u32,
    format: OutputFormat,
}

impl SharedExportTexture {
    fn new(device: &ID3D11Device, width: u32, height: u32, format: OutputFormat) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_format_for(format),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_DECODER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        };
        let mut texture = None;
        // SAFETY: `device` is a valid `ID3D11Device`; `desc` describes a valid single-slice
        // shareable texture and `texture` is a valid out-pointer.
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(|e| {
                    Error::device(format!(
                        "CreateTexture2D export {width}x{height} {}: {e}",
                        format.name()
                    ))
                })?;
        }
        let texture =
            texture.ok_or_else(|| Error::device("CreateTexture2D export returned no texture"))?;
        let resource: ID3D11Resource = texture.cast()?;
        let handle = shared_handle_generic_all(&texture)?;
        Ok(Self {
            _texture: texture,
            resource,
            handle,
            width,
            height,
            format,
        })
    }

    fn raw_handle(&self) -> isize {
        self.handle.0 as isize
    }
}

impl Drop for SharedExportTexture {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is exclusively owned by `SharedExportTexture` and closed once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

struct RefFrame {
    slot: u32,
    frame_num: u32,
    poc_top: i32,
    poc_bottom: i32,
}

struct HevcRef {
    slot: u32,
    poc: i32,
}

struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    adapter: String,
    adapter_luid: (u32, i32),
}

pub struct HwDecoder {
    device: Device,
    codec: Codec,
    output_format: OutputFormat,
    config: D3D11_VIDEO_DECODER_CONFIG,
    profile: GUID,
    profile_name: String,
    decoder: Option<ID3D11VideoDecoder>,
    texture: Option<ID3D11Texture2D>,
    resource: Option<ID3D11Resource>,
    views: Vec<ID3D11VideoDecoderOutputView>,
    staging: Option<ID3D11Texture2D>,
    staging_resource: Option<ID3D11Resource>,
    sync_texture: Option<ID3D11Texture2D>,
    sync_resource: Option<ID3D11Resource>,
    shared_handle: Option<HANDLE>,
    export_texture: Option<SharedExportTexture>,
    shared_fence: Option<SharedFence>,
    sps_map: HashMap<u32, Sps>,
    pps_map: HashMap<u32, Pps>,
    hevc_sps_map: HashMap<u32, SpsHevc>,
    hevc_pps_map: HashMap<u32, PpsHevc>,
    poc: PocState,
    hevc_poc: hevc::PocStateHevc,
    refs: Vec<RefFrame>,
    hevc_refs: Vec<HevcRef>,
    slots: Arc<Mutex<SlotState>>,
    last_slot: u32,
    status_report: u32,
    coded_width: u32,
    coded_height: u32,
    texture_width: u32,
    texture_height: u32,
    display_width: u32,
    display_height: u32,
    frames_decoded: u64,
    timing: Option<(ID3D11Query, ID3D11Query, ID3D11Query)>,
}

impl HwDecoder {
    /// Probe the GPU's full D3D11VA hardware decode capability matrix (H.264,
    /// HEVC Main, HEVC Main10 P010, VP9 Profile 0/2, AV1 Profile 0/1, plus
    /// cross-API NV12/P010 sharing support) without crashing on unsupported
    /// profiles or GPUs.
    pub fn probe_capabilities() -> Result<HwDecodeCapabilities> {
        let device = create_device()?;
        let profiles = enumerate_profiles(&device.video_device);
        let probe_one = |guid: GUID, name: &str| -> ProfileSupport {
            let present = profiles.contains(&guid);
            if !present {
                return ProfileSupport::unsupported(name, guid_string(&guid));
            }
            let nv12 = check_decoder_format(&device.video_device, &guid, DXGI_FORMAT_NV12);
            let p010 = check_decoder_format(&device.video_device, &guid, DXGI_FORMAT_P010);
            let max_bit_depth = if p010 {
                10
            } else if nv12 {
                8
            } else {
                0
            };
            ProfileSupport {
                supported: nv12 || p010,
                profile_name: name.to_string(),
                profile_guid: guid_string(&guid),
                nv12_supported: nv12,
                p010_supported: p010,
                max_bit_depth,
            }
        };

        let (shared_nv12, shared_p010) = check_shared_surface_support(&device.device);

        Ok(HwDecodeCapabilities {
            adapter: device.adapter,
            adapter_luid: device.adapter_luid,
            reported_profile_count: profiles.len() as u32,
            h264: probe_one(D3D11_DECODER_PROFILE_H264_VLD_NOFGT, "H264_VLD_NOFGT"),
            hevc_main: probe_one(D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, "HEVC_VLD_MAIN"),
            hevc_main10: probe_one(D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10, "HEVC_VLD_MAIN10"),
            vp9_profile0: probe_one(D3D11_DECODER_PROFILE_VP9_VLD_PROFILE0, "VP9_VLD_PROFILE0"),
            vp9_profile2: probe_one(
                D3D11_DECODER_PROFILE_VP9_VLD_10BIT_PROFILE2,
                "VP9_VLD_10BIT_PROFILE2",
            ),
            av1_profile0: probe_one(D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, "AV1_VLD_PROFILE0"),
            av1_profile1: probe_one(D3D11_DECODER_PROFILE_AV1_VLD_PROFILE1, "AV1_VLD_PROFILE1"),
            shared_nv12_supported: shared_nv12,
            shared_p010_supported: shared_p010,
        })
    }

    /// Create the device and inspect the driver's 8-bit `NV12` decoder
    /// configuration. Backwards-compatible wrapper around
    /// [`Self::probe_with_format`].
    pub fn probe(codec: Codec, width: u32, height: u32) -> Result<ProbeInfo> {
        Self::probe_with_format(codec, OutputFormat::Nv12, width, height)
    }

    /// Create the device and inspect the driver's decoder configuration for the
    /// requested codec and output format (`NV12` 8-bit or `P010` 10-bit HEVC
    /// Main10). Creates and drops a real `ID3D11VideoDecoder` to prove the init
    /// path on this GPU.
    pub fn probe_with_format(
        codec: Codec,
        output_format: OutputFormat,
        width: u32,
        height: u32,
    ) -> Result<ProbeInfo> {
        let device = create_device()?;
        let (profile, profile_name) = select_profile(&device, codec, output_format)?;
        let (texture_width, texture_height) =
            align_surface_dimensions(width.max(16), height.max(16));
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: profile,
            SampleWidth: align_up(width.max(16), 16),
            SampleHeight: align_up(height.max(16), 16),
            OutputFormat: dxgi_format_for(output_format),
        };
        let (config, config_count) = choose_config(&device.video_device, &desc, codec)?;
        // SAFETY: `device.video_device` is valid; `desc` and `config` were validated by
        // `GetVideoDecoderConfig`.
        let _decoder = unsafe { device.video_device.CreateVideoDecoder(&desc, &config) }?;
        let texture = create_output_texture(
            &device.device,
            texture_width,
            texture_height,
            output_format,
            true,
        );
        let shared = match texture
            .as_ref()
            .ok()
            .and_then(|texture| shared_handle(texture).ok())
        {
            Some(handle) => {
                // SAFETY: `handle` was just created by `shared_handle` and is closed immediately.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                true
            }
            None => false,
        };
        let (bind_flags, misc_flags) = match &texture {
            Ok(texture) => {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: `texture` is a valid `ID3D11Texture2D` and `desc` is a valid out-pointer.
                unsafe { texture.GetDesc(&mut desc) };
                (desc.BindFlags, desc.MiscFlags)
            }
            Err(_) => (0, 0),
        };
        let nv12_supported = check_decoder_format(&device.video_device, &profile, DXGI_FORMAT_NV12);
        let p010_supported = check_decoder_format(&device.video_device, &profile, DXGI_FORMAT_P010);
        let info = ProbeInfo {
            adapter: device.adapter.clone(),
            codec,
            profile: profile_name,
            profile_guid: guid_string(&profile),
            config_count,
            config_bitstream_raw: config.ConfigBitstreamRaw,
            config_min_render_targets: config.ConfigMinRenderTargetBuffCount,
            nv12_supported,
            p010_supported,
            output_format,
            decoder_created: true,
            texture_width,
            texture_height,
            shared_handle: shared,
            texture_bind_flags: bind_flags,
            texture_misc_flags: misc_flags,
        };
        Ok(info)
    }

    /// `extra_data` is the container's avcC/hvcC record. For HEVC, a 10-bit SPS
    /// in `extra_data` automatically selects `HEVC_VLD_MAIN10` (`P010`);
    /// otherwise 8-bit `NV12` is selected (and upgraded automatically if a
    /// 10-bit HEVC SPS arrives in-band before decoder creation).
    pub fn new(codec: Codec, width: u32, height: u32, extra_data: Option<&[u8]>) -> Result<Self> {
        let inferred_format = match (codec, extra_data) {
            (Codec::Hevc, Some(data)) => {
                let hvcc = hevc::parse_hvcc(data)?;
                let mut fmt = OutputFormat::Nv12;
                for nal in &hvcc.sps {
                    let sps = hevc::parse_sps(nal)?;
                    if sps.is_main10() {
                        fmt = OutputFormat::P010;
                        break;
                    }
                }
                fmt
            }
            _ => OutputFormat::Nv12,
        };
        Self::new_with_format(codec, inferred_format, width, height, extra_data)
    }

    /// Create a hardware decoder pinned to an explicit initial [`OutputFormat`]
    /// (`Nv12` for H.264 / HEVC Main, `P010` for HEVC Main10).
    pub fn new_with_format(
        codec: Codec,
        output_format: OutputFormat,
        width: u32,
        height: u32,
        extra_data: Option<&[u8]>,
    ) -> Result<Self> {
        let device = create_device()?;
        let (profile, profile_name) = select_profile(&device, codec, output_format)?;
        let mut sps_map = HashMap::new();
        let mut pps_map = HashMap::new();
        let mut hevc_sps_map = HashMap::new();
        let mut hevc_pps_map = HashMap::new();
        if let Some(data) = extra_data {
            match codec {
                Codec::H264 => {
                    let avcc = bitstream::parse_avcc(data)?;
                    for nal in &avcc.sps {
                        let sps = bitstream::parse_sps(nal)?;
                        sps_map.insert(sps.sps_id, sps);
                    }
                    for nal in &avcc.pps {
                        let pps = bitstream::parse_pps(nal)?;
                        pps_map.insert(pps.pps_id, pps);
                    }
                }
                Codec::Hevc => {
                    let hvcc = hevc::parse_hvcc(data)?;
                    for nal in &hvcc.sps {
                        let sps = hevc::parse_sps(nal)?;
                        hevc_sps_map.insert(sps.sps_id, sps);
                    }
                    for nal in &hvcc.pps {
                        let pps = hevc::parse_pps(nal)?;
                        hevc_pps_map.insert(pps.pps_id, pps);
                    }
                }
            }
        }
        let coded_width = align_up(width.max(16), 16);
        let coded_height = align_up(height.max(16), 16);
        let (texture_width, texture_height) = align_surface_dimensions(coded_width, coded_height);
        let shared_fence = SharedFence::new(&device.device).ok();
        Ok(Self {
            device,
            codec,
            output_format,
            config: D3D11_VIDEO_DECODER_CONFIG::default(),
            profile,
            profile_name,
            decoder: None,
            texture: None,
            resource: None,
            views: Vec::new(),
            staging: None,
            staging_resource: None,
            sync_texture: None,
            sync_resource: None,
            shared_handle: None,
            export_texture: None,
            shared_fence,
            sps_map,
            pps_map,
            hevc_sps_map,
            hevc_pps_map,
            poc: PocState::default(),
            hevc_poc: hevc::PocStateHevc::default(),
            refs: Vec::new(),
            hevc_refs: Vec::new(),
            slots: Arc::new(Mutex::new(SlotState::default())),
            last_slot: 0,
            status_report: 0,
            coded_width,
            coded_height,
            texture_width,
            texture_height,
            display_width: width,
            display_height: height,
            frames_decoded: 0,
            timing: None,
        })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn output_format(&self) -> OutputFormat {
        self.output_format
    }

    pub fn adapter(&self) -> &str {
        &self.device.adapter
    }

    pub fn profile_name(&self) -> &str {
        &self.profile_name
    }

    pub fn config_bitstream_raw(&self) -> u32 {
        self.config.ConfigBitstreamRaw
    }

    pub fn frames_decoded(&self) -> u64 {
        self.frames_decoded
    }

    pub fn display_size(&self) -> (u32, u32) {
        (self.display_width, self.display_height)
    }

    pub fn coded_size(&self) -> (u32, u32) {
        (self.coded_width, self.coded_height)
    }

    pub fn texture_size(&self) -> (u32, u32) {
        (self.texture_width, self.texture_height)
    }

    /// Raw `ID3D11Texture2D*` for the texture array, for a GPU consumer.
    pub fn texture_ptr(&self) -> Option<usize> {
        self.texture
            .as_ref()
            .map(|texture| texture.as_raw() as usize)
    }

    pub fn resource_ptr(&self) -> Option<usize> {
        self.resource.as_ref().map(|r| r.as_raw() as usize)
    }

    /// DXGI shared NT handle for the whole texture array, when the driver
    /// accepted a shareable `NV12` / `P010` decoder output.
    pub fn shared_handle(&self) -> Option<isize> {
        self.shared_handle.map(|h| h.0 as isize)
    }

    pub fn output_view_ptr(&self, slot: u32) -> Option<usize> {
        self.views
            .get(slot as usize)
            .map(|view| view.as_raw() as usize)
    }

    /// Metadata snapshot for the decoder's shared texture array, device,
    /// context, and cross-API fence.
    pub fn surface_export(&self) -> Option<SharedSurfaceExport> {
        let shared_handle = self.shared_handle()?;
        let texture_ptr = self.texture_ptr()?;
        Some(SharedSurfaceExport {
            shared_handle,
            fence_shared_handle: self.shared_fence.as_ref().map(SharedFence::raw_handle),
            device_ptr: self.device.device.as_raw() as usize,
            context_ptr: self.device.context.as_raw() as usize,
            texture_ptr,
            format: self.output_format,
            texture_width: self.texture_width,
            texture_height: self.texture_height,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            display_width: self.display_width,
            display_height: self.display_height,
            array_size: ARRAY_SIZE as u32,
            adapter_luid: self.device.adapter_luid,
        })
    }

    /// Tear down the active D3D11VA decoder, output views, texture array, and
    /// DPB state while keeping the D3D11 device and parsed parameter sets alive.
    ///
    /// Call this after [`Self::decode_access_unit`] returns an error where
    /// [`Error::requires_reconfigure`] is true, then re-submit the access unit.
    pub fn reconfigure(&mut self) -> Result<()> {
        if let Some(handle) = self.shared_handle.take() {
            // SAFETY: `handle` was owned exclusively by `self.shared_handle`; closing it once
            // prevents leaks across reconfigurations.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
        self.decoder = None;
        self.views.clear();
        self.resource = None;
        self.texture = None;
        self.staging_resource = None;
        self.staging = None;
        self.sync_resource = None;
        self.sync_texture = None;
        self.export_texture = None;
        self.refs.clear();
        self.hevc_refs.clear();
        self.poc.reset();
        self.hevc_poc.reset();
        self.last_slot = 0;
        if let Ok(mut state) = self.slots.lock() {
            state.reset();
        }
        Ok(())
    }

    /// Copy one decoded picture on the GPU (zero CPU `Map()` readback) into a
    /// single-slice 64-aligned shareable `NV12` or `P010` surface, signal the
    /// shared `ID3D11Fence`, and return handle/fence metadata ready to feed
    /// `nova-d3d11-wgpu`.
    pub fn export_frame_zero_copy(&mut self, frame: &DecodedFrame) -> Result<FrameExportMetadata> {
        let src_resource = self
            .resource
            .as_ref()
            .ok_or_else(|| Error::decode("decoder has not produced a texture"))?;
        let needs_new_export = self.export_texture.as_ref().is_none_or(|exp| {
            exp.width != self.texture_width
                || exp.height != self.texture_height
                || exp.format != self.output_format
        });
        if needs_new_export {
            self.export_texture = Some(SharedExportTexture::new(
                &self.device.device,
                self.texture_width,
                self.texture_height,
                self.output_format,
            )?);
        }
        if self.shared_fence.is_none() {
            self.shared_fence = Some(SharedFence::new(&self.device.device)?);
        }
        let export = self
            .export_texture
            .as_ref()
            .expect("export texture created");
        // SAFETY: Both `export.resource` (subresource 0) and `src_resource` (subresource
        // `frame.slot`) belong to `self.device.device`, share identical format and dimensions,
        // and `frame` holds an active `FrameLease` on `frame.slot`.
        unsafe {
            self.device.context.CopySubresourceRegion(
                &export.resource,
                0,
                0,
                0,
                0,
                src_resource,
                frame.slot,
                None,
            );
        }
        let fence = self.shared_fence.as_mut().expect("shared fence created");
        let fence_value = fence.signal(&self.device.context)?;
        Ok(FrameExportMetadata {
            pts: frame.pts,
            slot: frame.slot,
            format: self.output_format,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            display_width: self.display_width,
            display_height: self.display_height,
            texture_width: self.texture_width,
            texture_height: self.texture_height,
            shared_handle: export.raw_handle(),
            fence_shared_handle: Some(fence.raw_handle()),
            fence_value,
            adapter_luid: self.device.adapter_luid,
        })
    }

    /// Queue a GPU-side D3D11 wait on the shared cross-API fence for the
    /// consumer's release value before reusing the shared export surface.
    pub fn wait_for_consumer_fence(&self, value: u64) -> Result<()> {
        let fence = self
            .shared_fence
            .as_ref()
            .ok_or_else(|| Error::device("shared fence has not been initialized"))?;
        fence.wait(&self.device.context, value)
    }

    /// Decode one Annex B access unit (one picture). `pts` is passed through
    /// unchanged. Returns `None` for parameter-set-only input.
    pub fn decode_access_unit(
        &mut self,
        access_unit: &[u8],
        pts: i64,
    ) -> Result<Option<DecodedFrame>> {
        if self.codec == Codec::Hevc {
            return self.decode_hevc_access_unit(access_unit, pts);
        }
        let nals = bitstream::split_annexb(access_unit);
        if nals.is_empty() {
            return Err(Error::bitstream("access unit has no Annex B start code"));
        }
        let mut vcl: Vec<&[u8]> = Vec::new();
        for nal in &nals {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1f {
                7 => {
                    let sps = bitstream::parse_sps(nal)?;
                    self.sps_map.insert(sps.sps_id, sps);
                }
                8 => {
                    let pps = bitstream::parse_pps(nal)?;
                    self.pps_map.insert(pps.pps_id, pps);
                }
                1 | 5 => vcl.push(nal),
                _ => {}
            }
        }
        if vcl.is_empty() {
            return Ok(None);
        }
        let pps_id = slice_pps_id(vcl[0])?;
        let pps =
            self.pps_map.get(&pps_id).cloned().ok_or_else(|| {
                Error::bitstream(format!("slice references unknown PPS {pps_id}"))
            })?;
        let sps = self.sps_map.get(&pps.sps_id).cloned().ok_or_else(|| {
            Error::bitstream(format!("PPS references unknown SPS {}", pps.sps_id))
        })?;
        let first = parse_slice_header(vcl[0], &sps, &pps).map_err(|e| {
            Error::bitstream(format!("first slice header ({} bytes): {e}", vcl[0].len()))
        })?;
        if first.first_mb_in_slice != 0 {
            return Err(Error::unsupported_with_reason(
                FallbackReason::UnsupportedBitstreamFeature,
                "access unit starts in the middle of a picture (multi-slice AU split)",
            ));
        }
        if first.field_pic {
            return Err(Error::unsupported_with_reason(
                FallbackReason::InterlacedVideo,
                "interlaced H.264 fields",
            ));
        }
        self.ensure_decoder(&sps)?;
        if first.idr {
            self.refs.clear();
            self.poc.reset();
        }
        self.apply_mmco(&first, &sps)?;
        let (poc_top, poc_bottom) = self.poc.compute(&sps, &first)?;
        let reservation = self.allocate_slot()?;
        let slot = reservation.slot;
        let intra = first.is_intra();
        let mut pp = self.picture_params(&sps, &pps, &first, poc_top, poc_bottom, intra);
        pp.curr_pic = PicEntryH264::new(slot, false);

        // FM1: one start code + one complete slice NAL per slice, padded to 128.
        let mut bitstream = Vec::new();
        let mut slices = Vec::new();
        for nal in &vcl {
            let offset = bitstream.len() as u32;
            bitstream.extend_from_slice(&[0, 0, 1]);
            bitstream.extend_from_slice(nal);
            slices.push(SliceH264Short {
                bsnal_unit_data_location: offset,
                slice_bytes_in_buffer: 3 + nal.len() as u32,
                bad_slice_chopping: 0,
            });
        }
        let padding = (128 - bitstream.len() % 128) % 128;
        if padding > 0 {
            bitstream.resize(bitstream.len() + padding, 0);
            if let Some(last) = slices.last() {
                let (location, size) = (last.bsnal_unit_data_location, last.slice_bytes_in_buffer);
                *slices.last_mut().expect("slice exists") = SliceH264Short {
                    bsnal_unit_data_location: location,
                    slice_bytes_in_buffer: size + padding as u32,
                    bad_slice_chopping: 0,
                };
            }
        }
        if self.config.ConfigBitstreamRaw != 2 {
            return Err(Error::unsupported_with_reason(
                FallbackReason::DecoderConfigUnavailable,
                format!(
                    "driver only offers ConfigBitstreamRaw={} (long slice control); short slice control required",
                    self.config.ConfigBitstreamRaw
                ),
            ));
        }
        let decoder = self.decoder.as_ref().expect("decoder created").clone();
        let view = self.views[slot as usize].clone();
        let mb_count = sps.width_mbs * sps.height_mbs;
        // SAFETY: `decoder` and `view` belong to `self.device.video_context`; `FrameGuard` ensures
        // `DecoderEndFrame` runs on every exit path, and all uploaded buffers match the exact
        // `dxva.h` byte layouts validated by compile-time assertions.
        unsafe {
            self.begin_frame(&decoder, &view)?;
            let guard = FrameGuard::new(&self.device.video_context, &decoder);
            self.upload_buffer(&decoder, D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, &pp)?;
            self.upload_buffer(
                &decoder,
                D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                &QmatrixH264::default(),
            )?;
            self.upload_bytes(&decoder, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, &bitstream)?;
            self.upload_bytes(
                &decoder,
                D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
                slice_bytes(&slices),
            )?;
            let buffers = [
                buffer_desc(
                    D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
                    std::mem::size_of::<PicParamsH264>() as u32,
                    0,
                ),
                buffer_desc(
                    D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                    std::mem::size_of::<QmatrixH264>() as u32,
                    0,
                ),
                buffer_desc(
                    D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
                    bitstream.len() as u32,
                    mb_count,
                ),
                buffer_desc(
                    D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
                    std::mem::size_of_val(slices.as_slice()) as u32,
                    mb_count,
                ),
            ];
            self.device
                .video_context
                .SubmitDecoderBuffers(&decoder, &buffers)
                .map_err(|error| Error::decode(format!("SubmitDecoderBuffers: {error}")))?;
            guard.end()?;
        }
        self.status_report = self.status_report.wrapping_add(1);

        if first.nal_ref_idc != 0 {
            self.poc.commit(&first, poc_top);
            self.refs.push(RefFrame {
                slot,
                frame_num: first.frame_num,
                poc_top,
                poc_bottom,
            });
            while self.refs.len() > 16 {
                self.refs.remove(0);
            }
        }
        self.frames_decoded += 1;
        let lease = reservation.commit();
        Ok(Some(DecodedFrame {
            pts,
            slot,
            width: self.display_width,
            height: self.display_height,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            format: self.output_format,
            _lease: Some(lease),
        }))
    }

    fn decode_hevc_access_unit(
        &mut self,
        access_unit: &[u8],
        pts: i64,
    ) -> Result<Option<DecodedFrame>> {
        let nals = bitstream::split_annexb(access_unit);
        if nals.is_empty() {
            return Err(Error::bitstream("access unit has no Annex B start code"));
        }
        let mut vcl: Vec<&[u8]> = Vec::new();
        for nal in &nals {
            if nal.len() < 3 {
                continue;
            }
            let nal_type = (nal[0] >> 1) & 0x3f;
            match nal_type {
                32 => {
                    let _vps = nal;
                }
                33 => {
                    let sps = hevc::parse_sps(nal)?;
                    self.hevc_sps_map.insert(sps.sps_id, sps);
                }
                34 => {
                    let pps = hevc::parse_pps(nal)?;
                    self.hevc_pps_map.insert(pps.pps_id, pps);
                }
                0..=31 => vcl.push(nal),
                _ => {}
            }
        }
        if vcl.is_empty() {
            return Ok(None);
        }
        let pps_id = hevc::slice_pps_id(vcl[0])?;
        let pps = self.hevc_pps_map.get(&pps_id).cloned().ok_or_else(|| {
            Error::bitstream(format!("slice references unknown HEVC PPS {pps_id}"))
        })?;
        let sps = self.hevc_sps_map.get(&pps.sps_id).cloned().ok_or_else(|| {
            Error::bitstream(format!("HEVC PPS references unknown SPS {}", pps.sps_id))
        })?;
        let first = hevc::parse_slice(vcl[0], &sps, &pps).map_err(|e| {
            Error::bitstream(format!("HEVC first slice ({} bytes): {e}", vcl[0].len()))
        })?;
        if first.idr {
            self.hevc_refs.clear();
            self.hevc_poc.reset();
        }
        let poc = self.hevc_poc.compute(&sps, &first);
        self.ensure_decoder_hevc(&sps)?;
        let reservation = self.allocate_hevc_slot()?;
        let slot = reservation.slot;
        let pp = self.hevc_picture_params(&sps, &pps, &first, slot, poc)?;

        let mut bitstream = Vec::new();
        let mut slices = Vec::new();
        for nal in &vcl {
            let offset = bitstream.len() as u32;
            bitstream.extend_from_slice(&[0, 0, 1]);
            bitstream.extend_from_slice(nal);
            slices.push(SliceHevcShort {
                bsnal_unit_data_location: offset,
                slice_bytes_in_buffer: 3 + nal.len() as u32,
                bad_slice_chopping: 0,
            });
        }
        let padding = (128 - bitstream.len() % 128) % 128;
        if padding > 0 {
            bitstream.resize(bitstream.len() + padding, 0);
            if let Some(last) = slices.last() {
                let (location, size) = (last.bsnal_unit_data_location, last.slice_bytes_in_buffer);
                *slices.last_mut().expect("slice exists") = SliceHevcShort {
                    bsnal_unit_data_location: location,
                    slice_bytes_in_buffer: size + padding as u32,
                    bad_slice_chopping: 0,
                };
            }
        }
        let decoder = self.decoder.as_ref().expect("decoder created").clone();
        let view = self.views[slot as usize].clone();
        // SAFETY: `decoder` and `view` belong to `self.device.video_context`; `FrameGuard` ensures
        // `DecoderEndFrame` runs on every exit path, and all uploaded buffers match `dxva.h`.
        unsafe {
            self.begin_frame(&decoder, &view)?;
            let guard = FrameGuard::new(&self.device.video_context, &decoder);
            self.upload_buffer(&decoder, D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, &pp)?;
            self.upload_bytes(&decoder, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, &bitstream)?;
            self.upload_bytes(
                &decoder,
                D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
                hevc_slice_bytes(&slices),
            )?;
            let buffers = [
                buffer_desc(
                    D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS,
                    std::mem::size_of::<PicParamsHevc>() as u32,
                    0,
                ),
                buffer_desc(
                    D3D11_VIDEO_DECODER_BUFFER_BITSTREAM,
                    bitstream.len() as u32,
                    0,
                ),
                buffer_desc(
                    D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
                    std::mem::size_of_val(slices.as_slice()) as u32,
                    0,
                ),
            ];
            self.device
                .video_context
                .SubmitDecoderBuffers(&decoder, &buffers)
                .map_err(|error| Error::decode(format!("SubmitDecoderBuffers: {error}")))?;
            guard.end()?;
        }
        self.status_report = self.status_report.wrapping_add(1);
        self.hevc_poc.commit(&sps, &first, poc);
        self.hevc_refs.push(HevcRef { slot, poc });
        while self.hevc_refs.len() > 8 {
            self.hevc_refs.remove(0);
        }
        self.frames_decoded += 1;
        let lease = reservation.commit();
        Ok(Some(DecodedFrame {
            pts,
            slot,
            width: self.display_width,
            height: self.display_height,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            format: self.output_format,
            _lease: Some(lease),
        }))
    }

    fn ensure_decoder_hevc(&mut self, sps: &SpsHevc) -> Result<()> {
        let required_format = sps.output_format();
        let (coded_width, coded_height) = sps.coded_size();
        if self.decoder.is_some() {
            if self.coded_width != coded_width
                || self.coded_height != coded_height
                || self.output_format != required_format
            {
                let req = ReconfigureRequest {
                    codec: Codec::Hevc,
                    old_coded_width: self.coded_width,
                    old_coded_height: self.coded_height,
                    new_coded_width: coded_width,
                    new_coded_height: coded_height,
                    new_display_width: sps.width,
                    new_display_height: sps.height,
                    old_format: self.output_format,
                    new_format: required_format,
                };
                return Err(Error::reconfigure(
                    req,
                    format!(
                        "HEVC resolution change {}x{} ({}) -> {coded_width}x{coded_height} ({}, profile_idc={}) requires reconfigure",
                        self.coded_width,
                        self.coded_height,
                        self.output_format.name(),
                        required_format.name(),
                        sps.general_profile_idc,
                    ),
                ));
            }
            return Ok(());
        }

        // Select HEVC_VLD_MAIN (NV12) or HEVC_VLD_MAIN10 (P010) to match SPS bit depth.
        if self.output_format != required_format {
            let (profile, profile_name) =
                select_profile(&self.device, Codec::Hevc, required_format)?;
            self.profile = profile;
            self.profile_name = profile_name;
            self.output_format = required_format;
        }

        let (texture_width, texture_height) = align_surface_dimensions(coded_width, coded_height);
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: self.profile,
            SampleWidth: coded_width,
            SampleHeight: coded_height,
            OutputFormat: dxgi_format_for(self.output_format),
        };
        let (config, _) = choose_config(&self.device.video_device, &desc, self.codec)?;
        // SAFETY: `self.device.video_device` is valid; `desc` and `config` came from
        // `GetVideoDecoderConfig`.
        let decoder = unsafe { self.device.video_device.CreateVideoDecoder(&desc, &config) }?;
        let texture = create_output_texture(
            &self.device.device,
            texture_width,
            texture_height,
            self.output_format,
            true,
        )
        .or_else(|_| {
            create_output_texture(
                &self.device.device,
                texture_width,
                texture_height,
                self.output_format,
                false,
            )
        })?;
        let resource: ID3D11Resource = texture.cast()?;
        let mut views = Vec::with_capacity(ARRAY_SIZE);
        for slice in 0..ARRAY_SIZE as u32 {
            let view_desc = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                DecodeProfile: self.profile,
                ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VDOV { ArraySlice: slice },
                },
            };
            // SAFETY: `resource` is an `ARRAY_SIZE`-slice `D3D11_BIND_DECODER` texture created on
            // the same device and `slice < ARRAY_SIZE`.
            let view = unsafe {
                let mut view: Option<ID3D11VideoDecoderOutputView> = None;
                self.device.video_device.CreateVideoDecoderOutputView(
                    &resource,
                    &view_desc,
                    Some(&mut view),
                )?;
                view.ok_or_else(|| Error::device("HEVC output view was not created"))?
            };
            views.push(view);
        }
        let shared = shared_handle(&texture).ok();
        self.config = config;
        self.decoder = Some(decoder);
        self.texture = Some(texture);
        self.resource = Some(resource);
        self.views = views;
        self.shared_handle = shared;
        self.coded_width = coded_width;
        self.coded_height = coded_height;
        self.texture_width = texture_width;
        self.texture_height = texture_height;
        self.display_width = sps.width;
        self.display_height = sps.height;
        Ok(())
    }

    fn hevc_picture_params(
        &self,
        sps: &SpsHevc,
        pps: &PpsHevc,
        slice: &SliceHevc,
        slot: u32,
        poc: i32,
    ) -> Result<PicParamsHevc> {
        let mut pp = PicParamsHevc {
            pic_width_in_min_cbs_y: sps.min_cb_width as u16,
            pic_height_in_min_cbs_y: sps.min_cb_height as u16,
            format_and_sequence_info_flags: PicParamsHevc::encode_format_and_sequence_flags(
                sps.chroma_format_idc,
                sps.bit_depth_luma,
                sps.bit_depth_chroma,
                sps.log2_max_poc_lsb,
            ),
            curr_pic: PicEntryHevc(slot as u8),
            ..Default::default()
        };
        pp.sps_max_dec_pic_buffering_minus1 = sps.max_dec_pic_buffering_minus1 as u8;
        pp.log2_min_luma_coding_block_size_minus3 = sps.log2_min_cb_minus3 as u8;
        pp.log2_diff_max_min_luma_coding_block_size = sps.log2_diff_max_min_cb as u8;
        pp.log2_min_transform_block_size_minus2 = sps.log2_min_tb_minus2 as u8;
        pp.log2_diff_max_min_transform_block_size = sps.log2_diff_max_min_tb as u8;
        pp.max_transform_hierarchy_depth_inter = sps.max_transform_depth_inter as u8;
        pp.max_transform_hierarchy_depth_intra = sps.max_transform_depth_intra as u8;
        pp.num_short_term_ref_pic_sets = sps.num_short_term_rps as u8;
        pp.num_long_term_ref_pics_sps = 0;
        pp.num_ref_idx_l0_default_active_minus1 =
            slice.num_ref_idx_l0.saturating_sub(1).min(15) as u8;
        pp.num_ref_idx_l1_default_active_minus1 =
            slice.num_ref_idx_l1.saturating_sub(1).min(15) as u8;
        pp.init_qp_minus26 = pps.init_qp_minus26 as i8;
        pp.num_delta_pocs_of_ref_rps_idx = 0;
        pp.num_bits_for_short_term_rps_in_slice = slice.rps.bits as u16;
        pp.coding_param_tool_flags = u32::from(sps.scaling_list_enabled)
            | (u32::from(sps.amp_enabled) << 1)
            | (u32::from(sps.sao_enabled) << 2)
            | (u32::from(sps.pcm_enabled) << 3)
            | (u32::from(sps.long_term_ref_pics) << 17)
            | (u32::from(sps.temporal_mvp) << 18)
            | (u32::from(sps.strong_intra_smoothing) << 19)
            | (u32::from(pps.dependent_slice_segments) << 20)
            | (u32::from(pps.output_flag_present) << 21)
            | ((pps.num_extra_slice_header_bits) << 22)
            | (u32::from(pps.sign_data_hiding) << 25)
            | (u32::from(pps.cabac_init_present) << 26);
        pp.coding_setting_picture_property_flags = u32::from(pps.constrained_intra_pred)
            | (u32::from(pps.transform_skip) << 1)
            | (u32::from(pps.cu_qp_delta_enabled) << 2)
            | (u32::from(pps.slice_chroma_qp_offsets_present) << 3)
            | (u32::from(pps.weighted_pred) << 4)
            | (u32::from(pps.weighted_bipred) << 5)
            | (u32::from(pps.transquant_bypass) << 6)
            | (u32::from(pps.tiles_enabled) << 7)
            | (u32::from(pps.entropy_coding_sync) << 8)
            | (u32::from(pps.loop_filter_across_slices) << 11)
            | (u32::from(pps.deblocking_override_enabled) << 12)
            | (u32::from(pps.deblocking_disabled) << 13)
            | (u32::from(pps.lists_modification_present) << 14)
            | (u32::from(pps.slice_header_extension_present) << 15)
            | (u32::from(slice.irap) << 16)
            | (u32::from(slice.idr) << 17)
            | (u32::from(slice.is_intra()) << 18);
        pp.pps_cb_qp_offset = pps.cb_qp_offset as i8;
        pp.pps_cr_qp_offset = pps.cr_qp_offset as i8;
        pp.diff_cu_qp_delta_depth = pps.diff_cu_qp_delta_depth as u8;
        pp.pps_beta_offset_div2 = pps.beta_offset_div2 as i8;
        pp.pps_tc_offset_div2 = pps.tc_offset_div2 as i8;
        pp.log2_parallel_merge_level_minus2 = pps.log2_parallel_merge_level_minus2 as u8;
        pp.curr_pic_order_cnt_val = poc;
        for i in 0..15 {
            pp.ref_pic_list[i] = PicEntryHevc(0xff);
            pp.pic_order_cnt_val_list[i] = 0;
        }
        for (i, frame) in self.hevc_refs.iter().take(15).enumerate() {
            pp.ref_pic_list[i] = PicEntryHevc(frame.slot as u8);
            pp.pic_order_cnt_val_list[i] = frame.poc;
        }
        for i in 0..8 {
            pp.ref_pic_set_st_curr_before[i] = 0xff;
            pp.ref_pic_set_st_curr_after[i] = 0xff;
            pp.ref_pic_set_lt_curr[i] = 0xff;
        }
        let (before, after) = slice.rps.used_deltas();
        for (i, delta) in before.iter().take(8).enumerate() {
            let target = poc + delta;
            pp.ref_pic_set_st_curr_before[i] = self
                .hevc_refs
                .iter()
                .take(15)
                .position(|frame| frame.poc == target)
                .ok_or_else(|| {
                    Error::decode(format!(
                        "HEVC RPS reference POC {target} is outside the retained DPB window"
                    ))
                })? as u8;
        }
        for (i, delta) in after.iter().take(8).enumerate() {
            let target = poc + delta;
            pp.ref_pic_set_st_curr_after[i] = self
                .hevc_refs
                .iter()
                .take(15)
                .position(|frame| frame.poc == target)
                .ok_or_else(|| {
                    Error::decode(format!(
                        "HEVC RPS reference POC {target} is outside the retained DPB window"
                    ))
                })? as u8;
        }
        pp.status_report_feedback_number = self.status_report.wrapping_add(1);
        Ok(pp)
    }

    fn allocate_hevc_slot(&mut self) -> Result<SlotReservation> {
        let busy: Vec<u32> = self.hevc_refs.iter().map(|frame| frame.slot).collect();
        let pool = Arc::clone(&self.slots);
        let mut state = pool
            .lock()
            .map_err(|_| Error::decode("output slot pool is poisoned"))?;
        let slot = state
            .acquire(&busy, &mut self.last_slot)
            .ok_or_else(|| Error::decode("no free D3D11VA output slice (leased or referenced)"))?;
        drop(state);
        Ok(SlotReservation {
            slot,
            pool,
            committed: false,
        })
    }

    fn ensure_staging(&mut self) -> Result<()> {
        if self.staging_resource.is_none() {
            let staging = create_staging_texture(
                &self.device.device,
                self.texture_width,
                self.texture_height,
                self.output_format,
            )?;
            let staging_resource: ID3D11Resource = staging.cast()?;
            self.staging = Some(staging);
            self.staging_resource = Some(staging_resource);
        }
        Ok(())
    }

    /// Copy one decoded picture's visible 8-bit luma plane to the CPU.
    /// Verification/probing only; never used on the hot render path.
    pub fn read_luma(&mut self, frame: &DecodedFrame) -> Result<LumaPlane> {
        if self.output_format == OutputFormat::P010 {
            let plane16 = self.read_luma_u16(frame)?;
            let data: Vec<u8> = plane16.data.iter().map(|&w| (w >> 8) as u8).collect();
            let mut hash = 0xcbf29ce484222325u64;
            let mut min = 255u8;
            let mut max = 0u8;
            let mut sum = 0u64;
            for &value in &data {
                hash = (hash ^ value as u64).wrapping_mul(0x100000001b3);
                min = min.min(value);
                max = max.max(value);
                sum += value as u64;
            }
            return Ok(LumaPlane {
                width: plane16.width,
                height: plane16.height,
                data,
                min,
                max,
                mean: sum as f64 / (plane16.width * plane16.height) as f64,
                hash,
            });
        }
        self.ensure_staging()?;
        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| Error::decode("decoder has not produced a texture"))?;
        let staging_resource = self
            .staging_resource
            .as_ref()
            .ok_or_else(|| Error::decode("decoder has no staging resource"))?;
        let width = self.display_width as usize;
        let height = self.display_height as usize;
        let subresource = frame.slot;
        // SAFETY: `staging_resource` is a `D3D11_USAGE_STAGING` NV12 texture matching `texture`'s
        // dimensions; `Map`/`Unmap` brackets all reads, and `width <= pitch` for each of `height`
        // luma rows.
        unsafe {
            self.device.context.CopySubresourceRegion(
                staging_resource,
                0,
                0,
                0,
                0,
                texture,
                subresource,
                None,
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.device
                .context
                .Map(staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let mut data = Vec::with_capacity(width * height);
            let pitch = mapped.RowPitch as usize;
            for row in 0..height {
                let src = (mapped.pData as *const u8).add(row * pitch);
                data.extend_from_slice(std::slice::from_raw_parts(src, width));
            }
            self.device.context.Unmap(staging_resource, 0);
            if data.len() != width * height {
                return Err(Error::decode("luma readback size mismatch"));
            }
            let mut hash = 0xcbf29ce484222325u64;
            let mut min = 255u8;
            let mut max = 0u8;
            let mut sum = 0u64;
            for &value in &data {
                hash = (hash ^ value as u64).wrapping_mul(0x100000001b3);
                min = min.min(value);
                max = max.max(value);
                sum += value as u64;
            }
            Ok(LumaPlane {
                width,
                height,
                data,
                min,
                max,
                mean: sum as f64 / (width * height) as f64,
                hash,
            })
        }
    }

    /// Copy one decoded `P010` picture's visible 16-bit luma plane (10 active
    /// bits in the MSBs) to the CPU. Verification/probing only.
    pub fn read_luma_u16(&mut self, frame: &DecodedFrame) -> Result<LumaPlane16> {
        if self.output_format != OutputFormat::P010 {
            return Err(Error::decode(
                "read_luma_u16 requires a 10-bit P010 decoder surface",
            ));
        }
        self.ensure_staging()?;
        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| Error::decode("decoder has not produced a texture"))?;
        let staging_resource = self
            .staging_resource
            .as_ref()
            .ok_or_else(|| Error::decode("decoder has no staging resource"))?;
        let width = self.display_width as usize;
        let height = self.display_height as usize;
        let subresource = frame.slot;
        // SAFETY: `staging_resource` is a `D3D11_USAGE_STAGING` P010 texture matching `texture`'s
        // dimensions; `Map`/`Unmap` brackets all reads, and `width * 2 <= pitch` for each of
        // `height` luma rows.
        unsafe {
            self.device.context.CopySubresourceRegion(
                staging_resource,
                0,
                0,
                0,
                0,
                texture,
                subresource,
                None,
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.device
                .context
                .Map(staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let mut data = Vec::with_capacity(width * height);
            let pitch = mapped.RowPitch as usize;
            for row in 0..height {
                let row_bytes = std::slice::from_raw_parts(
                    (mapped.pData as *const u8).add(row * pitch),
                    width * 2,
                );
                for &chunk in row_bytes.as_chunks::<2>().0 {
                    data.push(u16::from_le_bytes(chunk));
                }
            }
            self.device.context.Unmap(staging_resource, 0);
            let mut hash = 0xcbf29ce484222325u64;
            let mut min_10bit = 1023u16;
            let mut max_10bit = 0u16;
            let mut sum = 0u64;
            for &word in &data {
                let v10 = word >> 6;
                hash = (hash ^ word as u64).wrapping_mul(0x100000001b3);
                min_10bit = min_10bit.min(v10);
                max_10bit = max_10bit.max(v10);
                sum += v10 as u64;
            }
            Ok(LumaPlane16 {
                width,
                height,
                data,
                min_10bit,
                max_10bit,
                mean_10bit: sum as f64 / (width * height) as f64,
                hash,
            })
        }
    }

    pub fn begin_gpu_timing(&mut self) -> Result<()> {
        if self.timing.is_none() {
            self.timing = Some((
                create_query(&self.device.device, D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                create_query(&self.device.device, D3D11_QUERY_TIMESTAMP)?,
                create_query(&self.device.device, D3D11_QUERY_TIMESTAMP)?,
            ));
        }
        let (disjoint, start, _) = self.timing.as_ref().expect("queries created");
        // SAFETY: `disjoint` and `start` are valid queries created on `self.device.device`.
        unsafe {
            self.device.context.Begin(disjoint);
            self.device.context.End(start);
        }
        Ok(())
    }

    /// GPU milliseconds for the work submitted since `begin_gpu_timing`.
    /// Returns `None` when the driver reports a disjoint counter.
    pub fn end_gpu_timing(&mut self) -> Result<Option<f64>> {
        if self.timing.is_none() {
            return Ok(None);
        }
        if self.sync_resource.is_none() {
            let sync_texture = create_sync_texture(&self.device.device, self.output_format)?;
            let sync_resource: ID3D11Resource = sync_texture.cast()?;
            self.sync_texture = Some(sync_texture);
            self.sync_resource = Some(sync_resource);
        }
        let (disjoint, _, end) = self.timing.as_ref().expect("timing exists");
        // SAFETY: `disjoint`, `start`, and `end` are valid queries on `self.device.context`.
        unsafe {
            self.device.context.End(end);
            self.device.context.End(disjoint);
            self.device.context.Flush();
        }
        self.sync_gpu();
        let (disjoint, start, end) = self.timing.as_ref().expect("timing exists");
        let mut data = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        for _ in 0..1000 {
            // SAFETY: `data` matches `D3D11_QUERY_TIMESTAMP_DISJOINT` and size is exact.
            unsafe {
                self.device.context.GetData(
                    disjoint,
                    Some(&mut data as *mut _ as *mut c_void),
                    std::mem::size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32,
                    0,
                )?;
            }
            if data.Frequency != 0 {
                break;
            }
            // SAFETY: `self.device.context` is a valid immediate context.
            unsafe { self.device.context.Flush() };
            std::thread::yield_now();
        }
        if data.Frequency == 0 || data.Disjoint.as_bool() {
            return Ok(None);
        }
        let mut ticks = [0u64; 2];
        // SAFETY: `ticks[0]` and `ticks[1]` match `D3D11_QUERY_TIMESTAMP` (`u64`) and size is exact.
        unsafe {
            self.device.context.GetData(
                start,
                Some(&mut ticks[0] as *mut u64 as *mut c_void),
                std::mem::size_of::<u64>() as u32,
                0,
            )?;
            self.device.context.GetData(
                end,
                Some(&mut ticks[1] as *mut u64 as *mut c_void),
                std::mem::size_of::<u64>() as u32,
                0,
            )?;
        }
        let delta = ticks[1].saturating_sub(ticks[0]);
        Ok(Some(delta as f64 * 1000.0 / data.Frequency as f64))
    }

    /// Insert a 2x2 copy behind the submitted decode work and map it so
    /// timestamp queries finish cleanly (benchmark/timing path only).
    fn sync_gpu(&self) {
        let (Some(texture), Some(sync_resource)) = (&self.texture, &self.sync_resource) else {
            return;
        };
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: 2,
            bottom: 2,
            back: 1,
        };
        // SAFETY: `sync_resource` is a 2x2 staging texture of the same format as `texture`;
        // `region` is strictly within `[0..2, 0..2]`.
        unsafe {
            self.device.context.CopySubresourceRegion(
                sync_resource,
                0,
                0,
                0,
                0,
                texture,
                0,
                Some(&region),
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if self
                .device
                .context
                .Map(sync_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .is_ok()
            {
                self.device.context.Unmap(sync_resource, 0);
            }
        }
    }

    fn ensure_decoder(&mut self, sps: &Sps) -> Result<()> {
        let coded_width = sps.width_mbs * 16;
        let coded_height = sps.height_mbs * 16;
        if self.decoder.is_some() {
            if self.coded_width != coded_width || self.coded_height != coded_height {
                let req = ReconfigureRequest {
                    codec: Codec::H264,
                    old_coded_width: self.coded_width,
                    old_coded_height: self.coded_height,
                    new_coded_width: coded_width,
                    new_coded_height: coded_height,
                    new_display_width: sps.width,
                    new_display_height: sps.height,
                    old_format: self.output_format,
                    new_format: OutputFormat::Nv12,
                };
                return Err(Error::reconfigure(
                    req,
                    format!(
                        "H.264 resolution change {}x{} -> {coded_width}x{coded_height} requires reconfigure",
                        self.coded_width, self.coded_height
                    ),
                ));
            }
            return Ok(());
        }
        let (texture_width, texture_height) = align_surface_dimensions(coded_width, coded_height);
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: self.profile,
            SampleWidth: coded_width,
            SampleHeight: coded_height,
            OutputFormat: DXGI_FORMAT_NV12,
        };
        let (config, _) = choose_config(&self.device.video_device, &desc, self.codec)?;
        // SAFETY: `self.device.video_device` is valid; `desc` and `config` came from
        // `GetVideoDecoderConfig`.
        let decoder = unsafe { self.device.video_device.CreateVideoDecoder(&desc, &config) }?;
        let texture = create_output_texture(
            &self.device.device,
            texture_width,
            texture_height,
            OutputFormat::Nv12,
            true,
        )
        .or_else(|_| {
            create_output_texture(
                &self.device.device,
                texture_width,
                texture_height,
                OutputFormat::Nv12,
                false,
            )
        })?;
        let resource: ID3D11Resource = texture.cast()?;
        let mut views = Vec::with_capacity(ARRAY_SIZE);
        for slice in 0..ARRAY_SIZE as u32 {
            let view_desc = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                DecodeProfile: self.profile,
                ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VDOV { ArraySlice: slice },
                },
            };
            // SAFETY: `resource` is an `ARRAY_SIZE`-slice `D3D11_BIND_DECODER` texture created on
            // the same device and `slice < ARRAY_SIZE`.
            let view = unsafe {
                let mut view: Option<ID3D11VideoDecoderOutputView> = None;
                self.device.video_device.CreateVideoDecoderOutputView(
                    &resource,
                    &view_desc,
                    Some(&mut view),
                )?;
                view.ok_or_else(|| Error::device("output view was not created"))?
            };
            views.push(view);
        }
        let shared = shared_handle(&texture).ok();
        self.config = config;
        self.decoder = Some(decoder);
        self.texture = Some(texture);
        self.resource = Some(resource);
        self.views = views;
        self.shared_handle = shared;
        self.coded_width = coded_width;
        self.coded_height = coded_height;
        self.texture_width = texture_width;
        self.texture_height = texture_height;
        self.display_width = sps.width;
        self.display_height = sps.height;
        Ok(())
    }

    fn picture_params(
        &self,
        sps: &Sps,
        pps: &Pps,
        slice: &SliceHeader,
        poc_top: i32,
        poc_bottom: i32,
        intra: bool,
    ) -> PicParamsH264 {
        let mut pp = PicParamsH264 {
            frame_width_in_mbs_minus1: (sps.width_mbs - 1) as u16,
            frame_height_in_mbs_minus1: (sps.height_mbs - 1) as u16,
            num_ref_frames: sps.max_num_ref_frames as u8,
            bit_fields: ((sps.chroma_format_idc as u16) << 4)
                | (u16::from(slice.nal_ref_idc != 0) << 6)
                | (u16::from(pps.constrained_intra_pred) << 7)
                | (u16::from(pps.weighted_pred) << 8)
                | ((pps.weighted_bipred_idc as u16) << 9)
                | (1 << 11)
                | (u16::from(sps.frame_mbs_only) << 12)
                | (((sps.level_idc >= 31) as u16) << 14)
                | (u16::from(intra) << 15),
            ..Default::default()
        };
        pp.reserved16_bits = 3;
        pp.status_report_feedback_number = self.status_report.wrapping_add(1);
        pp.pic_init_qs_minus26 = (pps.pic_init_qs - 26) as i8;
        pp.chroma_qp_index_offset = pps.chroma_qp_index_offset as i8;
        pp.second_chroma_qp_index_offset = pps.second_chroma_qp_index_offset as i8;
        pp.continuation_flag = 1;
        pp.pic_init_qp_minus26 = (pps.pic_init_qp - 26) as i8;
        pp.num_ref_idx_l0_active_minus1 = if slice.is_intra() {
            0
        } else {
            slice.num_ref_idx_l0.saturating_sub(1).min(31) as u8
        };
        pp.num_ref_idx_l1_active_minus1 = if slice.is_b() {
            slice.num_ref_idx_l1.saturating_sub(1).min(31) as u8
        } else {
            0
        };
        pp.frame_num = slice.frame_num as u16;
        pp.log2_max_frame_num_minus4 = (sps.log2_max_frame_num - 4) as u8;
        pp.pic_order_cnt_type = sps.poc_type as u8;
        pp.log2_max_pic_order_cnt_lsb_minus4 = (sps.log2_max_poc_lsb.saturating_sub(4)) as u8;
        pp.delta_pic_order_always_zero_flag = u8::from(sps.delta_pic_order_always_zero);
        pp.direct_8x8_inference_flag = u8::from(sps.direct_8x8);
        pp.entropy_coding_mode_flag = u8::from(pps.entropy_coding);
        pp.pic_order_present_flag = u8::from(pps.bottom_field_pic_order_present);
        pp.deblocking_filter_control_present_flag = u8::from(pps.deblocking_present);
        pp.redundant_pic_cnt_present_flag = u8::from(pps.redundant_pic_cnt_present);
        pp.curr_field_order_cnt = [poc_top, poc_bottom];
        for i in 0..16 {
            pp.ref_frame_list[i] = PicEntryH264::INVALID;
            pp.field_order_cnt_list[i] = [0, 0];
            pp.frame_num_list[i] = 0;
        }
        for (i, frame) in self.refs.iter().take(16).enumerate() {
            pp.ref_frame_list[i] = PicEntryH264::new(frame.slot, false);
            pp.field_order_cnt_list[i] = [frame.poc_top, frame.poc_bottom];
            pp.frame_num_list[i] = frame.frame_num as u16;
            pp.used_for_reference_flags |= 0b11 << (2 * i);
        }
        pp
    }

    fn apply_mmco(&mut self, slice: &SliceHeader, sps: &Sps) -> Result<()> {
        for op in &slice.mmco {
            match *op {
                Mmco::RemoveShort(diff) => {
                    let mask = if sps.log2_max_frame_num >= 32 {
                        u32::MAX
                    } else {
                        (1u32 << sps.log2_max_frame_num) - 1
                    };
                    let target = slice.frame_num.wrapping_sub(diff + 1) & mask;
                    self.refs.retain(|frame| frame.frame_num != target);
                }
                Mmco::ClearAll => self.refs.clear(),
            }
        }
        Ok(())
    }

    fn allocate_slot(&mut self) -> Result<SlotReservation> {
        let busy: Vec<u32> = self.refs.iter().map(|frame| frame.slot).collect();
        let pool = Arc::clone(&self.slots);
        let mut state = pool
            .lock()
            .map_err(|_| Error::decode("output slot pool is poisoned"))?;
        let slot = state
            .acquire(&busy, &mut self.last_slot)
            .ok_or_else(|| Error::decode("no free D3D11VA output slice (leased or referenced)"))?;
        drop(state);
        Ok(SlotReservation {
            slot,
            pool,
            committed: false,
        })
    }

    /// E_PENDING means every output surface is still in the GPU pipeline.
    fn begin_frame(
        &self,
        decoder: &ID3D11VideoDecoder,
        view: &ID3D11VideoDecoderOutputView,
    ) -> Result<()> {
        for attempt in 0..1000 {
            // SAFETY: `decoder` and `view` belong to `self.device.video_context`.
            match unsafe {
                self.device
                    .video_context
                    .DecoderBeginFrame(decoder, view, 0, None)
            } {
                Ok(()) => return Ok(()),
                Err(error) if is_pending(&error) && attempt < 999 => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(error) => {
                    return Err(Error::decode(format!("DecoderBeginFrame: {error}")));
                }
            }
        }
        Err(Error::decode("DecoderBeginFrame stayed E_PENDING"))
    }

    /// SAFETY: `T` must be a `#[repr(C)]` POD DXVA parameter struct with no
    /// uninitialized padding bytes.
    unsafe fn upload_buffer<T>(
        &self,
        decoder: &ID3D11VideoDecoder,
        kind: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_DECODER_BUFFER_TYPE,
        value: &T,
    ) -> Result<()> {
        // SAFETY: Caller guarantees `T` is a POD `repr(C)` struct with initialized bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>())
        };
        // SAFETY: Forwarded from active `DecoderBeginFrame` scope.
        unsafe { self.upload_bytes(decoder, kind, bytes) }
    }

    /// SAFETY: Must be called inside an active `DecoderBeginFrame` / `DecoderEndFrame` pair.
    unsafe fn upload_bytes(
        &self,
        decoder: &ID3D11VideoDecoder,
        kind: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_DECODER_BUFFER_TYPE,
        bytes: &[u8],
    ) -> Result<()> {
        let mut size = 0u32;
        let mut data: *mut c_void = ptr::null_mut();
        // SAFETY: `GetDecoderBuffer` returns a driver-mapped writable buffer of `size` bytes,
        // verified non-null and `>= bytes.len()` before copying, and always released via
        // `ReleaseDecoderBuffer`.
        unsafe {
            self.device
                .video_context
                .GetDecoderBuffer(decoder, kind, &mut size, &mut data)?;
            if data.is_null() || size < bytes.len() as u32 {
                let _ = self
                    .device
                    .video_context
                    .ReleaseDecoderBuffer(decoder, kind);
                return Err(Error::decode(format!(
                    "decoder buffer {kind:?} too small: {} < {}",
                    size,
                    bytes.len()
                )));
            }
            ptr::copy_nonoverlapping(bytes.as_ptr(), data as *mut u8, bytes.len());
            self.device
                .video_context
                .ReleaseDecoderBuffer(decoder, kind)?;
        }
        Ok(())
    }
}

impl Drop for HwDecoder {
    fn drop(&mut self) {
        if let Some(handle) = self.shared_handle.take() {
            // SAFETY: `handle` is exclusively owned by `self.shared_handle` and closed once.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

fn is_pending(error: &windows::core::Error) -> bool {
    error.code().0 == 0x8000_000A_u32 as i32
}

fn buffer_desc(
    kind: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_DECODER_BUFFER_TYPE,
    size: u32,
    mb_count: u32,
) -> D3D11_VIDEO_DECODER_BUFFER_DESC {
    D3D11_VIDEO_DECODER_BUFFER_DESC {
        BufferType: kind,
        DataSize: size,
        NumMBsInBuffer: mb_count,
        ..Default::default()
    }
}

fn slice_bytes(slices: &[SliceH264Short]) -> &[u8] {
    // SAFETY: `SliceH264Short` is `#[repr(C, packed(1))]` POD with no padding bytes.
    unsafe {
        std::slice::from_raw_parts(slices.as_ptr() as *const u8, std::mem::size_of_val(slices))
    }
}

fn hevc_slice_bytes(slices: &[SliceHevcShort]) -> &[u8] {
    // SAFETY: `SliceHevcShort` is `#[repr(C, packed(1))]` POD with no padding bytes.
    unsafe {
        std::slice::from_raw_parts(slices.as_ptr() as *const u8, std::mem::size_of_val(slices))
    }
}

fn align_up(value: u32, alignment: u32) -> u32 {
    value.div_ceil(alignment) * alignment
}

fn create_device() -> Result<Device> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    // SAFETY: Valid stack references and null default adapter passed to `D3D11CreateDevice`.
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| {
            Error::unsupported_with_reason(
                FallbackReason::DeviceUnavailable,
                format!("D3D11CreateDevice: {e}"),
            )
        })?;
    }
    let device = device.ok_or_else(|| Error::device("D3D11CreateDevice returned no device"))?;
    let context = context.ok_or_else(|| Error::device("D3D11CreateDevice returned no context"))?;
    // SAFETY: Enabling multithread protection on a valid `ID3D11DeviceContext` is safe.
    unsafe {
        if let Ok(multithread) = context.cast::<ID3D11Multithread>() {
            let _ = multithread.SetMultithreadProtected(true);
        }
    }
    let video_device = device
        .cast::<ID3D11VideoDevice>()
        .map_err(|e| Error::device(format!("ID3D11VideoDevice: {e}")))?;
    let video_context = context
        .cast::<ID3D11VideoContext>()
        .map_err(|e| Error::device(format!("ID3D11VideoContext: {e}")))?;
    // SAFETY: `device` is valid; `GetAdapter` and `GetDesc` inspect adapter metadata only.
    let (adapter, adapter_luid) = unsafe {
        let dxgi = device.cast::<IDXGIDevice>().ok();
        dxgi.and_then(|dxgi| dxgi.GetAdapter().ok())
            .and_then(|adapter| adapter.GetDesc().ok())
            .map(|desc| {
                let len = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                (
                    String::from_utf16_lossy(&desc.Description[..len]),
                    (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart),
                )
            })
            .unwrap_or_else(|| ("unknown adapter".into(), (0, 0)))
    };
    Ok(Device {
        device,
        context,
        video_device,
        video_context,
        adapter,
        adapter_luid,
    })
}

fn enumerate_profiles(video_device: &ID3D11VideoDevice) -> Vec<GUID> {
    let mut profiles = Vec::new();
    // SAFETY: `video_device` is a valid `ID3D11VideoDevice`.
    let count = unsafe { video_device.GetVideoDecoderProfileCount() };
    for index in 0..count {
        // SAFETY: `index < count` as reported by `GetVideoDecoderProfileCount`.
        if let Ok(guid) = unsafe { video_device.GetVideoDecoderProfile(index) } {
            profiles.push(guid);
        }
    }
    profiles
}

fn check_decoder_format(
    video_device: &ID3D11VideoDevice,
    profile: &GUID,
    format: DXGI_FORMAT,
) -> bool {
    // SAFETY: `video_device` is valid and `profile` is a valid GUID reference.
    unsafe { video_device.CheckVideoDecoderFormat(profile, format) }
        .map(|ok| ok.as_bool())
        .unwrap_or(false)
}

fn check_shared_surface_support(device: &ID3D11Device) -> (bool, bool) {
    let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
    // SAFETY: `options` matches `D3D11_FEATURE_D3D11_OPTIONS` with exact byte size.
    let ext = unsafe {
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_D3D11_OPTIONS,
                &mut options as *mut _ as *mut c_void,
                size_of_val(&options) as u32,
            )
            .is_ok()
    } && options.ExtendedResourceSharing.as_bool();

    let mut options4 = D3D11_FEATURE_DATA_D3D11_OPTIONS4::default();
    // SAFETY: `options4` matches `D3D11_FEATURE_D3D11_OPTIONS4` with exact byte size.
    let ext_nv12 = unsafe {
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_D3D11_OPTIONS4,
                &mut options4 as *mut _ as *mut c_void,
                size_of_val(&options4) as u32,
            )
            .is_ok()
    } && options4.ExtendedNV12SharedTextureSupported.as_bool();

    let mut options5 = D3D11_FEATURE_DATA_D3D11_OPTIONS5::default();
    // SAFETY: `options5` matches `D3D11_FEATURE_D3D11_OPTIONS5` with exact byte size.
    let tier2 = unsafe {
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_D3D11_OPTIONS5,
                &mut options5 as *mut _ as *mut c_void,
                size_of_val(&options5) as u32,
            )
            .is_ok()
    } && options5.SharedResourceTier.0 >= D3D11_SHARED_RESOURCE_TIER_2.0;

    let shared_nv12 = ext && ext_nv12 && tier2;
    // SAFETY: `device` is valid; `CheckFormatSupport` queries `DXGI_FORMAT_P010`.
    let p010_tex2d = unsafe { device.CheckFormatSupport(DXGI_FORMAT_P010) }
        .map(|flags| flags & (D3D11_FORMAT_SUPPORT_TEXTURE2D.0 as u32) != 0)
        .unwrap_or(false);
    let shared_p010 = shared_nv12 && p010_tex2d;
    (shared_nv12, shared_p010)
}

fn select_profile(
    device: &Device,
    codec: Codec,
    output_format: OutputFormat,
) -> Result<(GUID, String)> {
    let profiles = enumerate_profiles(&device.video_device);
    let preferred: &[(GUID, &str)] = match (codec, output_format) {
        (Codec::H264, OutputFormat::Nv12) => {
            &[(D3D11_DECODER_PROFILE_H264_VLD_NOFGT, "H264_VLD_NOFGT")]
        }
        (Codec::H264, OutputFormat::P010) => {
            return Err(Error::unsupported_with_reason(
                FallbackReason::UnsupportedBitDepth,
                "10-bit P010 H.264 is not supported by D3D11VA",
            ));
        }
        (Codec::Hevc, OutputFormat::Nv12) => {
            &[(D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, "HEVC_VLD_MAIN")]
        }
        (Codec::Hevc, OutputFormat::P010) => {
            &[(D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10, "HEVC_VLD_MAIN10")]
        }
    };
    let dxgi_format = dxgi_format_for(output_format);
    for (guid, name) in preferred {
        if !profiles.iter().any(|p| p == guid) {
            continue;
        }
        if check_decoder_format(&device.video_device, guid, dxgi_format) {
            return Ok((*guid, (*name).to_string()));
        }
    }
    Err(Error::unsupported_with_reason(
        FallbackReason::HardwareProfileUnavailable,
        format!(
            "{} has no {} D3D11VA decoder for {codec:?}; {} profiles reported",
            device.adapter,
            output_format.name(),
            profiles.len()
        ),
    ))
}

fn choose_config(
    video_device: &ID3D11VideoDevice,
    desc: &D3D11_VIDEO_DECODER_DESC,
    codec: Codec,
) -> Result<(D3D11_VIDEO_DECODER_CONFIG, u32)> {
    // SAFETY: `video_device` is valid and `desc` describes a probed profile/format.
    let count = unsafe { video_device.GetVideoDecoderConfigCount(desc) }
        .map_err(|e| Error::device(format!("GetVideoDecoderConfigCount: {e}")))?;
    let mut short = None;
    let mut long = None;
    let mut raws = Vec::new();
    for index in 0..count {
        let mut config = D3D11_VIDEO_DECODER_CONFIG::default();
        // SAFETY: `index < count` as reported by `GetVideoDecoderConfigCount`.
        if unsafe { video_device.GetVideoDecoderConfig(desc, index, &mut config) }.is_err() {
            continue;
        }
        raws.push(config.ConfigBitstreamRaw);
        if config.ConfigBitstreamRaw == 2 {
            short = Some(config);
        } else if config.ConfigBitstreamRaw == 1 {
            long = Some(config);
        }
    }
    if let Some(config) = short {
        return Ok((config, count));
    }
    if codec == Codec::Hevc {
        if let Some(config) = long {
            return Ok((config, count));
        }
    }
    if let Some(config) = long {
        return Ok((config, count));
    }
    Err(Error::unsupported_with_reason(
        FallbackReason::DecoderConfigUnavailable,
        format!(
            "driver reported {count} decoder configs with ConfigBitstreamRaw {raws:?}; none usable"
        ),
    ))
}

fn create_output_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: OutputFormat,
    shared: bool,
) -> Result<ID3D11Texture2D> {
    let misc = if shared {
        D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE
    } else {
        windows::Win32::Graphics::Direct3D11::D3D11_RESOURCE_MISC_FLAG(0)
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: ARRAY_SIZE as u32,
        Format: dxgi_format_for(format),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_DECODER.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: misc.0 as u32,
    };
    let mut texture = None;
    // SAFETY: `device` is valid; `desc` describes an `ARRAY_SIZE`-slice decoder output texture.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(|e| {
                Error::device(format!(
                    "CreateTexture2D {width}x{height} {}: {e}",
                    format.name()
                ))
            })?;
    }
    texture.ok_or_else(|| Error::device("CreateTexture2D returned no texture"))
}

fn create_staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: OutputFormat,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: dxgi_format_for(format),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: `device` is valid; `desc` describes a single-slice staging texture.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(|e| Error::device(format!("CreateTexture2D staging: {e}")))?;
    }
    texture.ok_or_else(|| Error::device("CreateTexture2D staging returned no texture"))
}

fn create_sync_texture(device: &ID3D11Device, format: OutputFormat) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 2,
        Height: 2,
        MipLevels: 1,
        ArraySize: 1,
        Format: dxgi_format_for(format),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: `device` is valid; `desc` describes a 2x2 staging sync texture.
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(|e| Error::device(format!("CreateTexture2D sync: {e}")))?;
    }
    texture.ok_or_else(|| Error::device("CreateTexture2D sync returned no texture"))
}

fn shared_handle_generic_all(texture: &ID3D11Texture2D) -> Result<HANDLE> {
    let resource: IDXGIResource1 = texture
        .cast()
        .map_err(|e| Error::device(format!("IDXGIResource1: {e}")))?;
    // SAFETY: `resource` is a `SHARED_NTHANDLE` texture; `GENERIC_ALL` is required for D3D12
    // `OpenSharedHandle`. Caller owns and closes the returned NT handle.
    unsafe {
        resource
            .CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())
            .map_err(|e| Error::device(format!("CreateSharedHandle(GENERIC_ALL): {e}")))
    }
}

fn shared_handle(texture: &ID3D11Texture2D) -> Result<HANDLE> {
    if let Ok(handle) = shared_handle_generic_all(texture) {
        return Ok(handle);
    }
    let resource: IDXGIResource1 = texture
        .cast()
        .map_err(|e| Error::device(format!("IDXGIResource1: {e}")))?;
    // SAFETY: `resource` is a `SHARED_NTHANDLE` texture; caller owns and closes the returned NT
    // handle.
    unsafe {
        resource
            .CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                PCWSTR::null(),
            )
            .map_err(|e| Error::device(format!("CreateSharedHandle: {e}")))
    }
}

fn create_query(
    device: &ID3D11Device,
    kind: windows::Win32::Graphics::Direct3D11::D3D11_QUERY,
) -> Result<ID3D11Query> {
    let desc = D3D11_QUERY_DESC {
        Query: kind,
        MiscFlags: 0,
    };
    let mut query = None;
    // SAFETY: `device` is valid; `desc` specifies a valid timestamp query type.
    unsafe {
        device
            .CreateQuery(&desc, Some(&mut query))
            .map_err(|e| Error::device(format!("CreateQuery: {e}")))?;
    }
    query.ok_or_else(|| Error::device("CreateQuery returned no query"))
}

impl From<windows::core::Error> for Error {
    fn from(error: windows::core::Error) -> Self {
        Error::device(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_in_flight_leases_hold_distinct_slots_until_dropped() {
        let pool = Arc::new(Mutex::new(SlotState::default()));
        let mut last = 0;
        let mut leases = Vec::new();
        for _ in 0..2 {
            let slot = pool
                .lock()
                .unwrap()
                .acquire(&[], &mut last)
                .expect("free slot");
            leases.push(FrameLease {
                slot,
                pool: Arc::clone(&pool),
            });
        }
        assert_ne!(
            leases[0].slot, leases[1].slot,
            "two live frames share a slot"
        );

        while leases.len() < ARRAY_SIZE {
            let slot = pool
                .lock()
                .unwrap()
                .acquire(&[], &mut last)
                .expect("free slot");
            leases.push(FrameLease {
                slot,
                pool: Arc::clone(&pool),
            });
        }
        assert!(
            pool.lock().unwrap().acquire(&[], &mut last).is_none(),
            "a fully leased pool must not hand out another slot"
        );

        let released = leases.remove(0).slot;
        assert_eq!(
            pool.lock().unwrap().acquire(&[], &mut last),
            Some(released),
            "only the released slot may be reused"
        );
    }

    #[test]
    fn referenced_slots_are_not_allocated() {
        let mut state = SlotState::default();
        let mut last = 0;
        let first = state.acquire(&[], &mut last).unwrap();
        let second = state.acquire(&[first], &mut last).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn slot_state_reset_clears_in_flight_flags() {
        let mut state = SlotState::default();
        let mut last = 0;
        for _ in 0..ARRAY_SIZE {
            assert!(state.acquire(&[], &mut last).is_some());
        }
        assert!(state.acquire(&[], &mut last).is_none());
        state.reset();
        assert!(state.acquire(&[], &mut last).is_some());
    }
}

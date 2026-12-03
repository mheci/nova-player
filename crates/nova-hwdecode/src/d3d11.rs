//! Direct D3D11VA decode: D3D11 device, ID3D11VideoDevice decoder, DXVA picture
//! and slice buffers, NV12 output textures.
//!
//! The decode path is synchronous: one Annex B access unit in, one picture in
//! one array slice out. Output array slices are decoder-owned; copy or wrap
//! them before decoding enough frames to wrap the 17-slice pool.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Query,
    ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDecoder,
    ID3D11VideoDecoderOutputView, ID3D11VideoDevice, D3D11_BIND_DECODER,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
    D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, D3D11_QUERY_DESC, D3D11_QUERY_TIMESTAMP,
    D3D11_QUERY_TIMESTAMP_DISJOINT, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEX2D_VDOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VDOV_DIMENSION_TEXTURE2D,
    D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, D3D11_VIDEO_DECODER_BUFFER_DESC,
    D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
    D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL,
    D3D11_VIDEO_DECODER_CONFIG, D3D11_VIDEO_DECODER_DESC, D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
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
use crate::{Codec, DecodedFrame, Error, LumaPlane, ProbeInfo, Result};

/// One current picture plus all 16 H.264 references the DXVA picture list can
/// address.
const ARRAY_SIZE: usize = 17;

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
        unsafe { self.context.DecoderEndFrame(&self.decoder) }?;
        Ok(())
    }
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = unsafe { self.context.DecoderEndFrame(&self.decoder) };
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
}

pub struct HwDecoder {
    device: Device,
    codec: Codec,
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
    /// Create the device and inspect the driver's decoder configuration. This
    /// also creates (and immediately drops) a real decoder, so it proves the
    /// H.264/HEVC init path on this GPU.
    pub fn probe(codec: Codec, width: u32, height: u32) -> Result<ProbeInfo> {
        let device = create_device()?;
        let (profile, profile_name) = select_profile(&device, codec)?;
        let texture_width = align_up(width.max(16), 16);
        let texture_height = align_up(height.max(16), 16);
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: profile,
            SampleWidth: texture_width,
            SampleHeight: texture_height,
            OutputFormat: DXGI_FORMAT_NV12,
        };
        let (config, config_count) = choose_config(&device.video_device, &desc, codec)?;
        let _decoder = unsafe { device.video_device.CreateVideoDecoder(&desc, &config) }?;
        let texture = create_output_texture(&device.device, texture_width, texture_height, true);
        let shared = match texture
            .as_ref()
            .ok()
            .and_then(|texture| shared_handle(texture).ok())
        {
            Some(handle) => {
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
                unsafe { texture.GetDesc(&mut desc) };
                (desc.BindFlags, desc.MiscFlags)
            }
            Err(_) => (0, 0),
        };
        let info = ProbeInfo {
            adapter: device.adapter.clone(),
            codec,
            profile: profile_name,
            profile_guid: guid_string(&profile),
            config_count,
            config_bitstream_raw: config.ConfigBitstreamRaw,
            config_min_render_targets: config.ConfigMinRenderTargetBuffCount,
            nv12_supported: true,
            decoder_created: true,
            texture_width,
            texture_height,
            shared_handle: shared,
            texture_bind_flags: bind_flags,
            texture_misc_flags: misc_flags,
        };
        Ok(info)
    }

    /// `extra_data` is the container's avcC/hvcC record (or Annex B SPS/PPS).
    /// Decoder creation is deferred until the first SPS tells us the coded
    /// size; the container width/height is only a hint for profile probing.
    pub fn new(codec: Codec, width: u32, height: u32, extra_data: Option<&[u8]>) -> Result<Self> {
        let device = create_device()?;
        let (profile, profile_name) = select_profile(&device, codec)?;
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
        Ok(Self {
            device,
            codec,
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
            coded_width: align_up(width, 16),
            coded_height: align_up(height, 16),
            texture_width: align_up(width, 16),
            texture_height: align_up(height, 16),
            display_width: width,
            display_height: height,
            frames_decoded: 0,
            timing: None,
        })
    }

    pub fn codec(&self) -> Codec {
        self.codec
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

    /// Raw `ID3D11Texture2D*` for the texture array, for a GPU consumer. The
    /// texture is NV12 with one picture per array slice.
    pub fn texture_ptr(&self) -> Option<usize> {
        self.texture
            .as_ref()
            .map(|texture| texture.as_raw() as usize)
    }

    pub fn resource_ptr(&self) -> Option<usize> {
        self.resource.as_ref().map(|r| r.as_raw() as usize)
    }

    /// DXGI shared NT handle for the whole texture array, when the driver
    /// accepted a shareable NV12 decoder output.
    pub fn shared_handle(&self) -> Option<isize> {
        self.shared_handle.map(|h| h.0 as isize)
    }

    pub fn output_view_ptr(&self, slot: u32) -> Option<usize> {
        self.views
            .get(slot as usize)
            .map(|view| view.as_raw() as usize)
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
            return Err(Error::unsupported(
                "access unit starts in the middle of a picture (multi-slice AU split)",
            ));
        }
        if first.field_pic {
            return Err(Error::unsupported("interlaced H.264 fields"));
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
            return Err(Error::unsupported(format!(
                "driver only offers ConfigBitstreamRaw={} (long slice control); this spike submits short slice control",
                self.config.ConfigBitstreamRaw
            )));
        }
        let decoder = self.decoder.as_ref().expect("decoder created").clone();
        let view = self.views[slot as usize].clone();
        let mb_count = sps.width_mbs * sps.height_mbs;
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
            _lease: Some(lease),
        }))
    }

    fn ensure_decoder_hevc(&mut self, sps: &SpsHevc) -> Result<()> {
        if self.decoder.is_some() {
            let (coded_width, coded_height) = sps.coded_size();
            if self.coded_width != coded_width || self.coded_height != coded_height {
                return Err(Error::unsupported(format!(
                    "HEVC resolution change {}x{} -> {coded_width}x{coded_height} needs a new decoder",
                    self.coded_width, self.coded_height
                )));
            }
            return Ok(());
        }
        let (coded_width, coded_height) = sps.coded_size();
        let texture_width = align_up(coded_width, 16);
        let texture_height = align_up(coded_height, 16);
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: self.profile,
            SampleWidth: coded_width,
            SampleHeight: coded_height,
            OutputFormat: DXGI_FORMAT_NV12,
        };
        let (config, _) = choose_config(&self.device.video_device, &desc, self.codec)?;
        let decoder = unsafe { self.device.video_device.CreateVideoDecoder(&desc, &config) }?;
        let texture =
            create_output_texture(&self.device.device, texture_width, texture_height, true)
                .or_else(|_| {
                    create_output_texture(&self.device.device, texture_width, texture_height, false)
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
        let staging = create_staging_texture(&self.device.device, texture_width, texture_height)?;
        let staging_resource: ID3D11Resource = staging.cast()?;
        let sync_texture = create_sync_texture(&self.device.device)?;
        let sync_resource: ID3D11Resource = sync_texture.cast()?;
        let shared = shared_handle(&texture).ok();
        self.config = config;
        self.decoder = Some(decoder);
        self.texture = Some(texture);
        self.resource = Some(resource);
        self.views = views;
        self.staging = Some(staging);
        self.staging_resource = Some(staging_resource);
        self.sync_texture = Some(sync_texture);
        self.sync_resource = Some(sync_resource);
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
            format_and_sequence_info_flags: 1 | (((sps.log2_max_poc_lsb - 4) as u16) << 9),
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

    /// Copy one decoded picture's visible luma plane to the CPU. This is for
    /// verification/probing only; it is not a render path.
    pub fn read_luma(&mut self, frame: &DecodedFrame) -> Result<LumaPlane> {
        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| Error::decode("decoder has not produced a texture"))?;
        let staging = self
            .staging
            .as_ref()
            .ok_or_else(|| Error::decode("decoder has no staging texture"))?;
        let _ = staging;
        let staging_resource = self
            .staging_resource
            .as_ref()
            .ok_or_else(|| Error::decode("decoder has no staging resource"))?;
        let width = self.display_width as usize;
        let height = self.display_height as usize;
        let subresource = frame.slot;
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

    pub fn begin_gpu_timing(&mut self) -> Result<()> {
        if self.timing.is_none() {
            self.timing = Some((
                create_query(&self.device.device, D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                create_query(&self.device.device, D3D11_QUERY_TIMESTAMP)?,
                create_query(&self.device.device, D3D11_QUERY_TIMESTAMP)?,
            ));
        }
        let (disjoint, start, _) = self.timing.as_ref().expect("queries created");
        unsafe {
            self.device.context.Begin(disjoint);
            self.device.context.End(start);
        }
        Ok(())
    }

    /// GPU milliseconds for the work submitted since `begin_gpu_timing`.
    /// Returns `None` when the driver reports a disjoint counter.
    pub fn end_gpu_timing(&mut self) -> Result<Option<f64>> {
        let Some((disjoint, start, end)) = self.timing.as_ref() else {
            return Ok(None);
        };
        unsafe {
            self.device.context.End(end);
            self.device.context.End(disjoint);
            self.device.context.Flush();
        }
        self.sync_gpu();
        let mut data = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        for _ in 0..1000 {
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
            unsafe { self.device.context.Flush() };
            std::thread::yield_now();
        }
        if data.Frequency == 0 || data.Disjoint.as_bool() {
            return Ok(None);
        }
        let mut ticks = [0u64; 2];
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

    /// Insert a 1x1 copy behind the submitted decode work and map it. Mapping
    /// stalls until the GPU has executed everything queued before the copy, so
    /// timestamp queries are ready without a full-frame readback.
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
        if self.decoder.is_some() {
            let coded_width = sps.width_mbs * 16;
            let coded_height = sps.height_mbs * 16;
            if self.coded_width != coded_width || self.coded_height != coded_height {
                return Err(Error::unsupported(format!(
                    "H.264 resolution change {}x{} -> {coded_width}x{coded_height} needs a new decoder",
                    self.coded_width, self.coded_height
                )));
            }
            return Ok(());
        }
        let coded_width = sps.width_mbs * 16;
        let coded_height = sps.height_mbs * 16;
        let texture_width = align_up(coded_width, 16);
        let texture_height = align_up(coded_height, 16);
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: self.profile,
            SampleWidth: coded_width,
            SampleHeight: coded_height,
            OutputFormat: DXGI_FORMAT_NV12,
        };
        let (config, _) = choose_config(&self.device.video_device, &desc, self.codec)?;
        let decoder = unsafe { self.device.video_device.CreateVideoDecoder(&desc, &config) }?;
        let texture =
            create_output_texture(&self.device.device, texture_width, texture_height, true)
                .or_else(|_| {
                    create_output_texture(&self.device.device, texture_width, texture_height, false)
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
        let staging = create_staging_texture(&self.device.device, texture_width, texture_height)?;
        let staging_resource: ID3D11Resource = staging.cast()?;
        let sync_texture = create_sync_texture(&self.device.device)?;
        let sync_resource: ID3D11Resource = sync_texture.cast()?;
        let shared = shared_handle(&texture).ok();
        self.config = config;
        self.decoder = Some(decoder);
        self.texture = Some(texture);
        self.resource = Some(resource);
        self.views = views;
        self.staging = Some(staging);
        self.staging_resource = Some(staging_resource);
        self.sync_texture = Some(sync_texture);
        self.sync_resource = Some(sync_resource);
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
    /// A player paces this away; headless decoding retries like FFmpeg does.
    fn begin_frame(
        &self,
        decoder: &ID3D11VideoDecoder,
        view: &ID3D11VideoDecoderOutputView,
    ) -> Result<()> {
        for attempt in 0..1000 {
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

    unsafe fn upload_buffer<T>(
        &self,
        decoder: &ID3D11VideoDecoder,
        kind: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_DECODER_BUFFER_TYPE,
        value: &T,
    ) -> Result<()> {
        self.upload_bytes(
            decoder,
            kind,
            std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>()),
        )
    }

    unsafe fn upload_bytes(
        &self,
        decoder: &ID3D11VideoDecoder,
        kind: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_DECODER_BUFFER_TYPE,
        bytes: &[u8],
    ) -> Result<()> {
        let mut size = 0u32;
        let mut data: *mut c_void = ptr::null_mut();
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
    unsafe {
        std::slice::from_raw_parts(slices.as_ptr() as *const u8, std::mem::size_of_val(slices))
    }
}

fn hevc_slice_bytes(slices: &[SliceHevcShort]) -> &[u8] {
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
        .map_err(|e| Error::device(format!("D3D11CreateDevice: {e}")))?;
    }
    let device = device.ok_or_else(|| Error::device("D3D11CreateDevice returned no device"))?;
    let context = context.ok_or_else(|| Error::device("D3D11CreateDevice returned no context"))?;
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
    let adapter = unsafe {
        let dxgi = device.cast::<IDXGIDevice>().ok();
        dxgi.and_then(|dxgi| dxgi.GetAdapter().ok())
            .map(|adapter| {
                let desc = adapter.GetDesc().unwrap_or_default();
                let len = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                String::from_utf16_lossy(&desc.Description[..len])
            })
            .unwrap_or_else(|| "unknown adapter".into())
    };
    Ok(Device {
        device,
        context,
        video_device,
        video_context,
        adapter,
    })
}

fn select_profile(device: &Device, codec: Codec) -> Result<(GUID, String)> {
    let mut profiles = Vec::new();
    let count = unsafe { device.video_device.GetVideoDecoderProfileCount() };
    for index in 0..count {
        if let Ok(guid) = unsafe { device.video_device.GetVideoDecoderProfile(index) } {
            profiles.push(guid);
        }
    }
    let preferred: &[(GUID, &str)] = match codec {
        Codec::H264 => &[(D3D11_DECODER_PROFILE_H264_VLD_NOFGT, "H264_VLD_NOFGT")],
        Codec::Hevc => &[(D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, "HEVC_VLD_MAIN")],
    };
    for (guid, name) in preferred {
        if !profiles.iter().any(|p| p == guid) {
            continue;
        }
        let supported = unsafe {
            device
                .video_device
                .CheckVideoDecoderFormat(guid, DXGI_FORMAT_NV12)
        };
        if supported.map(|ok| ok.as_bool()).unwrap_or(false) {
            return Ok((*guid, (*name).to_string()));
        }
    }
    Err(Error::unsupported(format!(
        "{} has no NV12 D3D11VA decoder for {codec:?}; {} profiles reported",
        device.adapter,
        profiles.len()
    )))
}

fn choose_config(
    video_device: &ID3D11VideoDevice,
    desc: &D3D11_VIDEO_DECODER_DESC,
    codec: Codec,
) -> Result<(D3D11_VIDEO_DECODER_CONFIG, u32)> {
    let count = unsafe { video_device.GetVideoDecoderConfigCount(desc) }
        .map_err(|e| Error::device(format!("GetVideoDecoderConfigCount: {e}")))?;
    let mut short = None;
    let mut long = None;
    let mut raws = Vec::new();
    for index in 0..count {
        let mut config = D3D11_VIDEO_DECODER_CONFIG::default();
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
            // DXVA has a single short HEVC slice record; the raw flag only
            // selects who parses slice headers. HEVC is decode-blocked later.
            return Ok((config, count));
        }
    }
    if let Some(config) = long {
        return Ok((config, count));
    }
    Err(Error::unsupported(format!(
        "driver reported {count} decoder configs with ConfigBitstreamRaw {raws:?}; none usable"
    )))
}

fn create_output_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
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
        Format: DXGI_FORMAT_NV12,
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
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(|e| Error::device(format!("CreateTexture2D {width}x{height} NV12: {e}")))?;
    }
    texture.ok_or_else(|| Error::device("CreateTexture2D returned no texture"))
}

fn create_staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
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
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(|e| Error::device(format!("CreateTexture2D staging: {e}")))?;
    }
    texture.ok_or_else(|| Error::device("CreateTexture2D staging returned no texture"))
}

fn create_sync_texture(device: &ID3D11Device) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 2,
        Height: 2,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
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
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(|e| Error::device(format!("CreateTexture2D sync: {e}")))?;
    }
    texture.ok_or_else(|| Error::device("CreateTexture2D sync returned no texture"))
}

fn shared_handle(texture: &ID3D11Texture2D) -> Result<HANDLE> {
    let resource: IDXGIResource1 = texture
        .cast()
        .map_err(|e| Error::device(format!("IDXGIResource1: {e}")))?;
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
}

//! Windows 11 Native WASAPI output backend (`#[cfg(windows)]`) plus
//! cross-platform format conversion, mode fallback planning, and period math.
//!
//! - **Shared mode (`AudioOutputMode::WasapiShared`)**: event-driven low-latency
//!   output using `IAudioClient3::InitializeSharedAudioStream` (minimum engine
//!   period), falling back cleanly to `IAudioClient::Initialize`.
//! - **Exclusive mode (`AudioOutputMode::WasapiExclusive`)**: event-driven
//!   bit-exact playback probing formats via `IsFormatSupported` (F32 -> I32 ->
//!   I24-in-32 -> I24 -> I16) with `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` alignment
//!   retry and automatic graceful fallback to Shared mode if busy or rejected.
//! - **Real-time thread**: MMCSS `"Pro Audio"` via `AvSetMmThreadCharacteristicsW`,
//!   zero locks and zero heap allocations in the render loop.
//! - **Hot-plug recovery**: registers `IMMNotificationClient` and handles
//!   `AUDCLNT_E_DEVICE_INVALIDATED` to smoothly recover on default endpoint change
//!   or headset disconnect.

use crate::telemetry::{AudioOutputMode, AudioSampleFormat};

/// Ordered fallback plan for opening an output backend.
pub fn resolve_mode_sequence(
    requested: AudioOutputMode,
    is_windows: bool,
) -> &'static [AudioOutputMode] {
    if !is_windows {
        return &[AudioOutputMode::CpalFallback];
    }
    match requested {
        AudioOutputMode::WasapiExclusive => &[
            AudioOutputMode::WasapiExclusive,
            AudioOutputMode::WasapiShared,
            AudioOutputMode::CpalFallback,
        ],
        AudioOutputMode::WasapiShared => {
            &[AudioOutputMode::WasapiShared, AudioOutputMode::CpalFallback]
        }
        AudioOutputMode::CpalFallback => &[AudioOutputMode::CpalFallback],
    }
}

/// Priority order when probing wire formats in WASAPI Exclusive mode.
pub fn exclusive_format_probe_order() -> &'static [AudioSampleFormat] {
    &[
        AudioSampleFormat::F32,
        AudioSampleFormat::I32,
        AudioSampleFormat::I24In32,
        AudioSampleFormat::I24,
        AudioSampleFormat::I16,
    ]
}

/// Compute an aligned 100-nanosecond WASAPI period from an audio buffer frame
/// count and sample rate (MSDN `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` formula).
pub fn aligned_hns_period(buffer_frames: u32, sample_rate: u32) -> i64 {
    if buffer_frames == 0 || sample_rate == 0 {
        return 0;
    }
    ((10_000_000.0 * f64::from(buffer_frames) / f64::from(sample_rate)) + 0.5) as i64
}

/// Compute buffer latency in milliseconds from frame count and sample rate.
pub fn buffer_latency_ms(buffer_frames: u32, sample_rate: u32) -> f64 {
    if sample_rate == 0 {
        return 0.0;
    }
    (f64::from(buffer_frames) * 1000.0) / f64::from(sample_rate)
}

/// Convert normalized `f32` interleaved samples (`[-1.0, 1.0]`) into a raw
/// little-endian WASAPI wire buffer without allocating.
///
/// `dst.len()` must be at least `src.len() * format.container_bytes()`.
pub fn convert_f32_to_format(src: &[f32], format: AudioSampleFormat, dst: &mut [u8]) {
    let bytes_per_sample = format.container_bytes();
    let count = src.len().min(dst.len() / bytes_per_sample);

    match format {
        AudioSampleFormat::F32 => {
            for (i, &s) in src[..count].iter().enumerate() {
                let v = if s.is_finite() { s } else { 0.0 };
                let off = i * 4;
                dst[off..off + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        AudioSampleFormat::I32 => {
            const SCALE: f64 = 2_147_483_647.0;
            for (i, &s) in src[..count].iter().enumerate() {
                let c = if s.is_finite() {
                    f64::from(s.clamp(-1.0, 1.0))
                } else {
                    0.0
                };
                let q = (c * SCALE).round().clamp(f64::from(i32::MIN), SCALE) as i32;
                let off = i * 4;
                dst[off..off + 4].copy_from_slice(&q.to_le_bytes());
            }
        }
        AudioSampleFormat::I24In32 => {
            // WASAPI 24-in-32 WAVEFORMATEXTENSIBLE stores valid 24-bit PCM in
            // the most-significant 24 bits (left-justified; lowest byte is 0).
            const SCALE: f64 = 8_388_607.0;
            for (i, &s) in src[..count].iter().enumerate() {
                let c = if s.is_finite() {
                    f64::from(s.clamp(-1.0, 1.0))
                } else {
                    0.0
                };
                let q24 = (c * SCALE).round().clamp(-8_388_608.0, SCALE) as i32;
                let shifted = q24 << 8;
                let off = i * 4;
                dst[off..off + 4].copy_from_slice(&shifted.to_le_bytes());
            }
        }
        AudioSampleFormat::I24 => {
            const SCALE: f64 = 8_388_607.0;
            for (i, &s) in src[..count].iter().enumerate() {
                let c = if s.is_finite() {
                    f64::from(s.clamp(-1.0, 1.0))
                } else {
                    0.0
                };
                let q24 = (c * SCALE).round().clamp(-8_388_608.0, SCALE) as i32;
                let bytes = q24.to_le_bytes();
                let off = i * 3;
                dst[off] = bytes[0];
                dst[off + 1] = bytes[1];
                dst[off + 2] = bytes[2];
            }
        }
        AudioSampleFormat::I16 => {
            const SCALE: f64 = 32_767.0;
            for (i, &s) in src[..count].iter().enumerate() {
                let c = if s.is_finite() {
                    f64::from(s.clamp(-1.0, 1.0))
                } else {
                    0.0
                };
                let q16 = (c * SCALE).round().clamp(-32_768.0, SCALE) as i16;
                let off = i * 2;
                dst[off..off + 2].copy_from_slice(&q16.to_le_bytes());
            }
        }
    }
}

/// Metadata reported when a WASAPI stream opens.
#[derive(Debug, Clone)]
pub struct WasapiOpenInfo {
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: AudioSampleFormat,
    pub active_mode: AudioOutputMode,
    pub exclusive_fallback: bool,
    pub buffer_frames: u32,
    pub buffer_latency_ms: f64,
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win_impl {
    use super::{
        aligned_hns_period, buffer_latency_ms, convert_f32_to_format, exclusive_format_probe_order,
        WasapiOpenInfo,
    };
    use crate::buffer::RingBuffer;
    use crate::dsp::{DspControls, DspProcessor};
    use crate::error::AudioError;
    use crate::telemetry::{AtomicAudioClock, AudioConfig, AudioOutputMode, AudioSampleFormat};
    use crate::volume::Volume;

    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use windows::core::{implement, w, Interface, PCWSTR};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{
        CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE, S_OK, WAIT_FAILED,
    };
    use windows::Win32::Media::Audio::{
        eConsole, eRender, EDataFlow, ERole, IAudioClient, IAudioClient3, IAudioClock,
        IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, IMMNotificationClient,
        IMMNotificationClient_Impl, MMDeviceEnumerator, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
        AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_ENDPOINT_CREATE_FAILED,
        AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
        WAVEFORMATEXTENSIBLE_0, WAVE_FORMAT_PCM,
    };
    use windows::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::Media::Multimedia::{
        KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
    };
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
        WaitForMultipleObjects, INFINITE,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

    /// RAII COM apartment guard for the dedicated WASAPI render thread.
    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init_multithreaded() -> Result<Self, AudioError> {
            // SAFETY: Calling CoInitializeEx on a newly spawned thread with null
            // reserved pointer is valid per Win32 COM contract.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(AudioError::Device(format!("CoInitializeEx failed: {hr:?}")))
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Paired 1:1 with a successful CoInitializeEx on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// RAII guard for MMCSS `"Pro Audio"` real-time thread elevation.
    struct MmcssGuard(Option<HANDLE>);

    impl MmcssGuard {
        fn enter_pro_audio() -> Self {
            let mut task_index = 0u32;
            // SAFETY: Passing a static null-terminated UTF-16 task name and a valid
            // mutable u32 pointer satisfies AvSetMmThreadCharacteristicsW.
            let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) };
            Self(handle.ok())
        }
    }

    impl Drop for MmcssGuard {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                // SAFETY: Handle was returned by AvSetMmThreadCharacteristicsW on this thread.
                let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
            }
        }
    }

    /// Ref-counted Win32 Event wrapper that closes its handle only after every
    /// sender/notifier/waiter has dropped it.
    struct EventSignal(HANDLE);

    // SAFETY: Win32 Event HANDLEs are thread-safe kernel objects that may be
    // signaled and waited on from any thread.
    unsafe impl Send for EventSignal {}
    // SAFETY: SetEvent and WaitForMultipleObjects are thread-safe on Win32 Event HANDLEs.
    unsafe impl Sync for EventSignal {}

    impl EventSignal {
        fn new_auto_reset() -> Result<Arc<Self>, AudioError> {
            // SAFETY: Creating an unnamed auto-reset unsignaled event with default security.
            let handle = unsafe { CreateEventW(None, false, false, None) }
                .map_err(|e| AudioError::Device(format!("CreateEventW failed: {e}")))?;
            Ok(Arc::new(Self(handle)))
        }

        fn handle(&self) -> HANDLE {
            self.0
        }

        fn signal(&self) {
            // SAFETY: `self.0` is an owned valid Win32 Event handle for the lifetime of `self`.
            let _ = unsafe { SetEvent(self.0) };
        }
    }

    impl Drop for EventSignal {
        fn drop(&mut self) {
            // SAFETY: `self.0` is uniquely owned by this `EventSignal` (inside `Arc`)
            // and closed exactly once when the last reference drops.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// RAII wrapper for COM heap allocations returned by `GetMixFormat`.
    struct CoTaskMemPtr<T>(*mut T);

    impl<T> Drop for CoTaskMemPtr<T> {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Pointer was allocated by COM CoTaskMemAlloc (e.g. GetMixFormat).
                unsafe { CoTaskMemFree(Some(self.0.cast())) };
            }
        }
    }

    /// RAII guard for `PROPVARIANT` ensuring `PropVariantClear` runs on all exits.
    struct PropVariantGuard(PROPVARIANT);

    impl Drop for PropVariantGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid initialized PROPVARIANT owned by this guard.
            let _ = unsafe { PropVariantClear(&mut self.0) };
        }
    }

    /// COM notification sink watching Windows default render endpoint changes.
    #[implement(IMMNotificationClient)]
    struct EndpointNotifier {
        default_changed: Arc<AtomicBool>,
        control_event: Arc<EventSignal>,
    }

    impl IMMNotificationClient_Impl for EndpointNotifier_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _dwnewstate: DEVICE_STATE,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
            Ok(())
        }

        fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            _pwstrdefaultdeviceid: &PCWSTR,
        ) -> windows::core::Result<()> {
            if flow == eRender && role == eConsole {
                self.default_changed.store(true, Ordering::Release);
                self.control_event.signal();
            }
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _key: &PROPERTYKEY,
        ) -> windows::core::Result<()> {
            Ok(())
        }
    }

    /// Read the friendly display name of an `IMMDevice` via `PKEY_Device_FriendlyName`.
    fn query_device_friendly_name(device: &IMMDevice) -> String {
        // SAFETY: `device` is a valid COM IMMDevice; OpenPropertyStore(STGM_READ)
        // returns an owned IPropertyStore on success.
        let store: IPropertyStore = match unsafe { device.OpenPropertyStore(STGM_READ) } {
            Ok(s) => s,
            Err(_) => return "WASAPI Default Output".to_string(),
        };
        // SAFETY: `PKEY_Device_FriendlyName` is a valid static PROPERTYKEY.
        let raw_prop =
            match unsafe { store.GetValue(&PKEY_Device_FriendlyName as *const PROPERTYKEY) } {
                Ok(p) => PropVariantGuard(p),
                Err(_) => return "WASAPI Default Output".to_string(),
            };

        // SAFETY: Inspecting the discriminated union inside PROPVARIANT only after
        // verifying `vt == VT_LPWSTR`, with a bounded null-terminator scan.
        unsafe {
            let inner = &raw_prop.0.Anonymous.Anonymous;
            if inner.vt != VT_LPWSTR {
                return "WASAPI Default Output".to_string();
            }
            let ptr = *(&inner.Anonymous as *const _ as *const *const u16);
            if ptr.is_null() {
                return "WASAPI Default Output".to_string();
            }
            const MAX_LEN: usize = 4096;
            let mut len = 0usize;
            while len < MAX_LEN && *ptr.add(len) != 0 {
                len += 1;
            }
            if len == 0 || len >= MAX_LEN {
                return "WASAPI Default Output".to_string();
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            OsString::from_wide(slice).to_string_lossy().into_owned()
        }
    }

    /// Parse a WASAPI `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` into our sample format.
    fn parse_wave_format(
        fmt_ptr: *const WAVEFORMATEX,
    ) -> Result<(u32, u16, AudioSampleFormat), AudioError> {
        if fmt_ptr.is_null() {
            return Err(AudioError::Format("null WAVEFORMATEX from WASAPI".into()));
        }
        // SAFETY: `fmt_ptr` is non-null and came from `IAudioClient::GetMixFormat`.
        // Reading packed fields via `read_unaligned` avoids unaligned reference UB.
        let (tag, channels, sample_rate, bits_per_sample, cb_size) = unsafe {
            let fmt = fmt_ptr.read_unaligned();
            (
                fmt.wFormatTag,
                fmt.nChannels,
                fmt.nSamplesPerSec,
                fmt.wBitsPerSample,
                fmt.cbSize,
            )
        };

        if sample_rate == 0 || channels == 0 {
            return Err(AudioError::Format(
                "WASAPI returned zero sample rate or channels".into(),
            ));
        }

        let sample_format = if u32::from(tag) == WAVE_FORMAT_IEEE_FLOAT && bits_per_sample == 32 {
            AudioSampleFormat::F32
        } else if u32::from(tag) == WAVE_FORMAT_PCM {
            match bits_per_sample {
                16 => AudioSampleFormat::I16,
                24 => AudioSampleFormat::I24,
                32 => AudioSampleFormat::I32,
                other => {
                    return Err(AudioError::Format(format!(
                        "unsupported WASAPI PCM bit depth {other}"
                    )))
                }
            }
        } else if u32::from(tag) == WAVE_FORMAT_EXTENSIBLE && cb_size >= 22 {
            // SAFETY: When `wFormatTag == WAVE_FORMAT_EXTENSIBLE` and `cbSize >= 22`,
            // Windows guarantees the allocation is a full `WAVEFORMATEXTENSIBLE`.
            let ext = unsafe { fmt_ptr.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
            let subformat = ext.SubFormat;
            // SAFETY: For PCM/IEEE_FLOAT extensible formats, `Samples.wValidBitsPerSample`
            // is the active union member.
            let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
            if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits_per_sample == 32 {
                AudioSampleFormat::F32
            } else if subformat == KSDATAFORMAT_SUBTYPE_PCM {
                match (bits_per_sample, valid_bits) {
                    (16, _) => AudioSampleFormat::I16,
                    (24, _) => AudioSampleFormat::I24,
                    (32, 24) => AudioSampleFormat::I24In32,
                    (32, _) => AudioSampleFormat::I32,
                    (b, v) => {
                        return Err(AudioError::Format(format!(
                            "unsupported WASAPI extensible PCM format {v}/{b}-bit"
                        )))
                    }
                }
            } else {
                return Err(AudioError::Format(format!(
                    "unsupported WASAPI extensible subformat {subformat:?}"
                )));
            }
        } else {
            return Err(AudioError::Format(format!(
                "unsupported WASAPI format tag {tag:#x} ({bits_per_sample}-bit)"
            )));
        };

        Ok((sample_rate, channels, sample_format))
    }

    /// Build a `WAVEFORMATEXTENSIBLE` descriptor for WASAPI Exclusive probing.
    fn build_extensible_format(
        sample_rate: u32,
        channels: u16,
        format: AudioSampleFormat,
    ) -> WAVEFORMATEXTENSIBLE {
        let container_bits = (format.container_bytes() * 8) as u16;
        let valid_bits = format.bit_depth();
        let block_align = channels.saturating_mul(format.container_bytes() as u16);
        let avg_bytes_per_sec = sample_rate.saturating_mul(u32::from(block_align));
        let channel_mask: u32 = match channels {
            1 => 0x0000_0004, // SPEAKER_FRONT_CENTER
            2 => 0x0000_0003, // SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
            6 => 0x0000_003F, // 5.1
            8 => 0x0000_063F, // 7.1
            _ => 0,
        };
        let subformat = match format {
            AudioSampleFormat::F32 => KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            _ => KSDATAFORMAT_SUBTYPE_PCM,
        };

        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: channels,
                nSamplesPerSec: sample_rate,
                nAvgBytesPerSec: avg_bytes_per_sec,
                nBlockAlign: block_align,
                wBitsPerSample: container_bits,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: valid_bits,
            },
            dwChannelMask: channel_mask,
            SubFormat: subformat,
        }
    }

    struct ActiveWasapiClient {
        audio_client: IAudioClient,
        render_client: IAudioRenderClient,
        audio_clock: Option<IAudioClock>,
        clock_frequency: u64,
        info: WasapiOpenInfo,
        is_exclusive: bool,
    }

    fn activate_audio_client(device: &IMMDevice) -> Result<IAudioClient, AudioError> {
        // SAFETY: `device` is a valid IMMDevice; Activate creates an owned IAudioClient.
        unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }.map_err(|e| {
            AudioError::Device(format!("IMMDevice::Activate(IAudioClient) failed: {e}"))
        })
    }

    fn try_open_exclusive(
        device: &IMMDevice,
        device_name: &str,
        audio_event: &EventSignal,
        preferred_rate: Option<u32>,
        preferred_channels: Option<u16>,
    ) -> Result<ActiveWasapiClient, AudioError> {
        let mut client = activate_audio_client(device)?;
        // Query mix format as fallback defaults for sample rate / channels.
        // SAFETY: `client` is a valid IAudioClient; returned pointer is freed by `CoTaskMemPtr`.
        let mix_ptr = CoTaskMemPtr(
            unsafe { client.GetMixFormat() }
                .map_err(|e| AudioError::Device(format!("GetMixFormat failed: {e}")))?,
        );
        let (mix_rate, mix_ch, _) = parse_wave_format(mix_ptr.0)?;

        // Candidate (rate, channels) pairs: try caller's preferred first, then mix defaults.
        let mut rate_ch_candidates = Vec::with_capacity(2);
        let pref_r = preferred_rate.unwrap_or(mix_rate);
        let pref_c = preferred_channels.unwrap_or(mix_ch);
        rate_ch_candidates.push((pref_r, pref_c));
        if (pref_r, pref_c) != (mix_rate, mix_ch) {
            rate_ch_candidates.push((mix_rate, mix_ch));
        }

        let mut chosen: Option<(u32, u16, AudioSampleFormat, WAVEFORMATEXTENSIBLE)> = None;
        'outer: for &(rate, ch) in &rate_ch_candidates {
            for &fmt_kind in exclusive_format_probe_order() {
                let candidate = build_extensible_format(rate, ch, fmt_kind);
                // SAFETY: `candidate` is a valid WAVEFORMATEXTENSIBLE whose first field
                // is `WAVEFORMATEX`; `ppclosestmatch` is None as required for Exclusive mode.
                let hr = unsafe {
                    client.IsFormatSupported(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        &candidate.Format as *const WAVEFORMATEX,
                        None,
                    )
                };
                if hr == S_OK {
                    chosen = Some((rate, ch, fmt_kind, candidate));
                    break 'outer;
                }
            }
        }

        let (sample_rate, channels, sample_format, wave_fmt) = chosen.ok_or_else(|| {
            AudioError::Format("no supported WASAPI Exclusive format on endpoint".into())
        })?;

        let mut default_period = 0i64;
        let mut min_period = 0i64;
        // SAFETY: Valid mutable i64 pointers for GetDevicePeriod.
        unsafe { client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period)) }
            .map_err(|e| AudioError::Device(format!("GetDevicePeriod failed: {e}")))?;
        let period = if min_period > 0 {
            min_period
        } else {
            default_period.max(100_000)
        };

        // SAFETY: Initializing an uninitialized IAudioClient in Exclusive event-driven mode.
        let init_res = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                period,
                period,
                &wave_fmt.Format as *const WAVEFORMATEX,
                None,
            )
        };

        if let Err(err) = init_res {
            if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                // Per MSDN: query aligned buffer size, re-activate client, re-init with aligned period.
                // SAFETY: `GetBufferSize` is valid immediately after AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED.
                let frames = unsafe { client.GetBufferSize() }.map_err(|e| {
                    AudioError::Device(format!("GetBufferSize (aligned) failed: {e}"))
                })?;
                let aligned = aligned_hns_period(frames, sample_rate);
                client = activate_audio_client(device)?;
                // SAFETY: Re-initializing fresh IAudioClient with hardware-aligned period.
                unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        aligned,
                        aligned,
                        &wave_fmt.Format as *const WAVEFORMATEX,
                        None,
                    )
                }
                .map_err(|e| {
                    AudioError::Device(format!("WASAPI Exclusive aligned Initialize failed: {e}"))
                })?;
            } else {
                return Err(AudioError::Device(format!(
                    "WASAPI Exclusive Initialize failed: {err}"
                )));
            }
        }

        finalize_client(
            client,
            audio_event,
            device_name,
            sample_rate,
            channels,
            sample_format,
            AudioOutputMode::WasapiExclusive,
            false,
        )
    }

    fn open_shared(
        device: &IMMDevice,
        device_name: &str,
        audio_event: &EventSignal,
        exclusive_fallback: bool,
    ) -> Result<ActiveWasapiClient, AudioError> {
        let mut client = activate_audio_client(device)?;
        // SAFETY: `client` is valid; returned mix format pointer is freed by `CoTaskMemPtr`.
        let mix_ptr = CoTaskMemPtr(
            unsafe { client.GetMixFormat() }
                .map_err(|e| AudioError::Device(format!("GetMixFormat failed: {e}")))?,
        );
        let (sample_rate, channels, sample_format) = parse_wave_format(mix_ptr.0)?;

        // Attempt Windows 10/11 low-latency IAudioClient3::InitializeSharedAudioStream first.
        let mut initialized = false;
        if let Ok(client3) = client.cast::<IAudioClient3>() {
            let mut default_p = 0u32;
            let mut fundamental_p = 0u32;
            let mut min_p = 0u32;
            let mut max_p = 0u32;
            // SAFETY: All period pointers and `mix_ptr.0` are valid non-null pointers.
            let period_ok = unsafe {
                client3.GetSharedModeEnginePeriod(
                    mix_ptr.0,
                    &mut default_p,
                    &mut fundamental_p,
                    &mut min_p,
                    &mut max_p,
                )
            }
            .is_ok();
            if period_ok && min_p > 0 {
                // SAFETY: Calling InitializeSharedAudioStream with the hardware minimum
                // engine period and valid mix format.
                if unsafe {
                    client3.InitializeSharedAudioStream(
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        min_p,
                        mix_ptr.0,
                        None,
                    )
                }
                .is_ok()
                {
                    initialized = true;
                }
            }
        }

        if !initialized {
            // Reactivate a clean IAudioClient in case IAudioClient3 partially configured it.
            client = activate_audio_client(device)?;
            // SAFETY: Standard Shared mode event-driven initialization with system mix format.
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    0,
                    0,
                    mix_ptr.0,
                    None,
                )
            }
            .map_err(|e| AudioError::Device(format!("WASAPI Shared Initialize failed: {e}")))?;
        }

        finalize_client(
            client,
            audio_event,
            device_name,
            sample_rate,
            channels,
            sample_format,
            AudioOutputMode::WasapiShared,
            exclusive_fallback,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_client(
        client: IAudioClient,
        audio_event: &EventSignal,
        device_name: &str,
        sample_rate: u32,
        channels: u16,
        sample_format: AudioSampleFormat,
        active_mode: AudioOutputMode,
        exclusive_fallback: bool,
    ) -> Result<ActiveWasapiClient, AudioError> {
        // SAFETY: `audio_event.handle()` is a valid Win32 Event handle that outlives `client`.
        unsafe { client.SetEventHandle(audio_event.handle()) }
            .map_err(|e| AudioError::Device(format!("SetEventHandle failed: {e}")))?;
        // SAFETY: `client` is initialized.
        let buffer_frames = unsafe { client.GetBufferSize() }
            .map_err(|e| AudioError::Device(format!("GetBufferSize failed: {e}")))?;
        // SAFETY: `client` is initialized; querying IAudioRenderClient service.
        let render_client: IAudioRenderClient = unsafe { client.GetService() }.map_err(|e| {
            AudioError::Device(format!("GetService(IAudioRenderClient) failed: {e}"))
        })?;
        // SAFETY: Querying optional IAudioClock service for high-precision hardware timing.
        let audio_clock: Option<IAudioClock> = unsafe { client.GetService() }.ok();
        let clock_frequency = audio_clock
            .as_ref()
            .and_then(|clk| {
                // SAFETY: `clk` is a valid IAudioClock.
                unsafe { clk.GetFrequency() }.ok()
            })
            .unwrap_or(0);

        let info = WasapiOpenInfo {
            device_name: device_name.to_string(),
            sample_rate,
            channels,
            sample_format,
            active_mode,
            exclusive_fallback,
            buffer_frames,
            buffer_latency_ms: buffer_latency_ms(buffer_frames, sample_rate),
        };

        Ok(ActiveWasapiClient {
            audio_client: client,
            render_client,
            audio_clock,
            clock_frequency,
            info,
            is_exclusive: active_mode == AudioOutputMode::WasapiExclusive,
        })
    }

    fn open_endpoint(
        enumerator: &IMMDeviceEnumerator,
        audio_event: &EventSignal,
        config: AudioConfig,
    ) -> Result<ActiveWasapiClient, AudioError> {
        // SAFETY: `enumerator` is a valid COM IMMDeviceEnumerator.
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|_| AudioError::NoDevice)?;
        let device_name = query_device_friendly_name(&device);

        match config.mode {
            AudioOutputMode::WasapiExclusive => {
                match try_open_exclusive(
                    &device,
                    &device_name,
                    audio_event,
                    config.preferred_sample_rate,
                    config.preferred_channels,
                ) {
                    Ok(client) => Ok(client),
                    Err(_) => open_shared(&device, &device_name, audio_event, true),
                }
            }
            AudioOutputMode::WasapiShared | AudioOutputMode::CpalFallback => {
                open_shared(&device, &device_name, audio_event, false)
            }
        }
    }

    fn is_device_lost_error(err: &windows::core::Error) -> bool {
        let code = err.code();
        code == AUDCLNT_E_DEVICE_INVALIDATED
            || code == AUDCLNT_E_SERVICE_NOT_RUNNING
            || code == AUDCLNT_E_ENDPOINT_CREATE_FAILED
    }

    enum RenderCommand {
        Play(mpsc::SyncSender<Result<(), AudioError>>),
        Pause,
        Shutdown,
    }

    /// Live handle to a native Windows 11 WASAPI render thread.
    pub struct WasapiStream {
        cmd_tx: mpsc::Sender<RenderCommand>,
        control_event: Arc<EventSignal>,
        thread: Option<JoinHandle<()>>,
        pub info: WasapiOpenInfo,
        recoveries: Arc<AtomicU64>,
    }

    impl WasapiStream {
        #[allow(clippy::too_many_arguments)]
        pub fn open(
            config: AudioConfig,
            ring_factory: impl FnOnce(u32, u16) -> Arc<RingBuffer> + Send + 'static,
            volume: Volume,
            dsp_controls: Arc<DspControls>,
            clock: Arc<AtomicAudioClock>,
            lost: Arc<AtomicBool>,
            error: Arc<Mutex<Option<String>>>,
        ) -> Result<(Self, Arc<RingBuffer>), AudioError> {
            let control_event = EventSignal::new_auto_reset()?;
            let (cmd_tx, cmd_rx) = mpsc::channel::<RenderCommand>();
            let (init_tx, init_rx) =
                mpsc::sync_channel::<Result<(WasapiOpenInfo, Arc<RingBuffer>), AudioError>>(1);
            let recoveries = Arc::new(AtomicU64::new(0));

            let thread_control_event = control_event.clone();
            let thread_recoveries = recoveries.clone();

            let thread = thread::Builder::new()
                .name("nova-wasapi-render".to_string())
                .spawn(move || {
                    run_wasapi_thread(
                        config,
                        ring_factory,
                        volume,
                        dsp_controls,
                        clock,
                        lost,
                        error,
                        thread_control_event,
                        cmd_rx,
                        init_tx,
                        thread_recoveries,
                    );
                })
                .map_err(|e| AudioError::Device(format!("failed to spawn WASAPI thread: {e}")))?;

            let (info, ring) = init_rx.recv().map_err(|_| {
                AudioError::Device("WASAPI thread exited during initialization".into())
            })??;

            Ok((
                Self {
                    cmd_tx,
                    control_event,
                    thread: Some(thread),
                    info,
                    recoveries,
                },
                ring,
            ))
        }

        pub fn play(&self) -> Result<(), AudioError> {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            self.cmd_tx
                .send(RenderCommand::Play(ack_tx))
                .map_err(|_| AudioError::Device("WASAPI render thread is gone".into()))?;
            self.control_event.signal();
            ack_rx
                .recv()
                .map_err(|_| AudioError::Device("WASAPI render thread closed on play".into()))?
        }

        pub fn pause(&self) {
            let _ = self.cmd_tx.send(RenderCommand::Pause);
            self.control_event.signal();
        }

        pub fn device_recoveries(&self) -> u64 {
            self.recoveries.load(Ordering::Relaxed)
        }
    }

    impl Drop for WasapiStream {
        fn drop(&mut self) {
            let _ = self.cmd_tx.send(RenderCommand::Shutdown);
            self.control_event.signal();
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_wasapi_thread(
        config: AudioConfig,
        ring_factory: impl FnOnce(u32, u16) -> Arc<RingBuffer>,
        volume: Volume,
        dsp_controls: Arc<DspControls>,
        clock: Arc<AtomicAudioClock>,
        lost: Arc<AtomicBool>,
        error_store: Arc<Mutex<Option<String>>>,
        control_event: Arc<EventSignal>,
        cmd_rx: mpsc::Receiver<RenderCommand>,
        init_tx: mpsc::SyncSender<Result<(WasapiOpenInfo, Arc<RingBuffer>), AudioError>>,
        recoveries: Arc<AtomicU64>,
    ) {
        let _com = match ComGuard::init_multithreaded() {
            Ok(g) => g,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };

        let audio_event = match EventSignal::new_auto_reset() {
            Ok(e) => e,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                return;
            }
        };

        // SAFETY: COM is initialized on this thread; creating the standard MMDeviceEnumerator.
        let enumerator: IMMDeviceEnumerator =
            match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                Ok(e) => e,
                Err(e) => {
                    let _ = init_tx.send(Err(AudioError::Device(format!(
                        "CoCreateInstance(MMDeviceEnumerator) failed: {e}"
                    ))));
                    return;
                }
            };

        let default_changed = Arc::new(AtomicBool::new(false));
        let notifier: IMMNotificationClient = EndpointNotifier {
            default_changed: default_changed.clone(),
            control_event: control_event.clone(),
        }
        .into();
        // SAFETY: `enumerator` and `notifier` are valid COM interfaces; we unregister
        // `notifier` before exiting this function.
        let notifier_registered =
            unsafe { enumerator.RegisterEndpointNotificationCallback(&notifier) }.is_ok();

        let mut active = match open_endpoint(&enumerator, &audio_event, config) {
            Ok(c) => c,
            Err(e) => {
                if notifier_registered {
                    // SAFETY: Paired with successful RegisterEndpointNotificationCallback.
                    let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&notifier) };
                }
                let _ = init_tx.send(Err(e));
                return;
            }
        };

        let expected_rate = active.info.sample_rate;
        let expected_channels = active.info.channels;
        let ring = ring_factory(expected_rate, expected_channels);

        // Pre-allocate DSP and scratch buffer ONCE before entering the real-time loop.
        let mut dsp =
            DspProcessor::new(dsp_controls, expected_rate, usize::from(expected_channels));
        let mut scratch =
            vec![0.0f32; active.info.buffer_frames as usize * usize::from(expected_channels)];

        let vol_gain = volume.gain_atomic();
        let vol_mute = volume.mute_atomic();

        if init_tx
            .send(Ok((active.info.clone(), ring.clone())))
            .is_err()
        {
            if notifier_registered {
                // SAFETY: Paired with successful RegisterEndpointNotificationCallback.
                let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&notifier) };
            }
            return;
        }

        // Elevate this render thread to MMCSS "Pro Audio" priority for glitch-free audio.
        let _mmcss = MmcssGuard::enter_pro_audio();

        let mut playing = false;
        let handles = [control_event.handle(), audio_event.handle()];

        'render_loop: loop {
            // SAFETY: Both handles are owned valid Win32 Event handles for the entire loop.
            let wait_res = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            if wait_res == WAIT_FAILED {
                if playing {
                    // SAFETY: Stopping client cleanly before exiting on wait failure.
                    let _ = unsafe { active.audio_client.Stop() };
                }
                clock.clear();
                lost.store(true, Ordering::Release);
                if let Ok(mut g) = error_store.lock() {
                    *g = Some("WASAPI WaitForMultipleObjects failed".to_string());
                }
                break 'render_loop;
            }
            let signalled_idx = wait_res.0;

            // Drain any pending control commands first.
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    RenderCommand::Play(ack) => {
                        if !playing {
                            // Prime one initial buffer before starting so event-driven
                            // Exclusive/Shared streams immediately emit clean audio.
                            let _ = render_period(
                                &active,
                                &ring,
                                &mut dsp,
                                &mut scratch,
                                &vol_gain,
                                &vol_mute,
                                &clock,
                            );
                            // SAFETY: `audio_client` is initialized and valid.
                            match unsafe { active.audio_client.Start() } {
                                Ok(()) => {
                                    playing = true;
                                    let _ = ack.send(Ok(()));
                                }
                                Err(e) => {
                                    let _ = ack.send(Err(AudioError::Device(format!(
                                        "IAudioClient::Start failed: {e}"
                                    ))));
                                }
                            }
                        } else {
                            let _ = ack.send(Ok(()));
                        }
                    }
                    RenderCommand::Pause => {
                        if playing {
                            // SAFETY: `audio_client` is initialized and valid.
                            let _ = unsafe { active.audio_client.Stop() };
                            playing = false;
                        }
                    }
                    RenderCommand::Shutdown => {
                        if playing {
                            // SAFETY: Stopping client cleanly before release.
                            let _ = unsafe { active.audio_client.Stop() };
                        }
                        break 'render_loop;
                    }
                }
            }

            // Check if the Windows default output device changed (e.g. headphones plugged in).
            let mut needs_recovery = default_changed.swap(false, Ordering::AcqRel);

            // Process audio buffer event (index 1).
            if playing && !needs_recovery && signalled_idx == 1 {
                if let Err(err) = render_period(
                    &active,
                    &ring,
                    &mut dsp,
                    &mut scratch,
                    &vol_gain,
                    &vol_mute,
                    &clock,
                ) {
                    if is_device_lost_error(&err) {
                        needs_recovery = true;
                    } else {
                        lost.store(true, Ordering::Release);
                        if let Ok(mut g) = error_store.lock() {
                            *g = Some(format!("WASAPI render error: {err}"));
                        }
                    }
                }
            }

            if needs_recovery {
                if playing {
                    // SAFETY: Stop invalidated/old client before re-opening.
                    let _ = unsafe { active.audio_client.Stop() };
                }
                clock.clear();

                let recovered = if config.auto_recover_device {
                    match open_endpoint(&enumerator, &audio_event, config) {
                        Ok(new_client)
                            if new_client.info.sample_rate == expected_rate
                                && new_client.info.channels == expected_channels =>
                        {
                            let needed_samples = new_client.info.buffer_frames as usize
                                * usize::from(new_client.info.channels);
                            if scratch.len() < needed_samples {
                                scratch.resize(needed_samples, 0.0);
                            }
                            active = new_client;
                            if playing {
                                let _ = render_period(
                                    &active,
                                    &ring,
                                    &mut dsp,
                                    &mut scratch,
                                    &vol_gain,
                                    &vol_mute,
                                    &clock,
                                );
                                // SAFETY: Newly opened client is initialized.
                                unsafe { active.audio_client.Start() }.is_ok()
                            } else {
                                true
                            }
                        }
                        _ => false,
                    }
                } else {
                    false
                };

                if recovered {
                    recoveries.fetch_add(1, Ordering::Relaxed);
                } else {
                    playing = false;
                    lost.store(true, Ordering::Release);
                    if let Ok(mut g) = error_store.lock() {
                        *g = Some(
                            "WASAPI audio endpoint invalidated or format changed; reopen required"
                                .to_string(),
                        );
                    }
                }
            }
        }

        if notifier_registered {
            // SAFETY: Paired with RegisterEndpointNotificationCallback before exiting thread.
            let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&notifier) };
        }
    }

    /// Lock-free, allocation-free render pass executed on each WASAPI event wake.
    #[allow(clippy::too_many_arguments)]
    fn render_period(
        active: &ActiveWasapiClient,
        ring: &RingBuffer,
        dsp: &mut DspProcessor,
        scratch: &mut [f32],
        vol_gain: &std::sync::atomic::AtomicU32,
        vol_mute: &AtomicBool,
        clock: &AtomicAudioClock,
    ) -> windows::core::Result<()> {
        let channels = usize::from(active.info.channels);
        let frames_to_write = if active.is_exclusive {
            active.info.buffer_frames
        } else {
            // SAFETY: `audio_client` is valid and initialized.
            let padding = unsafe { active.audio_client.GetCurrentPadding()? };
            active.info.buffer_frames.saturating_sub(padding)
        };

        if frames_to_write == 0 {
            return Ok(());
        }

        let sample_count = frames_to_write as usize * channels;
        let slice_len = sample_count.min(scratch.len());
        let actual_frames = (slice_len / channels) as u32;
        if actual_frames == 0 {
            return Ok(());
        }
        let actual_samples = actual_frames as usize * channels;

        // SAFETY: `render_client` is valid; `GetBuffer` returns a writable pointer
        // covering `actual_frames * channels * container_bytes` bytes until `ReleaseBuffer`.
        let raw_ptr = unsafe { active.render_client.GetBuffer(actual_frames)? };

        let buf = &mut scratch[..actual_samples];
        ring.pop_into(buf);
        dsp.process_interleaved(buf);

        let gain = if vol_mute.load(Ordering::Relaxed) {
            0.0f32
        } else {
            f32::from_bits(vol_gain.load(Ordering::Relaxed))
        };
        if gain != 1.0 {
            for s in buf.iter_mut() {
                *s *= gain;
            }
        }

        let byte_len = actual_samples * active.info.sample_format.container_bytes();
        // SAFETY: `raw_ptr` is valid for `byte_len` writable bytes owned by this
        // render pass between `GetBuffer` and `ReleaseBuffer`.
        let dst = unsafe { std::slice::from_raw_parts_mut(raw_ptr, byte_len) };
        convert_f32_to_format(buf, active.info.sample_format, dst);

        // SAFETY: Paired 1:1 with `GetBuffer(actual_frames)` above.
        unsafe { active.render_client.ReleaseBuffer(actual_frames, 0)? };

        if let Some(ref clk) = active.audio_clock {
            if active.clock_frequency > 0 {
                let mut pos = 0u64;
                let mut qpc = 0u64;
                // SAFETY: Valid mutable u64 pointers passed to IAudioClock::GetPosition.
                if unsafe { clk.GetPosition(&mut pos, Some(&mut qpc)) }.is_ok() {
                    clock.publish(pos, active.clock_frequency, qpc);
                }
            }
        }

        Ok(())
    }
}

#[cfg(windows)]
pub use win_impl::WasapiStream;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_fallback_sequence_windows_vs_non_windows() {
        assert_eq!(
            resolve_mode_sequence(AudioOutputMode::WasapiExclusive, true),
            &[
                AudioOutputMode::WasapiExclusive,
                AudioOutputMode::WasapiShared,
                AudioOutputMode::CpalFallback,
            ]
        );
        assert_eq!(
            resolve_mode_sequence(AudioOutputMode::WasapiShared, true),
            &[AudioOutputMode::WasapiShared, AudioOutputMode::CpalFallback]
        );
        assert_eq!(
            resolve_mode_sequence(AudioOutputMode::CpalFallback, true),
            &[AudioOutputMode::CpalFallback]
        );
        // Non-Windows always resolves cleanly to CpalFallback.
        assert_eq!(
            resolve_mode_sequence(AudioOutputMode::WasapiExclusive, false),
            &[AudioOutputMode::CpalFallback]
        );
        assert_eq!(
            resolve_mode_sequence(AudioOutputMode::WasapiShared, false),
            &[AudioOutputMode::CpalFallback]
        );
    }

    #[test]
    fn exclusive_probe_order_prefers_highest_precision() {
        let order = exclusive_format_probe_order();
        assert_eq!(order[0], AudioSampleFormat::F32);
        assert_eq!(order[1], AudioSampleFormat::I32);
        assert_eq!(order[2], AudioSampleFormat::I24In32);
        assert_eq!(order[3], AudioSampleFormat::I24);
        assert_eq!(order[4], AudioSampleFormat::I16);
    }

    #[test]
    fn aligned_period_and_latency_math() {
        // 480 frames at 48 kHz = 10 ms = 100_000 HNS units.
        assert_eq!(aligned_hns_period(480, 48_000), 100_000);
        assert!((buffer_latency_ms(480, 48_000) - 10.0).abs() < 1e-9);
        assert_eq!(aligned_hns_period(0, 48_000), 0);
        assert_eq!(aligned_hns_period(480, 0), 0);
        assert_eq!(buffer_latency_ms(480, 0), 0.0);
    }

    #[test]
    fn sample_format_conversion_f32_i16_i24_i24in32_i32() {
        let src = [0.0f32, 1.0, -1.0, 0.5, f32::NAN];

        // F32
        let mut dst_f32 = vec![0u8; src.len() * 4];
        convert_f32_to_format(&src, AudioSampleFormat::F32, &mut dst_f32);
        assert_eq!(f32::from_le_bytes(dst_f32[0..4].try_into().unwrap()), 0.0);
        assert_eq!(f32::from_le_bytes(dst_f32[4..8].try_into().unwrap()), 1.0);
        assert_eq!(f32::from_le_bytes(dst_f32[8..12].try_into().unwrap()), -1.0);
        assert_eq!(f32::from_le_bytes(dst_f32[16..20].try_into().unwrap()), 0.0);

        // I16
        let mut dst_i16 = vec![0u8; src.len() * 2];
        convert_f32_to_format(&src, AudioSampleFormat::I16, &mut dst_i16);
        assert_eq!(i16::from_le_bytes(dst_i16[0..2].try_into().unwrap()), 0);
        assert_eq!(
            i16::from_le_bytes(dst_i16[2..4].try_into().unwrap()),
            32_767
        );
        assert_eq!(
            i16::from_le_bytes(dst_i16[4..6].try_into().unwrap()),
            -32_767
        );

        // I24In32 (left-justified in 32-bit container: LSB must be 0)
        let mut dst_24_32 = vec![0u8; src.len() * 4];
        convert_f32_to_format(&src, AudioSampleFormat::I24In32, &mut dst_24_32);
        let pos_full = i32::from_le_bytes(dst_24_32[4..8].try_into().unwrap());
        assert_eq!(pos_full & 0xFF, 0, "I24In32 low byte must be 0");
        assert_eq!(pos_full >> 8, 8_388_607);

        // I24 packed
        let mut dst_i24 = vec![0u8; src.len() * 3];
        convert_f32_to_format(&src, AudioSampleFormat::I24, &mut dst_i24);
        assert_eq!(&dst_i24[3..6], &[0xFF, 0xFF, 0x7F]);

        // I32
        let mut dst_i32 = vec![0u8; src.len() * 4];
        convert_f32_to_format(&src, AudioSampleFormat::I32, &mut dst_i32);
        assert_eq!(
            i32::from_le_bytes(dst_i32[4..8].try_into().unwrap()),
            i32::MAX
        );
    }
}

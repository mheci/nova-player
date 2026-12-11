//! Windows 11 DXGI 1.6 + DisplayConfig display timing, HDR/SDR white-level
//! probing, and present mode policy selection.
//!
//! All Win32 / DXGI / DisplayConfig COM and API calls live strictly inside
//! `#[cfg(windows)] mod imp` with documented `// SAFETY:` invariants on every
//! `unsafe` block. Non-Windows targets compile a zero-unsafe fallback returning
//! deterministic 60 Hz SDR metadata.

use std::time::Duration;

use crate::telemetry::PresentModeLabel;

/// `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING` bit value (0x800).
pub const DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING_BITS: u32 = 0x0000_0800;
/// `DXGI_PRESENT_ALLOW_TEARING` bit value (0x200).
pub const DXGI_PRESENT_ALLOW_TEARING_BITS: u32 = 0x0000_0200;

/// ITU-R BT.2408 reference SDR diffuse white luminance in cd/m2.
pub const DEFAULT_SDR_WHITE_LEVEL_NITS: f32 = 203.0;
/// Windows 11 baseline SDR white level (`SDRWhiteLevel == 1000` -> 80 nits).
pub const WINDOWS_BASE_SDR_WHITE_NITS: f32 = 80.0;

/// High-level presentation / synchronization policy mapped cleanly to both
/// `wgpu::PresentMode` and Windows 11 DXGI 1.6 swapchain tearing flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PresentModePolicy {
    /// Strict VSync (`wgpu::PresentMode::Fifo`, sync interval 1, tear-free).
    #[default]
    VSync,
    /// Low-latency triple-buffered mailbox (`wgpu::PresentMode::Mailbox` with
    /// fallback to `FifoRelaxed` / `Fifo`, tear-free).
    LowLatency,
    /// Variable Refresh Rate / FreeSync / G-Sync tearing-capable present
    /// (`wgpu::PresentMode::Immediate` + `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING`
    /// and `DXGI_PRESENT_ALLOW_TEARING` when supported by the host).
    VrrTearing,
}

impl PresentModePolicy {
    /// Select the best supported `wgpu::PresentMode` from `available` given
    /// host tearing support (`supports_tearing`).
    pub fn select_wgpu_present_mode(
        self,
        available: &[wgpu::PresentMode],
        supports_tearing: bool,
    ) -> wgpu::PresentMode {
        let has = |m: wgpu::PresentMode| available.contains(&m);
        match self {
            Self::VSync => {
                if has(wgpu::PresentMode::Fifo) {
                    wgpu::PresentMode::Fifo
                } else {
                    available
                        .first()
                        .copied()
                        .unwrap_or(wgpu::PresentMode::Fifo)
                }
            }
            Self::LowLatency => {
                if has(wgpu::PresentMode::Mailbox) {
                    wgpu::PresentMode::Mailbox
                } else if has(wgpu::PresentMode::FifoRelaxed) {
                    wgpu::PresentMode::FifoRelaxed
                } else if has(wgpu::PresentMode::Fifo) {
                    wgpu::PresentMode::Fifo
                } else {
                    available
                        .first()
                        .copied()
                        .unwrap_or(wgpu::PresentMode::Fifo)
                }
            }
            Self::VrrTearing => {
                if supports_tearing && has(wgpu::PresentMode::Immediate) {
                    wgpu::PresentMode::Immediate
                } else if has(wgpu::PresentMode::Mailbox) {
                    wgpu::PresentMode::Mailbox
                } else if has(wgpu::PresentMode::Fifo) {
                    wgpu::PresentMode::Fifo
                } else {
                    available
                        .first()
                        .copied()
                        .unwrap_or(wgpu::PresentMode::Fifo)
                }
            }
        }
    }

    /// True when DXGI swapchain tearing should be enabled for this policy.
    pub const fn allow_tearing(self, supports_tearing: bool) -> bool {
        matches!(self, Self::VrrTearing) && supports_tearing
    }

    /// DXGI 1.6 swapchain creation flags (`DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING`
    /// when `VrrTearing` and supported, else `0`).
    pub const fn dxgi_swapchain_flags(self, supports_tearing: bool) -> u32 {
        if self.allow_tearing(supports_tearing) {
            DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING_BITS
        } else {
            0
        }
    }

    /// DXGI `Present` flags (`DXGI_PRESENT_ALLOW_TEARING` when `VrrTearing` and
    /// supported, else `0`).
    pub const fn dxgi_present_flags(self, supports_tearing: bool) -> u32 {
        if self.allow_tearing(supports_tearing) {
            DXGI_PRESENT_ALLOW_TEARING_BITS
        } else {
            0
        }
    }

    /// DXGI `Present` sync interval (`0` for VRR tearing, `1` for VSync / LowLatency).
    pub const fn dxgi_sync_interval(self, supports_tearing: bool) -> u32 {
        if self.allow_tearing(supports_tearing) {
            0
        } else {
            1
        }
    }

    /// Map policy + resolved `wgpu::PresentMode` to the telemetry label shown in
    /// the HUD.
    pub const fn to_telemetry_label(
        self,
        chosen: wgpu::PresentMode,
        dxgi_flip_model: bool,
    ) -> PresentModeLabel {
        match (self, chosen) {
            (Self::VrrTearing, wgpu::PresentMode::Immediate) if dxgi_flip_model => {
                PresentModeLabel::DxgiFlipTearing
            }
            (_, wgpu::PresentMode::Immediate) => PresentModeLabel::Immediate,
            (_, wgpu::PresentMode::Mailbox) => PresentModeLabel::Mailbox,
            (_, wgpu::PresentMode::FifoRelaxed) => PresentModeLabel::FifoRelaxed,
            _ if dxgi_flip_model => PresentModeLabel::DxgiFlipDiscard,
            _ => PresentModeLabel::Fifo,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::VSync => "vsync",
            Self::LowLatency => "low-latency",
            Self::VrrTearing => "vrr-tearing",
        }
    }
}

/// Exact display refresh rate, luminance, HDR, SDR white level, and VRR
/// capabilities probed via Windows 11 DisplayConfig + DXGI 1.6 `IDXGIOutput6`
/// (with a clean 60 Hz SDR fallback on non-Windows hosts).
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayTimingInfo {
    /// OS display device identifier (e.g. `\\.\DISPLAY1`).
    pub display_name: String,
    /// Desktop pixel width of this output.
    pub width: u32,
    /// Desktop pixel height of this output.
    pub height: u32,
    /// Exact rational vertical refresh numerator (e.g. `60000`, `144000`, `60`).
    pub refresh_num: u32,
    /// Exact rational vertical refresh denominator (e.g. `1001`, `1000`, `1`).
    pub refresh_den: u32,
    /// Output bits per color channel reported by `IDXGIOutput6` (e.g. 8 or 10).
    pub bits_per_color: u32,
    /// True if the display supports HDR / Windows Advanced Color.
    pub hdr_supported: bool,
    /// True if Windows HDR (ST.2084 PQ / BT.2020) is currently active on this output.
    pub hdr_active: bool,
    /// Maximum peak luminance in cd/m2 reported by `IDXGIOutput6::GetDesc1`.
    pub max_luminance_nits: f32,
    /// Minimum black luminance in cd/m2 reported by `IDXGIOutput6::GetDesc1`.
    pub min_luminance_nits: f32,
    /// Maximum sustained full-frame luminance in cd/m2.
    pub max_full_frame_luminance_nits: f32,
    /// Windows 11 SDR content white level in cd/m2 (`(SDRWhiteLevel / 1000) * 80`).
    pub sdr_white_level_nits: f32,
    /// True when DXGI 1.5 `DXGI_FEATURE_PRESENT_ALLOW_TEARING` (VRR) is supported.
    pub vrr_tearing_supported: bool,
    /// True when this output's desktop rect contains the primary origin `(0, 0)`.
    pub is_primary: bool,
}

impl Default for DisplayTimingInfo {
    fn default() -> Self {
        Self::fallback_60hz()
    }
}

impl DisplayTimingInfo {
    /// Safe 60 Hz SDR fallback used on headless or non-Windows hosts.
    pub fn fallback_60hz() -> Self {
        Self {
            display_name: "default-display".into(),
            width: 1920,
            height: 1080,
            refresh_num: 60,
            refresh_den: 1,
            bits_per_color: 8,
            hdr_supported: false,
            hdr_active: false,
            max_luminance_nits: 250.0,
            min_luminance_nits: 0.05,
            max_full_frame_luminance_nits: 250.0,
            sdr_white_level_nits: DEFAULT_SDR_WHITE_LEVEL_NITS,
            vrr_tearing_supported: false,
            is_primary: true,
        }
    }

    /// Exact floating-point vertical refresh rate in Hz (`refresh_num / refresh_den`).
    pub fn refresh_hz(&self) -> f64 {
        let den = self.refresh_den.max(1);
        let num = self.refresh_num.max(1);
        f64::from(num) / f64::from(den)
    }

    /// Nominal duration of one display refresh interval.
    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.refresh_hz().max(1.0))
    }

    /// Choose a sensible [`PresentModePolicy`] for this display.
    pub fn recommended_present_policy(&self, prefer_low_latency: bool) -> PresentModePolicy {
        if prefer_low_latency && self.vrr_tearing_supported {
            PresentModePolicy::VrrTearing
        } else if prefer_low_latency {
            PresentModePolicy::LowLatency
        } else {
            PresentModePolicy::VSync
        }
    }
}

/// Convert Windows `DISPLAYCONFIG_SDR_WHITE_LEVEL.SDRWhiteLevel` raw value
/// (`1000` == 80 cd/m2, `2500` == 200 cd/m2, `6000` == 480 cd/m2) into nits.
pub fn sdr_white_level_from_windows_raw(raw_level: u32) -> f32 {
    if raw_level == 0 {
        return DEFAULT_SDR_WHITE_LEVEL_NITS;
    }
    ((raw_level as f32 / 1000.0) * WINDOWS_BASE_SDR_WHITE_NITS).clamp(80.0, 480.0)
}

/// Probe all active displays attached to this host. Never panics; returns at
/// least one fallback [`DisplayTimingInfo`] when running headless or on
/// non-Windows platforms.
pub fn probe_displays() -> Vec<DisplayTimingInfo> {
    let displays = imp::probe_displays();
    if displays.is_empty() {
        vec![DisplayTimingInfo::fallback_60hz()]
    } else {
        displays
    }
}

/// Probe the primary active display (or the first active display / fallback).
pub fn probe_primary_display() -> DisplayTimingInfo {
    let displays = probe_displays();
    displays
        .iter()
        .find(|d| d.is_primary)
        .cloned()
        .unwrap_or_else(|| displays.into_iter().next().unwrap_or_default())
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod imp {
    use std::collections::HashMap;
    use std::ffi::c_void;

    use windows::core::Interface;
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIFactory4, IDXGIFactory5, IDXGIOutput6,
        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
    };

    use super::{
        sdr_white_level_from_windows_raw, DisplayTimingInfo, DEFAULT_SDR_WHITE_LEVEL_NITS,
    };

    #[derive(Clone, Debug)]
    struct DisplayConfigMeta {
        refresh_num: u32,
        refresh_den: u32,
        hdr_supported: bool,
        hdr_active: bool,
        sdr_white_level_nits: f32,
    }

    fn utf16_z_to_string(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    fn query_display_config_map() -> HashMap<String, DisplayConfigMeta> {
        let mut map = HashMap::new();
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: `path_count` and `mode_count` are valid mutable stack references.
        let status = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if status != ERROR_SUCCESS || path_count == 0 {
            return map;
        }

        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: `paths` and `modes` are sized according to `GetDisplayConfigBufferSizes`.
        let status = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status != ERROR_SUCCESS {
            return map;
        }
        paths.truncate(path_count as usize);

        for path in &paths {
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: `src_name.header.size` matches `DISPLAYCONFIG_SOURCE_DEVICE_NAME` and
            // `header.type` requests `GET_SOURCE_NAME`.
            if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } != 0 {
                continue;
            }
            let device_name = utf16_z_to_string(&src_name.viewGdiDeviceName);
            if device_name.is_empty() {
                continue;
            }

            let refresh_num = path.targetInfo.refreshRate.Numerator;
            let refresh_den = path.targetInfo.refreshRate.Denominator;

            let mut sdr_white_level_nits = DEFAULT_SDR_WHITE_LEVEL_NITS;
            let mut sdr_white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                SDRWhiteLevel: 0,
            };
            // SAFETY: `sdr_white.header.size` matches `DISPLAYCONFIG_SDR_WHITE_LEVEL` and
            // `header.type` requests `GET_SDR_WHITE_LEVEL`.
            if unsafe { DisplayConfigGetDeviceInfo(&mut sdr_white.header) } == 0
                && sdr_white.SDRWhiteLevel > 0
            {
                sdr_white_level_nits = sdr_white_level_from_windows_raw(sdr_white.SDRWhiteLevel);
            }

            let mut hdr_supported = false;
            let mut hdr_active = false;
            let mut adv_color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: `adv_color.header.size` matches `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO`
            // and `header.type` requests `GET_ADVANCED_COLOR_INFO`.
            if unsafe { DisplayConfigGetDeviceInfo(&mut adv_color.header) } == 0 {
                // SAFETY: Reading `Anonymous.value` from the Win32 bitfield union is POD.
                let bits = unsafe { adv_color.Anonymous.value };
                hdr_supported = (bits & 0x1) != 0;
                hdr_active = (bits & 0x2) != 0;
            }

            map.insert(
                device_name,
                DisplayConfigMeta {
                    refresh_num: if refresh_num > 0 { refresh_num } else { 60 },
                    refresh_den: if refresh_den > 0 { refresh_den } else { 1 },
                    hdr_supported,
                    hdr_active,
                    sdr_white_level_nits,
                },
            );
        }

        map
    }

    pub(super) fn probe_displays() -> Vec<DisplayTimingInfo> {
        let mut results = Vec::new();
        let dc_map = query_display_config_map();

        // SAFETY: `CreateDXGIFactory1` has no pointer preconditions and returns an owned COM object.
        let Ok(factory4) = (unsafe { CreateDXGIFactory1::<IDXGIFactory4>() }) else {
            return results;
        };

        let mut vrr_tearing_supported = false;
        if let Ok(factory5) = factory4.cast::<IDXGIFactory5>() {
            let mut allow_tearing: i32 = 0;
            // SAFETY: `allow_tearing` is a 4-byte BOOL matching `DXGI_FEATURE_PRESENT_ALLOW_TEARING`.
            let hr = unsafe {
                factory5.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    (&mut allow_tearing as *mut i32).cast::<c_void>(),
                    std::mem::size_of::<i32>() as u32,
                )
            };
            if hr.is_ok() && allow_tearing != 0 {
                vrr_tearing_supported = true;
            }
        }

        let mut adapter_idx = 0u32;
        // SAFETY: `EnumAdapters1` returns valid COM adapters until DXGI_ERROR_NOT_FOUND.
        while let Ok(adapter) = unsafe { factory4.EnumAdapters1(adapter_idx) } {
            adapter_idx += 1;
            let mut out_idx = 0u32;
            // SAFETY: `EnumOutputs` returns valid COM outputs until DXGI_ERROR_NOT_FOUND.
            while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                out_idx += 1;
                let Ok(output6) = output.cast::<IDXGIOutput6>() else {
                    continue;
                };
                // SAFETY: `output6` is a valid `IDXGIOutput6` COM interface.
                let Ok(desc1) = (unsafe { output6.GetDesc1() }) else {
                    continue;
                };
                if !desc1.AttachedToDesktop.as_bool() {
                    continue;
                }
                let display_name = utf16_z_to_string(&desc1.DeviceName);
                let rect = desc1.DesktopCoordinates;
                let width = (rect.right - rect.left).max(1) as u32;
                let height = (rect.bottom - rect.top).max(1) as u32;
                let is_primary = rect.left == 0 && rect.top == 0;

                let dxgi_hdr_active =
                    desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;

                let (refresh_num, refresh_den, hdr_supported, hdr_active, sdr_white_level_nits) =
                    if let Some(meta) = dc_map.get(&display_name) {
                        (
                            meta.refresh_num,
                            meta.refresh_den,
                            meta.hdr_supported || dxgi_hdr_active,
                            meta.hdr_active || dxgi_hdr_active,
                            meta.sdr_white_level_nits,
                        )
                    } else {
                        (
                            60,
                            1,
                            dxgi_hdr_active,
                            dxgi_hdr_active,
                            DEFAULT_SDR_WHITE_LEVEL_NITS,
                        )
                    };

                results.push(DisplayTimingInfo {
                    display_name,
                    width,
                    height,
                    refresh_num,
                    refresh_den,
                    bits_per_color: desc1.BitsPerColor,
                    hdr_supported,
                    hdr_active,
                    max_luminance_nits: desc1.MaxLuminance,
                    min_luminance_nits: desc1.MinLuminance,
                    max_full_frame_luminance_nits: desc1.MaxFullFrameLuminance,
                    sdr_white_level_nits,
                    vrr_tearing_supported,
                    is_primary,
                });
            }
        }

        results
    }
}

#[cfg(not(windows))]
mod imp {
    use super::DisplayTimingInfo;

    pub(super) fn probe_displays() -> Vec<DisplayTimingInfo> {
        vec![DisplayTimingInfo::fallback_60hz()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn present_mode_policy_maps_wgpu_and_dxgi_flags() {
        let all_modes = [
            wgpu::PresentMode::Fifo,
            wgpu::PresentMode::FifoRelaxed,
            wgpu::PresentMode::Mailbox,
            wgpu::PresentMode::Immediate,
        ];

        assert_eq!(
            PresentModePolicy::VSync.select_wgpu_present_mode(&all_modes, true),
            wgpu::PresentMode::Fifo
        );
        assert_eq!(PresentModePolicy::VSync.dxgi_swapchain_flags(true), 0);
        assert_eq!(PresentModePolicy::VSync.dxgi_present_flags(true), 0);
        assert_eq!(PresentModePolicy::VSync.dxgi_sync_interval(true), 1);

        assert_eq!(
            PresentModePolicy::LowLatency.select_wgpu_present_mode(&all_modes, true),
            wgpu::PresentMode::Mailbox
        );
        assert_eq!(
            PresentModePolicy::LowLatency
                .select_wgpu_present_mode(&[wgpu::PresentMode::Fifo], true),
            wgpu::PresentMode::Fifo
        );
        assert_eq!(PresentModePolicy::LowLatency.dxgi_swapchain_flags(true), 0);

        assert_eq!(
            PresentModePolicy::VrrTearing.select_wgpu_present_mode(&all_modes, true),
            wgpu::PresentMode::Immediate
        );
        assert_eq!(
            PresentModePolicy::VrrTearing.dxgi_swapchain_flags(true),
            DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING_BITS
        );
        assert_eq!(
            PresentModePolicy::VrrTearing.dxgi_present_flags(true),
            DXGI_PRESENT_ALLOW_TEARING_BITS
        );
        assert_eq!(PresentModePolicy::VrrTearing.dxgi_sync_interval(true), 0);

        // Without tearing support, VrrTearing falls back safely to Mailbox/Fifo with zero tearing flags.
        assert_eq!(
            PresentModePolicy::VrrTearing.select_wgpu_present_mode(&all_modes, false),
            wgpu::PresentMode::Mailbox
        );
        assert_eq!(PresentModePolicy::VrrTearing.dxgi_swapchain_flags(false), 0);
        assert_eq!(PresentModePolicy::VrrTearing.dxgi_present_flags(false), 0);
        assert_eq!(PresentModePolicy::VrrTearing.dxgi_sync_interval(false), 1);
    }

    #[test]
    fn windows_sdr_white_level_conversion_and_clamping() {
        assert!((sdr_white_level_from_windows_raw(1000) - 80.0).abs() < 1e-3);
        assert!((sdr_white_level_from_windows_raw(2500) - 200.0).abs() < 1e-3);
        assert!((sdr_white_level_from_windows_raw(6000) - 480.0).abs() < 1e-3);
        assert!((sdr_white_level_from_windows_raw(0) - DEFAULT_SDR_WHITE_LEVEL_NITS).abs() < 1e-3);
        assert!((sdr_white_level_from_windows_raw(100) - 80.0).abs() < 1e-3);
        assert!((sdr_white_level_from_windows_raw(99_999) - 480.0).abs() < 1e-3);
    }

    #[test]
    fn probe_primary_display_returns_valid_rational_timing() {
        let info = probe_primary_display();
        assert!(info.width > 0 && info.height > 0);
        assert!(info.refresh_num > 0 && info.refresh_den > 0);
        let hz = info.refresh_hz();
        assert!(
            (20.0..=1000.0).contains(&hz),
            "probed refresh rate out of sane range: {hz} Hz ({}/{})",
            info.refresh_num,
            info.refresh_den
        );
        assert!(
            (80.0..=480.0).contains(&info.sdr_white_level_nits),
            "SDR white level out of range: {} nits",
            info.sdr_white_level_nits
        );
        assert!(info.frame_interval() > Duration::ZERO);
    }
}

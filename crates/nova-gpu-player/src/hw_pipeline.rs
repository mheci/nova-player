//! Live zero-copy D3D11VA hardware decode + `nova-d3d11-wgpu` GPU bridge
//! coordinator with automatic `ReconfigureRequired` recovery and graceful
//! software-decode fallback reporting.
//!
//! Strictly `#![forbid(unsafe_code)]`; all Windows D3D11/DX12 FFI stays
//! encapsulated inside `nova-hwdecode` and `nova-d3d11-wgpu`.

use nova_d3d11_wgpu::{Colorimetry, SurfacePixelFormat, ZeroCopyFrameDescriptor};
use nova_hwdecode::{Codec, FallbackReason, FrameExportMetadata, OutputFormat};

/// CLI / runtime policy for hardware video decoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HwDecodeMode {
    /// Attempt D3D11VA zero-copy decode on supported H.264 / HEVC streams and
    /// fall back seamlessly to pure-Rust software decode when unsupported.
    #[default]
    Auto,
    /// Force pure-Rust software video decoding.
    Off,
}

impl HwDecodeMode {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
        }
    }
}

/// Active video decode path reported in the `Shift+I` HUD and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeBackendStatus {
    /// Live D3D11VA hardware decode -> DX12/wgpu zero-copy shared texture import.
    HwD3d11VaZeroCopy {
        codec: &'static str,
        format: &'static str,
        reconfigures: u32,
    },
    /// Pure-Rust software decode, optionally explaining why HW decode fell back.
    SwRust { fallback_reason: Option<String> },
}

impl Default for DecodeBackendStatus {
    fn default() -> Self {
        Self::SwRust {
            fallback_reason: None,
        }
    }
}

impl DecodeBackendStatus {
    /// Compact label for the `Shift+I` telemetry HUD.
    pub fn hud_label(&self) -> String {
        match self {
            Self::HwD3d11VaZeroCopy {
                codec,
                format,
                reconfigures,
            } => {
                if *reconfigures > 0 {
                    format!("HW: D3D11VA Zero-Copy ({codec}/{format}, reconf={reconfigures})")
                } else {
                    format!("HW: D3D11VA Zero-Copy ({codec}/{format})")
                }
            }
            Self::SwRust {
                fallback_reason: Some(reason),
            } => format!("SW: Rust (fallback: {reason})"),
            Self::SwRust {
                fallback_reason: None,
            } => "SW: Rust".into(),
        }
    }

    pub fn is_hw_active(&self) -> bool {
        matches!(self, Self::HwD3d11VaZeroCopy { .. })
    }
}

/// Convert `nova-hwdecode::FrameExportMetadata` into a `nova-d3d11-wgpu`
/// [`ZeroCopyFrameDescriptor`] ready for [`nova_d3d11_wgpu::HwVideoBridge`].
pub fn export_to_bridge_descriptor(
    export: &FrameExportMetadata,
    colorimetry: Colorimetry,
) -> ZeroCopyFrameDescriptor {
    let format = match export.format {
        OutputFormat::Nv12 => SurfacePixelFormat::Nv12,
        OutputFormat::P010 => SurfacePixelFormat::P010,
    };
    ZeroCopyFrameDescriptor {
        pts: export.pts,
        format,
        coded_width: export.coded_width,
        coded_height: export.coded_height,
        display_width: export.display_width,
        display_height: export.display_height,
        texture_width: export.texture_width,
        texture_height: export.texture_height,
        shared_handle: export.shared_handle,
        fence_shared_handle: export.fence_shared_handle,
        fence_value: export.fence_value,
        adapter_luid: export.adapter_luid,
        colorimetry,
    }
}

/// Map a container video codec name to a supported D3D11VA [`Codec`].
pub fn codec_from_name(codec_name: &str) -> Option<Codec> {
    match codec_name.trim().to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" => Some(Codec::H264),
        "hevc" | "h265" | "hvc1" | "hev1" => Some(Codec::Hevc),
        _ => None,
    }
}

#[cfg(windows)]
fn codec_label(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC",
    }
}

/// Live zero-copy hardware video decode + GPU import pipeline.
///
/// On Windows (`#[cfg(windows)]`), coordinates `nova_hwdecode::HwDecodeSession`
/// and `nova_d3d11_wgpu::HwVideoBridge` so decoded NV12/P010 frames stay on the
/// GPU end-to-end with zero CPU `Map()` readback. On non-Windows targets or
/// unsupported streams, reports a typed fallback reason and cleanly enters
/// `SwRust` mode.
pub struct HwDecodePipeline {
    mode: HwDecodeMode,
    status: DecodeBackendStatus,
    fallback_reason: Option<FallbackReason>,
    #[cfg(windows)]
    session: Option<nova_hwdecode::HwDecodeSession>,
    #[cfg(windows)]
    bridge: Option<nova_d3d11_wgpu::HwVideoBridge>,
}

impl HwDecodePipeline {
    /// Create a pipeline explicitly disabled (`SwRust`) or probing for a stream.
    pub fn disabled(reason: Option<String>) -> Self {
        Self {
            mode: HwDecodeMode::Off,
            status: DecodeBackendStatus::SwRust {
                fallback_reason: reason,
            },
            fallback_reason: None,
            #[cfg(windows)]
            session: None,
            #[cfg(windows)]
            bridge: None,
        }
    }

    /// Attempt to open a live zero-copy D3D11VA decode + DX12 wgpu bridge
    /// session for the given stream. Never panics; always returns a valid
    /// pipeline reflecting either `HwD3d11VaZeroCopy` or `SwRust` with a clear
    /// fallback reason.
    pub fn open_for_stream(
        mode: HwDecodeMode,
        codec_name: Option<&str>,
        width: u32,
        height: u32,
        extra_data: Option<&[u8]>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Self {
        if mode == HwDecodeMode::Off {
            return Self::disabled(Some("disabled by --hwdecode off".into()));
        }

        let Some(codec_str) = codec_name else {
            return Self::disabled(Some("no video stream".into()));
        };
        let Some(codec) = codec_from_name(codec_str) else {
            return Self {
                mode,
                status: DecodeBackendStatus::SwRust {
                    fallback_reason: Some(format!("codec '{codec_str}' uses pure-Rust SW decode")),
                },
                fallback_reason: Some(FallbackReason::HardwareProfileUnavailable),
                #[cfg(windows)]
                session: None,
                #[cfg(windows)]
                bridge: None,
            };
        };

        #[cfg(windows)]
        {
            let session = match nova_hwdecode::HwDecodeSession::open(
                codec,
                width.max(16),
                height.max(16),
                extra_data,
            ) {
                Ok(session) => session,
                Err(err) => {
                    let reason = nova_hwdecode::classify_fallback(&err);
                    return Self {
                        mode,
                        status: DecodeBackendStatus::SwRust {
                            fallback_reason: Some(err.to_string()),
                        },
                        fallback_reason: reason,
                        session: None,
                        bridge: None,
                    };
                }
            };

            let bridge = match nova_d3d11_wgpu::HwVideoBridge::new(device.clone(), queue.clone()) {
                Ok(bridge) => bridge,
                Err(err) => {
                    return Self {
                        mode,
                        status: DecodeBackendStatus::SwRust {
                            fallback_reason: Some(format!("zero-copy bridge unavailable: {err}")),
                        },
                        fallback_reason: Some(FallbackReason::DeviceUnavailable),
                        session: None,
                        bridge: None,
                    };
                }
            };

            let fmt_name = session.output_format().name();
            Self {
                mode,
                status: DecodeBackendStatus::HwD3d11VaZeroCopy {
                    codec: codec_label(codec),
                    format: fmt_name,
                    reconfigures: 0,
                },
                fallback_reason: None,
                session: Some(session),
                bridge: Some(bridge),
            }
        }

        #[cfg(not(windows))]
        {
            let _ = (codec, width, height, extra_data, device, queue);
            Self {
                mode,
                status: DecodeBackendStatus::SwRust {
                    fallback_reason: Some("D3D11VA zero-copy is Windows-only".into()),
                },
                fallback_reason: Some(FallbackReason::DeviceUnavailable),
            }
        }
    }

    pub fn mode(&self) -> HwDecodeMode {
        self.mode
    }

    pub fn status(&self) -> &DecodeBackendStatus {
        &self.status
    }

    pub fn is_hw_active(&self) -> bool {
        self.status.is_hw_active()
    }

    pub fn fallback_reason(&self) -> Option<FallbackReason> {
        self.fallback_reason
    }

    pub fn hud_label(&self) -> String {
        self.status.hud_label()
    }

    /// Decode one Annex B access unit on the GPU and import/convert it directly
    /// into a display-sized `wgpu::Texture` (`Rgba8Unorm`) with zero CPU
    /// readback.
    ///
    /// On dynamic resolution/format changes, `HwDecodeSession` automatically
    /// recovers from `ReconfigureRequired` and invalidates the bridge cache.
    /// On unsupported bitstream features, records the typed [`FallbackReason`]
    /// and switches cleanly to `SwRust` so the caller can fall back seamlessly.
    #[cfg(windows)]
    pub fn decode_and_import_zero_copy(
        &mut self,
        access_unit: &[u8],
        pts: i64,
        colorimetry: Colorimetry,
    ) -> Result<Option<wgpu::Texture>, String> {
        if self.session.is_none() || self.bridge.is_none() {
            return Err("HW decode session inactive (SW fallback active)".into());
        }

        let decode_result = self
            .session
            .as_mut()
            .expect("checked above")
            .decode_access_unit_zero_copy(access_unit, pts);
        let decoded = match decode_result {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(None),
            Err(err) => {
                let reason = nova_hwdecode::classify_fallback(&err);
                self.fallback_reason = reason;
                self.status = DecodeBackendStatus::SwRust {
                    fallback_reason: Some(
                        reason
                            .map(|r| r.to_string())
                            .unwrap_or_else(|| err.to_string()),
                    ),
                };
                self.session = None;
                self.bridge = None;
                return Err(err.to_string());
            }
        };

        if decoded.reconfigured() {
            if let Some(bridge) = self.bridge.as_mut() {
                bridge.invalidate_cache();
            }
        }
        if let Some(session) = self.session.as_ref() {
            self.status = DecodeBackendStatus::HwD3d11VaZeroCopy {
                codec: codec_label(session.codec()),
                format: session.output_format().name(),
                reconfigures: session.reconfigure_count(),
            };
        }

        let desc = export_to_bridge_descriptor(decoded.export(), colorimetry);
        let import_result = self
            .bridge
            .as_mut()
            .expect("checked above")
            .import_and_convert_rgba(&desc)
            .map(|(tex, fence)| (tex.clone(), fence));
        match import_result {
            Ok((tex, consumer_fence)) => {
                if let Some(session) = self.session.as_mut() {
                    let _ = session.notify_consumer_released(consumer_fence);
                }
                Ok(Some(tex))
            }
            Err(err) => {
                self.fallback_reason = Some(FallbackReason::DeviceUnavailable);
                self.status = DecodeBackendStatus::SwRust {
                    fallback_reason: Some(format!("zero-copy import failed: {err}")),
                };
                self.session = None;
                self.bridge = None;
                Err(err.to_string())
            }
        }
    }

    #[cfg(not(windows))]
    pub fn decode_and_import_zero_copy(
        &mut self,
        _access_unit: &[u8],
        _pts: i64,
        _colorimetry: Colorimetry,
    ) -> Result<Option<wgpu::Texture>, String> {
        Err("D3D11VA zero-copy is Windows-only".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_codec_names_and_formats_hud_labels() {
        assert_eq!(codec_from_name("h264"), Some(Codec::H264));
        assert_eq!(codec_from_name("HEVC"), Some(Codec::Hevc));
        assert_eq!(codec_from_name("vp9"), None);

        let hw = DecodeBackendStatus::HwD3d11VaZeroCopy {
            codec: "HEVC",
            format: "P010",
            reconfigures: 1,
        };
        assert!(hw.is_hw_active());
        assert_eq!(
            hw.hud_label(),
            "HW: D3D11VA Zero-Copy (HEVC/P010, reconf=1)"
        );

        let sw = DecodeBackendStatus::SwRust {
            fallback_reason: Some("interlaced video unsupported".into()),
        };
        assert!(!sw.is_hw_active());
        assert_eq!(
            sw.hud_label(),
            "SW: Rust (fallback: interlaced video unsupported)"
        );
    }

    #[test]
    fn converts_hwdecode_export_to_bridge_descriptor() {
        let export = FrameExportMetadata {
            pts: 90_000,
            slot: 2,
            format: OutputFormat::P010,
            coded_width: 1920,
            coded_height: 1088,
            display_width: 1920,
            display_height: 1080,
            texture_width: 1920,
            texture_height: 1088,
            shared_handle: 0x1111,
            fence_shared_handle: Some(0x2222),
            fence_value: 7,
            adapter_luid: (42, 0),
        };
        let desc = export_to_bridge_descriptor(&export, Colorimetry::BT2020_PQ);
        assert_eq!(desc.format, SurfacePixelFormat::P010);
        assert_eq!(desc.display_width, 1920);
        assert_eq!(desc.display_height, 1080);
        assert_eq!(desc.texture_width, 1920);
        assert_eq!(desc.fence_value, 7);
        assert!(desc.validate().is_ok());
    }
}

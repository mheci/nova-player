//! High-level live zero-copy hardware decode session helpers for H.264,
//! HEVC 8-bit (`NV12`), and HEVC 10-bit (`P010`) streams.
//!
//! Provides automatic `ReconfigureRequired` recovery, zero-CPU-readback
//! GPU frame export (`decode_access_unit_zero_copy`), consumer fence
//! coordination, and typed [`FallbackReason`] reporting.

use crate::{
    Codec, DecodedFrame, Error, FallbackReason, FrameExportMetadata, HwDecoder, OutputFormat,
    Result,
};

/// One hardware-decoded picture paired with its zero-copy shared NT handle and
/// cross-API fence metadata.
///
/// Retains the underlying [`DecodedFrame`] DPB slot lease until dropped so the
/// decoder cannot overwrite the slot while the caller holds this picture.
#[derive(Debug)]
pub struct ZeroCopyDecodedFrame {
    pub frame: DecodedFrame,
    pub export: FrameExportMetadata,
    /// True if this access unit triggered an automatic dynamic resolution or
    /// format reconfiguration (`ReconfigureRequired`) before succeeding.
    pub reconfigured: bool,
}

impl ZeroCopyDecodedFrame {
    pub fn pts(&self) -> i64 {
        self.export.pts
    }

    pub fn format(&self) -> OutputFormat {
        self.export.format
    }

    pub fn display_size(&self) -> (u32, u32) {
        (self.export.display_width, self.export.display_height)
    }

    pub fn coded_size(&self) -> (u32, u32) {
        (self.export.coded_width, self.export.coded_height)
    }

    pub fn texture_size(&self) -> (u32, u32) {
        (self.export.texture_width, self.export.texture_height)
    }

    pub fn export(&self) -> &FrameExportMetadata {
        &self.export
    }

    pub fn reconfigured(&self) -> bool {
        self.reconfigured
    }
}

/// Summary counters and fallback diagnostics for a live [`HwDecodeSession`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwSessionStats {
    pub codec: Codec,
    pub output_format: OutputFormat,
    pub frames_decoded: u64,
    pub reconfigure_count: u32,
    pub last_fallback_reason: Option<FallbackReason>,
}

impl HwDecoder {
    /// Decode one H.264 / HEVC 8-bit / HEVC 10-bit Annex B access unit and
    /// immediately export it on the GPU (zero CPU `Map()` readback) into a
    /// shareable `NV12` or `P010` surface with cross-API fence metadata.
    ///
    /// If the incoming access unit triggers [`crate::ErrorKind::ReconfigureRequired`]
    /// (e.g. mid-stream resolution or 8-bit/10-bit switch), this helper cleanly
    /// invokes [`Self::reconfigure`] and retries once, setting
    /// `ZeroCopyDecodedFrame::reconfigured = true`.
    ///
    /// Returns `Ok(None)` for parameter-set-only access units (SPS/PPS/VPS).
    /// Unsupported streams return `Err(err)` with `err.should_fallback_to_software()`
    /// and a typed `err.fallback_reason()`.
    pub fn decode_access_unit_zero_copy(
        &mut self,
        access_unit: &[u8],
        pts: i64,
    ) -> Result<Option<ZeroCopyDecodedFrame>> {
        let mut reconfigured = false;
        let maybe_frame = match self.decode_access_unit(access_unit, pts) {
            Ok(frame) => frame,
            Err(err) if err.requires_reconfigure() => {
                self.reconfigure()?;
                reconfigured = true;
                self.decode_access_unit(access_unit, pts)?
            }
            Err(err) => return Err(err),
        };
        let Some(frame) = maybe_frame else {
            return Ok(None);
        };
        let export = self.export_frame_zero_copy(&frame)?;
        Ok(Some(ZeroCopyDecodedFrame {
            frame,
            export,
            reconfigured,
        }))
    }
}

/// Live H.264 / HEVC 8-bit / HEVC 10-bit hardware decode session facade with
/// automatic reconfiguration recovery, consumer fence synchronization, and
/// typed software-fallback diagnostics.
pub struct HwDecodeSession {
    decoder: HwDecoder,
    reconfigure_count: u32,
    last_fallback_reason: Option<FallbackReason>,
    pending_consumer_fence: Option<u64>,
}

impl HwDecodeSession {
    /// Open a live hardware decode session for `codec` (defaults to `NV12`,
    /// automatically upgrading HEVC to `P010` when a 10-bit Main10 SPS arrives).
    pub fn open(codec: Codec, width: u32, height: u32, extra_data: Option<&[u8]>) -> Result<Self> {
        let decoder = HwDecoder::new(codec, width, height, extra_data)?;
        Ok(Self {
            decoder,
            reconfigure_count: 0,
            last_fallback_reason: None,
            pending_consumer_fence: None,
        })
    }

    /// Open a live hardware decode session targeting an explicit [`OutputFormat`]
    /// (`OutputFormat::Nv12` for H.264/HEVC 8-bit, `OutputFormat::P010` for HEVC 10-bit).
    pub fn open_with_format(
        codec: Codec,
        output_format: OutputFormat,
        width: u32,
        height: u32,
        extra_data: Option<&[u8]>,
    ) -> Result<Self> {
        let decoder = HwDecoder::new_with_format(codec, output_format, width, height, extra_data)?;
        Ok(Self {
            decoder,
            reconfigure_count: 0,
            last_fallback_reason: None,
            pending_consumer_fence: None,
        })
    }

    /// Decode one Annex B access unit directly to a zero-copy GPU export frame.
    ///
    /// Automatically queues a GPU-side wait for the last consumer release fence
    /// (if registered via [`Self::notify_consumer_released`]), handles dynamic
    /// `ReconfigureRequired` transparently, and records any [`FallbackReason`]
    /// for graceful software-decoder fallback.
    pub fn decode_access_unit_zero_copy(
        &mut self,
        access_unit: &[u8],
        pts: i64,
    ) -> Result<Option<ZeroCopyDecodedFrame>> {
        if let Some(fence_val) = self.pending_consumer_fence.take() {
            if fence_val > 0 {
                // Best-effort wait if shared fence is initialized; ignore if not yet created.
                let _ = self.decoder.wait_for_consumer_fence(fence_val);
            }
        }
        match self.decoder.decode_access_unit_zero_copy(access_unit, pts) {
            Ok(Some(decoded)) => {
                if decoded.reconfigured {
                    self.reconfigure_count = self.reconfigure_count.saturating_add(1);
                }
                Ok(Some(decoded))
            }
            Ok(None) => Ok(None),
            Err(err) => {
                self.record_fallback(&err);
                Err(err)
            }
        }
    }

    /// Record the consumer GPU fence value returned by `nova-d3d11-wgpu`
    /// (`HwVideoBridge::import_and_convert_rgba` or
    /// `ImportedVideoFrame::release_to_decoder`) so the next zero-copy export
    /// waits on the GPU before overwriting the shared surface.
    pub fn notify_consumer_released(&mut self, fence_value: u64) -> Result<()> {
        if fence_value == 0 {
            return Ok(());
        }
        self.pending_consumer_fence = Some(fence_value);
        self.decoder.wait_for_consumer_fence(fence_value)
    }

    pub fn decoder(&self) -> &HwDecoder {
        &self.decoder
    }

    pub fn decoder_mut(&mut self) -> &mut HwDecoder {
        &mut self.decoder
    }

    pub fn codec(&self) -> Codec {
        self.decoder.codec()
    }

    pub fn output_format(&self) -> OutputFormat {
        self.decoder.output_format()
    }

    pub fn reconfigure_count(&self) -> u32 {
        self.reconfigure_count
    }

    pub fn fallback_reason(&self) -> Option<FallbackReason> {
        self.last_fallback_reason
    }

    pub fn stats(&self) -> HwSessionStats {
        HwSessionStats {
            codec: self.decoder.codec(),
            output_format: self.decoder.output_format(),
            frames_decoded: self.decoder.frames_decoded(),
            reconfigure_count: self.reconfigure_count,
            last_fallback_reason: self.last_fallback_reason,
        }
    }

    fn record_fallback(&mut self, err: &Error) {
        if let Some(reason) = err.fallback_reason() {
            self.last_fallback_reason = Some(reason);
        } else if err.should_fallback_to_software() {
            self.last_fallback_reason = Some(FallbackReason::UnsupportedBitstreamFeature);
        }
    }
}

/// Classify a decode [`Error`] into a structured fallback recommendation.
pub fn classify_fallback(err: &Error) -> Option<FallbackReason> {
    if let Some(reason) = err.fallback_reason() {
        Some(reason)
    } else if err.should_fallback_to_software() {
        Some(FallbackReason::UnsupportedBitstreamFeature)
    } else {
        None
    }
}

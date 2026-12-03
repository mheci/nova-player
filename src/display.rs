//! Display refresh detection and presentation timing.
//!
//! Native video is paced from PTS deadlines. This module supplies the current
//! panel refresh so a frame is queued just before the compositor can show it,
//! late frames are dropped within a refresh, and sources faster than the panel
//! are reduced to its rate. Presenting at the content cadence (instead of
//! redrawing every vsync) is what lets a VRR panel follow the source; the
//! refresh rate is the upper bound, not a metronome.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::platform::NativeWindow;

pub const FALLBACK_REFRESH_HZ: f64 = 60.0;
const MIN_REFRESH_HZ: f64 = 10.0;
const MAX_REFRESH_HZ: f64 = 1_000.0;
/// Very slow panels still need the upload/compositor margin, but holding a
/// frame longer than this makes pause and seeks feel unresponsive.
const MAX_LEAD: Duration = Duration::from_millis(20);
/// Keep the historical tolerance for late frames when no panel rate is known.
const UNKNOWN_LATE_LIMIT: Duration = Duration::from_millis(250);

/// How the native engine smooths motion on a panel faster than the source.
///
/// Optical-flow upscaling (SVP-style) is far slower than real time in FFmpeg's
/// CPU implementation, so this uses temporal blending: intermediate frames are
/// cross-faded at the panel rate. Scene cuts are detected by the filter, so a
/// cut is never cross-faded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SmoothMotion {
    #[serde(rename = "off")]
    Off,
    #[default]
    #[serde(rename = "60")]
    Fps60,
    #[serde(rename = "120")]
    Fps120,
    /// The panel's current refresh, with whatever headroom it has.
    #[serde(rename = "display")]
    Display,
}

/// Media frame rate the `minterpolate` filter should produce, if any.
/// `content_fps` is in media seconds and `speed` scales that to wall seconds,
/// so the returned media rate produces the wall-clock target when played.
pub fn smoothing_fps(
    mode: SmoothMotion,
    content_fps: f64,
    speed: f64,
    hz: Option<f64>,
) -> Option<f64> {
    let speed = if speed.is_finite() && speed > 0.0 {
        speed
    } else {
        1.0
    };
    let panel = hz
        .unwrap_or(FALLBACK_REFRESH_HZ)
        .clamp(MIN_REFRESH_HZ, MAX_REFRESH_HZ);
    let wall_target = match mode {
        SmoothMotion::Off => return None,
        SmoothMotion::Fps60 => 60.0_f64.min(panel),
        SmoothMotion::Fps120 => 120.0_f64.min(panel),
        SmoothMotion::Display => hz?,
    };
    let media_target = wall_target / speed;
    let source = content_fps.max(0.0);
    if !media_target.is_finite() || media_target <= source * 1.05 {
        return None;
    }
    Some(media_target)
}

/// Current refresh rate of the monitor the window is on.
///
/// Set `NOVA_DISPLAY_HZ` to override detection (VRR/QA runs, or platforms
/// where the compositor mode is not exposed).
pub fn refresh_hz(window: Option<NativeWindow>) -> Option<f64> {
    env_refresh_hz().or_else(|| platform_refresh_hz(window))
}

fn env_refresh_hz() -> Option<f64> {
    std::env::var("NOVA_DISPLAY_HZ")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .and_then(sanitize_hz)
}

pub fn sanitize_hz(hz: f64) -> Option<f64> {
    (hz.is_finite() && (MIN_REFRESH_HZ..=MAX_REFRESH_HZ).contains(&hz)).then_some(hz)
}

fn period(hz: Option<f64>) -> Duration {
    let hz = hz
        .unwrap_or(FALLBACK_REFRESH_HZ)
        .clamp(MIN_REFRESH_HZ, MAX_REFRESH_HZ);
    Duration::from_secs_f64(1.0 / hz)
}

/// Half a refresh leaves time for the BGRA upload and compositor copy so the
/// frame reaches the screen on the refresh nearest its PTS deadline.
pub fn present_lead(hz: Option<f64>) -> Duration {
    (period(hz) / 2).min(MAX_LEAD)
}

/// Drop a frame that can no longer make the next refresh: keeping it holds the
/// previous frame and then shows a stale one for a whole refresh.
pub fn late_limit(hz: Option<f64>, content_fps: f64, speed: f64) -> Duration {
    let Some(hz) = hz else {
        return UNKNOWN_LATE_LIMIT;
    };
    let frame = wall_frame_interval(content_fps, speed, hz);
    (frame * 3 / 2)
        .max(period(Some(hz)) * 3 / 2)
        .min(UNKNOWN_LATE_LIMIT)
}

fn wall_frame_interval(content_fps: f64, speed: f64, hz: f64) -> Duration {
    let effective = content_fps * speed;
    let fps = if effective.is_finite() && effective > 0.0 {
        effective.min(hz)
    } else {
        FALLBACK_REFRESH_HZ
    };
    Duration::from_secs_f64(1.0 / fps)
}

/// `fps` filter value when the source produces more frames per wall second
/// than the panel can show. `None` leaves the stream untouched.
pub fn fps_cap(content_fps: f64, speed: f64, hz: Option<f64>) -> Option<f64> {
    let hz = hz?;
    let speed = if speed.is_finite() && speed > 0.0 {
        speed
    } else {
        1.0
    };
    let effective = content_fps * speed;
    if !effective.is_finite() || effective <= hz * 1.02 {
        return None;
    }
    Some((hz / speed).clamp(1.0, MAX_REFRESH_HZ))
}

#[cfg(windows)]
fn platform_refresh_hz(window: Option<NativeWindow>) -> Option<f64> {
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::{
        EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW, ENUM_CURRENT_SETTINGS,
        MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    };

    // Safety: the API calls only read the monitor/window handles and write to
    // stack-allocated structs initialized with the sizes Windows expects.
    unsafe {
        let hwnd = window.unwrap_or_default();
        let flags = if window.is_some() {
            MONITOR_DEFAULTTONEAREST
        } else {
            MONITOR_DEFAULTTOPRIMARY
        };
        let monitor = MonitorFromWindow(hwnd, flags);
        let mut info = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return None;
        }
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !EnumDisplaySettingsW(
            PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
        .as_bool()
        {
            return None;
        }
        sanitize_hz(f64::from(mode.dmDisplayFrequency))
    }
}

#[cfg(not(windows))]
fn platform_refresh_hz(_window: Option<NativeWindow>) -> Option<f64> {
    // GPUI does not expose the compositor's current mode on Wayland/X11.
    // NOVA_DISPLAY_HZ covers VRR/QA runs; otherwise pacing falls back to 60 Hz.
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_inputs_are_sanitized() {
        assert_eq!(sanitize_hz(59.94), Some(59.94));
        assert_eq!(sanitize_hz(240.0), Some(240.0));
        assert_eq!(sanitize_hz(0.0), None);
        assert_eq!(sanitize_hz(f64::NAN), None);
        assert_eq!(sanitize_hz(10_000.0), None);
    }

    #[test]
    fn presentation_lead_is_half_a_refresh_and_bounded() {
        let lead = present_lead(Some(60.0)).as_secs_f64();
        assert!((lead - 1.0 / 120.0).abs() < 1e-6, "{lead}");
        let lead = present_lead(Some(240.0)).as_secs_f64();
        assert!((lead - 1.0 / 480.0).abs() < 1e-6, "{lead}");
        assert_eq!(present_lead(Some(24.0)), MAX_LEAD);
        let fallback = present_lead(None).as_secs_f64();
        assert!((fallback - 1.0 / 120.0).abs() < 1e-6, "{fallback}");
    }

    #[test]
    fn sources_faster_than_the_panel_are_reduced_to_its_rate() {
        assert_eq!(fps_cap(120.0, 1.0, Some(60.0)), Some(60.0));
        assert_eq!(fps_cap(24.0, 1.0, Some(60.0)), None);
        // 2x doubles the wall-clock frame rate: 60 fps source -> 30 fps output.
        let cap = fps_cap(60.0, 2.0, Some(60.0)).expect("2x cap");
        assert!((cap - 30.0).abs() < 1e-9);
        assert_eq!(fps_cap(59.94, 1.0, Some(59.94)), None);
        assert_eq!(fps_cap(120.0, 1.0, None), None);
    }

    #[test]
    fn smoothing_targets_respect_source_panel_and_speed() {
        use SmoothMotion::*;
        assert_eq!(smoothing_fps(Off, 24.0, 1.0, Some(60.0)), None);
        let fps = smoothing_fps(Fps60, 24.0, 1.0, Some(60.0)).expect("24 -> 60");
        assert!((fps - 60.0).abs() < 1e-9);
        assert_eq!(
            smoothing_fps(Fps60, 60.0, 1.0, Some(60.0)),
            None,
            "already at the target"
        );
        assert_eq!(
            smoothing_fps(Fps120, 24.0, 1.0, Some(60.0)),
            Some(60.0),
            "never above the panel"
        );
        assert_eq!(smoothing_fps(Display, 24.0, 1.0, None), None);
        let fps = smoothing_fps(Display, 24.0, 1.0, Some(144.0)).expect("display target");
        assert!((fps - 144.0).abs() < 1e-9);
        // At 2x, half the media rate gives the same wall-clock target.
        let fps = smoothing_fps(Fps60, 24.0, 2.0, Some(60.0)).expect("2x target");
        assert!((fps - 30.0).abs() < 1e-9);
        assert_eq!(smoothing_fps(Fps60, 30.0, 2.0, Some(60.0)), None);
        // Unknown panels still get the fixed targets.
        let fps = smoothing_fps(Fps60, 24.0, 1.0, None).expect("fallback panel");
        assert!((fps - 60.0).abs() < 1e-9);
    }

    #[test]
    fn late_frames_are_dropped_within_one_and_a_half_frames() {
        let limit = late_limit(Some(60.0), 24.0, 1.0);
        let ms = limit.as_secs_f64() * 1_000.0;
        assert!((62.0..=63.0).contains(&ms), "{ms}");
        assert_eq!(
            late_limit(Some(60.0), 240.0, 1.0),
            Duration::from_millis(25)
        );
        assert_eq!(late_limit(None, 24.0, 1.0), UNKNOWN_LATE_LIMIT);
    }
}

//! UI-free audio output device model.
//!
//! This module describes output devices and resolves a saved device id to a
//! choice without opening a device or starting playback. Enumeration is kept
//! behind [`DeviceSource`] so tests inject lists instead of touching hardware.

use std::collections::{HashMap, HashSet};

/// Bound for names kept for display and logs.
const MAX_NAME_CHARS: usize = 120;
/// Bound for the name-derived part of a stable device id.
const MAX_ID_CHARS: usize = 80;

/// Device class inferred from the device name. Lower rank is more preferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDeviceKind {
    Headphones,
    Speakers,
    Spdif,
    Hdmi,
    Unknown,
}

impl AudioDeviceKind {
    fn from_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.contains("headphone") || lower.contains("headset") || lower.contains("earphone") {
            Self::Headphones
        } else if lower.contains("spdif") || lower.contains("toslink") || lower.contains("optical")
        {
            Self::Spdif
        } else if lower.contains("hdmi") || lower.contains("display") || lower.contains("monitor") {
            Self::Hdmi
        } else if lower.contains("speaker") || lower.contains("output") {
            Self::Speakers
        } else {
            Self::Unknown
        }
    }

    /// Sort key used when no saved device and no system default are available.
    pub fn preference_rank(self) -> u8 {
        match self {
            Self::Headphones => 0,
            Self::Speakers => 1,
            Self::Spdif => 2,
            Self::Hdmi => 3,
            Self::Unknown => 4,
        }
    }
}

/// Strip control and bidi-override characters, collapse whitespace, and cap length.
pub fn sanitize_name(raw: &str) -> String {
    let mut kept = String::with_capacity(raw.len().min(MAX_NAME_CHARS));
    let mut chars = 0;
    for ch in raw.chars() {
        let bidi = matches!(ch as u32, 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069);
        if ch.is_control() || bidi {
            continue;
        }
        if chars == MAX_NAME_CHARS {
            break;
        }
        kept.push(ch);
        chars += 1;
    }
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A name-derived id prefix. cpal exposes no hardware id, so ids come from the
/// sanitized name plus a duplicate suffix (see [`discover`]).
fn base_id(name: &str) -> String {
    let id: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .flat_map(|c| c.to_lowercase())
        .take(MAX_ID_CHARS)
        .collect();
    if id.is_empty() {
        "device".to_owned()
    } else {
        id
    }
}

/// Validate a persisted device id. Nova ids are the lowercase name-derived
/// slugs from [`discover`] (plus a duplicate suffix); control characters,
/// whitespace, URLs and other secret-like values are rejected rather than stored.
pub fn sanitize_device_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ID_CHARS + 8 {
        return None;
    }
    let id: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .flat_map(|c| c.to_lowercase())
        .collect();
    (id.len() == trimmed.len()).then_some(id)
}

/// Unfiltered device facts, as supplied by a [`DeviceSource`] or a test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAudioDevice {
    pub name: String,
    pub is_default: bool,
    pub channels: Option<u16>,
    pub sample_rates: Vec<u32>,
}

/// A display-ready device with a stable id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub kind: AudioDeviceKind,
    pub channels: Option<u16>,
    pub sample_rates: Vec<u32>,
}

/// Source of raw device facts. Implemented by cpal and by plain vectors in tests.
pub trait DeviceSource {
    fn snapshot(&self) -> Vec<RawAudioDevice>;
}

impl DeviceSource for Vec<RawAudioDevice> {
    fn snapshot(&self) -> Vec<RawAudioDevice> {
        self.clone()
    }
}

/// Live cpal enumeration. Never opens a stream or starts playback.
pub struct CpalDeviceSource;

impl DeviceSource for CpalDeviceSource {
    fn snapshot(&self) -> Vec<RawAudioDevice> {
        use rodio::cpal::traits::{DeviceTrait, HostTrait};

        let host = rodio::cpal::default_host();
        let default = host.default_output_device();
        let Ok(devices) = host.output_devices() else {
            return Vec::new();
        };
        devices
            .map(|device| {
                let config = device.default_output_config().ok();
                RawAudioDevice {
                    name: device.to_string(),
                    is_default: default.as_ref().is_some_and(|d| d == &device),
                    channels: config.as_ref().map(|c| c.channels()),
                    sample_rates: config
                        .as_ref()
                        .map(|c| vec![c.sample_rate()])
                        .unwrap_or_default(),
                }
            })
            .collect()
    }
}

/// Sanitize names, infer kinds, assign stable ids, and disambiguate duplicates.
pub fn discover(source: &impl DeviceSource) -> Vec<AudioDeviceInfo> {
    let mut used_ids = HashSet::new();
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    source
        .snapshot()
        .into_iter()
        .map(|raw| {
            let name = sanitize_name(&raw.name);
            let seen = name_counts.entry(name.clone()).or_insert(0);
            *seen += 1;
            let display_name = if *seen == 1 {
                name.clone()
            } else {
                format!("{name} ({seen})")
            };
            let base = base_id(&name);
            let mut id = base.clone();
            let mut suffix = 2;
            while !used_ids.insert(id.clone()) {
                // shortcut: duplicate suffixes follow enumeration order; cpal has no hardware id to key them on.
                id = format!("{base}-{suffix}");
                suffix += 1;
            }
            AudioDeviceInfo {
                id,
                name: display_name,
                is_default: raw.is_default,
                kind: AudioDeviceKind::from_name(&name),
                channels: raw.channels,
                sample_rates: raw.sample_rates,
            }
        })
        .collect()
}

/// Saved id first, then the system default, then the most preferred device.
/// A saved id that no longer exists is ignored rather than treated as an error.
pub fn select_device<'a>(
    devices: &'a [AudioDeviceInfo],
    saved_id: Option<&str>,
) -> Option<&'a AudioDeviceInfo> {
    if let Some(id) = saved_id.filter(|id| !id.is_empty()) {
        if let Some(device) = devices.iter().find(|device| device.id == id) {
            return Some(device);
        }
    }
    if let Some(device) = devices.iter().find(|device| device.is_default) {
        return Some(device);
    }
    devices
        .iter()
        .min_by_key(|device| (device.kind.preference_rank(), device.id.as_str()))
}

/// Engine-facing output choice. `device_id: None` maps to the engine's current
/// `DeviceSinkBuilder::open_default_sink()`; `Some(id)` is the handoff point for
/// a device-specific sink. This never opens a device or starts playback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputDescriptor {
    pub device_id: Option<String>,
    pub name: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
}

pub const DEFAULT_OUTPUT_NAME: &str = "System default";

pub fn output_descriptor(devices: &[AudioDeviceInfo], saved_id: Option<&str>) -> OutputDescriptor {
    match select_device(devices, saved_id) {
        Some(device) => OutputDescriptor {
            device_id: Some(device.id.clone()),
            name: device.name.clone(),
            sample_rate: device.sample_rates.first().copied(),
            channels: device.channels,
        },
        None => OutputDescriptor {
            device_id: None,
            name: DEFAULT_OUTPUT_NAME.to_owned(),
            sample_rate: None,
            channels: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(name: &str, is_default: bool) -> RawAudioDevice {
        RawAudioDevice {
            name: name.into(),
            is_default,
            channels: None,
            sample_rates: Vec::new(),
        }
    }

    fn device(id: &str, name: &str, is_default: bool, kind: AudioDeviceKind) -> AudioDeviceInfo {
        AudioDeviceInfo {
            id: id.into(),
            name: name.into(),
            is_default,
            kind,
            channels: None,
            sample_rates: Vec::new(),
        }
    }

    #[test]
    fn saved_id_wins_over_default() {
        let devices = vec![
            device("speakers", "Speakers", false, AudioDeviceKind::Speakers),
            device(
                "headphones",
                "Headphones",
                true,
                AudioDeviceKind::Headphones,
            ),
        ];
        let selected = select_device(&devices, Some("speakers")).unwrap();
        assert_eq!(selected.id, "speakers");
        assert!(!selected.is_default);
    }

    #[test]
    fn missing_saved_id_falls_back_to_default_even_when_it_changes() {
        let devices = vec![
            device("a", "Speakers", false, AudioDeviceKind::Speakers),
            device("b", "Headphones", true, AudioDeviceKind::Headphones),
        ];
        assert_eq!(
            select_device(&devices, Some("gone")).unwrap().id,
            "b",
            "a stale preference must fall back to the default"
        );

        let changed = vec![
            device("a", "Speakers", true, AudioDeviceKind::Speakers),
            device("b", "Headphones", false, AudioDeviceKind::Headphones),
        ];
        assert_eq!(select_device(&changed, Some("gone")).unwrap().id, "a");
    }

    #[test]
    fn disappearing_device_falls_back_in_the_descriptor() {
        let before = vec![device(
            "usb",
            "USB Headset",
            true,
            AudioDeviceKind::Headphones,
        )];
        assert_eq!(
            output_descriptor(&before, Some("usb")).device_id.as_deref(),
            Some("usb")
        );

        let after = vec![device(
            "speakers",
            "Speakers",
            true,
            AudioDeviceKind::Speakers,
        )];
        let choice = output_descriptor(&after, Some("usb"));
        assert_eq!(choice.device_id.as_deref(), Some("speakers"));
        assert_eq!(choice.name, "Speakers");
    }

    #[test]
    fn no_default_uses_preference_ordering() {
        let mixed = vec![
            device("unknown", "Weird Thing", false, AudioDeviceKind::Unknown),
            device("hdmi", "HDMI Output", false, AudioDeviceKind::Hdmi),
            device("speakers", "Speakers", false, AudioDeviceKind::Speakers),
            device(
                "headphones",
                "Headphones",
                false,
                AudioDeviceKind::Headphones,
            ),
        ];
        assert_eq!(select_device(&mixed, None).unwrap().id, "headphones");

        let no_headphones = vec![
            device("spdif", "SPDIF", false, AudioDeviceKind::Spdif),
            device("speakers", "Speakers", false, AudioDeviceKind::Speakers),
            device("hdmi", "HDMI Output", false, AudioDeviceKind::Hdmi),
        ];
        assert_eq!(select_device(&no_headphones, None).unwrap().id, "speakers");
    }

    #[test]
    fn duplicate_names_get_distinct_ids_and_display_names() {
        let devices = discover(&vec![raw("Speakers", false), raw("Speakers", false)]);
        assert_eq!(devices[0].id, "speakers");
        assert_eq!(devices[0].name, "Speakers");
        assert_eq!(devices[1].id, "speakers-2");
        assert_eq!(devices[1].name, "Speakers (2)");
        assert_eq!(
            select_device(&devices, Some("speakers-2")).unwrap().name,
            "Speakers (2)"
        );
    }

    #[test]
    fn empty_list_has_no_selection_and_uses_system_default() {
        let devices: Vec<AudioDeviceInfo> = Vec::new();
        assert!(select_device(&devices, Some("usb")).is_none());
        assert_eq!(
            output_descriptor(&devices, Some("usb")),
            OutputDescriptor {
                device_id: None,
                name: DEFAULT_OUTPUT_NAME.into(),
                sample_rate: None,
                channels: None,
            }
        );
    }

    #[test]
    fn sanitize_name_is_bounded_and_drops_control_characters() {
        let raw_name = format!(
            "\u{202e}Sp\u{7}eakers\u{7f}\u{85}\u{2066} {}",
            "x".repeat(200)
        );
        let clean = sanitize_name(&raw_name);
        assert!(clean.chars().count() <= MAX_NAME_CHARS);
        assert!(clean.starts_with("Speakers"));
        assert!(!clean.chars().any(char::is_control));
        assert!(!clean.contains('\u{202e}'));
        assert!(!clean.contains('\u{2066}'));
    }

    #[test]
    fn sanitize_device_id_trims_and_rejects_unsafe_values() {
        assert_eq!(
            sanitize_device_id("  USB-Headset  ").as_deref(),
            Some("usb-headset")
        );
        assert_eq!(
            sanitize_device_id("speakers-2").as_deref(),
            Some("speakers-2")
        );
        let too_long = "x".repeat(MAX_ID_CHARS + 9);
        for bad in [
            "",
            "   ",
            "a b",
            "a/b",
            "a\nb",
            "https://alice:secret@example.test/?token=secret",
            too_long.as_str(),
        ] {
            assert_eq!(sanitize_device_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn kind_is_inferred_from_the_name() {
        assert_eq!(
            AudioDeviceKind::from_name("Headphones (Realtek)"),
            AudioDeviceKind::Headphones
        );
        assert_eq!(
            AudioDeviceKind::from_name("Digital Optical Output"),
            AudioDeviceKind::Spdif
        );
        assert_eq!(
            AudioDeviceKind::from_name("HDMI Output"),
            AudioDeviceKind::Hdmi
        );
        assert_eq!(
            AudioDeviceKind::from_name("Speakers (2- High Definition Audio)"),
            AudioDeviceKind::Speakers
        );
        assert_eq!(
            AudioDeviceKind::from_name("??? 123"),
            AudioDeviceKind::Unknown
        );
    }

    #[test]
    #[ignore = "requires a live audio output device"]
    fn live_cpal_enumeration_produces_unique_ids() {
        let devices = discover(&CpalDeviceSource);
        let ids: HashSet<_> = devices.iter().map(|device| &device.id).collect();
        assert_eq!(ids.len(), devices.len());
    }
}

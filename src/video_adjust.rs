//! UI-free video adjustment model: rotation, flip, crop, aspect, zoom/pan,
//! deinterlace and hardware decoding.
//!
//! `VideoAdjustments::to_options` produces a stable, duplicate-free list of
//! native property/value pairs. The caller decides how to deliver them (IPC
//! `set_property` or launch options); this module never spawns a process or
//! touches GPUI or the settings schema.
//!
//! Crop and flips are emitted as one `vf` chain (`crop=`, `hflip`, `vflip`)
//! because those are filter operations. Rotation/zoom/pan/aspect are VO
//! properties and stay independent of that chain.

use std::fmt;

/// native's `video-zoom` range is -5..5.
pub const ZOOM_MIN: f32 = -5.0;
pub const ZOOM_MAX: f32 = 5.0;
/// `video-pan-x`/`video-pan-y` are fractions of the video rectangle.
pub const PAN_MIN: f32 = -1.0;
pub const PAN_MAX: f32 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotation {
    pub fn degrees(self) -> u16 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }

    pub fn rotate_cw(self) -> Self {
        match self {
            Self::Deg0 => Self::Deg90,
            Self::Deg90 => Self::Deg180,
            Self::Deg180 => Self::Deg270,
            Self::Deg270 => Self::Deg0,
        }
    }

    pub fn rotate_ccw(self) -> Self {
        match self {
            Self::Deg0 => Self::Deg270,
            Self::Deg90 => Self::Deg0,
            Self::Deg180 => Self::Deg90,
            Self::Deg270 => Self::Deg180,
        }
    }
}

/// Centered crops derived from the source dimensions. All values are even:
/// 4:2:0 chroma subsampling cannot cut at odd coordinates/sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CropPreset {
    #[default]
    None,
    Half,
    Center16x9,
    Center4x3,
    Center21x9,
}

impl CropPreset {
    pub fn resolve(self, width: u32, height: u32) -> Option<Crop> {
        let (w, h) = match self {
            Self::None => return None,
            Self::Half => (even_floor(width / 2).max(2), even_floor(height / 2).max(2)),
            Self::Center16x9 => centered_crop(width, height, 16, 9),
            Self::Center4x3 => centered_crop(width, height, 4, 3),
            Self::Center21x9 => centered_crop(width, height, 21, 9),
        };
        Some(Crop {
            x: even_floor((width - w) / 2),
            y: even_floor((height - h) / 2),
            w,
            h,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Even coordinates and sizes keep the crop valid for subsampled formats;
/// bounds are checked against the source width/height.
pub fn validate_crop(crop: Crop, width: u32, height: u32) -> Result<(), String> {
    if crop.w == 0 || crop.h == 0 {
        return Err("crop size must be positive".into());
    }
    if !crop.x.is_multiple_of(2)
        || !crop.y.is_multiple_of(2)
        || !crop.w.is_multiple_of(2)
        || !crop.h.is_multiple_of(2)
    {
        return Err("crop x, y, width and height must be even".into());
    }
    let Some(right) = crop.x.checked_add(crop.w) else {
        return Err("crop exceeds video width".into());
    };
    let Some(bottom) = crop.y.checked_add(crop.h) else {
        return Err("crop exceeds video height".into());
    };
    if right > width || bottom > height {
        return Err("crop exceeds video dimensions".into());
    }
    Ok(())
}

fn even_floor(v: u32) -> u32 {
    v & !1
}

fn centered_crop(width: u32, height: u32, ratio_w: u32, ratio_h: u32) -> (u32, u32) {
    let ratio = ratio_w as f64 / ratio_h as f64;
    let mut w = even_floor(width);
    let mut h = even_floor((w as f64 / ratio) as u32);
    let max_h = even_floor(height);
    if h > max_h {
        h = max_h;
        w = even_floor((h as f64 * ratio) as u32);
    }
    (w.max(2), h.max(2))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Aspect {
    #[default]
    Auto,
    Wide,
    Standard,
    Cinematic,
    Custom(u32, u32),
}

impl Aspect {
    /// `auto`/`no` mean "follow the source"; custom ratios are `W:H`.
    pub fn parse(input: &str) -> Result<Self, String> {
        let s = input.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("no") {
            return Ok(Self::Auto);
        }
        match s {
            "16:9" => return Ok(Self::Wide),
            "4:3" => return Ok(Self::Standard),
            "21:9" => return Ok(Self::Cinematic),
            _ => {}
        }
        let (w, h) = s
            .split_once(':')
            .ok_or_else(|| format!("invalid aspect ratio: {input:?}"))?;
        let w: u32 = w
            .parse()
            .map_err(|_| format!("invalid aspect ratio: {input:?}"))?;
        let h: u32 = h
            .parse()
            .map_err(|_| format!("invalid aspect ratio: {input:?}"))?;
        if w == 0 || h == 0 {
            return Err(format!(
                "aspect ratio dimensions must be positive: {input:?}"
            ));
        }
        Ok(Self::Custom(w, h))
    }

    /// The value native expects for `video-aspect-override`.
    pub fn as_str(self) -> String {
        match self {
            Self::Auto => "no".into(),
            Self::Wide => "16:9".into(),
            Self::Standard => "4:3".into(),
            Self::Cinematic => "21:9".into(),
            Self::Custom(w, h) => format!("{w}:{h}"),
        }
    }
}

impl fmt::Display for Aspect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Wide => f.write_str("16:9"),
            Self::Standard => f.write_str("4:3"),
            Self::Cinematic => f.write_str("21:9"),
            Self::Custom(w, h) => write!(f, "{w}:{h}"),
        }
    }
}

impl std::str::FromStr for Aspect {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoAdjustments {
    /// Source dimensions; required for crop presets and crop bounds.
    pub width: u32,
    pub height: u32,
    pub rotation: Rotation,
    pub flip_h: bool,
    pub flip_v: bool,
    pub crop: Option<Crop>,
    pub aspect: Aspect,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub deinterlace: bool,
    pub hwdec: bool,
}

impl VideoAdjustments {
    pub fn new(width: u32, height: u32) -> Self {
        assert!(width >= 2 && height >= 2, "video dimensions must be >= 2");
        Self {
            width,
            height,
            rotation: Rotation::default(),
            flip_h: false,
            flip_v: false,
            crop: None,
            aspect: Aspect::default(),
            zoom: 0.0,
            pan_x: 0.0,
            pan_y: 0.0,
            deinterlace: false,
            hwdec: true,
        }
    }

    /// Stable ordering, one entry per option. `vf` is omitted when there is
    /// no crop/flip so a caller can merge these into user options safely.
    pub fn to_options(&self) -> Vec<(String, String)> {
        let mut out = vec![
            ("video-rotate".into(), self.rotation.degrees().to_string()),
            (
                "video-zoom".into(),
                fmt_float(normalize(self.zoom, ZOOM_MIN, ZOOM_MAX)),
            ),
            (
                "video-pan-x".into(),
                fmt_float(normalize(self.pan_x, PAN_MIN, PAN_MAX)),
            ),
            (
                "video-pan-y".into(),
                fmt_float(normalize(self.pan_y, PAN_MIN, PAN_MAX)),
            ),
            ("video-aspect-override".into(), self.aspect.clone().as_str()),
            ("deinterlace".into(), yes_no(self.deinterlace)),
            (
                "hwdec".into(),
                if self.hwdec { "auto-safe" } else { "no" }.into(),
            ),
        ];
        let filters = self.vf_chain();
        if !filters.is_empty() {
            out.push(("vf".into(), filters));
        }
        out
    }

    fn vf_chain(&self) -> String {
        let mut filters = Vec::new();
        if let Some(c) = self
            .crop
            .filter(|c| validate_crop(*c, self.width, self.height).is_ok())
        {
            filters.push(format!("crop={}:{}:{}:{}", c.w, c.h, c.x, c.y));
        }
        if self.flip_h {
            filters.push("hflip".into());
        }
        if self.flip_v {
            filters.push("vflip".into());
        }
        filters.join(",")
    }

    /// Pure transition: never mutates `self`; invalid commands return `Err`.
    pub fn apply(&self, command: AdjustCommand) -> Result<Self, String> {
        let mut next = self.clone();
        match command {
            AdjustCommand::SetVideoSize { width, height } => {
                if width < 2 || height < 2 {
                    return Err("video dimensions must be >= 2".into());
                }
                next.width = width;
                next.height = height;
                if next
                    .crop
                    .is_some_and(|c| validate_crop(c, width, height).is_err())
                {
                    next.crop = None;
                }
            }
            AdjustCommand::SetRotation(r) => next.rotation = r,
            AdjustCommand::RotateCW => next.rotation = self.rotation.rotate_cw(),
            AdjustCommand::RotateCCW => next.rotation = self.rotation.rotate_ccw(),
            AdjustCommand::SetFlipH(on) => next.flip_h = on,
            AdjustCommand::SetFlipV(on) => next.flip_v = on,
            AdjustCommand::ToggleFlipH => next.flip_h = !self.flip_h,
            AdjustCommand::ToggleFlipV => next.flip_v = !self.flip_v,
            AdjustCommand::SetCropPreset(preset) => {
                next.crop = preset.resolve(self.width, self.height)
            }
            AdjustCommand::SetCrop(crop) => {
                validate_crop(crop, self.width, self.height)?;
                next.crop = Some(crop);
            }
            AdjustCommand::ClearCrop => next.crop = None,
            AdjustCommand::SetAspect(aspect) => next.aspect = aspect,
            AdjustCommand::SetAspectText(text) => next.aspect = Aspect::parse(&text)?,
            AdjustCommand::SetZoom(zoom) => next.zoom = finite(zoom, ZOOM_MIN, ZOOM_MAX, "zoom")?,
            AdjustCommand::ZoomBy(delta) => {
                next.zoom = finite(self.zoom + delta, ZOOM_MIN, ZOOM_MAX, "zoom")?;
            }
            AdjustCommand::SetPan(x, y) => {
                next.pan_x = finite(x, PAN_MIN, PAN_MAX, "pan x")?;
                next.pan_y = finite(y, PAN_MIN, PAN_MAX, "pan y")?;
            }
            AdjustCommand::PanBy(dx, dy) => {
                next.pan_x = finite(self.pan_x + dx, PAN_MIN, PAN_MAX, "pan x")?;
                next.pan_y = finite(self.pan_y + dy, PAN_MIN, PAN_MAX, "pan y")?;
            }
            AdjustCommand::SetDeinterlace(on) => next.deinterlace = on,
            AdjustCommand::ToggleDeinterlace => next.deinterlace = !self.deinterlace,
            AdjustCommand::SetHwdec(on) => next.hwdec = on,
            AdjustCommand::ToggleHwdec => next.hwdec = !self.hwdec,
            AdjustCommand::Reset => return Ok(Self::new(self.width, self.height)),
        }
        Ok(next)
    }
}

fn yes_no(on: bool) -> String {
    if on { "yes" } else { "no" }.into()
}

fn finite(value: f32, min: f32, max: f32, label: &str) -> Result<f32, String> {
    if !value.is_finite() {
        return Err(format!("{label} must be finite"));
    }
    Ok(value.clamp(min, max))
}

fn normalize(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        0.0
    }
}

fn fmt_float(value: f32) -> String {
    format!("{value:.3}")
}

#[derive(Debug, Clone, PartialEq)]
pub enum AdjustCommand {
    SetVideoSize { width: u32, height: u32 },
    SetRotation(Rotation),
    RotateCW,
    RotateCCW,
    SetFlipH(bool),
    SetFlipV(bool),
    ToggleFlipH,
    ToggleFlipV,
    SetCropPreset(CropPreset),
    SetCrop(Crop),
    ClearCrop,
    SetAspect(Aspect),
    SetAspectText(String),
    SetZoom(f32),
    ZoomBy(f32),
    SetPan(f32, f32),
    PanBy(f32, f32),
    SetDeinterlace(bool),
    ToggleDeinterlace,
    SetHwdec(bool),
    ToggleHwdec,
    Reset,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_neutral_and_vf_is_absent() {
        let a = VideoAdjustments::new(1920, 1080);
        assert_eq!(
            opts(&a),
            vec![
                ("video-rotate".into(), "0".into()),
                ("video-zoom".into(), "0.000".into()),
                ("video-pan-x".into(), "0.000".into()),
                ("video-pan-y".into(), "0.000".into()),
                ("video-aspect-override".into(), "no".into()),
                ("deinterlace".into(), "no".into()),
                ("hwdec".into(), "auto-safe".into()),
            ]
        );
    }

    #[test]
    fn rotation_maps_all_four_degrees() {
        for (rotation, degrees) in [
            (Rotation::Deg0, "0"),
            (Rotation::Deg90, "90"),
            (Rotation::Deg180, "180"),
            (Rotation::Deg270, "270"),
        ] {
            let a = VideoAdjustments::new(1920, 1080)
                .apply(AdjustCommand::SetRotation(rotation))
                .unwrap();
            assert_eq!(option(&a, "video-rotate"), degrees);
        }
    }

    #[test]
    fn rotation_cycles_both_directions() {
        let mut a = VideoAdjustments::new(1920, 1080);
        for degrees in ["90", "180", "270", "0"] {
            a = a.apply(AdjustCommand::RotateCW).unwrap();
            assert_eq!(option(&a, "video-rotate"), degrees);
        }
        for degrees in ["270", "180", "90", "0"] {
            a = a.apply(AdjustCommand::RotateCCW).unwrap();
            assert_eq!(option(&a, "video-rotate"), degrees);
        }
    }

    #[test]
    fn flips_map_to_vf_chain() {
        let base = VideoAdjustments::new(1920, 1080);
        let h = base.apply(AdjustCommand::SetFlipH(true)).unwrap();
        assert_eq!(option(&h, "vf"), "hflip");
        let v = base.apply(AdjustCommand::SetFlipV(true)).unwrap();
        assert_eq!(option(&v, "vf"), "vflip");
        let both = h.apply(AdjustCommand::ToggleFlipV).unwrap();
        assert_eq!(option(&both, "vf"), "hflip,vflip");
        let off = both.apply(AdjustCommand::ToggleFlipH).unwrap();
        assert_eq!(option(&off, "vf"), "vflip");
    }

    #[test]
    fn crop_presets_are_even_centered_and_bounded() {
        for preset in [
            CropPreset::Half,
            CropPreset::Center16x9,
            CropPreset::Center4x3,
            CropPreset::Center21x9,
        ] {
            let a = VideoAdjustments::new(1920, 1080)
                .apply(AdjustCommand::SetCropPreset(preset))
                .unwrap();
            let c = a.crop.unwrap();
            validate_crop(c, a.width, a.height).unwrap();
            assert_eq!(c.x, even_floor((1920 - c.w) / 2));
            assert_eq!(c.y, even_floor((1080 - c.h) / 2));
            assert_eq!(
                option(&a, "vf"),
                format!("crop={}:{}:{}:{}", c.w, c.h, c.x, c.y)
            );
        }
        let none = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::SetCropPreset(CropPreset::None))
            .unwrap();
        assert_eq!(none.crop, None);
        assert!(!opts(&none).iter().any(|(k, _)| k == "vf"));
    }

    #[test]
    fn custom_crop_maps_and_clear_removes_vf() {
        let crop = Crop {
            x: 100,
            y: 50,
            w: 1280,
            h: 720,
        };
        let a = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::SetCrop(crop))
            .unwrap();
        assert_eq!(option(&a, "vf"), "crop=1280:720:100:50");
        let cleared = a.apply(AdjustCommand::ClearCrop).unwrap();
        assert!(!opts(&cleared).iter().any(|(k, _)| k == "vf"));
    }

    #[test]
    fn invalid_crops_are_rejected() {
        let base = VideoAdjustments::new(1920, 1080);
        let invalid = [
            Crop {
                x: 1,
                y: 0,
                w: 100,
                h: 100,
            },
            Crop {
                x: 0,
                y: 1,
                w: 100,
                h: 100,
            },
            Crop {
                x: 0,
                y: 0,
                w: 101,
                h: 100,
            },
            Crop {
                x: 0,
                y: 0,
                w: 100,
                h: 101,
            },
            Crop {
                x: 0,
                y: 0,
                w: 0,
                h: 100,
            },
            Crop {
                x: 0,
                y: 0,
                w: 1922,
                h: 100,
            },
            Crop {
                x: 1900,
                y: 1000,
                w: 100,
                h: 100,
            },
            Crop {
                x: u32::MAX,
                y: 0,
                w: 2,
                h: 2,
            },
        ];
        for crop in invalid {
            assert!(
                base.apply(AdjustCommand::SetCrop(crop)).is_err(),
                "{crop:?}"
            );
            assert!(validate_crop(crop, 1920, 1080).is_err(), "{crop:?}");
        }
        assert!(base
            .apply(AdjustCommand::SetVideoSize {
                width: 1,
                height: 1080
            })
            .is_err());
    }

    #[test]
    fn aspect_maps_and_parses() {
        for (text, native) in [
            ("auto", "no"),
            ("no", "no"),
            ("16:9", "16:9"),
            ("4:3", "4:3"),
            ("21:9", "21:9"),
            ("256:135", "256:135"),
        ] {
            let aspect: Aspect = text.parse().unwrap();
            let a = VideoAdjustments::new(1920, 1080)
                .apply(AdjustCommand::SetAspect(aspect.clone()))
                .unwrap();
            assert_eq!(option(&a, "video-aspect-override"), native);
            assert_eq!(aspect.to_string(), if text == "no" { "auto" } else { text });
        }
        let a = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::SetAspectText(" 2:1 ".into()))
            .unwrap();
        assert_eq!(option(&a, "video-aspect-override"), "2:1");
    }

    #[test]
    fn invalid_aspects_are_rejected() {
        assert_eq!(Aspect::parse("").unwrap(), Aspect::Auto);
        for text in ["x:y", "16", "16:0", "0:9", "16:9:1", "1.78", "-1:2"] {
            assert!(Aspect::parse(text).is_err(), "{text:?}");
            assert!(
                VideoAdjustments::new(1920, 1080)
                    .apply(AdjustCommand::SetAspectText(text.into()))
                    .is_err(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn zoom_and_pan_map_and_clamp() {
        let a = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::SetZoom(1.25))
            .unwrap()
            .apply(AdjustCommand::ZoomBy(0.5))
            .unwrap()
            .apply(AdjustCommand::SetPan(-0.25, 0.5))
            .unwrap()
            .apply(AdjustCommand::PanBy(-0.5, 0.5))
            .unwrap();
        assert_eq!(option(&a, "video-zoom"), "1.750");
        assert_eq!(option(&a, "video-pan-x"), "-0.750");
        assert_eq!(option(&a, "video-pan-y"), "1.000");

        let clamped = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::SetZoom(100.0))
            .unwrap()
            .apply(AdjustCommand::SetZoom(-100.0))
            .unwrap();
        assert_eq!(clamped.zoom, ZOOM_MIN);
        assert_eq!(option(&clamped, "video-zoom"), "-5.000");
        let base = VideoAdjustments::new(1920, 1080);
        assert!(base.apply(AdjustCommand::SetZoom(f32::NAN)).is_err());
        assert!(base.apply(AdjustCommand::ZoomBy(f32::INFINITY)).is_err());
        assert!(base.apply(AdjustCommand::SetPan(0.0, f32::NAN)).is_err());

        let mut raw = base.clone();
        raw.zoom = f32::NAN;
        raw.pan_x = 99.0;
        let raw_opts = opts(&raw);
        assert_eq!(option_from(&raw_opts, "video-zoom"), "0.000");
        assert_eq!(option_from(&raw_opts, "video-pan-x"), "1.000");
    }

    #[test]
    fn deinterlace_and_hwdec_map_and_toggle() {
        let a = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::ToggleDeinterlace)
            .unwrap()
            .apply(AdjustCommand::ToggleHwdec)
            .unwrap();
        assert_eq!(option(&a, "deinterlace"), "yes");
        assert_eq!(option(&a, "hwdec"), "no");
        let off = a
            .apply(AdjustCommand::SetDeinterlace(false))
            .unwrap()
            .apply(AdjustCommand::SetHwdec(true))
            .unwrap();
        assert_eq!(option(&off, "deinterlace"), "no");
        assert_eq!(option(&off, "hwdec"), "auto-safe");
    }

    #[test]
    fn reset_restores_defaults_but_keeps_video_size() {
        let a = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::SetRotation(Rotation::Deg270))
            .unwrap()
            .apply(AdjustCommand::SetCropPreset(CropPreset::Half))
            .unwrap()
            .apply(AdjustCommand::SetFlipH(true))
            .unwrap()
            .apply(AdjustCommand::SetZoom(2.0))
            .unwrap()
            .apply(AdjustCommand::SetAspectText("21:9".into()))
            .unwrap();
        let reset = a.apply(AdjustCommand::Reset).unwrap();
        assert_eq!(reset, VideoAdjustments::new(1920, 1080));
        assert_eq!(a.rotation, Rotation::Deg270, "apply must be pure");
    }

    #[test]
    fn video_size_change_drops_crop_that_no_longer_fits() {
        let a = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::SetCropPreset(CropPreset::Half))
            .unwrap();
        let smaller = a
            .apply(AdjustCommand::SetVideoSize {
                width: 640,
                height: 480,
            })
            .unwrap();
        assert_eq!(smaller.crop, None);
        let fits = a
            .apply(AdjustCommand::SetVideoSize {
                width: 2560,
                height: 1440,
            })
            .unwrap();
        assert!(fits.crop.is_some());
    }

    #[test]
    fn every_option_appears_once() {
        let a = VideoAdjustments::new(1920, 1080)
            .apply(AdjustCommand::SetRotation(Rotation::Deg90))
            .unwrap()
            .apply(AdjustCommand::SetFlipV(true))
            .unwrap()
            .apply(AdjustCommand::SetCropPreset(CropPreset::Center16x9))
            .unwrap()
            .apply(AdjustCommand::SetAspectText("235:100".into()))
            .unwrap();
        let opts = opts(&a);
        let mut keys: Vec<_> = opts.iter().map(|(k, _)| k.clone()).collect();
        keys.sort();
        let unique: std::collections::BTreeSet<_> = keys.iter().cloned().collect();
        assert_eq!(keys.len(), unique.len(), "{opts:?}");
        assert_eq!(opts.len(), 8, "{opts:?}");
        assert!(opts
            .iter()
            .any(|(k, v)| k == "vf" && v.contains("crop=") && v.contains("vflip")));
    }

    fn opts(a: &VideoAdjustments) -> Vec<(String, String)> {
        a.to_options()
    }

    fn option(a: &VideoAdjustments, key: &str) -> String {
        option_from(&opts(a), key)
    }

    fn option_from(opts: &[(String, String)], key: &str) -> String {
        opts.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| panic!("missing option {key}"))
    }
}

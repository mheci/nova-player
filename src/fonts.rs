//! Bundled Geist typeface (SIL Open Font License 1.1).
//!
//! The files live under `assets/fonts` so both hosts register the same family
//! before the first window is created. Icons keep the platform icon font.

use std::borrow::Cow;

pub const FAMILY: &str = "Geist";

/// Regular, medium, semibold and bold faces, enough for every weight the UI
/// asks for without shipping the whole family.
pub fn geist() -> Vec<Cow<'static, [u8]>> {
    [
        include_bytes!("../assets/fonts/Geist-Regular.ttf").as_slice(),
        include_bytes!("../assets/fonts/Geist-Medium.ttf").as_slice(),
        include_bytes!("../assets/fonts/Geist-SemiBold.ttf").as_slice(),
        include_bytes!("../assets/fonts/Geist-Bold.ttf").as_slice(),
    ]
    .into_iter()
    .map(Cow::Borrowed)
    .collect()
}

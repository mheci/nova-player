//! Video surface for the picture-in-picture window.
//!
//! The host owns decoding and feeds the latest frame here. This view never
//! touches playback, the filesystem or window handles.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{div, img, rgb, Context, ImageSource, ObjectFit, Render, RenderImage, Window};

/// Latest decoded frame, rendered into its own top-level window so the main
/// player can stay hidden or minimized.
pub struct PipVideo {
    image: Option<Arc<RenderImage>>,
}

impl PipVideo {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self { image: None }
    }

    pub fn set_frame(&mut self, image: Option<Arc<RenderImage>>, cx: &mut Context<Self>) {
        self.image = image;
        cx.notify();
    }
}

impl Render for PipVideo {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(0x000000));
        if let Some(image) = self.image.as_ref() {
            root = root.child(
                img(ImageSource::Render(image.clone()))
                    .object_fit(ObjectFit::Contain)
                    .size_full(),
            );
        }
        root
    }
}

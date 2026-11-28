//! Nova Player — a native Windows 11 video player; a Rust rewrite of the mpv player core.
//! Windows-only.

#![cfg(windows)]

#[cfg(not(windows))]
compile_error!("nova-player is Windows-only");

use nova_player::app::NovaPlayer;
use nova_player::settings::Settings;

fn main() -> eframe::Result {
    nova_player::runtime::prepend_bundled_tools_to_path();
    nova_player::diag::init();
    let transparent =
        std::env::var_os("NOVA_OPAQUE").is_none() && Settings::load().window_transparent;
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Nova Player")
            .with_app_id("nova-player")
            .with_decorations(false) // custom Win11-style titlebar
            .with_transparent(transparent)
            .with_min_inner_size([640.0, 400.0])
            .with_inner_size([1280.0, 760.0])
            .with_drag_and_drop(true)
            .with_icon(std::sync::Arc::new(egui::IconData {
                rgba: include_bytes!("../assets/nova.rgba").to_vec(),
                width: 256,
                height: 256,
            })),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    eframe::run_native(
        "nova-player",
        native_options,
        Box::new(|cc| {
            nova_player::theme::apply(&cc.egui_ctx);
            let mut app = NovaPlayer::new(cc);
            // Open files passed on the command line.
            let args: Vec<String> = std::env::args().skip(1).collect();
            let (urls, paths): (Vec<String>, Vec<String>) = args
                .into_iter()
                .partition(|arg| nova_player::ytdlp::is_supported_url(arg));
            app.open_paths(paths.into_iter().map(std::path::PathBuf::from).collect());
            if let Some(url) = urls.first() {
                app.open_url_arg(url);
            }
            Ok(Box::new(app))
        }),
    )
}

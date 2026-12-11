//! The player path must stay GPU-only: no CPU color conversion, scaling or
//! readback. The shader readback tests live in `gpu_readback.rs`.

#[test]
fn player_sources_have_no_cpu_conversion_or_readback() {
    let sources = [
        ("lib.rs", include_str!("../src/lib.rs")),
        ("cli.rs", include_str!("../src/cli.rs")),
        ("controls.rs", include_str!("../src/controls.rs")),
        ("hud.rs", include_str!("../src/hud.rs")),
        ("gpu.rs", include_str!("../src/gpu.rs")),
        ("engine.rs", include_str!("../src/engine.rs")),
        ("pacing.rs", include_str!("../src/pacing.rs")),
        ("gpu_player.rs", include_str!("../src/bin/gpu_player.rs")),
    ];
    let forbidden = [
        "yuv420p_to_bgra",
        "convert_yuv420p",
        "to_bgra(",
        "nova_app_engine",
        "copy_texture_to_buffer",
        "map_async",
    ];
    for (name, source) in sources {
        for token in forbidden {
            assert!(
                !source.contains(token),
                "{name} must not contain {token}: the player path is GPU-only"
            );
        }
    }
}

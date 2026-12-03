# nova-hdr

Headless HDR and 10-bit GPU rendering for the Rust playback engine. The crate
owns no window, surface or event loop: `HdrRenderer` creates a plain wgpu device
from a headless adapter, uploads 10-bit YCbCr planes as integer textures, and
renders a tone-mapped SDR texture that the player can bind or blit.

## Pipeline

1. Sample 10-bit Y, U and V with `textureLoad` (nearest, no CPU conversion).
   - `Planar10` = `yuv420p10le`: three `R16Uint` planes, 10 bits in the low bits.
   - `P010`: one `R16Uint` luma plane and one interleaved `Rg16Uint` UV plane,
     10 bits in the high bits, low 6 zero.
   - Narrow range for 10-bit is Y 64..940 and Cb/Cr 64..960, so luma divides
     by 876 and chroma by 896. The 8-bit ranges are Y 16..235 and Cb/Cr
     16..240, dividing by 219 and 224. Using 448 for 10-bit chroma doubles the
     signal and oversaturates real decoder output.
2. Expand limited-range BT.709 or BT.2020 YCbCr to non-linear R'G'B'.
3. Decode the transfer function:
   - SDR: BT.709 OETF inverse to display-linear RGB. No tone mapping.
   - PQ: SMPTE ST 2084 / BT.2100 EOTF to cd/m2.
   - HLG: BT.2100 inverse OETF and reference OOTF (1000 cd/m2, gamma 1.2).
4. Tone map HDR luminance with the reference-white-anchored shoulder
   `1 - exp(-8 * nits / 1000)`: black stays black, 203 cd/m2 (BT.2408 reference
   white) lands near 0.80, 1000 cd/m2 and above land at display white.
5. Convert BT.2020 linear primaries to BT.709 with the BT.2407 simple matrix.
6. Encode sRGB and write `Rgba8Unorm`.

Output row 0 is the top row. The returned texture is cached per size/format and
reused; present or copy it before the next `render` call. The player path never
maps a readback buffer. Tests use a private readback helper only to check pixels.

## API

```rust
use nova_hdr::{HdrFrame, HdrRenderer, Matrix, Plane, Planes, Transfer};

let renderer = HdrRenderer::new()?; // or new_with_adapter(adapter)
let frame = HdrFrame {
    width: 1920,
    height: 1080,
    transfer: Transfer::Pq,
    matrix: Matrix::Bt2020,
    planes: Planes::P010 {
        y: Plane::new(&y_bytes, y_stride),
        uv: Plane::new(&uv_bytes, uv_stride),
    },
};
let texture = renderer.render(&frame)?; // Rgba8Unorm, sRGB encoded
```

Dimensions, strides and plane lengths are validated before any GPU work. The
input cap is 16 M luma samples, so 4K is supported and 8K is rejected. The
renderer is single-threaded (`RefCell` caches) and is meant for one render
thread.

## Checks

```text
cargo fmt --all -- --check
cargo test -p nova-hdr
cargo test -p nova-hdr -- --ignored
cargo clippy -p nova-hdr --all-targets -- -D warnings
cargo check --all-targets
```

The default test run covers CPU-only quantizer and P010 packing checks. GPU
rendering tests are marked `#[ignore = "requires GPU adapter"]`, so a headless
run shows them as ignored instead of silently passing. The `--ignored` run
executes them and fails if no adapter is available. Windows CI runs both sets;
Linux CI runs the default set.

The ignored offscreen suite covers SDR black/white/primaries, BT.709 10-bit 75%
bars against hard-coded reference RGB, PQ black/white/reference white and
primaries, HLG black/75%/white, P010 versus planar equivalence, the tone curve
at nine luminance points, odd-dimension chroma, padded strides, invalid frames,
row order, and 1080p plus 4K rendering.

## Follow-up

`nova-render` gained `GpuVideoSurface` in PR #39 with its own BT.709 plane
upload and shader math. Once that surface grows 10-bit/HDR input, share the
color pipeline or shader with this crate instead of keeping two BT.709 paths.

## Not covered

- Full-range (JPEG) YCbCr; inputs are limited range only.
- HLG system gamma for non-1000 cd/m2 displays; the reference OOTF is fixed.
- Per-title/content-light metadata, dynamic tone mapping, or Dolby Vision.
- HDR output/swapchain formats. The output is always tone-mapped SDR RGBA8.
- Chroma upsampling filters; chroma is nearest-neighbour at half resolution.
- Decoder zero-copy import: planes are uploaded from CPU memory each frame.

## Colorimetry sources (checked 2026-12-03)

- PQ constants: SMPTE ST 2084:2014, also ITU-R BT.2100 Table 4.
  <https://www.itu.int/dms_pubrec/itu-r/rec/bt/R-REC-BT.2100-3-202502-I!!PDF-E.pdf>
- HLG OETF inverse/OOTF and BT.2020 luminance weights: ITU-R BT.2100-3 (02/2025)
  Table 5, notes 5b, 5c, 5e.
- BT.2020 -> BT.709 linear matrix: ITU-R BT.2407-0 (10/2017) section 2.2.
  <https://www.itu.int/dms_pub/itu-r/opb/rep/R-REP-BT.2407-2017-PDF-E.pdf>
- P010 high-bit packing: FFmpeg `AV_PIX_FMT_P010LE` / Microsoft P010
  (<https://ffmpeg.org/pipermail/ffmpeg-devel/2016-January/186705.html>).
- BT.2408 reference white (203 cd/m2) is used as the tone-map anchor.

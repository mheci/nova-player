# nova-hwdecode

Windows D3D11VA hardware video decode spike for Nova. Pure Rust bindings to
D3D11/DXGI through the `windows` crate; no FFmpeg, mpv or C codec library, and
no CPU colour conversion.

## What works

| Piece | Status |
| --- | --- |
| D3D11 device with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` | yes |
| `ID3D11VideoDevice` / `ID3D11VideoContext` | yes |
| H.264 `H264_VLD_NOFGT`, NV12 | yes, full decode |
| HEVC `HEVC_VLD_MAIN`, NV12 | yes, full decode |
| DXVA picture + slice + bitstream buffers | yes |
| 17-slice NV12 output texture array | yes |
| DXGI shared NT handle on the texture array | yes |
| Luma readback for verification only | yes |

Decoders are created from the container's `avcC` / `hvcC` record and consume
Annex B access units. `nova-media` owns demux and container-format conversion;
this crate only sees compressed bytes.

## API

```rust
use nova_hwdecode::{Codec, HwDecoder};

let info = HwDecoder::probe(Codec::Hevc, 1920, 1080)?;
println!("{} {} raw={}", info.adapter, info.profile, info.config_bitstream_raw);

let mut decoder = HwDecoder::new(Codec::Hevc, 1920, 1080, Some(&hvcC))?;
if let Some(frame) = decoder.decode_access_unit(&annex_b_au, pts)? {
    // frame.slot selects an array slice of the decoder-owned NV12 texture.
    let _texture_ptr = decoder.texture_ptr();
    let _shared_handle = decoder.shared_handle();
}
```

`decode_access_unit` is synchronous per access unit. Output textures stay on
the GPU; `read_luma` exists only for tests/benchmarks and is not a render path.
`DecodedFrame` owns a lease on its array slice: the slot cannot be reused until
the frame is dropped, and DPB references pin slots independently. Use
`release_frame` semantics by simply dropping the value; the probe and tests
hold two frames in flight to exercise this.

The array texture is created with:

- `DXGI_FORMAT_NV12`
- `BindFlags = D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE`
- `MiscFlags = D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE`
- `ArraySize = 17` (one current picture + 16 H.264 references)

`shared_handle()` returns the `IDXGIResource1::CreateSharedHandle` NT handle.

## wgpu sharing

The shared NT handle is real: a second D3D11/D3D12 device can open it. wgpu 30
also has the import pieces this design needs: `dx12::Texture::with_plane_slice`
for one plane of a multi-planar DXGI resource, `Device::create_texture_from_hal`
with an explicit initial `TextureUses`, and NV12/P010 multi-planar formats
(wgpu CHANGELOG, checked 2026-12-04).

The remaining blocker is **cross-API synchronization/fencing** (PR #28), not an
absent wgpu API: the D3D11VA decoder writes on the media device and the wgpu
consumer reads on a different D3D12 device/queue, so the handoff needs a shared
fence or keyed mutex and a defined initial `TextureUses` state. This spike does
not implement that handoff, and it never copies or converts NV12 on the CPU.

## Scope and blockers

Supported now:

- progressive 8-bit 4:2:0 H.264 and HEVC Main;
- H.264 CAVLC/CABAC, POC types 0 and 2, short slice control
  (`ConfigBitstreamRaw = 2`, what the NVIDIA driver reports here);
- HEVC explicit short-term RPS in the slice header, no tiles.

Rejected with a typed error instead of guessed parameters:

- H.264 long slice control (`ConfigBitstreamRaw = 1`), FMO/slice groups,
  MBAFF/interlaced fields, POC type 1, MMCO 2/3/4/6, long-term references,
  10-bit;
- HEVC SPS RPS tables, long-term refs, tiles, scaling lists, multi-slice
  access units, >10-bit;
- resolution changes after decoder creation (H.264 and HEVC);
- more than 32 H.264 or 15 HEVC active reference indices.

Every begun DXVA frame ends through an RAII guard, including when a decoder
buffer upload or `SubmitDecoderBuffers` fails. The DXGI shared NT handle is
closed on `HwDecoder::drop`, and `StatusReportFeedbackNumber` advances for each
submitted picture.

The 17-slice pool reuses surfaces round-robin; a frame holds its slot until the
`DecodedFrame` is dropped, and H.264/HEVC reference pictures pin their slots
independently. The spike keeps the last 8 HEVC DPB pictures and the full H.264
reference list. A production player should add present-queue pacing and a
dedicated fence for the wgpu handoff. The headless benchmark retries
`E_PENDING` (surface still in the GPU pipeline) up to 1 s, like FFmpeg's
D3D11VA path.

## Benchmark

Machine: NVIDIA GeForce RTX 4060, Windows 11 build 26300, release build.
Clip: 1920x1080, 24 fps, 72 frames (3 s), from `crates/nova-e2e/tests/data`.
`cpu_ms` is measured around `decode_access_unit` only (parse + DXVA upload +
submit). `gpu_ms` is a D3D11 timestamp-query span covering the same frames,
ended by a 2x2 copy/map so the counter is complete. Software is
`nova-media`'s `rusty_h264` / `rusty_h265` decoder on the same packets with no
readback or conversion.

Clean-run medians (three runs, no readback in the timed path):

| Codec | Path | Frames | Errors | CPU ms | CPU fps | GPU ms | GPU fps | Speedup |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| H.264 | D3D11VA | 72 | 0 | 94.45 | 762 | 56.98 | 1264 | 2.18x |
| H.264 | software | 72 | 0 | 205.90 | 350 | n/a | n/a | |
| HEVC | D3D11VA | 72 | 0 | 110.20 | 653 | 58.00 | 1241 | 6.68x |
| HEVC | software | 72 | 0 | 736.00 | 98 | n/a | n/a | |

Correctness: the first luma plane of every decoded frame was compared with
FFmpeg's software decode of the same file. D3D11VA returns limited-range Y;
after the same limited-to-full expansion FFmpeg's `gray` output applies, all
72 frames of both clips match with a maximum per-pixel difference of 2
(rounding), i.e. no visible or structural decode difference.

## Reproduce

```text
cargo run --release -p nova-hwdecode --bin hwdecode_probe -- \
  --file crates/nova-e2e/tests/data/hevc_1080p_3s.mp4 --software
```

`--probe` only creates the device/decoder and reports the driver config.
`--dump-luma <path>` writes visible luma planes for comparison;
`--hashes` prints a per-frame FNV hash.

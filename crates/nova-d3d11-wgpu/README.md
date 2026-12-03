# D3D11 NV12 -> wgpu bridge (Windows, wgpu 30)

`D3d11Nv12Texture` owns or wraps an NV12 D3D11 texture with an NT shared
handle. `import_nv12` opens that handle on a DX12-backend `wgpu::Device` and
wraps the two planes as sampled `R8Unorm` / `Rg8Unorm` wgpu textures. Frame
pixels never pass through CPU memory; the only readback is in the tests.

Cross-API ordering is enforced by the API, not by this document:

```text
decoder copy -> signal_decode_done()
             -> Nv12Planes::wait_on_gpu()      (D3D12 queue waits on the fence)
             -> Nv12Frame::release_to_decoder() (COMMON transition + submit + signal)
             -> D3d11Nv12Texture::wait_for_gpu() (D3D11 waits before the next copy)
```

`Nv12Planes::sample_frame` combines the wait, the single encoder and the
release. The state machine rejects a frame before a decode signal
(`OutOfOrder`), two overlapping frames (`FrameInFlight`), and a decoder write
while a frame is sampling or before `wait_for_gpu` (`OutOfOrder`). Do not use
`ID3D11DeviceContext::Flush` as the synchronization primitive; it only submits
work and returns before the GPU finishes. `signal_decode_done` signals the
shared fence and flushes, and the D3D12 queue waits on that fence value before
it executes wgpu's copy of the frame.

## Decoder-owned surfaces

- `D3d11Nv12Texture::new(width, height)` creates its own device with
  `D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT` and a
  shareable NV12 texture.
- `from_texture(device, context, texture)` wraps a caller-owned
  `ID3D11Texture2D`. The device must expose `ID3D11VideoDevice` (created with
  `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`) and the texture must have
  `D3D11_RESOURCE_MISC_SHARED_NTHANDLE`.
- `from_shared_handle(device, context, handle)` opens a caller's NT handle with
  `ID3D11Device1::OpenSharedResource1` and wraps it. This is the direct path for
  `nova-hwdecode`, whose `shared_handle()` returns `Option<isize>`:

  ```rust
  let handle = windows::Win32::Foundation::HANDLE(raw as *mut _);
  let source = D3d11Nv12Texture::from_shared_handle(&device, &context, handle)?;
  ```

  The caller keeps ownership of the original handle; the bridge creates and
  owns its own export handle and fence.

No CPU copy is performed by either constructor. Pass the decoder's D3D11
device and immediate context, not a separate consumer device: the shared fence
is created on that device, so `signal_decode_done` orders the decoder's own
queue. Opening the surface on an unrelated device would create a fence that
cannot observe the decoder's writes.

The D3D11 immediate context is not thread-safe by default; call these methods
on the thread that owns the context, or enable
`ID3D11Multithread::SetMultithreadProtected` on the decoder device.

## Capability gates

Checked before any import; failures are `BridgeError::Unsupported`:

- D3D11 `D3D11_FEATURE_DATA_D3D11_OPTIONS::ExtendedResourceSharing`,
  `D3D11_FEATURE_DATA_D3D11_OPTIONS4::ExtendedNV12SharedTextureSupported`, and
  `D3D11_FEATURE_DATA_D3D11_OPTIONS5::SharedResourceTier >= TIER_2`.
- D3D12 `D3D12_FEATURE_DATA_D3D12_OPTIONS4::SharedResourceCompatibilityTier >=
  TIER_2` (NV12 cross-API sharing).
- The D3D11 adapter LUID must equal `ID3D12Device::GetAdapterLuid()`.
- NV12 dimensions must be nonzero and even.
- The width must be a multiple of 64. D3D12 NV12 plane views use a 64-byte
  aligned luma pitch, while the D3D11 shared allocation is tight-pitched on the
  tested driver (NVIDIA 32.0.16.2140): width 96 is sampled at pitch 128, width
  160 at pitch 192, while widths 64/128/192 match. The bridge rejects the
  mismatch instead of silently reading the wrong rows. A decoder that needs
  another width must allocate a 64-aligned surface.

## Exact wgpu 30 interop API (verified 2026-12-04)

Source: installed `wgpu` / `wgpu-hal` 30.0.2 crates
(`~/.cargo/registry/src/index.crates.io-*/wgpu-30.0.2/src/api/device.rs`,
`wgpu-hal-30.0.2/src/dx12/device.rs`, `dx12/mod.rs`, `dx12/view.rs`;
docs.rs root: <https://docs.rs/wgpu-hal/30.0.2/wgpu_hal/>).

1. `unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }` returns the native
   `wgpu_hal::dx12::Device` (requires a device created with `Backends::DX12`).
2. `hal_device.raw_device().OpenSharedHandle(nt_handle, &mut Option<ID3D12Resource>)`
   opens a D3D12 reference to the D3D11 allocation.
3. `unsafe { wgpu::hal::dx12::Device::texture_from_raw(resource.clone(), format,
   TextureDimension::D2, extent, 1, 1) }` wraps that `ID3D12Resource` as a hal
   texture. Call `.with_plane_slice(0)` for luma and `.with_plane_slice(1)` for
   chroma: in 30.0.2 this pins `D3D12_TEX2D_SRV::PlaneSlice` on every view and
   the plane chosen by `calc_subresource_for_copy` on copies.
4. `unsafe { device.create_texture_from_hal::<wgpu::hal::api::Dx12>(hal_texture,
   &TextureDescriptor, initial_state) }`. The initial state is part of the
   aliasing contract below.
5. `CommandEncoder::transition_resources(buffers, textures)` records explicit
   D3D12 barriers. `wgpu::TextureUses::UNINITIALIZED` maps to
   `D3D12_RESOURCE_STATE_COMMON`; `RESOURCE` maps to the shader-resource states.
6. `queue.as_hal::<wgpu::hal::api::Dx12>()` exposes
   `add_wait_fence(fence, value)` / `add_signal_fence(fence, value)`. The wait is
   enqueued before wgpu's next `ExecuteCommandLists`, the signal after it, in
   the same `submit`.

## Plane aliasing and submission rules

Luma is wrapped as `R8Unorm` at `width x height`; chroma as `Rg8Unorm` at
`width/2 x height/2`. Both wgpu textures alias one D3D12 resource, which wgpu's
state tracker cannot see.

- Both planes are handed out only from one `Nv12Frame`. The frame owns the only
  command encoder and `release_to_decoder` is the only method that submits it,
  so both planes share exactly one submission. A second frame while one is
  active is rejected with `FrameInFlight`.
- The luma wrapper starts `UNINITIALIZED` and is transitioned to `RESOURCE` at
  the start of the frame. A full-resource transition on the luma wrapper emits
  `D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES`, which covers subresource 1 (the
  chroma plane) as well as subresource 0.
- The chroma wrapper is created pinned at `RESOURCE` and is never transitioned
  by wgpu. That prevents a second, conflicting all-subresource barrier for the
  same allocation. Plane 1 is still transitioned explicitly by the luma
  barrier; it is never promoted implicitly.
- `release_to_decoder` transitions the luma wrapper from `RESOURCE` back to
  `UNINITIALIZED` (COMMON) and submits. D3D11 only touches the allocation in
  COMMON.
- The gradient test runs with `InstanceFlags::VALIDATION | DEBUG`, which enables
  the D3D12 debug layer when it is installed. The readback has to match a
  2D luma gradient plus four distinct chroma quadrants pixel-for-pixel.

## Shader

`NV12_TO_RGBA_WGSL` is a compute shader that samples both planes with
`textureLoad` and writes an RGBA8 storage texture. It uses BT.709 limited-range
conversion and the same constants as
`crates/nova-gpu-player/src/video.wgsl`:

```wgsl
let luma = (y - 16.0 / 255.0) * (255.0 / 219.0);
let cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
let cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
vec3(luma + 1.5748 * cr, luma - 0.1873 * cb - 0.4681 * cr, luma + 1.8556 * cb)
```

## Tests

`tests/nv12_roundtrip.rs` (each test skips when the adapter lacks the gates):

- `exported_handle_is_an_nt_handle`
- `shared_handle_can_be_reopened` (`OpenSharedResource1` path)
- `unaligned_width_is_rejected`
- `solid_nv12_is_sampled_on_the_gpu` (64 x 64 BT.709 correctness)
- `gradient_nv12_addresses_chroma_and_stride` (128 x 64 luma gradient + four
  chroma quadrants, D3D12 debug layer enabled)
- `fence_orders_decoder_writes_and_gpu_reads` (read-after-signal,
  write-after-wait, `FrameInFlight`, `OutOfOrder`)
- `fence_wait_blocks_gpu_before_decode_signal` (reserves an unsignalled fence
  value, proves the GPU readback cannot complete, signals it, then proves the
  readback completes and matches the frame)

## Sources for the D3D11/D3D12 contract (checked 2026-12-04)

- <https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11fence-createsharedhandle>
  (`GENERIC_ALL`; D3D12 opens the handle with `OpenSharedHandle`).
- <https://learn.microsoft.com/en-us/windows/win32/api/d3d11_3/nf-d3d11_3-id3d11devicecontext4-signal>
  and `.../nf-d3d11_3-id3d11devicecontext4-wait` (cross-API fence signal/wait).
- <https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ne-d3d11-d3d11_shared_resource_tier>
  (tier 2 requires `ExtendedNV12SharedTextureSupported`).
- <https://learn.microsoft.com/en-us/windows/win32/api/d3d12/ne-d3d12-d3d12_shared_resource_compatibility_tier>
  (tier 2 adds NV12).
- <https://learn.microsoft.com/en-us/windows/win32/direct3d12/subresources>
  (plane slice / subresource indexing; luma and chroma are subresources 0 and 1).
- <https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiresource1-createsharedhandle>
  and `D3D11_RESOURCE_MISC_SHARED_NTHANDLE`.

## Vulkan-backend alternative and blocker

wgpu-hal 30.0.2 also has `vulkan::Device::texture_from_d3d11_shared_handle`
(`wgpu-hal-30.0.2/src/vulkan/device.rs`), which imports an NT handle through
`VK_KHR_external_memory_win32`. It requires a Vulkan device created with
`wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32` and binds one `VkImage` with one
format to the whole D3D11 allocation. It has no plane-slice/offset API, so it
cannot split a bi-planar NV12 allocation into the `R8Unorm`/`Rg8Unorm` textures
a WGSL shader needs. That is why this bridge uses the DX12 backend. There is no
higher-level safe wgpu 30 API for importing D3D11 textures; the `as_hal` +
`texture_from_raw` + `create_texture_from_hal` chain above is the supported
path.

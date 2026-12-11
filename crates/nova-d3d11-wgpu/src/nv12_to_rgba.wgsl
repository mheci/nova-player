// BT.709 limited-range NV12 -> RGB on the GPU. Luma is plane 0 (R8Unorm),
// chroma is plane 1 (Rg8Unorm, interleaved Cb/Cr at half resolution). The
// constants match crates/nova-gpu-player/src/video.wgsl.
//
// Clamps against both the input plane dimensions and the output texture
// dimensions so coded surfaces padded to 64-pixel alignment never sample or
// write past the visible output region.

@group(0) @binding(0) var luma_tex: texture_2d<f32>;
@group(0) @binding(1) var chroma_tex: texture_2d<f32>;
@group(0) @binding(2) var out_tex: texture_storage_2d<rgba8unorm, write>;

fn yuv_to_rgb(y: f32, u: f32, v: f32) -> vec3<f32> {
    let luma = (y - 16.0 / 255.0) * (255.0 / 219.0);
    let cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
    let cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
    return vec3<f32>(
        luma + 1.5748 * cr,
        luma - 0.1873 * cb - 0.4681 * cr,
        luma + 1.8556 * cb,
    );
}

@compute @workgroup_size(8, 8)
fn nv12_to_rgba(@builtin(global_invocation_id) id: vec3<u32>) {
    let luma_dims = textureDimensions(luma_tex);
    let out_dims = textureDimensions(out_tex);
    let visible = min(luma_dims, out_dims);
    if (id.x >= visible.x || id.y >= visible.y) {
        return;
    }
    let chroma_dims = textureDimensions(chroma_tex);
    let chroma_visible = min(chroma_dims, (visible + vec2<u32>(1u, 1u)) / 2u);
    let chroma_coord = min(id.xy / 2u, chroma_visible - vec2<u32>(1u, 1u));
    let y = textureLoad(luma_tex, vec2<i32>(id.xy), 0).r;
    let uv = textureLoad(chroma_tex, vec2<i32>(chroma_coord), 0).rg;
    let rgb = clamp(yuv_to_rgb(y, uv.x, uv.y), vec3<f32>(0.0), vec3<f32>(1.0));
    textureStore(out_tex, vec2<i32>(id.xy), vec4<f32>(rgb, 1.0));
}

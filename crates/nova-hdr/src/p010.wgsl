@group(0) @binding(0) var y_tex: texture_2d<u32>;
@group(0) @binding(1) var uv_tex: texture_2d<u32>;
@group(0) @binding(2) var<uniform> config: Config;

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    let dims = vec2<f32>(textureDimensions(y_tex));
    let coord = vec2<i32>(clamp(input.uv, vec2<f32>(0.0), vec2<f32>(0.999999)) * dims);
    let chroma = coord / 2;
    // P010 stores the 10 active bits in the high bits; UV is interleaved.
    let y = f32(textureLoad(y_tex, coord, 0).r >> 6u);
    let uv = textureLoad(uv_tex, chroma, 0);
    let u = f32(uv.r >> 6u);
    let v = f32(uv.g >> 6u);
    return shade(vec3<f32>(y, u, v), config);
}

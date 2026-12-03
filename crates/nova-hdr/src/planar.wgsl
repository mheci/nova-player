@group(0) @binding(0) var y_tex: texture_2d<u32>;
@group(0) @binding(1) var u_tex: texture_2d<u32>;
@group(0) @binding(2) var v_tex: texture_2d<u32>;
@group(0) @binding(3) var<uniform> config: Config;

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    let dims = vec2<f32>(textureDimensions(y_tex));
    let coord = vec2<i32>(clamp(input.uv, vec2<f32>(0.0), vec2<f32>(0.999999)) * dims);
    // yuv420p10le stores the 10 active bits in the low 10 bits.
    let y = f32(textureLoad(y_tex, coord, 0).r & 1023u);
    let chroma = coord / 2;
    let u = f32(textureLoad(u_tex, chroma, 0).r & 1023u);
    let v = f32(textureLoad(v_tex, chroma, 0).r & 1023u);
    return shade(vec3<f32>(y, u, v), config);
}

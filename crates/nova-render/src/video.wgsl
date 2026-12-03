@group(0) @binding(0) var y_tex: texture_2d_array<f32>;
@group(0) @binding(1) var u_tex: texture_2d_array<f32>;
@group(0) @binding(2) var v_tex: texture_2d_array<f32>;
@group(0) @binding(3) var samp: sampler;
@group(0) @binding(4) var<uniform> blend: vec4<f32>;

struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

fn fullscreen_corner(index: u32) -> vec2<f32> {
    var corners = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    return corners[index];
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VsOut {
    let corner = fullscreen_corner(index);
    var out: VsOut;
    out.position = vec4<f32>(corner, 0.0, 1.0);
    out.uv = corner * 0.5 + vec2<f32>(0.5, 0.5);
    return out;
}

// Offscreen readback only: NDC y grows upward, so vs_main maps texture row 0
// to the bottom of the target. Flipping V here keeps the readback top-down.
// The windowed probe still uses vs_main, whose math is unchanged.
@vertex
fn vs_main_offscreen(@builtin(vertex_index) index: u32) -> VsOut {
    let corner = fullscreen_corner(index);
    var out: VsOut;
    out.position = vec4<f32>(corner, 0.0, 1.0);
    out.uv = vec2<f32>(corner.x * 0.5 + 0.5, 0.5 - corner.y * 0.5);
    return out;
}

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

fn sample_frame(layer: i32, uv: vec2<f32>) -> vec3<f32> {
    let y = textureSample(y_tex, samp, uv, layer).r;
    let u = textureSample(u_tex, samp, uv, layer).r;
    let v = textureSample(v_tex, samp, uv, layer).r;
    return yuv_to_rgb(y, u, v);
}

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    let first = sample_frame(0, input.uv);
    let second = sample_frame(1, input.uv);
    let rgb = mix(first, second, clamp(blend.x, 0.0, 1.0));
    return vec4<f32>(rgb, 1.0);
}

// Persistent GPU video surface: R8 luma and Rg8 interleaved chroma.
// The color math is the same limited-range BT.709 conversion as video.wgsl;
// that file's two-layer blend path is left untouched.

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;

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
    // Texture row 0 is the top row; NDC y grows upward.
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

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    let y = textureSample(y_tex, samp, input.uv).r;
    let chroma = textureSample(uv_tex, samp, input.uv).rg;
    return vec4<f32>(yuv_to_rgb(y, chroma.r, chroma.g), 1.0);
}

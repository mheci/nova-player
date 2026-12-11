// AMD FidelityFX CAS-inspired Contrast Adaptive Sharpening pass.
//
// Bind group 0:
//   binding 0: texture_2d<f32> (source RGBA texture)
//   binding 1: sampler (linear clamp)
//   binding 2: uniform CasParams { sharpness: f32, _pad: vec3<f32> }

struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    let x = f32((idx & 1u) << 2u) - 1.0;
    let y = f32((idx & 2u) << 1u) - 1.0;
    var out: VertexOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, (1.0 - y) * 0.5);
    return out;
}

struct CasParams {
    sharpness: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
}

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var<uniform> params: CasParams;

fn load_clamped(coord: vec2<i32>, max_coord: vec2<i32>) -> vec3<f32> {
    let c = clamp(coord, vec2<i32>(0, 0), max_coord);
    return textureLoad(src_tex, c, 0).rgb;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let dims = vec2<i32>(textureDimensions(src_tex, 0));
    let max_coord = max(dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let center_coord = clamp(vec2<i32>(in.uv * vec2<f32>(dims)), vec2<i32>(0, 0), max_coord);

    let center_rgba = textureLoad(src_tex, center_coord, 0);
    let e = center_rgba.rgb;

    // Exact neutral bypass when sharpness is zero.
    let s = clamp(params.sharpness, 0.0, 1.0);
    if (s <= 1e-6) {
        return center_rgba;
    }

    // 3x3 neighborhood:
    //   a b c
    //   d e f
    //   g h i
    let a = load_clamped(center_coord + vec2<i32>(-1, -1), max_coord);
    let b = load_clamped(center_coord + vec2<i32>(0, -1), max_coord);
    let c = load_clamped(center_coord + vec2<i32>(1, -1), max_coord);
    let d = load_clamped(center_coord + vec2<i32>(-1, 0), max_coord);
    let f = load_clamped(center_coord + vec2<i32>(1, 0), max_coord);
    let g = load_clamped(center_coord + vec2<i32>(-1, 1), max_coord);
    let h = load_clamped(center_coord + vec2<i32>(0, 1), max_coord);
    let i = load_clamped(center_coord + vec2<i32>(1, 1), max_coord);

    // Soft min/max over cross + full 3x3 for halo-free contrast adaptation.
    var mn = min(min(min(d, e), min(f, b)), h);
    let mn2 = min(min(min(a, c), min(g, i)), mn);
    mn = mn + mn2;

    var mx = max(max(max(d, e), max(f, b)), h);
    let mx2 = max(max(max(a, c), max(g, i)), mx);
    mx = mx + mx2;

    // Reciprocal upper bound (avoid divide-by-zero on black regions).
    let rcp_mx = vec3<f32>(1.0) / max(mx, vec3<f32>(1e-5));
    let amp = sqrt(clamp(min(mn, vec3<f32>(2.0) - mx) * rcp_mx, vec3<f32>(0.0), vec3<f32>(1.0)));

    // Peak negative lobe weight scales with configured sharpness (0..1 -> -1/8..-1/5).
    let peak = -1.0 / mix(8.0, 5.0, s);
    let w = amp * peak;
    let rcp_w = vec3<f32>(1.0) / (vec3<f32>(1.0) + 4.0 * w);

    let out_rgb = clamp(((b + d + f + h) * w + e) * rcp_w, vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(out_rgb, center_rgba.a);
}

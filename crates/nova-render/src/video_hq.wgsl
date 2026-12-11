// High-quality YUV420p video shader for WgpuHighQuality renderer.
// Supports selectable scalers (Bilinear, Bicubic Catmull-Rom, Lanczos3, Spline36)
// with exact texel centers, BT.601/BT.709/BT.2020 x Limited/Full colorimetry,
// exact neutral-bypass Video EQ, lightweight rotated-grid debanding, and
// 4x4 Bayer ordered or triangular PDF dithering for 8-bit output.

struct HqParams {
    scaler: u32,           // 0 = Bilinear, 1 = BicubicCatmullRom, 2 = Lanczos3, 3 = Spline36
    color_matrix: u32,     // 0 = BT.601, 1 = BT.709, 2 = BT.2020
    color_range: u32,      // 0 = Limited, 1 = Full
    dither_mode: u32,      // 0 = None, 1 = OrderedBayer4x4, 2 = Triangular

    eq_enabled: u32,       // 0 = exact bypass, 1 = apply EQ
    deband_enabled: u32,   // 0 = off, 1 = 4-tap rotated-grid debanding
    frame_index: u32,      // monotonic frame index for triangular dither
    _pad0: u32,

    brightness: f32,
    contrast: f32,
    saturation: f32,
    gamma: f32,

    deband_threshold: f32,
    deband_radius: f32,
    _pad1: f32,
    _pad2: f32,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> params: HqParams;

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
    // Row 0 of every plane is the top row; NDC y points upward.
    out.uv = vec2<f32>(corner.x * 0.5 + 0.5, 0.5 - corner.y * 0.5);
    return out;
}

const PI: f32 = 3.14159265359;

fn catmull_rom(x: f32) -> f32 {
    let ax = abs(x);
    if ax < 1.0 {
        return (1.5 * ax - 2.5) * ax * ax + 1.0;
    }
    if ax < 2.0 {
        return ((-0.5 * ax + 2.5) * ax - 4.0) * ax + 2.0;
    }
    return 0.0;
}

fn lanczos3(x: f32) -> f32 {
    let ax = abs(x);
    if ax < 1e-5 {
        return 1.0;
    }
    if ax >= 3.0 {
        return 0.0;
    }
    let pix = PI * ax;
    let pix3 = pix / 3.0;
    return (sin(pix) / pix) * (sin(pix3) / pix3);
}

fn spline36(x: f32) -> f32 {
    let ax = abs(x);
    if ax < 1.0 {
        return ((13.0 / 11.0 * ax - 453.0 / 209.0) * ax - 3.0 / 209.0) * ax + 1.0;
    }
    if ax < 2.0 {
        let t = ax - 1.0;
        return ((-6.0 / 11.0 * t + 270.0 / 209.0) * t - 156.0 / 209.0) * t;
    }
    if ax < 3.0 {
        let t = ax - 2.0;
        return ((1.0 / 11.0 * t - 45.0 / 209.0) * t + 26.0 / 209.0) * t;
    }
    return 0.0;
}

fn eval_kernel_6(x: f32, scaler: u32) -> f32 {
    if scaler == 2u {
        return lanczos3(x);
    }
    return spline36(x);
}

fn sample_plane_bicubic(tex: texture_2d<f32>, uv: vec2<f32>) -> vec2<f32> {
    let idims = vec2<i32>(textureDimensions(tex));
    let max_coord = idims - vec2<i32>(1, 1);
    let pos = uv * vec2<f32>(idims) - vec2<f32>(0.5, 0.5);
    let base = vec2<i32>(floor(pos));
    let f = pos - vec2<f32>(base);

    var wx = array<f32, 4>(
        catmull_rom(f.x + 1.0),
        catmull_rom(f.x),
        catmull_rom(f.x - 1.0),
        catmull_rom(f.x - 2.0),
    );
    var wy = array<f32, 4>(
        catmull_rom(f.y + 1.0),
        catmull_rom(f.y),
        catmull_rom(f.y - 1.0),
        catmull_rom(f.y - 2.0),
    );

    var sum = vec2<f32>(0.0, 0.0);
    var wsum = 0.0;
    for (var iy: i32 = 0; iy < 4; iy = iy + 1) {
        let sy = clamp(base.y + iy - 1, 0, max_coord.y);
        let wy_i = wy[iy];
        for (var ix: i32 = 0; ix < 4; ix = ix + 1) {
            let sx = clamp(base.x + ix - 1, 0, max_coord.x);
            let w = wx[ix] * wy_i;
            sum = sum + textureLoad(tex, vec2<i32>(sx, sy), 0).rg * w;
            wsum = wsum + w;
        }
    }
    return clamp(sum / max(wsum, 1e-6), vec2<f32>(0.0), vec2<f32>(1.0));
}

fn sample_plane_6tap(tex: texture_2d<f32>, uv: vec2<f32>, scaler: u32) -> vec2<f32> {
    let idims = vec2<i32>(textureDimensions(tex));
    let max_coord = idims - vec2<i32>(1, 1);
    let pos = uv * vec2<f32>(idims) - vec2<f32>(0.5, 0.5);
    let base = vec2<i32>(floor(pos));
    let f = pos - vec2<f32>(base);

    var wx = array<f32, 6>(
        eval_kernel_6(f.x + 2.0, scaler),
        eval_kernel_6(f.x + 1.0, scaler),
        eval_kernel_6(f.x, scaler),
        eval_kernel_6(f.x - 1.0, scaler),
        eval_kernel_6(f.x - 2.0, scaler),
        eval_kernel_6(f.x - 3.0, scaler),
    );
    var wy = array<f32, 6>(
        eval_kernel_6(f.y + 2.0, scaler),
        eval_kernel_6(f.y + 1.0, scaler),
        eval_kernel_6(f.y, scaler),
        eval_kernel_6(f.y - 1.0, scaler),
        eval_kernel_6(f.y - 2.0, scaler),
        eval_kernel_6(f.y - 3.0, scaler),
    );

    var sum = vec2<f32>(0.0, 0.0);
    var wsum = 0.0;
    for (var iy: i32 = 0; iy < 6; iy = iy + 1) {
        let sy = clamp(base.y + iy - 2, 0, max_coord.y);
        let wy_i = wy[iy];
        for (var ix: i32 = 0; ix < 6; ix = ix + 1) {
            let sx = clamp(base.x + ix - 2, 0, max_coord.x);
            let w = wx[ix] * wy_i;
            sum = sum + textureLoad(tex, vec2<i32>(sx, sy), 0).rg * w;
            wsum = wsum + w;
        }
    }
    return clamp(sum / max(wsum, 1e-6), vec2<f32>(0.0), vec2<f32>(1.0));
}

fn sample_plane(tex: texture_2d<f32>, uv: vec2<f32>, scaler: u32) -> vec2<f32> {
    if scaler == 1u {
        return sample_plane_bicubic(tex, uv);
    }
    if scaler == 2u || scaler == 3u {
        return sample_plane_6tap(tex, uv, scaler);
    }
    return textureSampleLevel(tex, samp, uv, 0.0).rg;
}

fn yuv_to_rgb(y: f32, u: f32, v: f32, matrix: u32, range: u32) -> vec3<f32> {
    var luma: f32;
    var cb: f32;
    var cr: f32;
    if range == 1u {
        luma = y;
        cb = u - 128.0 / 255.0;
        cr = v - 128.0 / 255.0;
    } else {
        luma = (y - 16.0 / 255.0) * (255.0 / 219.0);
        cb = (u - 128.0 / 255.0) * (255.0 / 224.0);
        cr = (v - 128.0 / 255.0) * (255.0 / 224.0);
    }

    if matrix == 0u {
        // ITU-R BT.601
        return clamp(
            vec3<f32>(
                luma + 1.402 * cr,
                luma - 0.344136 * cb - 0.714136 * cr,
                luma + 1.772 * cb,
            ),
            vec3<f32>(0.0),
            vec3<f32>(1.0),
        );
    }
    if matrix == 2u {
        // ITU-R BT.2020 NCL
        return clamp(
            vec3<f32>(
                luma + 1.4746 * cr,
                luma - 0.164553 * cb - 0.571353 * cr,
                luma + 1.8814 * cb,
            ),
            vec3<f32>(0.0),
            vec3<f32>(1.0),
        );
    }
    // ITU-R BT.709 (default)
    return clamp(
        vec3<f32>(
            luma + 1.5748 * cr,
            luma - 0.187324 * cb - 0.468124 * cr,
            luma + 1.8556 * cb,
        ),
        vec3<f32>(0.0),
        vec3<f32>(1.0),
    );
}

fn luma_weights(matrix: u32) -> vec3<f32> {
    if matrix == 0u {
        return vec3<f32>(0.299, 0.587, 0.114);
    }
    if matrix == 2u {
        return vec3<f32>(0.2627, 0.6780, 0.0593);
    }
    return vec3<f32>(0.2126, 0.7152, 0.0722);
}

fn ign(x: f32, y: f32) -> f32 {
    return fract(52.982918 * fract(0.06711056 * x + 0.00583715 * y));
}

fn sample_rgb_fast(uv: vec2<f32>) -> vec3<f32> {
    let clamped = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    let y = textureSampleLevel(y_tex, samp, clamped, 0.0).r;
    let c = textureSampleLevel(uv_tex, samp, clamped, 0.0).rg;
    return yuv_to_rgb(y, c.r, c.g, params.color_matrix, params.color_range);
}

fn apply_deband(rgb: vec3<f32>, uv: vec2<f32>, frag_xy: vec2<f32>) -> vec3<f32> {
    let dims = vec2<f32>(textureDimensions(y_tex));
    let inv = 1.0 / max(dims, vec2<f32>(1.0));
    let angle = ign(frag_xy.x, frag_xy.y) * 6.2831853;
    let r = params.deband_radius;
    let d1 = vec2<f32>(cos(angle), sin(angle)) * r * inv;
    let d2 = vec2<f32>(-d1.y, d1.x);

    let s0 = sample_rgb_fast(uv + d1);
    let s1 = sample_rgb_fast(uv - d1);
    let s2 = sample_rgb_fast(uv + d2);
    let s3 = sample_rgb_fast(uv - d2);
    let avg = 0.25 * (s0 + s1 + s2 + s3);

    let diff = abs(rgb - avg);
    let max_diff = max(diff.r, max(diff.g, diff.b));
    if max_diff < params.deband_threshold {
        let strength = (1.0 - max_diff / max(params.deband_threshold, 1e-5)) * 0.75;
        return mix(rgb, avg, strength);
    }
    return rgb;
}

fn apply_video_eq(rgb: vec3<f32>) -> vec3<f32> {
    var out = (rgb - vec3<f32>(0.5)) * params.contrast + vec3<f32>(0.5 + params.brightness);
    let luma = dot(out, luma_weights(params.color_matrix));
    out = clamp(vec3<f32>(luma) + (out - vec3<f32>(luma)) * params.saturation, vec3<f32>(0.0), vec3<f32>(1.0));
    if abs(params.gamma - 1.0) >= 1e-6 {
        let inv_gamma = 1.0 / max(params.gamma, 0.1);
        out = pow(max(out, vec3<f32>(0.0)), vec3<f32>(inv_gamma));
    }
    return clamp(out, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn bayer_4x4(coord: vec2<u32>) -> f32 {
    var table = array<f32, 16>(
        0.0, 8.0, 2.0, 10.0,
        12.0, 4.0, 14.0, 6.0,
        3.0, 11.0, 1.0, 9.0,
        15.0, 7.0, 13.0, 5.0,
    );
    let idx = ((coord.y & 3u) << 2u) | (coord.x & 3u);
    return (table[idx] + 0.5) / 16.0 - 0.5;
}

fn triangular_dither(coord: vec2<f32>, frame: u32) -> f32 {
    let shift = f32(frame & 63u) * 5.588238;
    let x = coord.x + shift;
    let y = coord.y + shift * 1.317;
    return ign(x, y) - ign(x + 17.0, y + 31.0);
}

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    let y = sample_plane(y_tex, input.uv, params.scaler).r;
    let chroma = sample_plane(uv_tex, input.uv, params.scaler).rg;
    var rgb = yuv_to_rgb(y, chroma.r, chroma.g, params.color_matrix, params.color_range);

    if params.deband_enabled != 0u {
        rgb = apply_deband(rgb, input.uv, input.position.xy);
    }

    if params.eq_enabled != 0u {
        rgb = apply_video_eq(rgb);
    }

    if params.dither_mode == 1u {
        let offset = bayer_4x4(vec2<u32>(input.position.xy)) / 255.0;
        rgb = clamp(rgb + vec3<f32>(offset), vec3<f32>(0.0), vec3<f32>(1.0));
    } else if params.dither_mode == 2u {
        let offset = triangular_dither(input.position.xy, params.frame_index) / 255.0;
        rgb = clamp(rgb + vec3<f32>(offset), vec3<f32>(0.0), vec3<f32>(1.0));
    }

    return vec4<f32>(rgb, 1.0);
}

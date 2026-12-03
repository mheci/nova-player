// Shared color math for the HDR pipelines. No bindings here: each entry
// module appends its own plane bindings and calls `shade`.

struct Config {
    transfer: u32, // 0 = SDR (BT.709 OETF), 1 = PQ, 2 = HLG
    matrix: u32,   // 0 = BT.709, 1 = BT.2020
    pad0: u32,
    pad1: u32,
};

struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// Fullscreen triangle; NDC y points up while texture row 0 is the top row.
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VsOut {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    var out: VsOut;
    out.position = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

// Limited-range 10-bit YCbCr to non-linear R'G'B' (BT.2020 NCL coefficients).
// 10-bit narrow range is Y 64..940 (876 codes) and Cb/Cr 64..960 (896 codes,
// +/-0.5 around 512), per ITU-T H Suppl. 15 / BT.709 quantization.
fn yuv_to_rgb(yuv: vec3<f32>, matrix: u32) -> vec3<f32> {
    let y = (yuv.x - 64.0) / 876.0;
    let cb = (yuv.y - 512.0) / 896.0;
    let cr = (yuv.z - 512.0) / 896.0;
    if matrix == 1u {
        return vec3<f32>(
            y + 1.4746 * cr,
            y - 0.16455 * cb - 0.57135 * cr,
            y + 1.8814 * cb,
        );
    }
    return vec3<f32>(
        y + 1.5748 * cr,
        y - 0.1873 * cb - 0.4681 * cr,
        y + 1.8556 * cb,
    );
}

fn bt709_eotf(v: f32) -> f32 {
    let x = max(v, 0.0);
    if x < 0.081 {
        return x / 4.5;
    }
    return pow((x + 0.099) / 1.099, 1.0 / 0.45);
}

// SMPTE ST 2084 / BT.2100 PQ EOTF, in cd/m2.
fn pq_eotf(e: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let p = pow(clamp(e, 0.0, 1.0), 1.0 / m2);
    return 10000.0 * pow(max(p - c1, 0.0) / (c2 - c3 * p), 1.0 / m1);
}

// BT.2100 HLG inverse OETF, signal -> scene linear.
fn hlg_inverse_oetf(signal: f32) -> f32 {
    let e = clamp(signal, 0.0, 1.0);
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    if e <= 0.5 {
        return e * e / 3.0;
    }
    return (exp((e - c) / a) + b) / 12.0;
}

// BT.2100 HLG OOTF at the 1000 cd/m2 nominal peak (system gamma 1.2).
fn hlg_to_nits(rgb: vec3<f32>) -> vec3<f32> {
    let scene = vec3<f32>(
        hlg_inverse_oetf(rgb.x),
        hlg_inverse_oetf(rgb.y),
        hlg_inverse_oetf(rgb.z),
    );
    let lum = dot(scene, vec3<f32>(0.2627, 0.6780, 0.0593));
    return scene * (1000.0 * pow(max(lum, 0.0), 0.2));
}

// Reference-white-anchored exponential shoulder: 0 -> 0, ~0.80 at the
// 203 cd/m2 BT.2408 reference white, ~1.0 at 1000 cd/m2 and above.
fn tone_map_nits(nits: f32) -> f32 {
    return 1.0 - exp(-8.0 * max(nits, 0.0) / 1000.0);
}

// BT.2020 -> BT.709 linear primaries, using the BT.2407 simple matrix.
fn gamut_to_709(rgb: vec3<f32>, matrix: u32) -> vec3<f32> {
    if matrix == 1u {
        return vec3<f32>(
            1.6605 * rgb.x - 0.5876 * rgb.y - 0.0728 * rgb.z,
            -0.1246 * rgb.x + 1.1329 * rgb.y - 0.0083 * rgb.z,
            -0.0182 * rgb.x - 0.1006 * rgb.y + 1.1187 * rgb.z,
        );
    }
    return rgb;
}

// Luminance-preserving tone map, then BT.2020 -> BT.709.
fn tone_map_rgb(nits: vec3<f32>, matrix: u32) -> vec3<f32> {
    let weights = select(
        vec3<f32>(0.2126, 0.7152, 0.0722),
        vec3<f32>(0.2627, 0.6780, 0.0593),
        matrix == 1u,
    );
    let lum = max(dot(nits, weights), 0.0);
    let mapped = nits * (tone_map_nits(lum) / max(lum, 1e-6));
    return gamut_to_709(mapped, matrix);
}

fn srgb_encode(v: f32) -> f32 {
    let x = clamp(v, 0.0, 1.0);
    if x <= 0.0031308 {
        return 12.92 * x;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn shade(yuv: vec3<f32>, config: Config) -> vec4<f32> {
    let nonlinear = yuv_to_rgb(yuv, config.matrix);
    if config.transfer == 0u {
        let linear = vec3<f32>(
            bt709_eotf(nonlinear.x),
            bt709_eotf(nonlinear.y),
            bt709_eotf(nonlinear.z),
        );
        let mapped = gamut_to_709(linear, config.matrix);
        return vec4<f32>(srgb_encode(mapped.x), srgb_encode(mapped.y), srgb_encode(mapped.z), 1.0);
    }
    var nits: vec3<f32>;
    if config.transfer == 1u {
        nits = vec3<f32>(
            pq_eotf(nonlinear.x),
            pq_eotf(nonlinear.y),
            pq_eotf(nonlinear.z),
        );
    } else {
        nits = hlg_to_nits(nonlinear);
    }
    let mapped = tone_map_rgb(nits, config.matrix);
    return vec4<f32>(srgb_encode(mapped.x), srgb_encode(mapped.y), srgb_encode(mapped.z), 1.0);
}

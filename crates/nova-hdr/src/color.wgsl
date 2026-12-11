// Shared color math for the HDR pipelines. No bindings here: each entry
// module appends its own plane bindings and calls `shade`.

struct Config {
    transfer: u32,         // 0 = SDR (BT.709 OETF), 1 = PQ, 2 = HLG
    matrix: u32,           // 0 = BT.709, 1 = BT.2020
    tone_map: u32,         // 0 = ExpShoulder (legacy), 1 = BT.2390, 2 = Hable, 3 = Reinhard, 4 = Clip
    output_mode: u32,      // 0 = SdrToneMapped (sRGB BT.709), 1 = Hdr10Passthrough (PQ BT.2020)
    source_peak_nits: f32,
    target_peak_nits: f32,
    range: u32,            // 0 = Limited (64..940 / 64..960), 1 = Full (0..1023)
    _pad: u32,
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

// 10-bit YCbCr to non-linear R'G'B' (BT.709 or BT.2020 NCL coefficients).
// Limited range: Y 64..940 (876 codes), Cb/Cr 64..960 (896 codes, +/-0.5 around 512).
// Full range: Y 0..1023, Cb/Cr 0..1023 centered at 512.
fn yuv_to_rgb(yuv: vec3<f32>, matrix: u32, range: u32) -> vec3<f32> {
    var y: f32;
    var cb: f32;
    var cr: f32;
    if range == 1u {
        y = yuv.x / 1023.0;
        cb = (yuv.y - 512.0) / 1023.0;
        cr = (yuv.z - 512.0) / 1023.0;
    } else {
        y = (yuv.x - 64.0) / 876.0;
        cb = (yuv.y - 512.0) / 896.0;
        cr = (yuv.z - 512.0) / 896.0;
    }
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

// SMPTE ST 2084 / BT.2100 PQ inverse EOTF (OETF), cd/m2 -> [0, 1] signal.
fn pq_oetf(nits: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let y = pow(clamp(nits / 10000.0, 0.0, 1.0), m1);
    return pow((c1 + c2 * y) / (1.0 + c3 * y), m2);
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

// Legacy reference-white-anchored exponential shoulder: 0 -> 0, ~0.80 at
// 203 cd/m2 BT.2408 reference white, ~1.0 at 1000 cd/m2 and above.
fn tone_map_exp_shoulder(nits: f32) -> f32 {
    return 1.0 - exp(-8.0 * max(nits, 0.0) / 1000.0);
}

// ITU-R BT.2390 EETF Hermite spline in PQ space.
fn tone_map_bt2390(nits: f32, source_peak: f32, target_peak: f32) -> f32 {
    let l = max(nits, 0.0);
    let dst_peak = max(target_peak, 1.0);
    let src_peak = max(source_peak, dst_peak);
    if src_peak <= dst_peak + 1e-3 {
        return clamp(l / dst_peak, 0.0, 1.0);
    }
    let max_lum = pq_oetf(src_peak);
    let target_lum = pq_oetf(dst_peak);
    let e1 = clamp(pq_oetf(l) / max(max_lum, 1e-6), 0.0, 1.0);
    let max_e2 = target_lum / max(max_lum, 1e-6);
    let ks = max(1.5 * max_e2 - 0.5, 0.0);
    var e2: f32;
    if e1 < ks {
        e2 = e1;
    } else {
        let t = (e1 - ks) / max(1.0 - ks, 1e-6);
        let t2 = t * t;
        let t3 = t2 * t;
        e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * ks
            + (t3 - 2.0 * t2 + t) * (1.0 - ks)
            + (-2.0 * t3 + 3.0 * t2) * max_e2;
    }
    let out_nits = pq_eotf(e2 * max_lum);
    return clamp(out_nits / dst_peak, 0.0, 1.0);
}

// John Hable / Uncharted 2 filmic tone-mapping helper.
fn hable_partial(x: f32) -> f32 {
    let a = 0.15;
    let b = 0.50;
    let c = 0.10;
    let d = 0.20;
    let e = 0.02;
    let f = 0.30;
    return ((x * (a * x + c * b) + d * e) / (x * (a * x + b) + d * f)) - e / f;
}

fn tone_map_hable(nits: f32, source_peak: f32, target_peak: f32) -> f32 {
    let dst_peak = max(target_peak, 1.0);
    let x = max(nits, 0.0) / dst_peak;
    let w = max(source_peak / dst_peak, 1.0);
    return clamp(hable_partial(x) / max(hable_partial(w), 1e-6), 0.0, 1.0);
}

// Extended Reinhard luminance tone-mapping with white point.
fn tone_map_reinhard(nits: f32, source_peak: f32, target_peak: f32) -> f32 {
    let dst_peak = max(target_peak, 1.0);
    let x = max(nits, 0.0) / dst_peak;
    let w = max(source_peak / dst_peak, 1.0);
    let mapped = x * (1.0 + x / (w * w)) / (1.0 + x);
    return clamp(mapped, 0.0, 1.0);
}

// Linear scale + hard clip at target peak luminance.
fn tone_map_clip(nits: f32, target_peak: f32) -> f32 {
    return clamp(max(nits, 0.0) / max(target_peak, 1.0), 0.0, 1.0);
}

fn tone_map_nits(nits: f32, config: Config) -> f32 {
    if config.tone_map == 1u {
        return tone_map_bt2390(nits, config.source_peak_nits, config.target_peak_nits);
    }
    if config.tone_map == 2u {
        return tone_map_hable(nits, config.source_peak_nits, config.target_peak_nits);
    }
    if config.tone_map == 3u {
        return tone_map_reinhard(nits, config.source_peak_nits, config.target_peak_nits);
    }
    if config.tone_map == 4u {
        return tone_map_clip(nits, config.target_peak_nits);
    }
    return tone_map_exp_shoulder(nits);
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

// BT.709 -> BT.2020 linear primaries (ITU-R BT.2087-0).
fn gamut_to_2020(rgb: vec3<f32>, matrix: u32) -> vec3<f32> {
    if matrix == 0u {
        return vec3<f32>(
            0.627404 * rgb.x + 0.329283 * rgb.y + 0.043313 * rgb.z,
            0.069097 * rgb.x + 0.919540 * rgb.y + 0.011362 * rgb.z,
            0.016391 * rgb.x + 0.088013 * rgb.y + 0.895595 * rgb.z,
        );
    }
    return rgb;
}

// Luminance-preserving tone map, then BT.2020 -> BT.709.
fn tone_map_rgb(nits: vec3<f32>, config: Config) -> vec3<f32> {
    let weights = select(
        vec3<f32>(0.2126, 0.7152, 0.0722),
        vec3<f32>(0.2627, 0.6780, 0.0593),
        config.matrix == 1u,
    );
    let lum = max(dot(nits, weights), 0.0);
    let mapped = nits * (tone_map_nits(lum, config) / max(lum, 1e-6));
    return gamut_to_709(mapped, config.matrix);
}

fn srgb_encode(v: f32) -> f32 {
    let x = clamp(v, 0.0, 1.0);
    if x <= 0.0031308 {
        return 12.92 * x;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn shade(yuv: vec3<f32>, config: Config) -> vec4<f32> {
    let nonlinear = yuv_to_rgb(yuv, config.matrix, config.range);

    // HDR10 passthrough: output ST.2084 PQ-encoded BT.2020 (for Rgb10a2Unorm / DXGI HDR10).
    if config.output_mode == 1u {
        if config.transfer == 1u && config.matrix == 1u {
            return vec4<f32>(clamp(nonlinear, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
        }
        var nits: vec3<f32>;
        if config.transfer == 0u {
            let sdr_white = max(config.target_peak_nits, 80.0);
            nits = vec3<f32>(
                bt709_eotf(nonlinear.x),
                bt709_eotf(nonlinear.y),
                bt709_eotf(nonlinear.z),
            ) * sdr_white;
        } else if config.transfer == 1u {
            nits = vec3<f32>(
                pq_eotf(nonlinear.x),
                pq_eotf(nonlinear.y),
                pq_eotf(nonlinear.z),
            );
        } else {
            nits = hlg_to_nits(nonlinear);
        }
        let bt2020 = max(gamut_to_2020(nits, config.matrix), vec3<f32>(0.0));
        return vec4<f32>(pq_oetf(bt2020.x), pq_oetf(bt2020.y), pq_oetf(bt2020.z), 1.0);
    }

    // SDR tone-mapped output (sRGB-encoded BT.709).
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
    let mapped = tone_map_rgb(nits, config);
    return vec4<f32>(srgb_encode(mapped.x), srgb_encode(mapped.y), srgb_encode(mapped.z), 1.0);
}

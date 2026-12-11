// Unified NV12 (8-bit R8Unorm/Rg8Unorm) and P010 (10-bit R16Unorm/Rg16Unorm)
// to RGBA8 compute shader with exact visible crop bounds and BT.601 / BT.709 /
// BT.2020 + SDR / PQ / HLG colorimetry.
//
// Coordinates are strictly clamped to [0..display_width, 0..display_height] so
// 64-pixel alignment padding pixels never bleed into the visible output.

struct Params {
    display_width: u32,
    display_height: u32,
    coded_width: u32,
    coded_height: u32,
    pixel_format: u32, // 0 = NV12, 1 = P010
    color_space: u32,  // 0 = BT.709, 1 = BT.2020, 2 = BT.601
    transfer: u32,     // 0 = SDR, 1 = PQ (ST 2084), 2 = HLG (BT.2100)
    color_range: u32,  // 0 = Limited, 1 = Full
};

@group(0) @binding(0) var luma_tex: texture_2d<f32>;
@group(0) @binding(1) var chroma_tex: texture_2d<f32>;
@group(0) @binding(2) var out_tex: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(3) var<uniform> params: Params;

// Convert normalized UNORM plane samples to normalized Y (0..1) and Cb/Cr (-0.5..0.5).
fn decode_yuv_codes(raw_y: f32, raw_u: f32, raw_v: f32) -> vec3<f32> {
    if (params.pixel_format == 1u) {
        // P010 stores 10 active bits in the MSB of u16 (sample_10 << 6).
        // R16Unorm/Rg16Unorm divides by 65535.0; multiplying by 65535.0 / 64.0
        // recovers the exact 10-bit code value in 0..=1023.
        let scale = 65535.0 / 64.0;
        let y10 = raw_y * scale;
        let u10 = raw_u * scale;
        let v10 = raw_v * scale;
        if (params.color_range == 1u) {
            return vec3<f32>(
                y10 / 1023.0,
                (u10 - 512.0) / 1023.0,
                (v10 - 512.0) / 1023.0,
            );
        }
        // 10-bit narrow range: Y 64..940 (876), Cb/Cr 64..960 (896 around 512).
        return vec3<f32>(
            (y10 - 64.0) / 876.0,
            (u10 - 512.0) / 896.0,
            (v10 - 512.0) / 896.0,
        );
    }

    // NV12: 8-bit R8Unorm/Rg8Unorm.
    let y8 = raw_y * 255.0;
    let u8 = raw_u * 255.0;
    let v8 = raw_v * 255.0;
    if (params.color_range == 1u) {
        return vec3<f32>(
            y8 / 255.0,
            (u8 - 128.0) / 255.0,
            (v8 - 128.0) / 255.0,
        );
    }
    // 8-bit narrow range: Y 16..235 (219), Cb/Cr 16..240 (224 around 128).
    return vec3<f32>(
        (y8 - 16.0) / 219.0,
        (u8 - 128.0) / 224.0,
        (v8 - 128.0) / 224.0,
    );
}

fn yuv_matrix_to_rgb(yuv: vec3<f32>) -> vec3<f32> {
    let y = yuv.x;
    let cb = yuv.y;
    let cr = yuv.z;
    if (params.color_space == 1u) {
        // ITU-R BT.2020 NCL
        return vec3<f32>(
            y + 1.4746 * cr,
            y - 0.16455 * cb - 0.57135 * cr,
            y + 1.8814 * cb,
        );
    }
    if (params.color_space == 2u) {
        // ITU-R BT.601
        return vec3<f32>(
            y + 1.4020 * cr,
            y - 0.344136 * cb - 0.714136 * cr,
            y + 1.7720 * cb,
        );
    }
    // ITU-R BT.709
    return vec3<f32>(
        y + 1.5748 * cr,
        y - 0.1873 * cb - 0.4681 * cr,
        y + 1.8556 * cb,
    );
}

// SMPTE ST 2084 / ITU-R BT.2100 PQ EOTF, returning linear luminance in cd/m2.
fn pq_eotf(e: f32) -> f32 {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let p = pow(clamp(e, 0.0, 1.0), 1.0 / m2);
    return 10000.0 * pow(max(p - c1, 0.0) / (c2 - c3 * p), 1.0 / m1);
}

// ITU-R BT.2100 HLG inverse OETF.
fn hlg_inverse_oetf(signal: f32) -> f32 {
    let e = clamp(signal, 0.0, 1.0);
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    if (e <= 0.5) {
        return e * e / 3.0;
    }
    return (exp((e - c) / a) + b) / 12.0;
}

// ITU-R BT.2100 HLG OOTF at 1000 cd/m2 nominal peak.
fn hlg_to_nits(rgb: vec3<f32>) -> vec3<f32> {
    let scene = vec3<f32>(
        hlg_inverse_oetf(rgb.x),
        hlg_inverse_oetf(rgb.y),
        hlg_inverse_oetf(rgb.z),
    );
    let lum = dot(scene, vec3<f32>(0.2627, 0.6780, 0.0593));
    return scene * (1000.0 * pow(max(lum, 0.0), 0.2));
}

// Reference-white-anchored exponential shoulder matching crates/nova-hdr.
fn tone_map_nits(nits: f32) -> f32 {
    return 1.0 - exp(-8.0 * max(nits, 0.0) / 1000.0);
}

// BT.2020 -> BT.709 linear primaries (ITU-R BT.2407).
fn gamut_to_709(rgb: vec3<f32>) -> vec3<f32> {
    if (params.color_space == 1u) {
        return vec3<f32>(
            1.6605 * rgb.x - 0.5876 * rgb.y - 0.0728 * rgb.z,
            -0.1246 * rgb.x + 1.1329 * rgb.y - 0.0083 * rgb.z,
            -0.0182 * rgb.x - 0.1006 * rgb.y + 1.1187 * rgb.z,
        );
    }
    return rgb;
}

fn srgb_encode(v: f32) -> f32 {
    let x = clamp(v, 0.0, 1.0);
    if (x <= 0.0031308) {
        return 12.92 * x;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn shade_rgb(nonlinear: vec3<f32>) -> vec3<f32> {
    if (params.transfer == 0u) {
        return clamp(nonlinear, vec3<f32>(0.0), vec3<f32>(1.0));
    }
    var nits: vec3<f32>;
    if (params.transfer == 1u) {
        nits = vec3<f32>(
            pq_eotf(nonlinear.x),
            pq_eotf(nonlinear.y),
            pq_eotf(nonlinear.z),
        );
    } else {
        nits = hlg_to_nits(nonlinear);
    }
    let weights = select(
        vec3<f32>(0.2126, 0.7152, 0.0722),
        vec3<f32>(0.2627, 0.6780, 0.0593),
        params.color_space == 1u,
    );
    let lum = max(dot(nits, weights), 0.0);
    let mapped = nits * (tone_map_nits(lum) / max(lum, 1e-6));
    let bt709 = gamut_to_709(mapped);
    return vec3<f32>(
        srgb_encode(bt709.x),
        srgb_encode(bt709.y),
        srgb_encode(bt709.z),
    );
}

@compute @workgroup_size(8, 8)
fn yuv_to_rgba(@builtin(global_invocation_id) id: vec3<u32>) {
    let out_dims = textureDimensions(out_tex);
    let visible = min(
        vec2<u32>(params.display_width, params.display_height),
        min(textureDimensions(luma_tex), out_dims),
    );
    if (id.x >= visible.x || id.y >= visible.y) {
        return;
    }
    let chroma_visible = min(
        textureDimensions(chroma_tex),
        (visible + vec2<u32>(1u, 1u)) / 2u,
    );
    let chroma_coord = min(id.xy / 2u, chroma_visible - vec2<u32>(1u, 1u));
    let y = textureLoad(luma_tex, vec2<i32>(id.xy), 0).r;
    let uv = textureLoad(chroma_tex, vec2<i32>(chroma_coord), 0).rg;
    let yuv = decode_yuv_codes(y, uv.x, uv.y);
    let rgb = shade_rgb(yuv_matrix_to_rgb(yuv));
    textureStore(out_tex, vec2<i32>(id.xy), vec4<f32>(rgb, 1.0));
}

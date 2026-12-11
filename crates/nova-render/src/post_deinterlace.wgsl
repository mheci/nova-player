// Broadcast / DVD / Blu-ray Bob & Weave deinterlace post-processing pass.
//
// Mode uniform values:
//   0 = Off (exact pass-through)
//   1 = BobTopField (keep even scanlines, vertically interpolate odd scanlines)
//   2 = BobBottomField (keep odd scanlines, vertically interpolate even scanlines)
//   3 = Weave (combine both fields without vertical interpolation)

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

struct DeinterlaceParams {
    mode: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;
@group(0) @binding(2) var<uniform> params: DeinterlaceParams;

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let dims = vec2<i32>(textureDimensions(src_tex, 0));
    let max_coord = max(dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let coord = clamp(vec2<i32>(in.uv * vec2<f32>(dims)), vec2<i32>(0, 0), max_coord);

    // Off (0) or Weave (3): preserve both fields directly.
    if (params.mode == 0u || params.mode == 3u || dims.y <= 1) {
        return textureLoad(src_tex, coord, 0);
    }

    let is_odd = (coord.y & 1) != 0;

    // BobTopField (1): keep even scanlines; interpolate odd scanlines from adjacent even rows.
    if (params.mode == 1u) {
        if (!is_odd) {
            return textureLoad(src_tex, coord, 0);
        }
        let max_even = max((dims.y - 1) & (~1), 0);
        let y_above = clamp(coord.y - 1, 0, max_even);
        let y_below = clamp(coord.y + 1, 0, max_even);
        let top = textureLoad(src_tex, vec2<i32>(coord.x, y_above), 0);
        let bot = textureLoad(src_tex, vec2<i32>(coord.x, y_below), 0);
        return 0.5 * (top + bot);
    }

    // BobBottomField (2): keep odd scanlines; interpolate even scanlines from adjacent odd rows.
    if (params.mode == 2u) {
        if (is_odd) {
            return textureLoad(src_tex, coord, 0);
        }
        let min_odd = min(1, max_coord.y);
        let max_odd = select(max(dims.y - 2, min_odd), dims.y - 1, ((dims.y - 1) & 1) != 0);
        let y_above = clamp(coord.y - 1, min_odd, max_odd);
        let y_below = clamp(coord.y + 1, min_odd, max_odd);
        let top = textureLoad(src_tex, vec2<i32>(coord.x, y_above), 0);
        let bot = textureLoad(src_tex, vec2<i32>(coord.x, y_below), 0);
        return 0.5 * (top + bot);
    }

    return textureLoad(src_tex, coord, 0);
}

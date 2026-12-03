// BT.709 limited-range YUV420p -> RGB on the GPU. The three R8 planes are
// uploaded with their decoder strides; the sampler scales them, so no CPU
// conversion, scaling or readback ever touches a frame.

struct VsOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(0) @binding(0) var y_plane: texture_2d<f32>;
@group(0) @binding(1) var u_plane: texture_2d<f32>;
@group(0) @binding(2) var v_plane: texture_2d<f32>;
@group(0) @binding(3) var plane_sampler: sampler;
// xy = top-left, zw = bottom-right in NDC. Aspect-fit letterbox.
@group(0) @binding(4) var<uniform> video_rect: vec4<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VsOut {
    var corners = array<vec2<f32>, 4>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(1.0, 1.0),
    );
    let corner = corners[index];
    let unit = corner * 0.5 + vec2<f32>(0.5, 0.5);

    var out: VsOut;
    out.position = vec4<f32>(mix(video_rect.xy, video_rect.zw, unit), 0.0, 1.0);
    // Plane row 0 is the top of the frame; NDC +y is the top of the target.
    out.uv = vec2<f32>(unit.x, 1.0 - unit.y);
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
    let y = textureSample(y_plane, plane_sampler, input.uv).r;
    let u = textureSample(u_plane, plane_sampler, input.uv).r;
    let v = textureSample(v_plane, plane_sampler, input.uv).r;
    let rgb = clamp(yuv_to_rgb(y, u, v), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(rgb, 1.0);
}

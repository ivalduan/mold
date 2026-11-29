// mold-render present: the accumulation buffer (display-referred linear RGB)
// to the output target.

struct FullScreen {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn fullscreen_vs(@builtin(vertex_index) vertex: u32) -> FullScreen {
    let uv = vec2<f32>(f32((vertex << 1u) & 2u), f32(vertex & 2u));
    return FullScreen(vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0));
}

@group(0) @binding(0) var accumulated: texture_2d<f32>;

// For an sRGB output, the hardware encodes.
@fragment
fn present_fs(in: FullScreen) -> @location(0) vec4<f32> {
    return vec4<f32>(textureLoad(accumulated, vec2<i32>(in.clip.xy), 0).rgb, 1.0);
}

fn encode_srgb(c: vec3<f32>) -> vec3<f32> {
    let low = c * 12.92;
    let high = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(high, low, c <= vec3<f32>(0.0031308));
}

// For a linear (non-sRGB) output, encode here.
@fragment
fn present_encode_fs(in: FullScreen) -> @location(0) vec4<f32> {
    let c = textureLoad(accumulated, vec2<i32>(in.clip.xy), 0).rgb;
    return vec4<f32>(encode_srgb(clamp(c, vec3<f32>(0.0), vec3<f32>(1.0))), 1.0);
}

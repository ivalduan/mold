// mold-render shading: the full-screen pass after the geometry passes.
// Compiled after `lighting.wgsl`, which holds how a point is lit.
//
// `light_fs` reads the G-buffer (depth, normal, albedo) and lights each
// pixel, draws silhouettes at depth jumps, fades the back of the scene into
// the background, composites the transparent surfaces over it (weighted
// blended order-independent transparency: their weighted colour sum and
// the product of their transparencies), and blends the result into the
// accumulation buffer: still views converge over jittered samples to an
// antialiased image.
//
// `present.wgsl` then copies the accumulation buffer to the output.

@group(0) @binding(0) var<uniform> shading: Shading;
@group(0) @binding(1) var<uniform> sky: Sky;
@group(0) @binding(2) var depth_tex: texture_depth_2d;
@group(0) @binding(3) var normal_tex: texture_2d<f32>;
@group(0) @binding(4) var albedo_tex: texture_2d<f32>;
@group(0) @binding(5) var previous: texture_2d<f32>;
@group(0) @binding(6) var sky_maps: texture_depth_2d_array;
@group(0) @binding(7) var key_map: texture_depth_2d;
@group(0) @binding(8) var shadow_sampler: sampler_comparison;
// Transparent surfaces: Σ w·α·colour, Σ w·α; and Π (1 − α).
@group(0) @binding(9) var transparent_sum: texture_2d<f32>;
@group(0) @binding(10) var transparent_reveal: texture_2d<f32>;

struct FullScreen {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn fullscreen_vs(@builtin(vertex_index) vertex: u32) -> FullScreen {
    let uv = vec2<f32>(f32((vertex << 1u) & 2u), f32(vertex & 2u));
    return FullScreen(vec4<f32>(uv * 2.0 - 1.0, 0.0, 1.0));
}

fn view_position(px: vec2<f32>, depth: f32) -> vec3<f32> {
    let ndc = vec2<f32>(
        2.0 * px.x / shading.viewport.x - 1.0,
        1.0 - 2.0 * px.y / shading.viewport.y,
    );
    let p = shading.inv_proj * vec4<f32>(ndc, depth, 1.0);
    return p.xyz / p.w;
}

const FAR: f32 = 1e30;

// Distance in front of the eye of what pixel `p` shows; FAR for background.
fn view_distance(p: vec2<i32>) -> f32 {
    let size = vec2<i32>(shading.viewport.xy);
    let q = clamp(p, vec2<i32>(0), size - 1);
    let d = textureLoad(depth_tex, q, 0);
    if (d <= 0.0) {
        return FAR;
    }
    return -view_position(vec2<f32>(q) + 0.5, d).z;
}

fn shade(px: vec2<i32>, position: vec3<f32>) -> vec3<f32> {
    let n = normalize(textureLoad(normal_tex, px, 0).xyz);
    let albedo = textureLoad(albedo_tex, px, 0).rgb;
    return shade_point(n, albedo, position, px);
}

@fragment
fn light_fs(in: FullScreen) -> @location(0) vec4<f32> {
    let px = vec2<i32>(in.clip.xy);
    let depth = textureLoad(depth_tex, px, 0);
    let background = shading.background.rgb;

    var distance = FAR;
    var position = vec3<f32>(0.0);
    if (depth > 0.0) {
        position = view_position(in.clip.xy, depth);
        distance = -position.z;
    }

    // Silhouettes: a neighbour much nearer than this pixel puts it on the far
    // side of an edge, drawn in the outline colour at the nearer depth.
    var edge = 0.0;
    var edge_distance = distance;
    let radius = shading.fog_outline.z;
    if (radius > 0.0) {
        let r = max(1, i32(round(radius)));
        let rd = max(1, i32(round(radius * 0.7071)));
        let offsets = array<vec2<i32>, 8>(
            vec2<i32>(r, 0), vec2<i32>(-r, 0), vec2<i32>(0, r), vec2<i32>(0, -r),
            vec2<i32>(rd, rd), vec2<i32>(-rd, rd), vec2<i32>(rd, -rd), vec2<i32>(-rd, -rd),
        );
        var nearest = FAR;
        for (var i = 0u; i < 8u; i++) {
            nearest = min(nearest, view_distance(px + offsets[i]));
        }
        let jump = shading.fog_outline.w;
        if (nearest < FAR && distance - nearest > jump) {
            edge = 1.0;
            edge_distance = nearest;
        }
    }

    var color = background;
    if (depth > 0.0) {
        color = shade(px, position);
        color = mix(color, background, fog_amount(distance));
    }
    if (edge > 0.0) {
        let outline = mix(vec3<f32>(0.0), background, fog_amount(edge_distance));
        color = mix(color, outline, edge);
    }

    // Transparent surfaces in front of it, already lit.
    if (shading.frame.x > 0.5) {
        let reveal = textureLoad(transparent_reveal, px, 0).r;
        if (reveal < 1.0) {
            let sum = textureLoad(transparent_sum, px, 0);
            let average = sum.rgb / max(sum.a, 1e-5);
            color = color * reveal + average * (1.0 - reveal);
        }
    }

    let weight = shading.viewport.z;
    let before = textureLoad(previous, px, 0).rgb;
    return vec4<f32>(mix(before, color, weight), 1.0);
}

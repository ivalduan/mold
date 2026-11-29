// mold-render shading: the full-screen passes after the geometry pass.
//
// `light_fs` reads the G-buffer (depth, normal, albedo) and lights each
// pixel: ambient light from the sky, occluded per direction by baked shadow
// maps; a key light (optionally shadowed) and a fill light; Blinn-Phong
// specular. It then tone-maps (Khronos PBR Neutral, which keeps base colours
// faithful), draws silhouettes at depth jumps, fades the back of the scene
// into the background, and blends the result into the accumulation buffer:
// still views converge over jittered samples to an antialiased image.
//
// `present.wgsl` then copies the accumulation buffer to the output.

struct Shading {
    inv_proj: mat4x4<f32>,
    // View → world.
    inv_view: mat4x4<f32>,
    // World → key-light clip space.
    key_matrix: mat4x4<f32>,
    // View space, towards the light; w: intensity.
    key_dir: vec4<f32>,
    fill_dir: vec4<f32>,
    // x: ambient, y: specular, z: shininess, w: occlusion exponent.
    terms: vec4<f32>,
    // x: occlusion directions baked, y: normal offset (Å), z: depth bias,
    // w: flat (1 = colour × occlusion only).
    occlusion: vec4<f32>,
    // x: key shadows on, y: normal offset (Å), z: depth bias.
    key_shadow: vec4<f32>,
    // Linear RGB; w: fog strength.
    background: vec4<f32>,
    // x: fog start, y: fog end (view distance, Å); z: outline radius (px),
    // w: outline depth jump (Å).
    fog_outline: vec4<f32>,
    // x, y: size; z: blend weight of this sample; w: 1 if orthographic.
    viewport: vec4<f32>,
    // x: accumulation sample (0: no jitter), y: occlusion penumbra radius (Å).
    jitter: vec4<f32>,
};

struct Sky {
    // World space, towards the sky.
    dirs: array<vec4<f32>, 64>,
    // World → the direction's shadow clip space.
    matrices: array<mat4x4<f32>, 64>,
};

@group(0) @binding(0) var<uniform> shading: Shading;
@group(0) @binding(1) var<uniform> sky: Sky;
@group(0) @binding(2) var depth_tex: texture_depth_2d;
@group(0) @binding(3) var normal_tex: texture_2d<f32>;
@group(0) @binding(4) var albedo_tex: texture_2d<f32>;
@group(0) @binding(5) var previous: texture_2d<f32>;
@group(0) @binding(6) var sky_maps: texture_depth_2d_array;
@group(0) @binding(7) var key_map: texture_depth_2d;
@group(0) @binding(8) var shadow_sampler: sampler_comparison;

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

fn shadow_uv(clip: vec4<f32>) -> vec2<f32> {
    return vec2<f32>(clip.x * 0.5 + 0.5, 0.5 - clip.y * 0.5);
}

// Cosine-weighted fraction of the sky that reaches `p`.
// A hash of three integers to [0, 1)² (PCG).
fn random2(a: u32, b: u32, c: u32) -> vec2<f32> {
    var x = a * 747796405u + b * 2891336453u + c * 277803737u + 1u;
    x = ((x >> ((x >> 28u) + 4u)) ^ x) * 277803737u;
    x = (x >> 22u) ^ x;
    var y = x * 747796405u + 2891336453u;
    y = ((y >> ((y >> 28u) + 4u)) ^ y) * 277803737u;
    y = (y >> 22u) ^ y;
    return vec2<f32>(f32(x >> 8u), f32(y >> 8u)) / 16777216.0;
}

// The fraction of the sky `p` (world space, normal `n`) sees. Each baked
// direction stands for a cone of the sky, so after the first accumulation
// sample every lookup moves by a random offset across its direction (up to
// the penumbra radius, different per pixel, direction and sample): the
// accumulated picture has soft shadow edges instead of 64 hard ones, which
// flat surfaces (cartoon ribbons) would show as blotches.
fn occlusion(p: vec3<f32>, n: vec3<f32>, px: vec2<i32>) -> f32 {
    let count = u32(shading.occlusion.x);
    let q = p + n * shading.occlusion.y;
    let sample = u32(shading.jitter.x);
    let radius = shading.jitter.y;
    var lit = 0.0;
    var total = 0.0;
    for (var i = 0u; i < count; i++) {
        let dir = sky.dirs[i].xyz;
        let w = dot(n, dir);
        if (w <= 0.0) {
            continue;
        }
        var at = q;
        if (sample > 0u) {
            let r = random2(u32(px.x) + (u32(px.y) << 16u), sample, i);
            let disk = sqrt(r.x) * radius * vec2<f32>(cos(r.y * 6.2831853), sin(r.y * 6.2831853));
            var u = cross(dir, vec3<f32>(0.0, 1.0, 0.0));
            if (length(u) < 1e-3) {
                u = cross(dir, vec3<f32>(1.0, 0.0, 0.0));
            }
            u = normalize(u);
            let v = cross(dir, u);
            at = q + u * disk.x + v * disk.y;
        }
        let clip = sky.matrices[i] * vec4<f32>(at, 1.0);
        let s = textureSampleCompareLevel(
            sky_maps, shadow_sampler, shadow_uv(clip), i, clip.z + shading.occlusion.z,
        );
        lit += w * s;
        total += w;
    }
    if (total <= 0.0) {
        return 1.0;
    }
    return lit / total;
}

fn key_visibility(p: vec3<f32>, n: vec3<f32>) -> f32 {
    if (shading.key_shadow.x < 0.5) {
        return 1.0;
    }
    let q = p + n * shading.key_shadow.y;
    let clip = shading.key_matrix * vec4<f32>(q, 1.0);
    return textureSampleCompareLevel(
        key_map, shadow_sampler, shadow_uv(clip), clip.z + shading.key_shadow.z,
    );
}

// Khronos PBR Neutral: identity below ~0.76, smooth compression above.
fn tone_map(color_in: vec3<f32>) -> vec3<f32> {
    let start = 0.8 - 0.04;
    let desaturation = 0.15;
    var color = color_in;
    let x = min(color.r, min(color.g, color.b));
    var offset = 0.04;
    if (x < 0.08) {
        offset = x - 6.25 * x * x;
    }
    color -= offset;
    let peak = max(color.r, max(color.g, color.b));
    if (peak < start) {
        return color;
    }
    let d = 1.0 - start;
    let new_peak = 1.0 - d * d / (peak + d - start);
    color *= new_peak / peak;
    let g = 1.0 - 1.0 / (desaturation * (peak - new_peak) + 1.0);
    return mix(color, vec3<f32>(new_peak), g);
}

fn shade(px: vec2<i32>, position: vec3<f32>) -> vec3<f32> {
    let n = normalize(textureLoad(normal_tex, px, 0).xyz);
    let albedo = textureLoad(albedo_tex, px, 0).rgb;
    let world = (shading.inv_view * vec4<f32>(position, 1.0)).xyz;
    let world_n = normalize((shading.inv_view * vec4<f32>(n, 0.0)).xyz);

    var ao = 1.0;
    if (shading.occlusion.x > 0.0) {
        ao = pow(occlusion(world, world_n, px), shading.terms.w);
    }
    var v = vec3<f32>(0.0, 0.0, 1.0);
    if (shading.viewport.w < 0.5) {
        v = -normalize(position);
    }
    let key = shading.key_dir.xyz;
    let n_dot_l = max(dot(n, key), 0.0);
    var shadow = 1.0;
    if (n_dot_l > 0.0) {
        shadow = key_visibility(world, world_n);
    }
    let diffuse = shading.key_dir.w * n_dot_l * shadow
        + shading.fill_dir.w * max(dot(n, shading.fill_dir.xyz), 0.0);
    let h = normalize(key + v);
    var specular = 0.0;
    if (n_dot_l > 0.0) {
        specular = shading.terms.y * pow(max(dot(n, h), 0.0), shading.terms.z) * shadow;
    }
    let lit = albedo * (shading.terms.x * ao + diffuse) + vec3<f32>(specular * (0.5 + 0.5 * ao));
    let flat_lit = albedo * shading.terms.x * ao;
    return tone_map(mix(lit, flat_lit, shading.occlusion.w));
}

fn fog_amount(distance: f32) -> f32 {
    return shading.background.w
        * smoothstep(shading.fog_outline.x, shading.fog_outline.y, distance);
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

    let weight = shading.viewport.z;
    let before = textureLoad(previous, px, 0).rgb;
    return vec4<f32>(mix(before, color, weight), 1.0);
}

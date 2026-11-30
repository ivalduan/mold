// mold-render lighting: how a visible point is lit, shared by the deferred
// lighting pass (`shading.wgsl`, from the G-buffer) and the transparent
// surfaces (`surface.wgsl`, lit as they are drawn). Ambient light from the
// sky, occluded per direction by the baked shadow maps; a key light
// (optionally shadowed) and a fill light; Blinn-Phong specular; Khronos PBR
// Neutral tone mapping; depth cueing.
//
// Declares no bindings: each shader that includes it binds `shading`,
// `sky`, `sky_maps`, `key_map` and `shadow_sampler` itself.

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
    // x: key shadows on, y: normal offset (Å), z: depth bias, w: penumbra
    // radius (Å).
    key_shadow: vec4<f32>,
    // Linear RGB; w: fog strength.
    background: vec4<f32>,
    // x: fog start, y: fog end (view distance, Å); z: outline radius (px),
    // w: outline depth jump (Å).
    fog_outline: vec4<f32>,
    // x, y: size; z: blend weight of this sample; w: 1 if orthographic.
    viewport: vec4<f32>,
    // x: accumulation sample (0: no jitter), y: occlusion penumbra radius
    // (Å), zw: this sample's point of the Halton sequence (bases 2, 3).
    jitter: vec4<f32>,
    // x: 1 if transparent surfaces were drawn this frame.
    frame: vec4<f32>,
};

struct Sky {
    // World space, towards the sky.
    dirs: array<vec4<f32>, 64>,
    // World → the direction's shadow clip space.
    matrices: array<mat4x4<f32>, 64>,
};

fn shadow_uv(clip: vec4<f32>) -> vec2<f32> {
    return vec2<f32>(clip.x * 0.5 + 0.5, 0.5 - clip.y * 0.5);
}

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

// `q` moved by an offset of up to `radius` across direction `dir`: over the
// accumulation samples the offsets follow the Halton sequence (evenly
// spread, so the average converges quickly), shifted by a random amount
// per pixel and `stream` (no pattern across pixels or directions). Unmoved
// on the first sample (0), so that one is deterministic.
fn jitter_across(q: vec3<f32>, dir: vec3<f32>, px: vec2<i32>, stream: u32, radius: f32) -> vec3<f32> {
    let sample = u32(shading.jitter.x);
    if (sample == 0u || radius <= 0.0) {
        return q;
    }
    let shift = random2(u32(px.x) + (u32(px.y) << 16u), stream, 0u);
    let r = fract(shading.jitter.zw + shift);
    let disk = sqrt(r.x) * radius * vec2<f32>(cos(r.y * 6.2831853), sin(r.y * 6.2831853));
    var u = cross(dir, vec3<f32>(0.0, 1.0, 0.0));
    if (length(u) < 1e-3) {
        u = cross(dir, vec3<f32>(1.0, 0.0, 0.0));
    }
    u = normalize(u);
    let v = cross(dir, u);
    return q + u * disk.x + v * disk.y;
}

// The cosine-weighted fraction of the sky `p` (world space, normal `n`)
// sees. Each baked direction stands for a cone of the sky, so after the
// first accumulation sample every lookup moves by a random offset across
// its direction (up to the penumbra radius, different per pixel, direction
// and sample): the accumulated picture has soft shadow edges instead of 64
// hard ones, which flat surfaces (cartoon ribbons) would show as blotches.
fn occlusion(p: vec3<f32>, n: vec3<f32>, px: vec2<i32>) -> f32 {
    let count = u32(shading.occlusion.x);
    let q = p + n * shading.occlusion.y;
    var lit = 0.0;
    var total = 0.0;
    for (var i = 0u; i < count; i++) {
        let dir = sky.dirs[i].xyz;
        let w = dot(n, dir);
        if (w <= 0.0) {
            continue;
        }
        let at = jitter_across(q, dir, px, i, shading.jitter.y);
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

// How much of the key light reaches `p` (world space, normal `n`). Like
// the occlusion, the lookup moves across the light's direction on later
// accumulation samples: an area light's soft shadow edge, which also hides
// the shadow map's texels on large smooth surfaces.
fn key_visibility(p: vec3<f32>, n: vec3<f32>, px: vec2<i32>) -> f32 {
    if (shading.key_shadow.x < 0.5) {
        return 1.0;
    }
    let dir = normalize((shading.inv_view * vec4<f32>(shading.key_dir.xyz, 0.0)).xyz);
    let q = jitter_across(p + n * shading.key_shadow.y, dir, px, 64u, shading.key_shadow.w);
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

// The lit, tone-mapped colour of a point at view-space `position` with
// view-space unit normal `n` and linear `albedo`, drawn at pixel `px`.
fn shade_point(n: vec3<f32>, albedo: vec3<f32>, position: vec3<f32>, px: vec2<i32>) -> vec3<f32> {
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
        shadow = key_visibility(world, world_n, px);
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

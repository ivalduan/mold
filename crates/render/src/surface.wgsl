// mold-render surfaces: the solvent-excluded surface as an indexed triangle
// mesh (computed on the CPU, `surface.rs`). Compiled after `lighting.wgsl`.
//
// Each vertex is stored as an offset from its atom, so it is drawn at the
// atom's current position plus the offset: the surface follows the atoms
// (exactly for translations, closely for small motions).
//
// - `surface_fs`: opaque, into the G-buffer like the impostors and the
//   cartoon (occlusion, shadows, silhouettes and picking for free).
// - `surface_transparent_fs`: transparent, lit here (the G-buffer holds what
//   is behind it) and written for weighted blended order-independent
//   transparency (McGuire & Bavoil 2013): a weighted sum of premultiplied
//   colours and the product of transparencies, composited by `light_fs`.
//   Only the side facing the eye is drawn, more opaque at grazing angles,
//   and a patch (a pocket's surface) fades out towards its edge.
// - The shadow passes draw opaque surfaces depth-only with `surface_vs`.

struct Globals {
    view: mat4x4<f32>,
    proj: mat4x4<f32>,
    inv_proj: mat4x4<f32>,
    // x, y: viewport size in pixels; z: 1 for an orthographic projection.
    viewport: vec4<f32>,
    reserved: vec4<f32>,
    // x: selected atom index + 1, or 0.
    selected: vec4<u32>,
    highlight: vec4<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;

// The layer's bind group as the impostors see it; a surface layer binds its
// vertices at 4.
@group(1) @binding(0) var<storage, read> positions: array<f32>;
@group(1) @binding(2) var<storage, read> layer_atoms: array<u32>;
@group(1) @binding(3) var<storage, read> layer_colors: array<u32>;
// Two per vertex: [offset x, y, z (f32 bits), layer-local atom],
// [normal x, y, z, fade (f32 bits)]. Fade: 0 at a patch's edge, 1 inside.
@group(1) @binding(4) var<storage, read> vertices: array<vec4<u32>>;

struct Layer {
    radii: vec4<f32>,
    // x: opacity.
    material: vec4<f32>,
};
@group(1) @binding(5) var<uniform> layer: Layer;

// Transparent surfaces only: what lighting needs (see `lighting.wgsl`).
@group(2) @binding(0) var<uniform> shading: Shading;
@group(2) @binding(1) var<uniform> sky: Sky;
@group(2) @binding(6) var sky_maps: texture_depth_2d_array;
@group(2) @binding(7) var key_map: texture_depth_2d;
@group(2) @binding(8) var shadow_sampler: sampler_comparison;

struct SurfaceOut {
    @builtin(position) clip: vec4<f32>,
    // View space.
    @location(0) normal: vec3<f32>,
    // Linear.
    @location(1) color: vec3<f32>,
    @location(2) view_position: vec3<f32>,
    @location(3) @interpolate(flat) atom: u32,
    @location(4) fade: f32,
};

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

@vertex
fn surface_vs(@builtin(vertex_index) vertex: u32) -> SurfaceOut {
    let a = vertices[2u * vertex];
    let b = vertices[2u * vertex + 1u];
    let atom = layer_atoms[a.w];
    let i = atom * 3u;
    let world = vec3<f32>(positions[i], positions[i + 1u], positions[i + 2u])
        + bitcast<vec3<f32>>(a.xyz);
    let view = globals.view * vec4<f32>(world, 1.0);
    var color = srgb_to_linear(unpack4x8unorm(layer_colors[a.w]).rgb);
    if (atom + 1u == globals.selected.x) {
        color = globals.highlight.rgb;
    }
    var out: SurfaceOut;
    out.clip = globals.proj * view;
    out.normal = (globals.view * vec4<f32>(bitcast<vec3<f32>>(b.xyz), 0.0)).xyz;
    out.color = color;
    out.view_position = view.xyz;
    out.atom = atom;
    out.fade = bitcast<f32>(b.w);
    return out;
}

// View space, from the point towards the eye.
fn towards_eye(view_position: vec3<f32>) -> vec3<f32> {
    if (globals.viewport.z > 0.5) {
        return vec3<f32>(0.0, 0.0, 1.0);
    }
    return -normalize(view_position);
}

// Whether the fragment is on the far side of the surface: its outward
// (shading) normal is on the other side of its triangle from the eye. The
// triangle's own plane decides, not the interpolated normal, which can
// lean away from the eye on the near side near a silhouette.
fn is_back_face(n: vec3<f32>, view_position: vec3<f32>, eye: vec3<f32>) -> bool {
    var face = cross(dpdx(view_position), dpdy(view_position));
    if (dot(face, eye) < 0.0) {
        face = -face;
    }
    return dot(n, face) < 0.0;
}

struct GBufferOut {
    @location(0) normal: vec4<f32>,
    @location(1) albedo: vec4<f32>,
    @location(2) id: u32,
};

@fragment
fn surface_fs(in: SurfaceOut) -> GBufferOut {
    var n = normalize(in.normal);
    // A patch (a pocket's surface) seen from behind: light the side seen.
    if (is_back_face(n, in.view_position, towards_eye(in.view_position))) {
        n = -n;
    }
    var out: GBufferOut;
    out.normal = vec4<f32>(n, 1.0);
    out.albedo = vec4<f32>(in.color, 1.0);
    out.id = in.atom + 1u;
    return out;
}

struct TransparentOut {
    // Σ w·α·colour, Σ w·α (added).
    @location(0) sum: vec4<f32>,
    // α (the target keeps Π (1 − α)).
    @location(1) reveal: f32,
};

// How much more opaque a transparent surface is where seen edge-on, which
// outlines its shape.
const RIM: f32 = 0.6;

@fragment
fn surface_transparent_fs(in: SurfaceOut) -> TransparentOut {
    let n = normalize(in.normal);
    let eye = towards_eye(in.view_position);
    if (is_back_face(n, in.view_position, eye)) {
        discard;
    }
    let facing = clamp(dot(n, eye), 0.0, 1.0);
    let px = vec2<i32>(in.clip.xy);
    let distance = -in.view_position.z;
    var color = shade_point(n, in.color, in.view_position, px);
    color = mix(color, shading.background.rgb, fog_amount(distance));
    let alpha = clamp(mix(layer.material.x, 1.0, RIM * pow(1.0 - facing, 3.0)), 0.0, 1.0)
        * clamp(in.fade, 0.0, 1.0);
    if (alpha <= 0.0) {
        discard;
    }
    // Nearer surfaces weigh more (McGuire & Bavoil's distance weight, in Å).
    let w = alpha * clamp(
        10.0 / (1e-5 + pow(distance / 5.0, 2.0) + pow(distance / 200.0, 6.0)),
        1e-2,
        3e3,
    );
    var out: TransparentOut;
    out.sum = vec4<f32>(color * alpha, alpha) * w;
    out.reveal = alpha;
    return out;
}

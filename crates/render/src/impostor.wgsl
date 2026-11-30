// mold-render impostors: spheres and sticks drawn as two triangles each, with
// the exact surface found per fragment by ray intersection and its depth
// written (reversed Z: 1 at the near plane, 0 at the far one or infinity).
//
// Two kinds of pass use them:
// - the geometry pass writes the G-buffer: view-space normal, albedo, the
//   atom id (global atom index + 1, 0 = nothing) that picking reads back,
//   and depth;
// - the shadow passes (ambient-occlusion directions and the key light)
//   write depth only, through an orthographic camera.
// Rays are built from the inverse projection, so the same code serves
// perspective and orthographic cameras.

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

struct ElementStyle {
    color: vec4<f32>,
    // x: van der Waals radius.
    radius: vec4<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var<uniform> element_table: array<ElementStyle, 256>;

// Group 1 is one layer of the scene: the scene's atoms, and which of them
// the layer draws, in what colour and with what radii.

// The arena's positions as uploaded: [x0, y0, z0, x1, ...].
@group(1) @binding(0) var<storage, read> positions: array<f32>;
// Atomic numbers, one byte per atom, four to a word.
@group(1) @binding(1) var<storage, read> elements: array<u32>;
// The layer's atoms (global indices); a sphere instance is an index here.
@group(1) @binding(2) var<storage, read> layer_atoms: array<u32>;
// Per layer atom: sRGB RGBA8, R in the low byte.
@group(1) @binding(3) var<storage, read> layer_colors: array<u32>;
// Per stick instance: layer-local atoms a and b, a side reference atom
// (global, or 0xffffffff), and the kind (see `stick_kind` in layer.rs).
@group(1) @binding(4) var<storage, read> sticks: array<vec4<u32>>;

struct Layer {
    // x: sphere scale (of the vdW radius), y: minimum sphere radius,
    // z: stick radius.
    radii: vec4<f32>,
    // x: opacity (surfaces only).
    material: vec4<f32>,
};
@group(1) @binding(5) var<uniform> layer: Layer;

const NO_ATOM: u32 = 0xffffffffu;
const STICK_BOND: u32 = 0u;
const STICK_DASH: u32 = 2u;
const STICK_SIDE_AWAY: u32 = 3u;
// The thin sticks that show a bond's order: their radius and distance from
// the bond's axis as multiples of the stick radius, and how much of the bond
// they leave out at each end.
const SIDE_RADIUS: f32 = 0.5;
const SIDE_OFFSET: f32 = 2.4;
const SIDE_INSET: f32 = 0.2;

fn atom_position(atom: u32) -> vec3<f32> {
    let i = atom * 3u;
    return vec3<f32>(positions[i], positions[i + 1u], positions[i + 2u]);
}

fn atom_element(atom: u32) -> u32 {
    return (elements[atom >> 2u] >> ((atom & 3u) * 8u)) & 0xffu;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

// The linear colour of the layer's `local`-th atom, global index `atom`.
fn atom_color(local: u32, atom: u32) -> vec4<f32> {
    if (atom + 1u == globals.selected.x) {
        return globals.highlight;
    }
    let packed = unpack4x8unorm(layer_colors[local]);
    return vec4<f32>(srgb_to_linear(packed.rgb), 1.0);
}

fn is_ortho() -> bool {
    return globals.viewport.z > 0.5;
}

fn depth_of(view_pos: vec3<f32>) -> f32 {
    let clip = globals.proj * vec4<f32>(view_pos, 1.0);
    return clip.z / clip.w;
}

struct Ray {
    origin: vec3<f32>,
    dir: vec3<f32>,
};

// The view-space ray through a fragment, starting on the near plane.
fn frag_ray(frag: vec4<f32>) -> Ray {
    let ndc = vec2<f32>(
        2.0 * frag.x / globals.viewport.x - 1.0,
        1.0 - 2.0 * frag.y / globals.viewport.y,
    );
    let near = globals.inv_proj * vec4<f32>(ndc, 1.0, 1.0);
    let mid = globals.inv_proj * vec4<f32>(ndc, 0.5, 1.0);
    let origin = near.xyz / near.w;
    return Ray(origin, normalize(mid.xyz / mid.w - origin));
}

struct GBufferOut {
    // View-space unit normal.
    @location(0) normal: vec4<f32>,
    // Linear albedo; a: 1 (reserved for material flags).
    @location(1) albedo: vec4<f32>,
    @location(2) id: u32,
    @builtin(frag_depth) depth: f32,
};

struct DepthOut {
    @builtin(frag_depth) depth: f32,
};

// ---- Spheres ---------------------------------------------------------------

struct SphereOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) @interpolate(flat) center: vec3<f32>,
    @location(1) @interpolate(flat) radius: f32,
    @location(2) @interpolate(flat) color: vec4<f32>,
    @location(3) @interpolate(flat) atom: u32,
};

// One instance per atom of the layer: `instance_index` indexes the layer's
// atoms (the draw's first instance is the run's first).
@vertex
fn sphere_vs(@builtin(vertex_index) vertex: u32, @builtin(instance_index) local: u32) -> SphereOut {
    let atom = layer_atoms[local];
    let corner = vec2<f32>(f32(vertex & 1u), f32((vertex >> 1u) & 1u)) * 2.0 - 1.0;
    let center = (globals.view * vec4<f32>(atom_position(atom), 1.0)).xyz;
    let vdw = element_table[atom_element(atom)].radius.x;
    let radius = max(vdw * layer.radii.x, layer.radii.y);
    // In front of the centre by the radius and wide enough to cover the
    // silhouette from up close and off-axis (perspective only); the fragment
    // discards the rest.
    let front = center + vec3<f32>(0.0, 0.0, radius);
    var grow = 1.0;
    if (!is_ortho()) {
        grow = length(center) / max(length(center) - radius, 1e-3);
    }
    let view_pos = front + vec3<f32>(corner * radius * grow * 1.3, 0.0);

    var out: SphereOut;
    out.clip = globals.proj * vec4<f32>(view_pos, 1.0);
    out.center = center;
    out.radius = radius;
    out.color = atom_color(local, atom);
    out.atom = atom;
    return out;
}

struct Hit {
    t: f32,
    normal: vec3<f32>,
};

// Front intersection with the sphere, t < 0 for a miss.
fn hit_sphere(ray: Ray, center: vec3<f32>, radius: f32) -> Hit {
    let oc = ray.origin - center;
    let b = dot(oc, ray.dir);
    let c = dot(oc, oc) - radius * radius;
    let h = b * b - c;
    if (h < 0.0) {
        return Hit(-1.0, vec3<f32>(0.0));
    }
    let t = -b - sqrt(h);
    return Hit(t, (oc + ray.dir * t) / radius);
}

@fragment
fn sphere_fs(in: SphereOut) -> GBufferOut {
    let ray = frag_ray(in.clip);
    let hit = hit_sphere(ray, in.center, in.radius);
    if (hit.t <= 0.0) {
        discard;
    }
    var out: GBufferOut;
    out.normal = vec4<f32>(normalize(hit.normal), 1.0);
    out.albedo = vec4<f32>(in.color.rgb, 1.0);
    out.id = in.atom + 1u;
    out.depth = depth_of(ray.origin + ray.dir * hit.t);
    return out;
}

@fragment
fn sphere_depth_fs(in: SphereOut) -> DepthOut {
    let ray = frag_ray(in.clip);
    let hit = hit_sphere(ray, in.center, in.radius);
    if (hit.t <= 0.0) {
        discard;
    }
    return DepthOut(depth_of(ray.origin + ray.dir * hit.t));
}

// ---- Sticks ----------------------------------------------------------------
// One instance per stick: a capsule between two atoms, each half in its
// atom's colour and id. A bond is one stick (the atoms' spheres are its
// joints); its order adds thin sticks beside it, towards a reference atom (a
// ring's inside, or a substituent): one for a double bond, a dashed one for
// an aromatic bond, one on each side for a triple bond.

struct StickOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) @interpolate(flat) a: vec3<f32>,
    @location(1) @interpolate(flat) b: vec3<f32>,
    @location(2) @interpolate(flat) color_a: vec4<f32>,
    @location(3) @interpolate(flat) color_b: vec4<f32>,
    @location(4) @interpolate(flat) atoms: vec2<u32>,
    @location(5) @interpolate(flat) radius: f32,
    // Where this capsule's ends sit along the whole bond (0 at atom a, 1 at
    // b): which half, so which atom, a fragment belongs to.
    @location(6) @interpolate(flat) span: vec2<f32>,
};

@vertex
fn stick_vs(@builtin(vertex_index) vertex: u32, @builtin(instance_index) index: u32) -> StickOut {
    let stick = sticks[index];
    let atom_a = layer_atoms[stick.x];
    let atom_b = layer_atoms[stick.y];
    let bond_a = (globals.view * vec4<f32>(atom_position(atom_a), 1.0)).xyz;
    let bond_b = (globals.view * vec4<f32>(atom_position(atom_b), 1.0)).xyz;
    var a = bond_a;
    var b = bond_b;
    var r = layer.radii.z;
    var span = vec2<f32>(0.0, 1.0);
    let kind = stick.w & 0xffu;
    if (kind != STICK_BOND) {
        // Beside the bond, in the plane of the reference atom.
        let ba = bond_b - bond_a;
        var side = vec3<f32>(0.0);
        if (stick.z != NO_ATOM) {
            let ca = (globals.view * vec4<f32>(atom_position(stick.z), 1.0)).xyz - bond_a;
            side = ca - ba * (dot(ca, ba) / max(dot(ba, ba), 1e-8));
        }
        if (length(side) < 1e-4) {
            // No reference (or in line with the bond): beside it on screen.
            side = cross(ba, vec3<f32>(0.0, 0.0, 1.0));
            if (length(side) < 1e-4) {
                side = vec3<f32>(1.0, 0.0, 0.0);
            }
        }
        side = normalize(side);
        if (kind == STICK_SIDE_AWAY) {
            side = -side;
        }
        span = vec2<f32>(SIDE_INSET, 1.0 - SIDE_INSET);
        if (kind == STICK_DASH) {
            let dash = f32((stick.w >> 8u) & 0xffu);
            let dashes = max(f32((stick.w >> 16u) & 0xffu), 1.0);
            let step = (1.0 - 2.0 * SIDE_INSET) / dashes;
            let start = SIDE_INSET + dash * step;
            span = vec2<f32>(start, start + step * 0.45);
        }
        let shift = side * (r * SIDE_OFFSET);
        a = mix(bond_a, bond_b, span.x) + shift;
        b = mix(bond_a, bond_b, span.y) + shift;
        r = r * SIDE_RADIUS;
    }
    let ortho = is_ortho();

    var out: StickOut;
    out.a = a;
    out.b = b;
    out.color_a = atom_color(stick.x, atom_a);
    out.color_b = atom_color(stick.y, atom_b);
    out.atoms = vec2<u32>(atom_a, atom_b);
    out.radius = r;
    out.span = span;
    // An end at or behind the eye: drop the stick (its atoms' spheres stay).
    if (!ortho && (-a.z <= r * 1.5 || -b.z <= r * 1.5)) {
        out.clip = vec4<f32>(2.0, 2.0, 2.0, 1.0);
        return out;
    }
    // A screen-space quad around the projected segment, padded at each end by
    // a conservative projected radius (which also covers the round caps).
    let half = globals.viewport.xy * 0.5;
    let ca = globals.proj * vec4<f32>(a, 1.0);
    let cb = globals.proj * vec4<f32>(b, 1.0);
    let sa = ca.xy / ca.w * half;
    let sb = cb.xy / cb.w * half;
    let focal = globals.proj[1][1] * half.y;
    var ra = r * focal * 1.3 + 1.0;
    var rb = ra;
    if (!ortho) {
        ra = r * focal / max(-a.z - r, 1e-3) * 1.3 + 1.0;
        rb = r * focal / max(-b.z - r, 1e-3) * 1.3 + 1.0;
    }
    let screen = sb - sa;
    let len = length(screen);
    var axis = vec2<f32>(1.0, 0.0);
    if (len > 1e-4) {
        axis = screen / len;
    }
    let perp = vec2<f32>(-axis.y, axis.x);
    let at_b = (vertex & 1u) == 1u;
    let side = f32((vertex >> 1u) & 1u) * 2.0 - 1.0;
    var pixel: vec2<f32>;
    if (at_b) {
        pixel = sb + axis * rb + perp * side * rb;
    } else {
        pixel = sa - axis * ra + perp * side * ra;
    }
    // The rasterised depth is unused: the fragment writes its own.
    out.clip = vec4<f32>(pixel / half, 0.5, 1.0);
    return out;
}

struct StickHit {
    t: f32,
    normal: vec3<f32>,
    // Along a → b, 0 to 1 (0 or 1 on the caps).
    along: f32,
};

// Ray against the capsule around a → b (iq's), t < 0 for a miss.
fn hit_stick(ray: Ray, a: vec3<f32>, b: vec3<f32>, r: f32) -> StickHit {
    let ba = b - a;
    let oa = ray.origin - a;
    let baba = dot(ba, ba);
    let bard = dot(ba, ray.dir);
    let baoa = dot(ba, oa);
    let k2 = baba - bard * bard;
    let k1 = baba * dot(oa, ray.dir) - baoa * bard;
    let k0 = baba * dot(oa, oa) - baoa * baoa - r * r * baba;
    let h = k1 * k1 - k2 * k0;
    if (h < 0.0) {
        return StickHit(-1.0, vec3<f32>(0.0), 0.0);
    }
    var y = -1.0;
    if (k2 > 1e-8) {
        let t = (-k1 - sqrt(h)) / k2;
        y = baoa + t * bard;
        if (y > 0.0 && y < baba) {
            let normal = (oa + ray.dir * t - ba * (y / baba)) / r;
            return StickHit(t, normal, y / baba);
        }
    } else {
        // Along the axis: the nearer cap.
        y = select(baba + 1.0, -1.0, bard > 0.0);
    }
    // The cap at the end the body was missed past.
    var center = a;
    var along = 0.0;
    if (y >= baba) {
        center = b;
        along = 1.0;
    }
    let oc = ray.origin - center;
    let cb = dot(ray.dir, oc);
    let cc = dot(oc, oc) - r * r;
    let ch = cb * cb - cc;
    if (ch <= 0.0) {
        return StickHit(-1.0, vec3<f32>(0.0), 0.0);
    }
    let t = -cb - sqrt(ch);
    return StickHit(t, (oc + ray.dir * t) / r, along);
}

@fragment
fn stick_fs(in: StickOut) -> GBufferOut {
    let ray = frag_ray(in.clip);
    let hit = hit_stick(ray, in.a, in.b, in.radius);
    if (hit.t <= 0.0) {
        discard;
    }
    var out: GBufferOut;
    var color = in.color_a;
    var atom = in.atoms.x;
    if (mix(in.span.x, in.span.y, hit.along) > 0.5) {
        color = in.color_b;
        atom = in.atoms.y;
    }
    out.normal = vec4<f32>(normalize(hit.normal), 1.0);
    out.albedo = vec4<f32>(color.rgb, 1.0);
    out.id = atom + 1u;
    out.depth = depth_of(ray.origin + ray.dir * hit.t);
    return out;
}

@fragment
fn stick_depth_fs(in: StickOut) -> DepthOut {
    let ray = frag_ray(in.clip);
    let hit = hit_stick(ray, in.a, in.b, in.radius);
    if (hit.t <= 0.0) {
        discard;
    }
    return DepthOut(depth_of(ray.origin + ray.dir * hit.t));
}

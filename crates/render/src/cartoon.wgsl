// mold-render cartoon: the polymer backbone as a ribbon, generated entirely
// in the vertex shader from one record per residue (no mesh is stored).
//
// One instance per trace record r draws the segment from residue r to r + 1
// (nothing if r ends its stretch): a Catmull–Rom spline through the CA atoms
// (smoothed over their neighbours inside a strand), swept by a cross-section
// in the frame of the spline's tangent and the residues' C→O direction (the
// peptide plane), interpolated between the two residues. Cross-sections are
// superellipses: a flat oval for helices, a rounded rectangle for strands, a
// circle for coil. A strand's last segment is an arrowhead, opened by a
// zero-length step whose flat face is the arrow's back. Stretch ends are
// capped (so the surface is closed). The rasterised depth is used (no frag_depth), so early-Z works.
//
// Vertex index → (step s, ring k, corner): STEPS × RING quads as two
// triangles each, then two fans of RING triangles for the caps. Must match
// `CARTOON_VERTICES` in renderer.rs.

struct Globals {
    view: mat4x4<f32>,
    proj: mat4x4<f32>,
    inv_proj: mat4x4<f32>,
    viewport: vec4<f32>,
    reserved: vec4<f32>,
    selected: vec4<u32>,
    highlight: vec4<f32>,
};

@group(0) @binding(0) var<uniform> globals: Globals;

// The layer's bind group as the impostors see it; a cartoon layer binds its
// per-record colours at 3 and its records at 4.
@group(1) @binding(0) var<storage, read> positions: array<f32>;
@group(1) @binding(3) var<storage, read> trace_colors: array<u32>;
// x: CA, y: O, z: C (global atoms; O and C may be NO_ATOM), w: flags.
@group(1) @binding(4) var<storage, read> trace: array<vec4<u32>>;

const STEPS: u32 = 8u;
const RING: u32 = 12u;
const BODY: u32 = 576u; // STEPS * RING * 6
const CAP: u32 = 36u; // RING * 3

const NO_ATOM: u32 = 0xffffffffu;
const STATE: u32 = 3u;
const FIRST: u32 = 4u;
const LAST: u32 = 8u;
const FLIP: u32 = 16u;
const COIL: u32 = 0u;
const HELIX: u32 = 1u;
const STRAND: u32 = 2u;

// Cross-section half-width, half-thickness (Å) and superellipse power.
const HELIX_SECTION: vec3<f32> = vec3<f32>(1.3, 0.3, 1.0);
const STRAND_SECTION: vec3<f32> = vec3<f32>(1.1, 0.3, 0.5);
const COIL_SECTION: vec3<f32> = vec3<f32>(0.25, 0.25, 1.0);
// The arrowhead's half-width where it starts.
const ARROW_WIDTH: f32 = 1.75;

const TAU: f32 = 6.2831853;

fn view_atom(atom: u32) -> vec3<f32> {
    let i = atom * 3u;
    let p = vec3<f32>(positions[i], positions[i + 1u], positions[i + 2u]);
    return (globals.view * vec4<f32>(p, 1.0)).xyz;
}

fn flags(r: u32) -> u32 {
    return trace[r].w;
}

fn state(r: u32) -> u32 {
    return trace[r].w & STATE;
}

// The spline's control point for record r: its CA, averaged with its
// neighbours' inside a strand (strand CAs zigzag).
fn control(r: u32) -> vec3<f32> {
    let p = view_atom(trace[r].x);
    let f = flags(r);
    if ((f & STATE) == STRAND && (f & (FIRST | LAST)) == 0u) {
        return (view_atom(trace[r - 1u].x) + 2.0 * p + view_atom(trace[r + 1u].x)) * 0.25;
    }
    return p;
}

// The C→O direction of record r, flipped to agree with its predecessor.
fn guide(r: u32) -> vec3<f32> {
    let rec = trace[r];
    if (rec.y == NO_ATOM || rec.z == NO_ATOM) {
        return vec3<f32>(0.0);
    }
    var g = view_atom(rec.y) - view_atom(rec.z);
    if ((rec.w & FLIP) != 0u) {
        g = -g;
    }
    return g;
}

fn section(s: u32) -> vec3<f32> {
    if (s == HELIX) {
        return HELIX_SECTION;
    }
    if (s == STRAND) {
        return STRAND_SECTION;
    }
    return COIL_SECTION;
}

struct Frame {
    center: vec3<f32>,
    tangent: vec3<f32>,
    width: vec3<f32>,
    thickness: vec3<f32>,
};

// The frame at t along the segment from record r to r + 1.
fn frame(r: u32, t: f32) -> Frame {
    var r0 = r;
    if ((flags(r) & FIRST) == 0u) {
        r0 = r - 1u;
    }
    var r3 = r + 1u;
    if ((flags(r + 1u) & LAST) == 0u) {
        r3 = r + 2u;
    }
    let p0 = control(r0);
    let p1 = control(r);
    let p2 = control(r + 1u);
    let p3 = control(r3);
    let t2 = t * t;
    let t3 = t2 * t;
    let center = 0.5 * ((2.0 * p1) + (p2 - p0) * t + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (3.0 * p1 - p0 - 3.0 * p2 + p3) * t3);
    var d = 0.5 * ((p2 - p0) + 2.0 * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t
        + 3.0 * (3.0 * p1 - p0 - 3.0 * p2 + p3) * t2);
    if (length(d) < 1e-5) {
        d = p2 - p1;
    }
    let tangent = normalize(d);
    let g = mix(guide(r), guide(r + 1u), t);
    var width = g - tangent * dot(g, tangent);
    if (length(width) < 1e-4) {
        width = cross(tangent, vec3<f32>(0.0, 0.0, 1.0));
        if (length(width) < 1e-4) {
            width = cross(tangent, vec3<f32>(0.0, 1.0, 0.0));
        }
    }
    width = normalize(width);
    return Frame(center, tangent, width, cross(tangent, width));
}

// The cross-section at step s (0..=STEPS) of the segment from record r:
// where along it (x) and its half-width, half-thickness and power (yzw).
fn step_section(r: u32, s: u32) -> vec4<f32> {
    let a = state(r);
    let b = state(r + 1u);
    if (a == STRAND && b != STRAND) {
        // Arrowhead: step 0 is the strand's end, steps 1.. the head, from
        // ARROW_WIDTH down to the coil at the next residue.
        if (s == 0u) {
            return vec4<f32>(0.0, STRAND_SECTION);
        }
        let t = f32(s - 1u) / f32(STEPS - 1u);
        let coil = section(b);
        return vec4<f32>(
            t,
            mix(ARROW_WIDTH, coil.x, t),
            mix(STRAND_SECTION.y, coil.y, t),
            STRAND_SECTION.z,
        );
    }
    let t = f32(s) / f32(STEPS);
    return vec4<f32>(t, mix(section(a), section(b), smoothstep(0.0, 1.0, t)));
}

fn signed_pow(x: f32, p: f32) -> f32 {
    return sign(x) * pow(abs(x), p);
}

struct CartoonOut {
    @builtin(position) clip: vec4<f32>,
    // View space.
    @location(0) normal: vec3<f32>,
    @location(1) @interpolate(flat) color: vec4<f32>,
    @location(2) @interpolate(flat) atom: u32,
};

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

fn nothing() -> CartoonOut {
    var out: CartoonOut;
    out.clip = vec4<f32>(2.0, 2.0, 2.0, 1.0);
    out.normal = vec3<f32>(0.0, 0.0, 1.0);
    out.color = vec4<f32>(0.0);
    out.atom = 0u;
    return out;
}

@vertex
fn cartoon_vs(@builtin(vertex_index) v: u32, @builtin(instance_index) r: u32) -> CartoonOut {
    if ((flags(r) & LAST) != 0u) {
        return nothing();
    }
    var s: u32;
    var k: u32;
    // Which residue's colour and id: the nearer end.
    var side = r;
    // Caps and the arrow's back face are flat, facing along the tangent.
    var flat_face = 0.0;
    var on_axis = false;
    if (v < BODY) {
        let quad = v / 6u;
        let corner = v % 6u;
        let step = quad / RING;
        s = step + ((0x32u >> corner) & 1u);
        k = quad % RING + ((0x2cu >> corner) & 1u);
        if (step >= STEPS / 2u) {
            side = r + 1u;
        }
        let arrow = state(r) == STRAND && state(r + 1u) != STRAND;
        if (arrow && step == 0u) {
            flat_face = -1.0;
        }
    } else {
        let c = v - BODY;
        let end = c / CAP;
        let corner = c % 3u;
        k = (c % CAP) / 3u + select(0u, 1u, corner == 2u);
        on_axis = corner == 0u;
        if (end == 0u) {
            if ((flags(r) & FIRST) == 0u) {
                return nothing();
            }
            s = 0u;
            flat_face = -1.0;
        } else {
            if ((flags(r + 1u) & LAST) == 0u) {
                return nothing();
            }
            s = STEPS;
            side = r + 1u;
            flat_face = 1.0;
        }
    }
    let shape = step_section(r, s);
    let f = frame(r, shape.x);
    let angle = f32(k % RING) / f32(RING) * TAU;
    let c = cos(angle);
    let sn = sin(angle);
    let p = shape.w;
    var local = vec2<f32>(shape.y * signed_pow(c, p), shape.z * signed_pow(sn, p));
    if (on_axis) {
        local = vec2<f32>(0.0);
    }
    let position = f.center + f.width * local.x + f.thickness * local.y;
    var normal: vec3<f32>;
    if (flat_face != 0.0) {
        normal = f.tangent * flat_face;
    } else {
        // The superellipse's gradient.
        let q = 2.0 - p;
        let n = vec2<f32>(signed_pow(c, q) / shape.y, signed_pow(sn, q) / shape.z);
        normal = normalize(f.width * n.x + f.thickness * n.y);
    }

    let atom = trace[side].x;
    var color = vec4<f32>(srgb_to_linear(unpack4x8unorm(trace_colors[side]).rgb), 1.0);
    if (atom + 1u == globals.selected.x) {
        color = globals.highlight;
    }
    var out: CartoonOut;
    out.clip = globals.proj * vec4<f32>(position, 1.0);
    out.normal = normal;
    out.color = color;
    out.atom = atom;
    return out;
}

struct GBufferOut {
    @location(0) normal: vec4<f32>,
    @location(1) albedo: vec4<f32>,
    @location(2) id: u32,
};

// The surface is closed and its normals point outwards, so faces seen are
// front faces whatever their winding: no culling, no flipping.
@fragment
fn cartoon_fs(in: CartoonOut) -> GBufferOut {
    var out: GBufferOut;
    out.normal = vec4<f32>(normalize(in.normal), 1.0);
    out.albedo = vec4<f32>(in.color.rgb, 1.0);
    out.id = in.atom + 1u;
    return out;
}

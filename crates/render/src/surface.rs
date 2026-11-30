//! The solvent-excluded surface (SES, "molecular surface"; Richards 1977):
//! the boundary of the space a probe sphere of radius 1.4 Å (water) cannot
//! reach while rolling over the atoms' van der Waals spheres. Where the probe
//! touches one atom the surface is that atom's sphere (contact patches);
//! where it touches several it is the probe's own sphere (re-entrant
//! patches, which fill crevices).
//!
//! Computed on a grid, in parallel over slabs of it:
//! 1. **Accessible space.** A voxel is inside the solvent-accessible surface
//!    (SAS) if it is within `r + probe` of an atom. The rest is flood-filled
//!    from the grid's border: what the fill does not reach is a buried
//!    cavity, counted as inside (as MSMS does by default).
//! 2. **Probes.** Each reachable voxel next to the inside places a probe,
//!    moved onto the SAS: onto its nearest atom's expanded sphere, or onto
//!    the circle where two expanded spheres meet if the first would overlap
//!    another atom (that is where re-entrant patches come from), or kept at
//!    the voxel if both would.
//! 3. **Distance field.** Each voxel inside the SAS near a probe gets
//!    `distance to the nearest probe − probe radius` (the reachable voxels
//!    get `−probe radius`): the SES is where it crosses zero.
//! 4. **Mesh.** Surface nets (one vertex per grid cell that the surface
//!    crosses, a quad per crossed grid edge), then each vertex is moved
//!    exactly onto the surface: onto its nearest atom's sphere where no
//!    probe cuts that sphere there (contact), otherwise onto the sphere of
//!    its nearest probes (re-entrant), with the normal of that sphere. So
//!    spheres are round and crevices smooth at any grid spacing. Where a
//!    probe is wedged between three atoms the vertex stays, and it and its
//!    normal are relaxed towards its neighbours'.
//!
//! Every vertex belongs to the atom whose van der Waals sphere is nearest,
//! which is what colours the surface and what a click on it picks.

use std::ops::Range;

use glam::Vec3;
use mold_mol::Arena;

use crate::style::vdw_radius;

/// The probe's radius: water, Å.
pub const PROBE_RADIUS: f32 = 1.4;
/// Grid spacing for a polymer, Å.
pub const GRID_SPACING: f32 = 0.5;
/// Grid spacing for small molecules (fewer than 300 atoms), Å.
pub const FINE_GRID_SPACING: f32 = 0.3;
const FINE_ATOMS: usize = 300;
/// Above this many voxels the spacing grows: a large assembly gets a
/// coarser surface rather than gigabytes of grid.
const MAX_VOXELS: usize = 1 << 24;

const NONE: u32 = u32::MAX;
/// What a voxel inside the SAS that no probe reached holds: far inside.
const FAR_INSIDE: f32 = 1e3;

/// A van der Waals sphere: centre, radius (Å), and the atom it stands for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ball {
    pub center: Vec3,
    pub radius: f32,
    pub atom: u32,
}

/// A triangle mesh of a surface. Normals point out of the molecule.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mesh {
    pub positions: Vec<Vec3>,
    pub normals: Vec<Vec3>,
    /// Per vertex: the atom ([`Ball::atom`]) whose sphere is nearest.
    pub atoms: Vec<u32>,
    pub triangles: Vec<[u32; 3]>,
}

impl Mesh {
    pub fn is_empty(&self) -> bool {
        self.triangles.is_empty()
    }

    /// Total triangle area, Å².
    pub fn area(&self) -> f32 {
        self.triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| self.positions[i as usize]);
                (b - a).cross(c - a).length() * 0.5
            })
            .sum()
    }
}

/// The solvent-excluded surface of some atoms of `arena` (global indices),
/// with van der Waals radii, a water probe and a spacing chosen by size.
pub fn molecular_surface(arena: &Arena, atoms: &[u32]) -> Mesh {
    let positions = arena.positions();
    let elements = arena.elements();
    let balls: Vec<Ball> = atoms
        .iter()
        .map(|&a| Ball {
            center: Vec3::from(positions[a as usize]),
            radius: vdw_radius(elements[a as usize]),
            atom: a,
        })
        .collect();
    let spacing = if balls.len() < FINE_ATOMS {
        FINE_GRID_SPACING
    } else {
        GRID_SPACING
    };
    solvent_excluded(&balls, PROBE_RADIUS, spacing)
}

/// The solvent-excluded surface of `balls` for a probe of radius `probe`,
/// on a grid of about `spacing` Å.
pub fn solvent_excluded(balls: &[Ball], probe: f32, spacing: f32) -> Mesh {
    if balls.is_empty() {
        return Mesh::default();
    }
    let probe = probe.max(0.0);
    let max_reach = balls.iter().map(|b| b.radius).fold(0.0f32, f32::max) + probe;
    let grid = Grid::around(balls, max_reach, spacing);
    let cells = Cells::new(balls, max_reach.max(spacing));

    let state = accessible_space(&grid, balls, probe);
    let probes = place_probes(&grid, &state, balls, &cells, probe);
    let field = distance_field(&grid, &state, &probes, probe);
    let (mut mesh, vertex_cells) = surface_nets(&grid, &field);
    let exact = settle(
        &mut mesh,
        &vertex_cells,
        &grid,
        &field,
        &probes,
        balls,
        &cells,
        probe,
    );
    relax(&mut mesh, &exact);
    mesh
}

// ---- Grid ---------------------------------------------------------------------

/// Voxel centres `origin + spacing · (x, y, z)`, x fastest, z slowest.
struct Grid {
    origin: Vec3,
    h: f32,
    n: [usize; 3],
}

impl Grid {
    /// A grid over the balls with room for the SAS and two voxels more.
    fn around(balls: &[Ball], reach: f32, spacing: f32) -> Grid {
        let (mut lo, mut hi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
        for b in balls {
            lo = lo.min(b.center);
            hi = hi.max(b.center);
        }
        let mut h = spacing.max(0.05);
        let pad = reach + 3.0 * h;
        let size = hi - lo + Vec3::splat(2.0 * pad);
        let count = |h: f32| size.to_array().map(|s| (s / h).ceil() as usize + 1);
        let voxels = |n: [usize; 3]| n[0] * n[1] * n[2];
        if voxels(count(h)) > MAX_VOXELS {
            h *= (voxels(count(h)) as f32 / MAX_VOXELS as f32).cbrt() * 1.01;
        }
        let pad = reach + 3.0 * h;
        let size = hi - lo + Vec3::splat(2.0 * pad);
        Grid {
            origin: lo - Vec3::splat(pad),
            h,
            n: size.to_array().map(|s| (s / h).ceil() as usize + 1),
        }
    }

    fn len(&self) -> usize {
        self.n[0] * self.n[1] * self.n[2]
    }

    fn plane(&self) -> usize {
        self.n[0] * self.n[1]
    }

    fn index(&self, x: usize, y: usize, z: usize) -> usize {
        (z * self.n[1] + y) * self.n[0] + x
    }

    fn point(&self, x: usize, y: usize, z: usize) -> Vec3 {
        self.origin + self.h * Vec3::new(x as f32, y as f32, z as f32)
    }

    /// The voxel coordinates within `radius` of `c` along `axis`, clamped
    /// to `within`.
    fn span(&self, c: Vec3, radius: f32, axis: usize, within: Range<usize>) -> Range<usize> {
        let o = self.origin[axis];
        let lo = ((c[axis] - radius - o) / self.h).ceil().max(0.0) as usize;
        let hi = ((c[axis] + radius - o) / self.h).floor();
        if hi < 0.0 {
            return 0..0;
        }
        let hi = (hi as usize + 1).min(self.n[axis]);
        lo.max(within.start)..hi.min(within.end)
    }

    /// Calls `f(x, y, z, d²)` for every voxel within `radius` of `c` whose z
    /// is in `zs`, row by row.
    fn for_ball(
        &self,
        c: Vec3,
        radius: f32,
        zs: Range<usize>,
        mut f: impl FnMut(usize, usize, usize, f32),
    ) {
        let r2 = radius * radius;
        for z in self.span(c, radius, 2, zs) {
            let dz = self.origin.z + z as f32 * self.h - c.z;
            let rz2 = r2 - dz * dz;
            if rz2 < 0.0 {
                continue;
            }
            for y in self.span(c, rz2.sqrt(), 1, 0..self.n[1]) {
                let dy = self.origin.y + y as f32 * self.h - c.y;
                let ry2 = rz2 - dy * dy;
                if ry2 < 0.0 {
                    continue;
                }
                for x in self.span(c, ry2.sqrt(), 0, 0..self.n[0]) {
                    let dx = self.origin.x + x as f32 * self.h - c.x;
                    f(x, y, z, dx * dx + dy * dy + dz * dz);
                }
            }
        }
    }
}

/// Balls bucketed by a cubic cell of at least the largest reach: every ball
/// whose (expanded) sphere contains a point is in the 27 cells around it.
struct Cells {
    origin: Vec3,
    size: f32,
    n: [i32; 3],
    start: Vec<u32>,
    items: Vec<u32>,
}

impl Cells {
    fn new(balls: &[Ball], size: f32) -> Cells {
        let mut lo = Vec3::splat(f32::MAX);
        let mut hi = Vec3::splat(f32::MIN);
        for b in balls {
            lo = lo.min(b.center);
            hi = hi.max(b.center);
        }
        let n = ((hi - lo) / size).floor().as_ivec3() + 1;
        let n = n.to_array();
        let mut cells = Cells {
            origin: lo,
            size,
            n,
            start: vec![0; (n[0] * n[1] * n[2]) as usize + 1],
            items: vec![0; balls.len()],
        };
        let keys: Vec<usize> = balls
            .iter()
            .map(|b| cells.key(cells.cell(b.center)).expect("inside"))
            .collect();
        for &k in &keys {
            cells.start[k + 1] += 1;
        }
        for i in 1..cells.start.len() {
            cells.start[i] += cells.start[i - 1];
        }
        let mut fill = cells.start.clone();
        for (i, &k) in keys.iter().enumerate() {
            cells.items[fill[k] as usize] = i as u32;
            fill[k] += 1;
        }
        cells
    }

    fn cell(&self, p: Vec3) -> [i32; 3] {
        ((p - self.origin) / self.size)
            .floor()
            .as_ivec3()
            .to_array()
    }

    fn key(&self, c: [i32; 3]) -> Option<usize> {
        let inside = (0..3).all(|i| c[i] >= 0 && c[i] < self.n[i]);
        inside.then(|| ((c[2] * self.n[1] + c[1]) * self.n[0] + c[0]) as usize)
    }

    /// Every ball in the 27 cells around `p`.
    fn near(&self, p: Vec3, mut f: impl FnMut(usize)) {
        let c = self.cell(p);
        for dz in -1..=1 {
            for dy in -1..=1 {
                for dx in -1..=1 {
                    if let Some(k) = self.key([c[0] + dx, c[1] + dy, c[2] + dz]) {
                        for &i in &self.items[self.start[k] as usize..self.start[k + 1] as usize] {
                            f(i as usize);
                        }
                    }
                }
            }
        }
    }
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(16))
}

/// Runs `f(z range, slab)` over `data` (one value per voxel) cut into slabs
/// of whole z planes, in parallel.
fn par_slabs<T: Send>(grid: &Grid, data: &mut [T], f: impl Fn(Range<usize>, &mut [T]) + Sync) {
    let plane = grid.plane();
    let per = grid.n[2].div_ceil(threads()).max(1);
    std::thread::scope(|scope| {
        for (i, slab) in data.chunks_mut(per * plane).enumerate() {
            let f = &f;
            let z0 = i * per;
            scope.spawn(move || f(z0..z0 + slab.len() / plane, slab));
        }
    });
}

/// Maps `f` over z slabs of the grid in parallel and concatenates the results
/// in z order.
fn par_collect<T: Send>(grid: &Grid, f: impl Fn(Range<usize>) -> Vec<T> + Sync) -> Vec<T> {
    let per = grid.n[2].div_ceil(threads()).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..grid.n[2])
            .step_by(per)
            .map(|z0| {
                let f = &f;
                let z1 = (z0 + per).min(grid.n[2]);
                scope.spawn(move || f(z0..z1))
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("surface worker"))
            .collect()
    })
}

// ---- 1. Accessible space -------------------------------------------------------

const INSIDE: u8 = 1;
const REACHABLE: u8 = 2;

/// Per voxel: [`INSIDE`] the SAS (or in a buried cavity) or [`REACHABLE`]
/// by the probe from outside.
fn accessible_space(grid: &Grid, balls: &[Ball], probe: f32) -> Vec<u8> {
    let mut state = vec![0u8; grid.len()];
    let plane = grid.plane();
    par_slabs(grid, &mut state, |zs, slab| {
        for b in balls {
            let reach = b.radius + probe;
            let r2 = reach * reach;
            grid.for_ball(b.center, reach, zs.clone(), |x, y, z, d2| {
                if d2 < r2 {
                    slab[(z - zs.start) * plane + y * grid.n[0] + x] = INSIDE;
                }
            });
        }
    });
    // Flood the outside from the border.
    let [nx, ny, nz] = grid.n;
    let mut stack: Vec<usize> = Vec::new();
    let seed = |i: usize, state: &mut [u8], stack: &mut Vec<usize>| {
        if state[i] == 0 {
            state[i] = REACHABLE;
            stack.push(i);
        }
    };
    for z in 0..nz {
        for y in 0..ny {
            for x in 0..nx {
                let border =
                    x == 0 || y == 0 || z == 0 || x == nx - 1 || y == ny - 1 || z == nz - 1;
                if border {
                    seed(grid.index(x, y, z), &mut state, &mut stack);
                }
            }
        }
    }
    while let Some(i) = stack.pop() {
        let (x, y, z) = (i % nx, (i / nx) % ny, i / plane);
        if x > 0 {
            seed(i - 1, &mut state, &mut stack);
        }
        if x + 1 < nx {
            seed(i + 1, &mut state, &mut stack);
        }
        if y > 0 {
            seed(i - nx, &mut state, &mut stack);
        }
        if y + 1 < ny {
            seed(i + nx, &mut state, &mut stack);
        }
        if z > 0 {
            seed(i - plane, &mut state, &mut stack);
        }
        if z + 1 < nz {
            seed(i + plane, &mut state, &mut stack);
        }
    }
    // What the flood did not reach is a buried cavity.
    for s in &mut state {
        if *s == 0 {
            *s = INSIDE;
        }
    }
    state
}

// ---- 2. Probes -----------------------------------------------------------------

/// One probe per reachable voxel next to the inside, on the SAS where it can
/// be put there without overlapping an atom.
fn place_probes(grid: &Grid, state: &[u8], balls: &[Ball], cells: &Cells, probe: f32) -> Vec<Vec3> {
    let [nx, ny, nz] = grid.n;
    let plane = grid.plane();
    par_collect(grid, |zs| {
        let mut out = Vec::new();
        for z in zs.start.max(1)..zs.end.min(nz - 1) {
            for y in 1..ny - 1 {
                for x in 1..nx - 1 {
                    let i = grid.index(x, y, z);
                    if state[i] != REACHABLE {
                        continue;
                    }
                    let touches = [i - 1, i + 1, i - nx, i + nx, i - plane, i + plane]
                        .iter()
                        .any(|&j| state[j] == INSIDE);
                    if touches {
                        out.push(refine_probe(grid.point(x, y, z), balls, cells, probe));
                    }
                }
            }
        }
        out
    })
}

/// A probe at `s` (outside every expanded sphere) moved onto the SAS: onto
/// the nearest expanded sphere, else onto the circle where it meets the one
/// that projection overlapped, else onto the point touching a third; kept
/// at `s` if each of those overlaps an atom.
fn refine_probe(s: Vec3, balls: &[Ball], cells: &Cells, probe: f32) -> Vec3 {
    let mut nearest = None;
    let mut gap = f32::MAX;
    cells.near(s, |i| {
        let b = &balls[i];
        let g = s.distance(b.center) - (b.radius + probe);
        if g < gap {
            gap = g;
            nearest = Some(i);
        }
    });
    let Some(j) = nearest else { return s };
    let Some(dir) = (s - balls[j].center).try_normalize() else {
        return s;
    };
    let q = balls[j].center + dir * (balls[j].radius + probe);
    let Some(k) = overlapping(q, &[j], balls, cells, probe) else {
        return q;
    };
    let Some(q) = circle_point(s, &balls[j], &balls[k], probe) else {
        return s;
    };
    let Some(l) = overlapping(q, &[j, k], balls, cells, probe) else {
        return q;
    };
    match triple_point(s, [&balls[j], &balls[k], &balls[l]], probe) {
        Some(q) if overlapping(q, &[j, k, l], balls, cells, probe).is_none() => q,
        _ => s,
    }
}

/// The ball (not in `skip`) whose sphere expanded by `probe` contains `q`
/// deepest, if one does by more than a hair: a probe at `q` would overlap it.
fn overlapping(
    q: Vec3,
    skip: &[usize],
    balls: &[Ball],
    cells: &Cells,
    probe: f32,
) -> Option<usize> {
    let mut worst = None;
    let mut depth = 1e-3;
    cells.near(q, |i| {
        if skip.contains(&i) {
            return;
        }
        let b = &balls[i];
        let d = b.radius + probe - q.distance(b.center);
        if d > depth {
            depth = d;
            worst = Some(i);
        }
    });
    worst
}

/// The point nearest to `s` of the circle where the spheres of `a` and `b`,
/// expanded by `probe`, meet: where a probe touches both.
fn circle_point(s: Vec3, a: &Ball, b: &Ball, probe: f32) -> Option<Vec3> {
    let (ra, rb) = (a.radius + probe, b.radius + probe);
    let axis = b.center - a.center;
    let l = axis.length();
    if l < 1e-4 || l >= ra + rb || l <= (ra - rb).abs() {
        return None;
    }
    let along = (l * l + ra * ra - rb * rb) / (2.0 * l);
    let rho = (ra * ra - along * along).max(0.0).sqrt();
    let axis = axis / l;
    let center = a.center + axis * along;
    let off = s - center;
    let radial = (off - axis * off.dot(axis)).try_normalize()?;
    Some(center + radial * rho)
}

/// The point nearest to `s` touching the spheres of all three balls,
/// expanded by `probe` (two such points exist, or none).
fn triple_point(s: Vec3, balls: [&Ball; 3], probe: f32) -> Option<Vec3> {
    let [a, b, c] = balls;
    let (r1, r2, r3) = (a.radius + probe, b.radius + probe, c.radius + probe);
    let d = a.center.distance(b.center);
    let ex = (b.center - a.center).try_normalize()?;
    let ac = c.center - a.center;
    let i = ex.dot(ac);
    let ey = (ac - ex * i).try_normalize()?;
    let ez = ex.cross(ey);
    let j = ey.dot(ac);
    if j.abs() < 1e-4 {
        return None;
    }
    let x = (r1 * r1 - r2 * r2 + d * d) / (2.0 * d);
    let y = (r1 * r1 - r3 * r3 + i * i + j * j) / (2.0 * j) - i / j * x;
    let z2 = r1 * r1 - x * x - y * y;
    if z2 < 0.0 {
        return None;
    }
    let base = a.center + ex * x + ey * y;
    let z = ez * z2.sqrt();
    let (p, q) = (base + z, base - z);
    Some(if p.distance_squared(s) <= q.distance_squared(s) {
        p
    } else {
        q
    })
}

// ---- 3. Distance field -----------------------------------------------------------

/// Per voxel: (distance to the nearest probe − probe radius, that probe or
/// [`NONE`]). Reachable voxels hold `−probe`; inside voxels no probe is
/// near hold [`FAR_INSIDE`].
fn distance_field(grid: &Grid, state: &[u8], probes: &[Vec3], probe: f32) -> Vec<(f32, u32)> {
    let mut field: Vec<(f32, u32)> = state
        .iter()
        .map(|&s| {
            if s == REACHABLE {
                (-probe, NONE)
            } else {
                (FAR_INSIDE, NONE)
            }
        })
        .collect();
    // Far enough that every corner of a cell the surface crosses is reached.
    let reach = probe + 2.0 * grid.h;
    let mut order: Vec<u32> = (0..probes.len() as u32).collect();
    order.sort_unstable_by(|&a, &b| probes[a as usize].z.total_cmp(&probes[b as usize].z));
    let plane = grid.plane();
    par_slabs(grid, &mut field, |zs, slab| {
        let z_lo = grid.origin.z + zs.start as f32 * grid.h - reach;
        let z_hi = grid.origin.z + zs.end as f32 * grid.h + reach;
        let first = order.partition_point(|&p| probes[p as usize].z < z_lo);
        let last = order.partition_point(|&p| probes[p as usize].z <= z_hi);
        for &p in &order[first..last] {
            let q = probes[p as usize];
            grid.for_ball(q, reach, zs.clone(), |x, y, z, d2| {
                let local = (z - zs.start) * plane + y * grid.n[0] + x;
                let i = zs.start * plane + local;
                if state[i] != INSIDE {
                    return;
                }
                let d = d2.sqrt() - probe;
                let v = &mut slab[local];
                if d < v.0 {
                    *v = (d, p);
                }
            });
        }
    });
    field
}

// ---- 4. Mesh ---------------------------------------------------------------------

/// Corner `c` of a cell is at offset `(c & 1, c >> 1 & 1, c >> 2 & 1)`.
const EDGES: [(usize, usize); 12] = [
    (0, 1),
    (2, 3),
    (4, 5),
    (6, 7),
    (0, 2),
    (1, 3),
    (4, 6),
    (5, 7),
    (0, 4),
    (1, 5),
    (2, 6),
    (3, 7),
];

/// Surface nets on the zero crossing of the field (positive inside). Returns
/// the mesh (vertex positions and triangles) and each vertex's cell (the
/// index of its lowest corner).
fn surface_nets(grid: &Grid, field: &[(f32, u32)]) -> (Mesh, Vec<u32>) {
    let [nx, ny, nz] = grid.n;
    let corner_offsets: [usize; 8] =
        std::array::from_fn(|c| (c & 1) + ((c >> 1) & 1) * nx + ((c >> 2) & 1) * grid.plane());
    // Vertices per slab, in parallel; then numbered in z order.
    let per_slab: Vec<(u32, Vec3)> = par_collect(grid, |zs| {
        let mut out = Vec::new();
        for z in zs.start..zs.end.min(nz - 1) {
            for y in 0..ny - 1 {
                for x in 0..nx - 1 {
                    let i = grid.index(x, y, z);
                    let values: [f32; 8] = corner_offsets.map(|o| field[i + o].0);
                    let mask = values
                        .iter()
                        .enumerate()
                        .fold(0u8, |m, (c, v)| m | (u8::from(*v > 0.0) << c));
                    if mask == 0 || mask == 0xff {
                        continue;
                    }
                    let mut sum = Vec3::ZERO;
                    let mut count = 0.0;
                    for (a, b) in EDGES {
                        let (va, vb) = (values[a], values[b]);
                        if (va > 0.0) == (vb > 0.0) {
                            continue;
                        }
                        let t = va / (va - vb);
                        let pa = corner(a);
                        sum += pa + (corner(b) - pa) * t;
                        count += 1.0;
                    }
                    out.push((i as u32, grid.point(x, y, z) + sum / count * grid.h));
                }
            }
        }
        out
    });
    let mut cell_vertex = vec![NONE; grid.len()];
    let mut mesh = Mesh::default();
    let mut vertex_cells = Vec::with_capacity(per_slab.len());
    for (cell, p) in per_slab {
        cell_vertex[cell as usize] = mesh.positions.len() as u32;
        mesh.positions.push(p);
        vertex_cells.push(cell);
    }
    // A quad per crossed grid edge, between the four cells around it.
    let inside = |i: usize| field[i].0 > 0.0;
    let plane = grid.plane();
    let quads: Vec<[u32; 4]> = par_collect(grid, |zs| {
        let mut out = Vec::new();
        for z in zs.start.max(1)..zs.end.min(nz - 1) {
            for y in 1..ny - 1 {
                for x in 1..nx - 1 {
                    let i = grid.index(x, y, z);
                    let here = inside(i);
                    // (neighbour along the axis, the two other axes' strides)
                    for (step, u, v) in [(1, nx, plane), (nx, 1, plane), (plane, 1, nx)] {
                        if inside(i + step) == here {
                            continue;
                        }
                        let c = [i - u - v, i - v, i, i - u].map(|c| cell_vertex[c]);
                        if c.contains(&NONE) {
                            continue;
                        }
                        out.push(c);
                    }
                }
            }
        }
        out
    });
    mesh.triangles.reserve(quads.len() * 2);
    for [a, b, c, d] in quads {
        let p = |i: u32| mesh.positions[i as usize];
        // Split along the shorter diagonal.
        if p(a).distance_squared(p(c)) <= p(b).distance_squared(p(d)) {
            mesh.triangles.push([a, b, c]);
            mesh.triangles.push([a, c, d]);
        } else {
            mesh.triangles.push([a, b, d]);
            mesh.triangles.push([b, c, d]);
        }
    }
    (mesh, vertex_cells)
}

fn corner(c: usize) -> Vec3 {
    Vec3::new((c & 1) as f32, ((c >> 1) & 1) as f32, ((c >> 2) & 1) as f32)
}

/// Moves every vertex onto the surface, sets its normal and its atom:
/// - **contact**, where a probe touching the nearest atom's sphere there
///   overlaps no other atom: onto that sphere;
/// - **saddle**, where a probe touching that atom and one of its neighbours
///   in the vertex's plane overlaps no third atom: onto that probe's sphere
///   (the torus it sweeps);
/// - otherwise (a probe wedged between three atoms): it stays, facing the
///   probes recorded at its cell (and [`relax`] smooths it afterwards).
///
/// Returns, per vertex, whether it is exact (contact or saddle).
#[allow(clippy::too_many_arguments)]
fn settle(
    mesh: &mut Mesh,
    vertex_cells: &[u32],
    grid: &Grid,
    field: &[(f32, u32)],
    probes: &[Vec3],
    balls: &[Ball],
    cells: &Cells,
    probe: f32,
) -> Vec<bool> {
    let count = mesh.positions.len();
    mesh.normals = vec![Vec3::Z; count];
    mesh.atoms = vec![0; count];
    let mut exact = vec![false; count];
    let chunk = count.div_ceil(threads()).max(1);
    std::thread::scope(|scope| {
        for ((((positions, normals), atoms), exact), vertex_cells) in mesh
            .positions
            .chunks_mut(chunk)
            .zip(mesh.normals.chunks_mut(chunk))
            .zip(mesh.atoms.chunks_mut(chunk))
            .zip(exact.chunks_mut(chunk))
            .zip(vertex_cells.chunks(chunk))
        {
            scope.spawn(move || {
                for ((((v, n), atom), exact), &cell) in positions
                    .iter_mut()
                    .zip(normals.iter_mut())
                    .zip(atoms.iter_mut())
                    .zip(exact.iter_mut())
                    .zip(vertex_cells)
                {
                    let settled =
                        settle_vertex(*v, cell as usize, grid, field, probes, balls, cells, probe);
                    if let Some((position, normal, ball, on_surface)) = settled {
                        *v = position;
                        *n = normal;
                        *atom = balls[ball].atom;
                        *exact = on_surface;
                    }
                }
            });
        }
    });
    exact
}

/// Smooths the vertices that are not `exact`: each moves halfway to its
/// neighbours' centroid, and its normal is averaged with theirs twice.
/// Exact vertices pin the rest, so the relaxed patches stay attached.
fn relax(mesh: &mut Mesh, exact: &[bool]) {
    let count = mesh.positions.len();
    // Neighbours along triangle edges, in compressed rows.
    let mut degree = vec![0u32; count + 1];
    for t in &mesh.triangles {
        for &v in t {
            degree[v as usize + 1] += 2;
        }
    }
    for i in 1..=count {
        degree[i] += degree[i - 1];
    }
    let mut fill = degree.clone();
    let mut neighbours = vec![0u32; degree[count] as usize];
    for t in &mesh.triangles {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            neighbours[fill[a as usize] as usize] = b;
            fill[a as usize] += 1;
            neighbours[fill[b as usize] as usize] = a;
            fill[b as usize] += 1;
        }
    }
    let around = |v: usize| &neighbours[degree[v] as usize..degree[v + 1] as usize];
    let positions = mesh.positions.clone();
    for v in (0..count).filter(|&v| !exact[v]) {
        let ring = around(v);
        if ring.is_empty() {
            continue;
        }
        let centroid =
            ring.iter().map(|&w| positions[w as usize]).sum::<Vec3>() / ring.len() as f32;
        mesh.positions[v] = (positions[v] + centroid) * 0.5;
    }
    for _ in 0..2 {
        let normals = mesh.normals.clone();
        for v in (0..count).filter(|&v| !exact[v]) {
            let sum = around(v).iter().map(|&w| normals[w as usize]).sum::<Vec3>();
            mesh.normals[v] = (normals[v] + sum).try_normalize().unwrap_or(normals[v]);
        }
    }
}

/// Neighbours a saddle is looked for with.
const SADDLE_NEIGHBOURS: usize = 4;

/// Where vertex `p` of cell `cell` goes, its normal, its nearest ball, and
/// whether that is exactly on the surface (contact or saddle).
#[allow(clippy::too_many_arguments)]
fn settle_vertex(
    p: Vec3,
    cell: usize,
    grid: &Grid,
    field: &[(f32, u32)],
    probes: &[Vec3],
    balls: &[Ball],
    cells: &Cells,
    probe: f32,
) -> Option<(Vec3, Vec3, usize, bool)> {
    // The nearest van der Waals spheres, nearest first.
    let mut near: Vec<(f32, usize)> = Vec::with_capacity(32);
    cells.near(p, |i| {
        let b = &balls[i];
        near.push((p.distance(b.center) - b.radius, i));
    });
    if near.is_empty() {
        return None;
    }
    near.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let j = near[0].1;
    let ball = &balls[j];

    // Contact.
    let radial = (p - ball.center).try_normalize().unwrap_or(Vec3::Z);
    let touching = ball.center + radial * (ball.radius + probe);
    if overlapping(touching, &[j], balls, cells, probe).is_none() {
        return Some((ball.center + radial * ball.radius, radial, j, true));
    }

    // Saddle: the torus between ball j and a neighbour k.
    let mut best: Option<(f32, Vec3, Vec3)> = None;
    for &(_, k) in near.iter().skip(1).take(SADDLE_NEIGHBOURS) {
        let Some(q) = circle_point(p, ball, &balls[k], probe) else {
            continue;
        };
        if overlapping(q, &[j, k], balls, cells, probe).is_some() {
            continue;
        }
        let Some(out) = (p - q).try_normalize() else {
            continue;
        };
        // Between the probe's contacts with the two atoms.
        let (to_j, to_k) = (ball.center - q, balls[k].center - q);
        let plane = to_j.cross(to_k);
        if to_j.cross(out).dot(plane) < -1e-4 || out.cross(to_k).dot(plane) < -1e-4 {
            continue;
        }
        let on = q + out * probe;
        let moved = on.distance(p);
        if best.is_none_or(|b| moved < b.0) {
            best = Some((moved, on, -out));
        }
    }
    // A vertex this close to the torus is on it; farther, it is not (it
    // would fold over its neighbours if moved there).
    if let Some((moved, on, normal)) = best
        && moved < SADDLE_SNAP * grid.h
    {
        return Some((on, normal, j, true));
    }

    // Wedged between three atoms: the vertex stays where the field put it,
    // facing the probes recorded at its cell's corners, blended by how near
    // each is (moving it onto one probe's sphere would fold the mesh where
    // neighbouring vertices pick different probes).
    let [nx, ny, _] = grid.n;
    let plane = grid.plane();
    let mut probes_near: [(f32, Vec3); 8] = [(f32::MAX, Vec3::ZERO); 8];
    let mut count = 0;
    for c in 0..8 {
        let k = cell + (c & 1) + ((c >> 1) & 1) * nx + ((c >> 2) & 1) * plane;
        let (value, recorded) = field[k];
        let q = if recorded != NONE {
            probes[recorded as usize]
        } else if value < 0.0 {
            grid.point(k % nx, (k / nx) % ny, k / plane)
        } else {
            continue;
        };
        probes_near[count] = (q.distance(p), q);
        count += 1;
    }
    let probes_near = &probes_near[..count];
    let nearest = probes_near.iter().map(|n| n.0).fold(f32::MAX, f32::min);
    let mut normal = Vec3::ZERO;
    for &(d, q) in probes_near {
        if let Some(towards) = (q - p).try_normalize() {
            normal += towards * (-(d - nearest) / PROBE_BLEND).exp();
        }
    }
    Some((p, normal.try_normalize()?, j, false))
}

/// How far a vertex may be from a saddle's torus and still be moved onto
/// it, in grid spacings.
const SADDLE_SNAP: f32 = 0.5;

/// How sharply the normals of neighbouring probes blend, Å: a vertex wedged
/// between atoms faces the probes within about this much of its nearest.
const PROBE_BLEND: f32 = 0.2;

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;
    use std::path::Path;

    fn ball(x: f32, y: f32, z: f32, radius: f32, atom: u32) -> Ball {
        Ball {
            center: Vec3::new(x, y, z),
            radius,
            atom,
        }
    }

    /// Every edge of the mesh is shared by exactly two triangles.
    fn closed(mesh: &Mesh) -> bool {
        let mut edges = std::collections::HashMap::new();
        for t in &mesh.triangles {
            for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                *edges.entry((a.min(b), a.max(b))).or_insert(0) += 1;
            }
        }
        edges.values().all(|&n| n == 2)
    }

    #[test]
    fn one_atom_is_its_van_der_waals_sphere() {
        let mesh = solvent_excluded(&[ball(1.0, 2.0, 3.0, 1.7, 7)], PROBE_RADIUS, GRID_SPACING);
        assert!(!mesh.is_empty());
        let center = Vec3::new(1.0, 2.0, 3.0);
        for (p, n) in mesh.positions.iter().zip(&mesh.normals) {
            assert!((p.distance(center) - 1.7).abs() < 1e-3, "{p}");
            assert!(n.dot((*p - center).normalize()) > 0.999, "{n}");
        }
        assert!(mesh.atoms.iter().all(|&a| a == 7));
        let area = mesh.area();
        let sphere = 4.0 * PI * 1.7 * 1.7;
        assert!((area / sphere - 1.0).abs() < 0.03, "{area} vs {sphere}");
        assert!(closed(&mesh));
    }

    /// Two atoms 3 Å apart: the probe cannot get into the crease, so a
    /// re-entrant band fills it: a torus swept by a probe touching both
    /// atoms, whose centre circles the axis at `R = sqrt((r + p)² − 1.5²)`.
    /// At `x` along the axis the band is `R − sqrt(p² − x²)` from it (1.313
    /// Å on the middle plane), not at the van der Waals spheres' crease
    /// (0.8 Å).
    #[test]
    fn two_atoms_get_a_re_entrant_band() {
        let (r, p) = (1.7f32, PROBE_RADIUS);
        let mesh = solvent_excluded(
            &[ball(-1.5, 0.0, 0.0, r, 0), ball(1.5, 0.0, 0.0, r, 1)],
            p,
            GRID_SPACING,
        );
        let ring = ((r + p).powi(2) - 1.5f32.powi(2)).sqrt();
        let mut in_band = 0;
        for (v, n) in mesh.positions.iter().zip(&mesh.normals) {
            if v.x.abs() < 0.5 {
                in_band += 1;
                let expected = ring - (p * p - v.x * v.x).sqrt();
                let radius = (v.y * v.y + v.z * v.z).sqrt();
                assert!(
                    (radius - expected).abs() < 0.03,
                    "{v}: {radius} vs {expected}"
                );
                // The normal points at the probe's centre on the ring.
                let probe = Vec3::new(0.0, v.y, v.z).normalize() * ring;
                assert!(n.dot((probe - *v).normalize()) > 0.99, "{v}: {n}");
            }
        }
        assert!(in_band >= 30, "{in_band}");
        // Atoms on their side of the plane.
        for (v, &a) in mesh.positions.iter().zip(&mesh.atoms) {
            if v.x.abs() > 0.1 {
                assert_eq!(a, u32::from(v.x > 0.0), "{v}");
            }
        }
        assert!(closed(&mesh));
    }

    /// A closed shell of atoms around a cavity a probe fits in: the cavity's
    /// inner surface is buried, and left out.
    #[test]
    fn buried_cavities_have_no_surface() {
        let shell = 8.0;
        let count = 600;
        let balls: Vec<Ball> = (0..count)
            .map(|i| {
                // Fibonacci sphere.
                let t = (i as f32 + 0.5) / count as f32;
                let z = 1.0 - 2.0 * t;
                let rho = (1.0 - z * z).sqrt();
                let phi = i as f32 * PI * (3.0 - 5f32.sqrt());
                ball(
                    shell * rho * phi.cos(),
                    shell * rho * phi.sin(),
                    shell * z,
                    1.7,
                    i,
                )
            })
            .collect();
        let mesh = solvent_excluded(&balls, PROBE_RADIUS, GRID_SPACING);
        assert!(!mesh.is_empty());
        let innermost = mesh
            .positions
            .iter()
            .map(|p| p.length())
            .fold(f32::MAX, f32::min);
        assert!(
            innermost > shell,
            "a vertex at {innermost} Å from the centre"
        );
    }

    /// Crambin (1EJG), heavy atoms. What makes a point of the SES: a probe
    /// can touch it there, so the probe placed one radius out along the
    /// vertex's normal overlaps no atom (to a fraction of the grid where
    /// three atoms wedge it). No vertex is inside an atom; the surface is
    /// closed but for a few grid-ambiguous edges; and the area converges
    /// with the grid spacing.
    #[test]
    fn crambin_surface() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/structures/1EJG.pdb");
        let mut arena = Arena::new();
        mold_mol::io::read_file(&mut arena, &path, &Default::default()).expect("fixture");
        let heavy: Vec<u32> = (0..arena.atom_count() as u32)
            .filter(|&a| arena.elements()[a as usize].atomic_number() > 1)
            .collect();
        let start = std::time::Instant::now();
        let mesh = molecular_surface(&arena, &heavy);
        let area = mesh.area();
        eprintln!(
            "1EJG: {} heavy atoms, {} vertices, {} triangles, {area:.0} Å² in {:?}",
            heavy.len(),
            mesh.positions.len(),
            mesh.triangles.len(),
            start.elapsed()
        );
        let positions = arena.positions();
        for &v in &mesh.positions {
            for &a in &heavy {
                let c = Vec3::from(positions[a as usize]);
                let r = vdw_radius(arena.elements()[a as usize]);
                assert!(v.distance(c) > r - 0.05, "vertex {v} inside atom {a}");
            }
        }
        assert!(heavy.contains(&mesh.atoms[0]));
        // Contact and saddle vertices are exact; a vertex wedged between
        // three atoms stays where the grid put it, within a fraction of a
        // grid spacing.
        let mut loose = 0;
        for (v, n) in mesh.positions.iter().zip(&mesh.normals) {
            let q = *v + *n * PROBE_RADIUS;
            let overlap = heavy
                .iter()
                .map(|&a| {
                    let c = Vec3::from(positions[a as usize]);
                    vdw_radius(arena.elements()[a as usize]) + PROBE_RADIUS - q.distance(c)
                })
                .fold(f32::MIN, f32::max);
            assert!(
                overlap < 0.3,
                "the probe touching {v} overlaps an atom by {overlap}"
            );
            if overlap > 0.08 {
                loose += 1;
            }
        }
        eprintln!(
            "1EJG: {loose} of {} vertices off by over 0.08 Å",
            mesh.positions.len()
        );
        assert!(loose * 200 < mesh.positions.len(), "{loose}");
        let balls: Vec<Ball> = heavy
            .iter()
            .map(|&a| Ball {
                center: Vec3::from(positions[a as usize]),
                radius: vdw_radius(arena.elements()[a as usize]),
                atom: a,
            })
            .collect();
        let fine = solvent_excluded(&balls, PROBE_RADIUS, 0.3).area();
        eprintln!("1EJG: {fine:.0} Å² at 0.3 Å");
        assert!(
            (area / fine - 1.0).abs() < 0.02,
            "{area} at 0.5 Å, {fine} at 0.3 Å"
        );
        let open = {
            let mut edges = std::collections::HashMap::new();
            for t in &mesh.triangles {
                for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                    *edges.entry((a.min(b), a.max(b))).or_insert(0) += 1;
                }
            }
            edges.values().filter(|&&n| n != 2).count()
        };
        assert!(
            open * 1000 < mesh.triangles.len(),
            "{open} non-manifold edges"
        );
    }
}

//! Rigid placement of a ligand in a receptor's pocket.
//!
//! The mock worker's job is to stand in for a co-folding model: give it a receptor
//! and a ligand and it must produce a pose that *looks like* a prediction. What it
//! must never do is invent chemistry. Before this module it jittered every atom by
//! up to 0.3 Å independently, which stretched bonds past the Pose Gate's ±25 %
//! tolerance: 299 of 300 demo poses failed `bond_lengths`, and the demo's gate
//! column was a wall of red that said nothing about the gate.
//!
//! So a pose here is the input ligand moved as a **rigid body** — a uniformly random
//! rotation and a translation. Bond lengths, angles and ring flatness are preserved
//! exactly, so whether a pose passes the gate is decided by *where it sits*, which
//! is what a pose gate is for.
//!
//! The site is not guessed. A naive burial scan and a LIGSITE-style PSP scan both
//! miss EGFR's ATP site by 13–19 Å on `fixtures/egfr/receptor.cif`, and a mock that
//! pretends to find pockets would be inventing exactly the science this worker is
//! here to avoid. The caller says where the pocket is (`pocket` in the job spec);
//! a ligand that already touches the receptor keeps its own place.

use crate::Rng;

/// How a pose is placed. Distances in Å.
#[derive(Debug, Clone, Copy)]
pub struct Placement {
    /// Largest offset of the pose's centroid from the anchor point.
    pub jitter: f64,
    /// Rigid placements tried before the least bad one is kept.
    pub tries: u32,
    /// A heavy-atom pair closer than this counts as a clash. The default sits just
    /// above the Pose Gate's own cutoff for two carbons (0.75 × 3.4 Å vdW sum), so
    /// an accepted placement passes `minimum_distance_to_protein`.
    pub clash_distance: f64,
    /// A pose must have at least one heavy atom this close to the receptor, or it
    /// is floating in solvent rather than bound.
    pub contact_distance: f64,
    /// Largest rotation, in radians. `None` is a uniformly random orientation,
    /// which is right when putting a ligand into a pocket it was never in. A pose
    /// that is already bound is **perturbed**, not re-oriented: spinning a ligand
    /// inside a closed cleft only ever produces clashes.
    pub rotation_limit: Option<f64>,
    /// How often a pose is drawn **sloppily**: moved further and kept as it falls,
    /// with no search for a fit.
    ///
    /// A sampler's output is not uniformly good, and a gate column that reads `pass`
    /// 300 times says as little as one that reads `fail` 300 times. This is the one
    /// knob that decides the mix — and it decides how the *poses* are drawn, never
    /// what the gate makes of them: a sloppy pose that happens to land well still
    /// passes.
    pub sloppy_fraction: f64,
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            jitter: 1.5,
            tries: 24,
            clash_distance: 2.7,
            contact_distance: 4.5,
            rotation_limit: None,
            sloppy_fraction: 0.35,
        }
    }
}

impl Placement {
    /// The settings for perturbing a pose that already sits where it belongs: a
    /// small shift and a small turn, the "perturbed crystal pose" of the fixtures.
    pub fn perturbation() -> Placement {
        Placement {
            jitter: 0.4,
            rotation_limit: Some(10_f64.to_radians()),
            ..Placement::default()
        }
    }
}

/// How well a placement sits against the receptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fit {
    pub clashes: usize,
    pub contacts: usize,
}

impl Fit {
    /// Touching the receptor without running into it.
    pub fn is_bound(&self) -> bool {
        self.clashes == 0 && self.contacts > 0
    }

    /// Ordering key: fewer clashes first, then more contacts.
    fn rank(&self) -> (usize, isize) {
        (self.clashes, -(self.contacts as isize))
    }
}

/// A uniform grid over the receptor's heavy atoms, for radius queries without a
/// dependency on a KD-tree crate (`geom` owns that, and lives above this worker).
#[derive(Debug)]
pub struct Receptor {
    cell: f64,
    min: [f64; 3],
    dims: [i64; 3],
    buckets: Vec<Vec<[f64; 3]>>,
}

impl Receptor {
    /// `reach` is the largest radius any query will use; cells are that big, so a
    /// query scans 27 of them.
    pub fn new(points: &[[f64; 3]], reach: f64) -> Receptor {
        let cell = reach.max(1.0);
        let mut min = [f64::MAX; 3];
        let mut max = [f64::MIN; 3];
        for p in points {
            for a in 0..3 {
                min[a] = min[a].min(p[a]);
                max[a] = max[a].max(p[a]);
            }
        }
        if points.is_empty() {
            min = [0.0; 3];
            max = [0.0; 3];
        }
        let dims = [0, 1, 2].map(|a| (((max[a] - min[a]) / cell).floor() as i64) + 1);
        let mut grid = Receptor {
            cell,
            min,
            dims,
            buckets: vec![Vec::new(); (dims[0] * dims[1] * dims[2]).max(1) as usize],
        };
        for p in points {
            let c = grid.cell_of(*p);
            if let Some(i) = grid.bucket_index(c) {
                grid.buckets[i].push(*p);
            }
        }
        grid
    }

    pub fn is_empty(&self) -> bool {
        self.buckets.iter().all(|b| b.is_empty())
    }

    fn cell_of(&self, p: [f64; 3]) -> [i64; 3] {
        [0, 1, 2].map(|a| ((p[a] - self.min[a]) / self.cell).floor() as i64)
    }

    fn bucket_index(&self, c: [i64; 3]) -> Option<usize> {
        if (0..3).any(|a| c[a] < 0 || c[a] >= self.dims[a]) {
            return None;
        }
        Some(((c[0] * self.dims[1] + c[1]) * self.dims[2] + c[2]) as usize)
    }

    /// Squared distance to the nearest receptor atom within one cell's reach, if any.
    fn nearest_sq(&self, p: [f64; 3]) -> Option<f64> {
        let c = self.cell_of(p);
        let mut best: Option<f64> = None;
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let Some(i) = self.bucket_index([c[0] + dx, c[1] + dy, c[2] + dz]) else {
                        continue;
                    };
                    for q in &self.buckets[i] {
                        let d = (0..3).map(|a| (p[a] - q[a]).powi(2)).sum::<f64>();
                        if best.is_none_or(|b| d < b) {
                            best = Some(d);
                        }
                    }
                }
            }
        }
        best
    }

    /// The mean position of the receptor atoms around `pose`, within one cell's
    /// reach. The direction from it to the pose is "outwards" from the protein.
    fn local_centre(&self, pose: &[[f64; 3]]) -> Option<[f64; 3]> {
        let mut sum = [0.0; 3];
        let mut n = 0usize;
        for p in pose {
            let c = self.cell_of(*p);
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        let Some(i) = self.bucket_index([c[0] + dx, c[1] + dy, c[2] + dz]) else {
                            continue;
                        };
                        for q in &self.buckets[i] {
                            for a in 0..3 {
                                sum[a] += q[a];
                            }
                            n += 1;
                        }
                    }
                }
            }
        }
        (n > 0).then(|| sum.map(|v| v / n as f64))
    }

    /// How a whole pose sits: clashing atoms, and atoms in contact.
    pub fn fit(&self, pose: &[[f64; 3]], cfg: &Placement) -> Fit {
        let clash = cfg.clash_distance.powi(2);
        let contact = cfg.contact_distance.powi(2);
        let mut fit = Fit {
            clashes: 0,
            contacts: 0,
        };
        for p in pose {
            let Some(d) = self.nearest_sq(*p) else {
                continue;
            };
            if d < clash {
                fit.clashes += 1;
            }
            if d < contact {
                fit.contacts += 1;
            }
        }
        fit
    }
}

/// The centroid of a set of points; the origin for an empty one.
pub fn centroid(points: &[[f64; 3]]) -> [f64; 3] {
    if points.is_empty() {
        return [0.0; 3];
    }
    let mut c = [0.0; 3];
    for p in points {
        for a in 0..3 {
            c[a] += p[a];
        }
    }
    c.map(|v| v / points.len() as f64)
}

/// A rotation as a 3×3 matrix: uniformly random (Shoemake 1992), or about a random
/// axis by at most `limit` radians.
fn rotation(rng: &mut Rng, limit: Option<f64>) -> [[f64; 3]; 3] {
    let (x, y, z, w) = match limit {
        Some(limit) => {
            // A random axis, and an angle whose cube-root distribution keeps small
            // turns from bunching at the limit.
            let (axis, norm) = loop {
                let a = [0, 1, 2].map(|_| 2.0 * rng.unit() - 1.0);
                let n = a.iter().map(|v| v * v).sum::<f64>().sqrt();
                if n > 1e-6 && n <= 1.0 {
                    break (a, n);
                }
            };
            let angle = limit * rng.unit().cbrt();
            let s = (angle / 2.0).sin();
            (
                axis[0] / norm * s,
                axis[1] / norm * s,
                axis[2] / norm * s,
                (angle / 2.0).cos(),
            )
        }
        None => {
            let (u1, u2, u3) = (rng.unit(), rng.unit(), rng.unit());
            let (s1, s2) = ((1.0 - u1).sqrt(), u1.sqrt());
            let (t1, t2) = (std::f64::consts::TAU * u2, std::f64::consts::TAU * u3);
            (s1 * t1.sin(), s1 * t1.cos(), s2 * t2.sin(), s2 * t2.cos())
        }
    };
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - z * w),
            2.0 * (x * z + y * w),
        ],
        [
            2.0 * (x * y + z * w),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - x * w),
        ],
        [
            2.0 * (x * z - y * w),
            2.0 * (y * z + x * w),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

/// A uniform point in the ball of radius `r`.
fn in_ball(rng: &mut Rng, r: f64) -> [f64; 3] {
    loop {
        let p = [0, 1, 2].map(|_| 2.0 * rng.unit() - 1.0);
        if p.iter().map(|v| v * v).sum::<f64>() <= 1.0 {
            return p.map(|v| v * r);
        }
    }
}

/// A sloppy pose's freedom: further out, turned further, and taken as it falls.
fn loosened(cfg: &Placement) -> Placement {
    Placement {
        jitter: cfg.jitter * 4.0,
        rotation_limit: cfg
            .rotation_limit
            .map(|r| (r * 6.0).min(std::f64::consts::PI)),
        ..*cfg
    }
}

/// One rigid placement: rotate about the ligand's centroid, then put that centroid
/// at `anchor` offset by up to `cfg.jitter`.
fn rigid(ligand: &[[f64; 3]], anchor: [f64; 3], rng: &mut Rng, cfg: &Placement) -> Vec<[f64; 3]> {
    let m = rotation(rng, cfg.rotation_limit);
    let offset = in_ball(rng, cfg.jitter);
    let c = centroid(ligand);
    ligand
        .iter()
        .map(|p| {
            let v = [p[0] - c[0], p[1] - c[1], p[2] - c[2]];
            [0, 1, 2]
                .map(|a| m[a][0] * v[0] + m[a][1] * v[1] + m[a][2] * v[2] + anchor[a] + offset[a])
        })
        .collect()
}

/// A pose: the ligand rotated and moved to `anchor`, rigidly.
///
/// With a receptor, up to `cfg.tries` placements are drawn and the first that
/// touches the receptor without clashing wins; if none does, the least bad one is
/// kept, so a cramped pocket yields a pose the gate will fail rather than no pose at
/// all. Without one, the first placement is taken.
///
/// Deterministic in `rng`: the same seed gives the same coordinates.
pub fn place(
    ligand: &[[f64; 3]],
    anchor: [f64; 3],
    rng: &mut Rng,
    cfg: &Placement,
    receptor: Option<&Receptor>,
) -> (Vec<[f64; 3]>, Option<Fit>) {
    // Drawn first, so a pose's quality does not depend on how many tries the search
    // then takes.
    let sloppy = rng.unit() < cfg.sloppy_fraction;
    let cfg = &if sloppy { loosened(cfg) } else { *cfg };
    let Some(receptor) = receptor.filter(|r| !r.is_empty()) else {
        return (rigid(ligand, anchor, rng, cfg), None);
    };
    if sloppy {
        let pose = rigid(ligand, anchor, rng, cfg);
        let fit = receptor.fit(&pose, cfg);
        return (pose, Some(fit));
    }
    let mut best: Option<(Vec<[f64; 3]>, Fit)> = None;
    for _ in 0..cfg.tries.max(1) {
        let pose = rigid(ligand, anchor, rng, cfg);
        let fit = receptor.fit(&pose, cfg);
        if fit.is_bound() {
            return (pose, Some(fit));
        }
        if best.as_ref().is_none_or(|(_, b)| fit.rank() < b.rank()) {
            best = Some((pose, fit));
        }
    }
    let (pose, fit) = best.expect("at least one try");
    if fit.is_bound() {
        return (pose, Some(fit));
    }
    // Nothing fitted. Rather than keep a pose driven into the protein, slide it
    // straight out until it stops clashing: a ligand resting at the mouth of a
    // pocket is a pose a sampler could plausibly return, and one the gate can judge
    // on its merits. Rigid, so the chemistry is still untouched.
    match relieve(&pose, receptor, cfg) {
        Some((moved, fit)) => (moved, Some(fit)),
        None => (pose, Some(fit)),
    }
}

/// Slide `pose` away from the protein in steps until it no longer clashes.
fn relieve(
    pose: &[[f64; 3]],
    receptor: &Receptor,
    cfg: &Placement,
) -> Option<(Vec<[f64; 3]>, Fit)> {
    let centre = receptor.local_centre(pose)?;
    let c = centroid(pose);
    let mut dir = [0, 1, 2].map(|a| c[a] - centre[a]);
    let norm = dir.iter().map(|v| v * v).sum::<f64>().sqrt();
    if norm < 1e-6 {
        return None;
    }
    for d in &mut dir {
        *d /= norm;
    }
    const STEP: f64 = 0.4;
    const STEPS: usize = 24;
    for i in 1..=STEPS {
        let d = STEP * i as f64;
        let moved: Vec<[f64; 3]> = pose
            .iter()
            .map(|p| [0, 1, 2].map(|a| p[a] + dir[a] * d))
            .collect();
        let fit = receptor.fit(&moved, cfg);
        if fit.is_bound() {
            return Some((moved, fit));
        }
        if fit.contacts == 0 {
            // Past the surface: the step before was as close as it gets.
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ligand with a little internal structure: a 4-atom chain, 1.4 Å bonds.
    fn ligand() -> Vec<[f64; 3]> {
        vec![
            [0.0, 0.0, 0.0],
            [1.4, 0.0, 0.0],
            [2.8, 0.0, 0.0],
            [2.8, 1.4, 0.0],
        ]
    }

    fn distances(p: &[[f64; 3]]) -> Vec<f64> {
        let mut out = Vec::new();
        for i in 0..p.len() {
            for j in i + 1..p.len() {
                out.push(
                    (0..3)
                        .map(|a| (p[i][a] - p[j][a]).powi(2))
                        .sum::<f64>()
                        .sqrt(),
                );
            }
        }
        out
    }

    /// The whole point of the module: a pose is the ligand moved, not deformed.
    /// This is what the per-atom jitter it replaced could not promise.
    #[test]
    fn a_placement_is_rigid_so_the_geometry_survives_exactly() {
        let lig = ligand();
        let before = distances(&lig);
        let mut rng = Rng::new(7, 0, 0);
        for _ in 0..50 {
            let (pose, _) = place(
                &lig,
                [10.0, 0.0, 0.0],
                &mut rng,
                &Placement::default(),
                None,
            );
            for (a, b) in distances(&pose).iter().zip(&before) {
                assert!(
                    (a - b).abs() < 1e-9,
                    "a rigid move keeps every distance: {a} vs {b}"
                );
            }
        }
    }

    #[test]
    fn the_same_seed_gives_the_same_pose() {
        let lig = ligand();
        let cfg = Placement::default();
        let a = place(&lig, [1.0, 2.0, 3.0], &mut Rng::new(7, 1, 2), &cfg, None).0;
        let b = place(&lig, [1.0, 2.0, 3.0], &mut Rng::new(7, 1, 2), &cfg, None).0;
        let c = place(&lig, [1.0, 2.0, 3.0], &mut Rng::new(7, 1, 3), &cfg, None).0;
        assert_eq!(a, b, "same seed, same coordinates");
        assert_ne!(a, c, "a different sample is a different pose");
    }

    #[test]
    fn the_pose_lands_on_the_anchor_within_the_jitter() {
        let lig = ligand();
        let cfg = Placement {
            sloppy_fraction: 0.0,
            ..Placement::default()
        };
        let mut rng = Rng::new(1, 0, 0);
        let anchor = [-5.0, 200.0, 12.5];
        for _ in 0..50 {
            let (pose, _) = place(&lig, anchor, &mut rng, &cfg, None);
            let c = centroid(&pose);
            let d = (0..3)
                .map(|a| (c[a] - anchor[a]).powi(2))
                .sum::<f64>()
                .sqrt();
            assert!(d <= cfg.jitter + 1e-9, "centroid {d} Å from the anchor");
        }
    }

    /// The mix the gate is there to show: sloppy poses go further out, careful ones
    /// stay on the anchor. Neither is ever deformed.
    #[test]
    fn a_sloppy_pose_travels_further_than_a_careful_one() {
        let lig = ligand();
        let anchor = [0.0; 3];
        let far = |fraction: f64| {
            let cfg = Placement {
                sloppy_fraction: fraction,
                ..Placement::default()
            };
            let mut rng = Rng::new(9, 0, 0);
            (0..60)
                .map(|_| {
                    let (pose, _) = place(&lig, anchor, &mut rng, &cfg, None);
                    let c = centroid(&pose);
                    (0..3).map(|a| c[a] * c[a]).sum::<f64>().sqrt()
                })
                .fold(0.0_f64, f64::max)
        };
        let careful = far(0.0);
        let sloppy = far(1.0);
        assert!(careful <= Placement::default().jitter + 1e-9, "{careful}");
        assert!(
            sloppy > careful * 2.0,
            "sloppy {sloppy} Å should reach well past careful {careful} Å"
        );
    }

    /// Every pose is drawn the same way whatever the receptor does, so the fraction
    /// is a property of the sampler and not of the pocket.
    #[test]
    fn the_sloppy_fraction_is_about_the_sampler_not_the_gate() {
        let lig = ligand();
        let mut rng = Rng::new(4, 0, 0);
        let cfg = Placement {
            sloppy_fraction: 0.5,
            ..Placement::default()
        };
        let far = (0..200)
            .filter(|_| {
                let (pose, _) = place(&lig, [0.0; 3], &mut rng, &cfg, None);
                let c = centroid(&pose);
                (0..3).map(|a| c[a] * c[a]).sum::<f64>().sqrt() > cfg.jitter
            })
            .count();
        assert!(
            (70..130).contains(&far),
            "about half of 200 poses should be sloppy, got {far}"
        );
    }

    /// A wall of atoms on one side: the search must find the free side.
    #[test]
    fn a_placement_avoids_the_receptor_when_a_free_orientation_exists() {
        let mut wall = Vec::new();
        let mut x = -8.0;
        while x <= 8.0 {
            let mut z = -8.0;
            while z <= 8.0 {
                wall.push([x, -4.0, z]);
                z += 1.0;
            }
            x += 1.0;
        }
        let cfg = Placement::default();
        let receptor = Receptor::new(&wall, cfg.contact_distance);
        let mut rng = Rng::new(3, 0, 0);
        let (pose, fit) = place(&ligand(), [0.0, -0.5, 0.0], &mut rng, &cfg, Some(&receptor));
        let fit = fit.expect("a receptor was given");
        assert!(fit.is_bound(), "touching, not clashing: {fit:?}");
        for p in &pose {
            assert!(
                p[1] > -4.0 + cfg.clash_distance - 1e-9,
                "above the wall: {p:?}"
            );
        }
    }

    /// An anchor buried in solid protein: no orientation fits, so the pose is slid
    /// straight out until it rests against the surface. A ligand at the mouth of a
    /// pocket is a pose a sampler could return; one driven through the protein is
    /// not. Either way it is still rigid.
    #[test]
    fn a_buried_anchor_is_relieved_outwards_and_stays_rigid() {
        let mut block = Vec::new();
        for i in -6..=6 {
            for j in -6..=6 {
                for k in -6..=6 {
                    block.push([f64::from(i), f64::from(j), f64::from(k)]);
                }
            }
        }
        let cfg = Placement {
            sloppy_fraction: 0.0,
            ..Placement::default()
        };
        let receptor = Receptor::new(&block, cfg.contact_distance);
        let lig = ligand();
        let before = distances(&lig);
        let (pose, fit) = place(
            &lig,
            [0.0; 3],
            &mut Rng::new(5, 0, 0),
            &cfg,
            Some(&receptor),
        );
        let fit = fit.expect("a receptor was given");
        assert!(fit.is_bound(), "slid out to the surface: {fit:?}");
        let c = centroid(&pose);
        let out = (0..3).map(|a| c[a] * c[a]).sum::<f64>().sqrt();
        assert!(
            out > 6.0,
            "centroid left the block: {out:.2} Å from its centre"
        );
        for (a, b) in distances(&pose).iter().zip(&before) {
            assert!((a - b).abs() < 1e-9, "still rigid");
        }
    }

    /// A sloppy pose is kept as it falls, clashes and all: that is what makes the
    /// gate column a mix rather than a wall of one verdict.
    #[test]
    fn a_sloppy_pose_is_not_relieved() {
        let mut block = Vec::new();
        for i in -6..=6 {
            for j in -6..=6 {
                for k in -6..=6 {
                    block.push([f64::from(i), f64::from(j), f64::from(k)]);
                }
            }
        }
        let cfg = Placement {
            sloppy_fraction: 1.0,
            ..Placement::default()
        };
        let receptor = Receptor::new(&block, cfg.contact_distance);
        let mut rng = Rng::new(5, 0, 0);
        let clashing = (0..20)
            .filter(|_| {
                let (_, fit) = place(&ligand(), [0.0; 3], &mut rng, &cfg, Some(&receptor));
                fit.expect("a receptor was given").clashes > 0
            })
            .count();
        assert!(clashing > 10, "most sloppy poses in a solid block clash");
    }

    #[test]
    fn the_grid_finds_the_same_neighbours_as_brute_force() {
        let mut rng = Rng::new(11, 0, 0);
        let points: Vec<[f64; 3]> = (0..400)
            .map(|_| [0, 1, 2].map(|_| 40.0 * rng.unit() - 20.0))
            .collect();
        let cfg = Placement::default();
        let grid = Receptor::new(&points, cfg.contact_distance);
        for _ in 0..200 {
            let p = [0, 1, 2].map(|_| 44.0 * rng.unit() - 22.0);
            let brute = points
                .iter()
                .map(|q| (0..3).map(|a| (p[a] - q[a]).powi(2)).sum::<f64>())
                .fold(f64::MAX, f64::min);
            let fit = grid.fit(&[p], &cfg);
            assert_eq!(
                fit.clashes,
                usize::from(brute < cfg.clash_distance.powi(2)),
                "clash agrees with brute force at {p:?}"
            );
            assert_eq!(
                fit.contacts,
                usize::from(brute < cfg.contact_distance.powi(2)),
                "contact agrees with brute force at {p:?}"
            );
        }
    }
}

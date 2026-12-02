//! Framing poses rather than the scene: what "fit this pose" looks at.
//!
//! A pose is framed on its **ligands** (falling back to its other non-water
//! atoms, then to every atom), never on the receptor it sits in, and the
//! sphere is grown by a margin so the pocket around it stays in view. The
//! camera keeps its viewing direction ([`OrbitCamera::fit`]); only the target
//! and the distance change.
//!
//! GPUI-free and GPU-free: everything here reads the arena and the atom
//! classes, so it is tested headless.
//!
//! [`OrbitCamera::fit`]: crate::OrbitCamera::fit

use mold_mol::{Arena, PoseId};

use crate::camera::BoundingSphere;
use crate::layer::AtomClass;
use crate::scene::BOUNDS_PAD;

/// Added to the radius of the framed atoms, Å: about the pocket's first shell
/// (the presets' pocket side chains are taken at 5 Å, the pocket surface at
/// 6 Å), so the residues lining a ligand stay on screen around it.
pub const FOCUS_MARGIN: f32 = 6.0;

/// The smallest framed radius, Å: a single atom or an ion is shown with its
/// surroundings, not blown up to fill the view.
pub const MIN_FOCUS_RADIUS: f32 = 8.0;

/// The atoms a pose is framed on: its ligands; if it has none, its atoms other
/// than water; if it has none either, all of its atoms. Global indices; empty
/// for an unknown pose.
pub fn focus_atoms(arena: &Arena, classes: &[AtomClass], pose: PoseId) -> Vec<u32> {
    let Some(pose) = arena.pose(pose) else {
        return Vec::new();
    };
    let range = pose.atoms.start as u32..pose.atoms.end as u32;
    let class = |a: u32| classes.get(a as usize).copied();
    let ligands: Vec<u32> = range
        .clone()
        .filter(|&a| class(a) == Some(AtomClass::Ligand))
        .collect();
    if !ligands.is_empty() {
        return ligands;
    }
    let dry: Vec<u32> = range
        .clone()
        .filter(|&a| class(a) != Some(AtomClass::Water))
        .collect();
    if !dry.is_empty() {
        return dry;
    }
    range.collect()
}

/// The sphere around the [focus atoms](focus_atoms) of every pose in `poses`
/// (their union), padded by about the largest van der Waals radius like
/// [`Scene::visible_bounds`](crate::Scene::visible_bounds). Unknown poses are
/// skipped; `None` when no atom is left.
pub fn focus_bounds(
    arena: &Arena,
    classes: &[AtomClass],
    poses: &[PoseId],
) -> Option<BoundingSphere> {
    let positions = arena.positions();
    let points: Vec<[f32; 3]> = poses
        .iter()
        .flat_map(|&pose| focus_atoms(arena, classes, pose))
        .map(|a| positions[a as usize])
        .collect();
    BoundingSphere::from_points(&points, BOUNDS_PAD)
}

/// What the camera fits for focus `bounds`: the same centre, grown by
/// [`FOCUS_MARGIN`] and at least [`MIN_FOCUS_RADIUS`].
pub fn focus_framing(bounds: BoundingSphere) -> BoundingSphere {
    BoundingSphere {
        center: bounds.center,
        radius: (bounds.radius + FOCUS_MARGIN).max(MIN_FOCUS_RADIUS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::OrbitCamera;
    use crate::layer::classify;
    use glam::{Vec2, Vec3};
    use mold_mol::{AtomName, AtomRecord, Element};
    use std::path::Path;

    const W: f32 = 1280.0;
    const H: f32 = 800.0;

    /// Whether `point` lies inside `sphere` (with a small tolerance).
    fn contains(sphere: BoundingSphere, point: Vec3) -> bool {
        (point - sphere.center).length() <= sphere.radius + 1e-3
    }

    fn fixture(relative: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(relative)
    }

    /// The app's layout: the receptor alone as pose 0, then ligand poses.
    fn receptor_then_ligands(shifts: &[[f32; 3]]) -> Arena {
        let mut arena = Arena::new();
        mold_mol::io::read_file(
            &mut arena,
            fixture("egfr/receptor.cif"),
            &Default::default(),
        )
        .expect("receptor.cif reads");
        for shift in shifts {
            let first = arena.pose_count();
            mold_mol::sdf::read_sdf_file(&mut arena, fixture("egfr/reference_ligand.sdf"))
                .expect("reference_ligand.sdf reads");
            for pose in first..arena.pose_count() {
                for p in arena.pose_positions_mut(PoseId(pose as u32)).unwrap() {
                    for (c, s) in p.iter_mut().zip(shift) {
                        *c += s;
                    }
                }
            }
        }
        arena
    }

    fn points(arena: &Arena, atoms: impl IntoIterator<Item = usize>) -> Vec<Vec3> {
        atoms
            .into_iter()
            .map(|a| Vec3::from(arena.positions()[a]))
            .collect()
    }

    fn atom(name: &str, element: Element, position: [f32; 3]) -> AtomRecord {
        AtomRecord {
            name: AtomName::new(name).unwrap(),
            element,
            position,
            b_factor: 0.0,
            occupancy: 1.0,
            formal_charge: 0,
        }
    }

    #[test]
    fn one_pose_is_framed_on_its_ligand_not_the_receptor() {
        let arena = receptor_then_ligands(&[[0.0; 3]]);
        let classes = classify(&arena);
        let ligand = arena.pose(PoseId(1)).unwrap().atoms.clone();
        let bounds = focus_bounds(&arena, &classes, &[PoseId(1)]).expect("a ligand");
        let expected =
            BoundingSphere::from_points(&arena.positions()[ligand.clone()], BOUNDS_PAD).unwrap();
        assert_eq!(bounds, expected);
        assert!(
            points(&arena, ligand)
                .into_iter()
                .all(|p| contains(bounds, p))
        );
        // The receptor is not what is framed: its bounds are several times
        // larger and two thirds of its atoms fall outside even the
        // framing sphere.
        let receptor = arena.pose(PoseId(0)).unwrap().atoms.clone();
        let whole = BoundingSphere::from_points(&arena.positions()[receptor.clone()], 0.0).unwrap();
        let framing = focus_framing(bounds);
        assert!(
            whole.radius > 2.0 * framing.radius,
            "{whole:?} vs {framing:?}"
        );
        let inside = points(&arena, receptor.clone())
            .into_iter()
            .filter(|&p| contains(framing, p))
            .count();
        assert!(
            inside * 3 < receptor.len(),
            "{inside} of {} receptor atoms inside the framing",
            receptor.len()
        );
        // ... but the pocket around the ligand is: residues lining it
        // (within 4 Å of a ligand atom) are inside the framing sphere.
        let ligand_points = points(&arena, arena.pose(PoseId(1)).unwrap().atoms.clone());
        let lining: Vec<Vec3> = points(&arena, receptor)
            .into_iter()
            .filter(|p| ligand_points.iter().any(|l| l.distance(*p) < 4.0))
            .collect();
        assert!(lining.len() > 20, "{} lining atoms", lining.len());
        assert!(lining.iter().all(|&p| contains(framing, p)));
    }

    #[test]
    fn a_co_folded_complex_is_framed_on_its_ligand() {
        // One pose holding receptor and ligand together (a co-folded sample).
        let mut arena = Arena::new();
        mold_mol::io::read_file(
            &mut arena,
            fixture("egfr/reference.cif"),
            &Default::default(),
        )
        .expect("reference.cif reads");
        let classes = classify(&arena);
        let atoms = focus_atoms(&arena, &classes, PoseId(0));
        assert_eq!(atoms.len(), 31, "gefitinib's heavy atoms");
        assert!(
            atoms
                .iter()
                .all(|&a| classes[a as usize] == AtomClass::Ligand)
        );
    }

    #[test]
    fn several_poses_are_framed_together() {
        let arena = receptor_then_ligands(&[[0.0; 3], [12.0, 0.0, 0.0], [0.0, -9.0, 4.0]]);
        let classes = classify(&arena);
        let poses = [PoseId(1), PoseId(3)];
        let union = focus_bounds(&arena, &classes, &poses).unwrap();
        for pose in poses {
            let one = focus_bounds(&arena, &classes, &[pose]).unwrap();
            assert!(union.radius > one.radius);
            for p in points(&arena, arena.pose(pose).unwrap().atoms.clone()) {
                assert!(contains(union, p), "{pose:?}: {p} outside {union:?}");
            }
        }
        // Pose 2 is not in the selection and lies outside its bounds.
        let other = points(&arena, arena.pose(PoseId(2)).unwrap().atoms.clone());
        assert!(other.iter().any(|&p| !contains(union, p)));
        // Unknown poses are skipped; none known: nothing to frame.
        assert_eq!(
            focus_bounds(&arena, &classes, &[PoseId(1), PoseId(99)]),
            focus_bounds(&arena, &classes, &[PoseId(1)])
        );
        assert_eq!(focus_bounds(&arena, &classes, &[PoseId(99)]), None);
        assert_eq!(focus_bounds(&arena, &classes, &[]), None);
    }

    #[test]
    fn a_receptor_alone_is_framed_whole() {
        let arena = receptor_then_ligands(&[]);
        let classes = classify(&arena);
        let atoms = focus_atoms(&arena, &classes, PoseId(0));
        let water = classes.iter().filter(|c| **c == AtomClass::Water).count();
        assert_eq!(atoms.len(), arena.atom_count() - water);
    }

    #[test]
    fn a_single_atom_gets_the_minimum_framing() {
        let mut arena = Arena::new();
        let mut b = arena.begin_pose("ion");
        b.add_chain("A");
        b.add_residue("ZN", 1, None, true);
        b.add_atom(atom("ZN", Element(30), [3.0, -1.0, 2.0]));
        b.finish();
        let classes = classify(&arena);
        let bounds = focus_bounds(&arena, &classes, &[PoseId(0)]).unwrap();
        assert_eq!(bounds.center, Vec3::new(3.0, -1.0, 2.0));
        assert_eq!(bounds.radius, BOUNDS_PAD);
        let framing = focus_framing(bounds);
        assert_eq!(framing.radius, MIN_FOCUS_RADIUS);

        let mut camera = OrbitCamera::default();
        camera.fit(framing, W / H);
        assert!(camera.distance.is_finite() && camera.distance > MIN_FOCUS_RADIUS);
        let pixel = camera.project(bounds.center, W, H).unwrap();
        assert!((pixel - Vec2::new(W, H) * 0.5).length() < 0.5);
    }

    /// The fit keeps where the camera looks from, centres the pose and frames
    /// it with its margin: the ligand fills a good part of the view but not
    /// all of it.
    #[test]
    fn fitting_a_pose_keeps_the_direction_and_centres_it() {
        let arena = receptor_then_ligands(&[[0.0; 3]]);
        let classes = classify(&arena);
        let bounds = focus_bounds(&arena, &classes, &[PoseId(1)]).unwrap();
        for orthographic in [false, true] {
            let mut camera = OrbitCamera {
                yaw: -2.3,
                pitch: 0.7,
                distance: 140.0,
                orthographic,
                ..OrbitCamera::default()
            };
            let forward = camera.forward();
            camera.fit(focus_framing(bounds), W / H);
            assert_eq!((camera.yaw, camera.pitch), (-2.3, 0.7));
            assert!((camera.forward() - forward).length() < 1e-5);
            assert_eq!(camera.target, bounds.center);
            assert!(camera.distance < 140.0, "moved in: {}", camera.distance);

            let (mut min, mut max) = (Vec2::splat(f32::MAX), Vec2::splat(f32::MIN));
            for p in points(&arena, arena.pose(PoseId(1)).unwrap().atoms.clone()) {
                let px = camera.project(p, W, H).expect("in front");
                min = min.min(px);
                max = max.max(px);
            }
            assert!(min.x > 0.0 && min.y > 0.0 && max.x < W && max.y < H);
            let fill = ((max - min) / Vec2::new(W, H)).max_element();
            assert!(
                (0.2..0.8).contains(&fill),
                "ortho {orthographic}: the ligand spans {fill} of the view"
            );
        }
    }
}

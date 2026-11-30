//! Pick round-trip: render offscreen, read the atom id back at a pixel, and
//! check it against an exact CPU ray cast. Skips with no adapter.

mod common;

use glam::Vec3;
use mold_mol::{Arena, PoseId};
use mold_render::ray::{cast_sticks, ray_sphere};
use mold_render::secondary::{self, SecondaryStructure};
use mold_render::{
    AtomClass, AtomSet, ColorScheme, FrameParams, Gpu, Layer, OFFSCREEN_FORMAT, OffscreenTarget,
    OrbitCamera, Pick, Renderer, Representation, Scene, Style, classify, guess_bonds, pick, preset,
};

const WIDTH: u32 = 480;
const HEIGHT: u32 = 360;

struct Setup {
    gpu: Gpu,
    renderer: Renderer,
    target: OffscreenTarget,
}

impl Setup {
    fn new(gpu: Gpu) -> Self {
        let renderer = Renderer::new(&gpu.device, OFFSCREEN_FORMAT);
        let target = OffscreenTarget::new(&gpu.device, WIDTH, HEIGHT);
        Self {
            gpu,
            renderer,
            target,
        }
    }

    fn scene(&self, arena: &Arena, representation: Representation) -> Scene {
        Scene::with_layers(
            &self.gpu.device,
            &self.renderer,
            arena,
            &preset::whole(representation),
        )
        .expect("scene")
    }

    fn render(&mut self, scene: &mut Scene, params: &FrameParams) {
        self.target.render(
            &self.gpu.device,
            &self.gpu.queue,
            &mut self.renderer,
            scene,
            params,
        );
    }

    fn pick(&self, scene: &Scene, x: f32, y: f32) -> Option<Pick> {
        pick(
            &self.gpu.device,
            &self.gpu.queue,
            &self.target.frame,
            scene,
            x,
            y,
        )
    }
}

/// The atom a ray through the centre of pixel `(x, y)` hits first (atom
/// spheres of `atoms`, plus `bonds` as sticks when the representation draws
/// them), if that is unambiguous: `Err` when a hit on another atom is within
/// 0.02 Å of the nearest one.
fn oracle(
    arena: &Arena,
    camera: &OrbitCamera,
    representation: Representation,
    atoms: std::ops::Range<usize>,
    bonds: &[[u32; 2]],
    x: u32,
    y: u32,
) -> Result<Option<u32>, ()> {
    let ray = camera.ray_through(x as f32 + 0.5, y as f32 + 0.5, WIDTH as f32, HEIGHT as f32);
    let positions = arena.positions();
    let elements = arena.elements();
    let mut hits: Vec<(u32, f32)> = atoms
        .filter_map(|i| {
            ray_sphere(
                &ray,
                Vec3::from(positions[i]),
                representation.sphere_radius(elements[i]),
            )
            .map(|t| (i as u32, t))
        })
        .collect();
    if representation.draws_sticks() {
        let radius = representation.radii().stick_radius;
        hits.extend(
            bonds
                .iter()
                .filter_map(|&bond| cast_sticks(&ray, positions, &[bond], radius)),
        );
    }
    hits.sort_by(|a, b| a.1.total_cmp(&b.1));
    let Some(&(best, t)) = hits.first() else {
        return Ok(None);
    };
    match hits.iter().find(|h| h.0 != best) {
        Some(&(_, runner_up)) if runner_up - t < 0.02 => Err(()),
        _ => Ok(Some(best)),
    }
}

/// Over a grid of pixels, the GPU id buffer agrees with an exact CPU ray cast
/// wherever the CPU answer is unambiguous: background where it misses, the
/// same atom where it hits.
#[test]
fn gpu_pick_agrees_with_cpu_ray_cast() {
    pick_agrees_with_cpu_ray_cast("gpu_pick_agrees_with_cpu_ray_cast", false);
}

/// The same with a parallel projection: rays start on the near plane and
/// share one direction.
#[test]
fn orthographic_pick_agrees_with_cpu_ray_cast() {
    pick_agrees_with_cpu_ray_cast("orthographic_pick_agrees_with_cpu_ray_cast", true);
}

fn pick_agrees_with_cpu_ray_cast(test: &str, orthographic: bool) {
    let Some(gpu) = common::gpu_or_skip(test) else {
        return;
    };
    let mut setup = Setup::new(gpu);
    let arena = common::reference_arena();
    let representation = Representation::SpaceFilling;
    let mut scene = setup.scene(&arena, representation);
    let mut camera = OrbitCamera {
        orthographic,
        ..OrbitCamera::default()
    };
    camera.fit(
        scene.visible_bounds().unwrap(),
        WIDTH as f32 / HEIGHT as f32,
    );
    setup.render(&mut scene, &FrameParams::new(camera));

    let (mut checked, mut hits, mut mismatches) = (0, 0, Vec::new());
    for y in (3..HEIGHT).step_by(12) {
        for x in (5..WIDTH).step_by(12) {
            let Ok(expected) = oracle(
                &arena,
                &camera,
                representation,
                0..arena.atom_count(),
                &[],
                x,
                y,
            ) else {
                continue;
            };
            let got = setup.pick(&scene, x as f32 + 0.5, y as f32 + 0.5);
            checked += 1;
            if expected.is_some() {
                hits += 1;
            }
            if got.map(|p| p.atom) != expected {
                mismatches.push(format!("({x}, {y}): gpu {got:?}, cpu {expected:?}"));
            }
        }
    }
    eprintln!(
        "{checked} pixels checked, {hits} on atoms, {} mismatches",
        mismatches.len()
    );
    assert!(hits > 200, "only {hits} pixels on atoms");
    // Silhouette pixels can round either way; anything more is a bug.
    assert!(
        mismatches.len() * 100 <= checked,
        "{} of {checked} picks disagree:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Two poses side by side: clicking a known atom of the second returns
/// `PoseId(1)` and that atom; hiding the pose makes the same pixel miss it.
#[test]
fn pick_returns_pose_and_atom_and_respects_visibility() {
    let Some(gpu) = common::gpu_or_skip("pick_returns_pose_and_atom_and_respects_visibility")
    else {
        return;
    };
    let mut setup = Setup::new(gpu);
    let source = common::reference_arena();
    let mut arena = Arena::new();
    common::copy_pose(&source, PoseId(0), &mut arena, "left", |p| p);
    common::copy_pose(&source, PoseId(0), &mut arena, "right", |p| {
        [p[0] + 70.0, p[1], p[2]]
    });
    let representation = Representation::SpaceFilling;
    let mut scene = setup.scene(&arena, representation);
    let camera = OrbitCamera::framing(
        scene.visible_bounds().unwrap(),
        WIDTH as f32 / HEIGHT as f32,
    );
    let params = FrameParams::new(camera);
    setup.render(&mut scene, &params);

    // Known atom: the first atom of pose 1 (in pose order) whose projected
    // centre the CPU says is unambiguously itself.
    let second = arena.pose(PoseId(1)).unwrap().atoms.clone();
    let all = 0..arena.atom_count();
    let (atom, pixel) = second
        .clone()
        .filter_map(|atom| {
            let p = camera.project(
                Vec3::from(arena.positions()[atom]),
                WIDTH as f32,
                HEIGHT as f32,
            )?;
            let (x, y) = (p.x as u32, p.y as u32);
            (x < WIDTH && y < HEIGHT).then_some((atom as u32, (x, y)))
        })
        .find(|&(atom, (x, y))| {
            oracle(&arena, &camera, representation, all.clone(), &[], x, y) == Ok(Some(atom))
        })
        .expect("some atom of pose 1 is in front");
    let (x, y) = (pixel.0 as f32 + 0.5, pixel.1 as f32 + 0.5);
    assert_eq!(
        setup.pick(&scene, x, y),
        Some(Pick {
            pose: PoseId(1),
            atom
        })
    );

    scene.show_only(Some(PoseId(0)));
    setup.render(&mut scene, &params);
    let hidden = setup.pick(&scene, x, y);
    assert!(
        hidden.is_none_or(|p| p.pose == PoseId(0)),
        "hidden pose 1 was picked: {hidden:?}"
    );
    // Outside the target is a miss, not a panic.
    assert_eq!(setup.pick(&scene, -1.0, 5.0), None);
    assert_eq!(setup.pick(&scene, WIDTH as f32, 5.0), None);
}

/// Sticks: over a grid of pixels, the GPU id buffer agrees with an exact CPU
/// ray cast against the joints and the bond capsules (each half carrying its
/// atom's id).
#[test]
fn sticks_pick_agrees_with_cpu_ray_cast() {
    let Some(gpu) = common::gpu_or_skip("sticks_pick_agrees_with_cpu_ray_cast") else {
        return;
    };
    let mut setup = Setup::new(gpu);
    let arena = common::reference_arena();
    let representation = Representation::Sticks;
    let mut scene = setup.scene(&arena, representation);
    // The fixture is an mmCIF: no bonds in the arena, so the scene guesses
    // the same ones.
    let bonds = guess_bonds(&arena);
    assert_eq!(scene.bond_count() as usize, bonds.len());
    let mut camera = OrbitCamera::framing(
        scene.visible_bounds().unwrap(),
        WIDTH as f32 / HEIGHT as f32,
    );
    // Close enough that sticks are several pixels wide, so most samples are
    // inside a stick rather than on its edge.
    camera.distance *= 0.3;
    setup.render(&mut scene, &FrameParams::new(camera));
    let (mut checked, mut hits, mut mismatches) = (0, 0, Vec::new());
    for y in (1..HEIGHT).step_by(5) {
        for x in (2..WIDTH).step_by(5) {
            let Ok(expected) = oracle(
                &arena,
                &camera,
                representation,
                0..arena.atom_count(),
                &bonds,
                x,
                y,
            ) else {
                continue;
            };
            let got = setup.pick(&scene, x as f32 + 0.5, y as f32 + 0.5);
            checked += 1;
            if expected.is_some() {
                hits += 1;
            }
            if got.map(|p| p.atom) != expected {
                mismatches.push(format!("({x}, {y}): gpu {got:?}, cpu {expected:?}"));
            }
        }
    }
    eprintln!(
        "sticks: {checked} pixels checked, {hits} on sticks, {} mismatches",
        mismatches.len()
    );
    assert!(hits > 300, "only {hits} pixels on sticks");
    // Edge pixels of thin cylinders can round either way (0.5% here).
    assert!(
        mismatches.len() * 100 <= hits,
        "{} of {hits} picks disagree:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Every pixel of a grid, picked.
fn pick_grid(setup: &Setup, scene: &Scene, step: usize) -> Vec<((u32, u32), Option<Pick>)> {
    let mut picks = Vec::new();
    for y in (3..HEIGHT).step_by(step) {
        for x in (5..WIDTH).step_by(step) {
            picks.push(((x, y), setup.pick(scene, x as f32 + 0.5, y as f32 + 0.5)));
        }
    }
    picks
}

/// A shared receptor under two superimposed complexes: the receptor of pose 0
/// is drawn once, pose 1's receptor not at all, and every pose's ligand on
/// top. A ligand atom picks its own pose; hiding pose 0 removes its ligand
/// but not the receptor.
#[test]
fn a_shared_receptor_is_drawn_once_and_ligands_pick_their_pose() {
    let Some(gpu) =
        common::gpu_or_skip("a_shared_receptor_is_drawn_once_and_ligands_pick_their_pose")
    else {
        return;
    };
    let mut setup = Setup::new(gpu);
    let source = common::reference_arena();
    let mut arena = Arena::new();
    common::copy_pose(&source, PoseId(0), &mut arena, "first", |p| p);
    common::copy_pose(&source, PoseId(0), &mut arena, "second", |p| p);
    // The second complex: the same receptor, its ligand moved 3 Å.
    let classes = classify(&arena);
    let pose1 = arena.pose(PoseId(1)).unwrap().atoms.clone();
    for (i, p) in arena
        .pose_positions_mut(PoseId(1))
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        if classes[pose1.start + i] == AtomClass::Ligand {
            p[0] += 3.0;
        }
    }
    let is_ligand = |atom: u32| classes[atom as usize] == AtomClass::Ligand;
    let in_pose1 = |atom: u32| pose1.contains(&(atom as usize));

    let mut scene = Scene::with_layers(
        &setup.gpu.device,
        &setup.renderer,
        &arena,
        &preset::shared_receptor(PoseId(0)),
    )
    .expect("scene");
    let camera = OrbitCamera::framing(
        scene.visible_bounds().unwrap(),
        WIDTH as f32 / HEIGHT as f32,
    );
    let params = FrameParams::new(camera);
    setup.render(&mut scene, &params);
    let before = pick_grid(&setup, &scene, 3);

    // Every hit maps to its own pose; pose 1 shows only its ligand.
    let mut ligand1_hits = 0;
    for &(pixel, hit) in &before {
        let Some(hit) = hit else { continue };
        assert_eq!(scene.pose_of_atom(hit.atom), Some(hit.pose));
        if in_pose1(hit.atom) {
            assert!(is_ligand(hit.atom), "pose 1's receptor drawn at {pixel:?}");
            assert_eq!(hit.pose, PoseId(1));
            ligand1_hits += 1;
        }
    }
    assert!(ligand1_hits > 0, "pose 1's ligand is not on screen");

    // Hide pose 0: its ligand goes, the shared receptor stays (every pixel
    // that showed the receptor still does).
    scene.show_only(Some(PoseId(1)));
    setup.render(&mut scene, &params);
    let after = pick_grid(&setup, &scene, 3);
    let mut receptor_pixels = 0;
    for (&(pixel, was), &(_, now)) in before.iter().zip(&after) {
        if let Some(now) = now {
            assert!(
                in_pose1(now.atom) || !is_ligand(now.atom),
                "hidden pose 0's ligand still drawn at {pixel:?}"
            );
        }
        if let Some(was) = was
            && !is_ligand(was.atom)
        {
            receptor_pixels += 1;
            assert_eq!(now, Some(was), "the shared receptor changed at {pixel:?}");
        }
    }
    assert!(receptor_pixels > 300, "{receptor_pixels} receptor pixels");
}

/// Cartoon: every pixel it draws picks a CA atom; at the projected CA of a
/// helix residue the pick is that residue or a near neighbour in sequence
/// (the ribbon passes through the CAs, and each half of a segment carries
/// its nearer residue). Moving the atoms moves the ribbon with them: it is
/// generated on the GPU from the coordinates, not stored.
#[test]
fn cartoon_picks_its_residues_and_follows_moved_atoms() {
    let Some(gpu) = common::gpu_or_skip("cartoon_picks_its_residues_and_follows_moved_atoms")
    else {
        return;
    };
    let mut setup = Setup::new(gpu);
    let arena = common::reference_arena();
    let layers = [Layer::new(
        AtomSet::Polymer,
        Style::uniform(Representation::Cartoon, ColorScheme::SecondaryStructure),
    )];
    let mut scene =
        Scene::with_layers(&setup.gpu.device, &setup.renderer, &arena, &layers).expect("scene");
    // Parallel projection: a translation moves every pixel by the same amount.
    let mut camera = OrbitCamera {
        orthographic: true,
        ..OrbitCamera::default()
    };
    camera.fit(
        scene.visible_bounds().unwrap(),
        WIDTH as f32 / HEIGHT as f32,
    );
    let params = FrameParams::new(camera);
    setup.render(&mut scene, &params);

    let names = arena.atom_names();
    let before = pick_grid(&setup, &scene, 4);
    let hits = before.iter().filter(|(_, hit)| hit.is_some()).count();
    for &(pixel, hit) in &before {
        if let Some(hit) = hit {
            assert_eq!(
                names[hit.atom as usize].as_str(),
                "CA",
                "cartoon pixel {pixel:?} picks a non-CA atom"
            );
        }
    }
    assert!(hits > 400, "only {hits} cartoon pixels");

    let states = secondary::assign(&arena);
    let residue_of = arena.residue_indices();
    let (mut checked, mut near) = (0, 0);
    for (r, residue) in arena.residues().iter().enumerate() {
        if states[r] != SecondaryStructure::Helix {
            continue;
        }
        let Some(ca) = residue.atoms.clone().find(|&a| names[a].as_str() == "CA") else {
            continue;
        };
        let Some(p) = camera.project(
            Vec3::from(arena.positions()[ca]),
            WIDTH as f32,
            HEIGHT as f32,
        ) else {
            continue;
        };
        if let Some(hit) = setup.pick(&scene, p.x, p.y) {
            checked += 1;
            let picked = residue_of[hit.atom as usize] as i64;
            if (picked - r as i64).abs() <= 2 {
                near += 1;
            }
        }
    }
    eprintln!("helix CAs: {near} of {checked} pick their own residue or a neighbour");
    // The rest are behind other parts of the protein.
    assert!(checked > 40, "{checked}");
    assert!(near * 10 >= checked * 7, "{near} of {checked}");

    // Move every atom 6 Å along x: the picture moves by the projected shift.
    let mut moved = arena.clone();
    for p in moved.positions_mut() {
        p[0] += 6.0;
    }
    scene.update_positions(&setup.gpu.queue, &moved);
    setup.render(&mut scene, &params);
    let origin = camera
        .project(Vec3::ZERO, WIDTH as f32, HEIGHT as f32)
        .unwrap();
    let shifted = camera
        .project(Vec3::new(6.0, 0.0, 0.0), WIDTH as f32, HEIGHT as f32)
        .unwrap();
    let shift = shifted - origin;
    assert!(shift.length() > 5.0, "{shift}");
    let (mut compared, mut same) = (0, 0);
    for &((x, y), hit) in &before {
        let Some(hit) = hit else { continue };
        let (sx, sy) = (x as f32 + 0.5 + shift.x, y as f32 + 0.5 + shift.y);
        if sx < 0.0 || sy < 0.0 || sx >= WIDTH as f32 || sy >= HEIGHT as f32 {
            continue;
        }
        compared += 1;
        if setup.pick(&scene, sx, sy).map(|p| p.atom) == Some(hit.atom) {
            same += 1;
        }
    }
    // Where the ribbon was, it mostly is no longer.
    let stayed = before
        .iter()
        .filter(|((x, y), hit)| {
            hit.is_some_and(|h| {
                setup
                    .pick(&scene, *x as f32 + 0.5, *y as f32 + 0.5)
                    .map(|p| p.atom)
                    == Some(h.atom)
            })
        })
        .count();
    eprintln!(
        "after the move: {same} of {compared} shifted pixels show the same residue,          {stayed} of {hits} unshifted ones"
    );
    assert!(compared > 300, "{compared}");
    // Edges of thin tubes round either way under a sub-pixel shift.
    assert!(same * 10 >= compared * 8, "{same} of {compared}");
    assert!(stayed * 5 < hits, "{stayed} of {hits} pixels did not move");
}

/// An opaque molecular surface: every pixel it draws picks a polymer atom,
/// and the atom picked is one whose van der Waals sphere is within a probe's
/// diameter of the surface there (the surface hugs the atoms). Moving the
/// atoms moves the surface: each vertex follows its atom.
#[test]
fn a_surface_picks_its_atoms_and_follows_moved_atoms() {
    let Some(gpu) = common::gpu_or_skip("a_surface_picks_its_atoms_and_follows_moved_atoms") else {
        return;
    };
    let mut setup = Setup::new(gpu);
    let arena = common::reference_arena();
    let classes = classify(&arena);
    let layers = [Layer::new(
        AtomSet::Polymer,
        Style::uniform(Representation::Surface, ColorScheme::Chain),
    )];
    let mut scene =
        Scene::with_layers(&setup.gpu.device, &setup.renderer, &arena, &layers).expect("scene");
    let mut camera = OrbitCamera {
        orthographic: true,
        ..OrbitCamera::default()
    };
    camera.fit(
        scene.visible_bounds().unwrap(),
        WIDTH as f32 / HEIGHT as f32,
    );
    let params = FrameParams::new(camera);
    setup.render(&mut scene, &params);

    let before = pick_grid(&setup, &scene, 4);
    let hits: Vec<_> = before
        .iter()
        .filter_map(|&(pixel, hit)| hit.map(|h| (pixel, h)))
        .collect();
    assert!(hits.len() > 1500, "only {} surface pixels", hits.len());
    let positions = arena.positions();
    for &(pixel, hit) in &hits {
        let atom = hit.atom as usize;
        assert_eq!(classes[atom], AtomClass::Polymer, "{pixel:?}");
        // The picked atom is under the pixel: the ray along the view passes
        // within its radius and a probe's diameter.
        let ray = camera.ray_through(
            pixel.0 as f32 + 0.5,
            pixel.1 as f32 + 0.5,
            WIDTH as f32,
            HEIGHT as f32,
        );
        let c = Vec3::from(positions[atom]);
        let along = (c - ray.origin).dot(ray.dir);
        let off_axis = (c - (ray.origin + ray.dir * along)).length();
        assert!(
            off_axis < 2.0 + 2.8,
            "{pixel:?}: atom {atom} {off_axis} Å off the ray"
        );
    }

    // Move every atom 6 Å along x: the picture moves by the projected shift.
    let mut moved = arena.clone();
    for p in moved.positions_mut() {
        p[0] += 6.0;
    }
    scene.update_positions(&setup.gpu.queue, &moved);
    setup.render(&mut scene, &params);
    let origin = camera
        .project(Vec3::ZERO, WIDTH as f32, HEIGHT as f32)
        .unwrap();
    let shift = camera
        .project(Vec3::new(6.0, 0.0, 0.0), WIDTH as f32, HEIGHT as f32)
        .unwrap()
        - origin;
    let (mut compared, mut same) = (0, 0);
    for &((x, y), hit) in &hits {
        let (sx, sy) = (x as f32 + 0.5 + shift.x, y as f32 + 0.5 + shift.y);
        if sx < 0.0 || sy < 0.0 || sx >= WIDTH as f32 || sy >= HEIGHT as f32 {
            continue;
        }
        compared += 1;
        if setup.pick(&scene, sx, sy).map(|p| p.atom) == Some(hit.atom) {
            same += 1;
        }
    }
    eprintln!("surface after the move: {same} of {compared} pixels show the same atom");
    assert!(compared > 1000, "{compared}");
    assert!(same * 20 >= compared * 17, "{same} of {compared}");
}

/// A transparent surface is seen through, and clicks go through it too:
/// over a cartoon, every pick is the cartoon's (a CA), while the same
/// surface opaque is picked (its atoms are mostly not CAs).
#[test]
fn transparent_surfaces_are_not_picked() {
    let Some(gpu) = common::gpu_or_skip("transparent_surfaces_are_not_picked") else {
        return;
    };
    let mut setup = Setup::new(gpu);
    let arena = common::reference_arena();
    let names = arena.atom_names();
    let layers = |opacity: f32| {
        [
            Layer::new(
                AtomSet::Polymer,
                Style::uniform(Representation::Cartoon, ColorScheme::Chain),
            ),
            Layer::new(
                AtomSet::Polymer,
                Style::uniform(Representation::Surface, ColorScheme::Chain).with_opacity(opacity),
            ),
        ]
    };
    let mut scene = Scene::with_layers(&setup.gpu.device, &setup.renderer, &arena, &layers(0.4))
        .expect("scene");
    let camera = OrbitCamera::framing(
        scene.visible_bounds().unwrap(),
        WIDTH as f32 / HEIGHT as f32,
    );
    let params = FrameParams::new(camera);
    let ca_share = |setup: &mut Setup, scene: &mut Scene| {
        setup.render(scene, &params);
        let picks: Vec<_> = pick_grid(setup, scene, 6)
            .into_iter()
            .filter_map(|(_, hit)| hit)
            .collect();
        let ca = picks
            .iter()
            .filter(|p| names[p.atom as usize].as_str() == "CA")
            .count();
        (ca, picks.len())
    };
    let (ca, picked) = ca_share(&mut setup, &mut scene);
    eprintln!("transparent: {ca} of {picked} picks are CAs");
    assert!(picked > 200, "{picked}");
    assert_eq!(ca, picked);
    scene.set_layers(&setup.gpu.device, &setup.renderer, &arena, &layers(1.0));
    let (ca, picked) = ca_share(&mut setup, &mut scene);
    eprintln!("opaque: {ca} of {picked} picks are CAs");
    assert!(ca * 4 < picked, "{ca} of {picked}");
}

/// A pocket surface is the receptor's surface on the atoms lining the
/// pocket: every pick is one of them.
#[test]
fn a_pocket_surface_is_the_lining_patch() {
    let Some(gpu) = common::gpu_or_skip("a_pocket_surface_is_the_lining_patch") else {
        return;
    };
    let mut setup = Setup::new(gpu);
    let arena = common::reference_arena();
    let classes = classify(&arena);
    let radius = 6.0;
    let layers = [Layer::new(
        AtomSet::PocketLining { radius },
        Style::uniform(Representation::Surface, ColorScheme::Chain),
    )];
    let mut scene =
        Scene::with_layers(&setup.gpu.device, &setup.renderer, &arena, &layers).expect("scene");
    let camera = OrbitCamera::framing(
        scene.visible_bounds().unwrap(),
        WIDTH as f32 / HEIGHT as f32,
    );
    setup.render(&mut scene, &FrameParams::new(camera));
    let positions = arena.positions();
    let ligand: Vec<Vec3> = (0..arena.atom_count())
        .filter(|&a| classes[a] == AtomClass::Ligand)
        .map(|a| Vec3::from(positions[a]))
        .collect();
    let picks: Vec<_> = pick_grid(&setup, &scene, 3)
        .into_iter()
        .filter_map(|(_, hit)| hit)
        .collect();
    assert!(picks.len() > 300, "{}", picks.len());
    for p in &picks {
        let a = p.atom as usize;
        assert_eq!(classes[a], AtomClass::Polymer);
        let near = ligand
            .iter()
            .map(|l| l.distance(Vec3::from(positions[a])))
            .fold(f32::MAX, f32::min);
        assert!(near <= radius, "atom {a} is {near} Å from the ligand");
    }
}

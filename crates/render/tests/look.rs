//! What the lighting is for, asserted on small synthetic scenes rather than
//! golden images: occlusion darkens contacts, the key light's shadow falls
//! away from the light, still views converge and any change starts over.
//! Skips (passes, with the reason printed) when there is no adapter.

mod common;

use glam::Vec3;
use mold_mol::{Arena, AtomName, AtomRecord, Element};
use mold_render::{
    FrameParams, Gpu, Image, Lighting, Look, OFFSCREEN_FORMAT, OcclusionQuality, OffscreenTarget,
    OrbitCamera, Renderer, Representation, Scene,
};

const WIDTH: u32 = 400;
const HEIGHT: u32 = 400;

/// One pose of carbons at `positions`.
fn carbons(positions: &[[f32; 3]]) -> Arena {
    let mut arena = Arena::new();
    let mut pose = arena.begin_pose("synthetic");
    pose.add_chain("A");
    pose.add_residue("UNL", 1, None, true);
    for &position in positions {
        pose.add_atom(AtomRecord {
            name: AtomName::new("C").unwrap(),
            element: Element::C,
            position,
            b_factor: 0.0,
            occupancy: 1.0,
            formal_charge: 0,
        });
    }
    pose.finish();
    arena
}

/// A camera on +Z looking at `target` (yaw 0, pitch 0), orthographic, with
/// `half_height` Å from the centre to the top edge.
fn front_camera(target: Vec3, half_height: f32) -> OrbitCamera {
    let mut camera = OrbitCamera {
        target,
        yaw: 0.0,
        pitch: 0.0,
        orthographic: true,
        ..OrbitCamera::default()
    };
    camera.distance = half_height / (camera.fov_y * 0.5).tan();
    camera
}

struct Rig {
    gpu: Gpu,
    renderer: Renderer,
    target: OffscreenTarget,
}

impl Rig {
    fn new(gpu: Gpu) -> Self {
        let renderer =
            Renderer::with_occlusion(&gpu.device, OFFSCREEN_FORMAT, OcclusionQuality::low());
        let target = OffscreenTarget::new(&gpu.device, WIDTH, HEIGHT);
        Self {
            gpu,
            renderer,
            target,
        }
    }

    fn converged(&mut self, arena: &Arena, params: &FrameParams) -> Image {
        let mut scene = Scene::new(&self.gpu.device, &self.renderer, arena, &[]).expect("scene");
        self.target.render_converged(
            &self.gpu.device,
            &self.gpu.queue,
            &mut self.renderer,
            &mut scene,
            params,
        );
        self.target.read_rgba(&self.gpu.device, &self.gpu.queue)
    }
}

fn luma(image: &Image, at: glam::Vec2) -> f32 {
    let [r, g, b, _] = image.pixel(at.x as u32, at.y as u32);
    0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)
}

fn pixel_of(camera: &OrbitCamera, point: Vec3) -> glam::Vec2 {
    camera
        .project(point, WIDTH as f32, HEIGHT as f32)
        .expect("in view")
}

/// No fog, no silhouettes: only the light is measured.
fn plain(lighting: Lighting) -> Look {
    Look {
        lighting,
        outline_px: 0.0,
        fog: 0.0,
        samples: 4,
        ..Look::default()
    }
}

/// A carbon's flank that touches a neighbour is darker than the same flank
/// of a lone carbon under soft (occlusion) lighting, and not under simple
/// lighting, which has no occlusion.
#[test]
fn occlusion_darkens_contacts() {
    let Some(gpu) = common::gpu_or_skip("occlusion_darkens_contacts") else {
        return;
    };
    let mut rig = Rig::new(gpu);
    let lone = carbons(&[[0.0, 0.0, 0.0]]);
    // Neighbours left and right, overlapping like bonded atoms.
    let flanked = carbons(&[[-2.6, 0.0, 0.0], [0.0, 0.0, 0.0], [2.6, 0.0, 0.0]]);
    let camera = front_camera(Vec3::ZERO, 6.0);
    // On the centre atom, towards the right neighbour, facing it.
    let probe = Vec3::new(1.05, 0.0, 0.85);

    let mut ratio = |lighting| {
        let params = FrameParams {
            look: plain(lighting),
            ..FrameParams::new(camera, Representation::SpaceFilling)
        };
        let alone = luma(&rig.converged(&lone, &params), pixel_of(&camera, probe));
        let packed = luma(&rig.converged(&flanked, &params), pixel_of(&camera, probe));
        eprintln!("{lighting:?}: alone {alone:.1}, flanked {packed:.1}");
        packed / alone
    };
    let soft = ratio(Lighting::Soft);
    let simple = ratio(Lighting::Simple);
    assert!(soft < 0.9, "soft: the contact is only {soft:.2}× as bright");
    assert!(
        simple > 0.97,
        "simple lighting has no occlusion: {simple:.2}"
    );
}

/// A carbon floating in front of a wall of carbons shadows the wall on the
/// side away from the key light (the light is upper left, so the shadow is
/// lower right) with full lighting, and casts no such shadow with soft.
#[test]
fn key_light_shadow_falls_away_from_the_light() {
    let Some(gpu) = common::gpu_or_skip("key_light_shadow_falls_away_from_the_light") else {
        return;
    };
    let mut rig = Rig::new(gpu);
    let mut positions = Vec::new();
    for i in -8..=8 {
        for j in -8..=8 {
            positions.push([i as f32 * 1.6, j as f32 * 1.6, 0.0]);
        }
    }
    let ball = Vec3::new(0.0, 0.0, 5.0);
    positions.push(ball.to_array());
    let arena = carbons(&positions);
    let camera = front_camera(Vec3::new(0.0, 0.0, 2.0), 14.0);
    // The key light is towards (-0.45, 0.6, 0.66) in view space, which is
    // world space for this camera: the ball's shadow lands on the wall
    // (z ≈ 1.7, the carbons' front) at ball - d · L.xy / L.z.
    let key = Vec3::new(-0.45, 0.6, 0.66).normalize();
    let depth = ball.z - 1.7;
    let offset = glam::Vec2::new(key.x, key.y) * (depth / key.z);
    // Probe the tops of the wall atoms nearest the shadow's centre and its
    // mirror image, where the normal faces the camera: both points then see
    // the same sky and the same key light, and differ only by the shadow.
    let top = |v: glam::Vec2| Vec3::new((v.x / 1.6).round() * 1.6, (v.y / 1.6).round() * 1.6, 1.7);
    let shadowed = top(-offset);
    let mirrored = top(offset);

    let mut contrast = |lighting| {
        let params = FrameParams {
            look: plain(lighting),
            ..FrameParams::new(camera, Representation::SpaceFilling)
        };
        let image = rig.converged(&arena, &params);
        let dark = luma(&image, pixel_of(&camera, shadowed));
        let lit = luma(&image, pixel_of(&camera, mirrored));
        eprintln!("{lighting:?}: shadow side {dark:.1}, light side {lit:.1}");
        dark / lit
    };
    let full = contrast(Lighting::Full);
    let soft = contrast(Lighting::Soft);
    assert!(full < 0.75, "full: the shadow is {full:.2}× the lit side");
    assert!(soft > 0.85, "soft has no key shadow: {soft:.2}");
}

/// Repeating a frame accumulates samples up to the look's count, then
/// reports convergence; the antialiased edge differs from the first
/// sample's; a camera change starts over.
#[test]
fn still_views_converge_and_changes_start_over() {
    let Some(gpu) = common::gpu_or_skip("still_views_converge_and_changes_start_over") else {
        return;
    };
    let mut rig = Rig::new(gpu);
    let arena = carbons(&[[0.0, 0.0, 0.0], [2.6, 0.4, 0.0]]);
    let mut scene = Scene::new(&rig.gpu.device, &rig.renderer, &arena, &[]).expect("scene");
    let camera = front_camera(Vec3::new(1.3, 0.2, 0.0), 5.0);
    let mut params = FrameParams::new(camera, Representation::SpaceFilling);
    params.look.samples = 8;
    let (device, queue) = (&rig.gpu.device, &rig.gpu.queue);

    rig.target
        .render(device, queue, &mut rig.renderer, &mut scene, &params);
    assert_eq!(rig.target.frame.samples(), 1);
    let first = rig.target.read_rgba(device, queue);
    for expected in 2..=8 {
        assert!(!rig.target.frame.converged());
        rig.target
            .render(device, queue, &mut rig.renderer, &mut scene, &params);
        assert_eq!(rig.target.frame.samples(), expected);
    }
    assert!(rig.target.frame.converged());
    let converged = rig.target.read_rgba(device, queue);
    let differing = first
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(converged.rgba.as_chunks::<4>().0.iter())
        .filter(|(a, b)| a != b)
        .count();
    // Edges only: well under the sphere's area, but some.
    assert!(differing > 50, "{differing} pixels changed by antialiasing");
    assert!(
        differing < (WIDTH * HEIGHT / 4) as usize,
        "{differing} pixels changed"
    );

    params.camera.yaw += 0.1;
    rig.target
        .render(device, queue, &mut rig.renderer, &mut scene, &params);
    assert_eq!(rig.target.frame.samples(), 1, "a new view starts over");
    params.look.lighting = Lighting::Full;
    rig.target
        .render(device, queue, &mut rig.renderer, &mut scene, &params);
    assert_eq!(rig.target.frame.samples(), 1, "a new look starts over");
}

/// Every look renders the fixture to a picture that is neither empty nor
/// the background: a smoke test for each pipeline path (occlusion, key
/// shadows, flat shading, encode-on-present) on a real structure.
#[test]
fn every_look_renders_the_fixture() {
    let Some(gpu) = common::gpu_or_skip("every_look_renders_the_fixture") else {
        return;
    };
    let mut rig = Rig::new(gpu);
    let arena = common::reference_arena();
    let bounds = {
        let scene = Scene::new(&rig.gpu.device, &rig.renderer, &arena, &[]).unwrap();
        scene.visible_bounds().unwrap()
    };
    for look in [
        Look::default(),
        Look::figure(),
        Look::illustrative(),
        Look::simple(),
    ] {
        let mut camera = OrbitCamera::default();
        camera.fit(bounds, 1.0);
        let params = FrameParams {
            look: Look { samples: 2, ..look },
            ..FrameParams::new(camera, Representation::SpaceFilling)
        };
        let image = rig.converged(&arena, &params);
        let background = image.pixel(0, 0);
        let drawn = image
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px != background)
            .count();
        let share = drawn as f32 / (WIDTH * HEIGHT) as f32;
        eprintln!("{:?}: {:.1}% drawn", look.lighting, share * 100.0);
        assert!(share > 0.2 && share < 0.8, "{:?}: {share}", look.lighting);
    }
}

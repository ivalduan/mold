//! Headless render test: the EGFR fixture drawn with each representation,
//! and with each lighting look, to an offscreen target, compared by
//! perceptual hash against committed golden hashes. Skips (passes, with the
//! reason printed) when there is no adapter.

mod common;

use glam::{Mat3, Vec3};
use mold_mol::Arena;
use mold_render::hash::{DHash, dhash};
use mold_render::{
    AtomSet, ColorScheme, FrameParams, Image, LIGAND_CARBON, Layer, Look, OFFSCREEN_FORMAT,
    OcclusionQuality, OffscreenTarget, OrbitCamera, Renderer, Representation, Scene, Style, preset,
};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
/// Bits of 256 that may differ from the golden hash: room for driver and
/// rasterisation differences at the silhouette's edges, not for a moved,
/// rotated or rescaled structure.
const TOLERANCE: u32 = 12;
/// Percentage points the covered fraction may differ from the golden one.
/// Coverage is what tells the representations apart (the dHash mostly sees
/// the silhouette, which they share): about 23% / 12% / 7%.
const COVERAGE_TOLERANCE: f32 = 1.5;

/// Golden dHash and coverage (% of pixels not background) per
/// representation, drawn with [`Look::simple`] so that they check geometry
/// only and survive lighting changes. Recorded on an NVIDIA RTX 5060 Laptop
/// GPU (Vulkan, the first primary backend wgpu picks on Windows). After a
/// deliberate change to the picture, re-record from the test's output and
/// look at the BMP it writes under `target/render-tests/` first.
const GOLDEN: [(Representation, DHash, f32); 3] = [
    (
        Representation::SpaceFilling,
        DHash([
            0x0000000000000038,
            0x00580218061c04d8,
            0x0ad8055804b8029c,
            0x06b0000000000000,
        ]),
        22.80,
    ),
    (
        Representation::BallAndStick,
        DHash([
            0x0000000000000020,
            0x0038023807580178,
            0x017801b800580298,
            0x0690000000000000,
        ]),
        11.58,
    ),
    (
        Representation::Sticks,
        DHash([
            0x0000000000000020,
            0x0030023802580038,
            0x013801b800580298,
            0x0290000000000000,
        ]),
        7.40,
    ),
];

/// The lighting looks, space-filling: occlusion, shadows and flat shading
/// change the shading inside the silhouette, which the dHash sees. Coverage
/// includes the silhouettes drawn outside the atoms.
const LOOK_GOLDEN: [(&str, DHash, f32); 3] = [
    (
        "soft",
        DHash([
            0x00000000000000b8,
            0x00500358030c0518,
            0x0c900cd804680488,
            0x06b0000000000000,
        ]),
        24.61,
    ),
    (
        "figure",
        DHash([
            0x00000000000001c0,
            0x01c01f4037001c80,
            0x3c801ec01c201d40,
            0x0940080000000000,
        ]),
        24.61,
    ),
    (
        "illustrative",
        DHash([
            0x00000000000001c0,
            0x05e03d0033403490,
            0x38a018d018601de0,
            0x0940080000000000,
        ]),
        25.63,
    ),
];

/// The complex preset ([`preset::complex`]) under `Look::simple()`: the
/// polymer as a cartoon, pocket side chains, the ligand (its amber carbons
/// are what `amber_pixels` checks).
const COMPLEX_GOLDEN: (DHash, f32) = (
    DHash([
        0x0000000000000000,
        0x0030025800d803b8,
        0x027803a802580210,
        0x06a0000000000000,
    ]),
    9.02,
);

/// The surface preset ([`preset::surface`]) under `Look::simple()`: the
/// polymer's molecular surface by chain.
const SURFACE_GOLDEN: (DHash, f32) = (
    DHash([
        0x0000000000000038,
        0x0018025804bc04b8,
        0x0ad8047804980688,
        0x06b0000000000000,
    ]),
    22.72,
);

fn look(name: &str) -> Look {
    let look = match name {
        "soft" => Look::default(),
        "figure" => Look::figure(),
        "illustrative" => Look::illustrative(),
        "simple" => Look::simple(),
        other => panic!("no look {other}"),
    };
    // One sample: the first frame is deterministic and unjittered.
    Look { samples: 1, ..look }
}

fn render(gpu: &mold_render::Gpu, representation: Representation, look: Look) -> Image {
    render_turned(gpu, representation, look, 0.0)
}

/// The golden view with the camera turned by `yaw` radians.
fn render_turned(
    gpu: &mold_render::Gpu,
    representation: Representation,
    look: Look,
    yaw: f32,
) -> Image {
    render_layers(
        gpu,
        &common::reference_arena(),
        &preset::whole(representation),
        look,
        yaw,
    )
}

/// `arena` drawn as `layers` from the golden view turned by `yaw`.
fn render_layers(
    gpu: &mold_render::Gpu,
    arena: &Arena,
    layers: &[Layer],
    look: Look,
    yaw: f32,
) -> Image {
    render_view(gpu, arena, layers, look, &|camera| camera.yaw += yaw)
}

/// `arena` drawn as `layers`, framed, then the camera adjusted by `aim`.
fn render_view(
    gpu: &mold_render::Gpu,
    arena: &Arena,
    layers: &[Layer],
    look: Look,
    aim: &dyn Fn(&mut OrbitCamera),
) -> Image {
    let mut renderer =
        Renderer::with_occlusion(&gpu.device, OFFSCREEN_FORMAT, OcclusionQuality::low());
    let mut scene = Scene::with_layers(&gpu.device, &renderer, arena, layers).expect("scene");
    let bounds = scene.visible_bounds().expect("atoms");
    let mut camera = OrbitCamera::framing(bounds, WIDTH as f32 / HEIGHT as f32);
    aim(&mut camera);
    let mut target = OffscreenTarget::new(&gpu.device, WIDTH, HEIGHT);
    target.render(
        &gpu.device,
        &gpu.queue,
        &mut renderer,
        &mut scene,
        &FrameParams {
            look,
            ..FrameParams::new(camera)
        },
    );
    target.read_rgba(&gpu.device, &gpu.queue)
}

/// Compares one render with its golden, pushing what is off to `failures`.
fn check(
    name: &str,
    image: &Image,
    golden: DHash,
    golden_coverage: f32,
    failures: &mut Vec<String>,
) {
    let path = common::write_bmp(image, &format!("egfr-{name}"));
    let hash = dhash(image);
    let covered = coverage(image);
    let distance = hash.distance(&golden);
    eprintln!(
        "{name}: dhash {hash}, {distance} bits from golden; \
         {covered:.2}% covered (golden {golden_coverage:.2}%); image {}",
        path.display()
    );
    if distance > TOLERANCE {
        failures.push(format!(
            "{name}: dhash {hash} is {distance} bits from golden {golden} (tolerance {TOLERANCE})"
        ));
    }
    if (covered - golden_coverage).abs() > COVERAGE_TOLERANCE {
        failures.push(format!(
            "{name}: {covered:.2}% covered, golden {golden_coverage:.2}% \
             (tolerance {COVERAGE_TOLERANCE} points)"
        ));
    }
}

/// Percentage of pixels that differ from the corner (background) pixel.
fn coverage(image: &Image) -> f32 {
    let background = image.pixel(0, 0);
    let drawn = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| **px != background)
        .count();
    100.0 * drawn as f32 / (image.width * image.height) as f32
}

#[test]
fn representations_match_their_golden_hashes() {
    let Some(gpu) = common::gpu_or_skip("representations_match_their_golden_hashes") else {
        return;
    };
    let mut failures = Vec::new();
    for (representation, golden, golden_coverage) in GOLDEN {
        let image = render(&gpu, representation, look("simple"));
        check(
            &format!("{representation:?}"),
            &image,
            golden,
            golden_coverage,
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn looks_match_their_golden_hashes() {
    let Some(gpu) = common::gpu_or_skip("looks_match_their_golden_hashes") else {
        return;
    };
    let mut failures = Vec::new();
    for (name, golden, golden_coverage) in LOOK_GOLDEN {
        let image = render(&gpu, Representation::SpaceFilling, look(name));
        check(
            &format!("look-{name}"),
            &image,
            golden,
            golden_coverage,
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The looks' goldens are told apart by their hashes: each changes the
/// picture by more than the tolerance.
#[test]
fn look_goldens_are_distinct() {
    for (i, a) in LOOK_GOLDEN.iter().enumerate() {
        for b in &LOOK_GOLDEN[i + 1..] {
            let d = a.1.distance(&b.1);
            assert!(d > TOLERANCE, "{} and {} are {d} bits apart", a.0, b.0);
        }
    }
}

/// The goldens themselves tell the representations apart.
#[test]
fn goldens_are_distinct() {
    for (i, a) in GOLDEN.iter().enumerate() {
        for b in &GOLDEN[i + 1..] {
            assert!(
                (a.2 - b.2).abs() > 2.0 * COVERAGE_TOLERANCE,
                "{:?} and {:?} cover alike",
                a.0,
                b.0
            );
        }
    }
}

/// Rendering is deterministic on one device: the same frame twice is the
/// same bytes.
#[test]
fn rendering_is_deterministic() {
    let Some(gpu) = common::gpu_or_skip("rendering_is_deterministic") else {
        return;
    };
    let a = render(&gpu, Representation::BallAndStick, look("soft"));
    let b = render(&gpu, Representation::BallAndStick, look("soft"));
    assert!(a == b, "two renders of the same frame differ");
}

/// The tolerance is tight enough to catch a changed picture: the same
/// structure seen from 15° further round is rejected.
#[test]
fn a_turned_camera_fails_the_golden() {
    let Some(gpu) = common::gpu_or_skip("a_turned_camera_fails_the_golden") else {
        return;
    };
    let (representation, golden, _) = GOLDEN[0];
    let turned = dhash(&render_turned(
        &gpu,
        representation,
        look("simple"),
        15f32.to_radians(),
    ));
    let distance = turned.distance(&golden);
    eprintln!("turned 15°: {distance} bits from golden");
    assert!(distance > 2 * TOLERANCE, "{distance} bits");
}

/// Pixels in the ligand carbons' amber ([`mold_render::LIGAND_CARBON`]):
/// green about half to four fifths of red, blue well under green. Oxygen
/// red, sulfur yellow and the chain colours all fall outside.
fn amber_pixels(image: &Image) -> usize {
    image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| {
            let [r, g, b] = [px[0] as f32, px[1] as f32, px[2] as f32];
            r > 90.0 && g > 0.45 * r && g < 0.8 * r && b < 0.6 * g
        })
        .count()
}

/// The complex preset: polymer cartoon and pocket side chains coloured by
/// chain, the ligand in ball & stick with amber carbons. Checked against its golden, and the
/// ligand's carbons are on screen in their own colour (none in the
/// element-coloured picture).
#[test]
fn the_complex_preset_matches_its_golden_and_colours_the_ligand_apart() {
    let Some(gpu) =
        common::gpu_or_skip("the_complex_preset_matches_its_golden_and_colours_the_ligand_apart")
    else {
        return;
    };
    let arena = common::reference_arena();
    let complex = render_layers(&gpu, &arena, &preset::complex(), look("simple"), 0.0);
    let mut failures = Vec::new();
    let (golden, golden_coverage) = COMPLEX_GOLDEN;
    check("complex", &complex, golden, golden_coverage, &mut failures);
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    let whole = render_layers(
        &gpu,
        &arena,
        &preset::whole(Representation::Sticks),
        look("simple"),
        0.0,
    );
    let (ligand, none) = (amber_pixels(&complex), amber_pixels(&whole));
    eprintln!("amber pixels: complex {ligand}, element colours {none}");
    assert!(ligand > 40, "only {ligand} ligand-carbon pixels");
    assert!(none * 10 < ligand, "{none} amber pixels without the preset");
}

/// The normal of the best-fit plane through `points`: the covariance's
/// smallest axis, by inverse iteration.
fn plane_normal(points: &[[f32; 3]]) -> Vec3 {
    let n = points.len() as f32;
    let mean = points.iter().map(|&p| Vec3::from(p)).sum::<Vec3>() / n;
    let mut cov = Mat3::ZERO;
    for &p in points {
        let d = Vec3::from(p) - mean;
        cov += Mat3::from_cols(d * d.x, d * d.y, d * d.z);
    }
    let inverse = (cov + Mat3::IDENTITY * 1e-3).inverse();
    let mut v = Vec3::new(0.3, 0.5, 0.8).normalize();
    for _ in 0..50 {
        v = (inverse * v).normalize();
    }
    v
}

/// Bond orders are drawn: gefitinib from its SDF (Kekulé rings, so double
/// bonds), seen face-on, differs from the same atoms with every bond single
/// by the thin sticks beside its double bonds. The copy has no bonds in the
/// arena, so the scene guesses them: the same connectivity, all single.
#[test]
fn bond_orders_add_sticks_beside_double_bonds() {
    let Some(gpu) = common::gpu_or_skip("bond_orders_add_sticks_beside_double_bonds") else {
        return;
    };
    let mut with_orders = Arena::new();
    mold_mol::sdf::read_sdf_file(
        &mut with_orders,
        common::fixture("egfr/reference_ligand.sdf"),
    )
    .expect("reference_ligand.sdf reads");
    let mut single = Arena::new();
    common::copy_pose(
        &with_orders,
        mold_mol::PoseId(0),
        &mut single,
        "single",
        |p| p,
    );
    // Looking down the ligand's mean plane.
    let normal = plane_normal(with_orders.positions());
    let face_on = |camera: &mut OrbitCamera| {
        camera.pitch = normal.y.clamp(-0.99, 0.99).asin();
        camera.yaw = normal.x.atan2(normal.z);
    };
    let sticks = preset::whole(Representation::Sticks);
    let a = render_view(&gpu, &with_orders, &sticks, look("simple"), &face_on);
    let b = render_view(&gpu, &single, &sticks, look("simple"), &face_on);
    common::write_bmp(&a, "gefitinib-bond-orders");
    common::write_bmp(&b, "gefitinib-single-bonds");
    let covered = (coverage(&b) / 100.0 * (WIDTH * HEIGHT) as f32) as usize;
    let differing = a
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.rgba.as_chunks::<4>().0)
        .filter(|(x, y)| x != y)
        .count();
    eprintln!("{differing} pixels differ; {covered} covered with single bonds");
    // About eight double bonds of ~20 pixels each at this size (8.5% of the
    // covered pixels on the dev box); the same frame twice differs by none
    // (`rendering_is_deterministic`).
    assert!(
        differing * 20 > covered,
        "bond orders change only {differing} of {covered} pixels"
    );
}

/// The surface preset: the polymer's molecular surface, checked against its
/// golden. It covers more than the polymer's space-filling atoms (the
/// probe fills the crevices between them).
#[test]
fn the_surface_preset_matches_its_golden() {
    let Some(gpu) = common::gpu_or_skip("the_surface_preset_matches_its_golden") else {
        return;
    };
    let arena = common::reference_arena();
    let surface = render_layers(&gpu, &arena, &preset::surface(), look("simple"), 0.0);
    let mut failures = Vec::new();
    let (golden, golden_coverage) = SURFACE_GOLDEN;
    check("surface", &surface, golden, golden_coverage, &mut failures);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let spheres = render_layers(
        &gpu,
        &arena,
        &[Layer::new(
            AtomSet::Polymer,
            Style::element(Representation::SpaceFilling),
        )],
        look("simple"),
        0.0,
    );
    let (covered, by_spheres) = (coverage(&surface), coverage(&spheres));
    eprintln!("surface covers {covered:.2}%, its atoms' spheres {by_spheres:.2}%");
    assert!(covered > by_spheres, "{covered} vs {by_spheres}");
}

/// Mean red minus blue at the pixels where `mask` shows the ligand's amber
/// carbons: how much of the ligand's warm colour comes through.
fn warmth_at_ligand(image: &Image, mask: &Image) -> f32 {
    let (mut sum, mut count) = (0.0, 0);
    for (px, m) in image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(mask.rgba.as_chunks::<4>().0)
    {
        let [r, g, b] = [m[0] as f32, m[1] as f32, m[2] as f32];
        if r > 90.0 && g > 0.45 * r && g < 0.8 * r && b < 0.6 * g {
            sum += px[0] as f32 - px[2] as f32;
            count += 1;
        }
    }
    sum / count.max(1) as f32
}

/// A transparent surface shows what is inside it: the ligand, buried in
/// the receptor's surface, is hidden by the opaque (neutral grey) surface
/// and its warm colour comes through the transparent one; and the surface
/// is drawn (the picture is not the ligand alone), with no pinholes to the
/// background inside it.
#[test]
fn the_ligand_shows_through_a_transparent_surface() {
    let Some(gpu) = common::gpu_or_skip("the_ligand_shows_through_a_transparent_surface") else {
        return;
    };
    let arena = common::reference_arena();
    let ligand = Layer::new(
        AtomSet::Ligand,
        Style::carbons(
            Representation::BallAndStick,
            ColorScheme::Uniform(LIGAND_CARBON),
        ),
    );
    let surface = |opacity: f32| {
        Layer::new(
            AtomSet::Polymer,
            Style::uniform(Representation::Surface, ColorScheme::Uniform(0xf0f0f0))
                .with_opacity(opacity),
        )
    };
    let mut renderer =
        Renderer::with_occlusion(&gpu.device, OFFSCREEN_FORMAT, OcclusionQuality::low());
    let mut scene =
        Scene::with_layers(&gpu.device, &renderer, &arena, &[surface(1.0)]).expect("scene");
    // The same view in all three: framed on the whole receptor.
    let camera = OrbitCamera::framing(
        scene.visible_bounds().expect("atoms"),
        WIDTH as f32 / HEIGHT as f32,
    );
    let mut target = OffscreenTarget::new(&gpu.device, WIDTH, HEIGHT);
    let mut render = |layers: &[Layer]| {
        scene.set_layers(&gpu.device, &renderer, &arena, layers);
        target.render(
            &gpu.device,
            &gpu.queue,
            &mut renderer,
            &mut scene,
            &FrameParams {
                look: look("simple"),
                ..FrameParams::new(camera)
            },
        );
        target.read_rgba(&gpu.device, &gpu.queue)
    };
    let alone = render(std::slice::from_ref(&ligand));
    let opaque = render(&[surface(1.0), ligand.clone()]);
    let transparent = render(&[surface(0.35), ligand.clone()]);
    let surface_only = render(&[surface(0.35)]);
    common::write_bmp(&transparent, "egfr-transparent-surface");
    assert!(amber_pixels(&alone) > 40, "{}", amber_pixels(&alone));
    let [opaque_warmth, transparent_warmth] =
        [&opaque, &transparent].map(|image| warmth_at_ligand(image, &alone));
    eprintln!(
        "red − blue where the ligand is: under an opaque surface {opaque_warmth:.1},          a transparent one {transparent_warmth:.1}"
    );
    assert!(opaque_warmth.abs() < 8.0, "{opaque_warmth}");
    assert!(transparent_warmth > 30.0, "{transparent_warmth}");
    // Pinholes: background pixels inside the opaque surface's silhouette.
    let background = opaque.pixel(0, 0);
    let mut holes = 0;
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            if opaque.pixel(x, y) != background && surface_only.pixel(x, y) == background {
                holes += 1;
            }
        }
    }
    eprintln!("{holes} pinholes");
    assert!(
        holes < 5,
        "{holes} pixels see through the transparent surface to the background"
    );
}

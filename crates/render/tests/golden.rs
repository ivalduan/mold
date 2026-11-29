//! Headless render test: the EGFR fixture drawn with each representation,
//! and with each lighting look, to an offscreen target, compared by
//! perceptual hash against committed golden hashes. Skips (passes, with the
//! reason printed) when there is no adapter.

mod common;

use mold_render::hash::{DHash, dhash};
use mold_render::{
    FrameParams, Image, Look, OFFSCREEN_FORMAT, OcclusionQuality, OffscreenTarget, OrbitCamera,
    Renderer, Representation, Scene, guess_bonds,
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
    let arena = common::reference_arena();
    let bonds = guess_bonds(&arena);
    let mut renderer =
        Renderer::with_occlusion(&gpu.device, OFFSCREEN_FORMAT, OcclusionQuality::low());
    let mut scene = Scene::new(&gpu.device, &renderer, &arena, &bonds).expect("scene");
    let bounds = scene.visible_bounds().expect("atoms");
    let mut camera = OrbitCamera::framing(bounds, WIDTH as f32 / HEIGHT as f32);
    camera.yaw += yaw;
    let mut target = OffscreenTarget::new(&gpu.device, WIDTH, HEIGHT);
    target.render(
        &gpu.device,
        &gpu.queue,
        &mut renderer,
        &mut scene,
        &FrameParams {
            look,
            ..FrameParams::new(camera, representation)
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

//! Renders a structure to a PNG at still-image quality: every antialiasing
//! sample, occlusion fully baked.
//!
//! ```text
//! cargo run -p mold-render --release --example figure -- fixtures/egfr/reference.cif \
//!     --look figure --rep complex --size 1600x1200 --ortho --out egfr.png
//! cargo run -p mold-render --release --example figure -- fixtures/egfr/receptor.cif \
//!     fixtures/egfr/reference_ligand.sdf --rep shared --out docked.png
//! ```
//! Inputs: PDB / mmCIF structures and SDF files, all into one arena, one pose
//! per structure or SDF record, in order.
//! `--focus-ligand` aims at the ligands (with `--zoom`, a pocket close-up).
//! Looks: `soft` (default), `full`, `figure`, `illustrative`, `simple`.
//! Layers: `complex` (default: cartoon by chain, pocket side chains, ligand
//! ball & stick), `shared` (the first pose as a shared receptor under every
//! pose's ligand), `cartoon` (coloured by secondary structure, with the
//! ligands), `surface` (the polymer's molecular surface by chain),
//! `pocket` (`complex` with a transparent pocket surface), `shared-pocket`
//! (`shared` with it), or everything as `spheres`, `ball` or `sticks`.

use std::path::PathBuf;
use std::time::Instant;

use mold_mol::Arena;
use mold_mol::PoseId;
use mold_render::{
    FrameParams, Gpu, Layer, Look, OFFSCREEN_FORMAT, OffscreenTarget, OrbitCamera, Renderer,
    Representation, Scene, preset,
};

struct Args {
    inputs: Vec<PathBuf>,
    look: Look,
    layers: Vec<Layer>,
    size: (u32, u32),
    orthographic: bool,
    yaw: f32,
    pitch: f32,
    zoom: f32,
    /// Aim at the ligands' centre instead of the scene's.
    focus_ligand: bool,
    out: PathBuf,
}

fn parse() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut parsed = Args {
        inputs: Vec::new(),
        look: Look::default(),
        layers: preset::complex(),
        size: (1600, 1200),
        orthographic: false,
        yaw: 0.6,
        pitch: 0.35,
        zoom: 1.0,
        focus_ligand: false,
        out: PathBuf::from("figure.png"),
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--look" => {
                parsed.look = match value()?.as_str() {
                    "soft" => Look::default(),
                    "full" => Look {
                        lighting: mold_render::Lighting::Full,
                        ..Look::default()
                    },
                    "figure" => Look::figure(),
                    "illustrative" => Look::illustrative(),
                    "simple" => Look::simple(),
                    other => return Err(format!("unknown look {other}")),
                }
            }
            "--rep" => {
                parsed.layers = match value()?.as_str() {
                    "complex" => preset::complex(),
                    "shared" => preset::shared_receptor(PoseId(0)),
                    "cartoon" => preset::cartoon(),
                    "surface" => preset::surface(),
                    "pocket" => preset::pocket(),
                    "shared-pocket" => preset::shared_pocket(PoseId(0)),
                    "spheres" => preset::whole(Representation::SpaceFilling),
                    "ball" => preset::whole(Representation::BallAndStick),
                    "sticks" => preset::whole(Representation::Sticks),
                    other => return Err(format!("unknown layers {other}")),
                }
            }
            "--size" => {
                let v = value()?;
                let (w, h) = v.split_once('x').ok_or("--size WxH")?;
                parsed.size = (
                    w.parse().map_err(|_| "--size WxH")?,
                    h.parse().map_err(|_| "--size WxH")?,
                );
            }
            "--ortho" => parsed.orthographic = true,
            "--yaw" => {
                parsed.yaw = value()?
                    .parse::<f32>()
                    .map_err(|e| e.to_string())?
                    .to_radians()
            }
            "--pitch" => {
                parsed.pitch = value()?
                    .parse::<f32>()
                    .map_err(|e| e.to_string())?
                    .to_radians()
            }
            "--focus-ligand" => parsed.focus_ligand = true,
            "--zoom" => parsed.zoom = value()?.parse().map_err(|_| "--zoom F")?,
            "--samples" => {
                parsed.look.samples = value()?.parse().map_err(|_| "--samples N")?;
            }
            "--white" => parsed.look.background = [1.0; 3],
            "--out" => parsed.out = PathBuf::from(value()?),
            _ if !arg.starts_with("--") => parsed.inputs.push(PathBuf::from(arg)),
            _ => return Err(format!("unknown flag {arg}")),
        }
    }
    if parsed.inputs.is_empty() {
        return Err("usage: figure <structure or sdf>... [flags]".into());
    }
    Ok(parsed)
}

fn main() {
    let args = match parse() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    let gpu = Gpu::headless().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let mut arena = Arena::new();
    for input in &args.inputs {
        let sdf = input
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sdf"));
        let read = if sdf {
            mold_mol::sdf::read_sdf_file(&mut arena, input).map(|_| ())
        } else {
            mold_mol::io::read_file(&mut arena, input, &Default::default()).map(|_| ())
        };
        read.unwrap_or_else(|e| {
            eprintln!("{}: {e}", input.display());
            std::process::exit(1);
        });
    }
    let mut renderer = Renderer::new(&gpu.device, OFFSCREEN_FORMAT);
    let mut scene =
        Scene::with_layers(&gpu.device, &renderer, &arena, &args.layers).expect("scene");
    let (width, height) = args.size;
    let mut camera = OrbitCamera {
        yaw: args.yaw,
        pitch: args.pitch,
        orthographic: args.orthographic,
        ..OrbitCamera::default()
    };
    camera.fit(
        scene.visible_bounds().expect("atoms"),
        width as f32 / height as f32,
    );
    camera.distance /= args.zoom.max(0.01);
    if args.focus_ligand {
        let classes = mold_render::classify(&arena);
        let ligand: Vec<[f32; 3]> = (0..arena.atom_count())
            .filter(|&a| classes[a] == mold_render::AtomClass::Ligand)
            .map(|a| arena.positions()[a])
            .collect();
        if let Some(bounds) = mold_render::BoundingSphere::from_points(&ligand, 0.0) {
            camera.target = bounds.center;
        }
    }
    let params = FrameParams {
        look: args.look,
        ..FrameParams::new(camera)
    };
    let mut target = OffscreenTarget::new(&gpu.device, width, height);
    let started = Instant::now();
    let frames =
        target.render_converged(&gpu.device, &gpu.queue, &mut renderer, &mut scene, &params);
    let image = target.read_rgba(&gpu.device, &gpu.queue);
    eprintln!(
        "{} poses, {} atoms, {} bonds: {frames} frames in {:.0} ms on {}",
        arena.pose_count(),
        arena.atom_count(),
        scene.bond_count(),
        started.elapsed().as_secs_f32() * 1000.0,
        gpu.adapter_name()
    );
    std::fs::write(&args.out, png(&image)).expect("writing the PNG");
    eprintln!("wrote {}", args.out.display());
}

/// A minimal PNG: RGBA8, zlib "stored" blocks (no compression).
fn png(image: &mold_render::Image) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }
    let (w, h) = (image.width, image.height);
    let mut raw = Vec::with_capacity(((w * 4 + 1) * h) as usize);
    for row in image.rgba.chunks_exact((w * 4) as usize) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut zlib = vec![0x78, 0x01];
    for (i, block) in raw.chunks(65_535).enumerate() {
        let last = (i + 1) * 65_535 >= raw.len();
        zlib.push(u8::from(last));
        let len = block.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend_from_slice(&w.to_be_bytes());
    header.extend_from_slice(&h.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

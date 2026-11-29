//! Renders a structure to a PNG at still-image quality: every antialiasing
//! sample, occlusion fully baked.
//!
//! ```text
//! cargo run -p mold-render --release --example figure -- fixtures/egfr/reference.cif \
//!     --look figure --rep spheres --size 1600x1200 --ortho --out egfr.png
//! ```
//! Looks: `soft` (default), `full`, `figure`, `illustrative`, `simple`.
//! Representations: `spheres` (default), `ball`, `sticks`.

use std::path::PathBuf;
use std::time::Instant;

use mold_mol::Arena;
use mold_render::{
    FrameParams, Gpu, Look, OFFSCREEN_FORMAT, OffscreenTarget, OrbitCamera, Renderer,
    Representation, Scene, guess_bonds,
};

struct Args {
    input: PathBuf,
    look: Look,
    representation: Representation,
    size: (u32, u32),
    orthographic: bool,
    yaw: f32,
    pitch: f32,
    out: PathBuf,
}

fn parse() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut parsed = Args {
        input: PathBuf::new(),
        look: Look::default(),
        representation: Representation::SpaceFilling,
        size: (1600, 1200),
        orthographic: false,
        yaw: 0.6,
        pitch: 0.35,
        out: PathBuf::from("figure.png"),
    };
    let mut input = None;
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
                parsed.representation = match value()?.as_str() {
                    "spheres" => Representation::SpaceFilling,
                    "ball" => Representation::BallAndStick,
                    "sticks" => Representation::Sticks,
                    other => return Err(format!("unknown representation {other}")),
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
            "--samples" => {
                parsed.look.samples = value()?.parse().map_err(|_| "--samples N")?;
            }
            "--white" => parsed.look.background = [1.0; 3],
            "--out" => parsed.out = PathBuf::from(value()?),
            _ if !arg.starts_with("--") => input = Some(PathBuf::from(arg)),
            _ => return Err(format!("unknown flag {arg}")),
        }
    }
    parsed.input = input.ok_or("usage: figure <structure> [flags]")?;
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
    mold_mol::io::read_file(&mut arena, &args.input, &Default::default()).unwrap_or_else(|e| {
        eprintln!("{}: {e}", args.input.display());
        std::process::exit(1);
    });
    let bonds = guess_bonds(&arena);
    let mut renderer = Renderer::new(&gpu.device, OFFSCREEN_FORMAT);
    let mut scene = Scene::new(&gpu.device, &renderer, &arena, &bonds).expect("scene");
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
    let params = FrameParams {
        look: args.look,
        ..FrameParams::new(camera, args.representation)
    };
    let mut target = OffscreenTarget::new(&gpu.device, width, height);
    let started = Instant::now();
    let frames =
        target.render_converged(&gpu.device, &gpu.queue, &mut renderer, &mut scene, &params);
    let image = target.read_rgba(&gpu.device, &gpu.queue);
    eprintln!(
        "{}: {} atoms, {frames} frames in {:.0} ms on {}",
        args.input.display(),
        arena.atom_count(),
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

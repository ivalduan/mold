//! Molecular rendering in pure `wgpu`: camera, scene, impostor pipelines,
//! picking, offscreen rendering. Never sees GPUI and owns no window or
//! surface; it is handed a device (or creates one headless) and draws into a
//! texture or a surface someone else made.
//!
//! - [`Gpu`]: device + queue, created headless or from an instance.
//! - [`OrbitCamera`]: orbit / pan / zoom, fit to bounds, re-aim on a point.
//! - [`Scene`]: an [`Arena`](mold_mol::Arena) on the GPU (positions as-is),
//!   drawn as [`layer`]s: atom sets (polymer, ligand, pocket, …) in some
//!   poses, each in a representation and colour scheme; per-pose visibility
//!   as draw ranges; a shared receptor drawn once under many poses.
//! - [`Renderer`]: sphere and stick impostors (two triangles each, ray-cast
//!   per fragment, exact depth), cartoon ribbons and molecular surfaces into
//!   a G-buffer, then lit with baked ambient occlusion, shadows, silhouettes
//!   and depth cueing; transparent surfaces composited over without
//!   sorting; accumulated over jittered samples while the view is still.
//! - [`surface`]: the solvent-excluded surface of a set of atoms, as a mesh;
//!   [`secondary`]: three-state secondary structure for the cartoon.
//! - [`Look`]: the lighting preset, silhouettes, fog and background.
//! - [`pick`] / [`FrameTargets::read_id`]: GPU readback of the atom under a
//!   pixel → `(PoseId, atom)`.
//! - [`OffscreenTarget`]: render to a texture and read back RGBA.
//! - [`host`]: the interactive render thread the viewport drives.
//!
//! See `CLAUDE.md` in this crate.

mod bonds;
mod camera;
pub mod focus;
mod gpu;
pub mod hash;
pub mod host;
pub mod layer;
mod look;
pub mod ray;
mod renderer;
mod scene;
pub mod secondary;
mod shadow;
mod style;
pub mod surface;

pub use bonds::{BOND_TOLERANCE, MIN_BOND_LENGTH, guess_bonds, guess_bonds_in};
pub use camera::{BoundingSphere, OrbitCamera, Ray};
pub use gpu::{DXC_ENV, Gpu, GpuError, find_dxc};
pub use layer::{AtomClass, AtomSet, ColorScheme, Layer, PoseScope, Style, classify, preset};
pub use look::{DEFAULT_BACKGROUND, Lighting, Look, MAX_OCCLUSION_DIRECTIONS, OcclusionQuality};
pub use renderer::{
    DEFAULT_CLEAR, DEPTH_FORMAT, FrameParams, FrameTargets, HIGHLIGHT, ID_FORMAT, Image,
    OFFSCREEN_FORMAT, OffscreenTarget, Pick, Renderer, pick,
};
pub use scene::{Scene, SceneError};
pub use style::{
    B_FACTOR_RAMP, CHAIN_PALETTE, LIGAND_CARBON, PLDDT_PALETTE, POCKET_SURFACE, Radii,
    Representation, SECONDARY_PALETTE, STICK_RADIUS, covalent_radius, element_color, element_srgb,
    srgb_hex_to_linear, vdw_radius,
};

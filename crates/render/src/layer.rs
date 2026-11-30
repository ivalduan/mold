//! What is drawn, and how: **layers**.
//!
//! A scene is drawn as a list of [`Layer`]s. Each picks a set of atoms
//! ([`AtomSet`]: polymer, ligand, pocket, …) in some poses ([`PoseScope`]),
//! and draws them in one [`Style`]: a representation and a colour scheme.
//! Overlapping layers both draw (the nearer surface wins per pixel).
//!
//! The **shared receptor** is a layer scoped to one pose: drawn once, whatever
//! poses are shown, while a ligand layer scoped to each pose follows
//! per-pose visibility. That is how 500 superimposed poses stay inside the
//! frame budget ([`preset::shared_receptor`]).
//!
//! A [`Representation::Cartoon`] layer draws the backbone of its polymer
//! residues as a ribbon through their CA atoms, shaped by their secondary
//! structure ([`crate::secondary`]): one small record per residue (CA, O, C,
//! state, fragment ends), and the ribbon is built on the GPU from them.
//!
//! A [`Representation::Surface`] layer draws the solvent-excluded surface
//! ([`crate::surface`]) of the molecules its atoms belong to, computed once
//! per scene and molecule and kept; only the patches whose atoms are the
//! layer's are drawn, so a pocket layer shows the receptor's surface around
//! the pocket. With [`Style::opacity`] below 1 it is transparent
//! (order-independent, see the renderer).
//!
//! Bonds come from `mold-mol` (SDF bond blocks, with their orders); a pose
//! that has none (PDB, mmCIF) gets distance-guessed single bonds
//! ([`crate::guess_bonds_in`]). Double, triple and aromatic bonds are drawn
//! as extra, thinner sticks beside the bond, on the side of a ring or a
//! substituent: one for a double bond, a dashed one for an aromatic bond,
//! one on each side for a triple bond.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use glam::Vec3;
use mold_mol::{Arena, Bond, BondOrder, Element, PoseId};

use crate::bonds::guess_bonds_in;
use crate::camera::BoundingSphere;
use crate::secondary::{SecondaryStructure, assign};
use crate::style::{
    B_FACTOR_RAMP, CHAIN_PALETTE, LIGAND_CARBON, PLDDT_PALETTE, POCKET_SURFACE, Representation,
    SECONDARY_PALETTE, element_srgb,
};
use crate::surface::{Mesh, molecular_surface};

/// What kind of molecule an atom belongs to (by its residue).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomClass {
    /// Amino acids and nucleotides, including modified residues written as
    /// hetero groups (they keep the backbone atoms `N`, `CA`, `C`).
    Polymer,
    /// Any other hetero group: ligands, cofactors, sugars, buffer molecules.
    Ligand,
    Water,
    /// A hetero group of one atom that is not H, C, N, O, P or S: metal and
    /// halide ions.
    Ion,
}

const WATER_NAMES: [&str; 5] = ["HOH", "WAT", "DOD", "H2O", "SOL"];

/// The class of every atom of `arena`, by residue.
pub fn classify(arena: &Arena) -> Vec<AtomClass> {
    let mut classes = vec![AtomClass::Ligand; arena.atom_count()];
    let names = arena.atom_names();
    let elements = arena.elements();
    for residue in arena.residues() {
        let atoms = residue.atoms.clone();
        let class = if WATER_NAMES.contains(&residue.name.as_str()) {
            AtomClass::Water
        } else if !residue.hetero
            || ["N", "CA", "C"]
                .iter()
                .all(|n| names[atoms.clone()].iter().any(|a| a.as_str() == *n))
        {
            // A modified residue keeps its backbone.
            AtomClass::Polymer
        } else if atoms.len() == 1
            && !matches!(
                elements[atoms.start].atomic_number(),
                1 | 6 | 7 | 8 | 15 | 16
            )
        {
            AtomClass::Ion
        } else {
            AtomClass::Ligand
        };
        classes[atoms].fill(class);
    }
    classes
}

/// Which atoms of a pose a layer draws.
#[derive(Clone, Debug, PartialEq)]
pub enum AtomSet {
    All,
    Polymer,
    Ligand,
    Water,
    Ions,
    /// Whole polymer residues with an atom within `radius` Å of a ligand atom
    /// of any pose (so a shared receptor's pocket is around every pose's
    /// ligand). Taken when the layers are set; moving atoms later does not
    /// change it.
    Pocket {
        radius: f32,
    },
    /// The same residues without their backbone `N`, `C` and `O` (CA kept,
    /// so the side chains meet a cartoon): pocket side chains over a ribbon.
    PocketSideChains {
        radius: f32,
    },
    /// Polymer atoms (not whole residues) within `radius` Å of a ligand
    /// atom of any pose: the atoms lining the pocket. As a
    /// [`Representation::Surface`], the pocket's surface.
    PocketLining {
        radius: f32,
    },
    /// Explicit global atom indices (any order; duplicates are ignored).
    Atoms(Arc<[u32]>),
}

/// Which poses a layer draws.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PoseScope {
    /// Every pose, following per-pose visibility ([`crate::Scene::show_only`]).
    #[default]
    Each,
    /// This pose only, **whatever poses are shown**: a shared receptor.
    Only(PoseId),
}

/// How a layer is coloured.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColorScheme {
    /// CPK, by element.
    Element,
    /// One colour, sRGB `0xRRGGBB`.
    Uniform(u32),
    /// By chain, the n-th chain of each pose in [`CHAIN_PALETTE`]`[n]`.
    Chain,
    /// By pose: a distinct soft hue per pose.
    Pose,
    /// B-factor on a blue–white–red ramp from `min` to `max`.
    BFactor { min: f32, max: f32 },
    /// The B-factor column read as pLDDT (AlphaFold, Boltz, Chai write it
    /// there), in AlphaFold's four confidence bands.
    Plddt,
    /// By the residue's secondary structure: helix, strand, coil
    /// ([`crate::style::SECONDARY_PALETTE`]).
    SecondaryStructure,
}

/// How a layer's atoms look.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub representation: Representation,
    pub color: ColorScheme,
    /// Colour only carbons by [`Style::color`]; every other element keeps its
    /// element colour (the usual "carbons by chain" figure).
    pub heteroatoms_by_element: bool,
    /// 1 is opaque. Below 1 a [`Representation::Surface`] is drawn
    /// transparent (the other representations are always opaque).
    pub opacity: f32,
}

impl Style {
    /// Every atom by element.
    pub const fn element(representation: Representation) -> Self {
        Self {
            representation,
            color: ColorScheme::Element,
            heteroatoms_by_element: false,
            opacity: 1.0,
        }
    }

    /// Carbons in `color`, the other elements by element.
    pub const fn carbons(representation: Representation, color: ColorScheme) -> Self {
        Self {
            representation,
            color,
            heteroatoms_by_element: true,
            opacity: 1.0,
        }
    }

    /// Every atom in `color`.
    pub const fn uniform(representation: Representation, color: ColorScheme) -> Self {
        Self {
            representation,
            color,
            heteroatoms_by_element: false,
            opacity: 1.0,
        }
    }

    /// The same style at `opacity` (clamped to 0–1).
    pub const fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity.clamp(0.0, 1.0);
        self
    }

    /// Drawn transparent: a surface with opacity below 1.
    pub fn is_transparent(&self) -> bool {
        self.representation.draws_surface() && self.opacity < 1.0
    }
}

/// A set of atoms in some poses, drawn in one style.
#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub atoms: AtomSet,
    pub poses: PoseScope,
    pub style: Style,
}

impl Layer {
    /// `atoms` of every pose, in `style`.
    pub fn new(atoms: AtomSet, style: Style) -> Self {
        Self {
            atoms,
            poses: PoseScope::Each,
            style,
        }
    }

    /// The same layer, for pose `pose` only.
    pub fn only(mut self, pose: PoseId) -> Self {
        self.poses = PoseScope::Only(pose);
        self
    }
}

/// Ready-made layer lists.
pub mod preset {
    use super::*;

    /// Everything in one representation, coloured by element: the first
    /// renderer's picture.
    pub fn whole(representation: Representation) -> Vec<Layer> {
        vec![Layer::new(AtomSet::All, Style::element(representation))]
    }

    /// Pocket side chains in the presets: residues with an atom this close
    /// to a ligand, Å.
    pub const POCKET_RADIUS: f32 = 5.0;

    /// A protein–ligand complex: polymer as a cartoon coloured by chain, the
    /// side chains of the pocket in sticks (carbons by chain), ligands in
    /// ball & stick with amber carbons, ions as spheres, water hidden.
    pub fn complex() -> Vec<Layer> {
        vec![
            Layer::new(
                AtomSet::Polymer,
                Style::uniform(Representation::Cartoon, ColorScheme::Chain),
            ),
            Layer::new(
                AtomSet::PocketSideChains {
                    radius: POCKET_RADIUS,
                },
                Style::carbons(Representation::Sticks, ColorScheme::Chain),
            ),
            Layer::new(
                AtomSet::Ligand,
                Style::carbons(
                    Representation::BallAndStick,
                    ColorScheme::Uniform(LIGAND_CARBON),
                ),
            ),
            Layer::new(AtomSet::Ions, Style::element(Representation::SpaceFilling)),
        ]
    }

    /// The fold: polymer as a cartoon coloured by secondary structure,
    /// ligands in ball & stick with amber carbons, ions as spheres.
    pub fn cartoon() -> Vec<Layer> {
        vec![
            Layer::new(
                AtomSet::Polymer,
                Style::uniform(Representation::Cartoon, ColorScheme::SecondaryStructure),
            ),
            Layer::new(
                AtomSet::Ligand,
                Style::carbons(
                    Representation::BallAndStick,
                    ColorScheme::Uniform(LIGAND_CARBON),
                ),
            ),
            Layer::new(AtomSet::Ions, Style::element(Representation::SpaceFilling)),
        ]
    }

    /// The molecular surface of the polymer coloured by chain, ligands in
    /// ball & stick with amber carbons, ions as spheres.
    pub fn surface() -> Vec<Layer> {
        vec![
            Layer::new(
                AtomSet::Polymer,
                Style::uniform(Representation::Surface, ColorScheme::Chain),
            ),
            Layer::new(
                AtomSet::Ligand,
                Style::carbons(
                    Representation::BallAndStick,
                    ColorScheme::Uniform(LIGAND_CARBON),
                ),
            ),
            Layer::new(AtomSet::Ions, Style::element(Representation::SpaceFilling)),
        ]
    }

    /// The opacity of the pocket surface in [`pocket`] and
    /// [`shared_pocket`].
    pub const POCKET_SURFACE_OPACITY: f32 = 0.5;

    /// How far from a ligand the pocket surface in [`pocket`] and
    /// [`shared_pocket`] reaches, Å (it fades out over its last
    /// [`SURFACE_FADE`]).
    pub const POCKET_SURFACE_RADIUS: f32 = 6.0;

    /// The receptor's surface lining the pocket, transparent.
    fn pocket_surface() -> Layer {
        Layer::new(
            AtomSet::PocketLining {
                radius: POCKET_SURFACE_RADIUS,
            },
            Style::uniform(
                Representation::Surface,
                ColorScheme::Uniform(POCKET_SURFACE),
            )
            .with_opacity(POCKET_SURFACE_OPACITY),
        )
    }

    /// A binding site: [`complex`] with the receptor's surface around the
    /// pocket, transparent, so the ligand shows in its pocket.
    pub fn pocket() -> Vec<Layer> {
        let mut layers = complex();
        layers.push(pocket_surface());
        layers
    }

    /// [`shared_receptor`] with the receptor's pocket surface (around every
    /// pose's ligand), transparent and drawn once.
    pub fn shared_pocket(receptor: PoseId) -> Vec<Layer> {
        let mut layers = shared_receptor(receptor);
        layers.push(pocket_surface().only(receptor));
        layers
    }

    /// Many poses over one receptor: the cartoon, pocket side chains and
    /// ions of `receptor` drawn once, and the ligands of every shown pose
    /// (the pocket is around all of them). Works for a receptor pose plus
    /// ligand-only poses (docking) and for full complexes superimposed in
    /// one frame (co-folding); in the second case the other poses'
    /// receptors are not drawn at all.
    pub fn shared_receptor(receptor: PoseId) -> Vec<Layer> {
        vec![
            Layer::new(
                AtomSet::Polymer,
                Style::uniform(Representation::Cartoon, ColorScheme::Chain),
            )
            .only(receptor),
            Layer::new(
                AtomSet::PocketSideChains {
                    radius: POCKET_RADIUS,
                },
                Style::carbons(Representation::Sticks, ColorScheme::Chain),
            )
            .only(receptor),
            Layer::new(AtomSet::Ions, Style::element(Representation::SpaceFilling)).only(receptor),
            Layer::new(
                AtomSet::Ligand,
                Style::carbons(
                    Representation::BallAndStick,
                    ColorScheme::Uniform(LIGAND_CARBON),
                ),
            ),
        ]
    }
}

/// What every layer is built from: bonds, atom classes and secondary
/// structure of the whole arena, taken once per scene; and the molecular
/// surfaces computed so far, kept for the scene's life.
#[derive(Debug, Default)]
pub(crate) struct Context {
    pub topology: Topology,
    pub classes: Vec<AtomClass>,
    /// Per residue.
    pub secondary: Vec<SecondaryStructure>,
    /// By (pose, [`envelope`]).
    surfaces: Mutex<HashMap<(usize, u32), Arc<Mesh>>>,
}

/// The [`envelope`] of a pose's polymer.
const POLYMER_ENVELOPE: u32 = u32::MAX;

/// The molecule whose surface an atom is on: its pose's polymer
/// ([`POLYMER_ENVELOPE`]), its own residue (ligands and ions, by residue
/// index), or none (water).
fn envelope(arena: &Arena, classes: &[AtomClass], atom: usize) -> Option<u32> {
    match classes[atom] {
        AtomClass::Polymer => Some(POLYMER_ENVELOPE),
        AtomClass::Water => None,
        AtomClass::Ligand | AtomClass::Ion => Some(arena.residue_indices()[atom]),
    }
}

impl Context {
    pub fn new(arena: &Arena) -> Self {
        Self {
            topology: Topology::from_arena(arena),
            classes: classify(arena),
            secondary: assign(arena),
            surfaces: Mutex::default(),
        }
    }

    /// The molecular surface of one [`envelope`] of pose `pose`, computed
    /// the first time it is asked for.
    pub fn surface(&self, arena: &Arena, pose: usize, envelope: u32) -> Arc<Mesh> {
        let key = (pose, envelope);
        let cached = |surfaces: &Mutex<HashMap<(usize, u32), Arc<Mesh>>>| {
            surfaces
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned()
        };
        if let Some(mesh) = cached(&self.surfaces) {
            return mesh;
        }
        let atoms: Vec<u32> = if envelope == POLYMER_ENVELOPE {
            arena.poses()[pose]
                .atoms
                .clone()
                .filter(|&a| self.classes[a] == AtomClass::Polymer)
                .map(|a| a as u32)
                .collect()
        } else {
            arena.residues()[envelope as usize]
                .atoms
                .clone()
                .map(|a| a as u32)
                .collect()
        };
        let mesh = Arc::new(molecular_surface(arena, &atoms));
        self.surfaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, mesh.clone());
        mesh
    }
}

// ---- Topology -----------------------------------------------------------------

/// Every pose's bonds: `mold-mol`'s where the pose has any, else guessed
/// single bonds. Global atom indices, `a < b`, sorted by `a` within a pose.
#[derive(Debug, Default)]
pub(crate) struct Topology {
    pub bonds: Vec<Bond>,
    /// Per pose: its run of `bonds`.
    pub pose_bonds: Vec<Range<usize>>,
    /// Neighbours of every atom (CSR), only when some bond is not single:
    /// what places the second stick of a double bond.
    adjacency: Option<(Vec<u32>, Vec<u32>)>,
    /// How many poses had no bonds in the arena and were guessed.
    pub guessed_poses: usize,
}

impl Topology {
    pub fn from_arena(arena: &Arena) -> Self {
        let mut bonds = Vec::new();
        let mut pose_bonds = Vec::with_capacity(arena.pose_count());
        let mut guessed_poses = 0;
        for (id, pose) in arena.pose_ids().zip(arena.poses()) {
            let start = bonds.len();
            match arena.pose_bonds(id) {
                Some(own) if !own.is_empty() => {
                    bonds.extend(own.iter().map(|b| Bond {
                        a: b.a.min(b.b),
                        b: b.a.max(b.b),
                        order: b.order,
                    }));
                }
                _ => {
                    let range = pose.atoms.clone();
                    if !range.is_empty() {
                        guessed_poses += 1;
                    }
                    let guessed = guess_bonds_in(
                        &arena.positions()[range.clone()],
                        &arena.elements()[range.clone()],
                        range.start as u32,
                    );
                    bonds.extend(guessed.into_iter().map(|[a, b]| Bond {
                        a,
                        b,
                        order: BondOrder::Single,
                    }));
                }
            }
            bonds[start..].sort_unstable_by_key(|b| (b.a, b.b));
            pose_bonds.push(start..bonds.len());
        }
        let adjacency = bonds
            .iter()
            .any(|b| b.order != BondOrder::Single)
            .then(|| adjacency(arena.atom_count(), &bonds));
        Self {
            bonds,
            pose_bonds,
            adjacency,
            guessed_poses,
        }
    }

    fn neighbours(&self, atom: u32) -> &[u32] {
        match &self.adjacency {
            Some((offsets, list)) => {
                &list[offsets[atom as usize] as usize..offsets[atom as usize + 1] as usize]
            }
            None => &[],
        }
    }

    /// Whether `to` can be reached from `from` in at most `steps` bonds
    /// without passing through `avoid`.
    fn reaches(&self, from: u32, to: u32, avoid: u32, steps: u32) -> bool {
        let mut frontier = vec![from];
        let mut seen = HashSet::from([from, avoid]);
        for _ in 0..steps {
            let mut next = Vec::new();
            for &atom in &frontier {
                for &n in self.neighbours(atom) {
                    if n == to {
                        return true;
                    }
                    if seen.insert(n) {
                        next.push(n);
                    }
                }
            }
            frontier = next;
        }
        false
    }

    /// The atom that decides which side of bond `a`–`b` its second stick goes
    /// on: a neighbour in a ring with the bond (so the line is drawn inside
    /// the ring), else a heavy-atom substituent, else any neighbour.
    fn side_reference(&self, a: u32, b: u32, elements: &[Element]) -> Option<u32> {
        let candidates = || {
            self.neighbours(a)
                .iter()
                .filter(move |&&n| n != b)
                .map(move |&n| (n, b, a))
                .chain(
                    self.neighbours(b)
                        .iter()
                        .filter(move |&&n| n != a)
                        .map(move |&n| (n, a, b)),
                )
        };
        // In a ring of up to 8 with the bond: from the neighbour back to the
        // bond's far atom, not through its own.
        candidates()
            .find(|&(n, far, near)| self.reaches(n, far, near, 6))
            .or_else(|| candidates().find(|&(n, _, _)| elements[n as usize] != Element::H))
            .or_else(|| candidates().next())
            .map(|(n, _, _)| n)
    }
}

fn adjacency(atoms: usize, bonds: &[Bond]) -> (Vec<u32>, Vec<u32>) {
    let mut offsets = vec![0u32; atoms + 1];
    for b in bonds {
        offsets[b.a as usize + 1] += 1;
        offsets[b.b as usize + 1] += 1;
    }
    for i in 0..atoms {
        offsets[i + 1] += offsets[i];
    }
    let mut fill = offsets.clone();
    let mut list = vec![0u32; offsets[atoms] as usize];
    for b in bonds {
        for (from, to) in [(b.a, b.b), (b.b, b.a)] {
            list[fill[from as usize] as usize] = to;
            fill[from as usize] += 1;
        }
    }
    (offsets, list)
}

// ---- Building a layer -----------------------------------------------------------

/// No atom (a stick with no side reference).
pub(crate) const NO_ATOM: u32 = u32::MAX;

/// What a stick instance is: the bond itself, or one of the extra sticks
/// beside it that show its order. Read by `stick_vs` in `impostor.wgsl`.
pub(crate) mod stick_kind {
    pub const BOND: u32 = 0;
    /// A thin stick beside the bond, towards the side reference.
    pub const SIDE: u32 = 1;
    /// One dash of a dashed thin stick (aromatic), towards the reference;
    /// bits 8–15 the dash, 16–23 the number of dashes.
    pub const DASH: u32 = 2;
    /// A thin stick on the side away from the reference (triple bonds).
    pub const SIDE_AWAY: u32 = 3;
}

/// Dashes in an aromatic bond's dashed stick.
const DASHES: u32 = 3;

/// One layer, flattened for the GPU.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct LayerData {
    /// Global atom indices, ascending.
    pub atoms: Vec<u32>,
    /// Per atom (parallel to `atoms`): sRGB RGBA8, R in the low byte.
    pub colors: Vec<u32>,
    /// `[a, b, reference, kind]`: `a`, `b` index `atoms` (layer-local), the
    /// reference is a global atom index or [`NO_ATOM`].
    pub sticks: Vec<[u32; 4]>,
    /// Cartoon layers: per residue with a CA, `[ca, o, c, flags]` (global
    /// atoms, `o`/`c` may be [`NO_ATOM`]); see [`trace_flags`].
    pub trace: Vec<[u32; 4]>,
    /// Per trace record: sRGB RGBA8 of its CA.
    pub trace_colors: Vec<u32>,
    /// Per pose of the arena: its run of `atoms`, `sticks` and `trace` (empty
    /// for poses out of scope).
    pub pose_atoms: Vec<Range<u32>>,
    pub pose_sticks: Vec<Range<u32>>,
    pub pose_trace: Vec<Range<u32>>,
    /// Surface layers: per vertex, `[offset x, y, z, layer-local atom,
    /// normal x, y, z, fade]` (floats as bits): the vertex is drawn at its
    /// atom's position plus the offset, so it follows the atom; `fade` (0–1)
    /// thins a transparent patch towards its edge ([`SURFACE_FADE`]).
    pub surface_vertices: Vec<[u32; 8]>,
    /// Three per triangle, into `surface_vertices`.
    pub surface_indices: Vec<u32>,
    /// Per pose of the arena: its run of `surface_indices`.
    pub pose_indices: Vec<Range<u32>>,
}

/// The flag bits of a cartoon trace record, read by `cartoon.wgsl`.
pub(crate) mod trace_flags {
    /// Bits 0–1: [`SecondaryStructure`](crate::secondary::SecondaryStructure).
    pub const STATE: u32 = 0b11;
    /// The first residue of an unbroken stretch.
    pub const FIRST: u32 = 1 << 2;
    /// The last residue of an unbroken stretch.
    pub const LAST: u32 = 1 << 3;
    /// Its C→O guide is reversed, so the ribbon does not twist.
    pub const FLIP: u32 = 1 << 4;
}

/// Longest CA–CA distance between consecutive residues of one stretch, Å
/// (3.8 trans, 2.9 cis).
const CA_LINK: f32 = 4.3;

impl LayerData {
    pub fn build(arena: &Arena, context: &Context, layer: &Layer) -> LayerData {
        let (topology, classes) = (&context.topology, &context.classes[..]);
        let poses: Vec<usize> = match layer.poses {
            PoseScope::Each => (0..arena.pose_count()).collect(),
            PoseScope::Only(id) => {
                let i = id.0 as usize;
                if i < arena.pose_count() {
                    vec![i]
                } else {
                    Vec::new()
                }
            }
        };
        let member = membership(arena, classes, &layer.atoms, &poses);
        let mut data = LayerData {
            pose_atoms: vec![0..0; arena.pose_count()],
            pose_sticks: vec![0..0; arena.pose_count()],
            pose_trace: vec![0..0; arena.pose_count()],
            pose_indices: vec![0..0; arena.pose_count()],
            ..Default::default()
        };
        let mut local: HashMap<u32, u32> = HashMap::new();
        let draws_sticks = layer.style.representation.draws_sticks();
        for &p in &poses {
            let pose = &arena.poses()[p];
            let start = data.atoms.len() as u32;
            let chain_base = pose.chains.start as u32;
            for atom in pose.atoms.clone() {
                if member(atom) {
                    local.insert(atom as u32, data.atoms.len() as u32);
                    data.atoms.push(atom as u32);
                    let srgb = atom_srgb(&layer.style, arena, context, atom, p, chain_base);
                    data.colors.push(pack(srgb));
                }
            }
            data.pose_atoms[p] = start..data.atoms.len() as u32;

            let stick_start = data.sticks.len() as u32;
            if draws_sticks {
                for bond in &topology.bonds[topology.pose_bonds[p].clone()] {
                    let (Some(&a), Some(&b)) = (local.get(&bond.a), local.get(&bond.b)) else {
                        continue;
                    };
                    push_sticks(&mut data.sticks, topology, arena.elements(), bond, a, b);
                }
            }
            data.pose_sticks[p] = stick_start..data.sticks.len() as u32;

            let trace_start = data.trace.len() as u32;
            if layer.style.representation.draws_cartoon() {
                for (record, ca) in trace(arena, context, p, |a| local.contains_key(&(a as u32))) {
                    data.trace.push(record);
                    let srgb = atom_srgb(&layer.style, arena, context, ca, p, chain_base);
                    data.trace_colors.push(pack(srgb));
                }
            }
            data.pose_trace[p] = trace_start..data.trace.len() as u32;

            let index_start = data.surface_indices.len() as u32;
            if layer.style.representation.draws_surface() {
                surface_patches(arena, context, p, &local, &mut data);
            }
            data.pose_indices[p] = index_start..data.surface_indices.len() as u32;
            local.clear();
        }
        orient_trace(&mut data.trace, arena.positions());
        data
    }

    /// Per pose: the sphere around this layer's atom centres in it.
    pub fn pose_bounds(&self, arena: &Arena) -> Vec<Option<BoundingSphere>> {
        let positions = arena.positions();
        let mut points = Vec::new();
        self.pose_atoms
            .iter()
            .map(|range| {
                points.clear();
                points.extend(
                    self.atoms[range.start as usize..range.end as usize]
                        .iter()
                        .map(|&a| positions[a as usize]),
                );
                BoundingSphere::from_points(&points, 0.0)
            })
            .collect()
    }
}

/// How far in from a surface patch's edge a transparent patch fades in,
/// along the surface, Å: a pocket's surface ends softly.
pub const SURFACE_FADE: f32 = 2.0;

/// Appends the surface of every molecule the layer's atoms of pose `pose`
/// are on (`local`: global → layer-local atom), keeping the triangles whose
/// three vertices belong to the layer's atoms, each vertex with its fade:
/// its distance along the kept triangles' edges from the nearest vertex
/// also on a dropped triangle, over [`SURFACE_FADE`] and smoothed.
fn surface_patches(
    arena: &Arena,
    context: &Context,
    pose: usize,
    local: &HashMap<u32, u32>,
    data: &mut LayerData,
) {
    let mut envelopes: Vec<u32> = local
        .keys()
        .filter_map(|&a| envelope(arena, &context.classes, a as usize))
        .collect();
    envelopes.sort_unstable();
    envelopes.dedup();
    let positions = arena.positions();
    for e in envelopes {
        let mesh = context.surface(arena, pose, e);
        let kept: Vec<bool> = mesh
            .triangles
            .iter()
            .map(|t| {
                t.iter()
                    .all(|&v| local.contains_key(&mesh.atoms[v as usize]))
            })
            .collect();
        let fade = patch_fade(&mesh, &kept);
        let mut remap = vec![u32::MAX; mesh.positions.len()];
        for (triangle, _) in mesh.triangles.iter().zip(&kept).filter(|(_, k)| **k) {
            for &v in triangle {
                let v = v as usize;
                if remap[v] == u32::MAX {
                    remap[v] = data.surface_vertices.len() as u32;
                    let atom = mesh.atoms[v];
                    let offset = mesh.positions[v] - Vec3::from(positions[atom as usize]);
                    let n = mesh.normals[v];
                    data.surface_vertices.push([
                        offset.x.to_bits(),
                        offset.y.to_bits(),
                        offset.z.to_bits(),
                        local[&atom],
                        n.x.to_bits(),
                        n.y.to_bits(),
                        n.z.to_bits(),
                        fade[v].to_bits(),
                    ]);
                }
                data.surface_indices.push(remap[v]);
            }
        }
    }
}

/// Per vertex of `mesh`: 1 deep inside the patch of `kept` triangles,
/// easing to 0 at its edge ([`surface_patches`]). A whole surface has no
/// edge: all 1.
fn patch_fade(mesh: &Mesh, kept: &[bool]) -> Vec<f32> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    let count = mesh.positions.len();
    let mut in_kept = vec![false; count];
    let mut in_dropped = vec![false; count];
    for (t, &k) in mesh.triangles.iter().zip(kept) {
        for &v in t {
            if k {
                in_kept[v as usize] = true;
            } else {
                in_dropped[v as usize] = true;
            }
        }
    }
    // Edges of kept triangles, as an adjacency list.
    let mut neighbours: Vec<Vec<u32>> = vec![Vec::new(); count];
    for (t, _) in mesh.triangles.iter().zip(kept).filter(|(_, k)| **k) {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            neighbours[a as usize].push(b);
            neighbours[b as usize].push(a);
        }
    }
    // Dijkstra from the edge, in hundredths of an ångström, out to the fade.
    let limit = (SURFACE_FADE * 100.0) as u32;
    let mut distance = vec![u32::MAX; count];
    let mut heap = BinaryHeap::new();
    for v in 0..count {
        if in_kept[v] && in_dropped[v] {
            distance[v] = 0;
            heap.push(Reverse((0u32, v as u32)));
        }
    }
    while let Some(Reverse((d, v))) = heap.pop() {
        if d > distance[v as usize] || d >= limit {
            continue;
        }
        for &w in &neighbours[v as usize] {
            let step = (mesh.positions[v as usize].distance(mesh.positions[w as usize]) * 100.0)
                .round() as u32;
            let next = d + step.max(1);
            if next < distance[w as usize] {
                distance[w as usize] = next;
                heap.push(Reverse((next, w)));
            }
        }
    }
    distance
        .iter()
        .map(|&d| {
            let t = (d as f32 / limit as f32).min(1.0);
            t * t * (3.0 - 2.0 * t)
        })
        .collect()
}

/// The cartoon records of pose `pose`: its polymer residues whose CA is
/// drawn, in order, cut into stretches where the chain changes, a residue
/// is skipped or consecutive CAs are too far apart. Returns each record
/// and its CA.
fn trace(
    arena: &Arena,
    context: &Context,
    pose: usize,
    drawn: impl Fn(usize) -> bool,
) -> Vec<([u32; 4], usize)> {
    use trace_flags::*;
    let names = arena.atom_names();
    let positions = arena.positions();
    let mut out: Vec<([u32; 4], usize)> = Vec::new();
    let mut previous: Option<(usize, u32, usize)> = None; // residue, chain, CA
    for r in arena.poses()[pose].residues.clone() {
        let residue = &arena.residues()[r];
        let find = |name: &str| residue.atoms.clone().find(|&a| names[a].as_str() == name);
        let Some(ca) = find("CA").filter(|&a| context.classes[a] == AtomClass::Polymer && drawn(a))
        else {
            previous = None;
            continue;
        };
        let linked = previous.is_some_and(|(pr, chain, pca)| {
            pr + 1 == r
                && chain == residue.chain
                && Vec3::from(positions[pca]).distance(Vec3::from(positions[ca])) < CA_LINK
        });
        if !linked && let Some(last) = out.last_mut() {
            last.0[3] |= LAST;
        }
        let o = find("O").map_or(NO_ATOM, |a| a as u32);
        let c = find("C").map_or(NO_ATOM, |a| a as u32);
        let mut flags = context.secondary[r] as u32 & STATE;
        if !linked {
            flags |= FIRST;
        }
        out.push(([ca as u32, o, c, flags], ca));
        previous = Some((r, residue.chain, ca));
    }
    if let Some(last) = out.last_mut() {
        last.0[3] |= LAST;
    }
    out
}

/// Sets each record's [`trace_flags::FLIP`] so that its C→O guide points
/// the same way as the previous residue's (as flipped): peptide planes
/// alternate along a strand, and an unflipped ribbon would twist half a
/// turn per residue. Call again after the coordinates change.
pub(crate) fn orient_trace(trace: &mut [[u32; 4]], positions: &[[f32; 3]]) {
    use trace_flags::*;
    let guide = |record: &[u32; 4]| {
        let [_, o, c, _] = *record;
        if o == NO_ATOM || c == NO_ATOM {
            return Vec3::ZERO;
        }
        Vec3::from(positions[o as usize]) - Vec3::from(positions[c as usize])
    };
    let mut previous = Vec3::ZERO;
    for record in trace.iter_mut() {
        record[3] &= !FLIP;
        if record[3] & FIRST != 0 {
            previous = Vec3::ZERO;
        }
        let mut g = guide(record);
        if g.dot(previous) < 0.0 {
            record[3] |= FLIP;
            g = -g;
        }
        if g != Vec3::ZERO {
            previous = g;
        }
    }
}

fn push_sticks(
    sticks: &mut Vec<[u32; 4]>,
    topology: &Topology,
    elements: &[Element],
    bond: &Bond,
    a: u32,
    b: u32,
) {
    use stick_kind::*;
    sticks.push([a, b, NO_ATOM, BOND]);
    if bond.order == BondOrder::Single {
        return;
    }
    let reference = topology
        .side_reference(bond.a, bond.b, elements)
        .unwrap_or(NO_ATOM);
    match bond.order {
        BondOrder::Single => {}
        BondOrder::Double => sticks.push([a, b, reference, SIDE]),
        BondOrder::Triple => {
            sticks.push([a, b, reference, SIDE]);
            sticks.push([a, b, reference, SIDE_AWAY]);
        }
        BondOrder::Aromatic => {
            for dash in 0..DASHES {
                sticks.push([a, b, reference, DASH | dash << 8 | DASHES << 16]);
            }
        }
    }
}

/// Whether a global atom index belongs to the set, for the poses in scope.
fn membership<'a>(
    arena: &'a Arena,
    classes: &'a [AtomClass],
    set: &AtomSet,
    poses: &[usize],
) -> Box<dyn Fn(usize) -> bool + 'a> {
    let class = |c: AtomClass| -> Box<dyn Fn(usize) -> bool + 'a> {
        Box::new(move |atom| classes[atom] == c)
    };
    match set {
        AtomSet::All => Box::new(|_| true),
        AtomSet::Polymer => class(AtomClass::Polymer),
        AtomSet::Ligand => class(AtomClass::Ligand),
        AtomSet::Water => class(AtomClass::Water),
        AtomSet::Ions => class(AtomClass::Ion),
        AtomSet::Atoms(list) => {
            let set: HashSet<u32> = list.iter().copied().collect();
            Box::new(move |atom| set.contains(&(atom as u32)))
        }
        AtomSet::Pocket { radius } => {
            let pocket = pocket_atoms(arena, classes, *radius, poses);
            Box::new(move |atom| pocket.contains(&(atom as u32)))
        }
        AtomSet::PocketLining { radius } => {
            let lining = lining_atoms(arena, classes, *radius, poses);
            Box::new(move |atom| lining.contains(&(atom as u32)))
        }
        AtomSet::PocketSideChains { radius } => {
            let pocket = pocket_atoms(arena, classes, *radius, poses);
            let names = arena.atom_names();
            Box::new(move |atom| {
                pocket.contains(&(atom as u32)) && !matches!(names[atom].as_str(), "N" | "C" | "O")
            })
        }
    }
}

/// Polymer atoms of the whole residues, in `poses`, with an atom within
/// `radius` of any ligand atom of any pose.
fn pocket_atoms(
    arena: &Arena,
    classes: &[AtomClass],
    radius: f32,
    poses: &[usize],
) -> HashSet<u32> {
    let near = near_ligand(arena, classes, radius);
    let positions = arena.positions();
    let mut pocket = HashSet::new();
    for &p in poses {
        let pose = &arena.poses()[p];
        for residue in &arena.residues()[pose.residues.clone()] {
            let atoms = residue.atoms.clone();
            if atoms.clone().all(|a| classes[a] != AtomClass::Polymer) {
                continue;
            }
            if atoms.clone().any(|a| near(positions[a])) {
                pocket.extend(
                    atoms
                        .filter(|&a| classes[a] == AtomClass::Polymer)
                        .map(|a| a as u32),
                );
            }
        }
    }
    pocket
}

/// Polymer atoms, in `poses`, within `radius` of any ligand atom of any
/// pose.
fn lining_atoms(
    arena: &Arena,
    classes: &[AtomClass],
    radius: f32,
    poses: &[usize],
) -> HashSet<u32> {
    let near = near_ligand(arena, classes, radius);
    let positions = arena.positions();
    poses
        .iter()
        .flat_map(|&p| arena.poses()[p].atoms.clone())
        .filter(|&a| classes[a] == AtomClass::Polymer && near(positions[a]))
        .map(|a| a as u32)
        .collect()
}

/// Whether a point is within `radius` of any ligand atom of the arena.
fn near_ligand<'a>(
    arena: &'a Arena,
    classes: &[AtomClass],
    radius: f32,
) -> impl Fn([f32; 3]) -> bool + 'a {
    let positions = arena.positions();
    let radius = radius.max(0.1);
    let cell = move |p: [f32; 3]| {
        [
            (p[0] / radius).floor() as i32,
            (p[1] / radius).floor() as i32,
            (p[2] / radius).floor() as i32,
        ]
    };
    let mut grid: HashMap<[i32; 3], Vec<u32>> = HashMap::new();
    for (i, _) in classes
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == AtomClass::Ligand)
    {
        grid.entry(cell(positions[i])).or_default().push(i as u32);
    }
    move |p: [f32; 3]| {
        let k = cell(p);
        let r2 = radius * radius;
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let Some(atoms) = grid.get(&[k[0] + dx, k[1] + dy, k[2] + dz]) else {
                        continue;
                    };
                    for &l in atoms {
                        let q = positions[l as usize];
                        let d2 =
                            (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2);
                        if d2 <= r2 {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

/// sRGB `0xRRGGBB` → RGBA8 with R in the low byte (`unpack4x8unorm` order).
fn pack(srgb: u32) -> u32 {
    let (r, g, b) = ((srgb >> 16) & 0xff, (srgb >> 8) & 0xff, srgb & 0xff);
    r | g << 8 | b << 16 | 0xff << 24
}

/// The colour of one atom in a style, sRGB `0xRRGGBB`.
fn atom_srgb(
    style: &Style,
    arena: &Arena,
    context: &Context,
    atom: usize,
    pose: usize,
    chain_base: u32,
) -> u32 {
    let element = arena.elements()[atom];
    if style.heteroatoms_by_element && element != Element::C {
        return element_srgb(element);
    }
    match style.color {
        ColorScheme::Element => element_srgb(element),
        ColorScheme::Uniform(c) => c & 0xff_ffff,
        ColorScheme::Chain => {
            let n = arena.chain_indices()[atom].saturating_sub(chain_base) as usize;
            CHAIN_PALETTE[n % CHAIN_PALETTE.len()]
        }
        ColorScheme::Pose => pose_srgb(pose),
        ColorScheme::BFactor { min, max } => {
            let span = (max - min).abs().max(1e-6);
            let t = ((arena.b_factors()[atom] - min.min(max)) / span).clamp(0.0, 1.0);
            ramp(&B_FACTOR_RAMP, t)
        }
        ColorScheme::Plddt => {
            let plddt = arena.b_factors()[atom];
            match plddt {
                p if p > 90.0 => PLDDT_PALETTE[0],
                p if p > 70.0 => PLDDT_PALETTE[1],
                p if p > 50.0 => PLDDT_PALETTE[2],
                _ => PLDDT_PALETTE[3],
            }
        }
        ColorScheme::SecondaryStructure => {
            let residue = arena.residue_indices()[atom] as usize;
            let state = context.secondary.get(residue).copied().unwrap_or_default();
            SECONDARY_PALETTE[match state {
                SecondaryStructure::Helix => 0,
                SecondaryStructure::Strand => 1,
                SecondaryStructure::Coil => 2,
            }]
        }
    }
}

/// A soft hue per pose, the golden angle apart so neighbours differ.
fn pose_srgb(pose: usize) -> u32 {
    let hue = (pose as f32 * 137.507_77).rem_euclid(360.0);
    hsl_srgb(hue, 0.55, 0.62)
}

fn hsl_srgb(hue: f32, saturation: f32, lightness: f32) -> u32 {
    let c = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let h = hue / 60.0;
    let x = c * (1.0 - (h.rem_euclid(2.0) - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = lightness - c / 2.0;
    let byte = |v: f32| ((v + m).clamp(0.0, 1.0) * 255.0).round() as u32;
    byte(r) << 16 | byte(g) << 8 | byte(b)
}

/// Linear interpolation over evenly spaced sRGB stops, in sRGB.
fn ramp(stops: &[u32], t: f32) -> u32 {
    let x = t * (stops.len() - 1) as f32;
    let i = (x.floor() as usize).min(stops.len() - 2);
    let f = x - i as f32;
    let (a, b) = (stops[i], stops[i + 1]);
    let mix = |shift: u32| {
        let (ca, cb) = (((a >> shift) & 0xff) as f32, ((b >> shift) & 0xff) as f32);
        ((ca + (cb - ca) * f).round() as u32) << shift
    };
    mix(16) | mix(8) | mix(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_mol::{AtomName, AtomRecord};
    use std::path::Path;

    fn build(arena: &Arena, layer: &Layer) -> LayerData {
        LayerData::build(arena, &Context::new(arena), layer)
    }

    fn fixture(relative: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(relative)
    }

    fn reference() -> Arena {
        let mut arena = Arena::new();
        mold_mol::io::read_file(
            &mut arena,
            fixture("egfr/reference.cif"),
            &Default::default(),
        )
        .expect("reference.cif reads");
        arena
    }

    fn count(classes: &[AtomClass], class: AtomClass) -> usize {
        classes.iter().filter(|c| **c == class).count()
    }

    #[test]
    fn the_complex_splits_into_polymer_and_ligand() {
        let arena = reference();
        let classes = classify(&arena);
        // Gefitinib (IRE): 31 heavy atoms. The S-hydroxycysteine CSX 797 is a
        // hetero group but keeps its backbone: polymer.
        assert_eq!(count(&classes, AtomClass::Ligand), 31);
        let csx = arena
            .residues()
            .iter()
            .find(|r| r.name == "CSX")
            .expect("CSX 797");
        assert!(csx.atoms.clone().all(|a| classes[a] == AtomClass::Polymer));
        assert_eq!(count(&classes, AtomClass::Polymer), arena.atom_count() - 31);
    }

    #[test]
    fn single_metal_atoms_are_ions_and_hoh_is_water() {
        let mut arena = Arena::new();
        let mut b = arena.begin_pose("ions");
        b.add_chain("A");
        for (name, element) in [("ZN", Element(30)), ("HOH", Element::O)] {
            b.add_residue(name, 1, None, true);
            b.add_atom(atom(name, element, [0.0; 3]));
        }
        b.finish();
        assert_eq!(classify(&arena), vec![AtomClass::Ion, AtomClass::Water]);
    }

    fn atom(name: &str, element: Element, position: [f32; 3]) -> AtomRecord {
        AtomRecord {
            name: AtomName::new(&name[..name.len().min(4)]).unwrap(),
            element,
            position,
            b_factor: 0.0,
            occupancy: 1.0,
            formal_charge: 0,
        }
    }

    #[test]
    fn the_pocket_holds_the_hinge() {
        let arena = reference();
        let classes = classify(&arena);
        let layer = Layer::new(
            AtomSet::Pocket { radius: 4.5 },
            Style::element(Representation::Sticks),
        );
        let data = build(&arena, &layer);
        let residues: HashSet<(String, i32)> = data
            .atoms
            .iter()
            .map(|&a| {
                let r = &arena.residues()[arena.residue_indices()[a as usize] as usize];
                (r.name.clone(), r.seq_num)
            })
            .collect();
        // Gefitinib's hinge hydrogen bond is to Met793; Leu718 and Leu844
        // sandwich the quinazoline. Whole residues, no ligand atoms.
        for expected in [("MET", 793), ("LEU", 718), ("LEU", 844)] {
            assert!(
                residues.contains(&(expected.0.to_string(), expected.1)),
                "{expected:?} not in the pocket: {residues:?}"
            );
        }
        assert!(
            residues.len() > 8 && residues.len() < 40,
            "{}",
            residues.len()
        );
        assert!(
            data.atoms
                .iter()
                .all(|&a| classes[a as usize] == AtomClass::Polymer)
        );
    }

    #[test]
    fn pdb_bonds_are_guessed_and_sdf_bonds_kept_with_their_orders() {
        let mut arena = reference();
        mold_mol::sdf::read_sdf_file(&mut arena, fixture("egfr/reference_ligand.sdf"))
            .expect("reference_ligand.sdf reads");
        let topology = Topology::from_arena(&arena);
        assert_eq!(topology.guessed_poses, 1);
        let ligand = &topology.bonds[topology.pose_bonds[1].clone()];
        assert_eq!(ligand.len(), arena.pose_bonds(PoseId(1)).unwrap().len());
        assert!(ligand.iter().any(|b| b.order != BondOrder::Single));
        assert!(
            topology.bonds[topology.pose_bonds[0].clone()]
                .iter()
                .all(|b| b.order == BondOrder::Single && b.a < b.b)
        );
    }

    /// Benzene with alternating single and double bonds, as an SDF has it.
    fn benzene(order: BondOrder) -> Arena {
        let mut arena = Arena::new();
        let mut b = arena.begin_pose("benzene");
        b.add_chain("A");
        b.add_residue("BNZ", 1, None, true);
        for i in 0..6 {
            let angle = i as f32 * std::f32::consts::TAU / 6.0;
            b.add_atom(atom(
                &format!("C{i}"),
                Element::C,
                [1.4 * angle.cos(), 1.4 * angle.sin(), 0.0],
            ));
        }
        for i in 0..6u32 {
            let o = if order == BondOrder::Double && i % 2 == 1 {
                BondOrder::Single
            } else {
                order
            };
            b.add_bond(i, (i + 1) % 6, o);
        }
        b.finish();
        arena
    }

    #[test]
    fn bond_orders_add_sticks_on_the_ring_side() {
        for (order, extra_per_bond, bonds_with_extra) in
            [(BondOrder::Double, 1, 3), (BondOrder::Aromatic, DASHES, 6)]
        {
            let arena = benzene(order);
            let topology = Topology::from_arena(&arena);
            assert_eq!(topology.guessed_poses, 0);
            let layer = Layer::new(AtomSet::All, Style::element(Representation::Sticks));
            let data = build(&arena, &layer);
            assert_eq!(
                data.sticks.len() as u32,
                6 + extra_per_bond * bonds_with_extra,
                "{order:?}"
            );
            let positions = arena.positions();
            for &[a, b, reference, kind] in &data.sticks {
                if kind == stick_kind::BOND {
                    continue;
                }
                // The reference is a ring atom: the extra stick is inside.
                assert_ne!(reference, NO_ATOM);
                let (pa, pb, pr) = (
                    glam::Vec3::from(positions[data.atoms[a as usize] as usize]),
                    glam::Vec3::from(positions[data.atoms[b as usize] as usize]),
                    glam::Vec3::from(positions[reference as usize]),
                );
                let ba = pb - pa;
                let side = (pr - pa) - ba * (pr - pa).dot(ba) / ba.dot(ba);
                let inward = -(pa + pb) * 0.5;
                assert!(side.dot(inward) > 0.0, "{order:?}: outside the ring");
            }
        }
    }

    #[test]
    fn single_bonds_only_draw_one_stick_and_spheres_none() {
        let arena = benzene(BondOrder::Single);
        let sticks = build(
            &arena,
            &Layer::new(AtomSet::All, Style::element(Representation::BallAndStick)),
        );
        assert_eq!(sticks.sticks.len(), 6);
        let spheres = build(
            &arena,
            &Layer::new(AtomSet::All, Style::element(Representation::SpaceFilling)),
        );
        assert!(spheres.sticks.is_empty());
        assert_eq!(spheres.atoms.len(), 6);
    }

    #[test]
    fn a_pose_scoped_layer_draws_one_pose_and_bonds_stay_inside_the_layer() {
        let mut arena = reference();
        mold_mol::sdf::read_sdf_file(&mut arena, fixture("egfr/reference_ligand.sdf"))
            .expect("reference_ligand.sdf reads");
        let receptor = build(
            &arena,
            &Layer::new(AtomSet::Polymer, Style::element(Representation::Sticks)).only(PoseId(0)),
        );
        assert_eq!(receptor.atoms.len(), arena.atom_count() - 31 - 31);
        assert!(receptor.pose_atoms[1].is_empty() && receptor.pose_sticks[1].is_empty());
        // No stick reaches out of the layer (to the ligand).
        assert!(
            receptor
                .sticks
                .iter()
                .all(|s| (s[0] as usize) < receptor.atoms.len()
                    && (s[1] as usize) < receptor.atoms.len())
        );
        let ligands = build(
            &arena,
            &Layer::new(AtomSet::Ligand, Style::element(Representation::Sticks)),
        );
        assert_eq!(ligands.pose_atoms[0].len(), 31);
        assert_eq!(ligands.pose_atoms[1].len(), 31);
        assert_eq!(ligands.pose_atoms[1].start, 31);
    }

    #[test]
    fn colour_schemes() {
        let arena = reference();
        let build = |style| build(&arena, &Layer::new(AtomSet::All, style));
        let element_of = |i: usize| arena.elements()[i];
        let carbons = build(Style::carbons(
            Representation::Sticks,
            ColorScheme::Uniform(0x123456),
        ));
        for (i, &c) in carbons.colors.iter().enumerate() {
            let expected = if element_of(i) == Element::C {
                pack(0x123456)
            } else {
                pack(element_srgb(element_of(i)))
            };
            assert_eq!(c, expected);
        }
        let chain = build(Style::uniform(Representation::Sticks, ColorScheme::Chain));
        assert!(chain.colors.iter().all(|&c| c == pack(CHAIN_PALETTE[0])));
        assert_eq!(pack(0x123456), 0xff56_3412);
        assert_eq!(ramp(&B_FACTOR_RAMP, 0.0), B_FACTOR_RAMP[0]);
        assert_eq!(ramp(&B_FACTOR_RAMP, 0.5), B_FACTOR_RAMP[1]);
        assert_eq!(ramp(&B_FACTOR_RAMP, 1.0), B_FACTOR_RAMP[2]);
        assert_ne!(pose_srgb(0), pose_srgb(1));
        assert_eq!(hsl_srgb(0.0, 1.0, 0.5), 0xff0000);
        assert_eq!(hsl_srgb(240.0, 1.0, 0.5), 0x0000ff);
    }

    #[test]
    fn the_cartoon_trace_follows_each_chain_and_breaks_at_gaps() {
        use trace_flags::*;
        let arena = reference();
        let context = Context::new(&arena);
        let layer = Layer::new(
            AtomSet::Polymer,
            Style::uniform(Representation::Cartoon, ColorScheme::SecondaryStructure),
        );
        let data = LayerData::build(&arena, &context, &layer);
        let names = arena.atom_names();
        let with_ca = arena
            .residues()
            .iter()
            .filter(|r| {
                r.atoms
                    .clone()
                    .any(|a| names[a].as_str() == "CA" && context.classes[a] == AtomClass::Polymer)
            })
            .count();
        assert_eq!(data.trace.len(), with_ca);
        assert_eq!(data.trace_colors.len(), with_ca);
        assert_eq!(data.pose_trace[0], 0..with_ca as u32);
        assert!(data.sticks.is_empty(), "a cartoon draws no sticks");

        let positions = arena.positions();
        let ca = |record: &[u32; 4]| Vec3::from(positions[record[0] as usize]);
        let (mut stretches, mut ends) = (0, 0);
        for (i, record) in data.trace.iter().enumerate() {
            let flags = record[3];
            stretches += usize::from(flags & FIRST != 0);
            ends += usize::from(flags & LAST != 0);
            // Inside a stretch, consecutive CAs are bonded neighbours.
            if flags & FIRST == 0 {
                assert!(ca(record).distance(ca(&data.trace[i - 1])) < CA_LINK);
            } else if i > 0 {
                assert_ne!(
                    data.trace[i - 1][3] & LAST,
                    0,
                    "a stretch starts after one ends"
                );
            }
            // The state is the residue's secondary structure.
            let residue = arena.residue_indices()[record[0] as usize] as usize;
            assert_eq!(flags & STATE, context.secondary[residue] as u32);
        }
        assert_eq!(stretches, ends);
        // 4WKQ's kinase domain has a few unmodelled loops: several stretches.
        assert!((2..20).contains(&stretches), "{stretches} stretches");

        // After orientation, consecutive C→O guides agree in direction.
        let guide = |record: &[u32; 4]| {
            let g = Vec3::from(positions[record[1] as usize])
                - Vec3::from(positions[record[2] as usize]);
            if record[3] & FLIP != 0 { -g } else { g }
        };
        for pair in data.trace.windows(2) {
            if pair[1][3] & FIRST == 0 {
                assert!(guide(&pair[0]).dot(guide(&pair[1])) >= 0.0);
            }
        }
        // Strands do flip: their peptide planes alternate.
        assert!(data.trace.iter().any(|r| r[3] & FLIP != 0));
    }

    #[test]
    fn pocket_side_chains_keep_ca_and_drop_the_backbone() {
        let arena = reference();
        let side_chains = build(
            &arena,
            &Layer::new(
                AtomSet::PocketSideChains { radius: 4.5 },
                Style::element(Representation::Sticks),
            ),
        );
        let whole = build(
            &arena,
            &Layer::new(
                AtomSet::Pocket { radius: 4.5 },
                Style::element(Representation::Sticks),
            ),
        );
        let names = arena.atom_names();
        let name = |a: &u32| names[*a as usize].as_str();
        assert!(
            side_chains
                .atoms
                .iter()
                .all(|a| !matches!(name(a), "N" | "C" | "O"))
        );
        assert_eq!(
            side_chains.atoms.iter().filter(|a| name(a) == "CA").count(),
            whole.atoms.iter().filter(|a| name(a) == "CA").count()
        );
        assert!(side_chains.atoms.iter().all(|a| whole.atoms.contains(a)));
    }

    #[test]
    fn secondary_structure_colours() {
        let arena = reference();
        let context = Context::new(&arena);
        let data = LayerData::build(
            &arena,
            &context,
            &Layer::new(
                AtomSet::Polymer,
                Style::uniform(Representation::Cartoon, ColorScheme::SecondaryStructure),
            ),
        );
        for (record, &color) in data.trace.iter().zip(&data.trace_colors) {
            let expected = SECONDARY_PALETTE[match record[3] & trace_flags::STATE {
                1 => 0,
                2 => 1,
                _ => 2,
            }];
            assert_eq!(color, pack(expected));
        }
    }

    /// The pocket's lining: exactly the polymer atoms within the radius of
    /// a ligand atom, a subset of the pocket's whole residues.
    #[test]
    fn the_pocket_lining_is_the_polymer_atoms_near_a_ligand() {
        let arena = reference();
        let classes = classify(&arena);
        let radius = 4.0;
        let lining = build(
            &arena,
            &Layer::new(
                AtomSet::PocketLining { radius },
                Style::element(Representation::Sticks),
            ),
        );
        let positions = arena.positions();
        let ligand: Vec<Vec3> = (0..arena.atom_count())
            .filter(|&a| classes[a] == AtomClass::Ligand)
            .map(|a| Vec3::from(positions[a]))
            .collect();
        let expected: Vec<u32> = (0..arena.atom_count())
            .filter(|&a| {
                classes[a] == AtomClass::Polymer
                    && ligand
                        .iter()
                        .any(|l| l.distance(Vec3::from(positions[a])) <= radius)
            })
            .map(|a| a as u32)
            .collect();
        assert!(expected.len() > 30, "{}", expected.len());
        assert_eq!(lining.atoms, expected);
        let pocket = build(
            &arena,
            &Layer::new(
                AtomSet::Pocket { radius },
                Style::element(Representation::Sticks),
            ),
        );
        assert!(lining.atoms.iter().all(|a| pocket.atoms.contains(a)));
        assert!(lining.atoms.len() < pocket.atoms.len());
    }

    fn surface_layer(atoms: AtomSet) -> Layer {
        Layer::new(
            atoms,
            Style::element(Representation::Surface).with_opacity(0.5),
        )
    }

    /// A surface layer draws the part of its molecules' surface whose
    /// vertices belong to its atoms: the polymer's whole (closed, no edge to
    /// fade), or the patch lining the pocket (a subset, fading out at its
    /// edge). Vertices sit at their atom plus an offset of at most the atom's
    /// radius and a probe's.
    #[test]
    fn surface_layers_draw_the_patches_of_their_atoms() {
        let arena = reference();
        let context = Context::new(&arena);
        let whole = LayerData::build(&arena, &context, &surface_layer(AtomSet::Polymer));
        let lining = LayerData::build(
            &arena,
            &context,
            &surface_layer(AtomSet::PocketLining { radius: 6.0 }),
        );
        for data in [&whole, &lining] {
            assert!(!data.surface_indices.is_empty());
            assert_eq!(data.surface_indices.len() % 3, 0);
            assert_eq!(data.pose_indices[0], 0..data.surface_indices.len() as u32);
            assert!(
                data.surface_indices
                    .iter()
                    .all(|&i| (i as usize) < data.surface_vertices.len())
            );
            for v in &data.surface_vertices {
                assert!((v[3] as usize) < data.atoms.len());
                let offset = Vec3::new(
                    f32::from_bits(v[0]),
                    f32::from_bits(v[1]),
                    f32::from_bits(v[2]),
                );
                assert!(offset.length() < 2.0 + 1.4 + 0.1, "{offset}");
                let normal = Vec3::new(
                    f32::from_bits(v[4]),
                    f32::from_bits(v[5]),
                    f32::from_bits(v[6]),
                );
                assert!((normal.length() - 1.0).abs() < 1e-3);
            }
        }
        let fade = |data: &LayerData| -> Vec<f32> {
            data.surface_vertices
                .iter()
                .map(|v| f32::from_bits(v[7]))
                .collect()
        };
        assert!(fade(&whole).iter().all(|&f| f == 1.0));
        let lining_fade = fade(&lining);
        assert!(lining_fade.contains(&0.0));
        assert!(lining_fade.contains(&1.0));
        assert!(lining.surface_indices.len() * 4 < whole.surface_indices.len());
        // The lining's vertices are the whole surface's vertices on its atoms.
        let on_lining = whole
            .surface_vertices
            .iter()
            .filter(|v| lining.atoms.contains(&whole.atoms[v[3] as usize]))
            .count();
        assert!(lining.surface_vertices.len() <= on_lining);
        assert!(lining.surface_vertices.len() * 10 > on_lining * 8);
        // Ligands get their own surface; water none.
        let ligand = LayerData::build(&arena, &context, &surface_layer(AtomSet::Ligand));
        assert!(!ligand.surface_indices.is_empty());
    }

    /// A molecule's surface is computed once per scene, whatever layers use it.
    #[test]
    fn surfaces_are_computed_once_per_scene() {
        let arena = reference();
        let context = Context::new(&arena);
        let first = context.surface(&arena, 0, POLYMER_ENVELOPE);
        LayerData::build(&arena, &context, &surface_layer(AtomSet::Polymer));
        LayerData::build(
            &arena,
            &context,
            &surface_layer(AtomSet::PocketLining { radius: 6.0 }),
        );
        assert!(Arc::ptr_eq(
            &first,
            &context.surface(&arena, 0, POLYMER_ENVELOPE)
        ));
        // Not on layers of other representations.
        let other = Context::new(&arena);
        LayerData::build(
            &arena,
            &other,
            &Layer::new(AtomSet::Polymer, Style::element(Representation::Cartoon)),
        );
        assert!(other.surfaces.lock().unwrap().is_empty());
    }
}

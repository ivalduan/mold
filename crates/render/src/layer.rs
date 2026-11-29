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
//! Bonds come from `mold-mol` (SDF bond blocks, with their orders); a pose
//! that has none (PDB, mmCIF) gets distance-guessed single bonds
//! ([`crate::guess_bonds_in`]). Double, triple and aromatic bonds are drawn
//! as extra, thinner sticks beside the bond, on the side of a ring or a
//! substituent: one for a double bond, a dashed one for an aromatic bond,
//! one on each side for a triple bond.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use mold_mol::{Arena, Bond, BondOrder, Element, PoseId};

use crate::bonds::guess_bonds_in;
use crate::camera::BoundingSphere;
use crate::style::{
    B_FACTOR_RAMP, CHAIN_PALETTE, LIGAND_CARBON, PLDDT_PALETTE, Representation, element_srgb,
};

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
}

/// How a layer's atoms look.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub representation: Representation,
    pub color: ColorScheme,
    /// Colour only carbons by [`Style::color`]; every other element keeps its
    /// element colour (the usual "carbons by chain" figure).
    pub heteroatoms_by_element: bool,
}

impl Style {
    /// Every atom by element.
    pub const fn element(representation: Representation) -> Self {
        Self {
            representation,
            color: ColorScheme::Element,
            heteroatoms_by_element: false,
        }
    }

    /// Carbons in `color`, the other elements by element.
    pub const fn carbons(representation: Representation, color: ColorScheme) -> Self {
        Self {
            representation,
            color,
            heteroatoms_by_element: true,
        }
    }

    /// Every atom in `color`.
    pub const fn uniform(representation: Representation, color: ColorScheme) -> Self {
        Self {
            representation,
            color,
            heteroatoms_by_element: false,
        }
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

    /// A protein–ligand complex: polymer in sticks with carbons by chain,
    /// ligands in ball & stick with amber carbons, ions as spheres, water
    /// hidden. (Cartoon replaces the polymer sticks when it lands.)
    pub fn complex() -> Vec<Layer> {
        vec![
            Layer::new(
                AtomSet::Polymer,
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

    /// Many poses over one receptor: the polymer and ions of `receptor`
    /// drawn once, and the ligands of every shown pose. Works for a receptor
    /// pose plus ligand-only poses (docking) and for full complexes
    /// superimposed in one frame (co-folding); in the second case the other
    /// poses' receptors are not drawn at all.
    pub fn shared_receptor(receptor: PoseId) -> Vec<Layer> {
        vec![
            Layer::new(
                AtomSet::Polymer,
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
    /// Per pose of the arena: its run of `atoms` and of `sticks` (empty for
    /// poses out of scope).
    pub pose_atoms: Vec<Range<u32>>,
    pub pose_sticks: Vec<Range<u32>>,
}

impl LayerData {
    pub fn build(
        arena: &Arena,
        topology: &Topology,
        classes: &[AtomClass],
        layer: &Layer,
    ) -> LayerData {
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
                    let srgb = atom_srgb(&layer.style, arena, atom, p, chain_base);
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
            local.clear();
        }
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
    let positions = arena.positions();
    let radius = radius.max(0.1);
    let cell = |p: [f32; 3]| {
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
    let near = |p: [f32; 3]| {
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
    };
    let mut pocket = HashSet::new();
    if grid.is_empty() {
        return pocket;
    }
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

/// sRGB `0xRRGGBB` → RGBA8 with R in the low byte (`unpack4x8unorm` order).
fn pack(srgb: u32) -> u32 {
    let (r, g, b) = ((srgb >> 16) & 0xff, (srgb >> 8) & 0xff, srgb & 0xff);
    r | g << 8 | b << 16 | 0xff << 24
}

/// The colour of one atom in a style, sRGB `0xRRGGBB`.
fn atom_srgb(style: &Style, arena: &Arena, atom: usize, pose: usize, chain_base: u32) -> u32 {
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
        let data = LayerData::build(&arena, &Topology::from_arena(&arena), &classes, &layer);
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
            let data = LayerData::build(&arena, &topology, &classify(&arena), &layer);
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
        let topology = Topology::from_arena(&arena);
        let classes = classify(&arena);
        let sticks = LayerData::build(
            &arena,
            &topology,
            &classes,
            &Layer::new(AtomSet::All, Style::element(Representation::BallAndStick)),
        );
        assert_eq!(sticks.sticks.len(), 6);
        let spheres = LayerData::build(
            &arena,
            &topology,
            &classes,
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
        let topology = Topology::from_arena(&arena);
        let classes = classify(&arena);
        let receptor = LayerData::build(
            &arena,
            &topology,
            &classes,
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
        let ligands = LayerData::build(
            &arena,
            &topology,
            &classes,
            &Layer::new(AtomSet::Ligand, Style::element(Representation::Sticks)),
        );
        assert_eq!(ligands.pose_atoms[0].len(), 31);
        assert_eq!(ligands.pose_atoms[1].len(), 31);
        assert_eq!(ligands.pose_atoms[1].start, 31);
    }

    #[test]
    fn colour_schemes() {
        let arena = reference();
        let classes = classify(&arena);
        let topology = Topology::from_arena(&arena);
        let build = |style| {
            LayerData::build(
                &arena,
                &topology,
                &classes,
                &Layer::new(AtomSet::All, style),
            )
        };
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
}

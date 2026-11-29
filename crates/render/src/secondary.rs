//! Secondary structure from backbone geometry: a compact DSSP (Kabsch &
//! Sander 1983), three states.
//!
//! - Backbone H-bonds by the DSSP electrostatic energy
//!   `E = 0.084 · 332 · (1/r_ON + 1/r_CH − 1/r_OH − 1/r_CN)` kcal/mol, bonded
//!   below −0.5. The amide H is placed 1.0 Å from N, opposite the previous
//!   residue's C=O (none for a chain's first residue, after a break, or for
//!   proline).
//! - **Helix**: two consecutive 4-turns (α) or 3-turns (3₁₀); an n-turn at
//!   `i` is an H-bond from the C=O of `i` to the N–H of `i + n`.
//! - **Strand**: residues in a ladder of at least two consecutive bridges
//!   (parallel or antiparallel); isolated bridges stay coil.
//!
//! Priority is DSSP's: α-helix, then strand, then 3₁₀. π-helices, turns and
//! bends are coil. A residue is only assigned if it has `N`, `CA`, `C` and
//! `O`; consecutive residues are linked when `C(i)–N(i+1)` is under 2.5 Å.
//!
//! This lives in `mold-render` because only the cartoon needs it today; it
//! reads nothing but the arena and could move to `mold-geom` unchanged.

use std::collections::{HashMap, HashSet};

use glam::Vec3;
use mold_mol::Arena;

/// Three-state secondary structure of a residue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SecondaryStructure {
    #[default]
    Coil = 0,
    Helix = 1,
    Strand = 2,
}

/// The backbone of one residue, global atom indices and positions.
struct Backbone {
    residue: usize,
    n: Vec3,
    ca: Vec3,
    c: Vec3,
    o: Vec3,
    /// The amide hydrogen, where it can be placed.
    h: Option<Vec3>,
    /// Linked to the previous backbone in the list (same chain, peptide bond).
    linked: bool,
}

/// H-bond energy cut-off, kcal/mol.
const HBOND_ENERGY: f32 = -0.5;
/// CA–CA distance beyond which no backbone H-bond is looked for, Å.
const CA_CUTOFF: f32 = 9.0;
/// Longest C(i)–N(i+1) still counted as a peptide bond, Å.
const PEPTIDE_BOND: f32 = 2.5;

/// The secondary structure of every residue of `arena` (indexed like
/// [`Arena::residues`]); coil for residues without a full backbone. Each
/// pose is assigned on its own.
pub fn assign(arena: &Arena) -> Vec<SecondaryStructure> {
    let mut states = vec![SecondaryStructure::Coil; arena.residues().len()];
    for pose in arena.poses() {
        let backbone = backbone(arena, pose.residues.clone());
        for (b, state) in assign_backbone(&backbone) {
            states[backbone[b].residue] = state;
        }
    }
    states
}

fn backbone(arena: &Arena, residues: std::ops::Range<usize>) -> Vec<Backbone> {
    let names = arena.atom_names();
    let positions = arena.positions();
    let mut out: Vec<Backbone> = Vec::new();
    let mut previous_chain = None;
    for r in residues {
        let residue = &arena.residues()[r];
        let find = |name: &str| {
            residue
                .atoms
                .clone()
                .find(|&a| names[a].as_str() == name)
                .map(|a| Vec3::from(positions[a]))
        };
        let (Some(n), Some(ca), Some(c), Some(o)) = (find("N"), find("CA"), find("C"), find("O"))
        else {
            previous_chain = None;
            continue;
        };
        let linked = previous_chain == Some(residue.chain)
            && out.last().is_some_and(|p| p.c.distance(n) < PEPTIDE_BOND);
        let h = (linked && residue.name != "PRO").then(|| {
            let previous = out.last().expect("linked to a previous residue");
            n + (previous.c - previous.o).normalize_or_zero()
        });
        out.push(Backbone {
            residue: r,
            n,
            ca,
            c,
            o,
            h,
            linked,
        });
        previous_chain = Some(residue.chain);
    }
    out
}

/// DSSP's energy of the H-bond from the C=O of `acceptor` to the N–H of
/// `donor`, kcal/mol (0 where the donor has no H).
fn hbond_energy(acceptor: &Backbone, donor: &Backbone) -> f32 {
    let Some(h) = donor.h else { return 0.0 };
    let (o, c, n) = (acceptor.o, acceptor.c, donor.n);
    let inv = |a: Vec3, b: Vec3| 1.0 / a.distance(b).max(0.5);
    (0.084 * 332.0 * (inv(o, n) + inv(c, h) - inv(o, h) - inv(c, n))).max(-9.9)
}

/// States of the backbone entries that are not coil.
fn assign_backbone(bb: &[Backbone]) -> Vec<(usize, SecondaryStructure)> {
    let count = bb.len();
    if count < 3 {
        return Vec::new();
    }
    // Neighbours by CA, through a grid.
    let cell = |p: Vec3| (p / CA_CUTOFF).floor().as_ivec3().to_array();
    let mut grid: HashMap<[i32; 3], Vec<usize>> = HashMap::new();
    for (i, b) in bb.iter().enumerate() {
        grid.entry(cell(b.ca)).or_default().push(i);
    }
    // (acceptor C=O, donor N–H)
    let mut hbonds: HashSet<(usize, usize)> = HashSet::new();
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (i, b) in bb.iter().enumerate() {
        let k = cell(b.ca);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let Some(near) = grid.get(&[k[0] + dx, k[1] + dy, k[2] + dz]) else {
                        continue;
                    };
                    for &j in near {
                        if j == i || b.ca.distance(bb[j].ca) >= CA_CUTOFF {
                            continue;
                        }
                        if j > i + 2 {
                            pairs.push((i, j));
                        }
                        // C=O of i to N–H of j, not with the next residue.
                        if j != i + 1 && hbond_energy(b, &bb[j]) < HBOND_ENERGY {
                            hbonds.insert((i, j));
                        }
                    }
                }
            }
        }
    }
    let hb = |i: usize, j: usize| hbonds.contains(&(i, j));
    // `i..=j` is one unbroken stretch of chain.
    let mut run_start = vec![0usize; count];
    for i in 1..count {
        run_start[i] = if bb[i].linked { run_start[i - 1] } else { i };
    }
    let contiguous = |i: usize, j: usize| j < count && run_start[i] == run_start[j];
    let turn = |n: usize, i: usize| contiguous(i, i + n) && hb(i, i + n);

    let mut state = vec![SecondaryStructure::Coil; count];
    // α-helix: 4-turns at i - 1 and i → i..=i+3.
    for i in 1..count {
        if turn(4, i - 1) && turn(4, i) {
            state[i..=i + 3].fill(SecondaryStructure::Helix);
        }
    }
    // Bridges.
    let mut bridged = vec![false; count];
    for &(i, j) in &pairs {
        if i == 0 || j + 1 >= count || !contiguous(i - 1, i + 1) || !contiguous(j - 1, j + 1) {
            continue;
        }
        let parallel = (hb(i - 1, j) && hb(j, i + 1)) || (hb(j - 1, i) && hb(i, j + 1));
        let antiparallel = (hb(i, j) && hb(j, i)) || (hb(i - 1, j + 1) && hb(j - 1, i + 1));
        if parallel || antiparallel {
            bridged[i] = true;
            bridged[j] = true;
        }
    }
    // Ladders: a bridged residue with a bridged neighbour in its stretch, and
    // a single unbridged residue between two (a β-bulge).
    for i in 0..count {
        let before = i > 0 && contiguous(i - 1, i) && bridged[i - 1];
        let after = contiguous(i, i + 1) && bridged[i + 1];
        let in_ladder = (bridged[i] && (before || after)) || (before && after);
        if in_ladder && state[i] == SecondaryStructure::Coil {
            state[i] = SecondaryStructure::Strand;
        }
    }
    // 3₁₀-helix: 3-turns at i - 1 and i → i..=i+2, where still coil.
    for i in 1..count {
        if turn(3, i - 1)
            && turn(3, i)
            && state[i..=i + 2]
                .iter()
                .all(|s| *s == SecondaryStructure::Coil)
        {
            state[i..=i + 2].fill(SecondaryStructure::Helix);
        }
    }
    state
        .into_iter()
        .enumerate()
        .filter(|(_, s)| *s != SecondaryStructure::Coil)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn read(relative: &str) -> (Arena, String) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(relative);
        let mut arena = Arena::new();
        mold_mol::io::read_file(&mut arena, &path, &Default::default()).expect("fixture reads");
        (arena, std::fs::read_to_string(&path).expect("fixture text"))
    }

    /// The deposited HELIX / SHEET records of a PDB file, as (chain, residue
    /// number) → state.
    fn deposited(pdb: &str) -> HashMap<(String, i32), SecondaryStructure> {
        let mut out = HashMap::new();
        let field = |line: &str, range: std::ops::Range<usize>| line[range].trim().to_string();
        for line in pdb.lines() {
            let (state, chain, from, to) = if line.starts_with("HELIX ") {
                (
                    SecondaryStructure::Helix,
                    field(line, 19..20),
                    21..25,
                    33..37,
                )
            } else if line.starts_with("SHEET ") {
                (
                    SecondaryStructure::Strand,
                    field(line, 21..22),
                    22..26,
                    33..37,
                )
            } else {
                continue;
            };
            let from: i32 = field(line, from).parse().unwrap();
            let to: i32 = field(line, to).parse().unwrap();
            for number in from..=to {
                out.insert((chain.clone(), number), state);
            }
        }
        out
    }

    /// Per-residue agreement with the deposited assignment over residues
    /// with a full backbone; and how many residues each state has.
    fn agreement(relative: &str) -> (f32, [usize; 3]) {
        let (arena, text) = read(relative);
        let states = assign(&arena);
        let deposited = deposited(&text);
        let names = arena.atom_names();
        let (mut same, mut total, mut counts) = (0, 0, [0; 3]);
        for (r, residue) in arena.residues().iter().enumerate() {
            let has = |n: &str| residue.atoms.clone().any(|a| names[a].as_str() == n);
            if !["N", "CA", "C", "O"].iter().all(|n| has(n)) {
                continue;
            }
            let chain = &arena.chains()[residue.chain as usize].id;
            let expected = deposited
                .get(&(chain.clone(), residue.seq_num))
                .copied()
                .unwrap_or_default();
            total += 1;
            counts[states[r] as usize] += 1;
            if states[r] == expected {
                same += 1;
            }
        }
        (same as f32 / total as f32, counts)
    }

    #[test]
    fn egfr_matches_its_deposited_secondary_structure() {
        let (fraction, counts) = agreement("structures/1M17.pdb");
        eprintln!(
            "1M17: {:.1}% agree; coil/helix/strand {counts:?}",
            fraction * 100.0
        );
        assert!(fraction > 0.85, "{fraction}");
        assert!(counts[1] > 80 && counts[2] > 25, "{counts:?}");
    }

    #[test]
    fn crambin_matches_its_deposited_secondary_structure() {
        // Two helices and a two-residue antiparallel sheet.
        let (fraction, counts) = agreement("structures/1EJG.pdb");
        eprintln!(
            "1EJG: {:.1}% agree; coil/helix/strand {counts:?}",
            fraction * 100.0
        );
        assert!(fraction > 0.85, "{fraction}");
        assert!(counts[1] >= 18, "{counts:?}");
    }

    #[test]
    fn residues_without_a_backbone_and_ligands_are_coil() {
        let (arena, _) = read("egfr/reference.cif");
        let states = assign(&arena);
        let ire = arena
            .residues()
            .iter()
            .position(|r| r.name == "IRE")
            .unwrap();
        assert_eq!(states[ire], SecondaryStructure::Coil);
        assert!(states.contains(&SecondaryStructure::Helix));
        assert!(states.contains(&SecondaryStructure::Strand));
    }
}

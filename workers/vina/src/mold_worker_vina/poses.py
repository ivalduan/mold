"""Vina's output PDBQT back to one mmCIF per pose.

The co-fold node reads each pose file into the arena and takes the bonds from the
ligand it was folded from, so it **refuses a pose whose atoms are not the input
ligand's, in the input's order** (`crates/nodes/src/cofold.rs`, `append_predicted`).
That is the contract this module exists to keep.

PDBQT is a lossy intermediate twice over:

- meeko **merges nonpolar hydrogens** into their parent carbon, so the docked file
  holds fewer atoms than the molecule that was docked;
- the molecule that was docked is not the molecule that arrived. meeko refuses implicit
  hydrogens, so a ligand from an SD file written without them is hydrogenated first
  (`prepare.Ligand`), and a pose written from *that* molecule has more atoms than the
  ligand the node staged. `fixtures/egfr/reference_ligand.sdf` is 31 heavy atoms and no
  H; hydrogenated it is 55, and the node rejected the pose for exactly that reason the
  first time this ran end to end.

meeko reconstructs the whole molecule from the `REMARK SMILES` it wrote into the
PDBQT, hydrogens included — but in the SMILES' atom order, not the SD file's. One RDKit
substructure match of **the ligand as it arrived** into the reconstruction settles both
problems at once: it yields that ligand's atoms, in its order, and nothing else. The
match exists because the two are the same molecule; where it is ambiguous the ambiguity
is a symmetry of the molecule, and the atoms it swaps are interchangeable by definition.

## The score keys

| key | |
|---|---|
| `affinity_kcal` | Vina's own score, **kcal/mol, negative, lower binds tighter**. An uncalibrated empirical docking score: it ranks poses of one ligand well and compares ligands only roughly |
| `vina_rmsd_lb`, `vina_rmsd_ub` | the "dist from best mode" pair Vina prints, in Å. 0 for the best mode by construction |

**Nothing is written into `affinity_pred`.** That pose-table column is a pIC50 —
−log10(IC50 in molar), *higher* binds tighter (product owner, 2026-12-02) — and Vina's
scoring function is not calibrated to real affinity, so a kcal/mol number put there
would read as an affinity prediction it is not. Vina also produces no `plddt`, `iptm`
or `binder_prob`: those are co-folding confidences and a docking program has none.
`affinity_kcal` is a pose-table column of its own (`mold_mol::pose_columns`, PR #62),
so these numbers reach the table; a score key outside the contract would be ignored,
which is what `vina_rmsd_lb`/`vina_rmsd_ub` are — run-directory diagnostics.
"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

import gemmi
import numpy as np
from rdkit import Chem


class PoseError(RuntimeError):
    """Vina's output could not be turned into poses. Fails the job."""


@dataclass
class Pose:
    """One docked mode: coordinates in the input ligand's atom order, and its scores."""

    index: int
    positions: np.ndarray
    scores: dict[str, float]


def read_poses(out_pdbqt: Path, ligand: Chem.Mol) -> list[Pose]:
    """Every mode in `out_pdbqt`, in Vina's order (best affinity first)."""
    from meeko import PDBQTMolecule, RDKitMolCreate

    try:
        docked = PDBQTMolecule.from_file(str(out_pdbqt), skip_typing=True)
    except Exception as e:
        raise PoseError(f"cannot read vina's output {out_pdbqt.name}: {e}") from None
    try:
        rebuilt = RDKitMolCreate.from_pdbqt_mol(docked, only_cluster_leads=False)
    except Exception as e:
        raise PoseError(f"meeko could not rebuild the docked molecule: {e}") from None
    rebuilt = [m for m in rebuilt if m is not None]
    if not rebuilt:
        raise PoseError("meeko rebuilt no molecule from vina's output")
    if len(rebuilt) > 1:
        raise PoseError(
            f"vina's output holds {len(rebuilt)} molecules; one ligand was docked"
        )
    mol = rebuilt[0]
    # `ligand` is the SD record **as it arrived**, with hydrogens or without; the
    # rebuilt molecule always has them explicit, because PDBQT and meeko do. Matching
    # the input *into* the rebuilt one therefore yields exactly the input's atoms, in
    # the input's order, which is the only atom set a pose file may hold.
    match = mol.GetSubstructMatch(ligand)
    if len(match) != ligand.GetNumAtoms():
        raise PoseError(
            f"the docked molecule ({mol.GetNumAtoms()} atoms) does not contain the input "
            f"ligand ({ligand.GetNumAtoms()} atoms) as a substructure: meeko changed the "
            "molecule, so the poses cannot be attributed to the ligand's atoms"
        )
    got = [mol.GetAtomWithIdx(i).GetSymbol() for i in match]
    want = [a.GetSymbol() for a in ligand.GetAtoms()]
    if got != want:
        raise PoseError(
            "the docked molecule's atoms do not line up with the input ligand's: "
            f"elements {''.join(want)} against {''.join(got)}"
        )
    order = list(match)
    data = docked._pose_data
    energies = list(data.get("free_energies") or [])
    poses: list[Pose] = []
    for i in range(mol.GetNumConformers()):
        positions = mol.GetConformer(i).GetPositions()[order]
        scores = {}
        if i < len(energies) and energies[i] is not None:
            # `affinity_kcal`, never `affinity_pred`: see the module docs.
            scores["affinity_kcal"] = float(energies[i])
        poses.append(Pose(index=i, positions=positions, scores=scores))
    if not poses:
        raise PoseError("vina's output holds no pose")
    _add_rmsd(poses)
    return poses


def _add_rmsd(poses: list[Pose]) -> None:
    """Vina's own `dist from best mode` columns, recomputed from the coordinates.

    Vina prints them in its table and they are cheap here: a lower bound (each atom to
    the nearest atom of the best mode) and an upper bound (atom to the same atom). The
    best mode's are 0 by construction.
    """
    best = poses[0].positions
    for pose in poses:
        p = pose.positions
        upper = float(np.sqrt(((p - best) ** 2).sum(axis=1).mean()))
        d = np.linalg.norm(p[:, None, :] - best[None, :, :], axis=2)
        lower = float(np.sqrt((d.min(axis=1) ** 2).mean()))
        pose.scores["vina_rmsd_lb"] = round(lower, 4)
        pose.scores["vina_rmsd_ub"] = round(upper, 4)


def write_cif(ligand: Chem.Mol, positions: np.ndarray, name: str, path: Path) -> None:
    """One pose as mmCIF: a single model, one `LIG` residue in chain `L`.

    The same shape `mock-cofold` writes, so the co-fold node reads both the same way.
    Atom order and elements are the input ligand's, which is what the node checks.
    """
    if len(positions) != ligand.GetNumAtoms():
        raise PoseError(
            f"{len(positions)} coordinates for {ligand.GetNumAtoms()} ligand atoms"
        )
    st = gemmi.Structure()
    st.name = name[:78] or "pose"
    st.spacegroup_hm = "P 1"
    model = gemmi.Model("1")
    chain = gemmi.Chain("L")
    residue = gemmi.Residue()
    residue.name = "LIG"
    residue.seqid = gemmi.SeqId(1, " ")
    residue.het_flag = "H"
    counts: dict[str, int] = {}
    for i, atom in enumerate(ligand.GetAtoms()):
        symbol = atom.GetSymbol()
        counts[symbol] = counts.get(symbol, 0) + 1
        a = gemmi.Atom()
        a.name = f"{symbol.upper()}{counts[symbol]}"[:4]
        a.element = gemmi.Element(symbol)
        a.pos = gemmi.Position(*(float(v) for v in positions[i]))
        a.occ = 1.0
        a.b_iso = 0.0
        a.charge = atom.GetFormalCharge()
        residue.add_atom(a)
    chain.add_residue(residue)
    model.add_chain(chain)
    st.add_model(model)
    st.setup_entities()
    # gemmi names a non-polymer entity after its residue (`LIG!`); the fixtures' own
    # mmCIF uses plain numbers, so match them.
    for i, entity in enumerate(st.entities, start=1):
        entity.name = str(i)
    # gemmi's own writer opens the file in text mode, which would emit CRLF on Windows;
    # serialise to a string and write it with LF, as `fixtures/scripts` does.
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="\n") as f:
        f.write(st.make_mmcif_document().as_string())

"""Receptor and ligand preparation: the protocol's formats in, PDBQT out.

The protocol hands a worker `receptor.cif` (mmCIF) and `ligands.sdf` (SD file).
Vina reads neither: it wants PDBQT, with AutoDock atom types and a torsion tree.
Mold has **no Prepare Receptor node in v0.1**, so this worker does the whole
preparation itself, with meeko — the reference implementation for both sides of
AutoDock input.

## The receptor

1. gemmi reads the mmCIF, drops waters and any hydrogens the file carries (meeko
   adds its own), and writes PDB, which is what meeko's offline reader takes.
2. meeko builds the rigid receptor: one residue template per residue, explicit
   polar hydrogens, Gasteiger charges, AutoDock types (`A` aromatic carbon, `NA`/`OA`
   acceptors, `HD` donor hydrogens, `SA` sulfur). Charges do not reach Vina's default
   `vina` scoring function, which is typed-atom only; they are there for `ad4`.
3. Alternate locations: **altloc A**, deliberately and always, so the rigid receptor
   is one self-consistent conformer and does not depend on occupancies.

**Nothing in this module touches the network.** meeko resolves a residue it has no
template for by downloading that component's definition from `files.rcsb.org`
(`meeko.chemtempgen.fetch_from_pdb`). A docking run that phones out is not something
this worker will do: a residue whose *name* meeko does not know is handed to meeko as
"delete this one" before it can try, after `templates/` has been consulted — our own
committed templates for the modified residues our fixtures carry (EGFR 4WKQ deposits
the S-oxidised Cys797 as `CSX`).

The two ways a residue can go missing are not the same thing, so they are not treated
the same:

- **no template for its name** — a modified residue, a cofactor, anything meeko's 813
  defaults and our `templates/` do not cover. Inside the docking box this **fails the
  job**, naming the residue: a whole component missing from the pocket is a different
  docking problem from the one the recipe asked for. Outside it, the residue is deleted
  and the loss is a `warn`.
- **a template that does not match** — a disordered side chain the crystal models with
  atoms missing. meeko drops these itself (`allow_bad_res`), and so does this worker,
  because an incomplete side chain is a property of the deposited structure and v0.1
  has no Prepare Receptor node to mend it. Every one is named in a `warn`, and the ones
  inside the box are named again, separately, so the compromise is on the record.

## The ligand

RDKit reads the SD record, adds hydrogens if they are implicit (meeko needs them
explicit), and meeko writes the PDBQT with its torsion tree. Nonpolar hydrogens are
merged, as AutoDock expects; `poses.py` puts them back.
"""

from __future__ import annotations

import warnings
from dataclasses import dataclass
from pathlib import Path

import gemmi
import numpy as np
from rdkit import Chem

from .engine import WORKER_DIR

#: Committed residue templates for components meeko's defaults do not carry, so the
#: fixtures prepare offline. See `templates/README.md`.
TEMPLATE_DIR = WORKER_DIR / "templates"


class PrepareError(RuntimeError):
    """The receptor or a ligand could not be prepared. Fails the job."""


@dataclass
class ReceptorInput:
    """The receptor as read, before meeko sees it."""

    #: The whole model as a PDB string, which is meeko's offline reader's input.
    pdb: str
    #: Every heavy-atom coordinate, for "is the ligand in the pocket".
    heavy: np.ndarray
    #: `"A:797" → ("CSX", coordinates)`.
    residues: dict[str, tuple[str, np.ndarray]]


@dataclass
class Receptor:
    """A prepared rigid receptor."""

    pdbqt: Path
    #: Residues meeko dropped, as `"LYS A:713"`, because the crystal models them
    #: incompletely — a disordered side chain with atoms missing.
    dropped: list[str]
    #: The subset of `dropped` with an atom inside the docking box. Not fatal (an
    #: incomplete side chain is a property of the crystal, and v0.1 has no Prepare
    #: Receptor node to mend it), but it is a `warn` the run should carry.
    dropped_in_box: list[str]


def _residue_key(chain: str, seq: int, icode: str = "") -> str:
    return f"{chain}:{seq}{icode.strip()}"


def read_receptor(cif: Path) -> ReceptorInput:
    """The receptor's mmCIF as a PDB string, its heavy atoms and its residues.

    Waters and hydrogens go; everything else is kept, including the modified residues
    that are part of the polymer (4WKQ's `CSX` 797 is in the pocket).
    """
    try:
        st = gemmi.read_structure(str(cif))
    except Exception as e:
        raise PrepareError(f"cannot read the receptor {cif}: {e}") from None
    st.setup_entities()
    st.remove_waters()
    st.remove_hydrogens()
    if not st or not len(st[0]):
        raise PrepareError(f"the receptor {cif} holds no chain")
    heavy: list[list[float]] = []
    residues: dict[str, tuple[str, np.ndarray]] = {}
    for chain in st[0]:
        for res in chain:
            key = _residue_key(chain.name, res.seqid.num, res.seqid.icode)
            points = [[a.pos.x, a.pos.y, a.pos.z] for a in res]
            heavy.extend(points)
            residues[key] = (res.name.strip(), np.asarray(points))
    if not heavy:
        raise PrepareError(f"the receptor {cif} holds no atom")
    return ReceptorInput(
        pdb=st.make_pdb_string(), heavy=np.asarray(heavy), residues=residues
    )


def _templates():
    """meeko's default residue templates plus everything in `templates/*.json`."""
    from meeko import ResidueChemTemplates

    templates = ResidueChemTemplates.create_from_defaults()
    for extra in sorted(TEMPLATE_DIR.glob("*.json")):
        templates.add_json_file(str(extra))
    return templates


def prepare_receptor(rec: ReceptorInput, out: Path, box: Box) -> Receptor:
    """Write the rigid receptor PDBQT. Offline (see the module docs)."""
    from meeko import MoleculePreparation, PDBQTWriterLegacy, Polymer

    pdb, residues = rec.pdb, rec.residues
    templates = _templates()
    # `ambiguous` as well as `residue_templates`: `HIS` is only in the former, because
    # meeko resolves it to one of HIE/HID/HIP. Reading just the templates deleted every
    # histidine in the receptor.
    known = set(templates.residue_templates) | set(templates.ambiguous)
    # A residue meeko has no template *name* for would send it to files.rcsb.org, so it
    # is deleted before meeko can look. One inside the box is fatal: a whole component
    # missing from the pocket (a modified residue, a cofactor) is a different docking
    # problem from the one the recipe asked for.
    unknown = sorted(key for key, (name, _) in residues.items() if name not in known)
    fatal = [key for key in unknown if any(box.contains(p) for p in residues[key][1])]
    if fatal:
        names = ", ".join(f"{residues[k][0]} {k}" for k in fatal)
        raise PrepareError(
            f"meeko has no residue template for {names}, and those residues lie inside "
            "the docking box. This worker will not download a template (it would send "
            "the residue's name to files.rcsb.org mid-run), and docking against a hole "
            f"in the pocket wall is not the job the recipe asked for. Add a template "
            f"under {TEMPLATE_DIR} (see its README) or prepare the receptor upstream"
        )
    try:
        with warnings.catch_warnings():
            warnings.simplefilter("ignore")
            polymer = Polymer.from_pdb_string(
                pdb,
                chem_templates=templates,
                mk_prep=MoleculePreparation(),
                allow_bad_res=True,
                default_altloc="A",
                residues_to_delete=unknown or None,
            )
        written = PDBQTWriterLegacy.write_string_from_polymer(polymer)
    except Exception as e:
        raise PrepareError(f"meeko could not prepare the receptor: {e}") from None
    rigid = written[0] if isinstance(written, tuple) else written
    if not rigid or not any(
        line.startswith(("ATOM", "HETATM")) for line in rigid.splitlines()
    ):
        raise PrepareError("meeko produced an empty rigid receptor")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(rigid, encoding="utf-8")

    kept = {
        _residue_key(line[21], int(line[22:26]), line[26])
        for line in rigid.splitlines()
        if line.startswith(("ATOM", "HETATM"))
    }
    dropped = sorted(set(residues) - kept, key=_by_number)
    inside = [key for key in dropped if any(box.contains(p) for p in residues[key][1])]
    return Receptor(
        pdbqt=out,
        dropped=[f"{residues[k][0]} {k}" for k in dropped],
        dropped_in_box=[f"{residues[k][0]} {k}" for k in inside],
    )


def _by_number(key: str) -> tuple[str, int]:
    chain, _, seq = key.partition(":")
    digits = "".join(c for c in seq if c.isdigit())
    return chain, int(digits or 0)


@dataclass
class Ligand:
    """One prepared ligand, and the two molecules it takes to dock it.

    They are not the same molecule, and the difference is a contract:

    - `mol` is the SD record **exactly as it arrived**. It is what the poses are
      written from, because `CoFold::collect_event` compares a pose file's atoms
      against the ligand it staged and refuses the pose if they differ.
    - `docked` is `mol` with explicit hydrogens, because meeko refuses implicit ones.
      For a ligand from `smiles_to_ligands` (`hydrogens = true`) the two are the same
      size; for an SD file written without them — `fixtures/egfr/reference_ligand.sdf`
      has 31 heavy atoms and no H — `docked` is larger, and writing *that* molecule's
      atoms into a pose file fails the item.
    """

    pdbqt: Path
    mol: Chem.Mol
    docked: Chem.Mol
    name: str


def read_ligand(sdf: Path) -> Chem.Mol:
    """The one ligand record of `sdf`. The co-fold node sends exactly one."""
    try:
        records = list(Chem.SDMolSupplier(str(sdf), removeHs=False, sanitize=True))
    except Exception as e:
        raise PrepareError(f"cannot read {sdf}: {e}") from None
    if not records:
        raise PrepareError(f"{sdf} holds no ligand record")
    if len(records) > 1:
        raise PrepareError(
            f"{sdf} holds {len(records)} ligand records; co-fold sends one ligand per "
            "item (connect the node to `split_ligands`)"
        )
    mol = records[0]
    if mol is None:
        raise PrepareError(f"the ligand record in {sdf} does not parse")
    if mol.GetNumConformers() == 0 or not mol.GetConformer().Is3D():
        raise PrepareError(
            "the ligand has no 3D conformer: embed it first (`smiles_to_ligands`)"
        )
    return mol


def prepare_ligand(sdf: Path, out: Path) -> Ligand:
    """Write the ligand PDBQT for the single record in `sdf`."""
    from meeko import MoleculePreparation, PDBQTWriterLegacy

    mol = read_ligand(sdf)
    name = mol.GetProp("_Name") if mol.HasProp("_Name") else out.stem
    # meeko refuses implicit hydrogens; `addCoords` keeps the conformer 3D. This is a
    # second molecule, not a replacement: see `Ligand`.
    docked = Chem.AddHs(mol, addCoords=True)
    try:
        setups = MoleculePreparation().prepare(docked)
    except Exception as e:
        raise PrepareError(f"meeko could not prepare ligand `{name}`: {e}") from None
    if not setups:
        raise PrepareError(f"meeko produced no setup for ligand `{name}`")
    pdbqt, ok, err = PDBQTWriterLegacy.write_string(setups[0])
    if not ok:
        raise PrepareError(f"meeko could not write ligand `{name}` as PDBQT: {err}")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(pdbqt, encoding="utf-8")
    return Ligand(pdbqt=out, mol=mol, docked=docked, name=name)


# ---------------------------------------------------------------------------
# The search box
# ---------------------------------------------------------------------------

#: Vina's own default grid: 60 points at 0.375 Å.
DEFAULT_BOX = 22.5
#: Clearance left around a ligand that does not fit the default box.
BOX_PADDING = 8.0
#: A ligand heavy atom this close to a receptor heavy atom counts as contact. The same
#: number `mock-cofold`'s placement uses, so "is this ligand in the pocket" means the
#: same thing in both workers.
CONTACT = 4.5


@dataclass
class Box:
    """Vina's search box: a centre and a size, in the receptor's frame."""

    centre: tuple[float, float, float]
    size: tuple[float, float, float]

    def contains(self, p: np.ndarray) -> bool:
        return bool(
            all(abs(p[a] - self.centre[a]) <= self.size[a] / 2.0 for a in range(3))
        )


def box_for(centre, positions: np.ndarray) -> Box:
    """A cubic box at `centre`, big enough for a ligand of this extent.

    `DEFAULT_BOX` unless the ligand's longest span plus `BOX_PADDING` needs more: a
    docking box that cannot hold the ligand silently truncates the search.
    """
    span = float((positions.max(axis=0) - positions.min(axis=0)).max())
    edge = max(DEFAULT_BOX, span + BOX_PADDING)
    c = (float(centre[0]), float(centre[1]), float(centre[2]))
    return Box(centre=c, size=(edge, edge, edge))


def site_of(mol: Chem.Mol, pocket, receptor_heavy: np.ndarray) -> Box:
    """Where to dock, from the `pocket` param or from the ligand's own position.

    The same three cases as `mock-cofold` (its `anchor_for`), because "where is the
    site" is a question about the job, not about the engine:

    1. `pocket` given → that is the box centre;
    2. no `pocket`, but the ligand already touches the receptor → its own centroid
       (a crystal pose being redocked);
    3. no `pocket` and the ligand nowhere near the receptor → **fail**. A ligand
       embedded from SMILES sits at the origin, and a box around the whole protein is
       not a useful default.
    """
    heavy = np.asarray(
        [
            list(mol.GetConformer().GetAtomPosition(a.GetIdx()))
            for a in mol.GetAtoms()
            if a.GetAtomicNum() > 1
        ]
    )
    if heavy.size == 0:
        raise PrepareError("the ligand has no heavy atom")
    if pocket is not None:
        return box_for(pocket, heavy)
    if receptor_heavy.size and _nearest(heavy, receptor_heavy) > CONTACT:
        raise PrepareError(
            f"the ligand is nowhere near the receptor (no heavy atom within {CONTACT:.1f} "
            "Å), so there is no box to search: set the `pocket` param to the binding "
            "site, as [x, y, z] in the receptor's frame. A ligand embedded from SMILES "
            "sits at the origin, which is why this is an error and not a guess"
        )
    return box_for(heavy.mean(axis=0), heavy)


def _nearest(a: np.ndarray, b: np.ndarray) -> float:
    """Smallest distance between any point of `a` and any point of `b`, in chunks so
    a 2,700-atom receptor against a 60-atom ligand stays a small matrix."""
    best = float("inf")
    for start in range(0, len(b), 4096):
        chunk = b[start : start + 4096]
        d = np.linalg.norm(a[:, None, :] - chunk[None, :, :], axis=2)
        best = min(best, float(d.min()))
    return best

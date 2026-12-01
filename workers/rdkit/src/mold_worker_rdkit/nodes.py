"""The node kinds `manifest.toml` declares. One function each, taking a `Job`.

Every ligand that cannot be processed becomes a row of the `errors` table (id, smiles,
reason) and the rest go on: a set of 400 with six bad SMILES gives 394 ligands and six
reasons, never a failed node (crates/chem/CLAUDE.md, "never abort the set").
"""

from __future__ import annotations

import csv
import logging
from pathlib import Path

from rdkit import Chem, rdBase
from rdkit.Chem import AllChem
from rdkit.Chem.MolStandardize import rdMolStandardize

from .protocol import Job

OUT = Path("out")
PROGRESS_EVERY = 25


class _RdkitMessages(logging.Handler):
    """RDKit's own error messages for the molecule being parsed: the `reason` a
    person can act on ("Explicit valence for atom # 22 N, 5, is greater than
    permitted"), rather than "did not parse"."""

    def __init__(self):
        super().__init__(logging.WARNING)
        self.messages: list[str] = []

    def emit(self, record):
        text = record.getMessage().strip()
        for line in text.splitlines():
            line = line.strip()
            # RDKit prefixes each message with a timestamp and a channel.
            if "] " in line:
                line = line.split("] ", 1)[1]
            if line and not line.startswith("*") and line not in self.messages:
                self.messages.append(line)


def _capture_rdkit() -> _RdkitMessages:
    rdBase.LogToPythonLogger()
    handler = _RdkitMessages()
    logger = logging.getLogger("rdkit")
    logger.handlers = [handler]
    logger.propagate = False
    logger.setLevel(logging.WARNING)
    return handler


def _parse(smiles: str, messages: _RdkitMessages) -> tuple[Chem.Mol | None, str]:
    messages.messages.clear()
    if not smiles.strip():
        return None, "empty SMILES"
    mol = Chem.MolFromSmiles(smiles)
    if mol is None:
        reason = "; ".join(messages.messages) or "not valid SMILES"
        return None, reason
    return mol, ""


def _embed(mol: Chem.Mol, seed: int, optimize: bool, hydrogens: bool) -> tuple[Chem.Mol | None, str]:
    """A 3D conformer for `mol` (heavy atoms), deterministic for a seed."""
    mh = Chem.AddHs(mol)
    params = AllChem.ETKDGv3()
    params.randomSeed = int(seed)
    if AllChem.EmbedMolecule(mh, params) < 0:
        # A second try from random coordinates, still seeded.
        params.useRandomCoords = True
        if AllChem.EmbedMolecule(mh, params) < 0:
            return None, "3D embedding failed (ETKDGv3)"
    if optimize and AllChem.MMFFHasAllMoleculeParams(mh):
        AllChem.MMFFOptimizeMolecule(mh)
    return (mh if hydrogens else Chem.RemoveHs(mh)), ""


def _canonical(mol: Chem.Mol) -> str:
    return Chem.MolToSmiles(Chem.RemoveHs(mol))


def _write_errors(path: Path, rows: list[tuple[str, str, str]]) -> None:
    with path.open("w", newline="", encoding="utf-8") as f:
        w = csv.writer(f, lineterminator="\n")
        w.writerow(["id", "smiles", "reason"])
        w.writerows(rows)


def smiles_to_ligands(job: Job) -> None:
    p = job.params
    smiles_col = p.get("smiles_column", "smiles")
    id_col = p.get("id_column", "id")
    hydrogens = bool(p.get("hydrogens", True))
    optimize = bool(p.get("optimize", True))
    seed = int(p.get("seed", 42))

    with job.input("smiles").open(newline="", encoding="utf-8") as f:
        rows = list(csv.DictReader(f))
    if rows and smiles_col not in rows[0]:
        raise ValueError(f"the table has no `{smiles_col}` column (it has {', '.join(rows[0])})")

    OUT.mkdir(exist_ok=True)
    messages = _capture_rdkit()
    errors: list[tuple[str, str, str]] = []
    job.started(len(rows))
    writer = Chem.SDWriter(str(OUT / "ligands.sdf"))
    written = 0
    for i, row in enumerate(rows):
        smiles = (row.get(smiles_col) or "").strip()
        lid = (row.get(id_col) or "").strip() or f"ligand-{i + 1}"
        mol, reason = _parse(smiles, messages)
        if mol is not None:
            mol3d, reason = _embed(mol, seed, optimize, hydrogens)
        if mol is None or mol3d is None:
            errors.append((lid, smiles, reason))
        else:
            mol3d.SetProp("_Name", lid)
            for k, v in row.items():
                if k not in (smiles_col, id_col) and k and v is not None:
                    mol3d.SetProp(k, v)
            mol3d.SetProp("smiles", _canonical(mol))
            writer.write(mol3d)
            written += 1
        if (i + 1) % PROGRESS_EVERY == 0:
            job.progress(i + 1, len(rows))
    writer.close()
    _write_errors(OUT / "errors.csv", errors)
    job.log(f"{written} ligands, {len(errors)} rows reported in `errors`")
    job.output("ligands", OUT / "ligands.sdf")
    job.output("errors", OUT / "errors.csv")


def prepare_ligands(job: Job) -> None:
    p = job.params
    standardize = bool(p.get("standardize", True))
    tautomer = p.get("tautomer", "canonical")
    if tautomer not in ("canonical", "keep"):
        raise ValueError(f"`tautomer` is {tautomer!r}, not one of canonical, keep")
    hydrogens = bool(p.get("hydrogens", True))
    seed = int(p.get("seed", 42))

    messages = _capture_rdkit()
    supplier = Chem.SDMolSupplier(str(job.input("ligands")), removeHs=False)
    total = len(supplier)
    OUT.mkdir(exist_ok=True)
    job.started(total)
    cleanup = rdMolStandardize.Uncharger()
    enumerator = rdMolStandardize.TautomerEnumerator()
    errors: list[tuple[str, str, str]] = []
    writer = Chem.SDWriter(str(OUT / "ligands.sdf"))
    changed = 0
    for i in range(total):
        messages.messages.clear()
        mol = supplier[i]
        if mol is None:
            title = supplier.GetItemText(i).splitlines()[0].strip() or f"record-{i + 1}"
            errors.append((title, "", "; ".join(messages.messages) or "the record does not parse"))
            continue
        lid = mol.GetProp("_Name") if mol.HasProp("_Name") else f"record-{i + 1}"
        before = _canonical(mol)
        heavy = Chem.RemoveHs(mol)
        new = heavy
        try:
            if standardize:
                new = rdMolStandardize.Cleanup(new)
                new = rdMolStandardize.FragmentParent(new)
                new = cleanup.uncharge(new)
            if tautomer == "canonical":
                new = enumerator.Canonicalize(new)
        except Exception as e:  # RDKit raises on molecules it cannot standardize
            errors.append((lid, before, f"{type(e).__name__}: {e}"))
            continue
        after = Chem.MolToSmiles(new)
        if after != before:
            out, reason = _embed(new, seed, True, hydrogens)
            if out is None:
                errors.append((lid, after, reason))
                continue
            out.SetProp("prepared_from", before)
            changed += 1
        else:
            # Same molecule: keep its coordinates.
            out = Chem.AddHs(mol, addCoords=True) if hydrogens else heavy
        for k, v in mol.GetPropsAsDict(includePrivate=False).items():
            if not out.HasProp(k):
                out.SetProp(k, str(v))
        out.SetProp("_Name", lid)
        out.SetProp("smiles", after)
        writer.write(out)
        if (i + 1) % PROGRESS_EVERY == 0:
            job.progress(i + 1, total)
    writer.close()
    _write_errors(OUT / "errors.csv", errors)
    job.log(f"{total - len(errors)} ligands prepared ({changed} changed), {len(errors)} in `errors`")
    job.output("ligands", OUT / "ligands.sdf")
    job.output("errors", OUT / "errors.csv")

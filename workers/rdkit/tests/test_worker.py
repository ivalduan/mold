"""The RDKit worker driven as Mold drives it: a JobSpec on stdin in a fresh run
directory, events read back from stdout, output files read from where the events
say. Acceptance tests from crates/chem/CLAUDE.md, now this worker's (ADR-0015).

    uv run --project workers/rdkit pytest
"""

from __future__ import annotations

import csv
import json
import subprocess
import sys
from pathlib import Path

import pytest
from rdkit import Chem

REPO = Path(__file__).resolve().parents[3]
SMI = REPO / "fixtures" / "egfr" / "ligands.smi"
BAD = REPO / "fixtures" / "egfr" / "ligands.bad.txt"
REFERENCE_SDF = REPO / "fixtures" / "egfr" / "reference_ligand.sdf"


def run(run_dir: Path, kind: str, inputs: dict[str, str], params: dict) -> list[dict]:
    """Run the worker once; return its events (asserting the protocol's shape)."""
    spec = {"protocol": 1, "job_id": f"{kind}[0]", "run_dir": ".", "kind": kind,
            "inputs": inputs, "params": params}
    proc = subprocess.run(
        [sys.executable, "-m", "mold_worker_rdkit"],
        input=json.dumps(spec), capture_output=True, text=True, cwd=run_dir, timeout=600,
    )
    events = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
    assert events, proc.stderr
    assert all(e["job_id"] == spec["job_id"] for e in events)
    assert events[-1]["event"] == "finished", events[-1]
    return events


def finished_ok(events: list[dict]) -> None:
    last = events[-1]
    assert last["status"] == "ok", last


def outputs(events: list[dict]) -> dict[str, str]:
    outs = [e for e in events if e["event"] == "output"]
    ports = [e["port"] for e in outs]
    assert len(ports) == len(set(ports)), f"an output reported twice: {ports}"
    return {e["port"]: e["path"] for e in outs}


def read_csv(path: Path) -> list[dict]:
    with path.open(newline="", encoding="utf-8") as f:
        return list(csv.DictReader(f))


def fixture_table(run_dir: Path, limit: int | None = None) -> Path:
    """ligands.smi (tab, no header) as the CSV a `load_table` node would hand over."""
    rows = [line.split("\t") for line in SMI.read_text(encoding="utf-8").splitlines() if line]
    if limit is not None:
        rows = rows[:limit]
    path = run_dir / "smiles.csv"
    with path.open("w", newline="", encoding="utf-8") as f:
        w = csv.writer(f, lineterminator="\n")
        w.writerow(["smiles", "id", "pic50", "source"])
        w.writerows(rows)
    return path


@pytest.fixture(scope="module")
def series(tmp_path_factory):
    """The whole 401-line fixture through `smiles_to_ligands`, once for the module
    (embedding 395 ligands takes a while)."""
    d = tmp_path_factory.mktemp("series")
    fixture_table(d)
    events = run(d, "smiles_to_ligands", {"smiles": "smiles.csv"},
                 {"smiles_column": "smiles", "id_column": "id", "hydrogens": True,
                  "optimize": False, "seed": 42})
    return d, events


def test_the_fixture_series_parses_and_the_known_bad_are_reported(series):
    d, events = series
    finished_ok(events)
    out = outputs(events)
    assert set(out) == {"ligands", "errors"}
    mols = [m for m in Chem.SDMolSupplier(str(d / out["ligands"]), removeHs=False)]
    assert all(m is not None for m in mols)
    assert len(mols) == 395
    errors = read_csv(d / out["errors"])
    want_bad = {line.split("\t")[0] for line in BAD.read_text(encoding="utf-8").splitlines()
                if line and not line.startswith("#")}
    assert {e["id"] for e in errors} == want_bad
    assert all(e["reason"] for e in errors), errors
    # The ids, in file order, the bad ones left out, and the other columns kept.
    ids = [m.GetProp("_Name") for m in mols]
    assert ids[:3] == ["EGFR-0001", "EGFR-0002", "EGFR-0003"]
    assert not any(i.endswith("-BAD") for i in ids)
    assert mols[0].GetProp("pic50") == "6.90"
    assert mols[0].GetProp("source") == "pubchem:CID1714"
    # 3D, with hydrogens.
    assert mols[0].GetConformer().Is3D()
    assert any(a.GetAtomicNum() == 1 for a in mols[0].GetAtoms())
    # Progress was reported along the way.
    assert any(e["event"] == "progress" for e in events)


def test_canonical_smiles_are_the_fixtures_own(series):
    """Determinism across runs and platforms: the fixture's SMILES are RDKit
    canonical SMILES (fixtures/egfr/README.md), so every ligand's `smiles` must be
    the very string the file holds, on any machine."""
    d, events = series
    given = {line.split("\t")[1]: line.split("\t")[0]
             for line in SMI.read_text(encoding="utf-8").splitlines() if line}
    for m in Chem.SDMolSupplier(str(d / outputs(events)["ligands"]), removeHs=False):
        assert m.GetProp("smiles") == given[m.GetProp("_Name")]


def test_the_same_seed_gives_the_same_coordinates(tmp_path):
    files = []
    for name in ("a", "b"):
        d = tmp_path / name
        d.mkdir()
        fixture_table(d, limit=5)
        events = run(d, "smiles_to_ligands", {"smiles": "smiles.csv"}, {"seed": 7})
        finished_ok(events)
        files.append((d / outputs(events)["ligands"]).read_bytes())
    assert files[0] == files[1]


def test_prepare_standardizes_neutralizes_and_keeps_what_did_not_change(tmp_path):
    table = tmp_path / "in.csv"
    table.write_text(
        "smiles,id\n"
        "CC(=O)[O-].[Na+],acetate\n"          # salt and charge: becomes acetic acid
        "Oc1ccccn1,hydroxypyridine\n"         # tautomer: becomes 2-pyridone
        "c1ccccc1,benzene\n",                 # nothing to do
        encoding="utf-8",
    )
    events = run(tmp_path, "smiles_to_ligands", {"smiles": "in.csv"}, {"optimize": False})
    finished_ok(events)
    (tmp_path / "ligands.sdf").write_bytes((tmp_path / outputs(events)["ligands"]).read_bytes())
    before = {m.GetProp("_Name"): m for m in Chem.SDMolSupplier(str(tmp_path / "ligands.sdf"), removeHs=False)}
    assert "." in before["acetate"].GetProp("smiles"), "the salt is still there"

    prep = tmp_path / "prep"
    prep.mkdir()
    (prep / "ligands.sdf").write_bytes((tmp_path / "ligands.sdf").read_bytes())
    events = run(prep, "prepare_ligands", {"ligands": "ligands.sdf"},
                 {"standardize": True, "tautomer": "canonical", "hydrogens": True, "seed": 42})
    finished_ok(events)
    out = outputs(events)
    after = {m.GetProp("_Name"): m for m in Chem.SDMolSupplier(str(prep / out["ligands"]), removeHs=False)}
    assert after["acetate"].GetProp("smiles") == "CC(=O)O"
    assert after["hydroxypyridine"].GetProp("smiles") == "O=c1cccc[nH]1"
    assert after["hydroxypyridine"].GetProp("prepared_from") == "Oc1ccccn1"
    # Unchanged: same molecule, same coordinates.
    assert after["benzene"].GetProp("smiles") == "c1ccccc1"
    assert not after["benzene"].HasProp("prepared_from")
    a = before["benzene"].GetConformer().GetPositions()
    b = after["benzene"].GetConformer().GetPositions()
    assert (abs(a - b) < 1e-3).all()
    assert read_csv(prep / out["errors"]) == []


def test_mold_written_sdf_is_read(tmp_path):
    """The committed reference ligand, written by Mold's own SDF writer upstream of
    this worker in a real graph, prepares without error and keeps its id."""
    (tmp_path / "ligands.sdf").write_bytes(REFERENCE_SDF.read_bytes())
    events = run(tmp_path, "prepare_ligands", {"ligands": "ligands.sdf"}, {})
    finished_ok(events)
    mols = list(Chem.SDMolSupplier(str(tmp_path / outputs(events)["ligands"]), removeHs=False))
    assert len(mols) == 1 and mols[0] is not None
    assert mols[0].GetProp("_Name") == Chem.SDMolSupplier(str(REFERENCE_SDF))[0].GetProp("_Name")


def test_an_unknown_kind_and_a_missing_column_fail_the_job(tmp_path):
    events = run(tmp_path, "fold_it", {}, {})
    assert events[-1]["status"] == "failed"
    assert "smiles_to_ligands" in events[-1]["error"]

    (tmp_path / "t.csv").write_text("smi,id\nC,methane\n", encoding="utf-8")
    events = run(tmp_path, "smiles_to_ligands", {"smiles": "t.csv"}, {"smiles_column": "smiles"})
    assert events[-1]["status"] == "failed"
    assert "no `smiles` column" in events[-1]["error"]

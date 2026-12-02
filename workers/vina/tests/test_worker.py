"""The Vina worker driven as Mold drives it: a JobSpec on stdin in a fresh run
directory, NDJSON events read off stdout, pose files read from where the events say.

    uv run --project workers/vina pytest

Everything here runs with no GPU and no network. The tests that are not about docking
use `fake_vina.py`; the ones that assert about Vina's own behaviour use the real
executable and skip when it is absent (`fetch-vina.py` puts it in `workers/vina/bin`).
"""

from __future__ import annotations

import json
from pathlib import Path

import numpy as np

import pytest
from conftest import (
    POCKET,
    check_protocol,
    failure,
    poses_of,
    run_worker,
    spec,
)
from rdkit import Chem

from mold_worker_vina import engine, poses, prepare


# ---------------------------------------------------------------------------
# The protocol
# ---------------------------------------------------------------------------


def test_a_jobspec_on_stdin_becomes_an_event_stream_on_stdout(run_dir, fake_vina):
    job = spec({"samples": 3, "seed": 42, "pocket": POCKET})
    events, stderr = run_worker(run_dir, job, fake_vina)
    check_protocol(events, job, run_dir)
    assert events[-1]["status"] == "ok", (events[-1], stderr)
    assert events[0]["total"] == 3
    assert [e["pose_index"] for e in poses_of(events)] == [0, 1, 2]
    assert any(e["event"] == "progress" for e in events)
    assert any(e["event"] == "log" for e in events)


def test_a_pose_event_names_a_cif_that_is_already_written(run_dir, fake_vina):
    job = spec({"samples": 4, "seed": 1, "pocket": POCKET})
    events, stderr = run_worker(run_dir, job, fake_vina)
    assert events[-1]["status"] == "ok", (events[-1], stderr)
    found = poses_of(events)
    assert len(found) == 4
    for event in found:
        path = run_dir / event["cif_path"]
        assert path.is_file(), f"{event['cif_path']} was announced but not written"
        assert path.read_text(encoding="utf-8").startswith("data_")
        assert set(event["scores"]) == {"affinity_kcal", "vina_rmsd_lb", "vina_rmsd_ub"}
        assert "affinity_pred" not in event["scores"], "a docking score is not a pIC50"


def test_poses_stream_and_are_never_batched_at_the_end(run_dir, fake_vina, monkeypatch):
    """The behaviour `docs/worker-protocol.md` calls most of the demo: when a `pose`
    event goes out, that pose's file exists and the *next* pose's does not yet."""
    from mold_worker_vina.dock import dock
    from mold_worker_vina.protocol import Job

    monkeypatch.chdir(run_dir)
    monkeypatch.setenv("MOLD_VINA", str(fake_vina))
    seen: list[tuple[str, list[str]]] = []

    class Recorder:
        """Snapshots which pose files exist at the moment each event is emitted."""

        def write(self, line: str) -> None:
            if line.strip():
                event = json.loads(line)
                written = sorted(p.name for p in Path("poses").glob("*.cif"))
                seen.append((event["event"], written))

        def flush(self) -> None:
            pass

    job = Job(spec({"samples": 3, "seed": 2, "pocket": POCKET}), out=Recorder())
    dock(job)
    at_pose = [files for event, files in seen if event == "pose"]
    assert at_pose == [["0.cif"], ["0.cif", "1.cif"], ["0.cif", "1.cif", "2.cif"]], seen


def test_an_input_the_worker_does_not_serve_is_refused(run_dir, fake_vina):
    """A `kind` means a manifest-declared node, and this worker declares none."""
    job = spec({"samples": 1}, job_id="prepare-1[0]")
    job["kind"] = "prepare_ligands"
    events, _ = run_worker(run_dir, job, fake_vina)
    assert "co-fold node" in failure(events)


def test_a_missing_vina_executable_names_the_download(run_dir, monkeypatch):
    monkeypatch.setenv("PATH", str(run_dir))
    events, _ = run_worker(run_dir, spec({"samples": 1, "pocket": POCKET}), vina=None)
    error = failure(events)
    assert "AutoDock Vina" in error and "MOLD_VINA" in error
    assert "github.com/ccsb-scripps/AutoDock-Vina" in error


# ---------------------------------------------------------------------------
# Preparation
# ---------------------------------------------------------------------------


def test_the_receptor_preps_with_csx_797_and_never_asks_the_network(run_dir, monkeypatch):
    """The regression test for product principle 4.

    meeko resolves a residue it has no template for by downloading that component
    from files.rcsb.org, and our own fixture has one: 4WKQ deposits Cys797 as the
    modified residue `CSX`, in the pocket. The worker must prepare the receptor with
    797 intact while every route off the box is nailed shut — so if the committed
    template or the delete-before-lookup guard is ever removed, this fails loudly
    rather than quietly starting to make HTTP requests mid-dock.
    """
    import socket
    import urllib.request

    import meeko.chemtempgen

    def no_network(*args, **kwargs):
        raise AssertionError("the worker tried to reach the network during prep")

    monkeypatch.setattr(meeko.chemtempgen, "fetch_from_pdb", no_network)
    monkeypatch.setattr(urllib.request, "urlopen", no_network)
    monkeypatch.setattr(socket, "socket", no_network)
    monkeypatch.setattr(socket, "create_connection", no_network)

    monkeypatch.chdir(run_dir)
    rec = prepare.read_receptor(Path("receptor.cif"))
    assert rec.residues["A:797"][0] == "CSX", "the fixture should carry the modified Cys"
    box = prepare.Box(centre=tuple(POCKET), size=(22.5, 22.5, 22.5))
    rigid = prepare.prepare_receptor(rec, Path("receptor.pdbqt"), box)

    text = rigid.pdbqt.read_text(encoding="utf-8")
    atoms = [line for line in text.splitlines() if line.startswith(("ATOM", "HETATM"))]
    assert len(atoms) > 2000, "the rigid receptor should be the whole kinase domain"
    assert any(line[17:20].strip() == "CSX" for line in atoms), (
        "CSX 797 lines the pocket; a rigid receptor without it has a hole in the wall"
    )
    # AutoDock types and polar hydrogens, which is what Vina reads.
    types = {line[77:79].strip() for line in atoms}
    assert {"A", "C", "N", "OA", "HD"} <= types, types


def test_prep_does_not_silently_delete_the_receptors_histidines(run_dir, monkeypatch):
    """A regression test, and **not** a pedantic name check — do not delete it.

    The "has meeko a template for this residue?" guard is what keeps preparation off
    the network, and its first version read only `templates.residue_templates`. `HIS`
    is not in there: meeko keeps it in the `ambiguous` map, because a histidine
    resolves to one of HIE/HID/HIP. So the guard handed **every histidine in the
    receptor** to meeko as "delete this one". The EGFR fixture has seven.

    Nothing downstream would have caught it. The poses would still have been
    chemically valid molecules sitting in the right pocket, and the pose gate checks
    geometry — bond lengths, clashes, ring planarity — not whether the receptor still
    has the residues that make it a kinase. The scores would just have been wrong, and
    plausibly wrong, which is worse.
    """
    monkeypatch.chdir(run_dir)
    rec = prepare.read_receptor(Path("receptor.cif"))
    wanted = {key for key, (name, _) in rec.residues.items() if name == "HIS"}
    assert len(wanted) == 7, f"the 4WKQ fixture has seven histidines, found {len(wanted)}"

    box = prepare.Box(centre=tuple(POCKET), size=(22.5, 22.5, 22.5))
    rigid = prepare.prepare_receptor(rec, Path("receptor.pdbqt"), box)
    kept = {
        f"{line[21]}:{int(line[22:26])}{line[26].strip()}"
        for line in rigid.pdbqt.read_text(encoding="utf-8").splitlines()
        if line.startswith(("ATOM", "HETATM")) and line[17:20].strip() == "HIS"
    }
    assert kept == wanted, f"histidines lost in preparation: {sorted(wanted - kept)}"


def test_a_residue_with_no_template_in_the_box_fails_instead_of_downloading_it(
    run_dir, monkeypatch, tmp_path
):
    """Without the committed CSX template, the job must fail and say so — the one
    thing it must not do is fetch the template."""
    empty = tmp_path / "no-templates"
    empty.mkdir()
    monkeypatch.setattr(prepare, "TEMPLATE_DIR", empty)
    monkeypatch.chdir(run_dir)
    rec = prepare.read_receptor(Path("receptor.cif"))
    box = prepare.Box(centre=tuple(POCKET), size=(22.5, 22.5, 22.5))
    with pytest.raises(prepare.PrepareError) as caught:
        prepare.prepare_receptor(rec, Path("receptor.pdbqt"), box)
    message = str(caught.value)
    assert "CSX A:797" in message
    assert "files.rcsb.org" in message, "the message should say why it did not just fetch it"


def test_the_ligand_pdbqt_has_a_torsion_tree(run_dir, monkeypatch):
    monkeypatch.chdir(run_dir)
    ligand = prepare.prepare_ligand(Path("ligands.sdf"), Path("ligand.pdbqt"))
    text = ligand.pdbqt.read_text(encoding="utf-8")
    assert "ROOT" in text and "BRANCH" in text, "gefitinib has rotatable bonds"
    assert ligand.name == "4WKQ_IRE"
    # Two molecules, not one, and the difference is the contract the first end-to-end
    # run broke: meeko needs explicit hydrogens, so `docked` has them; `mol` is the SD
    # record untouched, and it is what the poses are written from, because the co-fold
    # node refuses a pose whose atoms are not the ones it staged.
    assert any(a.GetAtomicNum() == 1 for a in ligand.docked.GetAtoms())
    assert not any(a.GetAtomicNum() == 1 for a in ligand.mol.GetAtoms())
    assert ligand.mol.GetNumAtoms() == 31 and ligand.docked.GetNumAtoms() == 55


def test_a_ligand_far_from_the_receptor_fails_cleanly_without_a_pocket(run_dir, fake_vina):
    """`mock-cofold`'s rule, and for the same reason: a ligand embedded from SMILES
    sits at the origin, and a box around the whole protein is not a useful guess."""
    mol = Chem.SDMolSupplier(str(run_dir / "ligands.sdf"), removeHs=False)[0]
    conformer = mol.GetConformer()
    for i in range(mol.GetNumAtoms()):
        p = conformer.GetAtomPosition(i)
        conformer.SetAtomPosition(i, (p.x - 200.0, p.y - 200.0, p.z - 200.0))
    writer = Chem.SDWriter(str(run_dir / "ligands.sdf"))
    writer.write(mol)
    writer.close()

    events, _ = run_worker(run_dir, spec({"samples": 2}), fake_vina)
    error = failure(events)
    assert "nowhere near the receptor" in error
    assert "`pocket`" in error
    assert not (run_dir / "poses").exists(), "a failed job writes no poses"


def test_the_ligands_own_position_is_the_site_when_it_is_already_bound(run_dir, monkeypatch):
    """The crystal ligand touches the receptor, so no `pocket` is needed: the box
    lands on it. Case 2 of the three."""
    monkeypatch.chdir(run_dir)
    rec = prepare.read_receptor(Path("receptor.cif"))
    mol = prepare.read_ligand(Path("ligands.sdf"))
    box = prepare.site_of(mol, None, rec.heavy)
    for axis, want in enumerate(POCKET):
        assert abs(box.centre[axis] - want) < 0.5, box.centre
    assert box.size == (prepare.DEFAULT_BOX,) * 3


def test_the_box_grows_for_a_ligand_the_default_cannot_hold(run_dir, monkeypatch):
    monkeypatch.chdir(run_dir)
    mol = prepare.read_ligand(Path("ligands.sdf"))
    conformer = mol.GetConformer()
    # Stretch the molecule along x until it is longer than the default box.
    for i in range(mol.GetNumAtoms()):
        p = conformer.GetAtomPosition(i)
        conformer.SetAtomPosition(i, (p.x * 6.0, p.y, p.z))
    box = prepare.site_of(mol, POCKET, np.zeros((0, 3)))
    assert box.size[0] > prepare.DEFAULT_BOX, box.size
    assert box.size[0] == box.size[1] == box.size[2], "the box stays cubic"


def test_several_ligands_in_one_sdf_fail_because_cofold_sends_one(run_dir, fake_vina):
    mol = Chem.SDMolSupplier(str(run_dir / "ligands.sdf"), removeHs=False)[0]
    writer = Chem.SDWriter(str(run_dir / "ligands.sdf"))
    writer.write(mol)
    writer.write(mol)
    writer.close()
    events, _ = run_worker(run_dir, spec({"samples": 1, "pocket": POCKET}), fake_vina)
    assert "one ligand per item" in failure(events)


def test_a_malformed_pocket_fails_before_anything_runs(run_dir, fake_vina):
    events, _ = run_worker(run_dir, spec({"samples": 1, "pocket": [1.0, 2.0]}), fake_vina)
    assert "[x, y, z]" in failure(events)


# ---------------------------------------------------------------------------
# The pose files
# ---------------------------------------------------------------------------


def test_a_pose_cif_keeps_the_input_ligands_atoms_in_the_input_order(run_dir, fake_vina):
    """What `CoFold::collect_event` refuses a pose for: the same atoms, same elements,
    same order. The node takes the bonds from the ligand, so an order that drifted
    would silently produce a molecule with the wrong connectivity.

    **The ligand here is the SD record untouched**, not a hydrogenated copy of it.
    Asserting against `AddHs(...)` is what let the first version of this worker pass
    its tests and then fail the real graph: it wrote 55-atom poses for a 31-atom
    ligand, and `mold run` said so.
    """
    job = spec({"samples": 2, "seed": 3, "pocket": POCKET})
    events, stderr = run_worker(run_dir, job, fake_vina)
    assert events[-1]["status"] == "ok", (events[-1], stderr)

    ligand = Chem.SDMolSupplier(str(run_dir / "ligands.sdf"), removeHs=False)[0]
    want = [a.GetSymbol().upper() for a in ligand.GetAtoms()]
    assert len(want) == 31, "the fixture is 31 heavy atoms with no explicit hydrogens"
    for event in poses_of(events):
        lines = [
            line
            for line in (run_dir / event["cif_path"]).read_text(encoding="utf-8").splitlines()
            if line.startswith(("ATOM", "HETATM"))
        ]
        assert len(lines) == len(want), f"{len(lines)} atoms, ligand has {len(want)}"
        got = [line.split()[2].upper() for line in lines]
        assert got == want, "the pose must keep the input atom order"
        assert all(line.split()[-1] == "1" for line in lines), "one model per pose file"


def test_a_pose_is_a_rigid_rearrangement_of_a_real_molecule(run_dir, fake_vina):
    """Every bond of the docked pose is a plausible bond length. Vina moves torsions,
    never stretches bonds, and the PDBQT round trip must not either."""
    job = spec({"samples": 2, "seed": 4, "pocket": POCKET})
    events, _ = run_worker(run_dir, job, fake_vina)
    ligand = Chem.SDMolSupplier(str(run_dir / "ligands.sdf"), removeHs=False)[0]
    for event in poses_of(events):
        text = (run_dir / event["cif_path"]).read_text(encoding="utf-8")
        xyz = np.asarray(
            [
                [float(v) for v in line.split()[10:13]]
                for line in text.splitlines()
                if line.startswith(("ATOM", "HETATM"))
            ]
        )
        for bond in ligand.GetBonds():
            i, j = bond.GetBeginAtomIdx(), bond.GetEndAtomIdx()
            d = float(np.linalg.norm(xyz[i] - xyz[j]))
            assert 0.8 < d < 2.1, f"bond {i}-{j} is {d:.2f} Å in {event['cif_path']}"


def test_writing_a_pose_refuses_a_coordinate_count_that_is_not_the_ligands(run_dir, monkeypatch):
    monkeypatch.chdir(run_dir)
    mol = prepare.read_ligand(Path("ligands.sdf"))
    with pytest.raises(poses.PoseError):
        poses.write_cif(mol, np.zeros((3, 3)), "short", Path("poses/x.cif"))


# ---------------------------------------------------------------------------
# The real executable
# ---------------------------------------------------------------------------


def test_vina_redocks_the_crystal_ligand_into_its_own_pocket(run_dir, real_vina):
    """The one test that is about docking: gefitinib put back into 4WKQ should come
    out near where the crystal has it, with a sane affinity."""
    job = spec({"samples": 3, "seed": 42, "pocket": POCKET})
    events, stderr = run_worker(run_dir, job, real_vina)
    check_protocol(events, job, run_dir)
    assert events[-1]["status"] == "ok", (events[-1], stderr)
    found = poses_of(events)
    assert found, stderr
    best = found[0]["scores"]["affinity_kcal"]
    assert -14.0 < best < -5.0, f"gefitinib in EGFR should score about -8; got {best}"
    assert found[0]["scores"]["vina_rmsd_lb"] == 0.0, "the best mode is its own reference"
    assert all(
        p["scores"]["affinity_kcal"] >= best for p in found
    ), "vina reports modes best first"

    xyz = np.asarray(
        [
            [float(v) for v in line.split()[10:13]]
            for line in (run_dir / found[0]["cif_path"]).read_text(encoding="utf-8").splitlines()
            if line.startswith(("ATOM", "HETATM"))
        ]
    )
    offset = float(np.linalg.norm(xyz.mean(axis=0) - np.asarray(POCKET)))
    assert offset < 3.0, f"the best pose's centroid is {offset:.2f} Å from the crystal site"


def test_the_same_seed_gives_the_same_scores(run_dir, real_vina, tmp_path):
    """Vina's `--seed`, checked rather than assumed. The worker also fixes `--cpu`,
    because a result that depended on the machine's core count would not be a result."""
    runs = []
    for name in ("a", "b"):
        directory = tmp_path / name
        directory.mkdir()
        for file in ("receptor.cif", "ligands.sdf"):
            (directory / file).write_bytes((run_dir / file).read_bytes())
        events, stderr = run_worker(
            directory, spec({"samples": 3, "seed": 7, "pocket": POCKET}), real_vina
        )
        assert events[-1]["status"] == "ok", (events[-1], stderr)
        runs.append([p["scores"] for p in poses_of(events)])
    assert runs[0] == runs[1], "same seed, same scores"

    events, _ = run_worker(run_dir, spec({"samples": 3, "seed": 999, "pocket": POCKET}), real_vina)
    other = [p["scores"] for p in poses_of(events)]
    assert other != runs[0], "a different seed should search differently"


def test_the_pinned_version_is_what_the_executable_reports(real_vina):
    assert engine.version(real_vina) == engine.PINNED_VERSION

"""Shared fixtures: the repository's EGFR files, and the two Vina executables.

    uv run --project workers/vina pytest
"""

from __future__ import annotations

import json
import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[3]
RECEPTOR = REPO / "fixtures" / "egfr" / "receptor.cif"
REFERENCE_LIGAND = REPO / "fixtures" / "egfr" / "reference_ligand.sdf"
HERE = Path(__file__).resolve().parent

#: The ATP site of 4WKQ: the centroid of the crystal ligand's heavy atoms, as
#: `workers/rdkit/examples/smiles_to_cofold.toml` uses it.
POCKET = [1.46, 194.21, 20.41]


def _launcher(directory: Path, script: Path) -> Path:
    """A one-line executable that runs `script` with this interpreter, so `$MOLD_VINA`
    can point at a Python file on Windows as well as on a POSIX box."""
    if platform.system() == "Windows":
        path = directory / "vina.cmd"
        path.write_text(f'@"{sys.executable}" "{script}" %*\n', encoding="utf-8")
    else:
        path = directory / "vina"
        path.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n', encoding="utf-8")
        path.chmod(0o755)
    return path


@pytest.fixture(scope="session")
def fake_vina(tmp_path_factory) -> Path:
    """`tests/fake_vina.py` behind a launcher: everything but the docking."""
    return _launcher(tmp_path_factory.mktemp("fake-vina"), HERE / "fake_vina.py")


@pytest.fixture(scope="session")
def real_vina() -> Path:
    """The official executable, or skip. `fetch-vina.py` puts it in `workers/vina/bin`."""
    from mold_worker_vina import engine

    try:
        return engine.find_vina()
    except engine.VinaMissing as e:
        pytest.skip(f"no AutoDock Vina executable: {e}")


@pytest.fixture
def run_dir(tmp_path) -> Path:
    """A run directory with the fixture receptor and the crystal ligand staged, the
    way the co-fold node's `prepare` stages them."""
    shutil.copyfile(RECEPTOR, tmp_path / "receptor.cif")
    shutil.copyfile(REFERENCE_LIGAND, tmp_path / "ligands.sdf")
    return tmp_path


def spec(params: dict, inputs: dict | None = None, job_id: str = "cofold-1[0]") -> dict:
    """A `JobSpec` of the shape `crates/nodes/src/cofold.rs` sends: no `kind`."""
    return {
        "inputs": inputs if inputs is not None else {"ligands": "ligands.sdf", "receptor": "receptor.cif"},
        "job_id": job_id,
        "params": params,
        "protocol": 1,
        "run_dir": ".",
    }


def run_worker(directory: Path, job: dict, vina: Path | None, timeout: float = 900.0):
    """Run the worker as Mold runs it. Returns (events, stderr).

    The spec goes in as **canonical JSON** — compact, every object's keys sorted — which
    is what `mold_jobs::protocol::canonical_json` sends.
    """
    env = dict(os.environ)
    if vina is not None:
        env["MOLD_VINA"] = str(vina)
    else:
        env.pop("MOLD_VINA", None)
    env["MOLD_VINA_CPU"] = env.get("MOLD_VINA_CPU", "4")
    proc = subprocess.run(
        [sys.executable, "-m", "mold_worker_vina"],
        input=json.dumps(job, sort_keys=True, separators=(",", ":")),
        capture_output=True,
        text=True,
        cwd=directory,
        env=env,
        timeout=timeout,
    )
    events = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
    return events, proc.stderr


def check_protocol(events: list[dict], job: dict, directory: Path) -> None:
    """Every rule `docs/worker-protocol.md` puts on an event stream."""
    assert events, "a worker that reads a JobSpec must send events"
    assert all(e["job_id"] == job["job_id"] for e in events), events
    assert events[0]["event"] == "started", events[0]
    assert events[-1]["event"] == "finished", events[-1]
    assert all(e["event"] != "finished" for e in events[:-1]), "an event after `finished`"
    for event in events:
        for key in ("cif_path", "path"):
            if key not in event:
                continue
            value = event[key]
            assert not Path(value).is_absolute(), f"{key} is absolute: {value}"
            assert ".." not in Path(value).parts, f"{key} leaves the run dir: {value}"
            resolved = (directory / value).resolve()
            assert resolved.is_relative_to(directory.resolve()), value


def poses_of(events: list[dict]) -> list[dict]:
    return [e for e in events if e["event"] == "pose"]


def failure(events: list[dict]) -> str:
    last = events[-1]
    assert last["event"] == "finished" and last["status"] == "failed", last
    return last["error"]

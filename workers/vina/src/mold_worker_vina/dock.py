"""The job the built-in co-fold node sends, served by AutoDock Vina.

**Why there is no `[[node]]` block in the manifest.** A manifest-declared node
(ADR-0015 §6) cannot produce poses: `PoseSet` is not a declared node's port type in
protocol 1, because poses stream through `pose` events
(`docs/worker-protocol.md`, "Files per port type"). So Vina is driven by the built-in
`cofold` node, and the spec it receives is fixed:

    inputs   ligands (one SD record), receptor (mmCIF), msa (optional, ignored here)
    params   samples, seed, and pocket = [x, y, z] only when it is set

Everything else Vina needs — the box size, exhaustiveness, the thread count — has a
default here, because the node has no parameter to carry it. The README lists them and
says which ones should become node parameters.
"""

from __future__ import annotations

import os
from pathlib import Path

from . import engine, poses, prepare
from .protocol import Job

#: Where the prepared PDBQT files and the docked output go, inside the run directory.
WORK = Path("vina")
#: Where the pose mmCIFs go, inside the run directory.
POSES = Path("poses")

#: Vina's own default search effort.
EXHAUSTIVENESS = 8
#: Fixed, not `os.cpu_count()`: see `engine.dock`. `$MOLD_VINA_CPU` overrides it.
CPU = 4


def _int(params: dict, key: str, default: int) -> int:
    value = params.get(key, default)
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"param `{key}` is {value!r}; it must be a number")
    return int(value)


def _cpu() -> int:
    """`$MOLD_VINA_CPU`, else `CPU`. A machine knob, never a parameter of the result."""
    raw = os.environ.get("MOLD_VINA_CPU", "").strip()
    if not raw:
        return CPU
    try:
        return max(1, int(raw))
    except ValueError:
        raise ValueError(f"$MOLD_VINA_CPU is {raw!r}; it must be a whole number") from None


def _pocket(params: dict):
    """`pocket` as three floats, or None when it is absent or empty."""
    value = params.get("pocket")
    if value is None or value == []:
        return None
    if not isinstance(value, (list, tuple)) or len(value) != 3:
        raise ValueError(
            f"param `pocket` is a binding site as [x, y, z]; this one is {value!r}"
        )
    return tuple(float(v) for v in value)


def dock(job: Job) -> None:
    """One ligand docked into one receptor, one `pose` event per mode."""
    samples = _int(job.params, "samples", 5)
    if samples < 1:
        raise ValueError(f"param `samples` is {samples}; at least one pose is needed")
    seed = _int(job.params, "seed", 0)
    pocket = _pocket(job.params)
    cpu = _cpu()

    # The first event goes out before any preparation: the node's timeout counts from
    # here, and preparing a 300-residue receptor is tens of seconds of it.
    job.started(samples)

    ligands = job.input("ligands")
    receptor = job.input("receptor")
    if ligands is None or receptor is None:
        raise ValueError("the job spec needs both a `ligands` and a `receptor` input")
    if job.input("msa") is not None:
        job.log("vina is a docking program and ignores the `msa` input", level="warn")

    exe = engine.find_vina()
    found = engine.version(exe)
    if found != engine.PINNED_VERSION:
        job.log(
            f"{exe} reports AutoDock Vina {found}; this worker's manifest pins "
            f"{engine.PINNED_VERSION}, so scores may not match a pinned run",
            level="warn",
        )

    ligand = prepare.prepare_ligand(ligands, WORK / "ligand.pdbqt")
    rec = prepare.read_receptor(receptor)
    box = prepare.site_of(ligand.mol, pocket, rec.heavy)
    job.log(
        f"docking `{ligand.name}` in a {box.size[0]:.1f} Å box at "
        f"({box.centre[0]:.2f}, {box.centre[1]:.2f}, {box.centre[2]:.2f}), seed {seed}, "
        f"exhaustiveness {EXHAUSTIVENESS}, {cpu} thread(s)"
    )
    rigid = prepare.prepare_receptor(rec, WORK / "receptor.pdbqt", box)
    if rigid.dropped:
        job.log(
            f"the rigid receptor leaves out {len(rigid.dropped)} residue(s) the crystal "
            "models incompletely (a side chain with atoms missing): "
            + ", ".join(rigid.dropped),
            level="warn",
        )
    if rigid.dropped_in_box:
        job.log(
            f"{len(rigid.dropped_in_box)} of them reach into the docking box, so the "
            "pocket wall is approximate there: " + ", ".join(rigid.dropped_in_box),
            level="warn",
        )

    out = WORK / "docked.pdbqt"
    engine.dock(
        exe,
        receptor=rigid.pdbqt,
        ligand=ligand.pdbqt,
        out=out,
        centre=box.centre,
        size=box.size,
        seed=seed,
        num_modes=samples,
        exhaustiveness=EXHAUSTIVENESS,
        cpu=cpu,
    )

    found_poses = poses.read_poses(out, ligand.mol)
    if len(found_poses) < samples:
        job.log(
            f"vina returned {len(found_poses)} mode(s) of the {samples} asked for: the "
            "search found no more distinct poses in this box",
            level="warn",
        )
    for pose in found_poses:
        cif = POSES / f"{pose.index}.cif"
        poses.write_cif(
            ligand.mol, pose.positions, f"{ligand.name} pose {pose.index}", cif
        )
        # Written, then announced: the node reads the file the event names, and it
        # reads it the moment the event arrives.
        job.pose(pose.index, cif, pose.scores)
        job.progress(pose.index + 1, samples)
    best = min((p.scores.get("affinity_kcal", 0.0) for p in found_poses), default=0.0)
    job.log(f"{len(found_poses)} pose(s), best {best:.2f} kcal/mol")

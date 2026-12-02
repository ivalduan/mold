"""Finding and running the AutoDock Vina executable.

**Vina is a subprocess, never a library.** The `vina` PyPI package is an sdist-only
SWIG binding that needs Boost headers at build time and publishes wheels for Linux
x86_64 only; on Windows `uv sync` falls back to the sdist and the build dies with
"Boost library location was not found!". The upstream project does, however, ship a
self-contained official executable for every platform, including
`vina_<version>_win.exe`. So the locked environment carries only Python packages
(meeko, RDKit, gemmi) and the docking itself is a child process.

Vina is Apache-2.0, so this is a convenience, not a licence requirement (unlike gnina,
which is GPL and must stay a subprocess per ADR-0008).

Where the executable is looked for, in order:

1. `$MOLD_VINA` — a full path to the executable;
2. `bin/vina.exe` (Windows) or `bin/vina` beside this worker's `manifest.toml`,
   which is where `fetch-vina.py` puts it and which `.gitignore` keeps out of the repo;
3. `vina` / `vina.exe` on `PATH`.
"""

from __future__ import annotations

import os
import platform
import re
import shutil
import subprocess
from pathlib import Path

#: The version this worker is pinned to (`model_version` in `manifest.toml`).
PINNED_VERSION = "1.2.7"

#: The directory holding `manifest.toml`: `src/mold_worker_vina/` → `workers/vina/`.
WORKER_DIR = Path(__file__).resolve().parents[2]

DOWNLOAD = (
    "https://github.com/ccsb-scripps/AutoDock-Vina/releases/download/"
    f"v{PINNED_VERSION}/vina_{PINNED_VERSION}_win.exe (Windows), "
    f"vina_{PINNED_VERSION}_linux_x86_64 / _mac_aarch64 elsewhere"
)


class VinaMissing(RuntimeError):
    """No Vina executable was found. The message names every place searched."""


def _bundled() -> Path:
    name = "vina.exe" if platform.system() == "Windows" else "vina"
    return WORKER_DIR / "bin" / name


def find_vina() -> Path:
    """The Vina executable, or `VinaMissing` naming where it was looked for."""
    tried: list[str] = []
    env = os.environ.get("MOLD_VINA")
    if env:
        p = Path(env)
        if p.is_file():
            return p
        tried.append(f"$MOLD_VINA = {env}")
    else:
        tried.append("$MOLD_VINA (not set)")
    bundled = _bundled()
    if bundled.is_file():
        return bundled
    tried.append(str(bundled))
    found = shutil.which("vina")
    if found:
        return Path(found)
    tried.append(f"`vina` on PATH")
    raise VinaMissing(
        "no AutoDock Vina executable found. Mold's `uv` environment carries only the "
        "Python side (meeko, RDKit, gemmi): Vina itself is the official upstream "
        f"executable, run as a child process. Download {DOWNLOAD} and either put it at "
        f"{_bundled()} (`uv run --project workers/vina python workers/vina/fetch-vina.py`) "
        "or point $MOLD_VINA at it. Searched: " + "; ".join(tried)
    )


def version(exe: Path) -> str:
    """What `vina --version` reports, e.g. `1.2.7`; `"unknown"` if it cannot be read."""
    try:
        out = subprocess.run(
            [str(exe), "--version"], capture_output=True, text=True, timeout=60
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return "unknown"
    m = re.search(r"v?(\d+\.\d+\.\d+)", out)
    return m.group(1) if m else "unknown"


def dock(
    exe: Path,
    receptor: Path,
    ligand: Path,
    out: Path,
    centre: tuple[float, float, float],
    size: tuple[float, float, float],
    seed: int,
    num_modes: int,
    exhaustiveness: int,
    cpu: int,
    timeout: float = 3600.0,
) -> str:
    """Run one docking. Returns Vina's stdout; raises `RuntimeError` if it fails.

    `--cpu` is passed explicitly and never left to the machine's core count. Vina
    1.2.7 turned out to be seed-deterministic **independently** of the thread count —
    `--cpu 1` and `--cpu 4` gave byte-identical output for the EGFR fixture at seed 42
    — but that is an observation about one build, not a promise, so the recipe's result
    must not depend on how many cores the machine has.
    """
    argv = [
        str(exe),
        "--receptor", str(receptor),
        "--ligand", str(ligand),
        "--out", str(out),
        "--center_x", f"{centre[0]:.3f}",
        "--center_y", f"{centre[1]:.3f}",
        "--center_z", f"{centre[2]:.3f}",
        "--size_x", f"{size[0]:.3f}",
        "--size_y", f"{size[1]:.3f}",
        "--size_z", f"{size[2]:.3f}",
        "--seed", str(int(seed)),
        "--num_modes", str(int(num_modes)),
        "--exhaustiveness", str(int(exhaustiveness)),
        "--cpu", str(int(cpu)),
    ]
    try:
        proc = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"vina did not finish within {timeout:.0f} s") from None
    except OSError as e:
        raise RuntimeError(f"cannot run {exe}: {e}") from None
    if proc.returncode != 0:
        tail = (proc.stderr or proc.stdout or "").strip().splitlines()[-6:]
        raise RuntimeError(
            f"vina exited {proc.returncode}: " + " / ".join(tail or ["no output"])
        )
    if not out.is_file():
        raise RuntimeError(f"vina exited 0 but wrote no {out.name}")
    return proc.stdout

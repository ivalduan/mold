#!/usr/bin/env python3
"""Download the official AutoDock Vina executable into `workers/vina/bin/`.

Mold's `uv` environment for this worker carries only Python packages; Vina itself is
the upstream project's own self-contained executable, run as a child process (see
`src/mold_worker_vina/engine.py` for why, and for the three places the worker looks).

    uv run --project workers/vina python workers/vina/fetch-vina.py

Nothing in the repository depends on this script having been run: the worker fails its
item with a message naming the download when the executable is missing. `bin/` is
git-ignored — the binary is never committed, and Mold does not redistribute it.

The SHA-256 of every asset of the pinned release is below, verified against
github.com/ccsb-scripps/AutoDock-Vina on 2026-12-02. A download whose hash does not
match is refused and deleted.
"""

from __future__ import annotations

import hashlib
import platform
import sys
import urllib.request
from pathlib import Path

VERSION = "1.2.7"
BASE = f"https://github.com/ccsb-scripps/AutoDock-Vina/releases/download/v{VERSION}"

#: (operating system, machine) → (asset name, SHA-256). `platform.machine()` is
#: `AMD64` on Windows and `x86_64` elsewhere for the same hardware.
ASSETS = {
    ("Windows", "amd64"): (f"vina_{VERSION}_win.exe", "e0c4b2715e0c1a74f6e92d0f3be0328ac97542eafbc111e6b1efad897a73cce5"),
    ("Windows", "x86_64"): (f"vina_{VERSION}_win.exe", "e0c4b2715e0c1a74f6e92d0f3be0328ac97542eafbc111e6b1efad897a73cce5"),
    ("Linux", "x86_64"): (f"vina_{VERSION}_linux_x86_64", "f31f774f723bba7bbe6e9d1c47577020eea9a8da16424284c043d22593570644"),
    ("Linux", "aarch64"): (f"vina_{VERSION}_linux_aarch64", "d30c18a7d5f6f8ea9146e1cbc0aa7ade0bbb105b54ece08b4e5a7fa53edb6c62"),
    ("Darwin", "x86_64"): (f"vina_{VERSION}_mac_x86_64", "9f44ccbb163223613283a75d0be53235d9e63f4da08292cb7196144f9838b7f9"),
    ("Darwin", "arm64"): (f"vina_{VERSION}_mac_aarch64", "823c2bbacf26d72183861322345f0a89736aca66c8e81054c66f93af5ad623f1"),
}


def main() -> int:
    system = platform.system()
    machine = platform.machine().lower()
    asset = ASSETS.get((system, machine))
    if asset is None:
        print(
            f"no pinned AutoDock Vina {VERSION} asset for {system}/{machine}. The "
            f"release is at {BASE}; download it by hand and point $MOLD_VINA at it.",
            file=sys.stderr,
        )
        return 1
    name, want = asset
    target = Path(__file__).resolve().parent / "bin"
    target.mkdir(parents=True, exist_ok=True)
    out = target / ("vina.exe" if system == "Windows" else "vina")
    url = f"{BASE}/{name}"
    print(f"downloading {url}")
    with urllib.request.urlopen(url) as response:  # noqa: S310 - a pinned https URL
        blob = response.read()
    got = hashlib.sha256(blob).hexdigest()
    if got != want:
        print(f"SHA-256 mismatch for {name}:\n  expected {want}\n  got      {got}", file=sys.stderr)
        return 1
    out.write_bytes(blob)
    out.chmod(0o755)
    print(f"AutoDock Vina {VERSION} -> {out} ({len(blob)} bytes, sha256 {got[:16]}…)")
    return 0


if __name__ == "__main__":
    sys.exit(main())

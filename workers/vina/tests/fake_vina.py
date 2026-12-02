"""A stand-in for the AutoDock Vina executable, for tests that are not about docking.

The real executable is a 1.2 MB download that takes half a minute per ligand, and the
protocol, the PDBQT round trip and the pose files are worth testing without it. This
script accepts Vina's command line, rigidly translates the prepared ligand once per
requested mode, and writes the same output file Vina writes — `MODEL`/`ENDMDL` blocks
carrying `REMARK VINA RESULT:` — so meeko reads it exactly as it reads the real thing.

It does **no** docking: the "affinities" are a seeded arithmetic sequence. Anything
that asserts about Vina's own behaviour (its scores, its seed determinism) uses the
real executable and skips when it is absent.

`conftest.py` wraps this in a one-line launcher so `$MOLD_VINA` can point at it.
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path


def main(argv: list[str]) -> int:
    if "--version" in argv:
        print("AutoDock Vina v1.2.7 (fake)")
        return 0
    p = argparse.ArgumentParser(add_help=False)
    p.add_argument("--receptor", required=True)
    p.add_argument("--ligand", required=True)
    p.add_argument("--out", required=True)
    for axis in "xyz":
        p.add_argument(f"--center_{axis}", type=float, required=True)
        p.add_argument(f"--size_{axis}", type=float, required=True)
    p.add_argument("--seed", type=int, default=0)
    p.add_argument("--num_modes", type=int, default=9)
    p.add_argument("--exhaustiveness", type=int, default=8)
    p.add_argument("--cpu", type=int, default=1)
    args, unknown = p.parse_known_args(argv)
    if unknown:
        print(f"fake vina: unexpected arguments {unknown}", file=sys.stderr)
        return 1
    if not Path(args.receptor).is_file():
        print(f"fake vina: no receptor {args.receptor}", file=sys.stderr)
        return 1

    lines = Path(args.ligand).read_text(encoding="utf-8").splitlines()
    out: list[str] = []
    for mode in range(args.num_modes):
        shift = 0.5 * (mode + 1)
        affinity = -9.0 + 0.5 * mode + 0.01 * (args.seed % 10)
        out.append(f"MODEL {mode + 1}")
        out.append(f"REMARK VINA RESULT:  {affinity:9.3f}  {shift:9.3f}  {shift * 2:9.3f}")
        for line in lines:
            if line.startswith(("ATOM", "HETATM")):
                x = float(line[30:38]) + shift
                out.append(f"{line[:30]}{x:8.3f}{line[38:]}")
            else:
                out.append(line)
        out.append("ENDMDL")
    Path(args.out).write_text("\n".join(out) + "\n", encoding="utf-8")
    print(f"fake vina: {args.num_modes} mode(s), seed {args.seed}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

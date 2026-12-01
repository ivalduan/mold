# Contributing to Mold

## Sign-off (DCO), not a CLA
Every commit carries a `Signed-off-by:` line (`git commit -s`), certifying the [Developer Certificate of Origin](https://developercertificate.org/). No CLA: lower friction for academic contributors.

## Running the demo without reading Rust
On Windows, with [Rust](https://rustup.rs) installed and a GPU with DirectX 12 or Vulkan, from a fresh clone:

```powershell
.\scripts\demo.ps1
```

It builds the app, the `mold` command line and the mock co-folding worker (release), downloads Microsoft's DirectX shader compiler (see below), installs the RDKit worker's environment (see below), and opens [`workers/rdkit/examples/smiles_to_cofold.toml`](workers/rdkit/examples/smiles_to_cofold.toml): the EGFR series as SMILES, turned into prepared 3D ligands by RDKit, one co-fold per ligand against the EGFR 4WKQ receptor, and gated. No CUDA and no GPU worker: the co-folding is the deterministic stand-in until the real workers land.

**The RDKit environment.** RDKit runs as a Python worker ([ADR-0015](adr/0015-python-workers.md)). The script downloads uv (Astral's pinned official release, SHA-256 checked) beside `mold.exe`, then runs `mold workers sync rdkit`: uv fetches a Python and the worker's locked packages (RDKit, numpy, pillow; about 95 MB in all) from pypi.org and github.com into `%LOCALAPPDATA%\Mold\envs`. No structure or sequence data is sent, and a second run downloads nothing. `-Mock` skips all of it and opens [`crates/app/demo/egfr_mock_300.toml`](crates/app/demo/egfr_mock_300.toml) instead: the reference ligand co-folded 300 times, with no Python and no download but the shader compiler.

In the app:
- **F5** runs the graph. The badges on the nodes follow the run, and the 3D view and pose table fill with the poses: 790 for the RDKit demo (395 ligands × 2 samples; the 6 deliberately bad SMILES end up in the `errors` output of "SMILES to 3D", which **→** shows as a table), 300 with `-Mock`.
- **Click a row** to show that pose alone in 3D. **Click a ligand** in 3D to select its row.
- The **→** in a node's header shows that node's output, the **Poses / Complex / Cartoon / Surface / Pocket** buttons change the representation, and **Fit** frames it.
- **Ctrl+S** saves the graph as a TOML recipe. `target\release\mold.exe run <recipe>` replays it headless and writes the same files the app shows (see [crates/cli/CLAUDE.md](crates/cli/CLAUDE.md)).

Options: `-SelfTest` drives the window through its checks and exits 0 or 1, `-Mock` opens the Python-free demo, `-NoLaunch` only builds, fetches and installs, and `-NoDxc` skips the shader compiler.

**The shader compiler** (`dxcompiler.dll`) makes the 3D view's DirectX 12 shaders 3–4× faster than Windows' built-in one. It is Microsoft's software under the Microsoft Software License Terms: the script fetches the pinned official release from Microsoft's GitHub, checks its SHA-256, and copies the licences beside it into `target\release\dxc-licenses`. Mold does not redistribute it. With `-NoDxc`, the app uses the Windows SDK's copy if one is installed, else the built-in compiler.

## Developer setup
- Rust stable (pinned by `rust-toolchain.toml`).
- **Windows is the v0.1 development platform.** Co-folding workers run under **WSL2** (ADR-0005).
- No RDKit build: RDKit runs as a Python worker, in an environment Mold installs with `uv` ([ADR-0015](adr/0015-python-workers.md)). Install it once with `mold workers sync rdkit` (needs `uv` beside `mold.exe`, where `scripts\demo.ps1` puts it, on `PATH`, or in `$MOLD_UV`); then `workers/rdkit/examples/smiles_to_cofold.toml` runs the fixture series from SMILES. The worker's own tests: `uv run --project workers/rdkit pytest`. The `rdkit` feature of `mold-chem` is parked.

## Before you push
```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/check-layering.sh
```

## Pull requests
- One workstream per branch (`ws/<name>`); see [docs/worktrees.md](docs/worktrees.md).
- Contract changes (see root `CLAUDE.md`) go in their own small PR.
- New third-party dependency → add a line to [THIRD_PARTY.md](THIRD_PARTY.md) with its licence and whether it is **linked** or a **subprocess**.
- A design fork → an ADR in [adr/](adr/).

# Mold

**Codename.** An open-source, local-first, node-based workbench for structural biology, built in Rust. v0.1 proves one idea end to end: batch co-folding triage of protein–ligand poses with linked 3D, table and plot views, where every visual graph is also a Git-diffable TOML recipe that replays headless.

> **Status: pre-v0.1, and the whole spine runs.** Open a recipe in the app, press F5, and a receptor plus a few hundred ligands go from SMILES through RDKit to posed, gated and profiled results in the 3D view and the pose table — then the same recipe replays headless through the CLI and produces byte-identical files. **Co-folding is still a deterministic mock worker**: Boltz-2 and Vina are not built. Windows only so far, and four of the eleven v0.1 nodes are missing. See [what's missing](#whats-missing-for-v01).

![The Mold app: node graph, 3D view and pose table](docs/images/app.jpg)

*The app on the 300-pose demo recipe. Left: the node graph, each node showing its typed ports, its parameters and whether it was cooked or came from cache. Right: the 3D view over the shared receptor and the pose table, linked by one selection. 299 of these 300 poses read `fail` in the gate, and correctly so: the mock worker makes a pose by jittering every atom of the input ligand by up to 0.3 Å independently, which stretches bonds past the gate's ±25 % tolerance. The placement checks — clashes, distance to the protein, volume overlap — all pass. Real poses await a real worker.*

## What works today

- **A node graph that cooks.** Typed ports, per-item caching keyed by content, undo/redo, and a run that resumes from cache across restarts and across processes. A graph of 11 nodes over 395 ligands is 1,587 work items; a cold run takes 43 s on a laptop, and a second run finishes in 0.3 s without starting a single worker.
- **Graph ⇄ text, both ways.** Every graph is a TOML recipe that diffs in Git, one change to one line, and replays headless with `mold run`. Re-saving is byte-identical; the app's run and the CLI's run produce the same artefacts byte for byte (asserted in a test).
- **Python workers without a Python in sight.** RDKit runs as a worker process in a locked `uv` environment that Mold installs on demand ([ADR-0015](adr/0015-python-workers.md)). **Its nodes are declared in the worker's manifest, not written in Rust** — `smiles_to_ligands` and `prepare_ligands` exist as nodes because `workers/rdkit/manifest.toml` says so. Nothing GPL or Python-linked goes into the binary, and `cargo test --workspace` passes with no GPU, no Python and no network.
- **A renderer built for hundreds of poses.** GPU impostors for spheres and sticks, cartoon ribbons generated in the vertex shader, solvent-excluded surfaces, order-independent transparency, baked ambient occlusion and soft shadows. 500 poses over a shared receptor draw in **1.2–1.6 ms**.
- **A sanity gate that agrees with PoseBusters.** All 18 rows and 8/8 verdicts of the reference set match, and contact profiling (H-bonds, salt bridges, π-stacking, cation–π) matches PLIP 3.0.1 exactly on the crystal complexes.
- **Local-first, and it says so.** Nothing leaves the machine unless a node asks: an MSA query against a public server refuses to run headless without `--allow-network`, announces the destination first, and the offline `.a3m` path sends nothing ([ADR-0014](adr/0014-msa-provider-and-consent.md)).

## Try it

**Windows, one command, from a fresh clone.** Needs [Rust](https://rustup.rs) and a GPU with DirectX 12 or Vulkan. No CUDA, no Python, no conda:

```powershell
.\scripts\demo.ps1              # build, fetch uv + the shader compiler, install RDKit, open the demo
.\scripts\demo.ps1 -Mock        # the Python-free demo instead: no uv, no download but the shader compiler
.\scripts\demo.ps1 -SelfTest    # the same, but drive the window through its checks and exit 0/1
```

It opens [`workers/rdkit/examples/smiles_to_cofold.toml`](workers/rdkit/examples/smiles_to_cofold.toml), the EGFR series from SMILES to gated poses. **Press F5 to run it**; click a table row to show that pose alone, or a ligand in 3D to select its row. Fresh clone to running demo measured at **4 min 25 s** (`-Mock`) and **5 min 12 s** (RDKit), mostly the release build. [CONTRIBUTING.md](CONTRIBUTING.md#running-the-demo-without-reading-rust) walks through the window.

**Headless, any platform.** No GPU, no Python, no network:

```sh
cargo run -p mold-cli -- run crates/cli/tests/fixtures/egfr_mock_cofold.toml
```

It cooks the recipe against the `mock-cofold` worker and writes a pose table (CSV), the poses (SDF) and the shared receptor (mmCIF) under the run directory it prints. Run it again and everything is a cache hit. `mold run --help` lists the flags and exit codes; the recipe format is in [crates/recipe/FORMAT.md](crates/recipe/FORMAT.md).

**Every node kind in one graph** — the recipe to run after changing a node, a worker manifest or the engine. Needs the RDKit environment (`mold workers sync rdkit`):

```sh
cargo run -p mold-cli -- run crates/app/demo/all_node_kinds.toml
```

## The node canvas

![The node canvas, showing the RDKit chain](docs/images/canvas.jpg)

Nodes carry a fixed id, a free-text label, typed ports and their parameters; a port only accepts a connection of its own type, and the canvas refuses the drag while you make it. The badge says whether the last run cooked that node or took it from cache. `prepare_ligands` and `smiles_to_ligands` above are the RDKit worker's declared nodes — no Rust was written for either.

## The 3D view

![EGFR with gefitinib, cartoon and transparent pocket surface](docs/images/pocket.jpg)

*EGFR 4WKQ and its reference ligand, rendered by `mold-render` at still-image quality: cartoon by chain, pocket side chains, a transparent solvent-excluded pocket surface and the ligand in ball & stick, with baked occlusion, a soft key shadow and silhouettes. Produced by `cargo run -p mold-render --release --example figure -- fixtures/egfr/reference.cif --rep pocket --look figure --focus-ligand`, the same renderer the app's viewport uses.*

## The eleven v0.1 nodes

| Node | In → out | Built on | State |
|---|---|---|---|
| Load Structure | path → `Structure`, `Sequence` | `mol` (pdbtbx) | **built** |
| Load Ligands | path → `LigandSet` | `mol` (SDF); SMILES via `load_table` | **built** |
| SMILES to Ligands | `Table` → `LigandSet` | RDKit worker, declared in its manifest | **built** |
| Prepare Ligands | `LigandSet` → `LigandSet` | RDKit worker, declared in its manifest | **built** |
| MSA Query | `Sequence` → `Msa` | `.a3m` import, or a public server with consent | **built** |
| Co-fold / Dock Runner | `Structure`, `LigandSet`, `Msa?` → `PoseSet` | `jobs` + a worker; the only GPU node | **built**, on the mock worker |
| Pose Gate | `PoseSet` → `PoseSet`, `Table` | `geom` | **built** |
| Interaction Profiler | `PoseSet` → `Table` | `geom` | **built** |
| Prepare Receptor | `Structure` → `Structure` | `mol` (protonation, altlocs, waters) | not built |
| Align to Reference | `PoseSet`, `Structure` → `PoseSet`, `Table` | `geom` | not built |
| Join Metrics | `Table`, `Table` → `Table` | polars | not built |
| Linked 3D + SAR | `PoseSet`, `Table` → terminal | the UI renders it | not built |

Plus the plumbing kinds the table never counted: `load_table`, `split_ligands` and `gather_ligands`. Writing a node is documented in [docs/authoring-a-node.md](docs/authoring-a-node.md) — around a twelfth node whose test asserts its own length.

## How it is put together

```
crates/
  mol  chem  geom  render            domain core: no GPUI, no async
  graph  nodes  jobs  recipe         orchestration: no GPUI, testable headless
  session  cli                       the run wiring the app and `mold run` share
  app  ui-graph  ui-viewport  ui-panels   UI: the only crates that see GPUI Kit
workers/
  mock-cofold/   Rust fixture-replay worker (no GPU, no Python)
  rdkit/         Python worker in a uv environment Mold installs; its nodes are declared, not written
  boltz2/  vina/ planned Python workers, separate processes, never linked
fixtures/        frozen public benchmark (EGFR 4WKQ receptor + a 395-ligand series)
adr/             architecture decision records
docs/            plans and specs
scripts/         the demo, the layering check, worktree helpers
```

Three rules hold the shape:

1. **No crate below the UI band may depend on GPUI.** Eleven crates build and test headless, and `scripts/check-layering.sh` fails the build otherwise.
2. **Rust owns the interactive loop; Python owns anything with a neural network or force field**, always in a separate process. Nothing that loads a GPU model is linked into a binary, and GPL tools are only ever subprocesses ([ADR-0008](adr/0008-process-boundary-licensing.md)). Every dependency is recorded in [THIRD_PARTY.md](THIRD_PARTY.md) as "linked" or "subprocess".
3. **Coordinates live only in the `mol` arena; metrics live only in the pose table**, and there is one `Selection` value owned by no panel.

## Measured

On an RTX 5060 Laptop, release builds, against the committed EGFR fixture:

| | Budget | Measured |
|---|---|---|
| Frame, 500 poses over a shared receptor | ≤ 16.6 ms | **1.2–1.6 ms** (cartoon, surface, or transparent pocket surface; Vulkan and DX12) |
| Click → re-aimed camera | < 100 ms | **12–57 ms** |
| Gate 500 poses | < 200 ms | **76–85 ms** (with contacts, 107–127 ms) |
| Load + show 300 ligands from cache | < 2 s | **22–27 ms** to load the arena (vs 2.9–3.3 s to re-parse mmCIF) |
| Fresh clone → running demo | < 10 min | **4 min 25 s** mock, **5 min 12 s** with RDKit |

## What's missing for v0.1

Honest list, kept in step with [docs/workstreams.md](docs/workstreams.md):

- **A real co-folding worker.** Every pose Mold has ever shown came from `mock-cofold`. `workers/boltz2` and `workers/vina` are a README and a manifest.
- **The affinity-vs-confidence plot**, and clicking a point to snap the viewport. Not started; it is one of the seven acceptance criteria.
- **Four nodes**: Prepare Receptor, Align to Reference, Join Metrics, Linked 3D + SAR.
- **Linux and macOS app builds.** The engine and the CLI are portable and CI builds them on Linux; the window is Windows-only so far.
- A graph **built and saved in the window** then replayed by `mold run` (the runtime half is tested; the round trip through the canvas is not).

## Read in this order

1. [docs/mission.md](docs/mission.md): why Mold exists, principles, what we're not.
2. [docs/architecture.md](docs/architecture.md): crate layers, data model, execution engine, node set.
3. [docs/v0.1-plan.md](docs/v0.1-plan.md): definition of done, milestones, budgets, open decisions.
4. [docs/workstreams.md](docs/workstreams.md): the independent work items, their state and what is next.
5. [docs/worktrees.md](docs/worktrees.md): how we develop them in parallel.
6. [adr/](adr/): decisions, numbered.

## Build

```sh
cargo test --workspace                       # no GPU, no Python, no RDKit required
cargo clippy --workspace --all-targets -- -D warnings
bash scripts/check-layering.sh
uv run --project workers/rdkit pytest        # the RDKit worker's own tests
```

## Licence

Apache-2.0. Contributions under DCO sign-off; see [CONTRIBUTING.md](CONTRIBUTING.md).

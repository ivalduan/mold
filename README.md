# Mold

**Codename.** An open-source, local-first, node-based workbench for structural biology, built in Rust. v0.1 proves one idea end to end: batch co-folding triage of protein–ligand poses with linked 3D, table and plot views, where every visual graph is also a Git-diffable TOML recipe that replays headless.

> Status: pre-v0.1, and the spine runs. A recipe replays headless today: load a receptor and ligands, co-fold them on a mock worker, gate the poses, write a table and poses — with no GPU, no Python and no network. The app shell and the real workers are not built yet.

## Read in this order
1. [docs/mission.md](docs/mission.md): why Mold exists, principles, what we're not.
2. [docs/architecture.md](docs/architecture.md): crate layers, data model, execution engine, node set.
3. [docs/v0.1-plan.md](docs/v0.1-plan.md): definition of done, milestones, budgets, open decisions.
4. [docs/workstreams.md](docs/workstreams.md): the independent work items and their order.
5. [docs/worktrees.md](docs/worktrees.md): how we develop them in parallel.
6. [adr/](adr/): decisions, numbered.

## Layout
```
crates/
  mol  chem  geom  render            domain core: no GPUI, no async
  graph  nodes  jobs  recipe  cli    orchestration: no GPUI, testable headless
  app  ui-graph  ui-viewport  ui-panels   UI: the only crates that see GPUI Kit
workers/
  mock-cofold/   Rust fixture-replay worker (no GPU, no Python)
  boltz2/  vina/ Python workers, separate processes, never linked
fixtures/        frozen public benchmark (receptor + ligand series)
adr/             architecture decision records
docs/            plans and specs
scripts/         layering check, worktree helpers
```

## Build
```sh
cargo test --workspace     # no GPU, no Python, no RDKit required
```

## Run something
Replay the fixture recipe headless. It needs no GPU, no Python and no network:
```sh
cargo run -p mold-cli -- run crates/cli/tests/fixtures/egfr_mock_cofold.toml
```
It cooks the recipe against the `mock-cofold` worker and writes a pose table (CSV),
the poses (SDF) and the shared receptor (mmCIF) under the run directory it prints.
Run it again and everything is a cache hit. `mold run --help` lists the flags and
exit codes; the whole surface is in [crates/cli/CLAUDE.md](crates/cli/CLAUDE.md),
and the recipe format is in [crates/recipe/FORMAT.md](crates/recipe/FORMAT.md).

## Licence
Apache-2.0. Contributions under DCO sign-off; see [CONTRIBUTING.md](CONTRIBUTING.md).

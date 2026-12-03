# mold-nodes — workstream WS-07

The eleven v0.1 nodes. Each row is a checkable claim; write its test first.

A step earns a node when it has its own cache key, failure mode or runtime. A step that can never re-run without its neighbour is a **parameter** on that neighbour, not a node.

| Node | In → out | Built on | State |
|---|---|---|---|
| Load Structure | path → `Structure`, `Sequence` | `mol` (pdbtbx) | **built** (`load_structure`) |
| Prepare Receptor | `Structure` → `Structure` | `mol` (protonation, altlocs, waters, chains) | not built |
| Load Ligands | path → `LigandSet` | `mol` (SDF); SMILES as `load_table` → `smiles_to_ligands` (the RDKit worker, ADR-0015) | **built**: `load_ligands` (SDF) and, for SMILES, `load_table` + the declared `smiles_to_ligands` |
| Prepare Ligands | `LigandSet` → `LigandSet` | RDKit worker (standardize, tautomers), a manifest-declared node (ADR-0015) | **built** (`prepare_ligands`, declared by `workers/rdkit`) |
| MSA Query | `Sequence` → `Msa` | `MsaProvider` (below): `.a3m` import, ColabFold server | **built** (`msa_query`) |
| Co-fold / Dock Runner | `Structure`, `LigandSet`, `Msa` → `PoseSet` | `jobs` + a worker. The only GPU node; checkpoint per pose | **built** (`cofold`), `Msa` port **optional** |
| Pose Gate | `PoseSet` → `PoseSet`, `Table` | `geom` | **built** (`pose_gate`) |
| Interaction Profiler | `PoseSet`, `Structure` → `Table` | `geom` | **built** (`interaction_profiler`), no `Structure` port |
| Align to Reference | `PoseSet`, `Structure` → `PoseSet`, `Table` | `geom` | not built |
| Join Metrics | `Table`, `Table` → `Table` | polars | not built |
| Linked 3D + SAR | `PoseSet`, `Table` → terminal | output sink; the UI renders it | not built |

`mold_nodes::registry()` returns a `mold_graph::Registry` with every kind above that is built; `registry_with_workers(workers)` is the same with the co-fold node able to read `Needs` off a worker manifest. `mold_nodes::codecs()` returns the `CodecRegistry` a `RunDirCache` needs. Kind strings are in `mold_nodes::kinds`.

**`NodeEnv` is the host's way in**, for the two nodes that reach outside the process: `NodeEnv::new().with_workers(w).allow_network(yes).with_msa_cache(dir).registry()`. Both defaults are the cautious ones — no manifests, and **no network access**, so `registry()` cannot send a sequence anywhere. `NodeEnv::msa_providers()` hands back the provider set, which a host needs to report destinations before cooking (`msa_destinations`).

## Port payloads (this crate owns the convention)

| `PortType` | Rust payload | Codec |
|---|---|---|
| `Structure` | `mold_mol::Arena` (one pose per model) | `mold-mol/arena` (graph's) |
| `Sequence` | `String`, one-letter chains joined by `/` | `mold-graph/string` |
| `LigandSet` | `mold_nodes::LigandSet` | `mold-nodes/ligand-set` |
| `PoseSet` | `mold_nodes::PoseSet` | `mold-nodes/pose-set` |
| `Table` | `polars::prelude::DataFrame` | `mold-nodes/pose-table` |
| `Scalar` | `i64` or `f64` | `mold-graph/i64`, `mold-graph/f64` |
| `Msa` | `mold_nodes::Msa` (A3M text + which provider answered) | `mold-nodes/msa` |

A `PoseSet` carries **the shared receptor, the ligand poses and the pose table together** (poses hold the ligand only, superimposed over one receptor: the 2026-11-27 decision, full complexes on demand). That is why the Pose Gate and the Interaction Profiler take no `Structure` input, against the table above: the receptor is already in the set, and a second input could disagree with it. `pose_id` indexes the set's own arena; a sink merging several sets renumbers.

## What counts as protein (product-owner decision, 2026-11-28)

A **node parameter**, `protein`, on the Pose Gate and the Interaction Profiler. It is a param, so it is part of the cache key: changing it re-gates, which is intended.

| `protein` | Protein is | 4WKQ clash pose |
|---|---|---|
| `polymer` (**default**) | every residue of a polymer chain, modified residues included | **65 clashes** |
| `posebusters` | ATOM records only; every HETATM residue is a cofactor | **57 clashes** |

The default is `polymer` because physically a modified residue *is* protein — 4WKQ deposits Cys797 as the S-oxidised `CSX` on HETATM records, and it is part of the chain. `posebusters` mirrors what Python PoseBusters sees, so numbers stay comparable with `crates/geom/tests/posebusters.rs` ("With CSX included the 4WKQ clash pose has 65 clashes and 0.367 overlap instead of 57 and 0.315"). Waters are never protein under either rule. A chain counts as a polymer when it has at least two non-water residues, one of them a standard amino acid or nucleotide.

Both numbers are asserted in `tests/protein_rule.rs` with `detect_covalent = false`, so `clash_count` is the raw count PoseBusters reports. With the gate's own covalent detection on (the default) that pose reports 62: the detector finds a plausible C–S pair in a pose shoved 4 Å into the protein and excludes its neighbourhood. `clash_count` is always the number the verdict used.

## MSA Query specifics ([ADR-0014](../../adr/0014-msa-provider-and-consent.md), docs/architecture.md#msa)

Built. The decisions, and where each one lives in the code:

| | |
|---|---|
| **Its own node**, never inside co-fold | `msa/node.rs`. One item per sequence, read by co-fold as a *broadcast* input, so one target × 500 ligands is one MSA |
| **`MsaProvider` trait** | `msa/mod.rs`: `id`, `endpoint(params)`, `fingerprint(params)`, `params()`, `cacheable(params)`, `fetch(request)`. A private endpoint, a self-hosted MMseqs2 or a no-retention service is a new provider and **no change to the node**: `params()` is how it brings its own knobs, which the node declares as the union |
| **`a3m` import** | `msa/a3m.rs`. Always available, **no network call**, no consent. The path CI takes |
| **`colabfold`** | `msa/colabfold.rs`. `POST /ticket/msa` → poll `GET /ticket/<id>` → `GET /result/download/<id>`. Serial; `RATELIMIT` is retried with a back-off, never worked around. `endpoint` is a **parameter**, so a mirror is configuration and a test double is a local listener |
| **Consent** | `NetworkAccess`, default `Denied`. A provider whose `endpoint()` is `Some` fails **before the first byte** unless the host allowed it (`mold run --allow-network`). Enforced in the node, so the app inherits it; the CLI checks first only to fail early with a good message and exit 6 |
| **Where it runs** | The controller, by construction: it implements `cook` and no command path, so `prepare` returns `None` and `mold-jobs` cooks it in process whatever executor the recipe names (ADR-0009 §2). Sending the sequence to a worker host as well would mean it leaves twice; there is no code path that does |
| **The `.a3m` cache** | `<recipe dir>/.mold-msa/<provider>/<sequence hash>.<provider revision>.a3m`. Keyed by the sequence hash, so a second graph or a second receptor file with the same sequence asks no server; the 8-hex revision of `MsaProvider::fingerprint` says *which database*, so repointing `endpoint` cannot be served the old server's answer. Only a provider that `cacheable()` writes one — an import is not copied |
| **The alignment must match** | `verify_query` (default `true`) refuses an alignment whose query row is not this node's sequence, naming the first difference. Checked on the cached path too: `.mold-msa` is a directory a user can edit |
| **Provenance** | the cook adds `provider`, `endpoint`, `depth`, `sequence_hash`, `source` and `from_cache` as attributes; the CLI lifts the first three into `[provenance.<id>]` |

**What is in the cache key** — the `provider` parameter, every other parameter, `MsaProvider::fingerprint` (the imported file's bytes; the resolved endpoint) and the upstream `Sequence` item's key. **Not** in it: the consent flag, the `.a3m` file cache and the executor, because none of them changes the answer.

**Co-fold's `Msa` port is optional** (`optional_broadcast_input`, graph #33), read with `ctx.inputs.opt_one_as::<Msa>("msa")?`: `None` is "no MSA node is connected". A graph without one cooks with the keys it had before the port existed; connecting MSA Query re-cooks co-fold and its dependants and nothing else; disconnecting it returns to the earlier keys, which are still cache hits. Connected, the alignment is written into the item's run directory as `msa.a3m`, staged, and named in the `JobSpec` — a worker that does not read it ignores the entry.

## Co-fold specifics
**The cache key knows which worker ran, and which version of it.** `fingerprint` is
`worker_fingerprint(manifest)` of the worker the `worker` param names: name, `model`,
`model_version` and the environment identity (a `uv` worker's lock hash). A declared
worker node uses **the same function** (`worker_node.rs`), so the two cannot drift —
which they had: until 2026-12-03 the built-in node had no `fingerprint` at all, so its
key was params plus inputs and a worker that started producing different output for the
same spec did not re-cook. Found while fixing `mock-cofold`'s seeding, whose fix a run
directory went on hiding until it was deleted by hand; closed before a real worker was
version-bumped under a user's cache. Empty fingerprint without the machine's manifests
(`CoFold::new()`, the headless registry): nothing is known about the worker there.
Test: `a_new_worker_version_re_cooks_the_co_fold_node` (`tests/fixture_graph.rs`).

Model version is a **worker manifest field** (pin open-weights Boltz-2; Boltz 2.1 is reportedly closed/API-only). Never bury the pin in code. `Processor::needs` reads the same manifest.

**One ligand per item.** The protocol's `pose` event names no ligand, so a run whose SDF held several could not be attributed. Load Ligands generates one item per ligand; the node refuses a multi-ligand `LigandSet` rather than guessing.

**The mock worker returns the ligand only**, so the node builds each pose from the worker's mmCIF plus the input ligand's **bonds** (a pose file has none, and everything topological in `geom` needs them). It checks the element sequence matches and fails if the worker reordered atoms.

## Worker nodes: kinds declared in a manifest ([ADR-0015](../../adr/0015-python-workers.md) §6)
A worker's `[[node]]` tables become registry kinds with no Rust per kind. The contract is in `docs/worker-protocol.md`; this crate cooks it.
- **`WorkerNode`** (`worker_node.rs`): one per declared kind, registered by `NodeEnv::registry` when the host passes workers.
  - **prepare:** every connected input goes to `<port>.<ext>`, and the `JobSpec` carries `kind`, the input files and every declared parameter (defaults filled in).
  - **collect_event:** an `output` event's file is read into its port's value at once, and recorded in `Outputs::files`.
  - **collect_finish:** every declared output must have come exactly once; an undeclared output, a repeated one or a missing one fails the item.
  - **fingerprint:** worker name, model, model version and environment identity (a `uv` lock hash), so a new RDKit re-cooks (§5).
  - **needs:** the manifest's.
- **`files`**: a port's value as a file and back, per port type. Notes:
  - A `LigandSet` writes its ligand id as each SDF title and reads it back from there.
  - A `Sequence` writes one FASTA record per `/` chain and joins them back with `/`.
  - A `Table` is RFC 4180 CSV. Columns are read back as UInt32, Float64, Boolean or String, the types `PoseTableCodec` stores, so a worker's table survives a restart. A negative integer column reads as Float64.
  - Several values concatenate for `LigandSet`, `Table` and `Sequence`; any other type refuses them.
- **`gather_ligands`** (`kinds::GATHER_LIGANDS`, graph's `WaitForAll` on `LigandSet`, ports `in`/`out`): put it in front of a worker node so one worker run takes the whole set instead of one run per ligand (§7).
- **`split_ligands`** (`split_ligands.rs`): the opposite. One no-work item per ligand of its parent's `LigandSet`, generated once the parent cooks (`EachUpstreamCooked`), with `ligand_id`/`ligand_index` attributes as Load Ligands sets them. It sits between a worker node that makes a whole set and co-fold, which runs one ligand per item. A dynamic node does not learn which upstream port fed it, so the parent must have exactly one `LigandSet` output (a worker node's `errors` table beside it is fine). Behind a partition item, which carries no outputs, it fails generation and says so.
- **`load_table`** (`load_table.rs`): a delimited text file → one `Table` (CSV with a header; tab for `.tsv`/`.tab`/`.smi`; `header = false` + `columns` names a header-less file). A declared node takes ports, not paths, so SMILES reach `smiles_to_ligands` through it. Its fingerprint is the file's hash.
- **End to end with the real RDKit** (2026-12-01, by hand, not in CI: it needs the installed environment): `workers/rdkit/examples/smiles_to_cofold.toml` cooks 395 ligands from `ligands.smi` through `smiles_to_ligands` → `prepare_ligands` → `split_ligands` → mock co-fold → gate in 45 s, with the 6 bad SMILES in `to3d`'s `errors` (RDKit's own messages). A second run starts no worker (0.3 s).
- **Clashes:** a declared kind that a built-in already has is left out of the registry, and `check_workers` reports it. `mold_session::load_workers` turns that into a configuration error. Two workers declaring one kind is `mold_jobs`' refusal. `declared_worker(workers, kind)` gives a kind's worker, which the session uses for the missing-environment check.
- **Tests** (`tests/worker_nodes.rs`, on `mock-cofold`'s declared-kind mode, no Python):
  - two ligands → `gather_ligands` → one worker run, ids, order and bonds intact;
  - the `JobSpec`'s kind, input file and parameters;
  - a missing, an undeclared and a repeated output each failing the item;
  - the model version in the cache key;
  - a clash with `pose_gate` reported and the built-in kept.
  - Unit tests in `files.rs`: tables (quotes, commas, newlines, nulls, CRLF, two frames), sequences, scalars, and two one-ligand sets becoming one SDF.

## Rules
- Adding a node must not touch any UI crate.
- Write `docs/authoring-a-node.md` before the fifth node, not after. **Done** — and it quotes `tests/twelfth_node.rs`, so it cannot drift.

## May depend on
`mol`, `chem`, `geom`, `graph`, `jobs`, `ureq` + `flate2` (the MSA server; blocking, **no async runtime** — ADR-0014 §8). **Never** GPUI.

## Acceptance tests
- [ ] The full 11-node graph runs end-to-end against `mock-cofold` and the fixture, with no GPU and no Python. **Six of eleven nodes**: `tests/fixture_graph.rs` cooks `load_structure + load_ligands → cofold → pose_gate` and `tests/msa_a3m.rs` cooks `load_structure → msa_query → cofold → pose_gate`, both on `mock-cofold` through `jobs`' local executor, with no GPU, no Python and **no network**. Tick this row when the remaining five nodes exist.
- [x] The `.a3m` import path cooks end to end through a graph and reaches the worker, offline. (`tests/msa_a3m.rs`: the committed `fixtures/egfr/receptor.a3m` parsed, cached, fed to co-fold as a staged `msa.a3m`, with the executor's own notice proving the MSA node cooked in this process.)
- [x] The committed alignment is an alignment of the committed receptor. (`the_fixture_alignment_is_an_alignment_of_the_fixture_receptor`: the a3m's query row equals `seq::sequence` for `receptor.cif`, so the fixture and the loader cannot drift apart.)
- [x] Co-fold's `Msa` input is optional, and connecting it re-cooks co-fold and the gate and nothing else. (`co_folds_msa_port_is_optional_and_is_part_of_its_cache_key`: keys recorded without the node, changed with it, and identical again — as cache hits — when it is disconnected.)
- [x] A network provider is driven against a local double, never the real server: a successful query, a rate limit and its back-off, HTTP 429, a service error, an unreachable endpoint, four shapes of malformed answer, and no cache entry written for any failure. (`tests/msa_network.rs`, 12 tests.)
- [x] Without permission, **nothing is sent**: the double received zero requests. (`without_permission_nothing_is_sent_at_all`, and `crates/cli/tests/msa.rs` for the headless run's exit code and message.)
- [x] Changing the provider, or the endpoint, re-cooks the MSA node and co-fold. (`changing_the_provider_or_the_endpoint_re_cooks_the_node_and_co_fold`.)
- [x] Changing a gate threshold re-runs the gate only (not co-fold, not MSA). (`changing_a_gate_threshold_re_runs_the_gate_only`: item states plus a count of `job.json` files under the run root, so "the worker did not run again" is observed, not inferred.)
- [x] A twelfth node can be added in one file under 100 lines (prove it with a test node). (`tests/twelfth_node.rs`: a complete `pose_count` node and its test, 82 lines, with the file's own line count asserted.)
- [x] A `RunDirCache` survives a restart: a second process reports every item cached and cooks nothing. (`a_second_process_finds_the_whole_graph_in_the_run_directory`, re-running the test binary as a real first process; an empty `take_events()` proves every payload has a codec.)
- [x] The fixture graph round-trips through a recipe against this registry, unchanged. (`the_fixture_graph_round_trips_through_a_recipe`: `to_toml` → `from_toml_with` → equal graph and equal text.)
- [x] Both protein rules are honoured and give different clash counts on 4WKQ. (`tests/protein_rule.rs`, 65 vs 57.)
- [x] Every `GateConfig` field is a parameter and reaches `geom`. (`the_gate_parameters_reach_geom`: `max_distance_to_protein = 0.01` turns every verdict to false, and the default thresholds do not.)

### Known, and deliberate
- **Mock poses are judged on their placement.** `mock-cofold` moves the ligand as a rigid body (`workers/mock-cofold/src/place.rs`), so the chemistry it was handed survives exactly and only `clash_count` and the protein checks decide the verdict. It draws a share of poses sloppily, so a demo graph shows a mix: 184 of 300 pass on `crates/app/demo/egfr_mock_300.toml`, 173 of 790 on the RDKit chain (re-measured 2026-12-03, after `mock-cofold` started seeding from the ligand's identity rather than its index within the invocation — `ligand_key`; it was 265 of 790 when every ligand of the series shared one ligand's placement stream). Until it jittered every coordinate by up to 0.3 Å instead, which broke bond lengths and failed 299 of 300 poses on ligand geometry — the gate was right and the poses were not molecules. A ligand that does not already touch the receptor needs the co-fold node's `pocket` parameter: the mock will not guess a binding site. Replaying recorded Boltz-2 runs (WS-13) is what makes this row interesting.
- **`cargo test -p mold-nodes` needs `mock-cofold` built.** `CARGO_BIN_EXE_mock-cofold` is only visible to that package's own tests, so `tests/common/workers()` searches every ancestor of the test binary for the executable. `cargo test --workspace` builds it; on its own, run `cargo build -p mold-mock-cofold` first.
- `fixtures/egfr/README.md` says the receptor has 296 residues; the file has **297** residue groups (and 2,338 atom sites, 2,317 after one conformer per altloc residue is kept). The tests assert what the file contains.

## Not built, and what it needs
| | |
|---|---|
| Prepare Receptor, Align to Reference, Join Metrics, Linked 3D + SAR | nothing missing — straight `geom`/polars work |
| Pairing mode for multimer MSAs (`/ticket/pair`) | nothing in `graph`: a second provider method and a node parameter (ADR-0014 §9) |
| `ContactConfig` as parameters on the Interaction Profiler | nothing — nine more `ParamSpec`s, left out to keep the first PR reviewable |
| `GateConfig::volume` (the overlap grid) as parameters | nothing — a numerical detail of one check, not a knob |
| Streaming partials without recopying | `collect_event` rebuilds the item's `PoseSet` per event (fine for `samples` ≈ 10, O(n²) for hundreds) |

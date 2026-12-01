# mold-cli — the `mold` binary

Part of workstream WS-06. See [../recipe/CLAUDE.md](../recipe/CLAUDE.md) for the
format and the workstream's acceptance tests.

`mold` is the headless half of product principle #2: a recipe diffs in Git **and
replays headless**. It reaches only into the orchestration and domain bands — never
GPUI, never an async runtime. How a graph is run (workers, executors, the consent
gate, the run directory, provenance) is [`mold_session`](../session/CLAUDE.md), shared
with the app so the two cannot drift; this crate adds the command line, the exit codes
and the text on stdout/stderr. A session `Notice` is printed the moment it arrives:
`Warning` as `mold: warning: …`, `Leaves` and `Note` as `mold: …`.

```sh
cargo build --workspace            # builds `mold` and `mock-cofold`
cargo run -p mold-cli -- run crates/cli/tests/fixtures/egfr_mock_cofold.toml
```

## The library is the program
`src/lib.rs` holds everything; `src/main.rs` only connects it to the real stdout,
stderr and exit code. `run(&Command, &mut dyn Write, &mut dyn Write) -> Exit` never
exits the process and never touches `std::env::args`, which is why a test can cook a
recipe in process and compare its bytes with what the binary wrote
(`tests/replay.rs`).

Public API: `Command`/`RunArgs`/`CheckArgs`/`WorkersArgs`/`WorkersAction`, `parse`, `cli` (the clap command, so
`--help` can be tested), `run`, `Exit`, and `out::{write_outputs, terminal_nodes,
pose_table_csv, Written}`.

## `mold run <recipe.toml>`

| Flag | |
|---|---|
| `--run-dir DIR` | item cache and worker run directories. Default `<recipe dir>/.mold-cache/<recipe stem>` (already git-ignored): beside the recipe, so a second run is a cache hit |
| `-o, --out-dir DIR` | where the artefacts go. Default `<run dir>/out` |
| `-e, --executor KEY` | run **every** node on this key, ignoring the recipe's default and its per-node overrides |
| `-j, --jobs N` | concurrent slots for the local executor keys the recipe names. A remote profile keeps its own (changing it would change what another machine is told to do) |
| `-t, --targets NODE` | cook and write only these node ids and what they need. Repeatable, comma-separated |
| `--workers DIR` | worker manifests. Default `$MOLD_WORKERS`, else the nearest `workers/` directory at or above the executable |
| `--save-provenance FILE` | write the recipe back there with what answered. Canonical form: **comments are not preserved**, which is why it takes a path rather than editing in place |
| `--allow-network` | let an MSA provider send the receptor sequence to the server the recipe names. **Off by default**, and the only way to turn it on ([ADR-0014](../../adr/0014-msa-provider-and-consent.md)) |
| `--no-outputs` | cook and report, write nothing |
| `-q, --quiet` / `-v, --verbose` | these tune **stderr** only: `-q` silences progress, `-v` shows every item state change, `-vv` adds executor notices |

`mold check <recipe.toml>` loads and validates a recipe, resolves its executor keys
and reports whether `run` would need `--allow-network`, without cooking anything and
without sending anything.

### Exit codes
0 ok · 1 an item failed, was cancelled, or a node generated no items · 2 the command
line is wrong · 3 the recipe is invalid (message as `<file>:<line>:<column>: …`) ·
4 this machine is misconfigured (unknown executor key, bad profile or manifest;
nothing ran) · 5 a file could not be read or written · **6 the recipe would send data
off this machine and `--allow-network` was not given; nothing was sent**.

3 vs 4 is the point: a script can tell "this recipe is wrong" from "this machine is
wrong" from "an item failed". 6 joins them: "this needs permission" is none of those,
and a script that reacts to it can add the flag or point the node at a local `.a3m`.

### Streams
**Progress on stderr, results on stdout**, so `mold run r.toml > results` works.
Progress is graph's `Observer`: one line per item state change, and at the default
verbosity only the interesting ones, so a fully cached run prints nothing at all.
Warnings (an unreadable cache entry, an unknown worker, a remote executor) go to
stderr whatever the verbosity.

### Nothing leaves this machine by default
Product principle #4, for the one node that queries a server (ADR-0014 §3, product
owner 2026-11-30):

- A recipe whose MSA Query node names a **network** provider (`provider = "colabfold"`)
  makes `run` **fail with exit 6 before anything is sent** unless `--allow-network` is
  on the command line. The message names the node, the provider and the endpoint, says
  *nothing was sent*, and gives both ways forward: the flag, or `provider = "a3m"` with
  a `path`.
- **No recipe field grants it, and no environment variable.** A recipe and an exported
  variable both travel; consent belongs to whoever runs the command. The recipe names
  the provider — that is the request, not the grant.
- With the flag, the provider and the endpoint go to **stderr before the cook starts**,
  whatever the verbosity, exactly as a remote SSH executor is announced.
- `--targets` narrows it: a node that will not cook sends nothing, so it needs no
  permission.
- The refusal is on **what the recipe names**, not on whether this run would have hit a
  cache. It therefore also refuses a run whose alignment is already cached, which is
  deliberate: the same answer on a cold machine as on a warm one, failing closed, for
  the price of one flag.
- A fetched `.a3m` is cached in **`<recipe dir>/.mold-msa`** (`MSA_CACHE_DIR`), keyed by
  the sequence hash — beside the recipe, never user-level, and git-ignored. Clearing the
  run directory therefore does not buy a public server's compute again.
- `mold check` reports the same thing and sends nothing. It stays **exit 0**: the recipe
  is valid, it just needs a flag to run.

### Python environments: `mold workers` (ADR-0015)
- **`mold workers list`**: every worker, its environment kind, and for a `uv` worker
  whether it is installed and where.
- **`mold workers sync [WORKER…] [--offline]`**: installs the named `uv` workers'
  environments, or every one not installed yet. **Running it is the consent**: it says
  what it downloads (`envs::WHAT_IT_DOWNLOADS`) before each install and streams uv's
  output on stderr. Every name is checked before anything is downloaded. Exit 0 all
  installed · 1 an install failed · 2 a named worker is not a `uv` worker · 4 unknown
  worker, no `uv`, or no environment directory.
- **`mold run` never installs.** A recipe whose reachable nodes use a `uv` worker that
  is not installed exits **4** before anything is created, naming the nodes and the
  `mold workers sync` line. `mold check` reports the same and exits 4. Unlike the MSA
  case (exit 0, a flag away), this machine cannot run it as it is.
- `$MOLD_ENVS` moves the environments; `$MOLD_UV` names the `uv` to use.

### What it writes
One file per **output port** of every terminal node (or of `--targets`), named
`<node id>.<port>.<ext>`; see the table at the top of [src/out.rs](src/out.rs).
A node's items are concatenated in item order and `pose_id` is renumbered across the
merged set, so row *i* of the CSV is record *i* of the SDF.

## Design notes
- **The CLI defaults the executor to `local`** when the recipe names none: in process
  there is no run directory, so a worker node would have nowhere to run (ADR-0009 §2).
  `--executor` overrides both the graph default and every node override, which is the
  "just run it here" escape hatch; it is applied to the graph that *runs*, never to
  the one `--save-provenance` writes back.
- **Paths inside a recipe are used as written.** The CLI does not rewrite them against
  the recipe's directory and does not change the working directory: a node's `path`
  parameter is part of its cache key, so rewriting it would make a headless run and an
  in-app run disagree. A recipe with relative paths replays from the directory those
  paths assume (the fixture: the repository root).
- **An unbound input is the recipe's fault, not the machine's** (exit 3). The app must
  be able to save a half-wired graph, so `from_toml_with` accepts one; cooking does
  not. The message comes from graph (`input `gate.poses` is not connected`) and
  carries no line or column — the reader never saw a problem.
- **`--jobs` re-emits a profile instead of mutating one**, through
  `Profiles::add_toml`: what an executor key means is `jobs`' to decide.
- **Provenance is cheap, so it is recorded**: per node that ran, the `worker`
  parameter it resolved to plus the `model` and `model_version` its manifest pins
  (the model version is a manifest field, never a param — `crates/nodes/CLAUDE.md`),
  and for an MSA node the `provider` that answered, the `endpoint` it used (absent for
  a local import) and the alignment's `depth`. Those three are read off the item's
  attributes, so the CLI needs to know nothing about providers.
  Records of nodes that did not run are left as the recipe had them.
- **`mold --version` is the workspace version** (`0.0.0` until we release).

## Tests
- `tests/replay.rs` — the fixture recipe replayed end to end on `mock-cofold`; the
  byte-identical comparison against the same graph cooked in process; two runs over
  one run directory; `--targets`; `--save-provenance`.
- `tests/errors.rs` — one test per exit code, each asserting the code *and* the
  message: invalid recipes (with line and column), an unbound input, an unknown
  executor key, a failed item, a missing file, a bad command line.
- `tests/msa.rs` — the consent gate end to end, against a **local listener** bound to
  `127.0.0.1:0` in the test process (never the real MSA server, and nothing assumed
  about which port is free): the refusal with exit 6 and an empty request log, `check`
  reporting the need without sending, the announcement arriving even when the very
  first request fails, an allowed run that caches its `.a3m` beside the recipe and
  records `provider`/`endpoint`/`depth`, the `.a3m` import needing no permission, and
  `--targets` narrowing what counts.
- `src/args.rs`, `src/out.rs`, `src/lib.rs` — unit tests for the command line, the
  CSV/SDF text and the small decisions (default run directory, exit codes).

`cargo test -p mold-cli` needs `mock-cofold` built: `CARGO_BIN_EXE_*` only covers a
package's own binaries, so (as in `nodes`) the tests search every ancestor of the
test binary for the executable. `cargo test --workspace` builds it; on its own, run
`cargo build -p mold-mock-cofold` first.

Every test establishes its own environment — a private `HOME`/`USERPROFILE` so this
machine's `~/.mold/executors.toml` cannot change the result, no site profile file,
and an explicit `$MOLD_WORKERS` — rather than inheriting it.

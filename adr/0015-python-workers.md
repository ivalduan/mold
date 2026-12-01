# 0015. RDKit as the first Python worker; app-managed worker environments

- Status: **Accepted** (2026-12-01). The three core choices are the product owner's (marked **PO** below); the rest are defaults proposed with them and open to amendment in review.
- Date: 2026-12-01
- Deciders: product owner
- Workstream: WS-12 workers-py (`workers/rdkit`), WS-05 jobs (manifest, protocol), WS-07 nodes (the generic worker node), WS-06/WS-11 cli + app (setting up environments, consent). Parks WS-02 `chem`.
- Supersedes: [ADR-0006](0006-rdkit-build.md)

## Context

[ADR-0006](0006-rdkit-build.md) chose to link RDKit into Mold through `rdkit-sys`, behind a `rdkit` feature of `mold-chem`, and left the Windows build steps to a week-0 smoke test. Before running that test, we read the crate (2026-12-01, `rdkit-sys` 0.4.12 on docs.rs):

- It uses `cxx`/`cxx-build`, not bindgen, so it needs no libclang. It needs a C++17 compiler, the RDKit shared libraries (ten `RDKit*` libraries) and `boost_serialization`, all linked dynamically.
- **It has no Windows support.** `build.rs` looks for headers in hard-coded Linux and macOS paths and panics on any other OS. Its conda option uses `$CONDA_PREFIX/include` and `/lib`, which are the Unix layout; conda-forge on Windows puts them under `Library\include` and `Library\lib`. The C++ standard flag is GCC/Clang syntax (`-std=c++17`); MSVC ignores it and stays on C++14, which RDKit's headers do not compile under.
- Dynamic linking means the RDKit and Boost DLLs ship with the app and must be on `PATH` for every test and run.

So "link RDKit" means either a patched or replacement build script, or our own `cxx` bridge. Either way it adds a second build configuration to CI, conda or vcpkg to the "fresh clone to demo in 10 minutes" path, and a native crash surface inside the app. The product owner asked what linking actually buys us.

**What linking buys: only in-process calls.** Mold already runs workers out of process (local, WSL2, SSH; [ADR-0009](0009-execution-flavours.md)). Wrapping RDKit in Rust is worth its cost only if a node must call RDKit *inside the app process*. For anything dispatched to a process, a Rust+RDKit daemon is no better than a C++ controller, and a C++ controller is no better than a Python worker. All three run the same RDKit C++, and the last needs no compiler on the user's machine.

**What `chem` was going to do** (its `CLAUDE.md`): parse ~500 SMILES with per-ligand errors, standardize, assign stereo, choose tautomers, and compute single-conformer strain. These are graph cooks that re-run when a parameter changes. None of them runs per frame or per click, so none falls under the interactive budgets in the root `CLAUDE.md`. Those budgets are all met by Rust code that does not need RDKit:
- the 200 ms gate works on pose-table metrics from `geom`;
- the click → camera path and the frame loop are `render`.

**A second opinion.** The product owner discussed the scheduler design with Gemini (2026-12-01). It proposed three tiers, modelled on Houdini PDG:
1. an in-process Rust thread pool over `rdkit-sys` for anything under ~10 ms per molecule (parsing, fingerprints, SMARTS, 2D depiction, descriptors);
2. persistent local Rust+RDKit service processes for conformer generation, minimization and InChI;
3. remote and cluster schedulers.

Its per-molecule timings are plausible orders of magnitude but unsourced. Its argument for tier 1 assumes one process launch, or one serialization, per molecule. At Mold's scale (300–500 ligands, sent as one batch) both costs vanish: parsing the whole set takes ~50 ms anywhere, and 1–2 MB of SDF crosses a pipe in milliseconds. It also contradicts itself: it says untrusted input should be handled out of process because RDKit segfaults cannot be caught, yet it puts SDF/SMILES parsing, the main entry point for untrusted input, in-process. Its tier 2 is a *Rust* daemon only because tier 1 already pays for `rdkit-sys`. Most of the rest already exists in Mold:
- tiers 2 and 3 are the `jobs` executors with slot accounting;
- its "seams" are our relative artifact paths and the NDJSON event stream.

It does point at two real gaps, listed in `crates/graph/DESIGN.md` as not built: **persistent service workers** and **batch items**.

**Distribution changes.** Today Mold ships one Rust binary (plus a DXC DLL it fetches rather than ships). Worker environments are declared by the manifest (`"none"` or `"conda:<env>"`) and never installed by Mold ([worker-protocol.md](../docs/worker-protocol.md)). That suits Boltz-2: CUDA, gigabytes of weights, usually another machine. It does not suit RDKit. Prepare Ligands and SMILES input are in the 11-node v0.1 graph, and a core node that fails because a Python environment is missing is a broken product.

## Options

### Where RDKit runs
1. **Linked in-process** (`rdkit-sys`, or our own `cxx` bridge in `mold-chem`). Lowest latency, and molecules stay in memory between nodes. It costs the Windows build work above, a second CI configuration and native crashes inside the app. It pays off only for synchronous calls in the interactive loop, and v0.1 has none.
2. **A C++ worker** (a controller binary linked against RDKit, speaking the worker protocol). Crashes are isolated. It keeps the whole Windows C++ build and adds CMake and a second protocol implementation in C++.
3. **A Python worker** (RDKit from PyPI, which publishes binary wheels for Windows x64, Linux x86_64/aarch64 and macOS). Crashes are isolated, nothing is compiled, and the worker protocol and `mock-cofold` already exist as a template. It costs ~1 s to `import rdkit` per process start, and Mold has to provide a Python environment.

### Who provides a worker's environment
1. **The user or site, always** (today's rule). Fine for GPU workers; leaves core nodes broken on a fresh install.
2. **Mold bundles a frozen Python environment in its installer.** Works offline from the first launch. Adds 150–250 MB per platform, ties Python package updates to Mold releases, and makes Mold the redistributor of every bundled package.
3. **Mold installs locked environments with `uv`, on demand.** Small installer and exact pins. Needs one download per environment unless an offline bundle supplies the files.

### How a Python node is defined
1. **A Rust node per Python node** (today's pattern: `cofold` is a Rust processor with `prepare`/`collect`). Every plugin needs a Mold rebuild.
2. **Nodes declared in the worker's manifest**: ports, parameters and outputs as data. One generic Rust processor serves them all, so a plugin is a directory and needs no Rust.

## Decision

### 1. RDKit runs out of process, as a Python worker (PO)
Option 3. RDKit is not linked into any Mold binary in v0.1, and there is no C++ controller. The worker lives in `workers/rdkit` (owned by WS-12). It starts with **Load Ligands from SMILES** and **Prepare Ligands** (standardize, stereo, tautomers), then single-conformer strain (MMFF/UFF, one point, no simulation).

**When in-process comes back.** In-process RDKit returns only when a node needs an RDKit call **synchronously inside the interactive loop**. Examples: SMARTS highlighting while the user types, 2D depiction generated during scrolling rather than precomputed, or RDKit in `mol`'s import path (bond-order perception for mmCIF ligands). When that happens, write our own `cxx` bridge in `mold-chem`, with a build script that knows the conda-forge Windows layout and MSVC flags. Do not adopt `rdkit-sys` as it stands (see Context). A new ADR records it.

### 2. Python workers are the plugin mechanism, and RDKit is its first real test (PO)
Anything below describes the *generic* worker. RDKit is one manifest that uses it. A third party adds a capability by dropping a worker directory in a workers folder, not by changing Mold.

### 3. A `uv` environment kind, installed and managed by Mold (PO)
The manifest's `environment` gains a third value, `"uv"`. The worker directory holds `pyproject.toml` + `uv.lock`. Before the first run, Mold runs `uv sync --frozen` into an environment named by the **BLAKE3 hash of the lock file** (CRLF read as LF, so line endings never name a different environment), under the user's data directory (`%LOCALAPPDATA%\Mold\envs\<hash>`, `~/.local/share/mold/envs/<hash>`). It then launches the worker from that environment. The exact contract (installed marker, program lookup, refusals) is in `docs/worker-protocol.md`.
- **Core workers ship with Mold** and are `uv` workers. **Heavy/GPU workers stay `"none"` or `"conda:<env>"`**, declared and never installed by Mold, as today.
- **uv ships beside the Mold executable.** It is MIT OR Apache-2.0, a single binary, with no redistribution terms (unlike DXC). uv installs a standalone Python itself, so the user needs no system Python.
- One environment per lock hash: two workers that need different `torch` versions never share one. uv's cache shares wheels between them, so disk cost stays low.
- An environment whose lock changed is a new environment. The old one is kept until a cleanup command removes it, so an older recipe can still replay with its own RDKit.

### 4. Installing an environment needs the user's consent, and works offline (default)
Installing downloads Python and wheels (~100 MB for RDKit) from pypi.org and GitHub. It sends no structure or sequence data, but it is network traffic. Principle 4 asks that the UI say so first, and air-gapped sites exist. Mirroring [ADR-0014](0014-msa-provider-and-consent.md):
- **App:** before the first install of an environment, one question names the sources and the size. The answer is per environment hash, kept in the user's settings.
- **Headless:** `mold run` never installs. It fails before cooking, naming the missing environment and the command that installs it: **`mold workers sync`** (all workers in the search path, or the ones named). `mold check` reports the need without downloading.
- **Corporate mirrors and proxies:** uv's own configuration (`UV_INDEX_URL`, `UV_DEFAULT_INDEX`, the standard proxy variables). Mold adds nothing.
- **Offline sites:** a per-platform **offline bundle**, a pre-filled uv cache (Python plus every wheel in the shipped locks). `mold workers sync --offline <bundle>` installs from it with no network.

### 5. Same results, or a re-cook (default)
- **RDKit versions change results** (canonical SMILES, standardization), so the worker's identity is part of every item key. The generic worker node puts `manifest name + lock hash + worker version` in `Processor::fingerprint`. No graph contract changes: the hook exists and already feeds the item key.
- The recipe's `[provenance]` records the lock hash that produced each result.

### 6. Manifest-declared nodes (PO)
A manifest may declare **node kinds**: each with a kind name, input and output ports (existing `PortType`s), parameters (existing `ParamSpec` kinds with defaults) and `Needs`. `mold-nodes` registers one **generic worker processor** per declared kind:
- `prepare` writes each input port to a file through that port type's file codec (`LigandSet` → SDF, `Table` → Arrow IPC or CSV, `Structure` → mmCIF) and builds the `JobSpec`;
- `collect` reads the outputs back through the same codecs.

The worker protocol gains one generic event, **`output`** (`job_id`, `port`, `path`, relative to the run directory), next to the pose-specific `pose`. Adding an event kind is a protocol change: a PR to `main` updates `docs/worker-protocol.md`, `crates/jobs/src/protocol.rs`, the manifest schema and every worker in `workers/` together. The exact field names are settled there. Rust-native nodes and the existing `cofold` node are unaffected.

### 7. Granularity: one worker launch per cook, then persistent services (default)
`load_ligands` makes one item per ligand. A worker launched per ligand would pay ~1 s of `import rdkit` 395 times. For v0.1, the RDKit nodes take the ligand set as **one item**, gathered by a partitioner (`mold_graph::Partitioner`, already on `main`), so each cook launches one worker. **Persistent service workers** come next: a long-lived worker that keeps its molecules in memory and serves many `JobSpec`s. They also benefit Boltz-2 and Vina, and they are a protocol and executor-seam change on `main` with their own ADR.

### 8. Scope limits for v0.1 (default)
- **`uv` workers run locally only.** An SSH profile running a `uv` worker is refused before cooking, with a clear message. Installing an environment on a remote host means Mold installing software on someone else's machine: a later decision.
- **`cargo test --workspace` still needs no Python.** Rust tests of the generic worker node use a mock worker. `workers/rdkit` has its own pytest suite and an **optional** CI job with Python. The required job stays Python-free.
- **Plugins run with the user's permissions.** No sandbox and no signing in v0.1. A trust prompt or signing is needed before any plugin catalogue.

### 9. `mold-chem` is parked (default)
The crate stays in the workspace as it is (types, `rdkit` feature, "built without RDKit" error) so nothing downstream breaks. Its only job is the in-process route of §1. The Prepare Ligands and SMILES nodes no longer wait for it. Ligand data stays in `mol` (SDF already lives there). Splitting `mold-nodes` into core and domain crates waits until Rust domain nodes exist; manifest-declared nodes may make that rare.

## Consequences

- **Easier:** no C++ toolchain, conda or vcpkg on the demo path. CI keeps one Rust configuration. An RDKit crash fails one item, not the app. The plugin story is "a directory with a manifest and a lock file". RDKit's full Python API is available to every node without a binding being written.
- **Harder:** Mold now installs and caches Python environments, with a consent flow, an offline bundle and cleanup. Every RDKit result crosses a file boundary (SDF), so the SDF round trip must not lose stereo, charges or explicit hydrogens. Each cook pays ~1 s of worker start-up until persistent services exist.
- **Follow-up work, in order:**
  1. **Contract PR on `main`** (WS-05): manifest `environment = "uv"`, manifest-declared node kinds, the `output` event; `docs/worker-protocol.md`, `protocol.rs`, `manifest.rs`, `mock-cofold`.
  2. **`nodes`** (WS-07): the generic worker processor with file codecs per port type, and the partitioner in front of it.
  3. **`workers/rdkit`** (WS-12): SMILES parsing with per-ligand errors, standardize, stereo, tautomers. The acceptance tests move from `crates/chem/CLAUDE.md` (fixture series parsed, known-bad SMILES reported, deterministic canonical SMILES) and run under pytest.
  4. **`session`, `cli`, `app`** (WS-06, WS-11): finding uv, installing environments, `mold workers sync`, the consent question, refusing remote `uv` workers. `scripts/demo.ps1` installs the RDKit environment.
  5. **`THIRD_PARTY.md`**: uv (shipped binary), RDKit and its Python dependencies (installed by Mold on the user's machine, not redistributed except in the offline bundle), CPython via python-build-standalone.
- ADR-0006 is superseded. Its open checklist (Windows and Linux build steps) is closed unanswered on purpose.

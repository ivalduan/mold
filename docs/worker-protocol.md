# Worker protocol (v1)

**Contract.** Code form: [crates/jobs/src/protocol.rs](../crates/jobs/src/protocol.rs). Changes are a PR to `main` that updates this file, that module, and every worker in `workers/`.

## Transport
- The runner (`mold-jobs`) spawns the worker's executable (from its manifest) **with the item's run directory as its working directory**.
- **stdin**: exactly one JSON document, the `JobSpec`, then EOF.
- **Write the first event (normally `started`) as soon as the `JobSpec` is read.** The attempt counts as running from that event: the node's `timeout` starts there, so process start-up never eats into it.
- **stdout**: newline-delimited JSON, one `WorkerEvent` object per line, flushed per line. At most 1 MiB per line. Blank lines are ignored.
- **stderr**: free-form logs, captured to `stderr.log` in the run directory, not parsed. Its last lines are quoted when the run fails.
- **Artifacts** (pose `.cif` files etc.) are written into the run directory and referenced by **relative path**. Never stream artifact bytes through the pipe.
- **Exit code 0 after `finished`.** Cancellation and timeout: the runner kills the worker's whole process tree (Windows Job Object, Unix process group); no cache entry is written. Whatever the outcome, nothing the worker started outlives the run.

### Reserved names in the run directory
The runner writes these; a worker must not: `job.json` (the exact bytes sent on stdin), `events.ndjson` (every stdout line as received), `stderr.log`.

## JobSpec
```json
{"inputs":{"ligands":"ligands.sdf","msa":"target.a3m","receptor":"receptor.cif"},"job_id":"cofold-1[3]","params":{"model":"boltz-2","samples":5},"protocol":1,"run_dir":"."}
```
- Sent as **canonical JSON**: compact, every object's keys sorted (`mold_jobs::protocol::canonical_json`), so the bytes do not depend on how the sending binary was built (GPUI turns on serde_json's `preserve_order`).
- `protocol`: `1`. Anything else is refused before launch.
- `job_id`: non-empty, one line, echoed by every event. Make it stable for the item (e.g. the item id) so the spec is byte-identical run to run.
- `run_dir`: always `"."`. The worker runs in its run directory, so no machine path appears in the spec, and the same bytes go to a local, WSL2 or SSH worker.
- `inputs`: name → path **relative to the run directory**, with `/` separators. Absolute paths (`/x`, `C:\x`) and paths with `..` are refused before launch. Each input must exist in the run directory when the worker starts (the node's `prepare` puts it there).
- `params`: worker-specific, passed through untouched.
- `kind` (optional): the node kind this job cooks, for a worker that **declares node kinds** in its manifest ([below](#node-kinds-declared-in-the-manifest)), so one worker can serve several. Absent for a worker run by its own Rust node (co-fold), whose spec bytes are therefore unchanged.

Rust nodes build it with `mold_jobs::protocol::JobSpec::new(job_id).input(..).params(..)`, then `to_value()`.

## Events
| `event` | Fields |
|---|---|
| `started` | `job_id`, `total` |
| `progress` | `job_id`, `completed`, `total` |
| `pose` | `job_id`, `pose_index`, `cif_path` (relative, stays inside the run directory), `scores` (map name → number) |
| `output` | `job_id`, `port` (a declared output), `path` (relative, stays inside the run directory). A declared node's result: every declared output **exactly once** before `finished` |
| `log` | `job_id`, `level` (`debug`/`info`/`warn`/`error`), `message` |
| `finished` | `job_id`, `status` (`ok`/`failed`/`cancelled`), `error`? |

```json
{"event":"pose","job_id":"cofold-1[3]","pose_index":3,"cif_path":"poses/3.cif","scores":{"affinity_pred":7.2,"iptm":0.84,"plddt":0.91}}
```

Extra fields are allowed and reach the node. An unknown `event`, a missing field, a `job_id` that is not the spec's, or an event after `finished` fails the item.

A `pose` event is appended to the pose table and the arena **the moment it arrives**: poses stream into the workspace as the GPU finishes them. That behaviour is most of the demo. Every event except `finished` goes to the node's `collect_event` as it arrives; `finished` goes to `collect_finish`.

Score keys should use the pose-table column names (`plddt`, `iptm`, `affinity_pred`, `affinity_kcal`, `binder_prob`) where they mean the same thing — **the same units and the same direction**, as `mold_mol::pose_columns` documents each one. A score that means something else takes its own key, and reaches the UI once it has a column of its own.

The trap is `affinity_pred`, which is **pIC50** (`−log10(IC50 in molar)`, higher binds tighter). A worker whose model reports affinity differently converts: Boltz-2's native `log10(IC50 in µM)` becomes `pIC50 = 6 − value`. A docking score in kcal/mol is **not** this column — AutoDock Vina's score is not calibrated to real affinity, so it goes to **`affinity_kcal`**, the one column where *lower* binds tighter.

## How a run ends
| Worker does | Item |
|---|---|
| `finished` with `ok`, exits 0 | succeeds |
| `finished` with `failed`/`cancelled` | fails with the `error` text |
| `finished` with `ok`, non-zero exit | fails |
| exits (any code) or crashes without `finished` | fails, quoting the exit status and stderr |
| writes a malformed line | fails at once, naming the line; the tree is killed |
| exits but a child keeps stdout open | after 2 s the tree is killed; the run ends on what was received |
| hangs | the node's `timeout` (engine) cancels it; the tree is killed |
| writes no event within 60 s of starting (or the node's `timeout`, if longer) | fails; the tree is killed |

Over SSH the same table holds, with the transport's own failures named from `ssh`'s exit status: 255 (host unreachable, authentication refused, or the connection dropped mid-run), 127 (the worker's executable is not on the remote `PATH`), 126 (the remote run directory or the worker could not be used), 125 (the host has neither `setsid` nor `perl`, so nothing was run), 143 (cancelled before the worker started).

## Manifest (`workers/<name>/manifest.toml`)
Schema and validation: [crates/jobs/src/manifest.rs](../crates/jobs/src/manifest.rs). Unknown keys are refused.

| Key | Required | |
|---|---|---|
| `name` | yes | lowercase letters, digits, `-`, `_`; must equal the directory name |
| `executable` | yes | the command line; `"double quotes"` group words. A bare program name is looked up in the worker search path, the manifest's directory, then `PATH`; a relative path is relative to the manifest |
| `environment` | yes | `"none"`, `"conda:<env>"` (launched as `conda run --no-capture-output -n <env> …`) or `"uv"` (below). `none` and `conda:` are declared, never installed or repaired by the app. A `uv` environment is installed by Mold ([ADR-0015](../adr/0015-python-workers.md)) |
| `needs_gpu` | yes | `true` → each item needs one GPU (`Manifest::needs`) |
| `model` | yes | |
| `model_version` | no | pinned deliberately |
| `license` | no | |
| `[[node]]` | no | node kinds this worker cooks ([below](#node-kinds-declared-in-the-manifest)) |

An invalid manifest fails the load of the workers directory, naming the file and the problem, before any executor exists.

### `uv` environments ([ADR-0015](../adr/0015-python-workers.md))
- **The project:** `pyproject.toml` and `uv.lock` beside the manifest, both required when the manifest loads.
- **The name:** the environment is **`<environment root>/<the first 16 hex digits of the lock hash>`** (`mold_jobs::env_dir_name`). The hash is the BLAKE3 of `uv.lock` with every CRLF read as LF, as 64 hex digits (`mold_jobs::lock_hash`; `Environment::identity()`, which is what goes into cache keys). The folder takes only 16 digits (64 bits) because Windows will not load a DLL whose path passes 260 characters, and RDKit's deepest file is 109 characters below the environment. The first version used all 64 digits, and RDKit's `rdBase` failed to import under a long `$MOLD_ENVS`. Keep `$MOLD_ENVS` short on Windows. The same lock names the same environment on every machine, and a changed lock names a new one; the old one stays. The environment root is `%LOCALAPPDATA%\Mold\envs` on Windows and `$XDG_DATA_HOME/mold/envs` (else `~/.local/share/mold/envs`) elsewhere (`mold_jobs::default_env_root`, set with `Workers::with_env_root`).
- **Installed means `mold-env.toml` exists in that directory** (`ENV_MARKER_FILE`). Mold's installer (`mold_session::envs`) runs `uv sync --frozen --no-dev --managed-python` **in place** (`UV_PROJECT_ENVIRONMENT` = the directory) and writes the marker last, so an interrupted install never counts and the next install wipes it first. Not `pyvenv.cfg`, which uv writes first. Not build-elsewhere-then-rename, because a virtual environment's activation scripts and console-script launchers hold absolute paths, so a moved environment half works. `Workers::missing_environments()` lists the `uv` workers that are not installed, so a run can refuse before cooking and name them.
- **Launch:** no prefix and no `uv` at run time. A bare program name (`python`, a console script) is looked up **only** in the environment's `Scripts\` (Windows) or `bin/` directory, never on `PATH`, where another Python would answer silently. A path is taken relative to the manifest. The process gets `VIRTUAL_ENV` and the scripts directory first on `PATH`, as activation would set them.
- **A worker whose environment is not installed** fails its item before launch, nothing cached, and the message names the command that installs it (`mold workers sync <name>`).
- **Local only in v0.1:** a `uv` worker on an `ssh` profile is refused before anything is staged or sent, and through `wsl` before `wsl.exe` starts.

### Node kinds declared in the manifest ([ADR-0015](../adr/0015-python-workers.md) §6)
A worker may declare the graph nodes it cooks, as data, so it needs no Rust code: one generic processor in `mold-nodes` serves every declared kind. Schema and validation: [crates/jobs/src/node_decl.rs](../crates/jobs/src/node_decl.rs).

```toml
[[node]]
kind = "prepare_ligands"                     # as recipes name it
label = "Prepare Ligands"                    # optional; what the editor shows
doc = "Standardize, assign stereo, choose a tautomer"   # optional
inputs = [
  { name = "ligands", type = "LigandSet" },              # mode: per_item (default)
  { name = "receptor", type = "Structure", mode = "broadcast" },
  { name = "reference", type = "LigandSet", mode = "optional" },
]
outputs = [{ name = "ligands", type = "LigandSet" }, { name = "errors", type = "Table" }]

[node.params]
standardize = true                           # name = default (kind from the value)
tautomer = { default = "canonical", doc = "canonical | keep" }
```

| Key | |
|---|---|
| `kind` | lowercase letters, digits and `_`, starting with a letter (bare in a recipe, a file name and a node id). **Unique** across this build's kinds and every worker's: a kind two workers declare fails the load of the workers directory, and one a built-in node already has fails registration |
| `inputs` | `name` (same rule as `kind`, unique), `type` (a `PortType` name), `mode`: `per_item` (one item per upstream item; at most one per node), `broadcast` (the upstream's single item feeds every item), `optional` (a broadcast input that may be left unconnected: no entry in the spec's `inputs`) |
| `outputs` | at least one; `name`, `type`; no `mode` |
| `params` | `name = default` or `name = { default, doc }`. A default is a bool, integer, finite float, string or list of them; its kind is the parameter's kind. `worker` is not allowed: a declared node's worker is its manifest |

A node's worker is fixed by the manifest that declares it, so its environment is known before the run, and a missing `uv` environment is refused before cooking as for any worker node. The worker's `needs_gpu` is the node's need.

**One job.** For each item, the generic node writes every connected input into the run directory as **`<port>.<ext>`** in its port type's format (below), and sends a `JobSpec` with `kind`, `inputs` (`port` → that file) and `params`: **every declared parameter**, with defaults filled in, as a JSON object. The worker writes each output file anywhere inside the run directory and reports it with an `output` event; each declared output exactly once, before `finished`. A missing, repeated or undeclared output fails the item. A worker that wants to report per-record problems without failing the item (a SMILES that does not parse) sends `log` events at `warn` or declares an output for them, such as a `Table`.

**A per-item input fed by a partition** (for example, every ligand gathered by a `wait_for_all` partitioner, so one worker run takes the whole set) carries several values. They are written as **one** file for the types whose format concatenates: `LigandSet` (records in member order), `Table` (rows in member order; the members must have the same columns) and `Sequence` (records in member order). For the other types, several values fail the item before launch.

### Files per port type
| `PortType` | File | Format |
|---|---|---|
| `Structure` | `.cif` | mmCIF |
| `Sequence` | `.fasta` | FASTA, one record per sequence |
| `LigandSet` | `.sdf` | SD file (V2000 or V3000), one record per ligand. The title line is the ligand's id; data items travel as they are |
| `Msa` | `.a3m` | A3M |
| `Table` | `.csv` | UTF-8, RFC 4180, comma-separated, a header row, `.` as the decimal point; an empty field is a null |
| `Scalar` | `.json` | one JSON value |
| `PoseSet` | none | not a declared node's port in protocol 1: poses stream through `pose` events |

`mold_jobs::file_extension(ty)` is the table's second column.

## Backends
Decided in [ADR-0009](../adr/0009-execution-flavours.md): this protocol is the payload of **every** execution flavour. The `local` executor (incl. WSL2 via a `wsl.exe` prefix: only the run directory's path is translated) and the `ssh` executor send the same `JobSpec` and read the same event stream; Slurm and other batch schedulers later append the same lines to `run_dir/events.ndjson`. The job spec and event stream must not change between local and remote execution: that's the test of whether this protocol is designed right, and `workers/mock-cofold/tests/ssh_executor.rs` asserts it byte for byte between the two.

### Over SSH
A worker needs nothing new to run on a remote host; what follows is what the host needs.

- The worker is started by the **system `ssh` client** (`-T`, so no pty: a pty would rewrite the event stream), with the `JobSpec` on stdin and the NDJSON on stdout, exactly as locally. `BatchMode=yes`: a host that would prompt for a credential fails instead.
- The host needs a **POSIX login shell** (`sh`, `bash`, `dash`, `ksh`, `zsh`), `cat`/`rm`/`mkdir`/`kill`, and **`setsid` (util-linux) or `perl`** — one of those two gives the worker its own process group with a syscall, which is what makes a cancelled run killable. The shell's own job control is *not* used for it: dash silently turns job control off when it has no controlling terminal, which is always the case here (`ssh` without a pty), and the worker's children then survive a cancel. A host with neither tool fails the item before the worker starts — nothing runs and nothing is cached — rather than run a job that could not be stopped (product owner, 2026-11-29). Mold installs nothing.
- The worker's `executable` must be on the **remote** `PATH` (or be an absolute path): the controller's worker search path says nothing about the host. A missing one is reported as such (the remote shell's 127).
- **The run directory is staged** (ADR-0009 §3): the node's declared inputs are copied to `<run_root>/<item key>/<attempt>` on the host before the run, and the artifacts are copied back after it, so the worker still sees every path relative to its working directory. `run_root` defaults to `~/.mold/runs`. A profile with `shared_fs` skips the copying.
- `job.json`, `events.ndjson` and `stderr.log` stay on the **controller**; they are not written on the host. The executor also writes `ssh.log` (what the clients printed) and, if it had to kill the run, `ssh-kill.log`.
- **Reserved on the host**, beside the run directory: `<attempt>.pgid` (the worker's process group) and `<attempt>.cancel` (the sentinel that stops a run that has not started). A worker must not write outside its own run directory anyway.
- **Cancellation and timeout kill the remote process group**, over a second connection. A worker that calls `setsid` escapes it, as locally; none of ours do.
- A remote run directory is **removed after the item succeeds** and **kept after a failure or a cancel**, for inspection.

## Changes in the SSH PR (v1 unchanged: no wire change)
The `ssh` flavour sends the same bytes and reads the same lines. What is new above is only what the **host** must provide and what the executor writes where: the staged run directory, the reserved `<attempt>.pgid` / `<attempt>.cancel` siblings, `ssh.log` / `ssh-kill.log` on the controller, and the exit-status clauses.

## Changes in the first `jobs` PR (v1 stays v1: no worker implemented the draft)
- `run_dir` is always `"."`; the worker's working directory is its run directory (was: an absolute path).
- Input and `cif_path` paths must be relative and stay inside the run directory (was: unstated).
- The spec is sent as canonical JSON (sorted keys).
- Defined how a run ends (table above), the 1 MiB line limit, the reserved file names, and that extra event fields are allowed.
- Manifest schema finalised: `executable` quoting, `environment` forms, `name` = directory name, unknown keys refused.

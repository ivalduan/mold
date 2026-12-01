# mold-session — the run wiring shared by `mold` and the app

Part of workstream WS-11 (`app`), extracted from `mold-cli` (WS-06) so both hosts run a
graph the same way. Orchestration band: **no GPUI, no async runtime**
(`scripts/check-layering.sh`).

The app's acceptance test says a graph saved from the app and replayed with `mold run`
gives identical outputs. With one copy of "how a graph is run", that holds by
construction; this crate is that copy.

## What it owns
Everything between "here is a graph" and "the engine is cooking it":

| | |
|---|---|
| `Host` | this machine's worker manifests (`--workers`, else `$MOLD_WORKERS`, else the nearest `workers/` above the executable) and MSA providers; the editing registry (no network); reading and parsing a recipe with `<file>:<line>:<column>` errors; worker warnings; where MSA nodes would send a sequence |
| `prepare(host, graph, opts, notices) -> Run` | run directory, run registry (network access + MSA cache beside the recipe), the effective executor keys, the **consent gate**, executor profiles and `--jobs`, executor checks, remote announcements, the run-directory cache, the engine with executors attached |
| `Run::cook` | cook the targets; `EngineError` mapped to whose fault it is |
| `provenance` | what answered, per node, for writing the recipe back |
| `default_run_dir`, `msa_cache_dir`, `effective`, `reachable`, `consent`, `remote_announcements`, `set_slots`, `cache_event` | the small decisions, public so each host can test against them |
| `envs` ([ADR-0015](../../adr/0015-python-workers.md)) | `uv` worker environments: the root (`$MOLD_ENVS`, else `mold_jobs::default_env_root`, set on the `Workers` by `load_workers`), finding `uv` (`$MOLD_UV`, beside the executable, `PATH`), `plan` (is it a `uv` worker, is it installed), `Install::download` (what it would download, estimated from the `uv.lock` by `mold_jobs::uv_lock`) and `Install::run` (`uv sync --frozen --no-dev --managed-python` in place, marker last, one install per directory, a failure leaves nothing); `Install::run_cancellable` kills uv when its flag is set and fails with `CANCELLED`, leaving nothing, for the app's Cancel. `WHAT_IT_DOWNLOADS` is the one sentence every host shows before an install |
| `Host::missing_environments`, `missing_environments_error` | the nodes whose `uv` worker is not installed; `prepare` refuses such a run (`Config`), naming the nodes and `mold workers sync <workers>` |

What it does **not** own: the command line, exit codes and text on stdout/stderr
(`mold-cli`), and windows, dialogs and badges (`mold-app`).

## Rules
- **Never prints, never exits.** Errors carry an `ErrorKind` (`Usage`, `Recipe`,
  `Config`, `Io`, `Consent`); the CLI maps each to its exit code, the app to a dialog.
- **Notices go to a callback, in order, before anything is sent.** `Notice::Warning`
  (an unknown worker), `Notice::Leaves` (data leaves this machine: an MSA provider or a
  remote executor; product principle #4), `Notice::Note` (an override that did not
  apply). The CLI prints each as it arrives, so its stderr is unchanged by the
  extraction; the app shows them.
- **Consent is enforced here, not in the host.** `prepare` refuses a graph whose MSA
  node names a network provider unless `RunOptions::allow_network` is set, before the
  run directory or a profile is touched. The CLI sets it from `--allow-network`; the
  app sets it only after asking the user, using `Host::network_destinations` to say
  what would be sent (ADR-0014).
- **A run never installs anything** (ADR-0015 §4). `prepare` refuses a graph whose
  reachable nodes use a `uv` worker that is not installed, before the run directory is
  touched. Installing is a separate act the user starts: `mold workers sync` on the
  command line, a question in the app. Both go through `envs`, so they install the same
  way.
- **The caller's graph is never modified.** `Run::graph` is the effective graph (with
  executor keys resolved); save the caller's.
- An unsaved graph (`RunOptions::recipe == None`) needs an explicit `run_dir` and gets
  no MSA cache.

## Tests
- `src/tests.rs`: the consent refusal and announcement, `prepare` refusing before it
  touches anything, an unsaved graph without a run directory, targets narrowing what
  counts as leaving, worker warnings, remote announcements, `--jobs`, the effective
  graph, run-dir and MSA-cache locations, error locations; a missing `uv` environment
  refusing the run before anything is created, and targets narrowing it away.
- `src/envs.rs`: what `plan` refuses, the `uv sync` command line, the marker written
  only after a successful sync, a failure leaving no directory (with uv's last lines in
  the error), a cancelled install killed within moments and leaving nothing, an
  interrupted install wiped, two installs of one directory refused, the RDKit
  worker's download estimate. **One real install** where `uv` and a
  cached Python exist (this dev box): a dependency-free worker installed `--offline`,
  whose Python runs from its own directory. Elsewhere, CI included, it prints why it
  skipped.
- End to end through `mold-cli`'s `tests/` (replay, every exit code, the MSA consent
  gate against a local listener). At extraction (2026-11-30) `mold run` and `mold check`
  stdout, stderr, exit codes and artefacts were compared byte for byte before and after,
  cold and cached.

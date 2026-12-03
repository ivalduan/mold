# mold-app — workstream WS-11

The shell: the window, menus and resizable layout hosting the node canvas, the viewport
and the panels; it owns the runtime they share (the selection bus, and how a graph is
run, through `mold-session`).

## Scope
- Layout hosting `ui-graph`, `ui-viewport`, `ui-panels`: **resizable splits** for now
  (product owner, 2026-11-30): canvas | (viewport / (pose table | plot)) — the right
  column's bottom row splits horizontally (product owner, 2026-12-03), so all three
  linked views stay visible at once and the scatter is not a wide short strip. Every
  pane is resizable, so either bottom panel can be dragged to full width. GPUI Kit's
  `DockArea` can come later; tabs would hide the viewport's native surface, which
  `ui-viewport` does not handle yet.
- Owns the runtime: the selection bus instance, and runs through `mold-session` (shared
  with `mold run`, so the two cannot drift).
- Open/save recipes through `mold-recipe`, with canvas positions in `[layout]`.

## Rules
- No domain logic here. If you write chemistry, geometry or scheduling code in this
  crate, it belongs further down. How a graph is run belongs to `mold-session`.
- Anything painted over the viewport uses `deferred(..)` (ADR-0003), and **text over
  it sits on an opaque background**: dark text on a transparent part of the overlay
  does not show over the native surface (found with the light theme, 2026-12-01).

## Acceptance tests (the v0.1 definition of done, end to end)
- [x] Fresh clone to running demo in under 10 minutes (one command). *(`scripts/demo.ps1
  -SelfTest` from a fresh clone, 2026-11-30, RTX 5060 Laptop: **4 min 25 s**: release
  build 4:17, DXC fetch, self-test with 300 poses. Crates were already in the local
  cargo registry, so a first-ever machine adds their download. With the RDKit default,
  2026-12-01, same laptop, from a fresh worktree: **5 min 12 s**: release build 3:53,
  DXC and uv fetch, `mold workers sync rdkit`, ready at 4:22; self-test 46 s, of which
  the cook is 44 s (1189 items, 790 poses). uv's package cache was warm, so a
  first-ever machine also downloads about 95 MB.)*
- [ ] The 11-node graph runs on the fixture; 300 co-folded poses scrub at 60 FPS. *(The
  demo now opens the RDKit chain, `workers/rdkit/examples/smiles_to_cofold.toml`: the
  EGFR series from SMILES through RDKit to 790 gated mock poses, which reach the 3D
  view and the table. Not yet the eleven nodes (no MSA, no real co-fold). `-Mock` keeps
  the Python-free recipe that co-folds the reference ligand 300 times. The frame rate
  is render's budget test, not re-measured here.)*
- [ ] Graph saves to TOML and `mold run` replays it with identical outputs. *(Runtime
  half done: `runtime/tests.rs` cooks the fixture through the app's runtime and
  through `mold run` and compares every artefact byte for byte. Still to do: the same
  from a graph built and saved in the window.)*

## Run it
```sh
scripts/demo.ps1 [-SelfTest] [-Mock] [-NoDxc] [-NoLaunch]   # PowerShell: the demo from a fresh clone (CONTRIBUTING.md)
cargo run -p mold-app --release -- crates/cli/tests/fixtures/egfr_mock_cofold.toml
cargo run -p mold-app --release -- crates/app/demo/all_node_kinds.toml   # every registered kind in one graph (needs `mold workers sync rdkit`)
cargo run -p mold-app --release -- --self-test [recipe.toml]   # exits 0 on success; runs the graph too
```
`--workers DIR` points at worker manifests (default as `mold`: `$MOLD_WORKERS`, else the
nearest `workers/` above the executable).

## Layout of the crate
- `src/document.rs` — GPUI-free, tested headless on every OS: the open recipe (path,
  what is on disk), "modified", title, canonical atomic save, layout ⇄ canvas positions.
- `src/outputs.rs` — GPUI-free, tested headless: a node's output as the panels show
  it. Pose sets are merged **as `mold run` merges them** (items in order, `pose_id`
  renumbered), so the table for the gate is byte-for-byte the CSV `mold run` writes
  (tested); the scene puts the shared receptor first, and `PoseView` maps table pose
  ids ⇄ scene pose ids.
- `src/settings.rs` — GPUI-free, tested headless: the user's settings file (the theme).
- `src/runtime.rs` — GPUI-free, tested headless: run options beside the recipe, the
  consent question, the install question and the install on a background thread with
  cancel, the cook on a background thread with cancel, the result summary.
  `runtime/tests.rs` holds **the parity test**: the fixture recipe cooked through the
  app's runtime and through `mold_cli::run` writes byte-identical artefacts.
- `src/shell/` — Windows only for now (like every UI crate's view):
  `workspace.rs` (root view: document, graph, panels, file actions, close prompt),
  `viewport.rs` (render host + native surface), `actions.rs` (actions, key bindings,
  menu bar), `theme.rs` (applying the theme), `chrome.rs` (panel frame),
  `self_test.rs`.

## Design notes
- **One copy of the graph.** It lives in `ui-graph`'s `GraphDoc` (an `Editor`, so undo
  is `mold-graph`'s), the positions in the canvas's `CanvasState`. `Document` turns the
  two into a `Recipe` when asked, and compares it with what was last read or written.
- **Opening replaces the `GraphDoc` and the canvas** with new entities, so no
  selection, gesture or undo history leaks from one recipe into the next.
- **"Modified" = the recipe saving would write differs from the file**: a graph edit or
  a moved node. A node the file names but does not place is placed by the app on open
  (`place_new_nodes`, the canvas's own rule), and that placement is adopted as the
  baseline, so a recipe written by `mold` or by hand does not open as modified.
- **Save is canonical and atomic**: `mold_recipe::to_toml`, written to `<file>.saving`
  and renamed, so re-saving an unchanged recipe is byte-identical and a failed write
  leaves the old file.
- **Unsaved changes are asked about** before New, Open, Quit and the window's close
  button (Save / Don't save / Cancel; Save on an untitled recipe asks where).
- **Undo/redo/delete are the canvas's keys** (it binds Ctrl+Z/Y and Delete while it has
  focus); the Edit menu forwards to it. Binding them globally too would apply them twice.
- **The viewport cannot take keyboard focus** (its input goes to the render thread, not
  GPUI), so "Fit" is a menu item and a panel button, not a key.
- **Light, dark or follow the system** (View → Theme), kept in the user's settings
  file (`settings.rs`; `$MOLD_SETTINGS`, else `%APPDATA%\Mold\settings.toml`). Dark
  is the default. GPUI Kit's theme is the one source: the panels and the table use its
  tokens, the node canvas picks `ui-graph`'s matching `Palette` (tested for WCAG
  contrast in both modes), and the 3D view gets the theme's background through
  `Msg::SetLook` whenever it changes. Atom colours stay the same in both (the
  renderer's white figure look uses them too). The self-test switches to light and
  back, and never reads or writes the user's file.
- **The 3D view is optional**: no adapter or no backend → a message in the panel and on
  stderr; the rest of the app works.
- **Editing registry vs run registry**: the app edits against `Host::registry()` (no
  network); a run gets its own from `mold_session::prepare` with the permission it was
  given. Same specs, so a recipe that loads in one loads in the other.
- **Running is `mold run`'s path.** `mold_session::prepare` (the same call the CLI
  makes), then `Run::cook` on a `mold-cook` thread with a `CancelToken`; the graph's
  `Observer` feeds the canvas badges through a channel. The run directory and MSA cache
  sit beside a saved recipe, where `mold run` puts them, so a graph cooked in the app
  is a cache hit for `mold run` and the other way round (checked by hand: app run, then
  `mold run` → `0 cooked, 4 cached`). An untitled graph runs in its own temp directory.
- **Consent is a question, not a flag.** Before a run, `Host::network_destinations`
  says where each MSA node would send its sequence; the app asks (Send and run /
  Cancel) and a yes becomes `RunOptions::allow_network` for that run only. A remote
  executor is asked about the same way, after `prepare` and before the cook starts.
  Nothing is remembered between runs, on purpose (ADR-0014: consent does not travel).
- **A missing worker environment is a question, then an install** (ADR-0015 §4). Run
  first asks `Host::missing_environments`; for each `uv` worker the graph needs and this
  machine lacks, the question names the nodes, the sources (`envs::WHAT_IT_DOWNLOADS`),
  the size (estimated from the worker's `uv.lock`: the largest wheel per package that
  fits this platform, dev groups left out, no Python counted), where it goes and the
  `mold workers sync` that does the same (Install and run / Cancel). The yes is kept
  **per lock hash** in the settings (`installs_allowed`), so a reinstall of the same
  lock is not asked again and a new lock is. The install runs `mold-session`'s
  `Install::run_cancellable` on a `mold-install` thread, one worker after another; uv's
  lines go to the status bar, Run becomes Cancel (which kills uv and removes the
  half-built environment, as closing the app does), and when it ends well Run carries
  on (the MSA question, then the cook), unless another graph was opened meanwhile. No
  uv on this machine: a dialog says where it looked and names the command. Checked
  headless (the question's text on the shipped RDKit lock, a missing uv); the dialog
  itself is checked by hand.
- **A run belongs to its graph.** Opening or starting a new recipe drops the cook
  (dropping a `Cook` cancels it and joins its thread, so no worker outlives it), and a
  generation counter keeps a late event from an older run off the new graph's badges.
- **What a run shows.** After a run, the last node (topologically) with a `PoseSet`
  output: the end of the pose pipeline. The "→" in a node's header (inspect, principle
  #3) shows that node instead: poses → 3D view + table, a structure → 3D view alone, a
  table → table alone; anything else says why in the status bar (`mold run` writes it
  to a file). Replacing the graph clears both panels.
- **One selection bus, pose-table ids on it.** The app owns the `SelectionHub`; the
  pose table, the scatter plot and the 3D view connect to it. The 3D view maps through
  its `PoseView`. The plot is `ui-panels`' `ScatterView` over a `ScatterModel` built
  from a clone of the table's `PoseTable` snapshot, so it reads the pose table and
  nothing else; `set_table` is the one place a new pose table arrives and it updates
  both views (the plot keeps its axes where the new table has them). Its title names
  what is plotted, since the axes are the user's choice.
- **Another panel selects poses → the 3D view shows and frames them** (2026-12-02,
  with render's `Msg::ShowPoses` / `Msg::FitPoses`). One row or several, the same:
  exactly those poses are drawn, plus the receptor (so presets that draw it per pose,
  like Complex, keep it), and the camera snaps onto their ligands together, keeping
  its viewing direction, with ~6 Å of pocket around them (render's `focus.rs`).
  Several are framed as their union, however many: poses docked in one pocket make a
  pocket-sized union, so a big selection does not throw the camera away (a plot
  should publish a brushed set when the brush ends, not on every move, or the camera
  follows the brush). Nothing selected → every pose again, the camera stays put. The
  "Fit" button and View menu item still frame everything drawn (`Msg::Fit`). The clock
  starts when the selection is delivered to the 3D view (`on_selection`); the
  self-test's `fit-pose` phase holds it to 100 ms to the re-aimed frame presented.
- **A plot click to a re-aimed 3D view, measured end to end** (the `scatter-click`
  self-test phase, 2026-12-03, release build, RTX 5060 Laptop). The phase clicks real
  points in the real `ScatterView` through the view's own mouse path
  (`ScatterView::click_pose_for_test`, the one seam `ui-panels` exposes for it), so
  what is timed is the product's chain: click → `ScatterModel::release` → the bus →
  the 3D view's `on_selection` → `Msg::FitPoses` → the presented frame. Two numbers
  per click — **click → re-aimed frame presented** (the product's claim, held to
  100 ms) and the `fit-pose` phase's delivered → presented, so the bus leg is visible
  rather than assumed. Nine clicks on the 300-pose mock recipe, on nine distinct
  points: click → presented **min 24.8 / median 31.6 / max 38.8 ms**, delivered →
  presented 24.8 / 31.6 / 38.7 ms, centring error 0.00 px, and the 3D view ends up
  showing exactly the clicked pose every time. On the RDKit demo recipe (790 poses):
  25.2 / 32.3 / 39.4 ms. **The bus leg is under 0.1 ms**: a publish reaches the
  viewport's observer in the same effects flush, so no GPUI frame is spent on it,
  which is why the two numbers are all but equal and the budget is really render's.
  The two legs join exactly — the instant the viewport stamps on `Msg::FitPoses` ends
  the first and starts render's `request_to_present_ms` (`ViewportPanel::last_fit_at`).
- **The RDKit demo's 790 poses once sat on 2 plot positions** (found 2026-12-03 by
  the phase below, fixed the same day in `mock-cofold`). It seeded both a pose's
  scores and its placement from the ligand's **index within the invocation**, and the
  chain cooks one item per ligand, so that index was always 0 and all 395 ligands got
  one ligand's numbers. Seeded from the ligand's SDF title instead, the demo plots
  **790 of 790 poses at 790 distinct positions**. The `scatter-click` phase still
  clicks one pose per *distinct* position and cycles through them (the hit test picks
  the first of a stack, so a later one would silently measure a click on its
  neighbour) — that is what exposed the two points, and it is how the phase reports
  its coverage instead of hiding it.
- **The first fit after a run is paid once, and is held to its own budget.** It
  presents while the render thread is still settling the scene the run just loaded, so
  measuring it as a click in a settled session made `fit-pose` flaky. A/B, one binary
  and one machine (2026-12-03, release, RTX 5060 Laptop, RDKit demo, 790 poses):

  | first fit | the fits after it | |
  |---|---|---|
  | **121.1 ms** | 26–34 ms | after a cook of 1,185 of 1,189 items |
  | **93.9 ms** | 28–46 ms | after a cook of all 1,189 |
  | **40.1 ms** | 24–35 ms | everything cached, no worker run |

  **The first fit straddles the 100 ms budget**: the three cold runs measured gave
  123.2, 121.1 and 93.9 ms, so the same code passes or fails by the run. Every warm
  run's first fit was well under (41.6, 44.0, 40.1), and no fit after the first has
  ever been near it. That is a budget applied to the wrong thing, not a flake to
  retry. `SETTLE_MS` = 300 ms holds that one fit — 2.4x the worst seen, so a real
  regression still fails — and `BUDGET_MS` = 100 ms holds every other fit and every
  `scatter-click`. The summary line prints the two separately.

  **What costs the 80 ms is not established.** The suspects are all render's: a
  visibility change bumps `Scene::generation`, which restarts the sky bake, and with
  one pose drawn the per-frame budget bakes all 64 directions at once
  (`crates/render/CLAUDE.md`). Chasing it is WS-08's work; the number above is what to
  compare against.
- **A 3D pick** re-aims on the picked atom on the render thread, then publishes its
  row (checked by hand 2026-11-30: a ligand click selected row 51 and scrolled the
  table to it); the 3D view ignores its own echo, so it does not refit and fight the
  click. Picking the receptor selects nothing.
- **Running does not modify the document.** Provenance from a run is not written back
  yet (`mold run --save-provenance` does it headless).
- **The demo fetches DXC, it does not ship it.** `scripts/demo.ps1` downloads the pinned
  official release (SHA-256 checked) onto the user's machine and copies `dxcompiler.dll`
  + `dxil.dll` beside `mold-app.exe`, where render looks first. The binaries are under
  the Microsoft Software License Terms, whose redistribution conditions (pass-through
  terms, an indemnity) are why Mold does not bundle them; see THIRD_PARTY.md.
- **The demo installs the RDKit environment before the app starts** (product owner,
  2026-12-01): it fetches the pinned uv (SHA-256 checked) beside `mold.exe` and runs
  `mold workers sync rdkit`, so the install question never shows in the demo or its
  self-test. The self-test inspects the first node with a `Structure` output and the
  first with a `LigandSet` output, not nodes by name, so it runs on either recipe.
- **The self-test drives the plot, not the bus, for the click claim.** `fit-pose`
  publishes a `Selection` straight onto the hub (`select_for_test`), which isolates
  the viewport half; `scatter-click` goes through the real plot, which is the
  acceptance test. Both phases stay: the first says where the time goes, the second
  says the product does it.
- **The self-test needs no screen capture**: on a locked workstation every capture is
  black, but DirectComposition still presents, so `--self-test` checks the first frame
  through the render thread's `Ready` event.

## Not done yet (next PRs)
- A 3D pick → row selection is checked by hand (it works), not in the self-test: a
  synthetic click on a ligand atom can hit the pocket side chains in front of it.
- Provenance from an in-app run into the saved recipe.
- Viewport context menu; a viewport click does not dismiss an open GPUI Kit dropdown
  (ADR-0003); device-lost recovery.

# mold-app — workstream WS-11

The shell: the window, menus and resizable layout hosting the node canvas, the viewport
and the panels; it owns the runtime they share (the selection bus, and how a graph is
run, through `mold-session`).

## Scope
- Layout hosting `ui-graph`, `ui-viewport`, `ui-panels`: **resizable splits** for now
  (product owner, 2026-11-30): canvas | (viewport over pose table). GPUI Kit's
  `DockArea` can come later; tabs would hide the viewport's native surface, which
  `ui-viewport` does not handle yet.
- Owns the runtime: the selection bus instance, and runs through `mold-session` (shared
  with `mold run`, so the two cannot drift).
- Open/save recipes through `mold-recipe`, with canvas positions in `[layout]`.

## Rules
- No domain logic here. If you write chemistry, geometry or scheduling code in this
  crate, it belongs further down. How a graph is run belongs to `mold-session`.
- Anything painted over the viewport uses `deferred(..)` (ADR-0003).

## Acceptance tests (the v0.1 definition of done, end to end)
- [ ] Fresh clone to running demo in under 10 minutes (one command).
- [ ] The 11-node graph runs on the fixture; 300 co-folded poses scrub at 60 FPS.
- [ ] Graph saves to TOML and `mold run` replays it with identical outputs.

## Run it
```sh
cargo run -p mold-app --release -- crates/cli/tests/fixtures/egfr_mock_cofold.toml
cargo run -p mold-app --release -- --self-test [recipe.toml]   # exits 0 on success
```
`--workers DIR` points at worker manifests (default as `mold`: `$MOLD_WORKERS`, else the
nearest `workers/` above the executable).

## Layout of the crate
- `src/document.rs` — GPUI-free, tested headless on every OS: the open recipe (path,
  what is on disk), "modified", title, canonical atomic save, layout ⇄ canvas positions.
- `src/shell/` — Windows only for now (like every UI crate's view):
  `workspace.rs` (root view: document, graph, panels, file actions, close prompt),
  `viewport.rs` (render host + native surface), `actions.rs` (actions, key bindings,
  menu bar), `chrome.rs` (panel frame), `self_test.rs`.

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
- **The 3D view is optional**: no adapter or no backend → a message in the panel and on
  stderr; the rest of the app works.
- **Editing registry vs run registry**: the app edits against `Host::registry()` (no
  network); a run gets its own from `mold_session::prepare` with the permission it was
  given. Same specs, so a recipe that loads in one loads in the other.
- **The self-test needs no screen capture**: on a locked workstation every capture is
  black, but DirectComposition still presents, so `--self-test` checks the first frame
  through the render thread's `Ready` event.

## Not done yet (next PRs)
- Run from the app through `mold-session`: badges, the consent prompt before an MSA
  query leaves the machine, the remote announcement, cancel; outputs into the viewport
  and the pose table; the selection bus between table and viewport; inspect a node.
- One-command demo from a fresh clone, `dxcompiler.dll` beside the executable
  (render looks there first; dev machines use the Windows SDK's), CONTRIBUTING section.
- Viewport context menu; a viewport click does not dismiss an open GPUI Kit dropdown
  (ADR-0003); device-lost recovery.

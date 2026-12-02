# Watch note: zgui as an alternative UI band (2026-12-02)

Not a decision. We stay on GPUI Kit + GPUI Fast ([ADR-0002](../../adr/0002-gpui-lineage.md), [ADR-0003](../../adr/0003-viewport-path.md)). This records what we looked at and what would make us look again. If it is ever acted on, it becomes an ADR that supersedes 0002/0003.

## What zgui is
[zortax/zgui](https://github.com/zortax/zgui), Apache-2.0, 0.1.x, README: "experimental and changes often. Expect breaking changes between 0.x releases." It is a native Rust UI framework with Leptos-style fine-grained signals, real CSS (Stylo 0.19), cephal layout, Parley text, and Vello on **wgpu 30.0.2**, with a retained render target and damage rectangles. It targets Windows, macOS, Linux (Wayland/X11), headless, and the browser (WebGPU/WebGL2). It has a shadcn-style component set (`zgui-ui`), and its README claims "embedded wgpu surfaces" (`examples/surface.rs`). As of 2026-12-02 it had ~480 stars and ~1,060 commits.

**The only numbers come from zgui's author.** zgui's README says its comparison with GPUI is "not benchmark results". The benchmark numbers come from its author's blog post (below), from an unpublished harness. Not verified: the `SurfaceRenderer` API and how a surface attaches to an element (the example would not load), or the release dates.

## The case against GPUI: "A Critique of GPUI" (zortax, 2026-11-08)
[blog.zortax.de/posts/a-critique-of-gpui](https://blog.zortax.de/posts/a-critique-of-gpui) is by zgui's author, who also wrote the benchmark harness, and says so. Their claims:

- `cx.notify()` names an entity, not what changed. Below it, GPUI re-renders every view that is not behind `.cached()`, so a frame costs the size of the tree, not the size of the change. The author compares it to Angular's zone.js.
- With 3,000 live (not virtualized) rows and a cached view per row, changing one label takes 8.4 ms and grows ~3 ms per 1,000 rows. With plain elements it takes 92 ms. A hover, a keystroke or a write of an unchanged value cost about the same. With gpui-fast's retention it takes 3.4 ms. zgui: 0.69 ms, ~0.26 ms per 1,000 rows.
- Retention only pays when state lines up with views. In gpui-fast's 60-panel benchmark, state owned by each panel saves 83%; a shared model makes the frame 11% slower. Zed measured retention 1–3% slower on ordinary workloads.
- Getting precision in GPUI means one entity, subscription and equality guard per projection: a signal graph built by hand, where a missed `notify` fails silently.
- **Where signals cost more:** filtering 3,000 live rows (recreating them) takes 123 ms in GPUI and 371 ms in zgui. On a virtualized list, zgui takes 7.2 ms. Memory grows with how much the framework retains.

Caveats from the post itself: the harness is unpublished; one Linux/Vulkan machine; Windows, the compositor and input are not measured; the adapters were not reviewed by the frameworks' maintainers; zgui "was tuned on this harness"; GPUI was measured at `ddc9eda925` and gpui-fast at `86a8228` (we use 0.1.19).

**Relevance to Mold.** The argument is about sparse updates in large non-virtualized trees. Our pose table is GPUI Kit's virtualized `DataTable`, so its cost is bounded by the visible rows. On a full rebuild, which is what gating 500 poses does (budget <200 ms), GPUI was faster than zgui in the author's own numbers. The 3D viewport presents on its own swap chain, so UI frame cost does not reach it. The risk the post describes is real for two of our surfaces:
- the node canvas as graphs grow, especially with per-node progress and status streaming from workers
- anything driven by the shared `Selection` and session state, which is the "shared model" case where retention does not help

Rules for the UI band while we stay on GPUI:
- Virtualize every list or table that can grow.
- Before `cx.notify()`, check that the value actually changed.
- Give fast-changing labels (job progress, per-node status, frame/HUD counters) their own small entity, so the canvas or workspace is not re-rendered for them.
- Don't let one session-wide observer re-render the whole workspace. Today `app/shell/workspace.rs` refreshes on any graph or canvas change; that is fine at v0.1 sizes and is the first place to look if the canvas gets slow.

## How the viewport differs
| | Ours (gpui-fast native surface) | zgui (texture in its compositor) |
|---|---|---|
| Who presents the 3D frame | Our own DX12 device and swap chain on our render thread, attached as a DirectComposition visual. The OS composites it. | zgui's single wgpu compositor draws our texture as a layer. The 3D frame appears at the UI's next composite. |
| A slow 3D frame vs the UI | Isolated by construction. Tested: 150 ms frames, UI tick unchanged (ADR-0003). | Isolated only if we render on a worker thread into double-buffered textures. Both share one `wgpu::Queue`/device, so heavy GPU passes (AO bake, accumulation) must be paced or they delay the UI's present. |
| Overlays over the viewport | Work, but anything on top must use `deferred(..)`. | Draw order, CSS clipping, rounded corners and opacity work with no special rule. |
| Input | Viewport input goes to our render thread via `on_input`. Known rough edge: clicking the viewport does not dismiss an open GPUI dropdown. | One input tree. Popups take clicks before the camera does. |
| Resize | Host and child resize separately. Handled by the commit workaround (verified not black after resize). | Layout and the viewport size resolve in the same frame. |
| Platform code | One backend file per OS, an untyped `platform_handle()` downcast, and two Windows workarounds (E_NOINTERFACE hide, `set_parent_origin` commit). | None in our code: wgpu only. |
| wgpu coupling | `mold-render` owns its device. On Windows GPUI uses D3D11 and is independent of our wgpu. | `mold-render` must use zgui's device, so our wgpu version follows zgui's (currently also 30.x). |
| Browser (principle 6) | Needs unmerged gpui-fast PR #102, and click-picking does not work there. | First-class WebGPU target. |

The Gemini conversation that prompted this note claimed gpui-fast needs "floating overlay windows or alpha cutouts" for overlays. That does not describe our setup: on Windows GPUI and our swap chain are both DirectComposition visuals, and our spike showed menus above the surface.

## Why we are not switching now
- The UI framework is not our performance bottleneck. The 16.6 ms budget (500 poses × ~3,000 atoms) is spent in `mold-render`, which does not change with the framework. UI performance matters for the node canvas and the 500-row pose table. Neither has been shown to be slow on GPUI.
- Maturity: zgui is 0.x with breaking changes, from a small project. GPUI has Zed behind it, and GPUI Kit supplies the dock, virtualized tables and themes we use.
- Switching would mean rewriting the whole UI band: `ui-viewport`, `ui-graph`, `ui-panels` and `app`. The cost has a ceiling: the layering rule keeps `render`, `session`, `graph` and everything below free of GPUI, and `mold-render` is already plain wgpu 30 that renders into a texture headless.

## What would make us look again
1. A measured GPUI problem on our workload that the rules above can't fix: the node canvas or pose table missing frame budget, or the GPUI tree's build time becoming a blocker. Measure first: GPUI's frame time on a large graph with progress streaming in is the test that matters.
2. gpui-fast's Windows composition breaking on a bump (the runtime downcast or the commit workaround), or the upstream E_NOINTERFACE / commit issues staying unfixed.
3. Web moving into scope (after v0.1). This is zgui's strongest point for us.
4. zgui reaching a stable release, with a verified embedded wgpu surface example that shares the device and keeps the UI independent of the render thread.

## Cheap ways to keep the door open
- Keep `mold-render` able to render into a caller-provided texture as well as a surface. Headless tests already do this, so a texture-layer UI would not need a renderer rewrite.
- Keep viewport input in surface pixels with timestamps (ADR-0003), with no GPUI types. That input shape fits either framework.
- If we ever evaluate zgui: a one-day spike that ports `examples/viewport.rs`, re-runs ADR-0003's exit criteria (500 spheres, menus above, picking, hide/show, 150 ms frames do not stall the UI), and adds a check that an AO bake does not drop UI frames on the shared queue.

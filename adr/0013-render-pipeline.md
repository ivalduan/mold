# 0013. Render pipeline for publication-quality real-time images

- Status: Accepted (2026-11-29)
- Date: 2026-11-29
- Deciders: product owner (accepts); WS-08 render (proposes)
- Workstream: WS-08 render

## Context
The product owner's goal for `mold-render` (2026-11-29): images of the quality of recent *Nature* / *Science* structure figures, in real time, and one of the most capable renderers for this kind of data. Those figures are made with ChimeraX, PyMOL (ray-traced), Mol* and Blender (Molecular Nodes). What makes them read as "publication quality" is, in order of effect:

1. **Ambient occlusion**: crevices, pockets and contacts darken, exposed surfaces stay bright. This is what shows the 3D shape of a protein (ChimeraX "lighting soft", PyMOL `ray_trace_mode`, QuteMol).
2. **Silhouettes** at depth jumps (ChimeraX `graphics silhouettes`, Mol* outlines).
3. **Antialiasing**: no stair-stepped sphere edges or thin sticks.
4. **Shadows** from a key light, and **depth cueing** (fog towards the background).
5. **Faithful, restrained colour**: no clipping, no hue shifts from tone mapping.
6. Representations: cartoon, molecular surface, per-subset styling and colour schemes (later PRs).

The first `mold-render` (#12) drew impostor spheres and sticks with a headlight and Blinn-Phong straight to the swap chain: none of 1–5.

Constraints: wgpu 30 (DX12 for the Windows viewport, Vulkan headless), impostors that write `frag_depth`, 16.6 ms at the budget scene (500 poses over a shared receptor), a <100 ms click → re-aimed frame, and the GPU tests must be deterministic.

## Options
**Ambient occlusion**
1. *Screen-space AO* (SSAO/HBAO/GTAO, Mol*'s choice). Per frame, view-dependent: halos at silhouettes, noise that must be filtered, and only occlusion by what is on screen.
2. *Per-atom baked AO* (QuteMol): a small texture per atom. Excellent for space-filling only; no story for sticks, cartoon or surfaces.
3. *Multi-directional shadow maps* (ChimeraX "multishadow"): render the scene depth-only from N directions over the sphere and ask each map, per pixel, whether that piece of sky is visible. World-space, exact at the map's resolution, no halos; **independent of the view**, so it can be baked once per scene and representation and reused while the camera moves. Works for any geometry drawn into a depth map.
4. *Hardware ray tracing* (wgpu ray queries). Experimental in wgpu 30, not on every adapter, and impostors would need custom intersection (AABB BLAS + intersection shaders) that wgpu does not expose.

**Antialiasing**
1. *MSAA*: does not antialias impostor silhouettes (they come from `discard`, not triangle edges) unless the fragment shader runs per sample, and complicates every G-buffer target.
2. *FXAA/SMAA*: cheap, blurs thin sticks, no sub-pixel detail.
3. *Progressive accumulation* (Mol*'s "multi-sample on idle"): while the view is still, every frame is a sub-pixel-jittered sample averaged into an accumulation buffer. Converges to supersampled quality, also antialiases silhouettes, shadow-map edges and occlusion.
4. *TAA* with reprojection: antialiases in motion too; more machinery (history rejection, ghosting).

**Shading structure**: forward (light every impostor fragment) vs. deferred (impostors write a G-buffer, one full-screen pass lights each pixel once).

## Decision
- **Deferred**: the impostors write a G-buffer (view-space normal `Rgba16Float`, albedo `Rgba8UnormSrgb`, atom id `R32Uint` kept for picking, `Depth32Float`). One full-screen pass lights it. Overdraw then costs a ray intersection, not lighting; occlusion and silhouettes need the depth and normal buffers anyway.
- **Ambient occlusion by multi-directional shadow maps** (option 3): 64 directions (farthest-point ordered, so any prefix is balanced) at 1024², `Depth16Unorm` (128 MiB; `OcclusionQuality` lowers it). Baked per scene + representation, invalidated by `Scene::generation` (visibility, positions), **a frame's budget of directions at a time** (6 M atom-draws per frame: a 2,400-atom structure bakes all 64 in one frame, 1.2 M atoms about five per frame), so a representation change never stalls the viewport. Cosine-weighted, normal-offset and slope-biased lookups with hardware 2×2 PCF.
- **Key light with cast shadows** (`Lighting::Full`): one 2048² shadow map, re-rendered only when the view changes.
- **Progressive accumulation** for antialiasing (option 3): Halton(2,3) jitter applied as an NDC translation after the projection, so it is the same for perspective and orthographic; `Look::samples` (32 by default, 64 for figures). Any change to the frame's inputs (camera, look, representation, selection, scene generation, occlusion progress) starts over. The first sample is unjittered, which keeps picking exact and golden tests deterministic.
- **Tone mapping: Khronos PBR Neutral**, which leaves base colours below ~0.76 untouched and compresses only highlights: colours in a figure stay the colours chosen.
- **Silhouettes** on the far side of a depth jump (a fraction of the scene's depth, ChimeraX's convention), drawn at the nearer depth so they fog with their object. **Depth cueing** from just in front of the scene's centre to its back.
- **Orthographic camera** for figures; the impostors build their rays from the inverse projection, so one shader serves both projections and the shadow passes.
- **Looks** are presets of the above (`Look::default()` soft, `figure()`, `illustrative()`, `simple()`), changeable without touching the scene.

Not chosen now, kept open: SSAO as a fallback for scenes too large for the shadow maps' resolution (the occlusion detail is about scene diameter / 1024); TAA for antialiasing during motion; ray queries for an offline "ray-traced figure" path once wgpu exposes them broadly.

## Consequences
- Easier: occlusion, shadows and silhouettes are view-independent or screen-space passes that every future representation (cartoon, surfaces) gets for free by writing the same G-buffer. Still views converge to supersampled quality; `OffscreenTarget::render_converged` is the figure export path.
- Harder: `Renderer::draw` and `OffscreenTarget::render` take `&mut` (renderer caches the key shadow; the scene holds its baked sky). Memory: ~128 MiB for the sky maps per scene plus ~40 MiB of G-buffer and accumulation at 1080p.
- In motion each frame is a single sample: edges alias until the camera stops (about half a second at 60 Hz to converge). TAA is the follow-up if this is felt.
- Scenes whose bounds change in-place (trajectories) re-bake every frame they move; at a few thousand atoms that is cheap, at a million it is the incremental bake.
- Golden tests split in two: geometry goldens under `Look::simple()` (stable under lighting changes) and one golden per look. Semantic tests assert what each effect is for (a contact darkens, a key-light shadow falls away from the light, accumulation converges and restarts).

## Roadmap (WS-08, after this ADR)
1. **Layers**: per-subset representation and colour (receptor cartoon + pocket sticks + ligand ball-and-stick; colour by element / chain / secondary structure / B-factor / uniform, ligand carbons distinct); the **shared receptor** for the 500-pose budget; bonds and bond orders from `mold-mol` (double and aromatic bonds drawn).
2. **Cartoon**: secondary structure (DSSP-style H-bond assignment) and a spline ribbon mesh (helices, sheets with arrows, coil tubes) into the same G-buffer.
3. **Molecular surface**: solvent-excluded surface on a grid (distance transform + marching cubes), pocket surface; order-independent transparency.
4. Device-lost recovery in the host; TAA if motion aliasing matters.

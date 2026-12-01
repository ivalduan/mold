# Third-party software

The interaction mode is doing real work here: GPL tools are acceptable only as **subprocesses**, never **linked** into our Apache-2.0 binaries (ADR-0008). Add a row in the same commit that adds the dependency. Licences marked _verify_ came from planning notes and must be checked against the upstream repo before release.

| Component | Used by | Licence | Mode | Status |
|---|---|---|---|---|
| serde, serde_json | graph, jobs, nodes (worker events and `JobSpec` params) | MIT OR Apache-2.0 | linked | in use |
| blake3 | graph (content-hash cache keys), mol (arena cache checksum), nodes (source-file fingerprints), jobs (`uv` worker lock hashes) | CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception | linked | in use |
| GPUI Kit 0.11.0 (`gpui-kit`, feature `gpui-fast`) → GPUI Fast 0.1.19 (`gpui-fast*`), GPUI snapshot `gpui-pre*` =0.3.14, `gpui-base`, `gpui-component` | ui-* , app | Apache-2.0 (verified: crates.io metadata + upstream LICENSE-APACHE in longbridge/gpui-kit and longbridge/gpui-fast) | linked | in use (ui-viewport, Windows only); pinned by ADR-0002 |
| GPUI Kit assets 0.11.0 (`gpui-kit-assets`, GPUI Kit feature `assets`): the 101 default component icons, from Lucide | app | Apache-2.0; the icons ISC (Lucide; `LICENSE-LUCIDE` in the crate; verified: crates.io metadata + the crate's licence files) | linked | in use (app, Windows only): menu check marks and other GPUI Kit icons |
| wgpu 30.0.1 | render, ui-viewport | MIT OR Apache-2.0 (verified: crates.io metadata) | linked | in use (render, ui-viewport); exact pin matches gpui-fast-wgpu |
| DirectX Shader Compiler (`dxcompiler.dll` + `dxil.dll`, Microsoft, official [DirectXShaderCompiler](https://github.com/microsoft/DirectXShaderCompiler/releases) release **v1.9.2609**, `dxc_2026_09_29.zip`, SHA-256 `ad31b1fc…a7e7f1`, pinned in `scripts/demo.ps1`; render needs 1.8.2502 or later) | render (DX12 shader compilation through wgpu's `DynamicDxc`) | **Binaries: Microsoft Software License Terms** (`LICENSE-MS.txt` in the release; verified 2026-11-30). Redistributing them requires pass-through terms protecting Microsoft and an indemnity of Microsoft, and the terms allow Microsoft data collection. The DXC *source* is NCSA/MIT (`LICENSE-LLVM.txt`, `LICENCE-MIT.txt`), but we use the binaries | loaded at run time (a DLL wgpu opens; not linked at build time); **fetched onto the user's machine by `scripts/demo.ps1` from Microsoft, not redistributed by Mold** | in use where found (`MOLD_DXC_PATH`, beside the exe, or the Windows SDK's). The 2026-11-29 plan to *ship* the DLL with the app needs revisiting under these terms before any release that bundles it |
| bytemuck, glam 0.34 | render, ui-viewport | bytemuck: Zlib OR Apache-2.0 OR MIT; glam: MIT OR Apache-2.0 (verified: crates.io metadata) | linked | in use (render, ui-viewport) |
| windows 0.62 (Microsoft windows-rs) | ui-viewport (Windows) | MIT OR Apache-2.0 (verified: crates.io metadata) | linked | in use; must match gpui-fast-windows |
| windows-sys 0.61 (Microsoft windows-rs, raw FFI; features `Win32_System_JobObjects`, `Win32_System_Threading`, `Win32_System_Diagnostics_ToolHelp`, `Win32_Security`) | jobs (Windows only: a Job Object that kills a worker's process tree) | MIT OR Apache-2.0 (verified: crates.io metadata) | linked | in use; already in the lock through other crates |
| libc 0.2 | jobs (Unix only: `killpg` of a worker's process group) | MIT OR Apache-2.0 (verified: crates.io metadata) | linked | in use; already in the lock through other crates |
| pdbtbx 0.12 | mol | MIT (verified: crates.io metadata + upstream LICENSE) | linked | in use |
| polars 0.53 | mol, nodes, ui-panels | MIT (verified: crates.io metadata + upstream LICENSE) | linked | in use (mol, nodes); held below 0.54, which links tokio |
| arrow | nodes, ui-panels | Apache-2.0 (_verify_) | linked | planned |
| kiddo 6.3 (default features off: no rayon) | geom | MIT OR Apache-2.0 (verified: crates.io metadata) | linked | in use |
| toml 1.2 (default features: parse, serde, display) | recipe | MIT OR Apache-2.0 (verified: crates.io metadata + LICENSE-MIT/LICENSE-APACHE in the crate) | linked | in use; already in the tree as a build-dependency of gpui-fast (embed-resource) |
| clap 4.6 (builder API; default features off: no `color`, no `suggestions`, no `derive`) | cli (`mold` argument parsing, `--help`, usage errors) | MIT OR Apache-2.0 (verified: crates.io metadata + LICENSE-MIT and LICENSE-APACHE in clap, clap_builder and clap_lex) | linked | in use; already in the lock through criterion, and the trimmed features add no new crate |
| ureq 3.5 (default features off: `rustls` + `platform-verifier`; no `gzip`, no `json`) → ureq-proto, utf8-zero, base64, log, percent-encoding, http, httparse | nodes (MSA Query: the public ColabFold MSA server) | MIT OR Apache-2.0 (verified: crates.io metadata + LICENSE-MIT and LICENSE-APACHE in ureq, ureq-proto and utf8-zero) | linked | in use; **blocking, no async runtime** — the reason it was chosen over reqwest (ADR-0014). New to the lock: ureq, ureq-proto, utf8-zero, webpki-roots, rustls-platform-verifier (+ its Android-only jni/combine/simd_cesu8, never compiled on our targets). base64, log, percent-encoding, http, httparse, rustls and ring were already in the lock |
| rustls 0.23 → ring 0.17, rustls-webpki, rustls-pki-types, zeroize, subtle | nodes (through ureq: TLS for the MSA server) | rustls: Apache-2.0 OR ISC OR MIT; rustls-webpki: ISC; rustls-pki-types: MIT OR Apache-2.0; ring: Apache-2.0 AND ISC; zeroize, subtle: MIT OR Apache-2.0 (verified: crates.io metadata) | linked | in use; already in the lock. No OpenSSL and no C toolchain requirement |
| rustls-platform-verifier 0.7 | nodes (through ureq: verify the MSA endpoint against the **OS** trust store, so an in-house CA works) | MIT OR Apache-2.0 (verified: crates.io metadata + LICENSE-MIT/LICENSE-APACHE in the crate) | linked | in use |
| webpki-roots 1.0 (Mozilla CA root store, as data) | nodes (through ureq's `rustls` feature: the fallback root set behind the platform verifier) | CDLA-Permissive-2.0 (verified: crates.io metadata + LICENSE in the crate) — a **data** licence, permissive, no attribution in binaries required | linked (data) | in use |
| flate2 1.1 (default features off: `rust_backend`, i.e. miniz_oxide; no C zlib) → miniz_oxide, crc32fast | nodes (the ColabFold MSA server answers with a gzipped tar) | flate2, crc32fast: MIT OR Apache-2.0; miniz_oxide: MIT OR Zlib OR Apache-2.0 (verified: crates.io metadata + the crates' own LICENSE files) | linked | in use; already in the lock |
| proptest 1.12 | geom (dev-dependency) | MIT OR Apache-2.0 (verified: crates.io metadata) | linked into tests only | in use |
| criterion 0.8 (default features off: no rayon, no plotters) | geom, mol, render (dev-dependency) | Apache-2.0 OR MIT (verified: crates.io metadata) | linked into benches only | in use |
| RDKit 2026.9.2 (PyPI wheel `rdkit`) → numpy, pillow | `workers/rdkit` | RDKit BSD-3-Clause; numpy BSD-3-Clause; pillow MIT-CMU (_verify_ against the wheels) | subprocess: installed by Mold into a `uv` environment on the user's machine (`mold workers sync rdkit`); redistributed only in the offline bundle | in use (ADR-0015); pinned in `workers/rdkit/uv.lock` |
| pytest | `workers/rdkit` (dev group: tests only, never installed by Mold) | MIT | neither: test tooling | in use |
| uv (Astral) **0.13.7** (official release zips `uv-{x86_64,aarch64}-pc-windows-msvc.zip`, SHA-256 pinned in `scripts/demo.ps1`) | app, cli (install `uv` worker environments) | MIT OR Apache-2.0 (_verify_) | subprocess. **Fetched onto the user's machine by `scripts/demo.ps1`** from Astral's GitHub and put beside `mold.exe`, not redistributed; a release will ship the binary beside the Mold executable | in use by the demo (ADR-0015); shipping planned |
| CPython (python-build-standalone) | `uv` worker environments | PSF-2.0 plus bundled components (_verify_) | subprocess: installed by uv on the user's machine (`mold workers sync`, the app's install, `scripts/demo.ps1`); redistributed only in the offline bundle | in use (ADR-0015) |
| rdkit-sys → RDKit | chem (feature `rdkit`) | MIT (crate), BSD-3-Clause (RDKit) | linked (FFI) | **not adopted** (ADR-0015: no Windows support; our own `cxx` bridge if in-process RDKit is ever needed) |
| gpui-flow (pacifio/gpui-flow @ `cfa5787`), edge geometry only (`src/edges/bezier.rs`, a port of xyflow's `getBezierPath`) | ui-graph | MIT (verified: upstream `LICENSE`, kept in `crates/ui-graph/src/vendor/gpui_flow/`) | vendored snippet (one function, compiled in; upstream not tracked) | in use; ADR-0004 (accepted: our own canvas) |
| gpui-plot | ui-panels | _verify_ | linked | candidate |
| Boltz-2 | workers/boltz2 | MIT | subprocess | planned |
| AutoDock Vina | workers/vina | Apache-2.0 | subprocess | planned |
| OpenMM | worker (optional) | MIT / LGPL (_verify_) | subprocess | optional |
| gnina | not used | GPL | subprocess only, if ever | excluded from v0.1 |
| ColabFold MSA server (`https://api.colabfold.com`, MMseqs2 server; Mirdita et al., Bioinformatics 2019) | nodes (MSA Query, provider `colabfold`) | network service (MMseqs2 is MIT; the hosted service has its own terms) | remote call, **serial and rate-limited, never fanned out** | in use; sends the query sequence off-box, so a headless run refuses it without `mold run --allow-network` (ADR-0014) |
| PoseBusters 0.6.5, RDKit, gemmi | `fixtures/scripts` only | BSD-3-Clause / BSD-3-Clause / MPL-2.0 | neither: offline fixture tooling, run via `uv` | in use (WS-13); not linked, not shipped, not in CI |
| PLIP 3.0.1, Open Babel (`openbabel-wheel` 3.1.1.23) | `fixtures/scripts/make_plip_reference.py` only (produces `fixtures/plip/reference.csv` for geom's contact cross-check) | GPL-2.0-only (verified: PyPI metadata `License-Expression`) / GPL-2.0 | offline, reference data only: run once via `uv`; never linked, shipped or run in CI (ADR-0008) | in use (WS-03) |

## Redistributed data

Not software, but shipped in this repo and licensed separately. Per-dataset
source, query and attribution are in [adr/0007-benchmark-target.md](adr/0007-benchmark-target.md)
and the `README.md` beside each dataset.

| Dataset | Where | Licence | Attribution required |
|---|---|---|---|
| PDB entries (1M17, 4G5J, 1EJG, 4WKQ), derived receptor/reference/pose files | `fixtures/structures`, `fixtures/egfr`, `fixtures/posebusters/inputs` | CC0 1.0 (wwPDB) | no |
| EGFR 4-anilinoquinazoline series (`ligands.smi`) | `fixtures/egfr` | CC BY-SA 3.0 | **yes**: PubChem (NIH/NLM/NCBI) and ChEMBL (EMBL-EBI) |

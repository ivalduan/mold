# Architecture decision records

One numbered file per fork in the road. Copy [0000-template.md](0000-template.md). Status: `Proposed` → `Accepted` (or `Rejected` / `Superseded by NNNN`). Never rewrite an accepted ADR; supersede it.

| # | Decision | Status | Owner |
|---|---|---|---|
| [0001](0001-record-architecture-decisions.md) | Record architecture decisions | Accepted | n/a |
| [0002](0002-gpui-lineage.md) | GPUI lineage to pin | Accepted | WS-00 |
| [0003](0003-viewport-path.md) | Viewport path | Accepted (W1 gate passed) | WS-00 |
| [0004](0004-node-canvas-base.md) | Node canvas base: fork, don't depend | Proposed | WS-09 |
| [0005](0005-worker-host.md) | Worker host: WSL2 first, then SSH | Accepted | WS-05 |
| [0006](0006-rdkit-build.md) | RDKit via rdkit-sys, feature-gated | Superseded by 0015 | WS-02 |
| [0007](0007-benchmark-target.md) | Benchmark target and ligand series | Proposed | WS-13 |
| [0008](0008-process-boundary-licensing.md) | Solvers are subprocesses; licence boundary | Accepted | n/a |
| [0009](0009-execution-flavours.md) | Execution flavours: in-process, subprocess, external | **Proposed (open)** | WS-05 |
| [0010](0010-work-item-graph.md) | Work-item graph model (PDG-style) | Accepted | WS-04 |
| [0011](0011-loaders-and-parallel-transforms.md) | Loaders as job items; parallel data transforms | Proposed (deferred) | n/a |
| [0012](0012-fixture-data-storage.md) | Fixture data in Git; no Git LFS | Accepted | n/a |
| [0013](0013-render-pipeline.md) | Render pipeline: deferred, baked multi-directional occlusion, progressive accumulation | Accepted | WS-08 |
| [0014](0014-msa-provider-and-consent.md) | MSA providers, and consent before a sequence leaves the machine | Accepted | WS-07 |
| [0015](0015-python-workers.md) | RDKit as the first Python worker; app-managed worker environments | Accepted | WS-12, WS-05, WS-07 |

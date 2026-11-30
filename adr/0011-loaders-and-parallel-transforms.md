# 0011. Loaders as job items, and parallel data transforms

- Status: **Proposed (deferred, revisit after v0.1 core lands)**
- Date: 2026-11-24; **amended 2026-11-30** (what has changed, and the product owner's note below)
- Related: ADR-0009 (execution flavours), ADR-0010 (work-item graph), ADR-0014 (the MSA provider's blocking HTTP client)

## Context
The first `mol` PR (#2) put the PDB/mmCIF importers and the Polars pose table inside `mold-mol`. Importers and data engines are naturally parallel, and they bring their own concurrency:
- `pdbtbx` and Polars (`rayon`) use internal thread pools.
- `polars-core` 0.54+ always links `tokio` (rt-multi-thread). PR #2 holds Polars at 0.53 to keep the current "domain core: no async runtime" rule.

The current design treats `mol` as a passive data crate and assumes the graph's executor owns all concurrency. That stops holding once loaders and transforms parallelise themselves.

### What has changed since 2026-11-24

Two of the things this ADR speculated about have since shipped, which narrows the question:

- **A work item already declares its occupancy.** `Processor::needs` → `Needs { slots, gpus, mem_gb }` landed with the ADR-0009 contract change (#19), and both executors honour it: the local one (#22) and the SSH one (#25) start an item only when it fits the profile's free slots and GPUs. So the mechanism this ADR asked for in question 2 **exists**; what is missing is permission to use it for this purpose, and guidance on what a parallel node should declare.
- **The "no async runtime" rule has now cost something concrete.** The MSA Query node (#34) needed an HTTP client, and `reqwest` — with every other mainstream Rust client — is built on `tokio`. It was given `ureq` (blocking) instead. That worked and is a good fit, but it was a constraint doing the choosing, and the next provider (a private endpoint, a no-retention service, a streaming API) may not have a blocking option worth using.

### The product owner's note (2026-11-30)

> The assumption that nodes or domain code cannot execute asynchronous code feels too limiting. If a node needs networking, or wraps an implementation that is already parallelised, it should be able to run — as long as it communicates the correct number of parallelism slots it needs when it executes in-process or locally.

That reframes the rule. The real goal was never "no threads and no async"; it was **no uncontrolled concurrency** — nothing that oversubscribes the machine behind the scheduler's back, and nothing that drags a runtime into the hot interactive path (arena, geometry, render) where it buys nothing. A node that declares `slots = N` and then uses N threads is not violating that goal; it is exactly how the scheduler is meant to be told. The open question is therefore narrower than "may domain code be async": it is **where a runtime may be linked, who starts it, and what a node must declare in exchange.**

## Direction to evaluate
- **Loaders and importers as independent crates**, outside the domain core, each wrapped as a work-item processor (ADR-0010). The core keeps the arena and the read API; I/O moves to the edge.
- **Occupancy declared by the loader.** A work item states how many slots it uses (cf. Houdini "Slots per Work Item"), and the scheduler accounts for it. A single-threaded loader takes 1 slot; a parallel one (rayon, Polars) takes N, or "all". This avoids oversubscription when the executor runs many items at once, each with its own internal pool.
- **Efficient data transforms**: Polars/Arrow-native transforms over the pose table, run as items, without copying between nodes. Ties into how `Value` payloads are passed (zero-copy `Arc`) and the per-`PortType` codecs needed for subprocess/external execution.
- **Revisit the "no async runtime" rule**: keep it for the hot interactive core (arena, geometry, render), but allow it in loader crates if their dependencies need it. That would also let Polars move past 0.53.
- **Let a node be concurrent if it declares what it occupies** (the product owner's note above). A node that needs networking, or that wraps an already-parallel implementation, runs in-process or on the local executor having declared its `Needs`; the scheduler then does not oversubscribe. Points to settle: whether a runtime is started per node or shared and owned by the host; what `slots` means for a node that is I/O-bound rather than CPU-bound (an MSA query occupies a slot while waiting on a server, which is wasteful if slots are CPUs); and whether `check-layering.sh` enforces the boundary by crate, by band, or not at all.

## Questions
1. Which crates split out: `mol-io` (PDB/mmCIF), `chem` I/O (SMILES/SDF), table I/O?
2. ~~How a processor declares occupancy, and how in-process, subprocess and external executors honour it (ADR-0009 Q5).~~ **Answered**: `Processor::needs` → `Needs { slots, gpus, mem_gb }` (#19), honoured by the local (#22) and SSH (#25) executors. What remains is whether a *node* may use that budget for its own concurrency, and what an I/O-bound node should declare.
3. Do we share one global thread pool (configure rayon/Polars to use it) or cap each library's pool per item?
4. Which crates may link an async runtime, and how the layering check enforces the boundary.

## Decision
_Deferred. For now, `mold-mol` keeps its importers and Polars stays below 0.54, and no crate below the UI band links an async runtime._

**Revisit trigger (2026-11-30):** take this up when any of these happens, rather than on a date — a provider or engine we want has no usable blocking API; a node's own parallelism would measurably beat per-item parallelism; or we want Polars past 0.53. The product owner's note above is the starting position: the rule should constrain *uncontrolled* concurrency, not concurrency as such.

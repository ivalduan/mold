# 0014. MSA providers, and consent before a sequence leaves the machine

- Status: **Accepted** (2026-11-30). The two consent choices are the product owner's (marked **PO** below); the rest are defaults proposed with them and open to amendment in review.
- Date: 2026-11-30
- Deciders: product owner
- Workstream: WS-07 nodes (the node and the provider trait), WS-06 cli (the flag and the announcement)

## Context

Co-folding wants a multiple sequence alignment, and retrieving one is the single
step in the v0.1 node set that is server-shaped: the ColabFold databases are
≈940 GB on disk and an interactive MMseqs2 search wants 768 GB–1 TB of RAM
(`docs/architecture.md#msa`). Almost nobody runs that locally, so v0.1 queries the
**public ColabFold MSA server** — and that means the one thing Mold promises never to
do by accident: a receptor sequence leaves the user's network.

Already decided, in `docs/architecture.md#msa`, and unchanged here:

- MSA retrieval is **its own node**, cached on the receptor sequence hash. One target ×
  500 ligands is one MSA.
- An `MsaProvider` trait **from the first commit**, with later providers in mind: a
  private endpoint, a self-hosted MMseqs2, a no-retention service.
- `.a3m` import is always available and makes no network call.
- The node says where the sequence is going **before** it sends it, and the recipe
  records which provider answered.

What was open is the part the architecture document could not answer, because it is a
product decision rather than an engineering one: **what happens in a headless run**.
`mold run` has no UI to ask in and often no terminal to read. The forces:

| | |
|---|---|
| Product principle #4 | "Proprietary structures never have to leave the user's network. Anything that sends data out says so in the UI first." A sequence *is* the structure's primary data |
| Who writes a recipe | A recipe is text that travels: Git, a colleague, a CI job. Whoever runs it is not whoever wrote it |
| Who presses the button | In a headless run, nobody. A cron job cannot consent |
| What a mistake costs | Irreversible. A sequence posted to a public server cannot be recalled, and in a pharma setting that is a disclosure, not an inconvenience |
| What the fix costs | Nearly nothing: one flag, or one `.a3m` file |

A fifth force came from the cost of a query: a deep MSA takes minutes of somebody
else's compute, and clearing a derived-data cache must not silently buy it again.

## Options

### Who may consent, in a headless run
1. **A field in the recipe** (`[recipe] allow_network = true`, or a parameter on the
   node). Replays reproducibly with no extra argument. But consent then travels with
   the file: a recipe from a colleague, a template, or anything a CI job checked out
   could send a proprietary sequence out with nobody having agreed to it. That is
   precisely the failure the principle exists to prevent.
2. **A CLI flag** (`mold run --allow-network`). Consent is an act of the person or the
   system running the command, which is where the authority actually is. The cost is
   one argument per run, and a CI pipeline that wants it has to say so in its own
   configuration — where a reviewer sees it.
3. **An environment variable** (`MOLD_ALLOW_NETWORK=1`). Convenient, and exactly as
   invisible as option 1 in the place that matters: it is set once, far from the run,
   and inherited silently.
4. **Interactive confirmation.** Not available: no UI, and often no tty.

### Where a fetched `.a3m` lives
1. **Beside the recipe**, keyed by the sequence hash.
2. Inside the run directory, with the item cache. One place for everything derived —
   but then `rm -rf .mold-cache` re-queries a public server, which is the one cache
   miss that has a cost outside this machine.
3. A shared user-level cache (`~/.mold/msa/`). Reuse across projects, at the price of
   mixing one client's target with another's in a directory nobody reviews, and of a
   file that outlives the project it was fetched for.

## Decision

### 1. The `MsaProvider` trait, and two implementations (default)

```rust
pub trait MsaProvider: Debug + Send + Sync {
    fn id(&self) -> &str;                                   // what a recipe names
    fn endpoint(&self, params: &Params) -> Option<String>;  // Some = the sequence leaves
    fn fingerprint(&self, params: &Params) -> Vec<u8>;      // into the node's cache key
    fn params(&self) -> Vec<ParamSpec>;                     // the provider's own knobs
    fn cacheable(&self, params: &Params) -> bool;           // worth a file beside the recipe
    fn fetch(&self, request: &MsaRequest<'_>) -> Result<Msa, MsaError>;
}
```

Two rules a provider must keep: it is called **once per sequence, serially, and never
fans out**; and `endpoint` returns `Some` whenever `fetch` could send any part of the
sequence off the machine, because the consent gate reads exactly that method.

v0.1 ships:

| Provider | `endpoint` | What it does |
|---|---|---|
| `a3m` | `None` | reads a local `.a3m`/FASTA file (`path`). **Always available, never touches the network**, needs no consent. The path CI and an air-gapped machine take |
| `colabfold` | `Some` | `POST /ticket/msa`, poll `GET /ticket/<id>`, `GET /result/download/<id>`, against `endpoint` (default `https://api.colabfold.com`). Serial and rate-limited: `RATELIMIT` is retried with a back-off, never worked around |

`params()` is what keeps a third provider out of the node: a private endpoint, a
self-hosted MMseqs2 or a no-retention service declares its own parameters, and the node
declares the union of them. The node's own parameters are `provider` and `verify_query`.
Nothing in the recipe format changes — a provider is a string.

**`endpoint` is a parameter, not a constant.** That is what makes a mirror or a
self-hosted MMseqs2 a configuration change rather than a code change, what lets the
tests point the provider at a local listener, and — because every parameter is in the
cache key — what makes moving to another database re-cook.

### 2. The MSA node runs on the controller, and cannot do otherwise (default)

`MsaQuery` implements `Processor::cook` and **no command path**, so `prepare` returns
`None` and `mold-jobs` cooks its item in the controller process whatever executor the
recipe names (`crates/jobs/src/sched.rs`: `None => job.cook_here(handle)`, with a
`NativeItemsCookInApp` notice; ADR-0009 §2). This is enforcement by construction rather
than by a check: sending the sequence to a worker host *as well* would mean it leaves
twice, and there is no code path that does it. The test asserts the observable half —
the executor's notice — rather than the absence of code.

### 3. Headless runs refuse a network provider unless explicitly allowed (**PO**, 2026-11-30)

**Option 2: a CLI flag, and no recipe field.** `mold run` whose recipe names a provider
with an endpoint **fails before sending anything** unless `--allow-network` is on the
command line. Rejected with them: a recipe field (option 1) and an environment variable
(option 3), for the same reason — a recipe and an exported variable both travel, and
consent must not. The recipe *names the provider*; that is the request. The flag is the
grant, and it is granted by whoever runs the command.

| | |
|---|---|
| **Default** | refuse. CI, a cron job and a recipe someone else wrote all behave the same way: nothing leaves |
| **The error** | names the provider and the endpoint, says **nothing was sent**, and gives both ways forward: `--allow-network`, or `provider = "a3m"` with a `path` |
| **Exit code** | `6`, its own code, so a script can tell "this needs permission" from "this recipe is wrong" (3) and "this machine is wrong" (4) |
| **When allowed** | the provider and the endpoint are announced on **stderr before the first request**, whatever the verbosity, following what `crates/cli` already does for a remote SSH executor (ADR-0009 §4) |
| **`mold check`** | reports that a recipe *would* need permission, with the provider and the endpoint, and sends nothing. It stays exit 0: the recipe is valid, it just needs a flag to run |
| **Enforced where** | in the **node**, not only in the CLI, so the app and any other host get the same refusal. The CLI's own check exists to fail early, with a good message and the right exit code, before a single item is scheduled |

The `.a3m` import provider needs no consent, because it makes no request.

### 4. A fetched `.a3m` is cached beside the recipe, keyed by the sequence hash (**PO**, 2026-11-30)

**Option 1.** `<recipe dir>/.mold-msa/<provider>/<sequence hash>.<provider revision>.a3m`,
a per-project directory beside the recipe — not the run directory (option 2) and not a
shared user-level cache (option 3).

- The **sequence hash** is the key, as the architecture says: 128 bits of BLAKE3 over
  the canonicalised sequence. A second graph, or a second receptor file with the same
  sequence, reuses the alignment and asks no server.
- The **provider revision** — eight hex characters of `MsaProvider::fingerprint` — says
  *which database* answered, so repointing `endpoint` at another server cannot be
  served the old server's answer.
- It is **not** the run directory, so clearing the item cache does not buy a public
  server's compute again. That is the whole point of a second cache.
- It is **not** user-level, so one client's target never lands in a directory shared
  with another's, and the file dies with the project.
- A **cache hit needs no consent**, because it needs no request.
- Only a provider that `cacheable()` — in practice, one that cost a round trip — writes
  a file. Importing a local `.a3m` does not copy it.

The two caches do different jobs and that is deliberate: the **item** cache (`graph`'s)
holds the parsed `Msa` and is keyed by everything that could change the answer; the
**`.a3m` file** cache is keyed by the sequence alone and exists to protect somebody
else's compute.

### 5. The provider is in the cache key; the consent is not (default)

A different provider, or the same provider against a different database, is a different
alignment, so it must re-cook the MSA node **and everything downstream**. In the key:
the `provider` parameter, every other parameter (`path`, `endpoint`, `mode`,
`verify_query`), `MsaProvider::fingerprint` (the imported file's bytes; the resolved
endpoint) and the upstream `Sequence` item's key. Not in the key: the `--allow-network`
flag, the `.a3m` file cache and the executor — none of them changes the answer, and a
run that is allowed must hit the cache a refused run would have filled.

### 6. Co-fold's `Msa` input is optional (default)

Co-fold declares the port with `NodeSpec::optional_broadcast_input` (graph #33), so a
graph with no MSA node still cooks, with the keys it had before the port existed, and a
recipe without the port is unchanged. Connecting MSA Query re-cooks co-fold and its
dependants and nothing else; disconnecting it returns to the earlier keys, which are
still cache hits.

### 7. The alignment must be about the node's own sequence (default)

The node refuses an alignment whose query row is not its `Sequence` input
(`verify_query`, default `true`), naming the first difference. Importing a colleague's
`.a3m` for the wrong construct, or keeping one after the receptor changed, is otherwise
a silent and expensive mistake. `verify_query = false` is there for the deliberate case.

### 8. `ureq` for the transport; no async runtime (default)

No crate below the UI band may link an async runtime — the rule that already holds
polars below 0.54 — which rules out `reqwest` and every other mainstream Rust client.
`ureq` 3.5 is blocking by construction (required dependencies: base64, log,
percent-encoding, http/httparse, ureq-proto; no executor, no futures). TLS is rustls
with the **platform verifier**, so an in-house CA works — a private endpoint on a
company network is §1's whole point, and bundled Mozilla roots alone would refuse it —
and rustls rather than native-tls, because native-tls means finding OpenSSL on Linux.
`flate2` (rust_backend, no C zlib) inflates the server's gzipped tar; the tar itself is
40 lines, because the `tar` crate would bring filetime and xattr for file-system
features nothing here uses. Costs and licences: `THIRD_PARTY.md`.

### 9. Deferred (defaults)

- **Pairing mode** (`/ticket/pair`) for multimer MSAs: the node sends one query; a
  complex needs per-chain alignments paired, which is a second provider method and a
  second node parameter. Nothing about this ADR prevents it.
- **A no-retention or private provider.** Specified by §1, not written: there is no
  endpoint to write it against yet.
- **A self-hosted MMseqs2** as a *worker* rather than an HTTP service. The trait is the
  seam; a provider that shells out to a local MMseqs2 has `endpoint() == None` and needs
  no consent, which is the shape a site with the databases wants.
- **A cache the user can share deliberately** (a site-level `.a3m` store). Option 3 was
  rejected as a default, not as a possibility; it needs a decision about who may read it.
- **Showing the alignment.** "Every intermediate is visible" (principle #3) is served
  today by the `.a3m` file and the `depth` attribute; an alignment viewer is UI work.
- **Telling the user how deep an alignment needs to be.** Three sequences co-fold worse
  than three thousand, and nothing warns about it yet.

## Consequences

- **A proprietary sequence does not leave by default, from any host.** The gate is in
  the node, so the app, the CLI and any future host inherit it; a new provider is
  gated by implementing one method honestly.
- **The offline path is the tested path.** `.a3m` import is what CI exercises end to
  end, through a graph, into co-fold, against a committed 1.2 KB fixture
  (`fixtures/egfr/receptor.a3m`, ADR-0012). The network provider is tested against a
  local listener; what only the real server can prove is that it still speaks this API.
- **A new exit code**, 6, and a new flag, `--allow-network`. Both are in
  `crates/cli/CLAUDE.md`; a script that treated every non-zero code as "failed" is
  unaffected.
- **`.mold-msa/` joins `.mold-cache/` in `.gitignore`.** An alignment is derived data
  with provenance, not a source file; a user who wants it committed can copy it and
  point `provider = "a3m"` at it, which is also the migration path off the public
  server.
- **The recipe records `provider` and `endpoint`** per MSA node that ran
  (`[provenance.<id>]`, `mold run --save-provenance`), so a result that came from a
  public server can be told from one that came from an in-house alignment, afterwards.
- **One target × 500 ligands stays one MSA**, now across runs as well as within one:
  the node generates one item per sequence, and the `.a3m` cache is keyed by the
  sequence hash.
- Anyone adding a provider has to answer one question honestly — does `fetch` send the
  sequence anywhere — and the answer is a method, in a review diff. If a provider ever
  lies about it, product principle #4 is defeated for that provider; there is no
  sandbox underneath, and this ADR does not pretend otherwise.

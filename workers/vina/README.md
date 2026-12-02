# vina worker (WS-12)

**AutoDock Vina behind the [worker protocol](../../docs/worker-protocol.md): Mold's
first real co-fold/dock worker.** Before it, every pose Mold had ever shown came from
`mock-cofold`. Vina is here first rather than Boltz-2 because it is CPU-only and runs
natively on Windows, so it needs no provisioned WSL2 distro and no GPU.

It is driven by the built-in **`cofold` node** with `worker = "vina"`, not by a
manifest-declared node: `PoseSet` is not a declared node's port type in protocol 1,
because poses stream through `pose` events. So this worker has no `[[node]]` block, and
it works with the co-fold node's spec exactly as that node sends it today.

| | |
|---|---|
| In | `ligands` (one SD record), `receptor` (mmCIF), `msa` (ignored — a docking program has no use for an alignment) |
| Params used | `samples` → `--num_modes`, `seed` → `--seed`, `pocket` → the box centre |
| Out | one `pose` event per mode, each with its own mmCIF in the run directory |
| Scores | `affinity_kcal`, `vina_rmsd_lb`, `vina_rmsd_ub` |
| Needs | no GPU, no network, ~4 CPU threads |

## Install

```sh
mold workers sync vina                                   # Python side: meeko, RDKit, gemmi, scipy, numpy
uv run --project workers/vina python workers/vina/fetch-vina.py   # Vina itself, once
mold run workers/vina/examples/redock_gefitinib.toml
```

**Two steps, because Vina is not a Python package here.** `mold workers sync vina`
installs the locked `uv` environment (ADR-0015) — wheels and a managed CPython from
pypi.org, and it sends no structure data. That environment carries only the Python
side. Vina itself is the upstream project's own executable, run as a child process:

- the `vina` **PyPI package cannot be used**. It is an sdist-only SWIG binding that
  needs Boost headers at build time, and it publishes wheels for Linux x86_64 only
  (manylinux + musllinux, cp38–cp312). On Windows `uv sync` falls back to the sdist and
  the build fails with `ValueError: Boost library location was not found! Directories
  searched: conda env, /usr/local/include and /usr/include` — its `setup.py` only knows
  the Unix layout, the same class of defect [ADR-0015](../../adr/0015-python-workers.md)
  found in `rdkit-sys`. Verified on this machine, 2026-12-02.
- Vina is **Apache-2.0**, so linking it would have been allowed. This is a build
  decision, not a licence one — unlike gnina, which is GPL and must stay a subprocess
  ([ADR-0008](../../adr/0008-process-boundary-licensing.md)).

`fetch-vina.py` downloads the right asset of **v1.2.7** for this platform into
git-ignored `bin/`, checking it against a pinned SHA-256 (all six platform assets are
pinned in the script). Nothing binary is committed and Mold redistributes nothing. The
worker looks for the executable in three places, in order:

1. `$MOLD_VINA` — a full path;
2. `workers/vina/bin/vina.exe` (Windows) or `bin/vina`, where `fetch-vina.py` puts it;
3. `vina` / `vina.exe` on `PATH`.

A worker that cannot find it **fails its item** with a message naming all three and the
download URL. It never downloads anything itself.

## What it prepares

Mold has **no Prepare Receptor node in v0.1**, so this worker prepares both sides
itself, with [meeko](https://github.com/forlilab/meeko) — the reference implementation
for AutoDock input. The run directory keeps every intermediate
(`vina/receptor.pdbqt`, `vina/ligand.pdbqt`, `vina/docked.pdbqt`), so all of it is
inspectable after the fact.

**The receptor** (`receptor.cif` → `vina/receptor.pdbqt`):

- gemmi reads the mmCIF, drops waters and any hydrogens in the file;
- meeko builds the **rigid** receptor: one residue template per residue, explicit polar
  hydrogens, Gasteiger charges, AutoDock atom types (`A` aromatic carbon, `NA`/`OA`
  acceptors, `HD` donor hydrogens, `SA` sulfur). No flexible side chains in v0.1.
  Charges do not reach Vina's default `vina` scoring function, which is typed-atom
  only; they are there for `ad4`;
- **alternate locations: altloc A, always**, so the rigid receptor is one
  self-consistent conformer and does not depend on occupancies;
- **residues the crystal models incompletely** — a disordered side chain with atoms
  missing — are dropped, as meeko does. Every one is named in a `warn` event, and the
  ones that reach into the docking box are named again, separately, so the compromise
  is on the record rather than silent. On `fixtures/egfr/receptor.cif` that is 16 of
  297 residues, two of which (Lys716, Ser720) reach into the box; none is one of the 22
  pocket residues;
- **a residue meeko has no template for at all**, inside the box, **fails the job**.
  A whole component missing from the pocket is a different docking problem from the one
  the recipe asked for.

**Nothing in the preparation touches the network**, and that is load-bearing. meeko
resolves a residue it has no template for by downloading that component's definition
from `files.rcsb.org`, and our own benchmark target triggers it: 4WKQ deposits EGFR's
Cys797 as the modified residue `CSX`, and 797 lines the pocket. A docking run that
phones out is against principle 4 — a proprietary receptor must never have to leave the
user's network — so an unknown-by-name residue is handed to meeko as "delete this one"
*before* it can look, and meeko's own `CSX` template is committed under
[`templates/`](templates/). `test_the_receptor_preps_with_csx_797_and_never_asks_the_network`
blocks `fetch_from_pdb`, `urlopen` and `socket.socket` and then prepares the fixture, so
removing the guard fails a test rather than quietly starting to make HTTP requests.

**The ligand** (`ligands.sdf` → `vina/ligand.pdbqt`): RDKit reads the one SD record,
adds hydrogens if they are implicit (meeko needs them explicit), and meeko writes the
torsion tree. Nonpolar hydrogens are merged, as AutoDock expects; they come back when
the poses are read, because the co-fold node refuses a pose whose atoms are not the
input ligand's, in the input's order.

## Where it docks

The same three cases as `mock-cofold`, because where the site is is a question about
the job and not about the engine:

1. the **`pocket` param** — `[x, y, z]` in the receptor's frame — is the box centre;
2. no `pocket`, but the ligand already **touches the receptor** (a heavy atom within
   4.5 Å, the same cutoff the mock uses) → its own centroid, which is a crystal pose
   being redocked;
3. no `pocket` and the ligand nowhere near the receptor → **the job fails**, naming
   `pocket`. A ligand embedded from SMILES sits at the origin, and a box around the
   whole protein is not a useful default.

The box is a **22.5 Å cube** (AutoDock's own 60 points × 0.375 Å), grown to the
ligand's longest span + 8 Å when that is bigger, so the search is never silently
truncated.

## The scores, and why none of them is `affinity_pred`

| key | |
|---|---|
| `affinity_kcal` | Vina's score: **kcal/mol, negative, lower binds tighter** |
| `vina_rmsd_lb`, `vina_rmsd_ub` | the "dist from best mode" pair Vina prints, in Å; 0 for the best mode by construction |

`affinity_kcal` is an **uncalibrated empirical docking score**. It ranks poses of one
ligand well, compares ligands only roughly, and is not a prediction of affinity.

The pose table's **`affinity_pred` is a pIC50** — −log10(IC50 in molar), *higher* binds
tighter (product owner, 2026-12-02), so that every numeric quality column of the table
reads the same way as `plddt`, `iptm` and `binder_prob`. Vina's number is the opposite
in both sense and meaning, so **this worker writes nothing into `affinity_pred`**:
putting a kcal/mol docking score there would present it as an affinity prediction.
Vina likewise produces no `plddt`, `iptm` or `binder_prob` at all — those are
co-folding confidences, and a docking program has none.

The protocol says score keys should use pose-table column names *where they mean the
same thing*, and these do not. `affinity_kcal` is being added to
`mold_mol::pose_columns` in its own contract PR; **the pose table ignores a score key
outside its contract**, so until that lands these numbers reach `events.ndjson` and the
run directory but not the UI, and a Vina pose plots as "no value" on an
affinity-vs-confidence scatter that defaults to `affinity_pred` vs `iptm`.

## Defaults the node cannot carry

The co-fold node sends `samples`, `seed` and `pocket` and nothing else, so everything
else Vina needs has a default here. These are the ones that should become node
parameters (WS-07):

| | default | |
|---|---|---|
| exhaustiveness | 8 | Vina's own default. The one knob worth exposing: it trades wall clock against search quality nearly linearly |
| box size | 22.5 Å cube | grown for a large ligand, as above. A site bigger than one pocket needs this |
| `--cpu` | 4, or `$MOLD_VINA_CPU` | **deliberately not the machine's core count**: a recipe's result must not depend on the hardware. Vina 1.2.7 turned out to be seed-deterministic independently of the thread count — `--cpu 1` and `--cpu 4` gave byte-identical output for the fixture at seed 42 — but that is an observation about one build, not a promise |
| scoring function | `vina` | `ad4` and `vinardo` exist and would need the charges this worker already writes |
| flexible side chains | none | the rigid receptor only |

## What it costs

Measured on the development box (16 logical cores, `--cpu 4`), docking five ligands
spanning the fixture series' size range (17 to 44 heavy atoms) into
`fixtures/egfr/receptor.cif`, `samples = 5`:

| exhaustiveness | mean search | range |
|---|---|---|
| 2 | 14.2 s | 2.6 – 45.4 s |
| 4 | 12.2 s | 1.7 – 36.9 s |
| 8 (the default) | 20.0 s | 2.9 – 63.7 s |

Plus a **fixed ~5.5 s per item**: 3.5–4 s of Python start-up and `import meeko`/`rdkit`,
and 1.8 s of meeko receptor preparation. Ligand preparation is 0.02 s; Vina's grid is
inside the search times above.

Two things worth knowing from those numbers:

- **wall clock tracks the ligand's rotatable bonds far more than exhaustiveness.** The
  44-heavy-atom ligand takes 13 to 25 times as long as the 17-atom one at every setting.
- **below `--cpu`, exhaustiveness is nearly free.** Vina spreads `exhaustiveness`
  independent searches over `--cpu` threads, so at `--cpu 4` exhaustiveness 2 and 4 cost
  the same wall clock and 4 searches the pocket better. **Exhaustiveness 4 is the better
  default at `--cpu 4`**; the worker keeps Vina's own 8 because the number that ships
  should be Vina's until a node parameter makes it a choice.

### End to end, through the graph

SMILES → `smiles_to_ligands` → `prepare_ligands` → `split_ligands` →
`cofold (worker = "vina")` → `pose_gate`, on the fixture series' first 14 ligands
(17–29 heavy atoms, mean 22), `samples = 5`, `mold run --jobs 4`:

| | |
|---|---|
| wall clock | **44.4 s** for 46 items, 70 poses |
| per dock item | 6.5 s min, 10.5 s median, 19.7 s max; 147.6 s of work in all |
| slot efficiency | 147.6 s of work in 44.4 s on 4 slots = **3.3×**, i.e. 83% |
| `affinity_kcal` | −8.60 to −6.35, mean −7.37 |
| pose gate | **70 of 70 pass**, `clash_count` 0 for every pose |

**A real docking program passes the pose gate.** `mock-cofold` passes 184 of 300,
because it draws 35% of its poses deliberately sloppily; Vina is minimising an energy
with a steric term, so it does not hand back a pose that clashes or has a stretched
bond. Worth saying plainly: the gate earns its keep against a bad *prediction* or a
broken worker, not against a bad dock, and a demo whose gate column is a mix is showing
the mock's sloppiness rather than anything about docking.

So the whole 395-ligand fixture is **not** something Vina does inside the demo's
"fresh clone to running demo in under 10 minutes". The 14 above are the small end of
the series; across its full 17–44 heavy-atom range the per-item cost is more like
15–20 s, and four items at a time is all 16 cores will take at `--cpu 4`, so roughly
**half an hour**. A real-Vina demo wants **16 to 20 ligands**, which is well under two
minutes.

## Limits

- **One Vina process per ligand**, so Python starts, meeko and RDKit import, and the
  receptor is prepared and the grid recomputed for every item: the ~5.5 s above, before
  the search begins. Persistent service workers (ADR-0015 §7) are what fixes this.
- **The poses of one ligand cannot stream from inside Vina**: its search is one batch
  and it writes every mode at the end. One ligand per item means the graph still
  streams — each ligand's poses are announced as soon as that ligand finishes, and
  within a ligand each pose's `.cif` is written and announced one at a time, never
  batched. The protocol's streaming promise holds at the item level, not inside a
  single search.
- **Rigid receptor, no flexible residues, no covalent docking, no waters.**
- **No `msa`**, and no use for one.
- The score is Vina's, with Vina's accuracy. It redocks the fixture's crystal ligand to
  within 3 Å of where the crystal has it, which is the sanity check the tests assert;
  it is not a free-energy calculation.

## Develop

```sh
uv run --project workers/vina pytest      # no GPU and no network
```

Tests that are not about docking use `tests/fake_vina.py`, a stand-in that takes Vina's
command line and writes the same `MODEL`/`REMARK VINA RESULT:` output, so meeko reads it
exactly as it reads the real thing. Tests about Vina's own behaviour use the real
executable and **skip** when it is absent, so a checkout with no download still runs the
suite.

`src/mold_worker_vina/protocol.py` is the protocol side every Python worker needs. It is
a **copy** of `workers/rdkit`'s with two additions — the `pose` event, and a handler key
of `None` for a spec with no `kind` — because a shared package is its own piece of work.
Two copies is the point at which it should become one: see below.

Changing a dependency: edit `pyproject.toml`, run `uv lock`, commit both. A new lock is
a new environment hash, so every node of this worker re-cooks (ADR-0015 §5) and users
run `mold workers sync vina` again.

## What is still owed

- `protocol.py` should be one package shared with `workers/rdkit`, not two copies.
- A **Prepare Receptor node**, so the receptor is prepared once per graph with its
  compromises visible in the editor, instead of once per ligand inside a worker.
- Node params for exhaustiveness and the box, per the table above.
- `affinity_kcal` as a pose-table column, or these scores never reach the UI.
- A persistent service worker, so 300 ligands do not pay 300 receptor preparations.

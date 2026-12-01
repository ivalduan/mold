# rdkit worker (WS-12)

RDKit behind the [worker protocol](../../docs/worker-protocol.md), as **node kinds declared in [`manifest.toml`](manifest.toml)**: no Rust is written for them ([ADR-0015](../../adr/0015-python-workers.md)). The first worker of its kind, so it is also the reference for writing one.

| Node | In → out | |
|---|---|---|
| `smiles_to_ligands` | `smiles: Table` → `ligands: LigandSet`, `errors: Table` | parse each row's SMILES, embed in 3D (ETKDGv3, seeded; MMFF94 if `optimize`). Other columns become SDF data items, plus `smiles` (RDKit canonical) |
| `prepare_ligands` | `ligands: LigandSet` → `ligands: LigandSet`, `errors: Table` | standardize (cleanup, largest fragment, neutralize), canonical tautomer; re-embed only what changed (`prepared_from` records the input), keep the coordinates of the rest |

A ligand that cannot be processed is a row of `errors` (`id`, `smiles`, `reason`, with RDKit's own message), never a failed node: the fixture's 401 lines give 395 ligands and its 6 deliberate failures.

## Install and run
The environment is a locked uv project (`pyproject.toml` + `uv.lock`, Python 3.12, RDKit 2026.09.2, the version the fixtures were made with). Mold installs it; nothing else is needed:

```sh
mold workers sync rdkit       # downloads Python + RDKit once; sends no structure data
mold run workers/rdkit/examples/smiles_to_cofold.toml
```

A typical graph (the example recipe):

```text
load_table (ligands.smi) ─► smiles_to_ligands ─► prepare_ligands ─► split_ligands ─► cofold ─► pose_gate
```

One worker run takes the whole table (one `Table` item in, one `LigandSet` out); `split_ligands` then fans the set out to one item per ligand for co-fold. Between per-ligand nodes and a worker node, `gather_ligands` does the opposite.

## Develop
```sh
uv run --project workers/rdkit pytest      # the acceptance tests, on the fixture series
```

`src/mold_worker_rdkit/protocol.py` is the protocol side every Python worker needs (`serve`, `Job.input/output/progress/log`); nothing in it is RDKit's. Copy it for a new worker until it becomes its own package.

Changing a dependency: edit `pyproject.toml`, run `uv lock`, commit both. A new lock is a new environment hash, so every node of this worker re-cooks (ADR-0015 §5) and users run `mold workers sync rdkit` again.

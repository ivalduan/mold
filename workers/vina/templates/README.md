# workers/vina/templates

meeko residue templates for components its defaults do not carry. Every `*.json` here
is loaded on top of `ResidueChemTemplates.create_from_defaults()`
(`prepare.py`, `_templates`).

**Why this directory exists.** meeko resolves a residue it has no template for by
downloading that component's definition from `files.rcsb.org`
(`meeko.chemtempgen.fetch_from_pdb`). A docking run that phones out is not something
this worker will do — principle 4, and CI has no network — so the worker hands meeko
every unknown-by-name residue as "delete this one" *before* it can try. A residue the
docking box needs therefore has to have a template here, or the job fails and says so.

| File | Components | Why |
|---|---|---|
| `modified_residues.json` | `CSX`, `CSX_N`, `CSX_C` | **S-oxidised cysteine.** PDB 4WKQ deposits EGFR's Cys797 as the modified residue `CSX`, and 797 is one of the 22 pocket residues (`fixtures/egfr/pocket.toml`): deleting it would put a hole in the wall of the very site being docked into |

## Regenerating

Each template is meeko's own, built by its `chemtempgen` from the RCSB chemical
component definition and then cached. To add one, on a machine with network:

```sh
uv run --project workers/vina mk_prepare_receptor --read_pdb <receptor>.pdb \
    -o /tmp/rec -p -x --default_altloc A --cache_templates /tmp/cache.json \
    --box_center 0 0 0 --box_size 25 25 25
```

then copy the wanted entries (`<NAME>`, `<NAME>_N`, `<NAME>_C`) out of
`/tmp/cache.json`'s `residue_templates` into a file here, pretty-printed with sorted
keys so it diffs. The RCSB component definitions are **CC0 1.0** (wwPDB), as the rest
of our structure data is.

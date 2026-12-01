"""`python -m mold_worker_rdkit`: one JobSpec on stdin, events on stdout."""

import sys

from .nodes import prepare_ligands, smiles_to_ligands
from .protocol import serve

HANDLERS = {
    "smiles_to_ligands": smiles_to_ligands,
    "prepare_ligands": prepare_ligands,
}

if __name__ == "__main__":
    sys.exit(serve(HANDLERS))

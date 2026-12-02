"""Mold's AutoDock Vina worker: the first real co-fold/dock worker (WS-12).

Driven by the built-in `cofold` node, not by a manifest-declared node — see `dock.py`.
The Python side prepares PDBQT and reads poses back; Vina itself is a child process
(`engine.py`). See `README.md` for what it does and does not do.
"""

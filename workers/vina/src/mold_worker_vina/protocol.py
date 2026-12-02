"""The worker side of Mold's worker protocol (docs/worker-protocol.md).

Nothing here is Vina-specific: it is the part every Python worker needs. It is a
**copy** of `workers/rdkit/src/mold_worker_rdkit/protocol.py` with two additions, kept
copied rather than shared because a shared package is its own piece of work (see this
worker's README, "What is still owed"):

1. `Job.pose(...)`, the `pose` event a co-fold/dock worker streams;
2. a handler for a spec with **no `kind`**, which is what a worker driven by a built-in
   Rust node (`cofold`) receives. `serve({None: dock})` registers it.

    from mold_worker_vina.protocol import serve

    def dock(job):
        job.started(5)
        job.pose(0, "poses/0.cif", {"affinity_kcal": -8.1})

    serve({None: dock})
"""

from __future__ import annotations

import json
import sys
import traceback
from pathlib import Path
from typing import Callable

PROTOCOL = 1


class Job:
    """One `JobSpec`, and the events this run sends back."""

    def __init__(self, spec: dict, out=sys.stdout):
        if spec.get("protocol") != PROTOCOL:
            raise ValueError(f"protocol {spec.get('protocol')!r} is not {PROTOCOL}")
        self.job_id: str = spec["job_id"]
        self.kind: str | None = spec.get("kind")
        self.params: dict = spec.get("params") or {}
        self._inputs: dict[str, str] = spec.get("inputs") or {}
        self._out = out
        self._reported: set[str] = set()

    def _emit(self, event: str, **fields) -> None:
        line = json.dumps({"event": event, "job_id": self.job_id, **fields}, separators=(",", ":"))
        self._out.write(line + "\n")
        self._out.flush()

    def input(self, port: str) -> Path | None:
        """The file of input `port`, or None when an optional input is not connected."""
        p = self._inputs.get(port)
        return Path(p) if p is not None else None

    def started(self, total: int) -> None:
        self._emit("started", total=total)

    def progress(self, completed: int, total: int) -> None:
        self._emit("progress", completed=completed, total=total)

    def log(self, message: str, level: str = "info") -> None:
        self._emit("log", level=level, message=message)

    def output(self, port: str, path: str | Path) -> None:
        """Report output `port`'s file (relative to the run directory). Once per port."""
        if port in self._reported:
            raise RuntimeError(f"output `{port}` reported twice")
        self._reported.add(port)
        self._emit("output", port=port, path=Path(path).as_posix())

    def pose(self, pose_index: int, cif_path: str | Path, scores: dict[str, float]) -> None:
        """One pose, already written to `cif_path` (relative, inside the run directory).

        Sent the moment that pose's file exists, never batched at the end: poses reach
        the workspace while the worker is still running.
        """
        self._emit(
            "pose",
            pose_index=int(pose_index),
            cif_path=Path(cif_path).as_posix(),
            scores={k: float(v) for k, v in scores.items()},
        )

    def finished(self, error: str | None = None) -> None:
        if error is None:
            self._emit("finished", status="ok")
        else:
            self._emit("finished", status="failed", error=error)


def serve(
    handlers: dict[str | None, Callable[[Job], None]], stdin=sys.stdin, out=sys.stdout
) -> int:
    """Read one `JobSpec` from stdin, run the handler for its `kind`, report. Returns
    the process exit code: 0 after a successful `finished`, 1 otherwise."""
    try:
        spec = json.loads(stdin.read())
        job = Job(spec, out)
    except Exception as e:  # not even a job: nothing to echo a job_id to
        print(f"not a JobSpec: {e}", file=sys.stderr)
        return 2
    handler = handlers.get(job.kind)
    if handler is None:
        served = sorted("the co-fold node" if k is None else repr(k) for k in handlers)
        job.finished(f"this worker serves {', '.join(served)}, not kind {job.kind!r}")
        return 1
    try:
        handler(job)
    except Exception as e:
        traceback.print_exc(file=sys.stderr)
        job.finished(f"{type(e).__name__}: {e}")
        return 1
    job.finished()
    return 0

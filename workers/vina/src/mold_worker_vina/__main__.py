"""`python -m mold_worker_vina`: one JobSpec on stdin, events on stdout."""

import sys

from .dock import dock
from .protocol import serve

#: `None` is a spec with no `kind`: the built-in co-fold node's job. This worker
#: declares no node kinds (see `dock.py` for why).
HANDLERS = {None: dock}

if __name__ == "__main__":
    sys.exit(serve(HANDLERS))

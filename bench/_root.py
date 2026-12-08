"""A working directory a bench owns, so two gate runs cannot corrupt each other.

Nineteen benches under `bench/` used a fixed path like `/tmp/zf_concurrency`. Two gate runs at once
then wrote into the same tree: measured, a second run started while the first was still going turned
three steps red - `every end to end suite passes`, `mcp json still holds`, `concurrency still holds` -
and all three pass when run alone. A gate whose red means "somebody else was running" is a gate nobody
can trust, and the fix belongs here rather than in each bench's own path.

`bench_root(name)` returns `$GESTA_BENCH_ROOT/<name>` when the variable is set, and
`/tmp/<name>` otherwise. The CI gate sets `GESTA_BENCH_ROOT` to a directory unique to that run, so a
second run on the same machine writes somewhere else. Locally the default keeps every path a person
already has in muscle memory.
"""

import os


def bench_root(name: str) -> str:
    """The directory this bench may use, unique per gate run when one is named."""
    base = os.environ.get("GESTA_BENCH_ROOT")
    if base:
        return os.path.join(base, name)
    return os.path.join("/tmp", name)

import contextlib
import io
from pathlib import Path
import runpy
import sys
from unittest.mock import patch

run = runpy.run_path(str(Path(__file__).resolve().parents[1] / "bench/gate.py"))["main"]
measurement = "attach 780 ms against git add 100 ms (7.80x, bound 6x)"
log = chr(10).join(["  [FAIL] attach exceeds budget", "         " + measurement] + ["  [PASS] later check"] * 100)
output = io.StringIO()
with (
    patch.object(sys, "argv", ["gate.py", "attach"]),
    patch.dict(run.__globals__, {"_take_lock": lambda: None, "sh": lambda *a, **k: (1, log)}),
    contextlib.redirect_stdout(output),
):
    assert run() == 1
assert "exit=1" in output.getvalue(), output.getvalue()
assert measurement in output.getvalue(), output.getvalue()
print("Gate preserves the failed benchmark measurement and exit status.")

"""A failed release build must not run checks against stale artifacts."""
import contextlib
import io
from pathlib import Path
import runpy
import sys
import unittest
from unittest.mock import Mock, patch


class GateBuildTests(unittest.TestCase):
    def test_failed_build_stops_dependent_checks(self):
        run = runpy.run_path(str(Path(__file__).resolve().parents[1] / "bench/gate.py"))["main"]
        output = io.StringIO()
        build = Mock(return_value=(1, "injected compiler failure"))
        with (
            patch.object(sys, "argv", ["gate.py", "build", "guide"]),
            contextlib.redirect_stdout(output),
            contextlib.redirect_stderr(output),
            patch.dict(run.__globals__, {"_take_lock": lambda: None, "sh": build}),
        ):
            self.assertEqual(run(), 1)
        self.assertEqual(build.call_count, 1)
        self.assertIn("injected compiler failure", output.getvalue())
        self.assertIn("dependent checks did not run", output.getvalue())


if __name__ == "__main__":
    unittest.main()

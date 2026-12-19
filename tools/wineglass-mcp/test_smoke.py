from pathlib import Path
import os
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from wineglass_smoke import PROJECT_FIXTURE, run_smoke


class SmokeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.run = self.root / ("wineglass.exe" if os.name == "nt" else "wineglass")
        self.run.write_bytes(b"MZ00" if os.name == "nt" else b"\x7fELF")

    def test_exact_offline_command_and_normalized_result(self):
        def completed(argv, **kwargs):
            self.assertEqual(argv[0], str(self.run.resolve()))
            self.assertEqual((argv[1], argv[3]), ("run", "--headless"))
            self.assertEqual(Path(argv[2]).read_bytes(), PROJECT_FIXTURE.read_bytes())
            self.assertEqual(Path(kwargs["env"]["LOCALAPPDATA"]), kwargs["cwd"])
            self.assertEqual(kwargs["env"]["WINEGLASS_OFFLINE"], "1")
            self.assertNotIn("WINEGLASS_HEADLESS_TAP", kwargs["env"])
            self.assertNotIn("GH_TOKEN", kwargs["env"])
            self.assertFalse(kwargs["shell"])
            kwargs["stdout"].write(b"hello from iOS\n")
            return subprocess.CompletedProcess(argv, 0)
        with patch.dict(os.environ, {"WINEGLASS_HEADLESS_TAP": "1","GH_TOKEN":"not-for-runtime"}):
            with patch("wineglass_smoke.subprocess.run", side_effect=completed):
                self.assertEqual(run_smoke(self.run), {"test_id": "hello-headless", "status": "passed"})

    def test_rejects_other_fixture_unknown_test_and_script(self):
        unknown = self.root / "other.macho"
        unknown.write_bytes(b"not the approved test fixture")
        with patch("wineglass_smoke.subprocess.run") as launch:
            self.assertEqual(run_smoke(self.run, fixture=unknown)["status"], "fixture_unavailable")
            self.assertEqual(run_smoke(self.run, "../another")["status"], "unknown_test")
            self.run.write_text("not a native executable")
            self.assertEqual(run_smoke(self.run)["status"], "unavailable")
            launch.assert_not_called()

    def test_timeout_and_unexpected_stdout_do_not_leak_details(self):
        with patch("wineglass_smoke.subprocess.run", side_effect=subprocess.TimeoutExpired("private",15)):
            self.assertEqual(run_smoke(self.run)["status"], "timed_out")
        def wrong_output(argv, **kwargs):
            kwargs["stdout"].write(b"PRIVATE RAW OUTPUT")
            return subprocess.CompletedProcess(argv, 0)
        with patch("wineglass_smoke.subprocess.run", side_effect=wrong_output):
            self.assertEqual(run_smoke(self.run), {"test_id":"hello-headless","status":"unexpected_output"})


if __name__ == "__main__":
    unittest.main()

from pathlib import Path
import tempfile
import unittest

from diagnostics import LOG_BYTES, recent_launches

HEADER = b"Wineglass 0.1.0 windows x86_64 build_id=fixture-1\n"


class DiagnosticsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def put(self, timestamp, body):
        (self.root / f"launch-{timestamp}-123.log").write_bytes(body)

    def test_crash_is_classified_without_returning_payload(self):
        self.put(1760000000000, HEADER +
                 b"[compatibility] launch blocker: guest display callback failed: unsupported instruction SECRET PRIVATE PATH\n"
                 b"Worker exit code: 1\n")
        report = recent_launches(self.root, 1)[0]
        self.assertEqual(report["outcome"], "failed")
        self.assertEqual(report["category"], "unsupported_instruction")
        self.assertEqual(report["runtime"]["build_id"], "fixture-1")
        self.assertEqual(report["exit_code"], 1)
        self.assertIn("wineglass-runtime", report["investigate"])
        self.assertNotIn("SECRET", str(report))
        self.assertNotIn(str(self.root), str(report))

    def test_latest_and_failure_only(self):
        self.put(1760000000002, HEADER + b"Worker exit status: 0\n")
        self.put(1760000000001, HEADER + b"Worker signal: 11 (SIGSEGV)\n")
        self.put(1760000000003, HEADER + b"Worker exit code: 1")
        result = recent_launches(self.root, 3)
        self.assertEqual([r["outcome"] for r in result], ["no_exit_record", "clean_exit", "failed"])
        self.assertEqual(recent_launches(self.root, 2, failures_only=True)[0]["signal"], 11)

    def test_reads_header_and_bounded_tail_and_ignores_noise(self):
        self.put(1760000000000, HEADER + b"x" * (LOG_BYTES + 50) +
                 b"\n[wineglass:loader] missing framework or dylib FAKE_PRIVATE_PATH\nWorker exit code: 1\n")
        result = recent_launches(self.root, 1)[0]
        self.assertEqual(result["category"], "missing_framework")
        self.assertTrue(result["tail_truncated"])
        self.assertNotIn("FAKE_PRIVATE_PATH", str(result))
        self.assertEqual(result["runtime"]["version"], "0.1.0")

    def test_ignores_other_files_and_hardlinks(self):
        import os
        outside = self.root / "private.txt"
        outside.write_bytes(HEADER + b"Worker exit code: 1\n")
        os.link(outside, self.root / "launch-1760000000000-1.log")
        self.assertEqual(recent_launches(self.root, 1), [])

    def test_redacts_nonstandard_header_and_does_not_guess_clean_exit(self):
        self.put(1760000000000, b"Wineglass ../../thing windows x86_64 build_id=bad/path\n"
                 b"Worker exit code: 0\nordinary later line\n")
        report = recent_launches(self.root, 1)[0]
        self.assertIsNone(report["runtime"])
        self.assertEqual(report["outcome"], "no_exit_record")
        self.assertNotIn("../", str(report))


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
import base64
import importlib.util
import json
import os
import pathlib
import sqlite3
import subprocess
import tempfile
import time
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
HELPER = ROOT / "docker/rtk/filter.py"
spec = importlib.util.spec_from_file_location("rtk_filter", HELPER)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class AdapterTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.ws = pathlib.Path(self.temp.name)
        self.rtk = os.environ.get("SATURN_RTK_TEST_BIN")
        if not self.rtk:
            if os.environ.get("SATURN_REQUIRE_RTK_TEST"):
                self.fail("real RTK binary required")
            self.skipTest("UNSUPPORTED: real RTK not installed")
        self.raw = "running 100 tests\n" + "".join(f"test case_{i} ... ok\n" for i in range(100))
        self.raw += "test result: ok. 100 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"

    def call(self, raw=None, rtk=None):
        request = {"stdout": base64.b64encode((raw or self.raw).encode()).decode(),
                   "stderr": base64.b64encode(b"unchanged diagnostic").decode(), "elapsed_ms": 50}
        return subprocess.run(["/usr/bin/python3", str(HELPER), rtk or self.rtk, "cargo-test", str(self.ws)],
                              input=json.dumps(request).encode(), capture_output=True, timeout=10)

    def test_actual_gain_safe_categories_and_raw_streams(self):
        result = self.call()
        self.assertEqual(result.returncode, 0, result.stderr)
        record = json.loads(result.stdout)
        state = self.ws / ".saturn-rtk"
        self.assertEqual((state / "output" / (record["key"] + ".stdout")).read_text(), self.raw)
        self.assertEqual((state / "output" / (record["key"] + ".stderr")).read_bytes(), b"unchanged diagnostic")
        self.assertEqual((state / "history.db").stat().st_mode & 0o777, 0o600)
        with sqlite3.connect(state / "history.db") as conn:
            rows = conn.execute("SELECT original_cmd,rtk_cmd,input_tokens,output_tokens,saved_tokens FROM commands").fetchall()
        self.assertEqual(rows, [("saturn:cargo-test", "rtk pipe cargo-test", (len(self.raw)+3)//4,
                                 (record["output_bytes"]+3)//4, record["estimated_saved_tokens"])])
        self.assertFalse((self.ws / ".config/rtk").exists())

    def test_version_schema_and_state_symlinks_fail_without_reexecution(self):
        fake = self.ws / "fake-rtk"
        fake.write_text("#!/bin/sh\necho 'rtk 0.0.0'\n")
        fake.chmod(0o755)
        self.assertNotEqual(self.call(rtk=str(fake)).returncode, 0)
        self.assertFalse((self.ws / ".saturn-rtk").exists())
        self.assertEqual(self.call().returncode, 0)
        with sqlite3.connect(self.ws / ".saturn-rtk/history.db") as conn:
            conn.execute("PRAGMA user_version=99")
        self.assertNotEqual(self.call().returncode, 0)
        with sqlite3.connect(self.ws / ".saturn-rtk/history.db") as conn:
            self.assertEqual(conn.execute("SELECT COUNT(*) FROM commands").fetchone()[0], 1)
        other = self.ws / "other"
        other.mkdir()
        with tempfile.TemporaryDirectory() as d:
            workspace = pathlib.Path(d)
            (workspace / ".saturn-rtk").symlink_to(other, target_is_directory=True)
            request = {"stdout": base64.b64encode(self.raw.encode()).decode(), "stderr": "", "elapsed_ms": 0}
            result = subprocess.run(["/usr/bin/python3", str(HELPER), self.rtk, "cargo-test", d], input=json.dumps(request).encode(), capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(list(other.iterdir()), [])

    def test_output_quota_retention_and_unrelated_files(self):
        fd = os.open(self.ws, os.O_RDONLY | os.O_DIRECTORY)
        try:
            old = "a" * 32 + ".stdout"
            recent = "b" * 32 + ".stdout"
            (self.ws / old).write_bytes(b"old")
            os.utime(self.ws / old, (time.time()-module.RETENTION-1,)*2)
            with (self.ws / recent).open("wb") as f:
                f.truncate(module.MAX_DISK)
            (self.ws / "unrelated").write_text("keep")
            (self.ws / ("c"*32 + ".stderr")).symlink_to(self.ws / "unrelated")
            module.prune(fd, 100)
            self.assertFalse((self.ws / old).exists())
            self.assertFalse((self.ws / recent).exists())
            self.assertEqual((self.ws / "unrelated").read_text(), "keep")
            self.assertTrue((self.ws / ("c"*32 + ".stderr")).is_symlink())
        finally:
            os.close(fd)


if __name__ == "__main__":
    unittest.main()

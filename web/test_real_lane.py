import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from e2e import serve


class Launched(Exception):
    pass


class RealLaneStartTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def start(self, state):
        env = {"REAL_NEBULA_STATE": str(state), "REAL_NEBULA_BIN": shutil.which("true")}
        with patch.dict(os.environ, env), patch.object(serve.subprocess, "run", side_effect=Launched):
            serve.serve_real()

    def test_a_nested_state_path_gets_its_parents(self):
        state = self.root / "fresh" / "nested" / "state"
        with self.assertRaises(Launched):
            self.start(state)
        self.assertTrue((state / ".real-e2e").exists())

    def test_the_lock_file_keeps_its_contents(self):
        state = self.root / "state"
        state.mkdir()
        lock = self.root / "state.lock"
        lock.write_text("another tool's data")
        with self.assertRaisesRegex(SystemExit, "was not made by the real lane"):
            self.start(state)
        self.assertEqual(lock.read_text(), "another tool's data")


class FakeLaneStartTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.state = Path(tmp.name) / "workspace"
        self.state.mkdir()
        (self.state / "notes.txt").write_text("someone's work")

    def assert_refused_and_kept(self):
        env = {**os.environ, "E2E_STATE": str(self.state), "E2E_PORT": "0", "PYTHONDONTWRITEBYTECODE": "1"}
        try:
            result = subprocess.run([sys.executable, str(Path(serve.__file__))], env=env,
                                    capture_output=True, text=True, timeout=10)
        except subprocess.TimeoutExpired:
            result = None
        self.assertEqual((self.state / "notes.txt").read_text(), "someone's work")
        self.assertIsNotNone(result, "serve.py started a gateway on a state dir it does not own")
        self.assertNotEqual(result.returncode, 0)

    def test_an_unmarked_state_dir_is_refused_and_kept(self):
        self.assert_refused_and_kept()

    def test_a_marker_that_is_a_directory_is_refused_and_kept(self):
        (self.state / ".fake-e2e").mkdir()
        self.assert_refused_and_kept()

    def test_a_marker_that_links_to_a_file_is_refused_and_kept(self):
        (self.state / ".fake-e2e").symlink_to(self.state / "notes.txt")
        self.assert_refused_and_kept()


if __name__ == "__main__":
    unittest.main()

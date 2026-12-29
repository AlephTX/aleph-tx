"""Synthetic local integrity rejections. No network access or venue interactions."""

from __future__ import annotations

import hashlib
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

if __package__:
    from . import verify
else:
    import verify


class TreeTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.source = self.base / "src"
        self.source.mkdir()
        self.file = self.source / "test.rs"
        self.file.write_bytes(b"fn example() {}")
        self.index = {"test.rs": hashlib.sha256(self.file.read_bytes()).hexdigest()}

    def test_single_pin(self):
        verify.check_tree(self.source, self.index)

    def test_mutated(self):
        self.file.write_bytes(b"fn example() { panic!(); }")
        with self.assertRaises(ValueError):
            verify.check_tree(self.source, self.index)

    def test_unexpected_sidecar(self):
        (self.source / "input").touch()
        with self.assertRaises(ValueError):
            verify.check_tree(self.source, self.index)

    def test_replacement_directory(self):
        (self.source / "another").symlink_to(self.base, target_is_directory=True)
        with self.assertRaises(ValueError):
            verify.check_tree(self.source, self.index)

    def test_missing(self):
        self.file.unlink()
        with self.assertRaises(ValueError):
            verify.check_tree(self.source, self.index)

    def test_reject_non_test_executable(self):
        (self.base / "compile.log").write_text(
            "7 passed; 0 failed; 2 ignored;\nRunning unittests src/lib.rs (../not-test)"
        )
        with self.assertRaises(ValueError):
            verify.executable(self.base)

    def test_no_caller_environment(self):
        with patch.dict(verify.os.environ, {"RYVEN_INPUT": "sample", "CARGO_NET_OFFLINE": "false", "RUSTFLAGS": "x"}):
            env = verify.environment(self.base)
        self.assertFalse(set(env) & {"RYVEN_INPUT", "RUSTFLAGS"})
        self.assertEqual(env["CARGO_NET_OFFLINE"], "true")
        self.assertEqual(env["ALEPH_BUILD_GIT_COMMIT"], "isolated-rehearsal")

    def test_registration_scope(self):
        with patch.object(verify.sys, "argv", ["verify", "--rebuild", str(self.source)]), self.assertRaises(ValueError):
            verify.main()


if __name__ == "__main__":
    unittest.main()

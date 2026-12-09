import importlib.util
import subprocess
import sys
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "release-prepare.py"
SPEC = importlib.util.spec_from_file_location("release_prepare", SCRIPT)
MOD = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
SPEC.loader.exec_module(MOD)

SAMPLE = """[workspace.package]
version = "0.5.1"
rust-version = "1.93"

[workspace.dependencies]
jev-core = { path = "crates/jev-core", version = "0.5.1" }
tokio = { version = "1.45", features = ["rt"] }
"""


class ReleasePrepareTests(unittest.TestCase):
    def test_bump_rewrites_workspace_and_internal_deps_only(self) -> None:
        out = MOD.bump(SAMPLE, "0.6.0")
        self.assertEqual(MOD.workspace_version(out), "0.6.0")
        self.assertIn('jev-core = { path = "crates/jev-core", version = "0.6.0" }', out)
        self.assertIn('rust-version = "1.93"', out)
        self.assertIn('tokio = { version = "1.45"', out)

    def test_check_tag_verifies_workspace_version(self) -> None:
        self.assertEqual(MOD.check_tag("v0.5.2", "0.5.2"), [])
        mismatch = MOD.check_tag("v0.6.0", "0.5.2")
        self.assertEqual(len(mismatch), 1)
        self.assertIn("workspace version 0.5.2", mismatch[0])

    def test_is_semver_validates_strict_semver(self) -> None:
        self.assertTrue(MOD.is_semver("0.5.2"))
        self.assertTrue(MOD.is_semver("1.0.0-rc.1"))
        for bad in ("v0.5.2", "0.5", "latest", ""):
            self.assertFalse(MOD.is_semver(bad))

    def test_workspace_version_reads_real_manifest(self) -> None:
        ver = MOD.workspace_version((MOD.ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertTrue(MOD.is_semver(ver))

    def test_release_files_tracks_manifest_and_lockfile(self) -> None:
        self.assertEqual(MOD.RELEASE_FILES, ("Cargo.toml", "Cargo.lock"))

    def test_check_tag_exit_codes(self) -> None:
        cur = subprocess.check_output(
            [sys.executable, str(SCRIPT), "--current"],
            cwd=MOD.ROOT,
            text=True,
        ).strip()
        ok = subprocess.run(
            [sys.executable, str(SCRIPT), "--check-tag", f"v{cur}"],
            cwd=MOD.ROOT,
            capture_output=True,
            text=True,
        )
        self.assertEqual(ok.returncode, 0)
        bad = subprocess.run(
            [sys.executable, str(SCRIPT), "--check-tag", "v999.0.0"],
            cwd=MOD.ROOT,
            capture_output=True,
            text=True,
        )
        self.assertEqual(bad.returncode, 1)
        self.assertIn("v999.0.0", bad.stderr)
        self.assertIn(cur, bad.stderr)


if __name__ == "__main__":
    unittest.main()

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[3]
COMMIT_TIME = 1_700_000_000


def set_build_dir(directory, value):
    (directory / ".cargo").mkdir()
    (directory / ".cargo/config.toml").write_text(f'[build]\nbuild-dir = "{value}"\n')


class SharedTargetTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        host = Path(directory.name)
        set_build_dir(host, "target/cache/{workspace-path-hash}")
        self.work = host / "work"
        self.work.mkdir()
        self.shared = self.work / "shared"
        self.shared.mkdir()
        set_build_dir(self.work, self.shared)
        self.good = self.tree("good", "pub fn ok() {}\n")
        self.broken = self.tree("broken", 'compile_error!("broken tree");\n')

    def tree(self, name, source):
        tree = self.work / name
        (tree / "src").mkdir(parents=True)
        (tree / ".cargo").mkdir()
        for config in ROOT.glob(".cargo/*"):
            shutil.copy(config, tree / ".cargo")
        (tree / "Cargo.toml").write_text('[package]\nname = "probe"\nversion = "0.1.0"\nedition = "2021"\n')
        (tree / "src/lib.rs").write_text(source)
        for path in tree.rglob("*"):
            os.utime(path, (COMMIT_TIME, COMMIT_TIME))
        return tree

    def check(self, tree, **env):
        env = {**os.environ, **env}
        env.pop("CARGO_BUILD_BUILD_DIR", None)
        return subprocess.run(["cargo", "check", "--offline"], cwd=tree, env=env, capture_output=True, text=True)

    def assert_isolated(self, **env):
        first = self.check(self.good, **env)
        self.assertEqual(first.returncode, 0, first.stderr)
        second = self.check(self.broken, **env)
        self.assertNotEqual(second.returncode, 0, "the broken tree reused the good tree's build")
        self.assertIn("broken tree", second.stderr)
        again = self.check(self.good, **env)
        self.assertEqual(again.returncode, 0, again.stderr)

    def test_trees_with_one_target_dir_variable_do_not_share_builds(self):
        self.assert_isolated(CARGO_TARGET_DIR=str(self.shared))

    def test_trees_with_one_linked_target_do_not_share_builds(self):
        for tree in (self.good, self.broken):
            (tree / "target").symlink_to(self.shared)
        self.assert_isolated()

    def test_an_inherited_build_dir_does_not_hide_a_missing_repository_config(self):
        for tree in (self.good, self.broken):
            shutil.rmtree(tree / ".cargo")
        with self.assertRaisesRegex(AssertionError, "reused the good tree's build", msg="an inherited setting hid it"):
            self.assert_isolated(CARGO_TARGET_DIR=str(self.shared))


if __name__ == "__main__":
    unittest.main()

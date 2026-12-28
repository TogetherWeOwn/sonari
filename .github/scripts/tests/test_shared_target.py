import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[3]
COMMIT_TIME = 1_700_000_000
MEMBERS = tuple(tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["members"])


def copy_cargo_configs(target_root):
    rel_dirs = {Path(".")}
    for member in MEMBERS:
        path = Path(member)
        rel_dirs.add(path)
        rel_dirs.update(path.parents)
    for rel_dir in sorted(rel_dirs):
        source = ROOT / rel_dir / ".cargo"
        if not source.is_dir():
            continue
        dest = target_root / rel_dir / ".cargo"
        dest.mkdir(parents=True, exist_ok=True)
        for entry in source.iterdir():
            if entry.is_file():
                shutil.copy(entry, dest / entry.name)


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
        self.cargo_home = self.work / "cargo-home"
        self.cargo_home.mkdir()
        self.cargo_cache_home = self.work / "cargo-cache-home"
        self.cargo_cache_home.mkdir()
        self.origin = self.work / "origin"
        self.init_repo()

    def git(self, cwd, *args):
        env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        env.update(
            GIT_AUTHOR_NAME="test",
            GIT_AUTHOR_EMAIL="test@example.com",
            GIT_COMMITTER_NAME="test",
            GIT_COMMITTER_EMAIL="test@example.com",
            GIT_CONFIG_GLOBAL=os.devnull,
            GIT_CONFIG_NOSYSTEM="1",
        )
        subprocess.run(["git", *args], cwd=cwd, env=env, check=True, capture_output=True, text=True)

    def init_repo(self):
        self.origin.mkdir()
        copy_cargo_configs(self.origin)
        members_toml = ", ".join(f'"{member}"' for member in MEMBERS)
        (self.origin / "Cargo.toml").write_text(
            f'[workspace]\nmembers = [{members_toml}]\nresolver = "2"\n'
        )
        first_dir = self.origin / MEMBERS[0]
        for index, member in enumerate(MEMBERS):
            member_dir = self.origin / member
            (member_dir / "src").mkdir(parents=True, exist_ok=True)
            manifest = f'[package]\nname = "probe-{index}"\nversion = "0.1.0"\nedition = "2021"\n'
            source = "pub fn ok() {}\n"
            if index > 0:
                rel_first = Path(os.path.relpath(first_dir, member_dir)).as_posix()
                manifest += f'\n[dependencies]\nprobe-0 = {{ path = "{rel_first}" }}\n'
                source = "pub fn ok() { probe_0::ok(); }\n"
            (member_dir / "Cargo.toml").write_text(manifest)
            (member_dir / "src" / "lib.rs").write_text(source)

        self.git(self.origin, "init", "-b", "good")
        # Cargo also reads a config that somebody's own ignore rules keep out of git.
        self.git(self.origin, "add", "--force", ".")
        self.git(self.origin, "commit", "-m", "good")
        self.git(self.origin, "checkout", "-b", "broken")
        (first_dir / "src" / "lib.rs").write_text('compile_error!("broken tree");\n')
        self.git(self.origin, "commit", "-am", "broken")

    def worktree_pair(self, name):
        case_dir = self.work / name
        shared = case_dir / "shared"
        shared.mkdir(parents=True)
        set_build_dir(case_dir, shared)
        good = case_dir / "worktrees" / "good"
        broken = case_dir / "worktrees" / "broken"
        self.git(self.origin, "worktree", "add", "--detach", str(good), "good")
        self.git(self.origin, "worktree", "add", "--detach", str(broken), "broken")
        for tree in (good, broken):
            for path in tree.rglob("*"):
                if path.name != ".git" and ".git" not in path.parts and not path.is_symlink():
                    os.utime(path, (COMMIT_TIME, COMMIT_TIME))
            os.utime(tree, (COMMIT_TIME, COMMIT_TIME))
        return good, broken, shared

    def check(self, tree, cwd_rel, extra_args=(), **env):
        clean = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith(("CARGO_", "SCCACHE_"))
            and key not in {"RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"}
        }
        clean["CARGO_HOME"] = str(self.cargo_home)
        clean["CARGO_CACHE_HOME"] = str(self.cargo_cache_home)
        clean.update(env)
        cwd = tree / cwd_rel if cwd_rel else tree
        return subprocess.run(
            ["cargo", "check", "--offline", *extra_args],
            cwd=cwd,
            env=clean,
            capture_output=True,
            text=True,
        )

    def assert_isolated(self, good, broken, shared, cwd_rel, extra_args=(), **env):
        first = self.check(good, cwd_rel, extra_args, **env)
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertTrue((shared / "debug").is_dir(), "expected cargo to use the shared target directory")
        second = self.check(broken, cwd_rel, extra_args, **env)
        self.assertNotEqual(second.returncode, 0, "the broken tree reused the good tree's build")
        self.assertIn("broken tree", second.stderr)
        again = self.check(good, cwd_rel, extra_args, **env)
        self.assertEqual(again.returncode, 0, again.stderr)

    def test_worktrees_with_one_target_dir_variable_do_not_share_builds(self):
        for index, cwd_rel in enumerate(("", *MEMBERS)):
            with self.subTest(cwd=cwd_rel or "."):
                good, broken, shared = self.worktree_pair(f"env-{index}")
                self.assert_isolated(good, broken, shared, cwd_rel, CARGO_TARGET_DIR=str(shared))

    def test_worktrees_with_one_explicit_target_dir_flag_do_not_share_builds(self):
        for index, cwd_rel in enumerate(("", *MEMBERS)):
            with self.subTest(cwd=cwd_rel or "."):
                good, broken, shared = self.worktree_pair(f"flag-{index}")
                self.assert_isolated(good, broken, shared, cwd_rel, extra_args=("--target-dir", str(shared)))

    def test_worktrees_with_one_linked_target_do_not_share_builds(self):
        for index, cwd_rel in enumerate(("", *MEMBERS)):
            with self.subTest(cwd=cwd_rel or "."):
                good, broken, shared = self.worktree_pair(f"link-{index}")
                for tree in (good, broken):
                    (tree / "target").symlink_to(shared)
                self.assert_isolated(good, broken, shared, cwd_rel)

    def test_a_personal_ignore_rule_does_not_hide_the_cargo_config(self):
        (self.work / "git").mkdir()
        (self.work / "git/ignore").write_text("config.toml\n")
        self.origin = self.work / "ignoring"
        with patch.dict(os.environ, XDG_CONFIG_HOME=str(self.work)):
            self.init_repo()
            good, broken, _ = self.worktree_pair("ignored")
        for tree in (good, broken):
            self.assertTrue((tree / ".cargo/config.toml").is_file(), "the tree would build without the config")

    def test_an_inherited_build_dir_does_not_hide_a_missing_repository_config(self):
        for index, cwd_rel in enumerate(("", *MEMBERS)):
            with self.subTest(cwd=cwd_rel or "."):
                good, broken, shared = self.worktree_pair(f"missing-{index}")
                for tree in (good, broken):
                    for config in list(tree.rglob(".cargo")):
                        shutil.rmtree(config)
                with self.assertRaisesRegex(
                    AssertionError, "reused the good tree's build", msg="an inherited setting hid it"
                ):
                    self.assert_isolated(good, broken, shared, cwd_rel, CARGO_TARGET_DIR=str(shared))


if __name__ == "__main__":
    unittest.main()

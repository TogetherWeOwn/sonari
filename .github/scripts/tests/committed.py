from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[3]


def committed_files():
    # A tree exported without .git, as a pre-push hook checks it, holds only committed files.
    if not (ROOT / ".git").exists():
        return sorted(path.relative_to(ROOT).as_posix() for path in ROOT.rglob("*") if path.is_file())
    listed = subprocess.run(["git", "-C", str(ROOT), "ls-files", "-z"], capture_output=True, text=True, check=True)
    return listed.stdout.split("\0")[:-1]

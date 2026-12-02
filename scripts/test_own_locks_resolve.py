"""Every own lockfile of the justfile's DENY_OWN_LOCKS resolves under --locked."""
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def deny_own_locks():
    m = re.search(r'^DENY_OWN_LOCKS := "([^"]*)"', (ROOT / "justfile").read_text(), re.M)
    assert m, "justfile defines DENY_OWN_LOCKS"
    return m.group(1).split()


def test_every_own_lock_resolves_locked():
    stale = []
    for lock_dir in deny_own_locks():
        r = subprocess.run(
            ["cargo", "metadata", "--locked", "--offline", "--format-version", "1",
             "--manifest-path", str(ROOT / lock_dir / "Cargo.toml")],
            capture_output=True, text=True,
        )
        if r.returncode != 0:
            stale.append(f"{lock_dir}: {r.stderr.strip().splitlines()[0]}")
    assert not stale, "stale own lockfiles:\n" + "\n".join(stale)


if __name__ == "__main__":
    test_every_own_lock_resolves_locked()
    print("PASS own locks")
    sys.exit(0)

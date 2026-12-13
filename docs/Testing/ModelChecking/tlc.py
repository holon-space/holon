"""The only place that starts TLC. TLC is a pure function of the bytes it is given, so a run
whose input was already checked on this machine reads its stored result instead.

A run gets a new folder that holds exactly its modules and its config; the cache key is the
sha256 over exactly these bytes, the jar, the options, the root module and this file. A module
missing from the key is therefore missing for TLC too: TLC fails, it cannot give a wrong hit.

Only complete verdicts are stored. TLC_CACHE_DIR names the cache folder (default
~/.cache/holon-tlc/); TLC_JAVA names java 27 or newer (default the Homebrew openjdk).
With FRESH set, TLC runs also on a hit and a verdict that differs from the stored one is a
ToolError.
"""

from __future__ import annotations

import functools
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

TLC_HOLDS, TLC_DEADLOCK, TLC_SAFETY, TLC_LIVENESS = 0, 11, 12, 13
DEFAULT_JAVA = Path("/opt/homebrew/opt/openjdk/bin/java")
MIN_JAVA = 27
JAVA_OPTION_VARS = ("_JAVA_OPTIONS", "JAVA_TOOL_OPTIONS", "JDK_JAVA_OPTIONS")
CFG = "run.cfg"
FRESH = False


class ToolError(Exception):
    pass


def tlc_env():
    return {k: v for k, v in os.environ.items() if k not in JAVA_OPTION_VARS}


def java() -> tuple[Path, str]:
    """(path, version) of the java that runs TLC."""
    return java_at(Path(os.environ.get("TLC_JAVA") or DEFAULT_JAVA))


@functools.cache
def java_at(path: Path) -> tuple[Path, str]:
    install = "set TLC_JAVA or install it with `brew install openjdk`"
    if not path.is_file():
        raise ToolError(f"TLC needs java {MIN_JAVA} or newer at {path}: not found; {install}")
    done = subprocess.run([str(path), "-version"], capture_output=True, text=True, env=tlc_env())
    found = re.search(r'version "((\d+)[^"]*)"', done.stderr + done.stdout)
    if done.returncode != 0 or not found:
        raise ToolError(f"{path} -version: exit {done.returncode}, no version in {(done.stderr + done.stdout).strip()!r}")
    if int(found.group(2)) < MIN_JAVA:
        raise ToolError(f"TLC needs java {MIN_JAVA} or newer at {path}: found version {found.group(1)}; {install}")
    return path, found.group(1)


def cache_dir() -> Path:
    return Path(os.environ.get("TLC_CACHE_DIR") or Path.home() / ".cache/holon-tlc")


def cache_key(jar: Path, modules: dict[str, str], cfg: str, root: str, options: list[str]) -> str:
    fields = {
        "tlc.py": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "jar": hashlib.sha256(jar.read_bytes()).hexdigest(),
        "options": list(options),
        "root": root,
        "cfg": cfg,
        "modules": sorted(modules.items()),
    }
    return hashlib.sha256(json.dumps(fields, sort_keys=True).encode()).hexdigest()


def verdict(code: int, log_text: str) -> tuple[int, list[str]] | None:
    """(exit, `Error:` lines) of a complete TLC verdict, None for a crash, kill, timeout or tool error."""
    errors = [line for line in log_text.splitlines() if line.startswith("Error:")]
    if code == TLC_HOLDS and "No error has been found" in log_text:
        return code, errors
    if code in (TLC_DEADLOCK, TLC_SAFETY, TLC_LIVENESS) and errors:
        return code, errors
    return None


def entry_sha(entry: dict) -> str:
    return hashlib.sha256(json.dumps({k: v for k, v in entry.items() if k != "sha256"}, sort_keys=True).encode()).hexdigest()


def read_entry(path: Path) -> dict | None:
    if not path.exists():
        return None
    try:
        entry = json.loads(path.read_bytes())
        sound = entry_sha(entry) == entry["sha256"]
    except (ValueError, KeyError, TypeError, AttributeError) as e:
        raise ToolError(f"damaged TLC cache entry {path}: {e!r}")
    if not sound:
        raise ToolError(f"damaged TLC cache entry {path}: its content does not match its sha256")
    return entry


def write_entry(path: Path, entry: dict):
    path.parent.mkdir(parents=True, exist_ok=True)
    entry = {**entry, "sha256": entry_sha(entry)}
    with tempfile.NamedTemporaryFile("w", dir=path.parent, prefix=f".{path.name}.", delete=False) as f:
        f.write(json.dumps(entry, sort_keys=True))
    os.replace(f.name, path)


def tlc_command(jar: Path, out: Path, name: str, options: list[str]) -> list[str]:
    """TLC unpacks its standard modules into java.io.tmpdir and deletes them when it ends, so every
    run gets its own folder under `out`."""
    tmp = out / "tmp" / name
    tmp.mkdir(parents=True, exist_ok=True)
    return ["nice", str(java()[0]), "-XX:+UseParallelGC", f"-Djava.io.tmpdir={tmp.resolve()}", "-cp", str(jar.resolve()),
            "tlc2.TLC", "-metadir", str((out / "states" / name).resolve()), *options]


def run_tlc(jar: Path, out: Path, name: str, modules: dict[str, str], cfg: str, root: str, options: list[str],
            dump: Path | None = None, limit: float | None = None) -> tuple[int | None, Path, float, bool]:
    """(exit code, log, seconds, cached) of TLC checking `root` with `cfg` in a folder of exactly `modules`
    (file name -> text). Pre: `modules` holds every non-standard module that `root` uses. `seconds` of a
    hit is the time of the original run. A run with `dump` writes a state graph there and is never cached.
    The code is None when the run reached `limit` seconds and was killed."""
    assert f"{root}.tla" in modules, (root, sorted(modules))
    log = out / f"{name}.log"
    key = cache_key(jar, modules, cfg, root, options)
    entry_path = cache_dir() / f"{key}.json"
    stored = None if dump else read_entry(entry_path)
    if stored and not FRESH:
        log.write_text(f"CACHED: {key} from {stored['time']}, {stored['seconds']:.1f} s\n{stored['log']}")
        return stored["exit"], log, stored["seconds"], True
    folder = out / "specs" / name
    if folder.exists():
        shutil.rmtree(folder)
    folder.mkdir(parents=True)
    for file, text in modules.items():
        (folder / file).write_text(text)
    (folder / CFG).write_text(cfg)
    dump_args = ["-dump", "dot,actionlabels", str(dump)] if dump else []
    cmd = tlc_command(jar, out, name, [*options, *dump_args, "-config", CFG, f"{root}.tla"])
    started = time.monotonic()
    with open(log, "w") as f:
        f.write(f"CMD: {' '.join(cmd)}\n")
        f.flush()
        try:
            code = subprocess.run(cmd, stdout=f, stderr=subprocess.STDOUT, cwd=folder, env=tlc_env(),
                                  timeout=limit).returncode
        except subprocess.TimeoutExpired:
            return None, log, time.monotonic() - started, False
    seconds = time.monotonic() - started
    text = log.read_text()
    found = verdict(code, text)
    if dump or found is None:
        return code, log, seconds, False
    if stored:
        if verdict(stored["exit"], stored["log"]) != found:
            raise ToolError(f"--fresh: {log} gives exit {code} {found[1]}, the stored entry {entry_path} "
                            f"exit {stored['exit']} {verdict(stored['exit'], stored['log'])[1]}")
        return code, log, seconds, False
    write_entry(entry_path, {"exit": code, "seconds": seconds, "time": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                             "java": java()[1], "log": text})
    return code, log, seconds, False

#!/usr/bin/env python3
"""Runs arch-gaps.py on a drawn case in a temp jj repo and checks it against the model.

Shared by the test-arch-gaps-*.py files. The gh CLI is a stub on PATH; no network.
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import arch_gaps_model as M

CHECKER = Path(__file__).resolve().parent / "arch-gaps.py"
JJ = shutil.which("jj") or str(Path.home() / ".cargo/bin/jj")
GIT = shutil.which("git") or "/usr/bin/git"
GH_ARGV = ["issue", "view", None, "-R", "holon-space/holon-work", "--json", "state", "-q", ".state"]

GH_STUB = """#!{exe}
import json, os, sys
with open(os.environ["GH_STUB_LOG"], "a") as f:
    f.write(json.dumps(sys.argv[1:]) + "\\n")
state = json.loads(os.environ["GH_STUB_STATES"]).get(sys.argv[3], "OPEN")
if state == "EXIT1":
    sys.stderr.write("gh: could not resolve to an issue\\n")
    sys.exit(1)
print(state)
"""


def make_env(tmp, gh_states):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "JJ_"))}
    home, bindir = tmp / "home", tmp / "bin"
    home.mkdir()
    bindir.mkdir()
    (tmp / "jj.toml").write_text("")
    gh = bindir / "gh"
    gh.write_text(GH_STUB.format(exe=sys.executable))
    gh.chmod(0o755)
    env.update(HOME=str(home), GIT_CONFIG_NOSYSTEM="1", JJ_CONFIG=str(tmp / "jj.toml"), JJ_USER="t",
               JJ_EMAIL="t@example.invalid", GH_STUB_LOG=str(tmp / "gh.log"),
               GH_STUB_STATES=json.dumps(gh_states),
               PATH=os.pathsep.join([str(bindir), str(Path(JJ).parent), str(Path(GIT).parent), env.get("PATH", "")]))
    return env


def sh(cmd, cwd, env):
    r = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, timeout=120)
    assert r.returncode == 0, f"setup command {cmd} failed: {r.stderr}"
    return r.stdout


def write_tree(repo, tree, extra=None):
    files = {f: text for f, (text, _, _) in M.rendered(tree).items()}
    for f, text in {**files, **(extra or {})}.items():
        p = repo / f
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)


def build_repo(case, repo, env):
    repo.mkdir()
    git = [GIT, "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
    sh([GIT, "init", "-q", "-b", "main"], repo, env)
    (repo / ".gitignore").write_text("target/\n")
    readme = repo / M.README[0]
    readme.parent.mkdir(parents=True)
    readme.write_text(M.README[1])
    write_tree(repo, case["base"], case.get("files_base"))
    sh([GIT, "add", "-A"], repo, env)
    sh(git + ["commit", "-q", "-m", "base"], repo, env)
    for f in M.rendered(case["base"]):
        if f not in M.rendered(case["head"]):
            (repo / f).unlink()
    write_tree(repo, case["head"], case.get("files_head"))
    regtext = case.get("reg_text", json.dumps(case["registry"], indent=1) + "\n")
    if not case["reg_alt"]:
        (repo / "docs/Architecture").mkdir(parents=True)
        (repo / "docs/Architecture/gaps.yaml").write_text(regtext)
    sh([GIT, "add", "-A"], repo, env)
    sh(git + ["commit", "-q", "--allow-empty", "-m", "head"], repo, env)
    base_c = sh([GIT, "rev-parse", "HEAD~1"], repo, env).strip()
    head_c = sh([GIT, "rev-parse", "HEAD"], repo, env).strip()
    sh([JJ, "git", "init", "--colocate"], repo, env)
    (repo / "target").mkdir()
    if case["reg_alt"]:
        (repo / "target/gaps-alt.yaml").write_text(regtext)
    jj = [JJ, "--ignore-working-copy"]
    change = {c: sh(jj + ["log", "-r", c, "--no-graph", "-T", "change_id"], repo, env).strip()
              for c in (base_c, head_c)}
    diff = sh(jj + ["diff", "--git", "--context", "0", "--from", base_c, "--to", head_c], repo, env)
    return base_c, head_c, change[base_c], change[head_c], diff


def initial_log(mode, exp):
    """None stands for an absent log file."""
    return {"absent": None, "empty": "", "other": M.OTHER_LOG + "\n", "other-no-nl": M.OTHER_LOG,
            "equal": (exp["log"][0] if exp["log"] else M.OTHER_LOG) + "\n"}[mode]


def run_checker(repo, args, env):
    assert CHECKER.exists(), "arch-gaps.py missing"
    r = subprocess.run([sys.executable, str(CHECKER), *args], cwd=repo, env=env, capture_output=True,
                       text=True, timeout=300)
    return r.returncode, r.stdout, r.stderr


def fail_matches(line, cause):
    if "prefix" in cause and not line.startswith(f"FAIL: {cause['prefix']}"):
        return False
    gid = cause["id"]
    if gid is not None and not re.search(rf"(?<![A-Za-z0-9-]){re.escape(gid)}(?![A-Za-z0-9-])", line):
        return False
    if cause["line"] is not None:
        return any(re.search(rf"{re.escape(f)}:{cause['line']}(?!\d)", line) for f, _ in cause["alts"])
    return not cause["alts"] or any(
        f in line and (n is None or re.search(rf"\b{re.escape(n)}\b", line)) for f, n in cause["alts"])


def expected_log(old, new_lines):
    added = [ln for ln in dict.fromkeys(new_lines) if ln not in old.splitlines()]
    if added and old and not old.endswith("\n"):
        old += "\n"
    return old, added


def check_log(got, old, exp_lines):
    if old is None:
        assert got is not None or not exp_lines, f"log file not created for {exp_lines}"
        if got is None:
            return
        old = ""
    prefix, added = expected_log(old, exp_lines)
    assert got.startswith(prefix), f"log prefix changed:\n{got!r}\nexpected prefix {prefix!r}"
    rest = got[len(prefix):]
    assert rest == "" or rest.endswith("\n"), f"appended log text lacks a final newline: {rest!r}"
    assert sorted(rest.splitlines()) == sorted(added), f"appended log lines {rest.splitlines()} != {added}"


def run_and_check(case, exit2=None):
    """exit2: regexes one 'arch-gaps:' stderr line must all match; None takes the outcome from the model.

    Optional case keys: files_base/files_head (extra raw files), reg_text (registry file text),
    text_fn (rewrites the summary text), dirs (folders created in the repo before the run).
    """
    with tempfile.TemporaryDirectory(prefix="arch-gaps-") as t:
        tmp = Path(t).resolve()
        env = make_env(tmp, {str(c): s for c, s in case["gh"].items()})
        repo = tmp / "repo"
        base_c, head_c, base_ch, head_ch, diff = build_repo(case, repo, env)
        # a lane gate runs with @ = the lane change and stray files beside it; the check must not snapshot them
        sh([JJ, "edit", head_ch], repo, env)
        (repo / "stray-notes.txt").write_text("stray\n")
        head_id = [JJ, "--ignore-working-copy", "log", "--no-graph", "-r", head_ch, "-T", "commit_id"]
        head_before = sh(head_id, repo, env)
        exp = M.expect(case, diff) if exit2 is None else {"exit": 2, "log": []}
        summary = repo / "target" / case["sname"]
        text = M.summary_text(case, base_ch, head_ch)
        summary.write_text(case["text_fn"](text) if "text_fn" in case else text)
        for d in case.get("dirs", ()):
            (repo / d).mkdir(parents=True)
        log = repo / M.LOG
        old = initial_log(case["log"], exp)
        if old is not None:
            log.write_text(old)
        args = ["--base", base_c, "--summary", f"target/{case['sname']}"]
        if case["head_mode"] != "commit":
            args += ["--head", head_c]
        if case["reg_alt"]:
            args += ["--registry", "target/gaps-alt.yaml"]
        code, out, err = run_checker(repo, args, env)
        ctx = f"\nexpected {exp}\nexit={code}\nstdout:\n{out}\nstderr:\n{err}\ndiff:\n{diff}"
        assert "Traceback" not in err + out, "traceback" + ctx
        assert sh(head_id, repo, env) == head_before, "the check rewrote the head commit (working-copy snapshot)" + ctx
        assert code == exp["exit"], f"exit {code} != {exp['exit']}" + ctx
        got_log = log.read_text() if log.exists() else None
        if code == 2:
            msgs = [ln for ln in err.splitlines() if ln.startswith("arch-gaps:")]
            if exit2 is not None:
                assert any(all(re.search(rx, m) for rx in exit2) for m in msgs), \
                    f"no 'arch-gaps:' stderr line matches {exit2}" + ctx
            else:
                assert any(all(tok in m for tok in cause) for m in msgs for cause in exp["ex2"]), \
                "no 'arch-gaps:' stderr line names the exit-2 cause" + ctx
            assert got_log == old, "exit 2 changed the log" + ctx
            return exp
        calls = sorted(json.loads(ln) for ln in (tmp / "gh.log").read_text().splitlines()) \
            if (tmp / "gh.log").exists() else []
        want = sorted([[str(c) if a is None else a for a in GH_ARGV] for c in exp["gh"]])
        assert calls == want, f"gh calls {calls} != {want}" + ctx
        stdout = sorted(ln for ln in out.splitlines() if ln.strip())
        assert stdout == sorted(exp["reports"] + (["arch-gaps: PASS"] if code == 0 else [])), "stdout" + ctx
        if code == 0:
            assert "FAIL:" not in err + out, "FAIL line at exit 0" + ctx
        else:
            lines = err.splitlines()
            heads = [i for i, ln in enumerate(lines) if ln.startswith("arch-gaps: FAIL,")]
            assert heads, "no 'arch-gaps: FAIL,' stderr line" + ctx
            fails = [ln for ln in lines[heads[-1] + 1:] if ln.strip()]
            assert fails and all(ln.startswith("FAIL:") for ln in fails), "FAIL lines are not last" + ctx
            for c in exp["causes"]:
                assert any(fail_matches(ln, c) for ln in fails), f"no FAIL line for {c}" + ctx
            for ln in fails:
                assert any(fail_matches(ln, c) for c in exp["causes"]), f"unexpected FAIL line {ln}" + ctx
        check_log(got_log, old, exp["log"])
        code2, out2, err2 = run_checker(repo, args, env)
        assert code2 == code, f"second run exit {code2} != {code}\n{out2}\n{err2}" + ctx
        assert (log.read_text() if log.exists() else None) == got_log, "second run changed the log" + ctx
        return exp

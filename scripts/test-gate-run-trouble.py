#!/usr/bin/env python3
"""Property (class generator `draw_trouble`): whatever goes wrong around the runner while the tree lives, when `start`
has returned no process of the tree lives. Run beside scripts/test-gate-run.py of the tree in argv[1]."""
import importlib.util, json, os, random, signal, subprocess, sys, tempfile, time
from pathlib import Path
spec = importlib.util.spec_from_file_location("t", Path(sys.argv[1]).resolve() / "scripts/test-gate-run.py")
t = importlib.util.module_from_spec(spec); spec.loader.exec_module(t)
TROUBLES = ["none", "output reader gone", "ps fails", "ps cannot start", "disk full"]
PS = '#!/bin/sh\n[ ! -e "$PS_FAILS" ] || exit 1\nexec /bin/ps "$@"\n'

def draw_trouble(rng):
    kids = lambda d: [t.node(*(kids(d - 1)), ignores=rng.random() < .3, session=rng.random() < .3) for _ in range(rng.randrange(1, 3) if d else 0)]
    return rng.choice(TROUBLES), rng.choice(["ends itself", "TERM to the front"]), kids(2)

def linked(new):
    try: new.symlink_to("/dev/full")
    except FileExistsError: return False  # the runner is writing its record
    return True

def problems(world, trouble, how, kids):
    binf = world.dir / "bin"; binf.mkdir()
    (binf / "ps").write_text(PS); (binf / "ps").chmod(0o755)
    for tool in ("sh", "sleep"): (binf / tool).symlink_to(f"/bin/{tool}")
    # the root waits for the file `go`
    (world.dir / "root.py").write_text(
        "import json,subprocess,sys,time,os\n"
        "for c in json.loads(sys.argv[1]): subprocess.Popen([sys.executable,'node.py',json.dumps(c)],start_new_session=c['session'])\n"
        "open('root-up','w').close()\nwhile not os.path.exists('go'): time.sleep(.02)\n")
    kids = [t.completed(json.loads(json.dumps(k))) for k in kids]
    size = sum(len(t.nodes(k)) for k in kids)
    env = {**os.environ, "PATH": str(binf), "PS_FAILS": str(world.dir / "ps-fails")}
    r, w = os.pipe()
    out = w if trouble == "output reader gone" else open(world.dir / "out", "wb")
    world.front = subprocess.Popen([sys.executable, "driver.py", "start", "g1", sys.executable, "root.py", json.dumps(kids)],
        cwd=world.dir, env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=open(world.dir / "err", "wb"), start_new_session=True)
    os.close(w)
    t.until("the tree", lambda: len(world.pids()) == size)
    folder = next(p.parent for p in world.dir.glob("target/gate-logs/runs/*/processes.json"))
    known = lambda: {pid for pid, _ in json.loads((folder / "processes.json").read_text())["known"]}
    t.until("a reading that holds every process", lambda: known() >= set(world.pids()))
    if trouble == "output reader gone": os.close(r)
    if trouble == "ps fails": (world.dir / "ps-fails").touch()
    if trouble == "ps cannot start": (binf / "ps").rename(binf / "ps-away")
    if trouble == "disk full": t.until("the link to the full disk", lambda: linked(folder / "processes.json.new"))
    time.sleep(3 * t.SAMPLE)
    if how == "ends itself": (world.dir / "go").touch()
    else:
        try: os.kill(world.front.pid, signal.SIGTERM)
        except ProcessLookupError: pass
    time.sleep(1)
    (world.dir / "ps-fails").unlink(missing_ok=True)
    if (binf / "ps-away").exists(): (binf / "ps-away").rename(binf / "ps")
    if (folder / "processes.json.new").is_symlink(): (folder / "processes.json.new").unlink()
    if trouble != "output reader gone": os.close(r)
    rc = world.front.wait(timeout=t.WAIT)
    left = world.living()
    world.want(not left, f"start returned {rc} and {len(left)} of {size} processes of the run live; "
               f"stderr ends: {(world.dir / 'err').read_text().strip().splitlines()[-1:]}")
    if left:
        rc2, text, ran = world.second(); rc3, text3 = world.tool("cancel", "g1")
        world.bad.append(f"(then: a second start exits {rc2}, ran {ran}; cancel exits {rc3}, {len(world.living())} live after it)")
    want = 0 if how == "ends itself" else 143
    if trouble == "none": world.want(rc == want, f"exit {rc}, want {want}")
    elif rc == 0 and how != "ends itself": world.want(False, "a stopped run is green")

def main():
    seed = int(os.environ.get("SEED", random.randrange(2**32))); rng = random.Random(seed); bad = 0
    print(f"SEED={seed}")
    simple = [t.node(ignores=False)]
    cases = [(x, how, simple) for x in TROUBLES for how in ("ends itself", "TERM to the front")]
    cases += [draw_trouble(rng) for _ in range(int(os.environ.get("CASES", 15)))]
    with tempfile.TemporaryDirectory() as scratch:
        for c in cases:
            world = t.World(scratch)
            try: problems(world, *c)
            except (AssertionError, subprocess.TimeoutExpired) as e: world.bad.append(f"{type(e).__name__}: {e}")
            finally: world.sweep()
            print("FAIL" if world.bad else "ok", f"{c[0]}, {c[1]}, {sum(len(t.nodes(k)) for k in c[2])} below the root", *("\n  " + b for b in world.bad), flush=True)
            bad += bool(world.bad)
    print(f"trouble: {bad} of {len(cases)} cases red (SEED={seed})")
    sys.exit(bool(bad))
main()

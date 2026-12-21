#!/usr/bin/env python3
"""How fast does disk space come back? Polls free space while node_modules is deleted.
usage: space_curve.py PROJECT_DIR [RUNS] [LABEL=PURGEON_BINARY ...]
PROJECT_DIR (with a node_modules, e.g. a real `npm i --ignore-scripts`) is only copied.
Every delete runs on that copy, in a fresh mktemp folder that also holds the cache and trash.
Free space is a whole-disk number: keep the disk quiet."""
import os, shutil, signal, statistics, subprocess, sys, tempfile, time

src = os.path.abspath(sys.argv[1])
if not os.path.isdir(f"{src}/node_modules"):
    sys.exit("PROJECT_DIR has no node_modules")
signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))  # still clean up
runs = int(sys.argv[2]) if len(sys.argv) > 2 else 3
here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
bins = dict(a.split("=", 1) for a in sys.argv[3:]) or {"purgeon": f"{here}/target/release/purgeon"}
base = tempfile.mkdtemp(prefix="purgeon-curve.")
run, trash = f"{base}/run", f"{base}/cache/purgeon/.purgeon-trash"
env = dict(os.environ, XDG_CACHE_HOME=f"{base}/cache", HOME=f"{base}/home")
cmds = {k: [os.path.abspath(b), "delete-all", run, "-t", "node_modules", "-y", "--json"] for k, b in bins.items()}
cmds["rm -rf"] = ["rm", "-rf", f"{run}/p/node_modules"]
if shutil.which("npkill"):
    cmds["npkill"] = ["npkill", "-d", run, "-t", "node_modules", "--delete-all", "-y", "--json"]
marks = (0.5, 0.8, 0.98)


def free():
    v = os.statvfs(base)
    return v.f_bfree * v.f_frsize


def one(cmd):
    before = free()
    os.makedirs(run)
    subprocess.run(["cp", "-R", src, f"{run}/p"], check=True)
    os.sync()
    time.sleep(0.3)
    full = free()
    hit, returned, t = {}, None, time.time()
    p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    while (returned is None or marks[-1] not in hit) and time.time() - t < 120:
        now, back = time.time() - t, (free() - full) / max(before - full, 1)
        if returned is None and p.poll() is not None:
            returned = now
        for m in marks:
            if back >= m:
                hit.setdefault(m, now)
        time.sleep(0.001)
    p.wait()
    while os.path.isdir(trash) and len(os.listdir(trash)) > 1:
        time.sleep(0.01)
    assert not os.path.exists(f"{run}/p/node_modules"), f"not deleted by {cmd}"
    shutil.rmtree(run)
    return [returned] + [hit.get(m, float("nan")) for m in marks]


try:
    res = {k: [] for k in cmds}
    for _ in range(runs):
        for k, c in cmds.items():  # interleaved, so disk noise hits all of them
            res[k].append(one(c))
    print(f"median of {runs}, seconds   returns   50 %    80 %    98 % of the space free   (50 %: min-max)")
    for k, v in res.items():
        med = [statistics.median(c) for c in zip(*v)]
        half = [r[1] for r in v]
        print(f"  {k:<22}" + "".join(f"{m:8.3f}" for m in med) + f"   ({min(half):.3f}-{max(half):.3f})")
finally:
    shutil.rmtree(base, ignore_errors=True)

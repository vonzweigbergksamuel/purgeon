#!/usr/bin/env python3
"""Folders deleted one by one in the TUI (space, down, space, ...) against one batch.
usage: tui_deletes.py [FOLDERS=24] [RUNS=3] [LABEL=PURGEON_BINARY ...]
Seconds until every folder is gone and all of its space is free. Pressing the keys takes
0.06 s per folder, so the time after the last key is shown too. The batch is timed as a whole
command, against `rm -rf` (no search) and npkill, if installed, on the same files.
Everything happens in a fresh mktemp folder with a sentinel file, on synthetic node_modules,
with the cache and trash in there too. Stops a run after 120 s."""
import fcntl, glob, os, pty, re, select, shutil, signal, struct, subprocess, sys, tempfile, termios, time

FILES, LIMIT = 1500, 120
nums = [int(a) for a in sys.argv[1:] if "=" not in a]
folders, runs = (nums + [24, 3][len(nums):])[:2]
here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
bins = dict(a.split("=", 1) for a in sys.argv[1:] if "=" in a) or {"purgeon": f"{here}/target/release/purgeon"}
signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))  # still clean up
base = tempfile.mkdtemp(prefix="purgeon-tui.")
sentinel = f"{base}/.purgeon-bench"
open(sentinel, "w").close()
run, cache = f"{base}/run", f"{base}/cache"
trash = f"{cache}/purgeon/.purgeon-trash"
env = dict(os.environ, XDG_CACHE_HOME=cache, HOME=f"{base}/home", TERM="xterm-256color")


def fixture():
    for p in range(folders):
        nm = f"{run}/project{p}/node_modules"
        for f in range(FILES):
            d = f"{nm}/pkg{f // 60}/{('dist', 'dist/esm', 'dist/cjs', 'src', 'types')[f % 5]}"
            if f % 60 < 5:
                os.makedirs(d, exist_ok=True)
            with open(f"{d}/m{f}.js", "wb") as h:
                h.write(b"x" * (200 + (f * 37) % 3500))
        open(f"{nm}/.package-lock.json", "w").close()
        open(f"{run}/project{p}/package.json", "w").close()


def in_projects():
    return glob.glob(f"{run}/project*/node_modules")


def busy():
    return bool(in_projects()) or os.path.isdir(trash) and any(e != ".purgeon-trash" for e in os.listdir(trash))


def one_by_one(exe):
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 140, 0, 0))
        os.execve(exe, [exe, run, "-t", "node_modules", "--no-index"], env)
    screen = b""

    def pump(secs):  # keep reading, or the TUI blocks on a full terminal
        nonlocal screen
        end = time.time() + secs
        while (left := end - time.time()) > 0:
            if select.select([fd], [], [], left)[0]:
                screen += os.read(fd, 1 << 16)

    try:
        t0 = time.time()
        while not re.search("✓ (scanned in|[0-9])".encode(), screen):  # the latter is v0.1.0
            pump(0.02)
            if time.time() - t0 > LIMIT:
                sys.exit("the TUI did not finish its search")
        os.write(fd, b"m")  # Manual, one list of every folder (v0.1.0 starts there)
        pump(0.1)
        t0 = typed = time.time()
        # Again from the top if a key got lost: space does nothing on a folder that is going.
        while in_projects() and time.time() - t0 < LIMIT:
            for key in b" j" * folders:
                os.write(fd, bytes([key]))
                pump(0.03)
            typed = time.time()
            os.write(fd, b"g")
            pump(0.03)
        while busy() and time.time() - t0 < LIMIT:
            pump(0.01)
        return time.time() - t0, time.time() - typed
    finally:
        os.kill(pid, signal.SIGKILL)
        os.close(fd)
        os.waitpid(pid, 0)


def batch(*cmd):
    t0 = time.time()
    subprocess.run(cmd, env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return time.time() - t0, None


def purgeon(exe):
    return batch(exe, "delete-all", run, "-t", "node_modules", "-y", "--json", "--no-index")


def rm(_):
    return batch("rm", "-rf", *in_projects())


def npkill(exe):
    return batch(exe, "-d", run, "-t", "node_modules", "--delete-all", "-y", "--json")


rows = [(label, os.path.abspath(exe), name, how) for label, exe in bins.items()
        for name, how in (("one by one in the TUI", one_by_one), ("one batch (delete-all)", purgeon))]
rows.append(("rm -rf", None, "one batch, no search", rm))
if shutil.which("npkill"):
    rows.append(("npkill", shutil.which("npkill"), "one batch", npkill))
try:
    print(f"{folders} node_modules, {folders * FILES} files, best of {runs}")
    for label, exe, name, how in rows:
        took = []
        for _ in range(runs):
            fixture()
            took.append(how(exe))
            if busy():
                sys.exit(f"{label}, {name}: not finished after {LIMIT} s")
        best, after = min(took)
        rest = f"   {after:.2f}s after the last key" if after is not None else ""
        print(f"  {label:<12} {name:<24} best {best:6.2f}s{rest}   all {' '.join(f'{t:.2f}' for t, _ in took)}", flush=True)
finally:
    if os.path.isfile(sentinel):
        shutil.rmtree(base, ignore_errors=True)

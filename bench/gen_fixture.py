#!/usr/bin/env python3
"""Deterministic fake workspace: projects with realistic-ish node_modules trees.
usage: gen_fixture.py DIR PROJECTS PKGS_PER_PROJECT FILES_PER_PKG"""
import os, random, sys

root, projects, pkgs, files = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
if not os.path.exists(os.path.join(root, ".vampkill-bench")):
    sys.exit("refusing: target has no .vampkill-bench sentinel")
rnd = random.Random(42)
for p in range(projects):
    proj = os.path.join(root, f"team{p % 8}", f"project{p}")
    os.makedirs(os.path.join(proj, "src"), exist_ok=True)
    open(os.path.join(proj, "package.json"), "w").write('{"name":"p%d"}' % p)
    open(os.path.join(proj, "src", "index.ts"), "w").write("export {}\n")
    nm = os.path.join(proj, "node_modules")
    for k in range(pkgs):
        # scoped and nested packages, a few levels deep, like real installs
        name = f"@scope{k % 5}/pkg{k}" if k % 3 == 0 else f"pkg{k}"
        base = os.path.join(nm, name)
        for f in range(files):
            sub = ("dist", "dist/esm", "dist/cjs", "src", "types")[f % 5]
            d = os.path.join(base, sub)
            os.makedirs(d, exist_ok=True)
            with open(os.path.join(d, f"m{f}.js"), "wb") as fh:
                fh.write(b"/*x*/" * rnd.randint(20, 3000))
        open(os.path.join(base, "package.json"), "w").write("{}")
        if k % 7 == 0:
            inner = os.path.join(base, "node_modules", "dep", "lib")
            os.makedirs(inner, exist_ok=True)
            open(os.path.join(inner, "index.js"), "w").write("x" * 900)
    os.makedirs(os.path.join(nm, ".bin"), exist_ok=True)
    os.symlink("../pkg1/dist/m0.js", os.path.join(nm, ".bin", "tool"))
    open(os.path.join(nm, ".package-lock.json"), "w").write("{}")

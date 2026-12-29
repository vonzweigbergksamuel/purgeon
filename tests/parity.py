#!/usr/bin/env python3
"""Parity tests: npkill 1.0 is the oracle. Each test builds a fixture, runs npkill and vampkill
on it, and compares what they report and delete. Most tests come from purgeon's tests/parity.rs.

usage: tests/parity.py PROGRAM [TEST_NAME...]
npkill is taken from $VAMPKILL_NPKILL or PATH; without it the tests fail."""
import os, shutil, sys, unittest

from harness import PROGRAM, Case, du, listing, main, parse

NPKILL = os.environ.get("VAMPKILL_NPKILL") or shutil.which("npkill")
if not NPKILL:
    sys.exit("npkill not found: npm install --global --ignore-scripts npkill@1.0.0")


class Parity(Case):
    def setUp(self):
        self.fixture = fx = self.fx("parity")
        self.work, self.home = fx.work, fx.home
        self.p, self.dir, self.file, self.project = fx.p, fx.dir, fx.file, fx.project

    def run_tool(self, args):
        # In `tmp` there is no .npkillrc, and npkill's log files stay in the fixture.
        out = self.fixture.command(args, cwd=self.fixture.tmp)
        self.assertEqual(out.returncode, 0, out.stderr)
        return parse(out.stdout)

    def npkill(self, root, *args):
        return self.run_tool([NPKILL, "-d", root, *args, "--json"])

    def vampkill(self, command, root, *args):
        return self.run_tool([PROGRAM, command, root, *args, "--json", "--npkill-format"])

    def compare(self, *args, root=None):
        """The same folders and the same flags; each tool's sizes follow its own formula."""
        root = root or self.work
        theirs, ours = (
            {r["path"]: r for r in doc["results"]}
            for doc in (self.npkill(root, *args), self.vampkill("scan", root, *args))
        )
        self.assertEqual(sorted(theirs), sorted(ours))
        for path, r in theirs.items():
            files, folders = du(path)
            self.assertEqual(r["riskAnalysis"]["isSensitive"], ours[path]["riskAnalysis"]["isSensitive"], path)
            self.assertEqual(ours[path]["size"], files, f"{path}: not the size du gives")
            if r["size"]:  # npkill adds 4096 per folder below it
                self.assertEqual(r["size"], files + folders * 4096, f"{path}: npkill's formula changed")
        return theirs

    def test_basic_nested_and_root(self):
        self.project("a", 3, 4)
        self.project("b/c/d", 2, 2)
        self.file("a/node_modules/pkg0/node_modules/x/i.js", 100)  # nested: not reported
        self.dir("empty/node_modules")
        self.assertEqual(len(self.compare("-t", "node_modules")), 3)
        # Starting inside a target never reports the root itself.
        self.compare("-t", "node_modules", root=self.p("a/node_modules"))

    def test_multiple_targets(self):
        self.project("a")
        self.dir("a/.turbo/cache", "b/dist/x", "c/build")
        self.assertEqual(len(self.compare("-t", "node_modules,dist,build")), 3)

    def test_node_profile_rules(self):
        self.project("app")
        self.dir("app/.angular/cache", "nx/.nx/cache", "next/.next/static", "nuxt/.nuxt/x", "kit/.svelte-kit/out",
                 "vite/.vite/deps", "turbo/.turbo/cache", "parcel/.parcel-cache/x", "sb/.storybook")
        for f in ("nx/nx.json", "next/package.json", "nuxt/package.json", "nitro/.output/nitro.json", "kit/package.json",
                  "turbo/turbo.jsonc", "parcel/package.json", "sb/package.json", "sb/storybook-static/index.html",
                  "sb/storybook-static/iframe.html", "docs/.docusaurus/DONT-EDIT-THIS-FOLDER",
                  "cov1/coverage/lcov.info", "cov2/coverage/clover.xml"):
            self.file(f)
        # The right name, but the rules do not hold: a normal folder, so it is searched.
        self.dir("neg/.nx/a", "neg/.next/a", "neg/.output/a", "neg/.vite/a", "neg/.turbo/a")
        self.file("neg2/storybook-static/index.html")
        self.project("neg/coverage/inner")
        self.assertEqual(len(self.compare()), 15)
        self.compare("-p", "node")

    def test_all_profiles_rules(self):
        self.dir(*(f"{d}/x" for d in (
            "py/__pycache__", "py/.pytest_cache", "py2/.venv", "py3/env", "rs/target", "mvn/target", "gradle/build",
            "gradle/.gradle", "net/obj", "ex/_build", "ex/deps", "hs/dist-newstyle", "hs/.stack-work", "sc/.bloop",
            "cm/CMakeFiles", "cm2/cmake-build-debug", "unity/Library", "unreal/Intermediate", "gd/.godot",
            "clj/.cpcache", "elm/elm-stuff", "php/vendor", "dart/.dart_tool", "swift/.build", "zig/zig-out",
            "tf/.terraform")))
        for f in ("py/.pytest_cache/CACHEDIR.TAG", "py2/.venv/pyvenv.cfg", "py3/env/pyvenv.cfg",
                  "net/obj/project.assets.json", "hs/dist-newstyle/cache", "cm2/cmake-build-debug/CMakeCache.txt",
                  "php/vendor/autoload.php", "rs/Cargo.toml", "mvn/pom.xml", "gradle/build.gradle", "ex/mix.exs",
                  "sc/build.sbt", "cm/CMakeCache.txt", "gd/project.godot", "clj/deps.edn", "elm/elm.json",
                  "php/composer.json", "dart/pubspec.yaml", "swift/Package.swift", "zig/build.zig",
                  "tf/.terraform.lock.hcl"):
            self.file(f, 3)
        self.dir("unity/Assets", "unity/ProjectSettings", "unreal/Config", "unreal/Content")
        self.dir("n/target/x", "n/build/x", "n/obj/x", "n/vendor/x", "n/deps/x", "n/Library/x", "n/env/x",
                 "n/.pytest_cache/x")
        self.assertEqual(len(self.compare("-p", "all")), 26)
        self.assertEqual(len(self.compare("-p", "python,rust")), 5)

    def test_older_than_spares_projects_with_edited_files(self):
        for p in ("active", "old"):
            self.project(p)
            self.file(f"{p}/src/deep/main.ts", 10)
        self.fixture.age()
        self.file("active/src/deep/main.ts", 11)
        self.assertEqual(len(self.compare("-t", "node_modules")), 2)
        self.assertEqual(list(self.compare("-t", "node_modules", "--older-than", "90")), [self.p("old/node_modules")])

    def test_default_ignored_and_excludes(self):
        self.project("a")
        for d in (".git", ".cache", ".venv", ".idea", ".bun", "venv", "__pycache__x"):
            self.project(f"repo/{d}/p")
        self.project("skip/p")
        self.project("deep/skip/p")
        for more in ((), ("--no-ignore-default",), ("-E", "skip"), ("-E", "node_modules")):
            with self.subTest(more):
                self.compare("-t", "node_modules", *more)

    def test_symlinks_and_permissions(self):
        self.project("a", 2, 2)
        self.project("other")
        self.dir("b")
        os.symlink(self.p("other/node_modules"), self.p("b/node_modules"))
        os.symlink(self.p("other"), self.p("link-to-other"))
        os.symlink("/nonexistent", self.p("a/node_modules/pkg0/dangling"))
        self.project("locked/p")
        os.chmod(self.p("locked"), 0)
        try:
            self.assertEqual(len(self.compare("-t", "node_modules")), 3 if os.geteuid() == 0 else 2)
        finally:
            os.chmod(self.p("locked"), 0o755)

    def test_sensitive_rules(self):
        for rel in (".config/app", ".local/share/app", "Library/Application Support/app", ".cache/app",
                    ".npm/_npx/abc", ".pnpm/x", ".hidden/tool", "code/proj", "code/.dotdir/proj",
                    "Applications/Thing.app/Contents/Resources/app"):
            self.file(os.path.join(self.home, rel, "node_modules/x/i.js"), 1)
        few = self.compare("-t", "node_modules", root=self.home)
        more = self.compare("-t", "node_modules", "--include-sensitive", root=self.home)
        self.assertLess(len(few), len(more))

    def test_json_schema(self):
        self.project("a")
        docs = self.npkill(self.work, "-t", "node_modules"), self.vampkill("scan", self.work, "-t", "node_modules")
        for get in (lambda d: d, lambda d: d["meta"], lambda d: d["results"][0],
                    lambda d: d["results"][0]["riskAnalysis"]):
            self.assertEqual(*(sorted(get(d)) for d in docs))

    def test_delete_all_same_result(self):
        trees = [self.p("for-npkill"), self.p("for-vampkill")]
        for t in trees:
            for i in range(6):
                self.project(f"{t}/p{i}", 3, 3)
            self.project(f"{t}/.git/x")  # not entered: must survive
            self.dir(f"{t}/q")
            self.file(f"{t}/p0/src-keep/keep.txt", 10)
            os.symlink(f"{t}/p0/src-keep", f"{t}/p1/node_modules/link")
        before = listing(trees[0])
        for dry in (True, False):
            args = ["-t", "node_modules", "-y"] + ["--dry-run"] * dry
            theirs = self.npkill(trees[0], "--delete-all", *args)
            ours = self.vampkill("delete-all", trees[1], *args)
            found = [sorted(os.path.relpath(r["path"], t) for r in d["results"]) for d, t in zip((theirs, ours), trees)]
            self.assertEqual(*found)
            self.assertEqual(*map(listing, trees))
            if dry:
                self.assertEqual(listing(trees[1]), before, "a dry run changed something")
        self.assertIn("p0/src-keep/keep.txt", listing(trees[1]))
        self.assertNotIn("p1/node_modules", listing(trees[1]))


if __name__ == "__main__":
    main(Parity)

#!/usr/bin/env python3
"""Black-box tests of the program: the command line, the JSON, every rule for deleting, the
background process, Ctrl-C and the TUI. Most tests come from purgeon's tests/cli.rs.

usage: tests/cli.py PROGRAM [TEST_NAME...]"""
import os, shlex, shutil, signal, subprocess, tempfile, time, unittest

from harness import (
    LINUX, MACOS, PROGRAM, WAIT, Case, Term, du_files, exists, listing, main, parse, paths, read, trash_entries,
    wait_gone, wait_trash_empty, wait_until, write,
)

MODES = (), ("--background",)
needs_other_disk = unittest.skipUnless(MACOS or os.path.isdir("/dev/shm"), "needs hdiutil (macOS) or /dev/shm")


def order(j):
    return [r["path"] for r in j["results"]]


class Cli(Case):

    # ───────────── finding ─────────────

    def test_finds_node_modules_and_reports_exact_du_size(self):
        fx = self.fx("find")
        a = fx.project("a", 5, 7)
        b = fx.project("deep/er/b", 3, 4)
        j, code = fx.json("scan", "-t", "node_modules")
        self.assertEqual(code, 0)
        self.assertEqual(paths(j["results"]), [a, b])
        for r in j["results"]:
            self.number(r["bytes"], du_files(r["path"]), f"size of {r['path']}")
        self.number(j["total_bytes"], du_files(a) + du_files(b))

    def test_does_not_report_nested_targets(self):
        fx = self.fx("nested")
        nm = fx.project("a", 2, 2)
        fx.file("a/node_modules/pkg0/node_modules/inner/index.js", 10)
        j, _ = fx.json("scan", "-t", "node_modules")
        self.assertEqual(paths(j["results"]), [nm])
        # … but the nested one is counted in the parent's size
        self.number(j["results"][0]["bytes"], du_files(nm))

    def test_empty_tree_gives_empty_result(self):
        fx = self.fx("empty")
        j, code = fx.json("scan")
        self.assertEqual(code, 0)
        self.number(j["count"], 0)
        self.assertEqual(j["results"], [])

    def test_many_projects_are_all_found_with_correct_sizes(self):
        fx = self.fx("many")
        want = sorted(fx.project(f"g{i % 7}/p{i}", 3, 3) for i in range(60))
        for threads in ("1", "3", "16"):
            j, _ = fx.json("scan", "-t", "node_modules", "-j", threads)
            self.assertEqual(paths(j["results"]), want, f"threads={threads}")
            self.number(j["total_bytes"], sum(map(du_files, want)), f"threads={threads}")

    def test_multiple_targets_and_shortcut(self):
        fx = self.fx("targets")
        nm = fx.project("web", 1, 1)
        fx.file("web/turbo.json", 2)  # npkill rule: .turbo only next to turbo.json(c)
        turbo = fx.dir("web/.turbo")
        next_ = fx.dir("web/.next")
        j, _ = fx.json("scan", "-t", ".turbo,.next")
        self.assertEqual(paths(j["results"]), sorted([turbo, next_]))
        j, _ = fx.json("scan", "--node-modules")
        self.assertEqual(paths(j["results"]), [nm])
        j, _ = fx.json("scan")  # the default profile, node, has all three
        self.number(j["count"], 3)

    def test_profiles_and_marker_files(self):
        fx = self.fx("profiles")
        fx.dir("rs/target/release")
        fx.file("rs/Cargo.toml", 5)
        fx.dir("notrust/target/x")  # no Cargo.toml: must not match
        pyc = fx.dir("py/__pycache__")
        j, _ = fx.json("scan", "-p", "rust,python")
        self.assertEqual(paths(j["results"]), sorted([fx.p("rs/target"), pyc]))
        self.assertEqual(fx.run("scan", "-p", "nope").returncode, 2)

    def test_contains_rules_dotnet_and_vite(self):
        fx = self.fx("contains")
        obj = fx.dir("app/obj")
        fx.file("app/obj/project.assets.json", 5)
        fx.dir("other/obj/x")  # no project.assets.json inside: not a build folder
        j, _ = fx.json("scan", "-p", "dotnet")
        self.assertEqual(paths(j["results"]), [obj])
        fx.dir("web/.vite/deps")
        fx.dir("web2/.vite/other")
        j, _ = fx.json("scan", "-t", ".vite", "-p", "node")  # last wins: node profile
        self.assertIn(fx.p("web/.vite"), paths(j["results"]))
        self.assertFalse([p for p in paths(j["results"]) if "web2" in p])

    def test_failed_candidate_is_scanned_as_a_normal_folder(self):
        # npkill R21: `coverage` without a coverage file is entered like any folder
        fx = self.fx("r21")
        inner = fx.project("coverage/x", 1, 1)
        j, _ = fx.json("scan")
        self.assertEqual(paths(j["results"]), [inner])

    def test_symlinks_are_never_followed_or_reported(self):
        fx = self.fx("symlink")
        real = fx.project("real", 1, 1)
        outside = self.fx("symlink-outside")
        out_nm = outside.project("x", 1, 1)
        os.symlink(outside.p("x"), fx.p("link-to-outside"))  # dir symlink: not followed
        fx.dir("proj")
        os.symlink(out_nm, fx.p("proj/node_modules"))  # a symlink *named* node_modules
        j, _ = fx.json("scan", "-t", "node_modules")
        self.assertEqual(paths(j["results"]), [real])

    def test_excludes_hidden_and_default_ignores(self):
        fx = self.fx("exclude")
        a = fx.project("a", 1, 1)
        b = fx.project("skipme/b", 1, 1)
        h = fx.project(".hidden/c", 1, 1)
        g = fx.project("repo/.git/d", 1, 1)
        j, _ = fx.json("scan", "-t", "node_modules", "-E", "skipme")
        self.assertEqual(paths(j["results"]), sorted([a, h]))
        j, _ = fx.json("scan", "-t", "node_modules", "-x")
        self.assertEqual(paths(j["results"]), sorted([a, b]))
        j, _ = fx.json("scan", "-t", "node_modules", "--no-ignore-default")
        self.assertIn(g, paths(j["results"]))

    def test_sensitive_paths_hidden_unless_included(self):
        fx = self.fx("sensitive")
        ok = fx.project("code/a", 1, 1)
        app = fx.project("Thing.app/Contents/Resources/app", 1, 1)
        ext = fx.project("editor/extensions/foo", 1, 1)
        j, _ = fx.json("scan", "-t", "node_modules")
        self.assertEqual(paths(j["results"]), [ok])
        j, _ = fx.json("scan", "-t", "node_modules", "--include-sensitive")
        self.assertIn(app, paths(j["results"]))
        self.assertIn(ext, paths(j["results"]))
        for r in j["results"]:
            self.assertIs(r["risky"], r["path"] != ok, r["path"])

    def test_a_home_behind_a_symlink_is_still_the_home(self):
        fx = self.fx("home-link")
        link = f"{fx.root}/link"
        os.symlink(fx.home, link)
        config = os.path.dirname(fx.file(f"{fx.home}/.config/node_modules/x.js"))
        store = self.store(fx, ".pnpm-store")
        free = fx.project(f"{fx.home}/code/a")
        args = "delete", "--dry-run", "-t", "node_modules,.pnpm-store", config, store, free
        for home in fx.home, link, f"{link}/":
            fx.file(f"{store}/v10/links/x")
            j, code = fx.json(*args, env={"HOME": home})
            self.assertEqual((code, paths(j["refused"]), paths(j["would_delete"])), (1, sorted([config, store]), [free]), home)
            self.assertEqual(paths(fx.json("scan", link, env={"HOME": home})[0]["results"]), [free], home)
            shutil.rmtree(f"{store}/v10/links")
            j, _ = fx.json(*args, env={"HOME": home})
            self.assertEqual(paths(j["refused"]), [config], home)
        # one that is not there, or not set, breaks nothing
        for home in f"{fx.root}/gone", "home", "":
            j, code = fx.json("delete", "--dry-run", free, env={"HOME": home})
            self.assertEqual((code, paths(j["would_delete"])), (0, [free]), home)
            self.assertFalse(exists(f"{fx.root}/gone"))

    def test_home_library_is_skipped(self):
        fx = self.fx("library")
        fx.dir(f"{fx.home}/Library/Application Support/x/node_modules/a", f"{fx.home}/code/p/node_modules/a")
        j, _ = fx.json("scan", "-t", "node_modules", cwd=fx.home)
        self.assertEqual(paths(j["results"]), [f"{fx.home}/code/p/node_modules"])

    def test_unreadable_directories_do_not_break_the_scan(self):
        fx = self.fx("perm")
        a = fx.project("a", 1, 1)
        locked = fx.dir("locked")
        fx.project("locked/b", 1, 1)
        os.chmod(locked, 0o000)
        try:
            j, code = fx.json("scan", "-t", "node_modules")
        finally:
            os.chmod(locked, 0o755)
        self.assertEqual(code, 0)
        self.assertIn(a, paths(j["results"]))

    def test_weird_names_are_valid_json(self):
        fx = self.fx("names")
        p = fx.project('spaces and "quotes" \\ ünïcødé 🚀/x', 1, 1)
        j, _ = fx.json("scan", "-t", "node_modules")
        self.assertEqual(paths(j["results"]), [p])

    def test_paths_that_are_not_utf8_are_valid_json(self):
        fx = self.fx("lossy")
        j, code = fx.json("delete", b"caf\xe9/node_modules", b"\xe2\x82-\xff\xfe")
        self.assertEqual(code, 1)
        self.assertEqual(paths(j["refused"]), [fx.p("\ufffd-\ufffd\ufffd"), "caf\ufffd/node_modules"])
        if LINUX:  # macOS refuses to create such a folder
            fx.project(os.fsdecode(b"caf\xe9"))
            shown = fx.p("caf\ufffd/node_modules")
            j, _ = fx.json("scan", "-d", b"caf\xe9")
            self.assertEqual((j["root"], paths(j["results"])), (fx.p("caf\ufffd"), [shown]))
            j, _ = fx.json("scan", "--npkill-format")
            self.assertEqual(paths(j["results"]), [shown])
            for args in ([], ["--npkill-format"]):
                line = parse(fx.run("scan", "--ndjson", *args).stdout.splitlines()[0])
                self.assertEqual((line["result"] if args else line)["path"], shown)
            j, code = fx.json("delete", b"caf\xe9/node_modules")
            self.assertEqual((paths(j["deleted"]), code), ([shown], 0))

    # ───────────── filters, sorting, output ─────────────

    def test_sort_min_size_limit(self):
        fx = self.fx("sort")
        small = fx.project("small", 1, 1)
        big = fx.project("big", 10, 10)
        mid = fx.project("mid", 4, 4)
        j, _ = fx.json("scan", "-t", "node_modules", "-s", "size")
        self.assertEqual(order(j), [big, mid, small])
        j, _ = fx.json("scan", "-t", "node_modules", "-s", "path")
        self.assertEqual(order(j), [big, mid, small])  # big < mid < small alphabetically too
        j, _ = fx.json("scan", "-t", "node_modules", "--limit", "1")
        self.assertEqual(paths(j["results"]), [big])
        j, _ = fx.json("scan", "-t", "node_modules", "--min-size", str(du_files(mid)))
        self.assertEqual(paths(j["results"]), sorted([big, mid]))

    def test_min_size_units(self):
        fx = self.fx("units")
        fx.project("a", 1, 1)
        for arg, n in (("1KB", 1), ("100MB", 0), ("0.5k", 1), ("1GiB", 0)):
            j, _ = fx.json("scan", "-t", "node_modules", "--min-size", arg)
            self.number(j["count"], n, arg)
        self.assertEqual(fx.run("scan", "--min-size", "lots").returncode, 2)

    def test_older_than_and_age_sort(self):
        fx = self.fx("age")
        old = fx.project("old", 1, 1)
        fx.project("new", 1, 1)
        subprocess.run(["touch", "-t", "202501010000", fx.p("old"), fx.p("old/package.json")], check=True)
        j, _ = fx.json("scan", "-t", "node_modules", "--older-than", "90")
        self.assertEqual(paths(j["results"]), [old])
        self.assertIs(type(j["results"][0]["age_days"]), int)
        self.assertGreaterEqual(j["results"][0]["age_days"], 90)
        j, _ = fx.json("scan", "-t", "node_modules", "-s", "age")
        self.assertEqual(order(j)[0], old)

    def test_an_edited_source_file_makes_a_project_young(self):
        fx = self.fx("age-edited")
        active, old = fx.project("active"), fx.project("old")
        fx.file("active/src/deep/main.ts", 10)
        fx.age()
        j, _ = fx.json("scan")
        self.assertEqual([r["age_days"] > 2000 for r in j["results"]], [True, True])
        fx.file("active/src/deep/main.ts", 11)  # the times of its folders stay as they were
        j, _ = fx.json("scan", "-s", "path")
        self.assertEqual(order(j), [active, old])
        self.number(j["results"][0]["age_days"], 0)
        self.assertGreater(j["results"][1]["age_days"], 2000)
        filter_ = "--older-than", "90"
        j, _ = fx.json("scan", *filter_)
        self.assertEqual(paths(j["results"]), [old])
        out = fx.run("scan", "--ndjson", *filter_).stdout
        self.assertEqual([parse(line).get("path") for line in out.splitlines()], [old, None])
        j, _ = fx.json("delete-all", "-y", *filter_)
        self.assertEqual(paths(j["deleted"]), [old])
        self.assertTrue(exists(active))

    def test_a_folder_named_with_the_one_around_it_belongs_to_the_project_above(self):
        fx = self.fx("age-bundle")
        bundle = fx.dir("app/vendor/bundle/ruby")
        fx.file("app/Gemfile")
        fx.file("app/lib/x.rb", 10)
        fx.age()
        args = "delete-all", "-p", "ruby", "--older-than", "90", "--dry-run"
        self.assertEqual(paths(fx.json(*args)[0]["would_delete"]), [os.path.dirname(bundle)])
        fx.file("app/lib/x.rb", 11)
        self.assertEqual(fx.json(*args)[0]["would_delete"], [])

    @unittest.skipIf(os.geteuid() == 0, "root may read everything")
    def test_the_age_is_unknown_when_a_part_cannot_be_read(self):
        fx = self.fx("age-closed")
        old = fx.project("old")
        fx.file("src-closed/src/x.js", 10)
        fx.file("repo/apps/x.js", 10)
        for p in "src-closed", "repo/a", "git-closed":
            fx.project(p)
        for p in "repo", "git-closed":
            fx.git(p, "init", "-q")
        fx.git("git-closed", "commit", "-q", "--allow-empty", "-m", "a")
        store = self.store(fx, ".pnpm-store")
        fx.age()
        subprocess.run(["find", store, "-exec", "touch", "-t", "202001010000", "{}", "+"], check=True)
        filters = "--older-than", "90"
        everything = paths(fx.json("scan", *filters)[0]["results"])
        self.assertEqual(everything, sorted(fx.p(f"{p}/node_modules") for p in ("old", "src-closed", "repo/a", "git-closed")))
        closed = [fx.p(p) for p in ("src-closed/src", "repo/apps", "git-closed/.git")] + [f"{store}/v10/files"]
        for d in closed:
            os.chmod(d, 0)
        try:
            self.assertEqual(paths(fx.json("scan", *filters)[0]["results"]), [old])
            j, _ = fx.json("scan", "-s", "age")
            self.assertEqual(order(j)[0], old)  # unknown is not oldest
            self.assertEqual([r["age_days"] for r in j["results"][1:]], [None] * 3)
            self.assertEqual(fx.json("scan", fx.home, "-t", ".pnpm-store", "--include-sensitive", *filters)[0]["results"], [])
            t = Term(fx, "-t", "node_modules")
            t.wait_for("scanned in")
            t.press("\r")  # Safe
            t.wait_for("in 1 of 1 folder will be deleted")
            t.press("q")
            t.wait()
            j, _ = fx.json("delete-all", "-y", *filters)
            self.assertEqual(paths(j["deleted"]), [old])
        finally:
            for d in closed:
                os.chmod(d, 0o755)

    def test_activity_in_the_repository_makes_its_projects_young(self):
        fx = self.fx("age-git")
        fx.project("repo/packages/a")
        old = fx.project("other")
        fx.git(fx.dir("repo"), "init", "-q")
        fx.age()
        fx.file("repo/.git/logs/HEAD")
        j, _ = fx.json("scan", "--older-than", "90")
        self.assertEqual(paths(j["results"]), [old])
        # also when the search starts below the repository
        j, _ = fx.json("scan", fx.p("repo/packages"), "--older-than", "90")
        self.assertEqual(j["results"], [])

    def test_a_refusal_in_the_npkill_format_is_a_failure(self):
        fx = self.fx("npkill-refused")
        nm = fx.project("a")
        src = fx.dir("a/src")
        for dry_run in ["--dry-run"], []:
            j, code = fx.json("delete", "--npkill-format", *dry_run, nm, src)
            self.assertEqual(code, 1)
            self.assertEqual([r["path"] for r in j["results"]], [nm, src])
            taken, refused = (r["deletion"] for r in j["results"])
            self.assertIs(taken["success"], True)
            self.assertIs(refused["success"], False)
            self.assertIn("not one of the targets", refused["error"])
        self.assertTrue(exists(src))
        self.assertFalse(exists(nm))

    def test_json_schema_scan(self):
        fx = self.fx("schema")
        fx.project("a", 1, 1)
        j, _ = fx.json("scan", "-t", "node_modules")
        for k in ("root", "target", "count", "total_bytes", "total", "elapsed_ms", "index", "results"):
            self.assertIn(k, j)
        # first run: a full walk that writes an index (macOS), or no index at all (Linux)
        self.assertEqual(j["index"], "full" if MACOS else "off")
        j, _ = fx.json("scan", "-t", "node_modules", "--no-index")
        self.assertEqual(j["index"], "off")
        r = j["results"][0]
        for k in ("path", "target", "bytes", "size", "risky", "project_mtime", "age_days"):
            self.assertIn(k, r)
        self.assertEqual(r["target"], "node_modules")

    def test_ndjson_prints_one_valid_object_per_line(self):
        fx = self.fx("ndjson")
        want = [fx.project(f"p{i}", 1, 1) for i in range(5)]
        out = fx.run("scan", "-t", "node_modules", "--ndjson", "-s", "path", "--limit", "4")
        lines = [parse(line) for line in out.stdout.splitlines()]
        self.assertEqual([line["event"] for line in lines], ["result"] * 4 + ["done"])
        self.assertEqual([line["path"] for line in lines[:4]], want[:4])
        self.number(lines[4]["count"], 4)

    def test_text_output_when_not_a_tty(self):
        fx = self.fx("text")
        a = fx.project("a", 1, 1)
        out = fx.run()  # no subcommand + no TTY → scan as text, never the TUI
        self.assertEqual(out.returncode, 0)
        self.assertIn(os.fsencode(a), out.stdout)

    def test_bad_usage_exits_2(self):
        fx = self.fx("usage")
        for args in (["--nope"], ["scan", "a", "b"], ["delete"], ["scan", "-j", "0"], ["scan", "/does/not/exist"]):
            self.assertEqual(fx.run(*args).returncode, 2, args)
        self.assertEqual(fx.run("--help").returncode, 0)
        self.assertEqual(fx.run("--version").returncode, 0)
        for option in "-p", "-t":  # nothing to look for
            out = fx.run("scan", option, ",")
            self.assertEqual(out.returncode, 2, option)
            self.assertIn(b"empty --", out.stderr)
        t = Term(fx, "-p", ",")
        self.assertEqual(t.wait(), 2)

    def test_option_values_that_are_not_utf8_are_refused(self):
        fx = self.fx("values")
        a = fx.project("a")
        for option in ("-t", "-E", "-s", "-j", "--min-size", "--older-than", "--limit"):
            out = fx.run("delete-all", "-y", option, b"caf\xe9")
            self.assertEqual(out.returncode, 2, option)
            self.assertIn(f"{option}: not valid UTF-8\n".encode(), out.stderr)
        self.assertTrue(exists(a))
        # paths are taken as they are
        for args in (["scan", b"caf\xe9"], ["scan", "-d", b"caf\xe9"], ["delete", b"caf\xe9"]):
            out = fx.run(*args)
            self.assertNotIn(b"UTF-8", out.stderr, args)
        if LINUX:  # macOS refuses to create such a folder
            os.rename(fx.p("a"), fx.p(os.fsdecode(b"caf\xe9")))
            self.assertIn(b"/caf\xe9/node_modules\n", fx.run("scan", "-d", b"caf\xe9").stdout)
            self.assertEqual(fx.run("delete", b"caf\xe9/node_modules").returncode, 0)
            self.assertFalse(exists(fx.p(os.fsdecode(b"caf\xe9/node_modules"))))

    # ───────────── deleting ─────────────

    def test_every_profile_in_the_help_exists(self):
        fx = self.fx("help")
        listed = fx.run("--help").stdout.decode().split("Presets: ")[1].split(" (default")[0]
        names = [n.strip() for n in listed.split(",")]
        self.assertTrue({"ruby", "all"} < set(names), names)
        names.append("worktrees")
        for name in names:
            self.assertEqual(fx.run("scan", "-p", name).returncode, 0, name)
        everything = fx.run("-p").stdout.decode()
        for name in names:
            self.assertIn(f"\n  {name} ", everything)

    def test_types_that_npkill_does_not_know(self):
        fx = self.fx("more-types")
        for f in (
            "gem/Gemfile", "gem/vendor/bundle/ruby/3.4.0/x.rb",
            "ios/Podfile", "ios/Pods/Manifest.lock", "ios/DerivedData/ModuleCache.noindex/x",
            "expo/package.json", "expo/.expo/x",
            "astro/package.json", "astro/.astro/x",
            # not these
            "a/vendor/bundle/ruby/x", "gem/lib/bundle/ruby/x.rb", "b/Pods/x", "c/DerivedData/x", "d/.expo/x", "e/.astro/x",
        ):
            fx.file(f, 10)

        def found(profile):
            return paths(fx.json("scan", "-p", profile)[0]["results"])

        self.assertEqual(found("ruby"), [fx.p("gem/vendor/bundle")])
        self.assertEqual(found("xcode"), [fx.p("ios/DerivedData"), fx.p("ios/Pods")])
        self.assertEqual(found("expo"), [fx.p("expo/.expo")])
        self.assertEqual(found("astro"), [fx.p("astro/.astro")])
        self.assertEqual(len(found("all")), 5)
        self.assertEqual(found("node"), [])  # the default is what npkill has
        j, code = fx.json("delete", "-p", "ruby", fx.p("gem/lib/bundle"), fx.p("gem/vendor/bundle"))
        self.assertEqual((code, paths(j["deleted"])), (1, [fx.p("gem/vendor/bundle")]))
        self.assertTrue(exists(fx.p("gem/lib/bundle/ruby/x.rb")))

    def store(self, fx, place):
        """A pnpm store in `place`, below the home folder of the fixture."""
        store = f"{fx.home}/{place}"
        fx.file(f"{store}/v10/files/ab/cdef", 9000)
        return store

    def test_the_pnpm_store_is_found_unless_something_links_into_it(self):
        fx = self.fx("pnpm-store")
        elsewhere = [self.store(fx, ".local/share/pnpm/store"), self.store(fx, ".pnpm-store")]
        library = self.store(fx, "Library/pnpm/store")
        # not places where pnpm puts it
        for place in ".config/pnpm/store", "Library/other/store", "Library/x/pnpm/store":
            self.store(fx, place)
        if not MACOS:
            shutil.rmtree(library)

        def found(*args):
            j, _ = fx.json("scan", fx.home, "-p", "pnpm", *args)
            for r in j["results"]:
                self.number(r["age_days"], 0)  # used just now
                self.assertGreaterEqual(r["bytes"], 9000)
                self.assertIs(r["risky"], False)
            return paths(j["results"])

        if MACOS:
            for _ in range(2):  # the second time with an index
                self.assertEqual(found(), sorted([*elsewhere, library]))
            # measured again, although the journal is not asked about ~/Library
            fx.file(f"{library}/v10/files/ab/more", 90_000)
            self.assertEqual(found("--min-size", "80KB"), [library])
            self.assertEqual(found("-E", "Library"), sorted(elsewhere))
            fx.dir(f"{library}/v11/links/@/tool")
            self.assertNotIn(library, found())
            j, code = fx.json("delete", "-p", "pnpm", library)
            self.assertEqual((code, paths(j["refused"])), (1, [library]))
        self.assertEqual(found(), sorted(elsewhere))
        self.assertEqual(fx.json("scan", fx.home)[0]["count"], 0)  # not in the default
        # global tools of pnpm 11 are links into `links`
        used, free = elsewhere
        fx.dir(f"{used}/v11/links/@/tool")
        self.assertEqual(found(), [free])
        for args in ["-p", "pnpm"], ["-p", "all"], ["-t", "store,.pnpm-store"]:
            j, code = fx.json("delete", *args, "--dry-run", used, free)
            self.assertEqual((code, paths(j["would_delete"]), paths(j["refused"])), (1, [free], [used]), args)
        j, code = fx.json("delete", "-p", "pnpm", used, free)
        self.assertEqual((code, paths(j["deleted"]), paths(j["refused"])), (1, [free], [used]))
        self.assertTrue(exists(used))
        self.assertFalse(exists(free))

    def test_only_a_pnpm_store_is_an_exception_among_risky_paths(self):
        fx = self.fx("pnpm-narrow")
        store = self.store(fx, ".local/share/pnpm/store")
        elsewhere = [self.store(fx, p) for p in (".local/share/other/pnpm/store", ".local/share/pnpm/store/x/pnpm/store")]
        neighbour = fx.dir(f"{fx.home}/.local/share/pnpm/global/node_modules")
        # named like one, but it is something else
        plain = fx.dir(f"{fx.home}/.pnpm-store")
        for p in [*elsewhere, neighbour, plain]:
            j, code = fx.json("delete", "-t", "store,.pnpm-store,node_modules", "--dry-run", p)
            self.assertEqual(code, 1, p)
            self.assertIn("risky location", j["refused"][0]["reason"])
        # nor when nobody can tell whether something links into it
        fx.file(f"{store}/v11/files/ab/x")
        locked = f"{store}/v10"
        os.chmod(locked, 0)
        try:
            if os.geteuid() != 0:
                j, code = fx.json("delete", "-p", "pnpm", "--dry-run", store)
                self.assertEqual((code, paths(j["refused"])), (1, [store]))
        finally:
            os.chmod(locked, 0o755)
        j, code = fx.json("delete", "-p", "pnpm", "--dry-run", store)
        self.assertEqual((code, paths(j["would_delete"])), (0, [store]))

    def repository(self, fx, *trees):
        """A repository in `main` with these worktrees. Returns their paths."""
        fx.dir("main")
        fx.git("main", "init", "-q", "-b", "trunk")
        write(fx.p("main/.gitignore"), "node_modules\n")
        fx.git("main", "add", ".")
        fx.git("main", "commit", "-q", "-m", "a")
        for t in trees:
            fx.git("main", "worktree", "add", "-q", fx.p(t))
        return [fx.p(t) for t in trees]

    def test_scan_lists_worktrees_and_what_they_would_lose(self):
        fx = self.fx("wt-scan")
        saved, unsaved = self.repository(fx, "saved", "unsaved")
        fx.file("unsaved/idea.txt")
        nm = fx.project("saved")
        os.remove(f"{saved}/package.json")
        j, code = fx.json("scan", "-p", "worktrees", "-s", "path")
        self.assertEqual((code, order(j), j["target"]), (0, [saved, unsaved], "worktrees"))
        a, b = j["results"]
        self.assertEqual((a["target"], a["branch"], a["unsaved"]), ("worktree", "saved", None))
        self.assertEqual((b["branch"], b["unsaved"]), ("unsaved", "1 file not committed"))
        self.number(a["age_days"], 0)
        self.assertEqual([r["bytes"] for r in (a, b)], [du_files(saved), du_files(unsaved)])
        trees = j["total_bytes"]
        self.assertEqual(trees, a["bytes"] + b["bytes"])
        lines = [parse(line) for line in fx.run("scan", "-p", "worktrees", "-s", "path", "--ndjson").stdout.splitlines()]
        self.assertEqual([line.get("unsaved") for line in lines], [None, "1 file not committed", None])
        out = fx.run("scan", "-p", "worktrees").stdout.decode()
        self.assertIn(f"{saved}  (worktree, saved)\n", out)
        self.assertIn(f"{unsaved}  (worktree, unsaved, unsaved work: 1 file not committed)\n", out)
        j, _ = fx.json("scan", "-p", "worktrees", "--npkill-format")
        risks = {r["path"]: r["riskAnalysis"] for r in j["results"]}
        self.assertIs(risks[saved]["isSensitive"], False)
        self.assertEqual(risks[unsaved]["reason"], "Unsaved work: 1 file not committed")
        # a build folder in a worktree is part of it: counted once
        j, _ = fx.json("scan", "-p", "node,worktrees")
        self.assertEqual(paths(j["results"]), [saved, nm, unsaved])
        self.assertEqual(j["total_bytes"], trees)
        # only when asked for
        for p in "node", "all":
            self.assertEqual(paths(fx.json("scan", "-p", p)[0]["results"]), [nm], p)

    def test_delete_takes_worktrees_without_unsaved_work(self):
        fx = self.fx("wt-delete")
        saved, unsaved, locked = self.repository(fx, "saved", "unsaved", "locked")
        fx.file("unsaved/idea.txt")
        fx.git("main", "worktree", "lock", locked)
        main = fx.p("main")
        # without -p worktrees it says how, not "use --force"
        j, code = fx.json("delete", saved)
        self.assertEqual(code, 1)
        why = j["refused"][0]["reason"]
        self.assertIn("-p worktrees", why)
        self.assertNotIn("--force", why)
        j, code = fx.json("delete", "-p", "worktrees", saved, unsaved, main, locked)
        self.assertEqual((code, paths(j["deleted"])), (1, [saved]))
        self.assertEqual((j["deleted"][0]["branch"], j["deleted"][0]["unsaved"]), ("saved", None))
        reasons = [r["reason"] for r in j["refused"]]
        self.assertEqual(len(reasons), 3)
        self.assertIn("unsaved work: 1 file not committed", reasons[0])
        self.assertIn("main one", reasons[1])
        self.assertIn("locked", reasons[2])
        self.assertTrue(exists(f"{unsaved}/idea.txt") and exists(f"{main}/.git") and exists(locked))
        # git knows it is gone, and its branch is still there
        fx.git("main", "checkout", "-q", "saved")
        j, code = fx.json("delete", "-p", "worktrees", "--force", unsaved)
        self.assertEqual((code, paths(j["deleted"])), (0, [unsaved]))
        self.assertFalse(exists(unsaved) or exists(f"{main}/.git/worktrees/unsaved"))

    def test_work_that_git_does_not_mention_is_unsaved(self):
        fx = self.fx("wt-hidden")
        lib = fx.dir("lib")
        fx.git(lib, "init", "-q")
        fx.git(lib, "commit", "-q", "--allow-empty", "-m", "a")
        trees = self.repository(fx, "skipped", "assumed", "sparse", "module")
        for t, flag in ("skipped", "--skip-worktree"), ("assumed", "--assume-unchanged"), ("sparse", "--skip-worktree"):
            fx.git(t, "update-index", flag, ".gitignore")
            write(fx.p(f"{t}/.gitignore"), "only here\n")
        os.remove(fx.p("sparse/.gitignore"))  # a sparse checkout leaves files out this way
        # a commit in a submodule that is not checked out any more
        fx.git("module", "-c", "protocol.file.allow=always", "submodule", "add", "-q", lib, "lib")
        fx.git("module", "commit", "-q", "-m", "b")
        fx.git("module/lib", "commit", "-q", "--allow-empty", "-m", "only here")
        fx.git("module", "submodule", "--quiet", "deinit", "-f", "lib")
        for args in ["delete", *trees], ["delete-all", "-y", "--force"]:
            j, code = fx.json(*args, "-p", "worktrees")
            self.assertEqual(code, 1)
            self.assertFalse(any(p != fx.p("sparse") for p in paths(j["deleted"])), args)
            why = {os.path.basename(r["path"]): r["reason"] for r in j["refused"]}
            for t in "skipped", "assumed":
                self.assertIn("1 file that git was told not to look at", why[t])
            self.assertIn("the repository of a submodule", why["module"])
        self.assertEqual([exists(t) for t in trees], [True, True, False, True])

    def test_delete_all_never_takes_unsaved_work(self):
        fx = self.fx("wt-delete-all")
        saved, unsaved = self.repository(fx, "saved", "unsaved")
        around = fx.project("a")
        fx.file(f"{around}/big.js", 60_000)
        inside = f"{around}/pkg0/tree"  # would go along with node_modules
        fx.git("main", "worktree", "add", "-q", inside)
        for d in unsaved, inside:
            fx.file(f"{d}/idea.txt")
        inner = [os.path.dirname(fx.file(f"{d}/node_modules/x.js", 50_000)) for d in (saved, unsaved)]
        args = "delete-all", "-p", "node,worktrees", "--force"
        # `inside` is left out by the filter, and still keeps what is around it
        dry, _ = fx.json(*args, "--dry-run", "--min-size", "45KB")
        self.assertEqual(paths(dry["refused"]), sorted([unsaved, around]))
        dry, _ = fx.json(*args, "--dry-run")
        self.assertEqual(paths(dry["would_delete"]), sorted([saved, *inner]))
        self.assertTrue(exists(inner[0]))
        j, code = fx.json(*args, "-y")
        self.assertEqual(code, 1)  # something was kept
        self.assertEqual(paths(j["deleted"]), paths(dry["would_delete"]))
        self.assertEqual(dry["would_free_bytes"], j["freed_bytes"])  # nothing is counted twice
        self.assertEqual(paths(j["refused"]), sorted([unsaved, inside, around]))
        self.assertTrue(exists(around))
        self.assertFalse(exists(saved))
        for d in unsaved, inside:
            self.assertTrue(exists(f"{d}/idea.txt"), d)

    def test_a_build_folder_with_work_in_it_is_kept(self):
        fx = self.fx("wt-inside")
        build = fx.dir("proj/build")
        fx.file("proj/build.gradle")
        fx.file("proj/build/out.bin")
        inside, = self.repository(fx, "proj/build/deep/tree")
        idea = fx.file("proj/build/deep/tree/idea.txt")
        args = "-p", "java"
        everything = "delete-all", "-y", "--force"

        def kept(*command, why, key="refused", p=args):
            j, code = fx.json(*command, *p)
            self.assertEqual((code, paths(j[key])), (1, [build]), command)
            self.assertIn(why, j[key][0]["reason" if key == "refused" else "error"])
            self.assertTrue(exists(idea))

        for state in "with unsaved work", "locked":
            # the repository is outside the folder that is searched, or known to the scan
            for where in fx.p("proj"), fx.work:
                for _ in range(2):  # the second time with an index
                    kept(*everything, where, why=state)
                    kept(*everything, where, "--dry-run", why=state)
            for more in ["-E", "tree"], ["-E", "deep"], ["--no-size"], ["--no-cache"]:
                kept(*everything, *more, why=state)
            kept("delete", build, why=state)
            kept("delete", build, "--dry-run", why=state)
            j, code = fx.json(*everything, "-p", "java,worktrees")
            self.assertEqual(code, 1)
            self.assertIn(build, paths(j["refused"]))
            t = Term(fx, *args)
            t.wait_for("scanned in")
            t.press("\rm")
            t.wait_for("Project last changed")
            t.press(" ")
            t.wait_for("1 failed: holds a worktree")
            t.press("q")
            t.wait()
            self.assertTrue(exists(idea))
            if state != "locked":
                fx.git("main", "worktree", "lock", inside)
        # whoever names it may lose it
        j, code = fx.json("delete", "--force", build)
        self.assertEqual((code, paths(j["deleted"])), (0, [build]))
        # saved work goes along
        fx.git("main", "worktree", "unlock", inside)
        fx.git("main", "worktree", "prune")
        fx.git("main", "worktree", "add", "-q", inside, "tree")
        j, code = fx.json(*everything, *args)
        self.assertEqual((code, paths(j["deleted"])), (0, [build]))

    def other_repository(self, fx, at=None):
        """A repository that is not around the projects, and that no scan of them finds, unless `at` says so."""
        other = fx.dir(at or f"{fx.root}/other")
        fx.git(other, "init", "-q")
        fx.git(other, "commit", "-q", "--allow-empty", "-m", "a")
        return other

    def test_a_worktree_with_work_in_its_build_folders_is_kept(self):
        fx = self.fx("wt-in-wt")
        w, = self.repository(fx, "w")
        other = self.other_repository(fx)
        fx.file("w/node_modules/p/x.js")
        inner = fx.p("w/node_modules/deep/t")
        fx.git(other, "worktree", "add", "-q", inner)
        idea = fx.file(f"{inner}/idea.txt")
        for state in "1 file not committed", "locked":
            for p in "worktrees", "node,worktrees":
                r = [r for r in fx.json("scan", "-p", p)[0]["results"] if r["path"] == w]
                self.assertIn("in a worktree inside: node_modules/deep/t (", r[0]["unsaved"])
                for args in ["delete-all", "-y"], ["delete-all", "-y", "--force"], ["delete", w]:
                    for more in [], ["--dry-run"]:
                        j, code = fx.json(*args, "-p", p, *more)
                        self.assertEqual((code, j["deleted"], j["would_delete"]), (1, [], []), (args, p))
                        why = {r["path"]: r["reason"] for r in j["refused"]}
                        self.assertIn(state, why[w])
                        self.assertIn("node_modules/deep/t", why[w])
            t = Term(fx, "-p", "worktrees")
            t.wait_for("scanned in")
            t.press("\rm")
            t.wait_for("Unsaved work: in a worktree inside")
            self.assertFalse(t.shows("all work is saved"))
            t.press(" ")
            t.wait_for("y delete")
            t.press("nq")
            t.wait()
            self.assertTrue(exists(idea))
            if state != "locked":
                fx.git(other, "worktree", "lock", inner)
        # work that is saved goes along
        fx.git(other, "worktree", "unlock", inner)
        os.remove(idea)
        self.assertEqual(paths(fx.json("delete", w, "-p", "worktrees", "--dry-run")[0]["would_delete"]), [w])
        j, code = fx.json("delete-all", "-y", "-p", "node,worktrees")
        self.assertEqual((code, exists(w)), (0, False), j)

    def test_force_and_a_path_take_a_worktree_with_work_inside(self):
        fx = self.fx("wt-in-wt-force")
        w, = self.repository(fx, "w")
        inner = fx.p("w/node_modules/t")
        fx.git(self.other_repository(fx), "worktree", "add", "-q", inner)
        fx.file(f"{inner}/idea.txt")
        j, code = fx.json("delete", "--force", "-p", "worktrees", w)
        self.assertEqual((code, paths(j["deleted"])), (0, [w]))

    def two_inside(self, name):
        """A worktree with work, and in its build folders worktrees `a`, with work, and `b`, without."""
        fx = self.fx(name)
        w, = self.repository(fx, "w")
        other = self.other_repository(fx, "other")
        for inner in "a", "b":
            fx.git(other, "worktree", "add", "-q", fx.p(f"w/node_modules/{inner}"))
        fx.file("w/mine.txt")
        fx.file("w/node_modules/a/idea.txt")
        return fx, w

    def test_every_worktree_inside_is_named_with_what_it_would_lose(self):
        fx, w = self.two_inside("wt-two-named")
        fx.file("w/node_modules/b/one.txt")
        fx.file("w/node_modules/b/two.txt")
        r = {r["path"]: r["unsaved"] for r in fx.json("scan", "-p", "worktrees")[0]["results"]}
        self.assertTrue(r[w].endswith("1 file not committed, and in 2 worktrees inside: "
                                      "node_modules/a (1 file not committed), node_modules/b (2 files not committed)"), r[w])

    def test_a_yes_does_not_cover_work_that_came_later(self):
        for late in "b/late.txt", "a/late.txt":  # in the other one, and more in the same one
            fx, w = self.two_inside("wt-late")
            t = Term(fx, "-p", "worktrees", "-s", "path")
            t.wait_for("scanned in")
            t.press("\rm")
            t.wait_for("Unsaved work")
            t.press(" ")
            t.wait_for("Unsaved work: 1 file not committed, and in a worktree inside: node_modules/a")
            late = fx.file(f"w/node_modules/{late}")
            t.press("y")
            t.wait_for("1 failed: kept, it has unsaved work now")
            t.press("q")
            t.wait()
            self.assertTrue(exists(late) and exists(fx.p("w/node_modules/a/idea.txt")))

    def test_a_worktree_goes_after_the_one_inside_it(self):
        for args in ("worktrees", "w", "w/node_modules/a"), ("node,worktrees", "w", "w/node_modules"):
            fx, w = self.two_inside("wt-inner-first")
            j, code = fx.json("delete", "--force", "-p", args[0], *map(fx.p, args[1:]))
            self.assertEqual((code, j["failed"], exists(w)), (0, [], False), args)
        fx, w = self.two_inside("wt-inner-first")
        t = Term(fx, "-p", "worktrees", "-s", "path")
        t.wait_for("scanned in")
        t.press("\rm")
        t.wait_for("Unsaved work")
        for keys, gone in ("j y", "w/node_modules/a"), ("k y", "w"):  # w's question had the work in `a` too
            self.assertTrue(exists(w))
            t.press(keys)
            wait_until(lambda: not exists(fx.p(gone)))
        t.press("q")
        self.assertEqual(t.wait(), 0)
        self.assertFalse(exists(w))

    def test_what_was_refused_keeps_what_is_around_it(self):
        fx = self.fx("wt-refused")
        self.repository(fx)
        w = f"{fx.home}/.agents/w"
        fx.git("main", "worktree", "add", "-q", w)
        inner = os.path.dirname(fx.file(f"{w}/node_modules/x.js"))
        both = "delete-all", "-y", fx.home, "-p", "node,worktrees", "--include-sensitive"
        for args in both, ("delete", "-p", "node,worktrees", w, inner):
            for more in [], ["--dry-run"]:
                j, code = fx.json(*args, *more)
                self.assertEqual((code, j["deleted"], j["would_delete"]), (1, [], []), args)
                why = {r["path"]: r["reason"] for r in j["refused"]}
                self.assertIn("risky location", why[inner])
                self.assertEqual(why[w], f"holds a folder that was refused: {inner}")
        self.assertTrue(exists(f"{inner}/x.js"))
        # what is not there keeps nothing, and an agreement holds for both
        j, _ = fx.json("delete", "-p", "node,worktrees", "--dry-run", w, f"{w}/gone/node_modules")
        self.assertEqual(paths(j["would_delete"]), [w])
        j, code = fx.json(*both, "--force")
        self.assertEqual((code, paths(j["deleted"])), (0, [w, inner]))

    def test_a_folder_that_failed_in_the_tui_keeps_what_is_around_it(self):
        for gone in False, True:  # but no longer than it is there
            fx = self.fx("tui-failed")
            w, = self.repository(fx, "w")
            inner = os.path.dirname(fx.file("w/node_modules/x.js"))
            t = Term(fx, "-p", "node,worktrees", "-s", "path")
            t.wait_for("scanned in")
            t.press("\rm")
            t.wait_for("all work is saved")
            os.rename(inner, fx.p("moved"))
            os.symlink(fx.p("moved"), inner)
            t.press("j ")
            t.wait_for("is a symlink")
            t.press("k")
            t.wait_for("Kept: node_modules in it failed")
            if gone:
                os.remove(inner)
            t.press(" ")
            if gone:
                wait_gone(w)
            else:
                t.wait_for("holds a folder that was not deleted")
            t.press("q")
            t.wait()
            self.assertEqual(exists(w), not gone)

    def test_a_worktree_in_a_folder_that_cannot_be_read_keeps_the_build_folder(self):
        fx = self.fx("wt-closed")
        build = fx.dir("proj/build")
        fx.file("proj/build.gradle")
        closed = os.path.dirname(self.repository(fx, "proj/build/closed/tree")[0])
        idea = fx.file(f"{closed}/tree/idea.txt")
        os.chmod(closed, 0)
        try:
            if os.access(closed, os.R_OK):
                self.skipTest("root can read everything")
            for args in ["delete-all", "-y"], ["delete-all", "-y", "--force", "--no-size"]:
                j, code = fx.json(*args, "-p", "java")
                self.assertEqual((code, paths(j["refused"])), (1, [build]), args)
                self.assertIn(f"git cannot check: {closed}/tree", j["refused"][0]["reason"])
        finally:
            os.chmod(closed, 0o755)
        self.assertTrue(exists(idea))
        # one that is gone keeps nothing
        shutil.rmtree(f"{closed}/tree")
        j, code = fx.json("delete-all", "-y", "-p", "java")
        self.assertEqual((code, paths(j["deleted"])), (0, [build]))

    def test_the_size_cache_hides_no_worktree_in_a_scope(self):
        fx = self.fx("wt-scope")
        modules = fx.project("a")
        fx.file("a/node_modules/@me/lib/x.js")
        for _ in range(2):
            fx.json("scan", "--no-index")
        inner = fx.p("a/node_modules/@me/tree")
        fx.git(self.other_repository(fx), "worktree", "add", "-q", inner)
        fx.file(f"{inner}/idea.txt")
        for args in ["delete-all", "-y", "--no-index"], ["delete", modules], ["delete-all", "-y"], ["delete-all", "-y"]:
            j, code = fx.json(*args)
            self.assertEqual((code, paths(j["refused"])), (1, [modules]), args)

    def test_the_folders_of_purgeon_are_left_alone(self):
        # The tool this one comes from. It may be installed too, and empties its own trash.
        fx = self.fx("purgeon")
        modules = fx.project("a")
        for trash in fx.p("a/.purgeon-trash"), f"{fx.cache}/purgeon/.purgeon-trash":
            os.makedirs(f"{trash}/1-0/node_modules/x")
            write(f"{trash}/.purgeon-trash", "purgeon\n")
            write(f"{trash}/1-0/node_modules/x/index.js", "x" * 5000)
        os.makedirs(f"{fx.cache}/purgeon/trashes")
        write(f"{fx.cache}/purgeon/trashes/1", fx.p("a/.purgeon-trash"))
        write(f"{fx.cache}/purgeon/sizes.tsv", f"1\t1\t{modules}\n")
        theirs = lambda: (listing(f"{fx.cache}/purgeon"), listing(fx.p("a/.purgeon-trash")))
        before = theirs()
        j, _ = fx.json("scan")
        self.assertEqual(paths(j["results"]), [modules])
        j, code = fx.json("delete-all", "-y")
        self.assertEqual((paths(j["deleted"]), code), ([modules], 0))
        self.assertTrue(exists(f"{fx.cache}/vampkill"))
        fx.json("scan")
        self.assertEqual(theirs(), before)

    def test_the_size_cache_hides_no_worktree(self):
        fx = self.fx("wt-cached")
        modules = fx.project("a")
        self.repository(fx, "a/node_modules/pkg0/lib/tree")
        idea = fx.file("a/node_modules/pkg0/lib/tree/idea.txt")
        for extra in [], ["--no-index"]:
            for _ in range(3):  # what one run remembers must not mislead the next
                fx.json("scan", fx.p("a"), *extra)
                j, _ = fx.json("delete-all", "-y", fx.p("a"), *extra)
                self.assertEqual(paths(j["refused"]), [modules], extra)
                j, _ = fx.json("delete", modules, *extra)
                self.assertEqual(paths(j["refused"]), [modules], extra)
        self.assertTrue(exists(idea))

    def when_git_looks(self, fx, tree, nth, does):
        """An environment where this happens right before git is asked for the nth time about `tree`."""
        git = f"{fx.root}/bin/git"
        fx.file(git)
        count = f"{fx.root}/count"
        write(git, f"""#!/bin/sh
case "$*" in *"{tree}"*status*) echo >> "{count}"; [ $(wc -l < "{count}") -eq {nth} ] && {does};; esac
exec "{shutil.which("git")}" "$@"
""")
        os.chmod(git, 0o755)
        return {"PATH": f"{fx.root}/bin:{os.environ['PATH']}"}

    def test_work_that_appears_before_a_delete_in_place_is_kept(self):
        fx = self.fx("wt-in-place")
        big = fx.project("big", 5, 20)
        tree, = self.repository(fx, "tree")
        write(f"{fx.root}/not-a-dir", "x")
        # the scan looks, then the last check, and then the one right before it is deleted in place
        env = self.when_git_looks(fx, tree, 3, f'echo x > "{tree}/idea.txt"')
        j, code = fx.json("delete-all", "-y", "-p", "node,worktrees", env={**env, "XDG_CACHE_HOME": f"{fx.root}/not-a-dir"})
        self.assertTrue(exists(f"{tree}/idea.txt"))
        self.assertEqual((code, paths(j["deleted"])), (1, [big]))
        self.assertIn("it has unsaved work now", j["failed"][0]["error"])

    def test_a_store_that_gets_links_during_a_delete_is_kept(self):
        fx = self.fx("store-links")
        store = self.store(fx, ".pnpm-store")
        tree, = self.repository(fx, "main/build/tree")
        fx.file("main/build.gradle")
        build = fx.p("main/build")
        # git is asked about the second folder: after the store was checked, before it is measured.
        # Then comes a `pnpm add -g`.
        env = self.when_git_looks(fx, tree, 1, f'mkdir -p "{store}/v11/links/tool"')
        j, code = fx.json("delete", store, build, "-t", ".pnpm-store,build", env=env)
        self.assertEqual((code, paths(j["deleted"]), paths(j["refused"])), (1, [build], [store]), j)
        self.assertIn("risky location", j["refused"][0]["reason"])
        self.assertTrue(exists(store))
        j, code = fx.json("delete", store, "--force")
        self.assertEqual((code, exists(store)), (0, False))

    def test_work_that_appears_during_a_delete_all_is_kept(self):
        for nth in 2, 3:
            fx = self.fx(f"wt-race-{nth}")
            fx.file("proj/build.gradle")
            fx.file("proj/build/out.bin")
            tree, = self.repository(fx, "proj/build/tree")
            env = self.when_git_looks(fx, tree, nth, f'echo x > "{tree}/idea.txt"')
            j, code = fx.json("delete-all", "-y", "-p", "java,worktrees", env=env)
            self.assertTrue(exists(f"{tree}/idea.txt"), nth)
            self.assertEqual((code, j["deleted"]), (1, []), nth)

    def test_a_store_that_gets_links_after_the_scan_is_kept(self):
        fx = self.fx("tui-store")
        store = self.store(fx, ".pnpm-store")
        t = Term(fx, fx.home, "-t", ".pnpm-store")
        t.wait_for("scanned in")
        t.press("m")
        t.wait_for("Project last changed")
        fx.dir(f"{store}/v11/links/@/tool")  # `pnpm add -g` meanwhile
        t.press(" ")
        t.wait_for("1 failed: apps may need it now")
        t.press("q")
        t.wait()
        self.assertTrue(exists(store))

    def test_worktrees_that_apps_need_are_risky(self):
        fx = self.fx("wt-risky")
        self.repository(fx)
        trees = [f"{fx.home}/{p}" for p in (".agents/w1", ".config/w2")]
        for t in trees:
            fx.git("main", "worktree", "add", "-q", t)
        free, risky = trees
        j, code = fx.json("delete", "-p", "worktrees", "--dry-run", *trees)
        self.assertEqual((code, paths(j["would_delete"]), paths(j["refused"])), (1, [free], [risky]))
        self.assertIn("risky location", j["refused"][0]["reason"])

    def test_delete_removes_exactly_the_given_folder(self):
        fx = self.fx("del")
        a = fx.project("a", 3, 3)
        b = fx.project("b", 3, 3)
        size = du_files(a)
        j, code = fx.json("delete", a)
        self.assertEqual(code, 0)
        self.assertFalse(exists(a))
        self.assertTrue(exists(b) and exists(fx.p("a/package.json")))
        self.number(j["freed_bytes"], size)
        self.assertEqual(paths(j["deleted"]), [a])
        self.assertIsNone(j["deleted"][0]["age_days"])  # the project is not searched

    def test_delete_accepts_relative_paths(self):
        fx = self.fx("rel")
        a = fx.project("a", 1, 1)
        _, code = fx.json("delete", "a/node_modules")
        self.assertEqual(code, 0)
        self.assertFalse(exists(a))

    def test_delete_refuses_everything_unsafe(self):
        fx = self.fx("refuse")
        src = fx.dir("proj/src")
        file = fx.file("proj/node_modules_file", 10)
        notrust = fx.dir("x/target")
        risky = fx.project("Thing.app/Contents/app", 1, 1)
        outside = self.fx("refuse-outside")
        target_out = outside.project("o", 1, 1)
        fx.dir("y")
        link = fx.p("y/node_modules")
        os.symlink(target_out, link)
        for p, why in (
            (src, "not one of the targets"),
            (file, "not a directory"),
            (fx.p("missing/node_modules"), "cannot access"),
            (link, "symlink"),
            (risky, "risky"),
        ):
            j, code = fx.json("delete", p)
            self.assertEqual(code, 1, p)
            self.assertIn(why, j["refused"][0]["reason"], p)
        j, _ = fx.json("delete", "-p", "rust", notrust)
        self.assertIn("Cargo.toml", j["refused"][0]["reason"])
        for p in (src, file, notrust, risky, target_out):
            self.assertTrue(exists(p), f"touched: {p}")
        self.assertTrue(os.path.islink(link))

    def test_force_allows_risky_but_never_symlinks(self):
        fx = self.fx("force")
        risky = fx.project("Thing.app/Contents/app", 1, 1)
        outside = self.fx("force-outside")
        o = outside.project("o", 1, 1)
        fx.dir("y")
        os.symlink(o, fx.p("y/node_modules"))
        _, code = fx.json("delete", "--force", risky)
        self.assertEqual(code, 0)
        self.assertFalse(exists(risky))
        _, code = fx.json("delete", "--force", fx.p("y/node_modules"))
        self.assertEqual(code, 1)
        self.assertTrue(exists(o))

    def test_deleting_never_follows_symlinks_inside_the_folder(self):
        # The single most important safety property: content reachable through a symlink inside
        # node_modules must survive, when we wait for the space and when the background
        # process frees it.
        for mode in MODES:
            fx = self.fx("inner-link")
            nm = fx.project("a", 2, 2)
            keep = self.fx("inner-link-keep")
            precious_dir = keep.dir("precious")
            precious_file = keep.file("precious/data.txt", 100)
            precious_single = keep.file("single.txt", 100)
            os.symlink(precious_dir, f"{nm}/linked-dir")
            os.symlink(precious_dir, f"{nm}/pkg0/lib/linked-dir")
            os.symlink(precious_single, f"{nm}/pkg1/linked-file")
            _, code = fx.json("delete", nm, *mode)
            self.assertEqual(code, 0)
            self.assertFalse(exists(nm))
            self.assertTrue(wait_trash_empty(fx.trash), "the trash was not emptied")
            self.assertTrue(exists(precious_file) and exists(precious_single),
                            f"symlink target was deleted! {mode}")

    def test_deleting_with_hardlinks_keeps_the_other_link(self):
        for mode in MODES:
            fx = self.fx("hardlink")
            nm = fx.project("a", 1, 1)
            keep = self.fx("hardlink-keep")
            original = keep.file("store/file.js", 500)
            os.link(original, f"{nm}/pkg0/lib/hard.js")
            _, code = fx.json("delete", nm, *mode)
            self.assertEqual(code, 0)
            self.assertTrue(wait_trash_empty(fx.trash), "the trash was not emptied")
            self.assertEqual(len(read(original)), 500, mode)

    def test_dry_run_deletes_nothing(self):
        fx = self.fx("dry")
        a = fx.project("a", 2, 2)
        j, code = fx.json("delete", "--dry-run", a)
        self.assertEqual(code, 0)
        self.assertTrue(exists(a))
        self.assertEqual(paths(j["would_delete"]), [a])
        self.assertIs(j["dry_run"], True)
        j, _ = fx.json("delete-all", "--dry-run", "-t", "node_modules")
        self.assertTrue(exists(a))
        self.assertEqual(paths(j["would_delete"]), [a])

    def test_delete_all_needs_yes_and_respects_filters(self):
        fx = self.fx("delall")
        small = fx.project("small", 1, 1)
        big = fx.project("big", 10, 10)
        risky = fx.project("Thing.app/Contents/app", 1, 1)
        self.assertEqual(fx.run("delete-all", "-t", "node_modules").returncode, 2)
        self.assertTrue(exists(small) and exists(big))
        j, code = fx.json("delete-all", "-y", "-t", "node_modules", "--min-size", str(du_files(big)))
        self.assertEqual(code, 0)
        self.assertFalse(exists(big))
        self.assertTrue(exists(small) and exists(risky))
        self.assertEqual(paths(j["deleted"]), [big])
        _, code = fx.json("delete-all", "-y", "-t", "node_modules", "--include-sensitive")
        self.assertEqual(code, 1)  # the risky one is refused without --force
        self.assertFalse(exists(small))
        self.assertTrue(exists(risky))

    @unittest.skipUnless(MACOS, "only macOS lets a normal user make a file undeletable")
    def test_space_that_cannot_be_freed_is_reported(self):
        fx = self.fx("stuck")

        def chflags(flag, path):
            subprocess.run(["chflags", "-R", flag, path], check=True)

        a = fx.project("a", 2, 2)
        b = fx.project("b", 1, 1)
        self.addCleanup(chflags, "nouchg", fx.root)  # or the fixture cannot be removed
        chflags("uchg", f"{a}/pkg0/lib/f0.js")
        j, code = fx.json("delete", a, b)
        left = trash_entries(fx.trash)
        # The background process cannot either; it leaves a note, and the next run says so.
        fx.run("__reap", fx.trash)
        next_ = fx.run("scan")
        chflags("nouchg", fx.trash)
        self.assertEqual(code, 1)
        self.assertEqual(paths(j["deleted"]), [b])
        self.assertEqual(paths(j["failed"]), [a])
        self.assertIn("could not be freed", j["failed"][0]["error"])
        self.assertEqual(len(left), 1)
        self.assertIn(b"still take up space", next_.stderr)
        fx.run("__reap", fx.trash)  # or the fixture waits for it

    # ───────────── deleting in the background (trash + reaper) ─────────────

    def test_background_flag_returns_early_and_the_reaper_frees_the_space(self):
        fx = self.fx("bg")
        a = fx.project("a", 5, 20)
        b = fx.project("b", 2, 2)
        size = du_files(a)
        j, code = fx.json("delete", "--background", a)
        self.assertEqual(code, 0)
        self.assertIs(j["background"], True)
        # nothing is claimed as freed that is not
        self.number(j["freed_bytes"], 0)
        self.number(j["pending_bytes"], size)
        # gone from the project right away …
        self.assertFalse(exists(a))
        self.assertTrue(exists(fx.p("a/package.json")) and exists(b))
        # … moved into the trash folder in the (fixture) cache, which has a marker file …
        self.assertTrue(os.path.isfile(f"{fx.trash}/.vampkill-trash"))
        # … and the detached reaper empties it.
        self.assertTrue(wait_trash_empty(fx.trash), "trash not emptied")
        self.assertTrue(exists(b) and du_files(b) > 0)
        # no trash folder is ever left next to the project in this case
        self.assertFalse(exists(fx.p("a/.vampkill-trash")))

    def test_delete_all_in_background(self):
        fx = self.fx("bg-all")
        ps = [fx.project(f"p{i}", 2, 3) for i in range(8)]
        j, code = fx.json("delete-all", "-y", "-t", "node_modules", "--background")
        self.assertEqual(code, 0)
        self.assertIs(j["background"], True)
        self.assertEqual(len(j["deleted"]), 8)
        self.assertFalse(any(map(exists, ps)))
        self.assertTrue(wait_trash_empty(fx.trash))
        # a scan afterwards finds nothing (and never reports the trash)
        j, _ = fx.json("scan", "-t", "node_modules")
        self.number(j["count"], 0)

    def test_delete_all_without_sizes(self):
        fx = self.fx("bg-nosize")
        a = fx.project("a", 2, 2)
        size = du_files(a)
        j, code = fx.json("delete-all", "-y", "-t", "node_modules", "--no-size")
        self.assertEqual(code, 0)
        self.assertFalse(exists(a))
        self.assertTrue(exists(fx.p("a/package.json")))
        self.assertEqual(paths(j["deleted"]), [a])
        self.number(j["freed_bytes"], size, "counted while deleting")

    def test_delete_returns_when_the_space_is_free(self):
        # --wait is the default; it stays accepted.
        for mode in ((), ("--wait",)):
            fx = self.fx("wait")
            a = fx.project("a", 3, 3)
            fx.file("a/node_modules/pkg0/big.node", 1_000_000)
            size = du_files(a)
            j, code = fx.json("delete", a, *mode)
            # no waiting here: everything must be gone already
            self.assertEqual(trash_entries(fx.trash), [])
            self.assertEqual(code, 0)
            self.assertIs(j["background"], False)
            self.number(j["freed_bytes"], size)
            self.number(j["pending_bytes"], 0)
            self.assertFalse(exists(a))
            self.assertTrue(exists(fx.p("a/package.json")))
            self.assertFalse(exists(fx.p("a/.vampkill-trash")))

    def test_many_folders_with_few_file_handles(self):
        # Open files must not grow with the number of folders (macOS allows 256 by default).
        for mode in ("", "--background"):
            fx = self.fx("many")
            for i in range(300):
                fx.project(f"p{i}", 1, 1)
            sh = f"ulimit -n 128; exec {shlex.quote(PROGRAM)} delete */node_modules --no-size --json {mode}"
            out = fx.command(["sh", "-c", sh])
            j = parse(out.stdout)
            self.assertEqual(out.returncode, 0, j["failed"])
            self.assertEqual(len(j["deleted"]), 300)
            self.assertTrue(wait_trash_empty(fx.trash))

    def test_ctrl_c_hands_the_rest_to_the_background(self):
        def attempt():
            fx = self.fx("ctrl-c")
            ps = [fx.project(f"p{i}", 15, 50) for i in range(4)]
            child = fx.start("delete-all", "-y", "-t", "node_modules", "--json", "-j", "1", stdout=subprocess.PIPE)
            for p in ps:
                self.assertTrue(wait_gone(p))
            child.send_signal(signal.SIGINT)
            j = parse(child.communicate(timeout=WAIT)[0])
            if child.returncode == 0:
                return False
            self.assertEqual(child.returncode, 130, j)
            self.assertIs(j["background"], True)
            self.assertEqual(len(j["deleted"]), 4)
            self.assertGreater(j["pending_bytes"], 0)
            # no project is left with half a folder, and the reaper finishes the job
            self.assertFalse(any(map(exists, ps)))
            self.assertTrue(wait_trash_empty(fx.trash))
            return True

        self.in_time(attempt)

    def test_a_repeated_term_or_hangup_does_not_break_the_handover(self):
        # `kill` on a process group reaches the program twice when a launcher (npx) passes it on.
        for sig in (signal.SIGHUP, signal.SIGTERM):
            def attempt():
                fx = self.fx("twice")
                a = fx.project("a", 40, 50)
                child = fx.start("delete", a, "--no-size", "-j", "1")
                self.assertTrue(wait_gone(a))
                end = time.monotonic() + WAIT
                while child.poll() is None:
                    self.assertLess(time.monotonic(), end, "does not end")
                    child.send_signal(sig)
                if child.returncode == 0:
                    return False
                self.assertEqual(child.returncode, 130, sig)
                self.assertTrue(wait_trash_empty(fx.trash), sig)
                return True

            self.in_time(attempt)

    # ───────────── the TUI ─────────────

    def to_the_list(self, t):
        """From "How much" (where `-t` starts) to the list, once everything is found."""
        t.wait_for("scanned in")
        t.press("m")
        t.wait_for("space delete this")

    def tui_deleting(self, fx):
        """A TUI that is freeing the space of one big deleted folder."""
        a = fx.project("a", 40, 50)
        t = Term(fx, "-t", "node_modules", "-j", "1")
        self.to_the_list(t)
        t.press(" ")
        self.assertTrue(wait_gone(a))
        return t

    def test_the_tui_deletes_the_selection_after_a_yes(self):
        fx = self.fx("tui-select")
        a, b, c = (fx.project(p, n, 5) for p, n in (("a", 9), ("b", 6), ("c", 3)))
        t = Term(fx, "-t", "node_modules")
        self.to_the_list(t)
        t.press("tt ")
        t.wait_for("Delete 2 folders")
        t.press("n")
        t.wait_for("space delete 2 selected")
        self.assertTrue(exists(a) and exists(b) and exists(c), "nothing without a yes")
        t.press(" y")
        self.assertTrue(wait_gone(a) and wait_gone(b))
        t.wait_for(" freed")
        t.press("q")
        self.assertEqual(t.wait(), 0)
        t.wait_for("deleted 2 folder(s), freed")
        self.assertTrue(exists(c), "not selected")

    def test_the_demo_looks_at_no_file_and_deletes_none(self):
        fx = self.fx("tui-demo")
        a = fx.project("a", 3, 5)
        # left over from an interrupted delete: a real run would finish the job
        os.makedirs(f"{fx.trash}/1-0")
        write(f"{fx.trash}/.vampkill-trash", "")
        write(f"{fx.trash}/1-0/file", "x")

        def everything():
            return fx.command(["ls", "-lAR", fx.root]).stdout.decode()

        before = everything()
        t = Term(fx, "--demo")
        t.wait_for("DEMO, nothing is real")
        t.wait_for("scanned in")
        t.press("a\ru\r")
        t.wait_for("(demo)")
        t.press("y")
        t.wait_for("freeing")
        t.press("q")
        self.assertEqual(t.wait(), 0)
        t.wait_for("(demo: nothing was)")
        self.assertFalse(t.shows("a/node_modules"))
        self.assertTrue(exists(a))
        self.assertEqual(everything(), before)

        out = fx.run("delete-all", "-y", "--demo")
        self.assertEqual(out.returncode, 2, "a demo is never a real delete")
        self.assertEqual(everything(), before)
        shutil.rmtree(fx.trash)  # or the fixture waits for it

    def test_safe_keeps_projects_in_use_and_unsaved_work(self):
        fx = self.fx("tui-safe")
        old, edited, wanted = (fx.project(p, 2, 3) for p in ("old", "edited", "zz-old"))
        fx.file("edited/src/index.js", 10)
        main = fx.dir("main")
        fx.file("main/pubspec.yaml", 10)  # `build` next to it is a build folder
        fx.git(main, "init", "-q", "-b", "trunk")
        fx.git(main, "commit", "-q", "--allow-empty", "-m", "a")

        def tree(path):
            fx.git(main, "worktree", "add", "-q", f"{main}/{path}")
            return f"{main}/{path}"

        saved = tree(".claude/worktrees/saved")
        fx.file("main/.claude/worktrees/saved/package.json", 10)
        fx.file("main/.claude/worktrees/saved/node_modules/a.js", 5000)
        write(f"{main}/.git/info/exclude", "node_modules\n.cache\n")
        fx.git(saved, "add", ".")
        fx.git(saved, "commit", "-q", "-m", "b")
        unsaved = tree(".claude/worktrees/unsaved")
        build = tree("build")
        outer = tree(".claude/worktrees/outer")
        inner = fx.dir(f"{outer}/.cache/clone")  # neither the scan nor git looks in there
        fx.git(inner, "init", "-q")
        for d in (unsaved, build, inner):
            write(f"{d}/idea.txt", "only here")
        fx.age()
        fx.file("edited/src/index.js", 11)  # the time of its folder stays as it was

        t = Term(fx)
        t.wait_for("scanned in")
        t.press("a\r")
        t.wait_for("How much of it should go?")
        t.press("\r")
        t.wait_for("in 3 of 3 folders will be deleted")
        t.press("/zz-\r ")  # unchoose one
        t.wait_for("Nothing chosen, 1 folder left")
        t.press("\x1b")
        t.wait_for("in 2 of 3 folders will be deleted")
        t.press("\r")
        t.wait_for("Delete 2 folders")
        self.assertTrue(exists(old) and exists(saved), "nothing without a yes")
        t.press("y")
        self.assertTrue(wait_gone(old) and wait_gone(saved))
        t.wait_for("✓ ")
        t.press("q")
        self.assertEqual(t.wait(), 0)
        # the node_modules in the worktree went along: it is not one more
        t.wait_for("deleted 2 folder(s)")
        self.assertTrue(exists(edited), "changed today")
        self.assertTrue(exists(wanted), "unchosen")
        for d in (unsaved, build, inner):
            self.assertTrue(exists(f"{d}/idea.txt"), f"unsaved work in {d}")
        # git knows it is gone, and its branch is still there: it can be checked out again.
        self.assertFalse(exists(f"{main}/.git/worktrees/saved"))
        fx.git(main, "checkout", "-q", "saved")

    def test_a_repository_that_appears_after_the_scan_keeps_its_worktree(self):
        fx = self.fx("tui-late")
        main = fx.dir("main")
        fx.git(main, "init", "-q", "-b", "trunk")
        write(f"{main}/.gitignore", ".cache\n")
        fx.git(main, "add", ".")
        fx.git(main, "commit", "-q", "-m", "a")
        fx.git(main, "worktree", "add", "-q", fx.p("tree"))
        fx.age()
        t = Term(fx)
        t.wait_for("scanned in")
        t.press("a\r\r")
        t.wait_for("in 1 of 1 folder will be deleted")
        clone = fx.dir("tree/.cache/clone")
        fx.git(clone, "init", "-q")
        t.press("\r")
        t.wait_for("There is no undo")
        t.press("y")
        t.wait_for("1 failed: kept, it has unsaved work now")
        t.press("q")
        t.wait()
        self.assertTrue(exists(clone))

    def test_a_checkout_named_like_a_target_is_not_a_target(self):
        fx = self.fx("checkout-target")
        real = fx.project("a", 1, 1)
        checkout = fx.project("b", 1, 1)
        fx.git(checkout, "init", "-q")
        j, _ = fx.json("scan")
        self.assertEqual(paths(j["results"]), [real])
        j, code = fx.json("delete", checkout)
        self.assertEqual(code, 1)
        self.assertIn("is a git checkout", j["refused"][0]["reason"])
        self.assertTrue(exists(checkout))
        _, code = fx.json("delete", "--force", checkout)
        self.assertEqual(code, 0)
        self.assertFalse(exists(checkout))

    def test_the_tui_respects_filters_and_refuses_a_limit(self):
        fx = self.fx("tui-filters")
        fx.project("small", 1, 1)
        fx.file("big/node_modules/blob", 3_000_000)
        t = Term(fx, "-t", "node_modules", "--min-size", "2MB")
        self.to_the_list(t)
        t.wait_for("can be freed in 1 folder")
        t.press("q")
        t.wait()
        t = Term(fx, "--limit", "1")
        t.wait_for("--limit works with scan and delete-all")
        self.assertEqual(t.wait(), 2)

    def test_a_dry_run_in_the_tui_deletes_nothing(self):
        fx = self.fx("tui-dry")
        a = fx.project("a", 3, 5)
        t = Term(fx, "-t", "node_modules", "--dry-run")
        t.wait_for("DRY RUN, nothing is deleted")
        self.to_the_list(t)
        t.press(" ")
        t.wait_for("Would have been deleted")
        t.press("q")
        self.assertEqual(t.wait(), 0)
        self.assertTrue(exists(f"{a}/.package-lock.json"))

    def test_leaving_the_tui_hands_the_rest_to_the_background(self):
        def attempt():
            fx = self.fx("tui-q")
            t = self.tui_deleting(fx)
            t.press("q")
            self.assertEqual(t.wait(), 0)
            t.wait_for("deleted 1 folder(s), freed")
            t.wait_for(".\r\n")  # the whole line
            if not t.shows("the rest is being freed in the background"):
                return False
            self.assertTrue(wait_trash_empty(fx.trash))
            return True

        self.in_time(attempt)

    def test_a_closed_terminal_hands_the_rest_to_the_background(self):
        for sig in (signal.SIGHUP, signal.SIGTERM):
            fx = self.fx("tui-hup")
            t = self.tui_deleting(fx)
            t.child.send_signal(sig)
            self.assertEqual(t.wait(), 130, sig)
            self.assertTrue(wait_trash_empty(fx.trash), f"{sig}: space lost")
            self.assertTrue(exists(fx.p("a/package.json")))

    def test_the_tui_does_not_wait_for_the_program_that_shows_a_project(self):
        fx = self.fx("tui-open")
        fx.project("a")
        log, close = f"{fx.home}/log", f"{fx.home}/close"
        opener = fx.dir("../bin") + ("/open" if MACOS else "/xdg-open")
        # stays open until the file `close` is there, or for 20 seconds
        write(opener, f"""#!/bin/sh
for fd in 0 1 2; do [ -t $fd ] && echo "$fd is the terminal" >> '{log}'; done
echo "$$ $1" >> '{log}'
n=0
while [ ! -e '{close}' ] && [ $n -lt 200 ]; do sleep 0.1; n=$((n + 1)); done
echo closed >> '{log}'
""")
        os.chmod(opener, 0o755)
        fx.env["PATH"] = f"{fx.p('../bin')}:{fx.env['PATH']}"

        def lines(n):
            self.assertTrue(wait_until(lambda: exists(log) and read(log).count(b"\n") >= n))
            return read(log).decode().splitlines()

        def gone(pid):
            try:
                os.kill(pid, 0)  # works on a zombie too
            except ProcessLookupError:
                return True
            return False

        t = Term(fx, "-t", "node_modules")
        self.to_the_list(t)
        t.press("o")
        pid, project = lines(1)[0].split(" ", 1)
        self.assertEqual(project, fx.p("a"))
        write(close, "")
        self.assertEqual(lines(2)[1], "closed")
        self.assertTrue(wait_until(lambda: gone(int(pid)), 10), "left behind as a zombie")
        self.assertIsNone(t.child.poll())

        os.remove(close)
        t.press("o")
        lines(3)
        t.press("q")
        self.assertEqual(t.wait(), 0)
        self.assertEqual(len(lines(3)), 3, "waited until the opener closed")
        write(close, "")
        lines(4)

    # ───────────── unusual cache folders, disks and leftovers ─────────────

    def test_an_interrupted_delete_in_place_is_reported(self):
        def attempt():
            # Without a trash folder nothing can finish the job: say so, and say what was not begun.
            fx = self.fx("in-place-int")
            a = fx.project("a", 40, 50)
            bogus = f"{fx.root}/not-a-dir"
            write(bogus, "x")
            child = fx.start("delete", a, "--no-size", "--json", "-j", "1",
                             env={"XDG_CACHE_HOME": bogus}, stdout=subprocess.PIPE)
            self.assertTrue(wait_gone(f"{a}/.package-lock.json"))  # it has begun
            child.send_signal(signal.SIGINT)
            j = parse(child.communicate(timeout=WAIT)[0])
            if not j["failed"]:
                # Done before the signal, or (exit code 130) just as it arrived.
                self.assertFalse(exists(a), j)
                return False
            self.assertEqual(child.returncode, 130, j)
            self.assertIn("interrupted while deleting", j["failed"][0]["error"])
            return True

        self.in_time(attempt)

    def test_an_empty_or_relative_cache_setting_counts_as_not_set(self):
        for setting in ("", "rel/cache"):
            fx = self.fx("xdg")
            a = fx.project("a", 1, 1)
            out = fx.run("delete", a, "--json", env={"XDG_CACHE_HOME": setting})
            self.assertEqual(out.returncode, 0)
            self.assertFalse(exists(a))
            self.assertFalse(exists(fx.p("vampkill")) or exists(fx.p("rel")))
            trash = f"{fx.home}/.cache/vampkill/.vampkill-trash"
            self.assertTrue(os.path.isdir(trash))
            self.assertEqual(trash_entries(trash), [])

    def test_paths_need_not_be_utf8(self):
        fx = self.fx("bytes")
        trash = fx.dir("ok/.vampkill-trash")
        fx.file("ok/.vampkill-trash/.vampkill-trash", 5)
        fx.file("ok/.vampkill-trash/1-old/x.js", 10)
        odd = fx.p(os.fsdecode(b"bad\xff/.vampkill-trash"))
        # (macOS refuses to create such a folder; naming it must still not stop the reaper)
        try:
            os.makedirs(f"{odd}/1-old")
        except OSError:
            self.assertTrue(MACOS)
        else:
            write(f"{odd}/.vampkill-trash", "marker")
        out = fx.run("__reap", odd, trash)
        self.assertEqual(out.returncode, 0, out)
        self.assertFalse(exists(trash) or exists(odd))

    def test_apple_double_files_do_not_keep_a_trash_folder(self):
        # On disks without extended attributes, macOS puts `._x` next to `x`.
        fx = self.fx("apple-double")
        t = fx.dir("a/.vampkill-trash")
        fx.file("a/.vampkill-trash/.vampkill-trash", 5)
        fx.file("a/.vampkill-trash/._.vampkill-trash", 5)
        os.makedirs(fx.trashes)
        write(f"{fx.trashes}/1", t)
        self.assertEqual(fx.run("scan").returncode, 0)
        self.assertFalse(exists(t), "left behind")

    @unittest.skipUnless(MACOS, "needs hdiutil (macOS)")
    def test_nothing_is_left_behind_on_an_exfat_disk(self):
        for mode in MODES:
            fx = self.fx("exfat")
            disk = self.disk(fx, "disk", "ExFAT")
            a = fx.project("disk/a", 2, 3)
            j, code = fx.json("delete", a, *mode)
            self.assertEqual(code, 0, j)
            self.assertFalse(exists(a))
            self.assertTrue(exists(f"{disk.at}/a/package.json"))
            self.assertTrue(wait_gone(fx.p("disk/a/.vampkill-trash")), "left")
            self.assertEqual(os.listdir(fx.trashes), [])

    def test_unusable_cache_folder_means_delete_in_place(self):
        # A trash folder next to the project could not be remembered for a later run, so
        # none is made.
        fx = self.fx("no-cache-dir")
        a = fx.project("a", 3, 5)
        b = fx.project("b", 1, 1)
        size = du_files(a)
        bogus = f"{fx.root}/not-a-dir"
        write(bogus, "x")
        j, code = fx.json("delete", "--background", a, env={"XDG_CACHE_HOME": bogus})
        self.assertEqual(code, 0)
        self.assertIs(j["background"], False)
        self.number(j["freed_bytes"], size)
        self.assertFalse(exists(a) or exists(fx.p("a/.vampkill-trash")))
        self.assertTrue(exists(fx.p("a/package.json")) and exists(b))
        self.assertEqual(read(bogus), b"x")

    @unittest.skipUnless(LINUX, "needs /dev/shm, another disk than that of the project (Linux)")
    def test_other_disk_uses_a_trash_next_to_the_folder(self):
        cache = self.fx("other-disk-cache", parent="/dev/shm").root
        for mode in MODES:
            fx = self.fx("other-disk")
            a = fx.project("a", 3, 5)
            j, code = fx.json("delete", a, *mode, env={"XDG_CACHE_HOME": cache})
            self.assertEqual(code, 0)
            # moved, not deleted in place (which --background cannot hand over)
            self.assertIs(j["background"], bool(mode))
            self.assertFalse(exists(a))
            self.assertTrue(exists(fx.p("a/package.json")))
            self.assertTrue(wait_gone(fx.p("a/.vampkill-trash")), "sibling trash not removed")
            self.assertEqual(os.listdir(f"{cache}/vampkill/trashes"), [], "still remembered")

    def other_disk(self, name):
        """A fixture whose folder `disk` is on another disk than the cache."""
        fx = self.fx(name)
        if MACOS:
            self.disk(fx, "disk", "APFS")
        else:
            fx.dir("disk")
            there = self.fx(f"{name}-cache", parent="/dev/shm")
            fx.cache, fx.trash, fx.trashes = there.cache, there.trash, there.trashes
            fx.env["XDG_CACHE_HOME"] = fx.cache
        return fx

    def nothing_left(self, fx):
        """No trash folder on the other disk, and none remembered."""
        def left():
            return [f for f in listing(fx.p("disk")) if ".vampkill-trash" in f] + os.listdir(fx.trashes)
        self.assertTrue(wait_until(lambda: not left()), left())

    @needs_other_disk
    def test_a_worktree_on_another_disk_goes_with_its_build_folders(self):
        fx = self.other_disk("other-disk-wt")
        self.repository(fx)
        other = self.other_repository(fx, "other")
        trees = {"disk/a": "main", "disk/a/node_modules/in": other, "disk/b": "main"}
        folders = "disk/a/node_modules", "disk/a/sub/node_modules", "disk/b/node_modules"
        for command in ("delete-all", "-y"), ("delete", *map(fx.p, [*trees, *folders])):
            for mode in MODES:
                for w, repo in trees.items():
                    fx.git(repo, "worktree", "add", "-q", "--detach", fx.p(w))
                for f in folders:
                    fx.file(f"{f}/p/x.js", 5000)
                j, code = fx.json(*command, "-p", "node,worktrees", *mode)
                self.assertEqual((code, j["failed"], len(j["deleted"])), (0, [], 6), (command, mode))
                self.assertIs(j["background"], bool(mode))  # moved, not deleted in place
                self.assertFalse(exists(fx.p("disk/a")) or exists(fx.p("disk/b")))
                self.nothing_left(fx)

    @needs_other_disk
    def test_a_folder_on_another_disk_goes_with_the_one_around_it(self):
        fx = self.other_disk("other-disk-in")
        for mode in MODES:
            inner = fx.project("disk/a/b")
            j, code = fx.json("delete", "--force", inner, fx.p("disk/a"), *mode)
            self.assertEqual((code, j["failed"], len(j["deleted"])), (0, [], 2), mode)
            self.assertIs(j["background"], bool(mode))
            self.nothing_left(fx)

    @needs_other_disk
    def test_a_worktree_goes_while_the_space_of_its_build_folder_is_being_freed(self):
        def attempt():
            fx = self.other_disk("other-disk-kill")
            w, = self.repository(fx, "disk/w")
            for i in range(2000):
                fx.file(f"disk/w/node_modules/p{i % 40}/{i}.js")
            child = fx.start("delete", f"{w}/node_modules", "--no-size", "-j", "1")
            self.assertTrue(wait_gone(f"{w}/node_modules"))
            child.kill()
            child.wait()
            if not os.listdir(fx.trashes):
                return False
            # this finishes the other one in the background
            j, code = fx.json("delete", "-p", "worktrees", w)
            self.assertEqual((code, j["refused"], j["failed"]), (0, [], []))
            self.assertFalse(exists(w))
            self.nothing_left(fx)
            return True

        self.in_time(attempt)

    @needs_other_disk
    def test_a_trash_that_cannot_be_next_to_the_worktree_is_next_to_the_folder(self):
        fx = self.other_disk("other-disk-closed")
        self.repository(fx, "disk/closed/w", "disk/theirs/v")
        theirs = fx.dir("disk/theirs/.vampkill-trash")
        fx.file("disk/theirs/.vampkill-trash/.vampkill-trash", 5)
        fx.file("disk/theirs/.vampkill-trash/1-0/x.js", 5)
        # one where nothing can be made, and one with a trash folder that belongs to somebody else
        for closed, w in (fx.p("disk/closed"), "disk/closed/w"), (theirs, "disk/theirs/v"):
            a = os.path.dirname(fx.file(f"{w}/node_modules/x.js"))
            os.chmod(closed, 0o555)
            try:
                if os.access(closed, os.W_OK):
                    self.skipTest("root can write everywhere")
                j, code = fx.json("delete", "--background", a)
                self.assertEqual((code, j["background"], exists(a)), (0, True, False), w)
                self.assertTrue(wait_gone(fx.p(f"{w}/.vampkill-trash")), w)
                self.assertTrue(wait_until(lambda: not os.listdir(fx.trashes)), "still remembered")
            finally:
                os.chmod(closed, 0o755)
        self.assertTrue(exists(f"{theirs}/1-0/x.js"))

    def test_a_folder_that_only_has_the_name_of_a_trash_is_left_alone(self):
        fx = self.fx("no-marker")
        mine = os.path.join(fx.trash, "mine.txt")
        os.makedirs(fx.trash)
        write(mine, "x")
        # the one in the cache folder: another is made next to the project
        a = fx.project("a")
        j, code = fx.json("delete", "--background", a)
        self.assertEqual((code, j["background"], exists(a)), (0, True, False))
        self.assertFalse(exists(f"{fx.trash}/.vampkill-trash"), "marked: all of it will be deleted")
        self.assertTrue(wait_gone(fx.p("a/.vampkill-trash")))
        self.assertTrue(wait_until(lambda: not os.listdir(fx.trashes)), "still remembered")
        # that one as well: deleted in place
        a = fx.project("a")
        notes = fx.file("a/.vampkill-trash/notes/a.txt")
        j, code = fx.json("delete", "--background", a)
        self.assertEqual((code, j["background"], exists(a)), (0, False, False))
        self.assertEqual(fx.run("scan").returncode, 0)
        self.assertEqual((listing(fx.trash), listing(fx.p("a/.vampkill-trash"))), (["mine.txt"], ["notes", "notes/a.txt"]))
        self.assertTrue(exists(mine) and exists(notes))
        # an empty one is used: a crash may have come before the marker
        os.remove(mine)
        write(f"{fx.trash}/._.vampkill-trash", "macOS makes these on some disks")
        a = fx.project("a")
        self.assertEqual(fx.json("delete", "--background", a)[0]["background"], True)
        self.assertTrue(wait_until(lambda: listing(fx.trash) == ["._.vampkill-trash", ".vampkill-trash"]), listing(fx.trash))
        os.remove(f"{fx.trash}/._.vampkill-trash")  # or the fixture waits for it

    @needs_other_disk
    def test_a_folder_with_the_name_of_a_trash_next_to_a_worktree_is_left_alone(self):
        fx = self.other_disk("other-disk-no-marker")
        w, = self.repository(fx, "disk/w")
        mine = fx.file("disk/.vampkill-trash/mine.txt")
        fx.file("disk/w/node_modules/x.js")
        j, code = fx.json("delete", "--background", f"{w}/node_modules")
        self.assertEqual((code, j["background"], exists(f"{w}/node_modules")), (0, True, False))
        self.assertTrue(wait_gone(f"{w}/.vampkill-trash"))
        self.assertTrue(wait_until(lambda: not os.listdir(fx.trashes)), "still remembered")
        self.assertEqual((read(mine), os.listdir(os.path.dirname(mine))), (b"xx", ["mine.txt"]))

    def test_leftovers_next_to_a_project_are_resumed_too(self):
        fx = self.fx("resume-sibling")
        keep = self.fx("resume-sibling-keep")
        precious = keep.file("precious.txt", 100)
        os.makedirs(fx.trashes)
        # an interrupted run's trash next to a project
        t = fx.dir("a/.vampkill-trash")
        fx.file("a/.vampkill-trash/.vampkill-trash", 5)
        fx.file("a/.vampkill-trash/111-0/lib/x.js", 5000)
        os.symlink(precious, f"{t}/111-0/link")
        write(f"{fx.trashes}/1", t)
        # a remembered path that is not a trash folder is never touched …
        fx.file("b/node_modules/x.js", 10)
        write(f"{fx.trashes}/2", fx.p("b/node_modules"))
        # … one that is gone is forgotten, one on a disk that is not mounted is kept
        write(f"{fx.trashes}/3", fx.p("b/.vampkill-trash"))
        os.rmdir(fx.dir("b/.vampkill-trash"))
        write(f"{fx.trashes}/4", fx.p("unmounted/c/.vampkill-trash"))
        # (its folder is as it was before, so nobody has removed the trash from it)
        os.utime(fx.dir("mount-point"), (1_600_000_000, 1_600_000_000))
        write(f"{fx.trashes}/5", fx.p("mount-point/.vampkill-trash"))
        self.assertEqual(fx.run("scan").returncode, 0)
        self.assertTrue(wait_gone(t), "leftovers not resumed")
        self.assertEqual(len(read(precious)), 100)
        self.assertTrue(exists(fx.p("b/node_modules/x.js")))
        self.assertFalse(exists(f"{fx.trashes}/3"))
        self.assertTrue(exists(f"{fx.trashes}/4") and exists(f"{fx.trashes}/5"))

    @unittest.skipUnless(MACOS, "needs hdiutil (macOS)")
    def test_a_trash_at_the_root_of_a_disk_is_remembered_while_it_is_not_mounted(self):
        fx = self.fx("unmounted")
        disk = self.disk(fx, "disk", "APFS")
        t = fx.dir("disk/.vampkill-trash")
        fx.file("disk/.vampkill-trash/.vampkill-trash", 5)
        fx.file("disk/.vampkill-trash/111-0/lib/x.js", 5000)
        os.makedirs(fx.trashes)
        write(f"{fx.trashes}/1", t)
        disk.detach()
        self.assertEqual((os.listdir(disk.at), fx.run("scan", fx.home).returncode), ([], 0))
        self.assertTrue(exists(f"{fx.trashes}/1"), "forgotten")
        disk.attach()
        self.assertEqual(fx.run("scan", fx.home).returncode, 0)
        self.assertTrue(wait_gone(t), "not finished")
        # one that somebody removes is forgotten, also when that leaves an empty folder
        t = fx.dir("disk/a/.vampkill-trash")
        write(f"{fx.trashes}/1", t)
        os.rmdir(t)
        self.assertEqual(fx.run("scan", fx.home).returncode, 0)
        self.assertEqual(os.listdir(fx.trashes), [])

    def test_an_earlier_failure_to_free_space_is_announced(self):
        fx = self.fx("announce")
        t = fx.trash
        marker = f"{t}/.vampkill-trash"
        os.makedirs(f"{t}/1-old")
        write(marker, "vampkill\nstuck: disk on fire\n")
        self.assertIn(b"still take up space (disk on fire)", fx.run("scan").stderr)
        # it worked this time, so the note goes away
        self.assertTrue(wait_trash_empty(t))
        self.assertTrue(wait_until(lambda: not exists(marker) or b"stuck" not in read(marker)), "note not removed")
        self.assertEqual(fx.run("scan").returncode, 0)

    def test_scans_never_report_or_enter_trash_folders(self):
        fx = self.fx("skip-trash")
        t = fx.dir("a/.vampkill-trash")
        write(f"{t}/.vampkill-trash", "marker")
        fx.project("a/.vampkill-trash/123", 1, 1)
        fx.dir("a/.vampkill-trash/node_modules")
        j, _ = fx.json("scan", "-t", "node_modules", "--no-ignore-default")
        self.number(j["count"], 0)

    def test_reaper_never_touches_a_folder_without_the_marker(self):
        fx = self.fx("reap-safety")
        # right name, no marker
        no_mark = fx.dir("x/.vampkill-trash")
        fx.file("x/.vampkill-trash/keep/a.js", 10)
        # marker, wrong name
        wrong = fx.dir("y/trash")
        fx.file("y/trash/.vampkill-trash", 5)
        fx.file("y/trash/keep/b.js", 10)
        # marker is a symlink to a file, not a file
        fake = fx.dir("z/.vampkill-trash")
        real_file = fx.file("z/realfile", 5)
        os.symlink(real_file, f"{fake}/.vampkill-trash")
        fx.file("z/.vampkill-trash/keep/c.js", 10)
        # the trash folder itself is a symlink to a real trash folder
        real = fx.dir("w/real")
        fx.file("w/real/.vampkill-trash", 5)
        fx.file("w/real/keep/d.js", 10)
        link = fx.p("w/.vampkill-trash")
        os.symlink(real, link)
        for d in (no_mark, wrong, fake, link):
            self.assertEqual(fx.run("__reap", d).returncode, 0, d)
        for f in ("x/.vampkill-trash/keep/a.js", "y/trash/keep/b.js", "z/.vampkill-trash/keep/c.js",
                  "z/realfile", "w/real/keep/d.js"):
            self.assertTrue(exists(fx.p(f)), f)

    def test_reaper_unlinks_symlinks_in_the_trash_without_following_them(self):
        fx = self.fx("reap-links")
        keep = self.fx("reap-links-keep")
        precious = keep.file("precious/data.txt", 100)
        t = fx.dir("t/.vampkill-trash")
        write(f"{t}/.vampkill-trash", "marker")
        os.symlink(keep.p("precious"), f"{t}/1-dirlink")
        os.symlink(precious, f"{t}/2-filelink")
        fx.file("t/.vampkill-trash/3-dir/x.js", 10)
        os.symlink(keep.p("precious"), f"{t}/3-dir/inner-link")
        # the way a run with `-j 1` starts it
        self.assertEqual(fx.run("__reap", "-j", "1", t).returncode, 0)
        self.assertEqual(trash_entries(t), [])
        self.assertEqual(len(read(precious)), 100)

    def test_reaper_big_files_first_keeps_links_targets_and_hard_links(self):
        # Big files are unlinked in a pass of their own: it must be as careful as the full one.
        big = 2_000_000
        fx = self.fx("reap-big")
        keep = self.fx("reap-big-keep")
        behind_dir = keep.file("precious/big.bin", big)
        behind_file = keep.file("single.bin", big)
        shared = keep.file("store/shared.bin", big)
        nm = fx.project("a", 2, 2)
        fx.file("a/node_modules/pkg0/native.node", big)
        os.symlink(keep.p("precious"), f"{nm}/pkg0/dirlink")
        os.symlink(behind_file, f"{nm}/pkg1/filelink")
        os.link(shared, f"{nm}/pkg1/hard.bin")
        _, code = fx.json("delete", "--background", nm)
        self.assertEqual(code, 0)
        self.assertTrue(wait_trash_empty(fx.trash))
        for f in (behind_dir, behind_file, shared):
            self.assertEqual(len(read(f)), big, f)

    def test_read_only_folders_inside_are_unlocked(self):
        for mode in MODES:
            fx = self.fx("reap-ro")
            a = fx.project("a", 2, 2)
            for d in ("pkg0/lib", "pkg0", "pkg1/lib"):
                os.chmod(f"{a}/{d}", 0o555)
            j, code = fx.json("delete", a, *mode)
            self.assertEqual(code, 0, j)
            self.assertFalse(exists(a))
            if mode:
                self.assertTrue(wait_trash_empty(fx.trash), "left in trash")
            self.assertEqual(trash_entries(fx.trash), [])

    def test_read_only_top_folder_is_reported_not_lost(self):
        # Moving a directory to another parent needs write access to it (Linux, and macOS at
        # least on APFS). Then it is deleted in place, and what cannot be deleted is reported.
        fx = self.fx("ro-top")
        a = fx.project("a", 1, 1)
        os.chmod(a, 0o555)
        j, code = fx.json("delete", a)
        if os.geteuid() == 0:
            self.assertEqual(code, 0)
        elif exists(a):  # it failed loudly
            os.chmod(a, 0o755)
            self.assertEqual(code, 1)
            self.assertEqual(len(j["failed"]), 1)
        else:  # the system allows the move, and it was emptied
            self.assertEqual(code, 0)
            self.assertTrue(wait_trash_empty(fx.trash))

    def test_leftovers_are_resumed_at_startup(self):
        fx = self.fx("resume")
        keep = self.fx("resume-keep")
        precious = keep.file("precious.txt", 100)
        t = fx.trash
        os.makedirs(f"{t}/111-old/pkg/lib")
        write(f"{t}/.vampkill-trash", "marker")
        write(f"{t}/111-old/pkg/lib/a.js", b"x" * 5000)
        os.symlink(precious, f"{t}/111-old/pkg/link")
        # any normal command notices the leftovers and starts a reaper
        self.assertEqual(fx.run("scan").returncode, 0)
        self.assertTrue(wait_trash_empty(t), "leftovers not resumed")
        self.assertTrue(os.path.isfile(f"{t}/.vampkill-trash"), "marker must stay")
        self.assertEqual(len(read(precious)), 100)

    def test_dry_run_never_moves_anything_to_the_trash(self):
        fx = self.fx("dry-trash")
        a = fx.project("a", 1, 1)
        fx.json("delete-all", "-y", "--dry-run", "-t", "node_modules")
        self.assertTrue(exists(a))
        self.assertEqual(trash_entries(fx.trash), [])

    # ───────────── size cache ─────────────

    def test_cache_is_reused_and_invalidated_by_installs(self):
        fx = self.fx("cache")
        a = fx.project("a", 2, 2)
        j, _ = fx.json("scan", "-t", "node_modules")
        self.assertTrue(exists(f"{fx.cache}/vampkill/sizes.tsv"))
        first = j["total_bytes"]
        # Change contents without touching any signature input: cached (stale) size is reused …
        write(f"{a}/pkg0/lib/f0.js", b"y" * 200_000)
        j, _ = fx.json("scan", "-t", "node_modules", "--no-index")
        self.number(j["total_bytes"], first, "cache should be used")
        # … --no-cache re-measures …
        j, _ = fx.json("scan", "-t", "node_modules", "--no-cache")
        self.number(j["total_bytes"], du_files(a))
        # … and an "install" (the package manager rewrites its lockfile) invalidates it.
        time.sleep(0.02)
        write(f"{a}/.package-lock.json", '{"changed":true}')
        j, _ = fx.json("scan", "-t", "node_modules")
        self.number(j["total_bytes"], du_files(a))

    def test_a_folder_that_grows_without_an_install_is_measured_again(self):
        fx = self.fx("cache-grows")
        nm = fx.project("a")
        fx.file("a/node_modules/.cache/babel/deep/1", 10)
        fx.file("a/package-lock.json", 10)
        fx.file("a/.next/server/page.js", 10)
        next_ = fx.p("a/.next")

        def scan():
            j, _ = fx.json("scan", "--no-index", "--min-size", "10MB")
            self.number(j["count"], len(j["results"]))
            return paths(j["results"])

        self.assertEqual(scan(), [])
        fx.file("a/.next/server/big.js", 11 << 20)
        self.assertEqual(scan(), [next_])
        # the times of .cache and .cache/babel do not change
        fx.file("a/node_modules/.cache/babel/deep/2", 11 << 20)
        self.assertEqual(scan(), [next_, nm])
        for p in (nm, next_):
            j, _ = fx.json("delete", p, "--dry-run")
            self.assertGreater(j["would_free_bytes"], 11 << 20)

    def test_cache_ignores_folders_without_lockfiles(self):
        fx = self.fx("nocache")
        nm = fx.dir("a/node_modules/x")
        fx.file("a/node_modules/x/i.js", 10)
        fx.json("scan", "-t", "node_modules")
        write(f"{nm}/big.js", b"z" * 100_000)
        j, _ = fx.json("scan", "-t", "node_modules")
        self.number(j["total_bytes"], du_files(fx.p("a/node_modules")))

    def test_tests_never_write_the_real_cache(self):
        # Guard for the test harness itself.
        fx = self.fx("guard")
        self.assertEqual(fx.run("scan").returncode, 0)
        self.assertTrue(fx.root.startswith(os.path.realpath(tempfile.gettempdir()) + os.sep))


if __name__ == "__main__":
    main(Cli)

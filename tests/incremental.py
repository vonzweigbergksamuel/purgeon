#!/usr/bin/env python3
"""Incremental rescans through the real macOS change journal (FSEvents): after each kind of
change, a rescan that uses the index must give exactly what a fresh `--no-cache` walk gives.
macOS only: Linux has no journal, and the index is off there. Most come from purgeon's
tests/incremental.rs.

usage: tests/incremental.py PROGRAM [TEST_NAME...]"""
import os, shutil, unittest

from harness import MACOS, Case, Term, main, paths, wait_trash_empty


def results(j):
    return {r["path"]: (r["bytes"], r["project_mtime"]) for r in j["results"]}


def index_files(fx):
    folder = f"{fx.cache}/vampkill"
    return [f"{folder}/{n}" for n in os.listdir(folder) if n.startswith("index-")]


def read_index(file):
    """The fields of its first line (magic, version, uuid, event id, last full walk, root), and the rest."""
    with open(file, encoding="utf-8", newline="") as f:
        head, _, body = f.read().partition("\n")
    return head.split("\t"), body


def write_index(file, head, body):
    with open(file, "w", encoding="utf-8", newline="") as f:
        f.write("\t".join(head) + "\n" + body)


@unittest.skipUnless(MACOS, "needs the change journal of macOS")
class Incremental(Case):
    def scan(self, fx, *extra):
        j, code = fx.json("scan", "-p", "node,rust,dotnet", *extra)
        self.assertEqual(code, 0)
        return j

    def prime(self, fx):
        """The first scan: a full walk that leaves an index behind."""
        j = self.scan(fx)
        self.assertEqual(j["index"], "full")
        return j

    def check(self, fx):
        """Rescan with the index and compare with a fresh walk that measures everything."""
        inc = self.scan(fx)
        self.assertEqual(inc["index"], "incremental", "index not used")
        truth = self.scan(fx, "--no-cache")
        self.assertEqual(truth["index"], "off")
        self.assertEqual(results(inc), results(truth), "incremental != full walk")
        return inc

    def base(self, name):
        fx = self.fx(name)
        fx.project("a", 2, 3)
        fx.project("b", 3, 3)
        fx.project("c/inner", 1, 2)
        return fx

    def test_unchanged_tree(self):
        fx = self.base("inc-same")
        first = self.prime(fx)
        again = self.check(fx)
        self.assertEqual(results(first), results(again))
        self.assertEqual(len(index_files(fx)), 1)

    def test_add_a_project(self):
        fx = self.base("inc-add")
        self.prime(fx)
        fx.project("new/proj", 2, 2)
        self.number(self.check(fx)["count"], 4)

    def test_delete_one(self):
        fx = self.base("inc-del")
        self.prime(fx)
        shutil.rmtree(fx.p("b/node_modules"))
        self.number(self.check(fx)["count"], 2)

    def test_grow_one(self):
        fx = self.base("inc-grow")
        self.prime(fx)
        fx.file("a/node_modules/pkg0/lib/big.js", 500_000)
        self.check(fx)

    def test_an_edit_that_the_size_cache_does_not_notice(self):
        fx = self.base("inc-edit")
        first = self.prime(fx)["total_bytes"]
        fx.file("a/node_modules/pkg0/lib/f0.js", 200_000)
        self.number(self.scan(fx, "--no-index")["total_bytes"], first, "cache should be used")
        self.assertGreater(self.check(fx)["total_bytes"], first)

    def test_rename_a_folder_holding_projects(self):
        fx = self.base("inc-mv")
        self.prime(fx)
        os.rename(fx.p("c"), fx.p("c-renamed"))
        j = self.check(fx)
        self.assertTrue([p for p in paths(j["results"]) if "c-renamed" in p])

    def test_remove_the_marker_of_a_rule_based_target(self):
        fx = self.base("inc-rule")
        fx.file("r/Cargo.toml", 10)
        fx.file("r/target/debug/app", 20_000)
        fx.project("r/target/x", 1, 1)  # only found once `target` is a normal folder
        self.number(self.prime(fx)["count"], 4)
        os.remove(fx.p("r/Cargo.toml"))
        self.number(self.check(fx)["count"], 4)  # r/target out, r/target/x/node_modules in
        fx.file("r/Cargo.toml", 10)
        self.check(fx)

    def test_remove_package_json_next_to_dot_next(self):
        fx = self.base("inc-next")
        fx.file("web/package.json", 10)
        fx.file("web/.next/cache/x.js", 5000)
        self.prime(fx)
        os.remove(fx.p("web/package.json"))
        self.check(fx)

    def test_background_delete_then_rescan(self):
        fx = self.base("inc-bg")
        self.prime(fx)
        _, code = fx.json("delete", "--background", fx.p("a/node_modules"))
        self.assertEqual(code, 0)
        self.number(self.check(fx)["count"], 2)
        self.assertTrue(wait_trash_empty(fx.trash, 20))
        self.check(fx)

    def test_many_rescans_in_a_row(self):
        fx = self.base("inc-many")
        self.prime(fx)
        for i in range(5):
            fx.project(f"n{i}", 1, 1)
            self.check(fx)

    def test_swap_two_projects(self):
        fx = self.base("inc-swap")
        self.prime(fx)
        os.rename(fx.p("a"), fx.p("tmp"))
        os.rename(fx.p("b"), fx.p("a"))
        self.check(fx)
        # and the size cache did not learn a wrong size
        self.assertEqual(results(self.scan(fx, "--no-index")), results(self.scan(fx, "--no-cache")))

    def test_rename_that_only_changes_case_or_accents(self):
        fx = self.base("inc-case")
        fx.project("Proj", 1, 1)
        self.prime(fx)
        os.rename(fx.p("Proj"), fx.p("proj"))
        self.number(self.check(fx)["count"], 4)
        # the same letter, composed and decomposed
        for name in ("caf\u00e9", "nai\u0308ve"):
            fx.project(name, 1, 1)
            self.check(fx)
            os.rename(fx.p(name), fx.p("plain"))
            self.check(fx)
            os.rename(fx.p("plain"), fx.p(name))
            self.check(fx)

    def test_another_disk_below_the_root(self):
        fx = self.base("inc-disk")
        self.prime(fx)
        disk = self.disk(fx, "disk", "APFS")
        self.assertEqual(self.scan(fx)["index"], "full", "mounted since")
        # macOS may report the mount itself a little later: no reason for another full walk
        self.check(fx)
        fx.project("disk/one", 1, 1)
        self.number(self.check(fx)["count"], 4)
        fx.project("disk/two", 1, 1)
        shutil.rmtree(fx.p("disk/one"))
        fx.file("disk/two/node_modules/big.js", 400_000)
        self.number(self.check(fx)["count"], 4)
        disk.detach()
        j = self.scan(fx)
        self.assertEqual(j["index"], "full", "unmounted since")
        self.number(j["count"], 3)

    def test_data_volume_paths_do_not_use_the_index(self):
        fx = self.base("inc-data")
        for _ in range(2):  # the same folder by another path
            self.assertEqual(self.scan(fx, f"/System/Volumes/Data{fx.work}")["index"], "off")

    def test_elapsed_time_includes_reading_the_journal(self):
        fx = self.base("inc-time")
        self.prime(fx)
        self.assertGreater(self.check(fx)["elapsed_ms"], 0)

    def test_incremental_scans_do_not_postpone_the_full_walk(self):
        fx = self.base("inc-age")
        self.prime(fx)
        file, = index_files(fx)

        def walked():
            return int(read_index(file)[0][4])

        def set_walked(when):
            head, body = read_index(file)
            head[4] = str(when)
            write_index(file, head, body)

        now = walked()
        two_days_ago = now - 2 * 86400
        set_walked(two_days_ago)
        self.assertEqual(self.scan(fx)["index"], "incremental")
        self.assertEqual(walked(), two_days_ago)
        set_walked(now + 86400)  # a clock that was wrong
        self.assertEqual(self.scan(fx)["index"], "full")

    def test_stale_or_foreign_index_means_a_full_walk(self):
        fx = self.base("inc-stale")
        self.prime(fx)
        file, = index_files(fx)
        head, body = read_index(file)
        head[4] = "1000"  # 1970: too old
        write_index(file, head, body)
        self.assertEqual(self.scan(fx)["index"], "full")
        head, _ = read_index(file)
        self.assertNotEqual(head[4], "1000", "a full walk writes a fresh index")
        head[2] = "00000000-0000-0000-0000-000000000000"  # another journal
        write_index(file, head, body)
        self.assertEqual(self.scan(fx)["index"], "full")
        for flag in ("--no-index", "--no-cache", "--no-size"):  # these never use it
            self.assertEqual(self.scan(fx, flag)["index"], "off", flag)

    def test_a_rescan_finds_worktrees_of_old_and_new_repositories(self):
        fx = self.fx("inc-worktrees")

        def repo(name):
            folder = fx.dir(name)
            fx.git(folder, "init", "-q")
            fx.git(folder, "commit", "-q", "--allow-empty", "-m", "a")
            return folder

        def add(folder, name):
            fx.git(folder, "worktree", "add", "-q", fx.p(name))

        def look(scanned, worktrees):
            t = Term(fx, "--select-all")
            t.wait_for(scanned, 30)
            t.press("\rm")
            for w in worktrees:
                t.wait_for(w, 30)
            t.press("q")
            self.assertEqual(t.wait(), 0)
            return t

        old = repo("old")
        fx.dir("plain")  # a folder now, a repository later
        t = look("✓ scanned in", [])
        self.assertFalse(t.shows("tree-of"))
        add(old, "tree-of-old")
        add(repo("new"), "tree-of-new")
        add(repo("plain"), "tree-of-plain")
        everything = ["tree-of-old", "tree-of-new", "tree-of-plain"]
        look("✓ rescanned in", everything)
        look("✓ rescanned in", everything)  # now from the index

    def test_a_rescan_notices_edited_files(self):
        fx = self.fx("inc-edited")
        for p in ("a", "b", "c"):
            fx.project(p, 1, 1)
            fx.file(f"{p}/src/deep/x.js", 10)
        fx.age()

        def safe(scanned, screen):
            t = Term(fx, "-t", "node_modules")
            t.wait_for(scanned, 30)
            t.press("\r")
            t.wait_for(screen, 30)
            t.press("q")
            self.assertEqual(t.wait(), 0)

        fx.file("a/src/deep/x.js", 11)
        safe("✓ scanned in", "in 2 of 2 folders will be deleted")
        fx.file("b/src/deep/x.js", 11)
        safe("✓ rescanned in", "in 1 of 1 folder will be deleted")
        # both are in the index now
        safe("✓ rescanned in", "in 1 of 1 folder will be deleted")

    def test_ages_come_from_the_index_and_from_edited_files(self):
        fx = self.fx("inc-ages")
        for p in ("a", "b", "c", "moved", "repo/d"):
            fx.project(p)
            fx.file(f"{p}/src/deep/x.js", 10)
        fx.git("repo", "init", "-q")
        fx.age()
        fx.file("a/src/deep/x.js", 11)
        fx.file("moved/src/deep/x.js", 11)

        def young(index):
            j, _ = fx.json("scan", "-s", "path")
            self.assertEqual(j["index"], index)
            return [os.path.relpath(r["path"], fx.work).removesuffix("/node_modules")
                    for r in j["results"] if r["age_days"] == 0]

        self.assertEqual(young("full"), ["a", "moved"])
        self.assertEqual(young("incremental"), ["a", "moved"])  # from the index
        fx.file("b/src/deep/x.js", 11)
        os.rename(fx.p("moved"), fx.p("new-name"))
        fx.file("repo/.git/logs/HEAD")
        for _ in range(2):  # from the journal, then from the index
            self.assertEqual(young("incremental"), ["a", "b", "new-name", "repo/d"])
        os.remove(fx.p("b/src/deep/x.js"))
        os.utime(fx.p("b/src/deep"), (0, 0))
        self.assertEqual(young("incremental"), ["a", "new-name", "repo/d"])

    @unittest.skipIf(os.geteuid() == 0, "root may read everything")
    def test_a_folder_that_cannot_be_read_keeps_the_age_unknown(self):
        fx = self.fx("inc-closed")
        for p in "a", "b", "c", "d":
            fx.project(p)
            fx.file(f"{p}/src/x.js", 10)
        fx.project("a/src/inner")
        fx.git("c", "init", "-q")
        fx.age()

        def ages(index):
            j, _ = fx.json("scan", "-s", "path")
            self.assertEqual(j["index"], index)
            return {os.path.relpath(r["path"], fx.work).removesuffix("/node_modules"): r["age_days"] and r["age_days"] > 90
                    for r in j["results"]}

        os.chmod(fx.p("a/src"), 0)
        try:
            self.assertEqual(ages("full"), {"a": None, "b": True, "c": True, "d": True})
            for _ in range(2):  # from the index
                self.assertEqual(ages("incremental"), {"a": None, "b": True, "c": True, "d": True})
            fx.file("b/src/x.js", 11)  # and then nobody may look
            for p in "b/src", "c/.git", "d":
                os.chmod(fx.p(p), 0)
            for _ in range(2):  # `d` is not found, as in a full walk
                self.assertEqual(ages("incremental"), {"a": None, "b": None, "c": None})
        finally:
            for p in "a/src", "b/src", "c/.git", "d":
                os.chmod(fx.p(p), 0o755)
        # what is in it is found again
        self.assertEqual(ages("incremental"), {"a": True, "a/src/inner": True, "b": 0, "c": True, "d": True})

    def test_worktrees_are_found_and_checked_again(self):
        fx = self.fx("inc-worktrees")
        fx.project("main")
        fx.git("main", "init", "-q")
        fx.git("main", "commit", "-q", "--allow-empty", "-m", "a")

        def trees(index):
            j, _ = fx.json("scan", "-p", "node,worktrees", "-s", "path")
            self.assertEqual(j["index"], index)
            return [(r["branch"], r["unsaved"]) for r in j["results"] if r["target"] == "worktree"]

        self.assertEqual(trees("full"), [])
        fx.git("main", "worktree", "add", "-q", fx.p("w"))
        self.assertEqual(trees("incremental"), [("w", None)])
        fx.file("w/idea.txt")
        for _ in range(2):
            self.assertEqual(trees("incremental"), [("w", "1 file not committed")])
        _, code = fx.json("delete", "-p", "worktrees", "--force", fx.p("w"))
        self.assertEqual((code, trees("incremental")), (0, []))

    def test_an_index_of_an_older_vampkill_is_ignored(self):
        fx = self.base("inc-format")
        fx.age()
        self.prime(fx)
        file, = index_files(fx)
        head, body = read_index(file)
        self.assertEqual(head[:2], ["vampkill-index", "5"])
        # Version 3 named the folders with lately changed files, without the time.
        head[1] = "3"
        write_index(file, head, body + f"changed\t{fx.work}/a\n")
        self.assertEqual(self.scan(fx)["index"], "full")
        self.assertEqual(read_index(file)[0][1], "5")
        write_index(file, read_index(file)[0], body + f"changed\t{fx.work}/a\n")  # not a line of version 5
        self.assertEqual(self.scan(fx)["index"], "full")


if __name__ == "__main__":
    main(Incremental)

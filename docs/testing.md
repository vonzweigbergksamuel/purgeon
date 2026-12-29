# Tests and CI

```bash
./ci.sh                        # exactly what CI runs: check, lint, unit tests, npm script types, all suites
./ci.sh PROGRAM                # only the tests of a built program
blood test                     # 62 unit tests (the incremental planner, worktrees, the TUI and safety, on every OS)
tests/cli.py PROGRAM [TEST...] # 108 tests of the command line, deleting, the background process and the TUI
tests/incremental.py PROGRAM   # 23 macOS tests against the real FSEvents journal
tests/parity.py PROGRAM        # 10 parity tests against npkill 1.0.0 as the oracle (needs npkill)
bench/bench.sh small|large [N] # cold scan, warm rescan, delete-all, --background: vampkill vs npkill vs rm -rf
bench/tui_deletes.py [N]       # N folders deleted one by one in the TUI, against one batch, rm -rf and npkill
bench/space_curve.py PROJECT   # how soon the space comes back, on a copy of a real project
```

- **Every test builds its own fixture trees** in a fresh temporary folder, with `HOME` and `XDG_CACHE_HOME` inside it, so no test ever reads your real files or cache. (The tests that need a second disk mount a small disk image in that folder on macOS. On Linux they put the cache in a folder of its own in `/dev/shm`.)
- **The tests started as those of purgeon 0.1.1**, ported: `tests/*.py` from its `tests/*.rs`, and `src/tests/` from its unit tests.
- **The parity tests** run npkill and vampkill on the same fixture and compare the folders found, the sensitivity flags, the sizes, the JSON schema, and the tree that is left after `delete-all`.
- **Safety tests:**
  - deletion never follows symlinks (content behind a symlink survives);
  - hard links survive;
  - deletion refuses non-targets, symlinks, files, sensitive paths and folders without their marker file;
  - a build folder stays when a worktree in it is locked or has unsaved work, wherever its repository is, and so does everything around a folder that had to stay;
  - a dry run changes nothing, and the demo looks at no file;
  - the background process keeps symlink targets and hard links too, never touches a folder without a real marker file (or a symlinked one), unlocks read-only folders it owns, and resumes leftovers, also next to projects on other disks;
  - a trash folder that is swapped for a symlink while it is being emptied redirects nothing;
  - Ctrl-C, `q` in the TUI and a closed terminal hand over to the background, and a background process that cannot start is reported;
  - every folder is checked again right before it is deleted (results may come from an index or an old TUI scan).
- **The incremental planner** is unit-tested on every OS: after each kind of change (new project, install, delete, grow, rename, a rule's marker file added or removed, symlinks, ignored folders) it must give exactly what a full walk gives. On macOS the same is checked end to end against the real journal.

## CI

- `ci.yml` runs `./ci.sh` on macOS (arm64) and Linux (arm64 and x64). `ci-ok` is the one required check.
- `release.yml` builds the program for four platforms, and runs the suites and the npm packages (install, scan, delete) on each kind of machine. A Linux program that would not start on Ubuntu 24.04, because it needs a newer glibc, fails the build. It runs on tags and on pull requests that touch the code or the packaging.
- `bench.yml` is a weekly or manual benchmark, not a merge gate: shared runners are too noisy for that.
- The Blood compiler is pinned with its checksums in `.github/install-blood.sh`. Blood has no compiler for Intel Macs, so that program is cross-compiled.
- Security: a read-only token, actions pinned to a commit, `persist-credentials: false`, no secrets, no `pull_request_target`, timeouts on every job.

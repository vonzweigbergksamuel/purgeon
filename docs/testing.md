# Tests and CI

```bash
./ci.sh                        # exactly what CI runs: check, lint, unit tests, npm script types, parity
./ci.sh PROGRAM                # only the tests of a built program: its version, and parity
blood test                     # the unit tests
tests/parity.py PROGRAM        # 9 parity tests against npkill 1.0.0 as the oracle (needs npkill)
bench/bench.sh small|large [N] # cold scan, warm rescan, delete-all, --background: varney vs npkill vs rm -rf
bench/tui_deletes.py [N]       # needs the TUI, so it does not work with varney yet
bench/space_curve.py PROJECT   # needs `delete`, so it does not work with varney yet
```

- **Every test builds its own fixture trees** in a fresh temporary folder, with `HOME` inside it.
- **The parity tests** are the 9 of purgeon's `tests/parity.rs`. Each runs npkill and varney on the same fixture and compares the folders found, the sensitivity flags, the sizes, the JSON schema, and the tree that is left after `delete-all`.
- **`test_delete_all_same_result` is an expected failure**, because deleting is not ported. Once it passes, the run fails until the mark is taken away.

## Still to port from purgeon 0.1.1

These describe behaviour that varney does not have yet. Port them together with it (`git show v0.1.1:FILE`):

| Tests | What they hold |
|---|---|
| `tests/cli.rs` (65) | the command line, the JSON, every rule for deleting, the background process, Ctrl-C |
| `tests/incremental.rs` (18) | rescans from the FSEvents journal give what a full scan gives |
| `src/tests/`, `src/tui/tests.rs` (57) | the incremental planner, the TUI, ages, worktrees, deletion |

## CI

- `ci.yml` runs `./ci.sh` on macOS (arm64) and Linux (arm64 and x64). `ci-ok` is the one required check.
- `release.yml` builds the program for four platforms, and runs parity with npkill and the npm packages on each kind of machine. It runs on tags and on pull requests that touch the code or the packaging. On a tag the npm test also deletes a folder, so a version that cannot delete is never released.
- `bench.yml` is a weekly or manual benchmark, not a merge gate: shared runners are too noisy for that.
- The Blood compiler is pinned with its checksums in `.github/install-blood.sh`. Blood has no compiler for Intel Macs, so that program is cross-compiled.
- Security: a read-only token, actions pinned to a commit, `persist-credentials: false`, no secrets, no `pull_request_target`, timeouts on every job.

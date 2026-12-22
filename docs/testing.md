# Tests and CI

```bash
./ci.sh                        # exactly what CI runs: deps gate, fmt, clippy -D warnings, all tests
cargo test --test cli          # 73 tests of our own (~10 s)
cargo test --bin purgeon       # 60 unit tests (the incremental planner, the TUI and safety, on every OS)
cargo test --test incremental  # 19 macOS tests against the real FSEvents journal
cargo test --test parity       # 10 parity tests against npkill 1.0 as the oracle (needs npkill)
bench/bench.sh small|large [N] # cold scan, warm rescan, delete-all, --background: purgeon vs npkill vs rm -rf
bench/tui_deletes.py [N]       # N folders deleted one by one in the TUI, against one batch, rm -rf and npkill
bench/space_curve.py PROJECT   # how soon the space comes back, on a copy of a real project
```

- **Every test builds its own fixture trees** in `$TMPDIR/purgeon-tests`. `HOME` and `XDG_CACHE_HOME` point inside the fixture, so no test ever reads your real files or cache. (One Linux test puts its cache in a folder of its own in `/dev/shm`, because it needs a second disk.) The benchmark only works in a fresh `mktemp` directory that has a sentinel file.
- **The parity tests** cover npkill 1.0.0's rules (48 rules extracted from its source). Each test runs npkill and purgeon on the same fixture and compares: the folders found, the sensitivity flags, sizes (npkill's formula is checked separately), the JSON schema, and the remaining tree after `delete-all`.
- **Safety tests:**
  - deletion never follows symlinks (content behind a symlink survives);
  - hardlinks survive;
  - deletion refuses non-targets, symlinks, files, sensitive paths and folders without their marker file;
  - dry-run changes nothing;
  - the background reaper keeps symlink targets and hard links too, never touches a folder without a real marker file (or a symlinked one), unlocks read-only folders it owns, and resumes leftovers, also next to projects on other disks;
  - a trash folder that is swapped for a symlink while it is being emptied redirects nothing;
  - Ctrl-C, `q` in the TUI and a closed terminal hand over to the background, and a background process that cannot start is reported;
  - every folder is checked again right before it is deleted (results may come from an index or an old TUI scan).
- **The incremental planner** is unit-tested on every OS: after each kind of change (new project, install, delete, grow, rename, a rule's marker file added or removed, symlinks, ignored folders) it must give exactly what a full walk gives. On macOS the same is checked end to end against the real journal.
- **Mutation-checked:** each safety property was broken on purpose, and the right test went red.

## CI (`.github/workflows/ci.yml`)
- `lint`: zero dependencies (supply-chain gate), `cargo fmt --check`, `clippy -D warnings`.
- `test` on macOS + Linux: own tests + parity tests with a pinned npkill 1.0.0 (`--ignore-scripts`), then a release build smoke test.
- `ci-ok`: one aggregate check. Make it **required** in branch protection or the merge queue (Settings → Rules), so only green changes get in.
- Security:
  - `permissions: contents: read`;
  - every action pinned to a commit SHA (Dependabot keeps them up to date);
  - `persist-credentials: false`;
  - no secrets, no `pull_request_target`;
  - timeouts on every job.
- `bench.yml`: weekly / manual benchmark. Not a merge gate, because shared runners are too noisy for timing thresholds.

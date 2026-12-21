# purgeon

A very fast alternative to npkill, written in Rust with no dependencies. It finds `node_modules` folders and other build and cache folders, shows how big they are, and deletes the ones you choose. You can use the TUI yourself, or an agent can drive it through JSON.

```bash
cargo build --release              # → target/release/purgeon
purgeon                              # TUI, node profile
purgeon -t node_modules              # only node_modules
purgeon -t .turbo,.next              # only those folders
purgeon -p python,rust               # profiles; `purgeon -p` lists them
purgeon ~/code --select-all          # start with everything selected
purgeon scan ~/code --json           # for scripts/agents
purgeon delete <path>... --json      # agent-safe delete
```

## How it is fast

- **Deleting is a rename.** `delete`, `delete-all` and the TUI move each folder into a trash folder on the same disk (`~/.cache/purgeon/.purgeon-trash`, or a `.purgeon-trash` next to the folder on other disks). That is one `rename(2)` per folder, so the folder is gone from the project at once. A detached `purgeon __reap` process then frees the space in parallel. `--wait` deletes in place instead and returns once the space is free. The reaper only ever empties folders named `.purgeon-trash` that hold the marker file, never follows symlinks, and an interrupted reaper is resumed by the next purgeon command.
- **Rescans read the change journal (macOS).** After a scan, purgeon keeps an index of what it found. The next scan of the same folder with the same options asks FSEvents what changed since then, and only measures or walks that. It walks the whole tree again when the journal lost events, the index is more than 3 days old, or you pass `--no-index`, `--no-cache` or `--no-size`. JSON output says which happened: `"index": "incremental" | "full" | "off"`.
- **Sizes of unchanged folders are cached**, also on Linux, and `delete` uses them instead of measuring again.
- Parallel walk, and on macOS `getattrlistbulk(2)` (names, types and sizes of a whole directory per syscall).

## Benchmarks

Each metric is reported on its own. Some are limited by the file system, and those are not 100x faster and never will be.

### Synthetic fixture, Linux (cloud VM, x86_64)

`bench/bench.sh large 3`: 120 node_modules, 188k files, 1.9 GB, best of 3. "Cold" means no purgeon cache, but the OS page cache is warm (the tree was just copied).

| metric | npkill 1.0.0 | purgeon | `rm -rf` | speedup |
|---|---|---|---|---|
| cold scan (search + sizes) | 0.91 s | **0.21 s** | – | 4x |
| warm rescan (after one scan; size cache, no journal on Linux) | 1.05 s | **0.016 s** | – | 65x |
| `delete-all`: until the command returns | 29.3 s | **0.21 s** | 28.3 s | **140x** |
| `delete-all` after a scan: until the command returns | 29.3 s | **0.018 s** | – | **1600x** |
| `delete-all --wait` | – | 29.4 s | – | – |
| until the disk space is actually free | 28.0 s | 27.5 s | 26.0 s | 1x (file system bound) |

### Synthetic fixture, macOS (GitHub runner, arm64)

MACOS_TABLE

### Home folder (MacBook, ~/, 805 node_modules, 171 GB), before this change

| | time |
|---|---|
| npkill 1.0.0 `--json` | 106 s |
| purgeon, first run | 40 s |
| purgeon, next runs (size cache) | 5.7 s |

The cached sizes match a fresh `--no-cache` measurement exactly (0 differences across 805 folders). Rescans through the journal have not been timed on this home folder yet. Run `purgeon scan ~ --json` twice; the second run says `"index":"incremental"` and reports its `elapsed_ms`.

### What is and is not 100x

- **Deleting, as you experience it: yes.** The command returns, and the folders are gone from your projects, 140x sooner than npkill on a cold cache and ~1600x sooner after a scan.
- **Rescans: yes on macOS** (the journal makes them independent of tree size), **65x on Linux** (size cache only).
- **Cold first scan: no.** It has to read every directory (4x here; 2.6x on the old home-folder run).
- **The disk space coming back: no.** Unlinking ~190k files takes as long as the file system needs, for purgeon, npkill and `rm -rf` alike. purgeon just does it in the background.

## Parity with npkill 1.0

| npkill | purgeon |
|---|---|
| profiles `-p`, `-t` targets | ✓ (+ marker files: `target` only next to Cargo.toml/pom.xml) |
| `-d`, `-f/--full`, `-E`, `--exclude-hidden-directories` | ✓ |
| `-s size/path/age`, `--older-than` | ✓ (age = project lockfiles/package.json, not the newest file in the whole project) |
| `--include-sensitive`, `--no-ignore-default` | ✓ |
| `--delete-all -y`, `--dry-run` | ✓ (`delete-all` subcommand) |
| `--json`, `--json-stream` | ✓ (`--json`, `--ndjson`) |
| `--no-size/--no-stats` | ✓ |
| TUI: space/del, multi-select `t`, `/` search, `o` open, PgUp/PgDn | ✓ + `a` select all, `--select-all` |
| right-hand info panel (←/→), `e` error log, `--size-unit`, `.npkillrc` | – |
| | `delete PATH…` with safety checks, `--min-size`, `--limit`, size cache |

Agent skill: `skills/purgeon/SKILL.md` (copy it to `~/.claude/skills/purgeon/`).

## Tests and CI

```bash
./ci.sh                        # exactly what CI runs: deps gate, fmt, clippy -D warnings, all tests
cargo test --test cli          # 44 tests of our own (~0.5 s)
cargo test --bin purgeon       # 20 unit tests (the incremental planner, on every OS)
cargo test --test incremental  # 10 macOS tests against the real FSEvents journal
cargo test --test parity       # 9 parity tests against npkill 1.0 as the oracle (needs npkill)
bench/bench.sh small|large [N] # cold scan, warm rescan, delete-all, space freed: purgeon vs npkill vs rm -rf
```

- **Every test builds its own fixture trees** in `$TMPDIR/purgeon-tests`. `HOME` and `XDG_CACHE_HOME` point inside the fixture, so no test ever reads your real files or cache. The benchmark only works in a fresh `mktemp` directory that has a sentinel file.
- **The parity tests** cover npkill 1.0.0's rules (48 rules extracted from its source). Each test runs npkill and purgeon on the same fixture and compares: the folders found, the sensitivity flags, sizes (npkill's formula is checked separately), the JSON schema, and the remaining tree after `delete-all`.
- **Safety tests:**
  - deletion never follows symlinks (content behind a symlink survives);
  - hardlinks survive;
  - deletion refuses non-targets, symlinks, files, sensitive paths and folders without their marker file;
  - dry-run changes nothing;
  - the background reaper keeps symlink targets and hard links too, never touches a folder without a real marker file (or a symlinked one), unlocks read-only folders it owns, and resumes leftovers;
  - every folder is checked again right before it is deleted (results may come from an index or an old TUI scan).
- **The incremental planner** is unit-tested on every OS: after each kind of change (new project, install, delete, grow, rename, a rule's marker file added or removed, symlinks, ignored folders) it must give exactly what a full walk gives. On macOS the same is checked end to end against the real journal.
- **Mutation-checked:** each safety property was broken on purpose, and the right test went red.

### CI (`.github/workflows/ci.yml`)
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

## License

MIT, see [LICENSE](LICENSE).

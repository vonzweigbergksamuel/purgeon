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

## Benchmark (MacBook, ~/, 805 node_modules, 171 GB)

| | time |
|---|---|
| npkill 1.0.0 `--json` | 106 s |
| purgeon, first run | 40 s |
| purgeon, next runs (size cache) | **5.7 s** |

The cached sizes match a fresh `--no-cache` measurement exactly (0 differences across 805 folders).

Synthetic fixture (`bench/bench.sh large`: 120 node_modules, 188k files, 1.7 GB, best of 3):

| | search + sizes | delete everything |
|---|---|---|
| npkill 1.0.0 | 1.31 s | 7.10 s |
| purgeon | **0.50 s** | **6.08 s** |
| `rm -rf` (no search) | – | 12.87 s |

Deletion is limited by the file system (APFS unlink). purgeon beats npkill by ~15 % here, and plain `rm -rf` by 2x.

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
cargo test --test cli          # 33 tests of our own (~0.5 s)
cargo test --test parity       # 9 parity tests against npkill 1.0 as the oracle (needs npkill)
bench/bench.sh small|large     # search + deletion: purgeon vs npkill vs rm -rf
```

- **Every test builds its own fixture trees** in `$TMPDIR/purgeon-tests`. `HOME` and `XDG_CACHE_HOME` point inside the fixture, so no test ever reads your real files or cache. The benchmark only works in a fresh `mktemp` directory that has a sentinel file.
- **The parity tests** come from `analysis/npkill/RULES.md`: 48 rules extracted from npkill's source, each with the status `=`/`≈`/`Δ`. Each test runs npkill and purgeon on the same fixture and compares: the folders found, the sensitivity flags, sizes (npkill's formula is checked separately), the JSON schema, and the remaining tree after `delete-all`.
- **Safety tests:**
  - deletion never follows symlinks (content behind a symlink survives);
  - hardlinks survive;
  - deletion refuses non-targets, symlinks, files, sensitive paths and folders without their marker file;
  - dry-run changes nothing.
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

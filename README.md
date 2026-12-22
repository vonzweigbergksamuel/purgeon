# purgeon

A very fast alternative to npkill, written in Rust with no dependencies. It finds `node_modules` folders and other build and cache folders, shows how big they are, and deletes the ones you choose. You can use the TUI yourself, or an agent can drive it through JSON.

Runs on macOS and Linux (arm64 and x64). With Node.js:

```bash
npx purgeon                          # run it without installing
npm install --global purgeon         # or install it
```

Or download a program from [Releases](https://github.com/vonzweigbergksamuel/purgeon/releases), or build it with `cargo build --release` (→ `target/release/purgeon`).

```bash
purgeon                              # TUI: Enter, Enter, Enter, y for the safe default
purgeon --demo                       # try the TUI on made-up folders, nothing is deleted
purgeon -t node_modules              # only node_modules
purgeon -t .turbo,.next              # only those folders
purgeon -p python,rust               # profiles; `purgeon -p` lists them
purgeon ~/code --select-all          # start with everything selected
purgeon scan ~/code --json           # for scripts/agents
purgeon delete <path>... --json      # agent-safe delete
```

## The TUI

```
 purgeon  ~/code                                          ✓ scanned in 3.1 s
 ● Types ── ○ How much ── ○ Delete

 What do you want to clean up?

▸ ▼ ● Default              13.6 GB  82 folders
    ├─ ● node_modules      12.4 GB  75 folders    ████████████████
    ├─ ● .next            801.0 MB  3 folders     █
    └─ ● .turbo           437.0 MB  2 folders     ▋
    ○ Worktrees             5.4 GB  4 folders     ███████
  ▼ ○ Other languages       4.8 GB  5 folders
    ├─ ○ target             3.1 GB  2 folders     ████▏
    └─ ○ .venv              1.2 GB  1 folder      █▌
```

1. **Types.** *Default* (the types of the `node` profile) is chosen from the start. *Worktrees* deletes whole git worktrees. `-p` and `-t` replace the types; `-t` skips this step.
2. **How much.**
   - *Safe* keeps projects changed in the last 7 days, and worktrees with unsaved work. A project counts as changed when any file in it was (outside the build folders, and outside folders a scan skips), or when something was committed, staged or checked out in its git repository.
   - *Unsafe* takes everything of the chosen types.
   - *Manual* is one list of every folder, like npkill.
3. **Delete.**
   - Safe and Unsafe open a checklist with everything chosen. Space unchooses and chooses, Enter asks and then deletes.
   - In Manual, space deletes the folder right away. `t` selects several, and those are asked about first.
   - `/` filters, `s` sorts, `?` shows all keys.

`--min-size` and `--older-than` also hold in the TUI. `--limit` does not, and is refused there.

`purgeon --demo` shows all of this with made-up folders. It does not look at, or delete, any file on your disk.

## How it is fast

- **Deleting moves first, then frees.** `delete`, `delete-all` and the TUI first move each folder into a trash folder on the same disk (`~/.cache/purgeon/.purgeon-trash`, or a `.purgeon-trash` next to the folder on other disks). That is one `rename(2)`, all or nothing, so a project does not end up with half a folder (except when no trash folder can be used, see Safety). Then purgeon frees the space in parallel, big files first, and shows how much is really freed. It is done when the space is free.
- **All running deletes on one disk share one thread limit** (4 on macOS, 16 on Linux, or `-j`). Pressing space on one folder after the other in the TUI (Manual) no longer gets slower with every folder. Each disk has its own limit, so a slow disk does not hold up the others. A background process has its own limit too, with the same `-j`.
- **You can leave early.** `--background`, Ctrl-C, or `q` in the TUI (or closing the terminal) hands the rest to a detached `purgeon __reap` process. The output then says how much is still being freed.
- **Rescans read the change journal (macOS).** After a scan, purgeon keeps an index of what it found. The next scan of the same folder with the same options asks FSEvents what changed since then, and only measures or walks that. It walks the whole tree again when the journal lost events, the last full walk was more than 3 days ago, a disk was mounted or unmounted below the folder, or you pass `--no-index`, `--no-cache` or `--no-size`. Other disks mounted below the folder are always walked. JSON output says which happened: `"index": "incremental" | "full" | "off"`.
- **Sizes of unchanged folders are cached**, also on Linux, and `delete` uses them instead of measuring again.
- Parallel walk, and on macOS `getattrlistbulk(2)` (names, types and sizes of a whole directory per syscall).

## Benchmarks

Each metric is reported on its own. Some are limited by the file system, and those are not 100x faster and never will be.

### Synthetic fixture, Linux (cloud VM, x86_64)

`bench/bench.sh large 3`: 120 node_modules, 188k files, 1.9 GB, best of 3. "Cold" means no purgeon cache, but the OS page cache is warm (the tree was just copied).

| metric | npkill 1.0.0 | purgeon | `rm -rf` | speedup |
|---|---|---|---|---|
| cold scan (search + sizes) | 1.41 s | **0.21 s** | – | 7x |
| warm rescan (after one scan; size cache, no journal on Linux) | 1.45 s | **0.022 s** | – | 66x |
| `delete-all`: until the disk space is free | 6.8 s | 6.4 s | 16.5 s | about 1x (file system bound) |
| the same, after a scan | 6.8 s | 5.2 s | – | 1.3x |
| `delete-all --background`: folders gone, space **not** free yet | 6.8 s | **0.22 s** | – | 31x |
| the same, after a scan | 6.8 s | **0.024 s** | – | 283x |

Delete times depend heavily on the disk: on a slower day the same VM type took 28 s for npkill and 27.5 s for purgeon. Compare within a table, not between tables.

### Synthetic fixture, macOS (GitHub runner, arm64)

`bench/bench.sh large 1`: the same tree, **one run** on a shared runner with a slow and noisy disk. Measured with an earlier version of this change: deletes ran in the background by default, with 6 threads and without the big-files-first pass.

| metric | npkill 1.0.0 | purgeon | `rm -rf` | speedup |
|---|---|---|---|---|
| cold scan | 10.1 s | **6.2 s** | – | 1.6x |
| warm rescan, change journal | 16.6 s | **0.096 s** | – | 173x |
| warm rescan, `--no-index` (size cache only) | 16.6 s | **0.053 s** | – | 314x |
| `delete-all --background`: folders gone, space not free yet | 11.7 s | **3.2 s** | 15.3 s | 3.7x |
| the same, after a scan | 11.7 s | **0.12 s** | – | 95x |
| `delete-all`: until the disk space is free | **17.0 s** | 18.6 s | 23.5 s | 0.9x |

The journal has a fixed cost (~0.1 s here), so on a small tree like this one the plain walk is faster. The journal is meant for big trees such as a home folder, where the walk itself takes seconds.

### How soon the space comes back, real packages, Linux

In a real install (Next, MUI, TypeScript, webpack, Prisma, …: 55k files, 1.09 GB) half of the bytes sit in 0.3 % of the files. purgeon unlinks files of 256 KB and up first. `bench/space_curve.py`, medians of 3-4 runs:

| | npkill 1.0.0 | purgeon | `rm -rf` | speedup |
|---|---|---|---|---|
| half of the space is free | 6.6 s | **0.15 s** | 5.9 s | 43x |

Freeing the rest is bound by the file system, and too noisy on this disk to claim a difference.

### Folders deleted one by one in the TUI, macOS (M4 Pro, internal SSD)

`bench/tui_deletes.py`: 24 synthetic node_modules of 1500 small files (36k files), until all the space is free. In v0.1.0 every keypress started its own 16 threads.

| | v0.1.0 (1 run) | now (best of 3) | speedup |
|---|---|---|---|
| one by one in the TUI | 49.9 s | **1.6 s** | 31x |
| one batch (`delete-all`) | 2.7 s | **0.94 s** | 2.9x |

The 1.6 s is almost only the benchmark pressing keys (0.06 s per folder): everything is gone 0.03 s after the last key. In v0.1.0 that took 46 s.

The same script on the same files in one batch, best of 3: `rm -rf` 2.3 s, npkill 1.0.0 1.5 s (its first run took 6.6 s).

How much is won depends on the tree: on APFS clones of the same files, one by one took 16.8 s before and 1.7 s after (10x, best of 3, measured with 6 threads).

More threads made it slower: macOS serializes much of unlink(2), so hundreds of threads mostly fight over kernel locks (on the clones: 71 s of CPU time before, 4.7 s with one limit of 6). 4 threads are the fastest here: 6 take about 25 % longer. On disk images with APFS and HFS+, 8 and 16 threads gave no clear gain over 4 either. Network disks were not measured. No single unlink got cheaper. Linux was not measured; there only the common limit is new, not the number of threads.

### Home folder (MacBook, ~/, 805 node_modules, 171 GB), before this change

| | time |
|---|---|
| npkill 1.0.0 `--json` | 106 s |
| purgeon, first run | 40 s |
| purgeon, next runs (size cache) | 5.7 s |

The cached sizes match a fresh `--no-cache` measurement exactly (0 differences across 805 folders). Rescans through the journal have not been timed on this home folder yet. Run `purgeon scan ~ --json` twice; the second run says `"index":"incremental"` and reports its `elapsed_ms`.

### What is and is not 100x

- **A finished delete, with all the space free: no.** Every file has to be unlinked, whichever tool does it. This is the default, and what the progress shows.
- **Folders gone from your projects: yes, after a scan** (see the `--background` rows). That is useful when you want to carry on working, but the space is not free yet at that point.
- **Half of the disk space back: 43x** with real packages. Trees without big files gain nothing here.
- **Cold first scan: no.** Every directory has to be read.
- **Warm rescans: 66x on Linux, 173x on the macOS runner.**

## Safety

- **Symlinks are never followed.** "Is this a real folder?" and opening it are one system call (`O_NOFOLLOW`), on macOS and Linux. Everything in a trash folder is deleted relative to that folder, held open and checked once, so swapping its path for a symlink redirects nothing.
- **Every folder is checked again right before it is deleted.**
- **An interrupted delete is finished by the next purgeon command**, also on other disks: trash folders outside the cache folder are remembered in `~/.cache/purgeon/trashes`. If no trash folder can be used, the folder is deleted in place instead; interrupting that can leave half a folder, which is reported as failed.
- **Space that cannot be freed is reported**, with exit code 1. When that happens in the background, the next purgeon command says so and tries again.
- **A git worktree can hold work that is nowhere else**, so other rules apply to it:
  - It is recognised by git's own link in both directions, never by name. The main checkout and locked worktrees are never offered, nor is a worktree with a locked one inside.
  - *Unsaved work* means files that are not committed, commits on no branch or tag, a merge or rebase in progress, another repository or worktree inside (also in ignored and hidden folders, but not in build folders), or anything git cannot check. Files that git ignores (such as `.env`) do **not** count, as with `git worktree remove`.
  - Safe never picks unsaved work. Unsafe and Manual ask first, and say so. Everything is checked again right before the delete, and a worktree is kept if it would lose anything the question did not mention.
  - Looking runs no command from the repository. When its own configuration defines filters, git is not asked, and the worktree counts as unsaved.
  - Branches stay in the repository.
- **A git checkout is never a build folder**, whatever its name is: a worktree in `build`, or a repository in `vendor`, is not found by a scan, and `delete` refuses it without `--force`. (npkill would list it.)
- Only folders named `.purgeon-trash` that hold a real marker file are ever emptied.
- **There is no undo.** The trash is emptied right away.
- Sizes count hard links like npkill does. Files that are also linked from a pnpm store count as freed, but take up space until the store is pruned.

## Parity with npkill 1.0

| npkill | purgeon |
|---|---|
| profiles `-p`, `-t` targets | ✓ (+ marker files: `target` only next to Cargo.toml/pom.xml) |
| `-d`, `-f/--full`, `-E`, `--exclude-hidden-directories` | ✓ |
| `-s size/path/age`, `--older-than` | ✓ (age = project lockfiles/package.json, not the newest file in the whole project; the TUI also notices files changed in the last 7 days, or in the `--older-than` period) |
| `--include-sensitive`, `--no-ignore-default` | ✓ |
| `--delete-all -y`, `--dry-run` | ✓ (`delete-all` subcommand) |
| `--json`, `--json-stream` | ✓ (`--json`, `--ndjson`) |
| `--no-size/--no-stats` | ✓ |
| TUI (list in step 3): space/del, multi-select `t`, `/` search, `o` open, PgUp/PgDn | ✓ + `a` select all, `--select-all` |
| right-hand info panel (←/→), `e` error log, `--size-unit`, `.npkillrc` | – |
| | `delete PATH…` with safety checks, `--min-size`, `--limit`, size cache |

Agent skill: `skills/purgeon/SKILL.md` (copy it to `~/.claude/skills/purgeon/`).

## Tests and CI

```bash
./ci.sh                        # exactly what CI runs: deps gate, fmt, clippy -D warnings, all tests
cargo test --test cli          # 65 tests of our own (~10 s)
cargo test --bin purgeon       # 57 unit tests (the incremental planner, the TUI and safety, on every OS)
cargo test --test incremental  # 18 macOS tests against the real FSEvents journal
cargo test --test parity       # 9 parity tests against npkill 1.0 as the oracle (needs npkill)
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

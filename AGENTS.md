# purgeon

A zero-dependency Rust rewrite of npkill: it finds build folders (`node_modules`, `target`, `.venv`, …), measures them, and deletes them. Usage lives in `purgeon --help` and `README.md`.

## Safety guardrail

purgeon deletes data, so every test, benchmark, and manual try runs against synthetic fixture trees the run creates itself:

- Tests use `Fx` in `tests/common/mod.rs`. It creates the tree under `$TMPDIR/purgeon-tests` and points `HOME` and `XDG_CACHE_HOME` inside the fixture.
- Benchmarks live in `bench/` (`bench.sh`, `tui_deletes.py`, `space_curve.py`). Each works in a fresh `mktemp` folder; new ones also put a sentinel file in it, as `bench.sh` does.
- Point `delete`, `delete-all` and the TUI only at those folders.
- Scanning a real directory is read-only and is fine for timing.

The deletion rules are the product's core promise. Keep them intact:

- Symlinks are never followed.
- `delete` refuses anything that is not a real target folder, and refuses risky paths unless `--force` is given.
- The reaper only empties folders named `.purgeon-trash` that contain the marker file.

## Conventions

- **Zero crate dependencies.** OS APIs are declared by hand with `extern "C"`: `getattrlistbulk`, `openat` and `unlinkat`, and FSEvents. `ci.sh` and CI fail on any dependency.
- **One module per job.** `src/main.rs` only picks the mode. Each file says at its top what it is for; keep new code in the module whose job it is, and import by name (no `use super::*`).
  - `options`, `targets`: the command line, and what counts as a build folder.
  - `walk`, `lister`, `scan`, `index`, `cache`: search and measure; `index` holds the change journal.
  - `delete` (`trash`, `turns`, `unlink`), `dirfd`: everything that removes files goes through these. The deletion rules above live here.
  - `batch`, `tui`, `term`, `demo`: the command line output and the interactive mode.
  - `worktree`, `project`, `risk`: git worktrees, project age, folders that apps need.
  - `src/tests/` and `src/tui/tests.rs`: the unit tests.
- **npkill parity.** npkill 1.0.0 is the oracle. `tests/parity.rs` runs the real npkill (`npm i -g --ignore-scripts npkill@1.0.0`) against the same fixtures.
- **Honest benchmarks.** Report each metric on its own: cold scan, warm rescan, command time, and time until disk space is actually freed. Some of these are filesystem-bound; say so instead of folding them into one speedup number.

## Done means

`./ci.sh` is green. It runs the dependency gate, `cargo fmt --check`, clippy with `-D warnings`, and `cargo test --locked` with parity required. A behaviour change comes with a test in `tests/cli.rs`, or in `tests/parity.rs` when npkill has the same behaviour. macOS-only code paths need tests gated with `#[cfg(target_os = "macos")]`; GitHub CI runs them on macOS and Linux.

## Agent skills

### Issue tracker

Issues live in GitHub Issues for `vonzweigbergksamuel/purgeon`, managed with `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

The default five: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout: `GLOSSARY.md` plus `docs/adr/` at the repo root. See `docs/agents/domain.md`.

### Wiki

`docs/wiki/` is a local, untracked wiki of dated decisions and lessons, kept by the chief-of-staff skill. When it exists, read `docs/wiki/index.md` before a decision.

# vampkill

The rewrite in Blood of purgeon, a tool that finds build folders (`node_modules`, `target`, `.venv`, …), measures them, and deletes them. Usage lives in `vampkill --help` and `README.md`.

purgeon 0.1.1 is the bar. The rewrite replaces the Rust code and nothing else: npm packages, releases, CI, benchmarks, npkill parity, the safety rules and the documentation stay, and have to work with vampkill. Read the Rust version with `git show v0.1.1:src/walk.rs`.

## Safety guardrail

vampkill deletes data, so every test, benchmark and manual try runs against made-up trees in a fresh temporary folder that the run creates itself:

- Unit tests use `std.test.TempDir`. `tests/*.py` use `Case` in `tests/harness.py`, which makes its own folder with a marker file, and points `HOME` and `XDG_CACHE_HOME` into it. `bench/gen_fixture.py` refuses a folder without a `.vampkill-bench` file.
- Point `delete`, `delete-all` and the TUI only at those folders. `vampkill --demo` touches no file at all.
- Scanning a real directory is read-only and is fine for timing.

The deletion rules are the product's core promise. Keep them intact:

- Symlinks are never followed.
- `delete` refuses anything that is not a real target folder, and refuses risky paths unless `--force` is given.
- Only folders named `.vampkill-trash` that contain the marker file are emptied.

## Conventions

- **Blood 0.0.23, exactly.** The version is pinned in `ci.sh` and, with its checksums, in `.github/install-blood.sh`. Change both together. `blood guide` has the language and the standard library.
- **Zero dependencies.** `package.blood` lists none. OS APIs that `std` lacks are declared as an `extern service`, and their symbols are listed under `ffi` in `package.blood`.
- **One module per job.** `src/main.blood` only picks the mode. Each file says at its top what it is for; keep new code in the module whose job it is.
  - `options`, `targets`: the command line, and what counts as a build folder.
  - `walk`, `lister`, `scan`, `cache`: search and measure. `fsevents`, `planner`, `index`: rescans from the change journal.
  - `delete`, `cleared`, `trash`, `turns`, `remove`, `leave`: everything that removes files goes through these. The deletion rules above live here.
  - `batch`, `report`: the command line output. `tui/`, `term`, `demo`: the interactive mode.
  - `worktree`, `loss`, `project`, `risk`: git worktrees, what deleting one would lose, project age, folders that apps need.
  - `src/tests/`: the unit tests.
- **Names are shared by the whole package.** All files are in the namespace `vampkill`, so a type or function name can only be used once. The exception is `vampkill.cleared`: `priv` fields can be set by a whole namespace, and only the check there may make a `Cleared`, which a delete requires.
- **npkill parity.** npkill 1.0.0 is the oracle. `tests/parity.py` runs the real npkill (`npm i -g --ignore-scripts npkill@1.0.0`) against the same fixtures.
- **purgeon parity.** The options, the JSON and the exit codes start from purgeon 0.1.1. vampkill adds `-p worktrees` (with `branch` and `unsaved` in the JSON) and more profiles. It differs where purgeon was wrong: ages count every changed file, so `--ndjson` prints at the end and `delete` gives no age, and a refusal shows in `--npkill-format` and its exit code. The cache and trash folders are its own (`~/.cache/vampkill`, `.vampkill-trash`). Those of purgeon are never read, searched or emptied. A new meaning of a file in the cache needs a new name or version.
- **Honest benchmarks.** Report each metric on its own: cold scan, warm rescan, command time, and time until disk space is actually freed. Say when one is bound by the file system.

## Done means

`./ci.sh` is green. It runs `blood check`, `blood lint`, `blood test`, the types of the npm scripts, and the suites in `tests/`. A behaviour change comes with a test in `tests/cli.py`, in `tests/parity.py` when npkill has the same behaviour, or in `src/tests/`. GitHub CI runs it on macOS and Linux.

## Agent skills

### Issue tracker

Issues live in GitHub Issues for `vonzweigbergksamuel/vampkill`, managed with `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

The default five: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout: `GLOSSARY.md` plus `docs/adr/` at the repo root. See `docs/agents/domain.md`.

### Wiki

`docs/wiki/` is a local, untracked wiki of dated decisions and lessons, kept by the chief-of-staff skill. When it exists, read `docs/wiki/index.md` before a decision.

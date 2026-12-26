# varney

The rewrite in Blood of purgeon, a tool that finds build folders (`node_modules`, `target`, `.venv`, …), measures them, and deletes them. What is ported is listed in `README.md`.

purgeon 0.1.1 is the bar. The rewrite replaces the Rust code and nothing else: npm packages, releases, CI, benchmarks, npkill parity, the safety rules and the documentation stay, and have to work with varney. Read the Rust version with `git show v0.1.1:src/walk.rs`.

## Safety guardrail

- There is no code here that deletes yet.
- Tests, benchmarks and manual tries that write or remove files work only in a fresh temporary folder that the run creates itself. Unit tests use `std.test.TempDir`, `tests/parity.py` makes its own folder with a marker file, and `bench/gen_fixture.py` refuses a folder without a `.purgeon-bench` file.
- Scanning a real directory is read-only and is fine for timing.

These rules come from purgeon and stay when the rest is ported:

- Symlinks are never followed.
- Only a real target folder may be deleted, and risky paths only with `--force`.
- Only folders named `.purgeon-trash` that contain the marker file are emptied.

## Conventions

- **Blood 0.0.23, exactly.** The version is pinned in `ci.sh` and, with its checksums, in `.github/install-blood.sh`. Change both together. `blood guide` has the language and the standard library.
- **Zero dependencies.** `package.blood` lists none. OS APIs that `std` lacks are declared as an `extern service`, and their symbols are listed under `ffi` in `package.blood`.
- **One module per job.** Each file says at its top what it is for: `options` and `targets` are the command line and what counts as a build folder, `lister` and `walk` search and measure, `risk` and `project` judge a folder, `report` filters and prints, `main` runs it.
- **npkill parity.** npkill 1.0.0 is the oracle. `tests/parity.py` runs the real npkill (`npm i -g --ignore-scripts npkill@1.0.0`) against the same fixtures.
- **purgeon parity.** The options, the JSON and the exit codes are those of purgeon 0.1.1.
- **Honest benchmarks.** Report each metric on its own, and say when one is bound by the filesystem.

## Done means

`./ci.sh` is green. It runs `blood check`, `blood lint` (two known advisories in `src/walk.blood`), `blood test`, the types of the npm scripts, and parity with npkill. A behaviour change comes with a test in `src/tests.blood`, or in `tests/parity.py` when npkill has the same behaviour. GitHub CI runs it on macOS and Linux.

## Agent skills

### Issue tracker

Issues live in GitHub Issues for `vonzweigbergksamuel/purgeon`, managed with `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

The default five: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout: `GLOSSARY.md` plus `docs/adr/` at the repo root. See `docs/agents/domain.md`.

### Wiki

`docs/wiki/` is a local, untracked wiki of dated decisions and lessons, kept by the chief-of-staff skill. When it exists, read `docs/wiki/index.md` before a decision.

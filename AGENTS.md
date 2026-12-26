# varney

A rewrite in Blood of purgeon, a tool that finds build folders (`node_modules`, `target`, `.venv`, …), measures them, and deletes them. So far varney only searches and measures. What is missing is listed in `README.md`.

The Rust version is the reference: `git show v0.1.1:src/walk.rs`, and the same for its other files.

## Safety guardrail

- There is no code here that deletes. Adding it is a decision for the user, not a step on the way: Blood's ownership checker still has known gaps.
- Tests, benchmarks and manual tries that write or remove files work only in a fresh temporary folder that the run creates itself. Tests use `std.test.TempDir`; `bench/gen_fixture.py` refuses a folder without a `.purgeon-bench` file.
- Scanning a real directory is read-only and is fine for timing.

These rules come from purgeon and stay when the rest is ported:

- Symlinks are never followed.
- Only a real target folder may be deleted, and risky paths only with `--force`.
- Only folders named `.purgeon-trash` that contain the marker file are emptied.

## Conventions

- **Blood 0.0.23, exactly.** The version is pinned in `ci.sh` and, with its checksum, in `.github/workflows/ci.yml`. Change both together. `blood guide` has the language and the standard library.
- **Zero dependencies.** `package.blood` lists none. OS APIs that `std` lacks are declared as an `extern service`, and their symbols are listed under `ffi` in `package.blood`.
- **One module per job.** Each file says at its top what it is for: `lister` reads one folder, `walk` searches and measures, `main` is the command line and the JSON.
- **purgeon parity.** purgeon 0.1.1 is the oracle. Compare paths and sizes with `npx purgeon@0.1.1 scan DIR -t node_modules --no-cache --no-index --include-sensitive --json` on the same fixture.
- **Honest benchmarks.** Report each metric on its own, and say when one is bound by the filesystem.

## Done means

`./ci.sh` is green. It runs `blood check`, `blood lint` (two known advisories in `src/walk.blood`), `blood test`, and the built program on a fixture. A behaviour change comes with a test in `src/walk_tests.blood`.

## Agent skills

### Issue tracker

Issues live in GitHub Issues for `vonzweigbergksamuel/purgeon`, managed with `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

The default five: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout: `GLOSSARY.md` plus `docs/adr/` at the repo root. See `docs/agents/domain.md`.

### Wiki

`docs/wiki/` is a local, untracked wiki of dated decisions and lessons, kept by the chief-of-staff skill. When it exists, read `docs/wiki/index.md` before a decision.

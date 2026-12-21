# purgeon

A zero-dependency Rust rewrite of npkill: it finds build folders (`node_modules`, `target`, `.venv`, …), measures them, and deletes them. Usage lives in `purgeon --help` and `README.md`.

## Safety guardrail

purgeon deletes data, so every test, benchmark, and manual try runs against synthetic fixture trees the run creates itself:

- Tests use `Fx` in `tests/common/mod.rs`. It creates the tree under `$TMPDIR/purgeon-tests` and points `HOME` and `XDG_CACHE_HOME` inside the fixture.
- Benchmarks use `bench/bench.sh`. It works in a `mktemp -d` folder that carries a sentinel file.
- Point `delete`, `delete-all` and the TUI only at those folders.
- Scanning a real directory is read-only and is fine for timing.

The deletion rules are the product's core promise. Keep them intact:

- Symlinks are never followed.
- `delete` refuses anything that is not a real target folder, and refuses risky paths unless `--force` is given.
- The reaper only empties folders named `.purgeon-trash` that contain the marker file.

## Conventions

- **Zero crate dependencies.** OS APIs are declared by hand with `extern "C"`: `getattrlistbulk`, `openat` and `unlinkat`, and FSEvents. `ci.sh` and CI fail on any dependency.
- **One file.** `src/main.rs` holds everything, in sections marked by `// ─── name ───` banners.
- **npkill parity.** npkill 1.0.0 is the oracle. `tests/parity.rs` runs the real npkill (`npm i -g --ignore-scripts npkill@1.0.0`) against the same fixtures. `analysis/npkill/RULES.md` lists every npkill rule and purgeon's status for it. Update that file when behaviour changes on purpose.
- **Honest benchmarks.** Report each metric on its own: cold scan, warm rescan, command time, and time until disk space is actually freed. Some of these are filesystem-bound; say so instead of folding them into one speedup number.

## Done means

`./ci.sh` is green. It runs the dependency gate, `cargo fmt --check`, clippy with `-D warnings`, and `cargo test --locked` with parity required. A behaviour change comes with a test in `tests/cli.rs`, or in `tests/parity.rs` when npkill has the same behaviour. macOS-only code paths need tests gated with `#[cfg(target_os = "macos")]`; GitHub CI runs them on macOS and Linux.

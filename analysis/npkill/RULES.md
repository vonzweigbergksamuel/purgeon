# npkill 1.0.0: rules a CLI test can observe

Extracted from `legacy/npkill/lib` (compiled JS) by the code-modernization business-rules-extractor on 2026-12-21. Each citation is `file:line` relative to `lib/`.

Tags:
- [cli] = black-box testable through `--json` / `--json-stream` / exit codes.
- [tui] = visible only in the interactive UI.

The **purgeon** column says how purgeon relates to the rule: `=` same, `≈` same intent with a different surface, `Δ` deliberate difference (the reason is given), `P` parity test in `tests/parity.rs`, `T` own test in `tests/cli.rs`.

| ID | Rule (npkill) | purgeon |
|---|---|---|
| R0a | `.npkillrc` is loaded from the cwd or `$HOME` (core/services/config.service.js:60-72). Tests must isolate both. | Δ purgeon has no config file. Parity tests run with an empty HOME and cwd. |
| R0b | Every exit writes `$TMPDIR/npkill-latest.log` (logger.service.js:55-82). | Δ purgeon writes no log. Parity tests sandbox TMPDIR. |
| R1 | Option syntax. `--x=v` works. The next argv is taken as the value unless it starts with `-`. Positional words are ignored. The string "false" counts as off (console.service.js:25-87). | Δ purgeon takes the directory as a positional argument (`purgeon DIR`) and also accepts `-d`. |
| R2 | An unknown option prints a message to **stdout**, exit 1 (cli.controller.js:273-276). | Δ purgeon prints to stderr, exit 2 (usage-error convention). T |
| R3 | `-v` prints `v1.0.0` and `-h` prints help, both exit 0. | = (`-V`/`--version`, `-h`). T |
| R4 | `-p` together with `-t` gives exit 0 and a message. | Δ purgeon: the last one given wins. |
| R5 | A bare `-p` lists the profiles, exit 0. | = T |
| R6 | An unknown profile gives exit 1. | ≈ purgeon exits 2. T |
| R7 | `--sort` must be path, size or age (cli.controller.js:325-330). | = (+ `none`). T |
| R8 | `--size-unit` must be auto, mb or gb. | Δ not implemented (JSON is always bytes). |
| R9 | `--older-than N` requires N to be a positive integer. | ≈ T |
| R10 | `--json` together with `--json-stream` gives exit 1. | Δ purgeon: the last one given wins. |
| R11 | `--delete-all` requires `-t` (cli.controller.js:316-324). | Δ purgeon `delete-all` works with profiles too, and skips sensitive paths unless `--force`. |
| R12 | `--delete-all` in JSON mode requires `-y`. | = `delete-all` requires `-y` or `--dry-run`. T |
| R14 | Root: `-d` › config › cwd. `-f` means HOME. One trailing `/` is stripped. | = (positional or `-d`, `-f`). P |
| R15 | `-t a,b`: exact, case-sensitive basenames, not trimmed. Empty names or glob characters → error. | ≈ purgeon trims the names. P T |
| R16 | Default targets come from the `node` profile. Profiles are unioned. | = P |
| R17 | Rule targets `{target, nextTo[], contains[]}`. A candidate matches if **any** rule matches. A rule matches when **all** its nextTo names exist as siblings and **all** its contains names exist as children (target-matcher.js:28-54). | = P T |
| R18 | The `node` profile: node_modules; .angular; .nx next to nx.json; .next, .nuxt, .svelte-kit, .parcel-cache next to package.json; .output containing nitro.json; .vite containing deps; .turbo next to turbo.json or turbo.jsonc; storybook-static next to package.json and .storybook, containing index.html and iframe.html; .docusaurus containing DONT-EDIT-THIS-FOLDER; coverage containing coverage-final.json, lcov.info or clover.xml (profiles.constants.js:7-31). | = P |
| R19 | The other profiles: python, java, android, dotnet, rust, elixir, haskell, scala, cpp, unity, unreal, godot, clojure, elm, php, dart, swift, zig, terraform, all (profiles.constants.js:32-175). | = P |
| R20 | npkill never descends into a found target. | = P T |
| R21 | A candidate whose rules do not match is scanned like a normal folder, unless its name is in the ignore list. | = P |
| R22 | The root itself is never reported. | = P |
| R23 | Result paths are absolute. | = P |
| R24 | Default ignored folders: .git .svn .hg .fossil .Trash .Trashes $RECYCLE.BIN "System Volume Information" .Spotlight-V100 .fseventsd .nvm .rvm .rustup .pyenv .rbenv .asdf .deno .volta .bun .vscode .vscode-server .idea .vs .settings node_modules `__pycache__` .cache .venv venv (global-ignored.constants.js:6-41). `--no-ignore-default` turns the list off. | = P T |
| R25-28 | `-E`: plain names; paths relative to the root (`./a/b`, `a/b`); `**/a/b`; absolute paths. Unescaped `*` or `?` → error. Exclusion also applies to targets. | ≈ purgeon supports plain names (the common case). Δ path patterns are not implemented. P (names only) |
| R29 | Symlinks are never followed or reported. | = P T |
| R30 | Unreadable directories are skipped silently, exit 0. | = P T |
| R31 | An invalid root gives a JSON error on stderr, exit 1. | ≈ purgeon: message on stderr, exit 2. T |
| R32 | Size = st_blocks×512 per file **+ 4096 per subdirectory**. Symlinks count 0. Hardlinks are not deduplicated. | Δ purgeon counts the way `du` does: no fixed 4096 per directory. On APFS, directories take no blocks, so npkill overcounts (about 1 % in the home-directory scan). Parity compares within that tolerance. P |
| R33 | `--no-size` gives size null. | ≈ purgeon gives `bytes: 0`. |
| R34-36 | Age = newest file mtime anywhere in the project folder (skipping node_modules, .git, coverage, dist). `--older-than` is strictly greater. | Δ purgeon uses the newest mtime of the project folder, package.json and the lockfiles. That costs a few stats per project instead of a full walk. `--older-than` uses ≥. |
| R37 | Sensitive: inside HOME, `.config`, `.local/share`, `Library`, `.cache` and any top-level hidden folder are sensitive, except `.npm` and `.pnpm`. Anywhere: `/applications/*.app/`, AppData, Program Files. Comparison is case-insensitive (files.service.js:75-178). | = plus Δ extra: `.app/` bundles anywhere and editor `extensions/` folders. P T |
| R38 | Sensitive results are hidden unless `--include-sensitive`. | = P T |
| R39 | `--json` schema: `{"version":1,"results":[{path,size,projectModificationTime,riskAnalysis}],"meta":{resultsCount,runDuration}}`. | Δ purgeon has its own schema (agent-oriented). `--json --npkill-format` gives the npkill schema. P |
| R40 | `--json-stream`: one `{"version":1,"result":{…}}` per line. | ≈ `--ndjson` / `--json-stream`. |
| R41 | JSON output order is not deterministic, and `--sort` is ignored in JSON mode. | Δ purgeon sorts the JSON output. Parity compares sets. |
| R42 | `--delete-all -y` deletes with `rm -rf` after checking that the basename is a target. Exit 1 if any deletion fails. `--dry-run` deletes nothing. | = semantics, Δ faster parallel unlinkat with O_NOFOLLOW. P T |
| R44 | SIGINT in JSON mode writes partial results. | Δ not implemented. |
| R45 | TUI sort orders. Default is arrival order. | Δ default sort is size. |
| R46 | TUI shows sizes in MB/GB. | ≈ |
| R47 | TUI `-D` warns, then deletes everything. | ≈ `--select-all` + space + confirm. |
| R48 | A terminal ≤ 60 columns wide → exit 1. | Δ purgeon adapts to any width. |

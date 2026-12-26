# varney

**Find `node_modules` and other build folders, and see how big they are.** The rewrite of [purgeon](https://github.com/vonzweigbergksamuel/purgeon/tree/v0.1.1) in [Blood](https://blood-lang.org), with no dependencies. The bar is purgeon 0.1.1: the same npm packages, releases and safety rules, and parity with [npkill](https://github.com/voidcosmos/npkill).

> [!WARNING]
> The rewrite is not finished. It searches and measures, but it cannot delete yet, and it is not on npm. To clean up your disk, use purgeon: `npx purgeon`.

## Getting started

Build it with Blood 0.0.23, on macOS 15 (Apple silicon) or Linux. Blood is a young language that changes between versions, so use exactly that one.

```bash
blood build varney.main -o varney
./varney scan ~/code                        # JavaScript and TypeScript build folders
./varney scan ~/code -t node_modules        # only node_modules
./varney scan ~/code -p python,rust         # other languages; `-p` alone lists all profiles
./varney scan ~/code --older-than 90        # only projects untouched for 90 days or more
./varney scan ~/code --json --min-size 100MB
```

`varney --help` lists every option. The JSON is the same as purgeon's, and `--npkill-format` gives npkill's.

| Exit code | Meaning |
|---|---|
| `0` | everything went well |
| `1` | the folder could not be opened |
| `2` | wrong usage |

## What is ported

| | varney |
|---|---|
| Parallel search and measuring, on macOS and Linux | yes |
| Profiles and their rules, excludes, filters, sorting | yes |
| Folders that apps need are left out; a git checkout is never a build folder; symlinks are never followed | yes |
| JSON of purgeon and of npkill | yes. `--ndjson` prints when the search is done, not as folders are found |
| npm packages and releases | built and tested on every change to the code. Nothing can be released until `delete` works |
| `delete`, `delete-all`, `--background` | not yet |
| Size cache and change journal (fast rescans) | not yet |
| The TUI, git worktrees, `--demo` | not yet |

[How purgeon works](docs/how-it-works.md) has the rules for what is left. [Tests and CI](docs/testing.md) says how it is all checked.

# varney

**Find `node_modules` and other build folders, and see how big they are.** A rewrite of [purgeon](https://github.com/vonzweigbergksamuel/purgeon/tree/v0.1.1) in [Blood](https://blood-lang.org), with no dependencies.

> [!WARNING]
> This is an early rewrite. It only searches and measures: there is no code here that deletes. To clean up your disk, use purgeon: `npx purgeon`.

## Getting started

You need macOS 15 on Apple silicon and Blood 0.0.23. Blood is a young language that changes between versions, so use exactly that one.

```bash
blood build varney.main -o varney
./varney scan ~/code                        # node_modules
./varney scan ~/code -t target,.venv -j 4   # other names, on 4 threads
```

The answer is one JSON document, with the biggest folder first (`total_bytes` and `bytes` are the space used on disk):

```json
{
  "root": "/Users/me/code",
  "count": 1,
  "total_bytes": 3002368,
  "unreadable": 0,
  "elapsed_us": 1840,
  "results": [{ "path": "/Users/me/code/shop/node_modules", "bytes": 3002368 }]
}
```

| Exit code | Meaning |
|---|---|
| `0` | everything went well |
| `1` | the folder could not be opened |
| `2` | wrong usage |

## What works, compared with purgeon

| | purgeon 0.1.1 (Rust) | varney |
|---|---|---|
| Parallel search and measuring | yes | yes |
| Symlinks are never followed | yes | yes |
| A git checkout is never taken for a build folder | yes | yes |
| Profiles, and rules such as "`target` needs a `Cargo.toml`" | yes | no: every folder with the name counts |
| Warnings for folders that apps need, project ages, git worktrees | yes | no |
| Fast rescans (size cache, change journal) | yes | no |
| Deleting, the TUI | yes | no |
| Linux, Intel Macs, npm packages | yes | no |

## The code

- `src/lister.blood`: reads a whole folder per system call, with `getattrlistbulk(2)`.
- `src/walk.blood`: the parallel search.
- `src/main.blood`: the command line and the JSON.
- `src/walk_tests.blood`: the tests.

`./ci.sh` runs everything that CI runs.

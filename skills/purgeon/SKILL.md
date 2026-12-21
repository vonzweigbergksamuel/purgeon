---
name: purgeon
description: Find and delete node_modules (or other build/dependency) folders to free disk space, using the purgeon CLI. Use when the user asks what's taking disk space in their projects, wants to clean up node_modules, or free space from old JS projects.
---

# purgeon

`purgeon` finds every `node_modules` folder below a directory, measures them in parallel and deletes the ones chosen. Always use the non-interactive subcommands with `--json`; never start the TUI (plain `purgeon` in a terminal).

## Look before deleting

```bash
purgeon scan ~/code --json                          # everything, biggest first
purgeon scan ~/code --json --min-size 100MB --limit 20
purgeon scan ~/code --json --older-than 90          # projects untouched for 90+ days
purgeon scan ~ --json -x -E Library,.Trash          # whole home, skip hidden + named folders
```

Output: `{"root","count","total_bytes","total","elapsed_ms","results":[{"path","bytes","size","risky","project_mtime","age_days"}]}`.
`--ndjson` streams `{"event":"result",...}` per folder and ends with `{"event":"done",...}`.

## Delete

Show the user the list (paths + sizes + total) and get their yes before deleting. Then pass the exact paths from the scan:

```bash
purgeon delete /abs/path/a/node_modules /abs/path/b/node_modules --json
purgeon delete ... --dry-run --json                 # preview
```

Output: `{"dry_run","freed_bytes","freed","deleted":[...],"refused":[{"path","reason"}],"failed":[{"path","error"}]}`.

- `delete` refuses symlinks, non-directories, folders not named the target (`node_modules`), and `risky: true` paths (inside `~/Library`, `.app` bundles, global npm, editor extensions). Do not add `--force` unless the user explicitly asks to delete that specific path.
- `delete-all DIR -y` deletes everything a scan would list (filters apply, risky paths skipped). Prefer `scan` + `delete` with explicit paths.
- Exit codes: 0 ok, 1 something refused or failed (see JSON), 2 bad usage.
- What to look for: default is the `node` profile (node_modules, .next, .turbo, …). `-t node_modules` for only that, `-t .turbo,.next` for a list, `-p python,rust` for profiles (`purgeon -p` lists them). Pass the same `-t`/`-p` to `delete`.
- Sizes of unchanged folders come from a cache (~/.cache/purgeon); add `--no-cache` if the user needs freshly measured numbers.
- Deletion is permanent (no Trash). Reinstalling restores node_modules with `npm install` / `pnpm install`.

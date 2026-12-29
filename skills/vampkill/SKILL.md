---
name: vampkill
description: Find and delete node_modules (or other build/dependency) folders to free disk space, using the vampkill CLI. Use when the user asks what's taking disk space in their projects, wants to clean up node_modules, or free space from old JS projects.
---

# vampkill

`vampkill` finds every `node_modules` folder below a directory, measures them in parallel and deletes the ones chosen. Always use the non-interactive subcommands with `--json`; never start the TUI (plain `vampkill` in a terminal).

## Look before deleting

```bash
vampkill scan ~/code --json                          # everything, biggest first
vampkill scan ~/code --json --min-size 100MB --limit 20
vampkill scan ~/code --json --older-than 90          # projects untouched for 90+ days
vampkill scan ~ --json -x -E Library,.Trash          # whole home, skip hidden + named folders
```

Output: `{"root","count","total_bytes","total","elapsed_ms","index","results":[{"path","bytes","size","risky","project_mtime","age_days"}]}`.
`"index"` says how the scan was done: `"incremental"` (macOS: only what the file system's change journal reports as changed since the last scan of the same folder with the same options was looked at; usually well under a second), `"full"` (whole tree walked, index written for next time) or `"off"` (Linux, or `--no-index` / `--no-cache` / `--no-size`). Rescanning after a delete is cheap, so scan again rather than reasoning about what is left.
`age_days` counts any changed file outside the build folders, and activity in the git repository. It is `null` in the output of `delete`.
`--ndjson` prints `{"event":"result",...}` per folder when the scan is done, and ends with `{"event":"done",...}`.

## Git worktrees

```bash
vampkill scan ~/code --json -p worktrees             # only worktrees; -p node,worktrees for both
vampkill delete ~/code/a-fix -p worktrees --json
```

Each result has `"target":"worktree"`, `"branch"` and `"unsaved"`: what deleting it would lose, or `null`. `delete` refuses unsaved work, and `delete-all` never takes it. Do not add `--force` for a worktree unless the user has seen what is unsaved and wants to lose exactly that. Files git ignores (such as `.env`) do not count as unsaved: mention them. Branches are kept.

## Delete

Show the user the list (paths + sizes + total) and get their yes before deleting. Then pass the exact paths from the scan:

```bash
vampkill delete /abs/path/a/node_modules /abs/path/b/node_modules --json
vampkill delete ... --dry-run --json                 # preview
```

Output: `{"dry_run","background","freed_bytes","freed","pending_bytes","deleted":[...],"refused":[{"path","reason"}],"failed":[{"path","error"}]}`.

**The command returns when the disk space is free**, and `freed_bytes` is what was really deleted. A big delete can take minutes (every file has to be unlinked), so give the command a long timeout. If the user only wants the folders gone and does not want to wait, add `--background`: it returns once the folders are out of the projects, with `"background": true` and `pending_bytes` still being freed. Tell the user that this space is not free yet.

Each folder is first moved into a trash folder on the same disk (`~/.cache/vampkill/.vampkill-trash`, or a `.vampkill-trash` next to the folder on other disks). An interrupted delete is finished by the next vampkill command. Never delete or edit the `.vampkill-trash` folders yourself. An error that says "could not be freed" means that the folder is gone from the project but still takes up space.

- `delete` refuses symlinks, non-directories, folders not named the target (`node_modules`), git checkouts (a folder with its own `.git`, which may hold unsaved work), build folders that hold a git worktree with unsaved work, and `risky: true` paths (inside `~/Library`, `.app` bundles, global npm, editor extensions). Do not add `--force` unless the user explicitly asks to delete that specific path.
- `delete-all DIR -y` deletes everything a scan would list (filters apply, risky paths skipped). Prefer `scan` + `delete` with explicit paths.
- Exit codes: 0 ok, 1 something refused or failed (see JSON), 2 bad usage, 130 interrupted (what was already moved is freed in the background).
- What to look for: default is the `node` profile (node_modules, .next, .turbo, …). `-t node_modules` for only that, `-t .turbo,.next` for a list, `-p python,rust` for profiles (`vampkill -p` lists them; `-p pnpm` is the pnpm store). Pass the same `-t`/`-p` to `delete`.
- Sizes of unchanged `node_modules` come from a cache (~/.cache/vampkill); add `--no-cache` if the user needs freshly measured numbers (this also walks the whole tree instead of using the change journal).
- Deletion is permanent: `.vampkill-trash` is not a recycle bin, it is emptied right away. Reinstalling restores node_modules with `npm install` / `pnpm install`.
- `delete` and `delete-all` check each folder again right before deleting it; one that changed since the scan (gone, replaced by a symlink, no longer a build folder) ends up in `failed`.

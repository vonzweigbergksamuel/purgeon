# How varney works

varney is purgeon 0.1.1, rewritten in Blood, with more types of folders and git worktrees on the command line. It follows the same rules, and it shares purgeon's cache and trash folders (`~/.cache/purgeon`), so each finishes what the other has left there. The index of the change journal is its own, and neither uses a size that the other has cached: varney's also says that it saw no git worktree in the folder.

## How it is fast

- **Deleting moves first, then frees.** `delete`, `delete-all` and the TUI first move each folder into a trash folder on the same disk (`~/.cache/purgeon/.purgeon-trash`, or a `.purgeon-trash` next to the folder on other disks). That is one `rename(2)`, all or nothing, so a project does not end up with half a folder (except when no trash folder can be used, see Safety). Then varney frees the space in parallel, big files first, and shows how much is really freed. It is done when the space is free.
- **All running deletes on one disk share one thread limit** (4 on macOS, 16 on Linux, or `-j`). Pressing space on one folder after the other in the TUI (Manual) no longer gets slower with every folder. Each disk has its own limit, so a slow disk does not hold up the others. A background process has its own limit too, with the same `-j`.
- **You can leave early.** `--background`, Ctrl-C, or `q` in the TUI (or closing the terminal) hands the rest to a detached `varney __reap` process. The output then says how much is still being freed.
- **Rescans read the change journal (macOS).** After a scan, varney keeps an index of what it found. The next scan of the same folder with the same options asks FSEvents what changed since then, and only measures or walks that. It walks the whole tree again when the journal lost events, the disk was so busy during the rescan that the journal may lag behind, the last full walk was more than 3 days ago, a disk was mounted or unmounted below the folder, or you pass `--no-index`, `--no-cache` or `--no-size`. Other disks mounted below the folder are always walked. JSON output says which happened: `"index": "incremental" | "full" | "off"`.
- **Sizes of unchanged `node_modules` are cached**, also on Linux, and `delete` uses them instead of measuring again. Other folders are always measured, unless the change journal says that nothing in them has changed: a build changes them without touching a lockfile.
- Parallel walk, and on macOS `getattrlistbulk(2)` (names, types and sizes of a whole directory per syscall).

## Safety

- **Symlinks are never followed.** "Is this a real folder?" and opening it are one system call (`O_NOFOLLOW`), on macOS and Linux. Everything in a trash folder is deleted relative to that folder, held open and checked once, so swapping its path for a symlink redirects nothing.
- **Every folder is checked again right before it is deleted.** It is kept when it no longer looks like a build folder, or when apps may need it now and did not before. When a folder had to stay or could not be deleted, nothing around it is deleted in the same run.
- **An interrupted delete is finished by the next varney command**, also on other disks: trash folders outside the cache folder are remembered in `~/.cache/purgeon/trashes`. If no trash folder can be used, the folder is deleted in place instead; interrupting that can leave half a folder, which is reported as failed.
- **Space that cannot be freed is reported**, with exit code 1. When that happens in the background, the next varney command says so and tries again.
- **A git worktree can hold work that is nowhere else**, so other rules apply to it:
  - It is recognised by git's own link in both directions, never by name. The main checkout and locked worktrees are never offered, nor is a worktree with a locked one inside.
  - *Unsaved work* means files that are not committed, commits on no branch or tag, a merge or rebase in progress, another repository or worktree inside (also in ignored and hidden folders, but not in build folders), a file that git was told not to look at (`--skip-worktree`, `--assume-unchanged`; git cannot say whether it was edited), the repository of a submodule (also after `git submodule deinit`), or anything git cannot check. Files that git ignores (such as `.env`) do **not** count, as with `git worktree remove`.
  - On the command line they are only looked at with `-p worktrees` (not part of `-p all`). `delete` refuses unsaved work without `--force`, and `delete-all` always keeps it, also with `--force`.
  - **A build folder that holds a worktree is kept** when that worktree is locked, has unsaved work, or cannot be checked. This goes for `delete`, `delete-all` (also with `--force`) and the TUI, whether or not worktrees are looked for or left out. `delete --force` with the path of that folder takes it. varney does not search a build folder for worktrees right before deleting it: that would take as long as measuring. It asks the repositories around the folder and those the scan has found, and it sees worktrees while it measures. So one of a repository somewhere else can be missed in three cases: with `--no-size`; in the TUI, for a folder whose size is not there yet; and in a `node_modules` whose size comes from the size cache or came from it when the index was made, when it was put there, inside a package, after varney last measured that folder.
  - Safe never picks unsaved work. Unsafe and Manual ask first, and say so. Everything is checked again right before the delete, and a worktree is kept if it would lose anything the question did not mention.
  - Looking runs no command from the repository. When its own configuration defines filters, git is not asked, and the worktree counts as unsaved.
  - Branches stay in the repository.
- **A git checkout is never a build folder**, whatever its name is: a worktree in `build`, or a repository in `vendor`, is not found by a scan, and `delete` refuses it without `--force`. (npkill would list it.)
- **The pnpm store** (`-p pnpm`) is the one thing offered in a place that is otherwise off limits: `~/Library/pnpm/store`, `~/.local/share/pnpm/store` and `~/.pnpm-store`, when the scan covers them. It must look like a store, and one with a `links` folder is refused: projects and global tools (all of them since pnpm 11) are links into that, and would break. For such a store, use `pnpm store prune`.
- Only folders named `.purgeon-trash` that hold a real marker file are ever emptied.
- **There is no undo.** The trash is emptied right away.
- Sizes count hard links like npkill does. Files that are also linked from a pnpm store count as freed, but take up space until the store is pruned. The other way round, a file in the store that a `node_modules` still links to takes up space until that is deleted too.

## When a project counts as changed

*Safe* in the TUI keeps projects changed in the last 7 days. `--older-than`, `age_days` and the TUI all use the same age. A project counts as changed when any file in it was (outside the build folders, and outside folders a scan skips), or when something was committed, staged or checked out in its git repository. The project is the folder around the build folder; for `vendor/bundle` it is the one around `vendor`.

When a folder in the project or in its repository cannot be read, or its `.git` cannot, nobody knows whether something in it has changed. The age is then unknown (`null`), never old: `--older-than` leaves the project out, *Safe* never picks it, and it comes last when sorted by age. Such folders are asked again in every rescan.

This is only known when the whole tree has been searched, so `--ndjson` prints its lines at the end of a scan. `delete PATH` does not search the project, and gives no age (`null`). The age of a pnpm store is when something was last added to it.

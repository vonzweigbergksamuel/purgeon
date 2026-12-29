<div align="center">

<img src="docs/logo.svg" alt="" width="112">

# vampkill

**Find `node_modules` and other build folders, see how big they are, and delete the ones you choose. Fast.**

[![CI](https://img.shields.io/github/actions/workflow/status/vonzweigbergksamuel/vampkill/ci.yml?branch=main&style=flat-square&label=ci)](https://github.com/vonzweigbergksamuel/vampkill/actions/workflows/ci.yml)
[![Written in Blood](https://img.shields.io/badge/written%20in-Blood-C8102E?style=flat-square)](https://blood-lang.org)
[![License](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)

[Features](#features) • [Getting started](#getting-started) • [The TUI](#the-tui) • [Scripts and agents](#scripts-and-agents) • [Speed](#speed) • [Safety](#safety) • [Written in Blood](#written-in-blood)

</div>

vampkill is an alternative to [npkill](https://github.com/voidcosmos/npkill), written in [Blood](https://blood-lang.org) with no dependencies. Use the TUI yourself, or let a script or an agent drive it through JSON.

```
 vampkill  ~/code                                        ✓ scanned in 3.1 s
 ● Types ── ○ How much ── ○ Delete

 What do you want to clean up?

▸ ▼ ● Default              13.6 GB  82 folders
    ├─ ● node_modules      12.4 GB  75 folders    ████████████████
    ├─ ● .next            801.0 MB  3 folders     █
    └─ ● .turbo           437.0 MB  2 folders     ▋
    ○ Worktrees             5.4 GB  4 folders     ███████
  ▼ ○ Other languages       4.8 GB  5 folders
    ├─ ○ target             3.1 GB  2 folders     ████▏
    └─ ○ .venv              1.2 GB  1 folder      █▌
```

> [!TIP]
> `vampkill --demo` opens the TUI on made-up folders. It does not look at, or delete, any file on your disk.

## Features

- **Fast scans, faster rescans.** Folders are walked in parallel and sizes are cached. On macOS, a rescan only looks at what changed since the last one.
- **More than `node_modules`.** Profiles for Python, Rust, Java, Swift, .NET, PHP, Ruby, Xcode and more, and the pnpm store. A folder must look the part: `target` only counts next to a `Cargo.toml` or `pom.xml`, for example.
- **Keeps what you are working on.** The *Safe* choice skips projects changed in the last 7 days.
- **Cleans up git worktrees**, and warns you when one holds work that is saved nowhere else.
- **Tells the truth about space.** A delete is done when the disk space is really free, not when the folder is out of sight.
- **Made for scripts and agents too.** JSON output, exit codes, and a `delete` command that refuses anything that is not a build folder.

## Getting started

Run it in the folder where you keep your projects:

```bash
npx vampkill
```

Or install it with `npm install -g vampkill`, and then:

```bash
vampkill                           # this folder
vampkill ~/code                    # another folder
vampkill -t node_modules           # only node_modules
vampkill -p python,rust            # other languages; `vampkill -p` lists all profiles
vampkill --older-than 90           # only projects untouched for 90 days or more
vampkill --dry-run                 # pretend to delete
```

`vampkill --help` lists every option and key.

vampkill runs on macOS and Linux (arm64 and x64). The npm package needs Node 18 or newer. The programs for Linux need glibc 2.39 or newer, as in Ubuntu 24.04 and Debian 13. Without Node, take the program for your system from the [latest release](https://github.com/vonzweigbergksamuel/vampkill/releases/latest).

<details>
<summary>Build it yourself</summary>

Use exactly Blood 0.0.23, since [Blood still changes between versions](#written-in-blood).

```bash
blood build vampkill.main -o vampkill
```

Blood has no compiler for Intel Macs. Build the program for those on another Mac, with `--target x86_64-apple-darwin --lto full`.

</details>

## The TUI

For the safe default, press <kbd>Enter</kbd> three times and then <kbd>y</kbd>. There are three steps, and <kbd>Esc</kbd> goes back one:

1. **Types.** *Default* covers JavaScript and TypeScript projects, and is already chosen. Add other languages or whole git *Worktrees* here.
2. **How much.**
   - *Safe* keeps projects changed in the last 7 days, and worktrees with unsaved work.
   - *Unsafe* takes everything of the chosen types.
   - *Manual* shows every folder in one list, like npkill.
3. **Delete.** Safe and Unsafe show a checklist, and ask before anything is deleted.

> [!WARNING]
> There is no undo. In *Manual*, <kbd>Space</kbd> deletes the current folder right away. Select several with <kbd>t</kbd> to be asked first.

| Key | In the *Manual* list |
|---|---|
| <kbd>↑</kbd> <kbd>↓</kbd> | move |
| <kbd>Space</kbd> | delete the current folder, or the selected ones |
| <kbd>t</kbd> / <kbd>a</kbd> | select one / all |
| <kbd>/</kbd> | filter by path |
| <kbd>s</kbd> | change the sorting |
| <kbd>o</kbd> | open the project folder |
| <kbd>?</kbd> | show all keys |
| <kbd>q</kbd> | quit; space that is still being freed is freed in the background |

## Scripts and agents

```bash
vampkill scan ~/code --json --min-size 100MB       # look; deletes nothing
vampkill delete ~/code/shop/node_modules --json    # delete exactly these folders
vampkill delete-all ~/code --dry-run               # what would go?
vampkill delete-all ~/code -y                      # delete everything a scan finds
vampkill scan ~/code -p worktrees --json           # git worktrees, and what is unsaved in them
```

`scan` prints one JSON document (`--ndjson` prints one line per folder):

```json
{
  "count": 1,
  "total_bytes": 3002368,
  "total": "2.9 MB",
  "index": "full",
  "results": [
    {
      "path": "/home/me/code/shop/node_modules",
      "target": "node_modules",
      "bytes": 3002368,
      "size": "2.9 MB",
      "risky": false,
      "age_days": 0
    }
  ]
}
```

<sup>Shortened: there are a few more fields.</sup>

Deletes return when the space is free. With `--background` they return as soon as the folders are out of your projects, and the space is freed afterwards.

| Exit code | Meaning |
|---|---|
| `0` | everything went well |
| `1` | something was refused or could not be deleted; the JSON says what and why |
| `2` | wrong usage |
| `130` | interrupted |

For coding agents there is a ready-made skill in [`skills/vampkill`](skills/vampkill/SKILL.md). For Claude Code, copy that folder to `~/.claude/skills/`.

## Speed

40 `node_modules` with 16,000 files (145 MB) on a MacBook with M4 Pro, best of 3:

| | npkill 1.0.0 | vampkill | |
|---|---|---|---|
| First scan | 0.21 s | **0.080 s** | 2.7x |
| Rescan | 0.21 s | **0.054 s** | 4x |
| Delete all, until the space is free | 0.97 s | **0.64 s** | 1.5x |
| Delete all with `--background`, after a scan: folders gone, space **not** free yet | 0.97 s | **0.050 s** | 19x |

A finished delete is not much faster, because every file has to be unlinked whichever tool does it. vampkill deletes the big files first instead, so most of the space can come back early.

Results depend on the disk and the system. vampkill was as fast as purgeon 0.1.1 here, which gained more on bigger trees. [All benchmarks](docs/benchmarks.md) has those numbers too, including one where npkill was faster, and how to run them yourself. [How vampkill works](docs/how-it-works.md) explains where the speed comes from.

## Safety

- **Symlinks are never followed.**
- **Every folder is checked again** right before it is deleted.
- **No half-deleted projects.** Each folder is first moved out of the project in one step, and then its space is freed. If you interrupt that, the next vampkill command finishes the job.
- **Folders that apps need are left out**, such as those inside `~/Library`, `.app` bundles and editor extensions.
- **A git checkout is never taken for a build folder**, whatever its name is.
- **Worktrees with unsaved work** are never picked by *Safe*. *Unsafe* and *Manual* ask first. On the command line, `delete` refuses them without `--force`, and `delete-all` always keeps them. A build folder with such a worktree in it is kept too.

> [!NOTE]
> If no trash folder can be used on a disk, the folder is deleted in place. Interrupting that can leave half a folder, which is then reported as failed.

The exact rules are in [How vampkill works](docs/how-it-works.md#safety), and [Tests and CI](docs/testing.md) describes how they are tested.

## Written in Blood

The vampkill program is written entirely in [Blood](https://blood-lang.org), a young systems language that is memory safe without a garbage collector. It started as [purgeon](https://github.com/vonzweigbergksamuel/vampkill/tree/v0.1.1), which was written in Rust. For a tool that deletes files, Blood's compiler is a good second pair of eyes:

- **The safety check is hard to forget.** Moving a folder to the trash, or deleting it in place, takes a `Cleared`, and only the check can make one.
- **A forgotten lock does not compile.** The lock on a batch in the trash is a `linear struct`, so the code has to let go of it.
- **Functions say what they touch.** Everything that uses the disk, threads or other programs lists it under `needs`, where a reviewer can see it.

> [!IMPORTANT]
> Blood is at an early stage and changes between versions. vampkill is pinned to Blood 0.0.23, and its tests also compare it with the real npkill.

The name is npkill with a vampire in it. This one only drains disks. Release 0.2.0 was called varney.

## Coming from npkill

npkill's profiles and most options are the same (vampkill adds `ruby`, `xcode`, `expo`, `astro` and `pnpm`, also to `-p all`), and the *Manual* list works like npkill's. What differs:

| npkill 1.0 | vampkill |
|---|---|
| `--delete-all -y` | `vampkill delete-all -y` |
| `--json-stream` | `--ndjson` |
| npkill's JSON format | add `--npkill-format` to `--json` or `--ndjson` |
| `--older-than`: newest file in the whole project | the same, without build folders and other folders a scan skips; activity in the git repository counts too |
| info panel (<kbd>←</kbd> <kbd>→</kbd>), error log (<kbd>e</kbd>), `--size-unit`, `.npkillrc` | not available |
| – | `delete PATH...`, `--min-size`, `--limit`, `--background`, git worktrees |

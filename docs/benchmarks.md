# Benchmarks

Each metric is reported on its own. Some are limited by the file system, and those are not 100x faster and never will be.

## vampkill

`bench/bench.sh small 3` on a MacBook (M4 Pro, internal SSD): 40 node_modules, 16k small files, 145 MB, best of 3. vampkill has not been measured on bigger trees or on Linux yet.

| metric | npkill 1.0.0 | vampkill | `rm -rf` | speedup |
|---|---|---|---|---|
| cold scan (search + sizes) | 0.21 s | **0.080 s** | – | 2.7x |
| warm rescan, change journal | 0.21 s | **0.054 s** | – | 4x |
| warm rescan, `--no-index` (size cache only) | 0.21 s | **0.019 s** | – | 11x |
| `delete-all`: until the disk space is free | 0.97 s | **0.64 s** | 1.6 s | 1.5x |
| `delete-all --background`: folders gone, space **not** free yet | 0.97 s | **0.091 s** | – | 11x |
| the same, after a scan | 0.97 s | **0.050 s** | – | 19x |

In the same run, purgeon 0.1.1 (Rust) took 0.085 s for the cold scan and 0.060 s for the rescan. The two are equally fast.

# purgeon 0.1.1

Everything below was measured with the Rust version, on bigger trees.

## Synthetic fixture, Linux (cloud VM, x86_64)

`bench/bench.sh large 3`: 120 node_modules, 188k files, 1.9 GB, best of 3. "Cold" means no purgeon cache, but the OS page cache is warm (the tree was just copied).

| metric | npkill 1.0.0 | purgeon | `rm -rf` | speedup |
|---|---|---|---|---|
| cold scan (search + sizes) | 1.41 s | **0.21 s** | – | 7x |
| warm rescan (after one scan; size cache, no journal on Linux) | 1.45 s | **0.022 s** | – | 66x |
| `delete-all`: until the disk space is free | 6.8 s | 6.4 s | 16.5 s | about 1x (file system bound) |
| the same, after a scan | 6.8 s | 5.2 s | – | 1.3x |
| `delete-all --background`: folders gone, space **not** free yet | 6.8 s | **0.22 s** | – | 31x |
| the same, after a scan | 6.8 s | **0.024 s** | – | 283x |

Delete times depend heavily on the disk: on a slower day the same VM type took 28 s for npkill and 27.5 s for purgeon. Compare within a table, not between tables.

## Synthetic fixture, macOS (GitHub runner, arm64)

`bench/bench.sh large 1`: the same tree, **one run** on a shared runner with a slow and noisy disk. Measured with an earlier version of this change: deletes ran in the background by default, with 6 threads and without the big-files-first pass.

| metric | npkill 1.0.0 | purgeon | `rm -rf` | speedup |
|---|---|---|---|---|
| cold scan | 10.1 s | **6.2 s** | – | 1.6x |
| warm rescan, change journal | 16.6 s | **0.096 s** | – | 173x |
| warm rescan, `--no-index` (size cache only) | 16.6 s | **0.053 s** | – | 314x |
| `delete-all --background`: folders gone, space not free yet | 11.7 s | **3.2 s** | 15.3 s | 3.7x |
| the same, after a scan | 11.7 s | **0.12 s** | – | 95x |
| `delete-all`: until the disk space is free | **17.0 s** | 18.6 s | 23.5 s | 0.9x |

The journal has a fixed cost (~0.1 s here), so on a small tree like this one the plain walk is faster. The journal is meant for big trees such as a home folder, where the walk itself takes seconds.

## How soon the space comes back, real packages, Linux

In a real install (Next, MUI, TypeScript, webpack, Prisma, …: 55k files, 1.09 GB) half of the bytes sit in 0.3 % of the files. purgeon unlinks files of 256 KB and up first. `bench/space_curve.py`, medians of 3-4 runs:

| | npkill 1.0.0 | purgeon | `rm -rf` | speedup |
|---|---|---|---|---|
| half of the space is free | 6.6 s | **0.15 s** | 5.9 s | 43x |

Freeing the rest is bound by the file system, and too noisy on this disk to claim a difference.

## Folders deleted one by one in the TUI, macOS (M4 Pro, internal SSD)

`bench/tui_deletes.py`: 24 synthetic node_modules of 1500 small files (36k files), until all the space is free. In v0.1.0 every keypress started its own 16 threads.

| | v0.1.0 (1 run) | now (best of 3) | speedup |
|---|---|---|---|
| one by one in the TUI | 49.9 s | **1.6 s** | 31x |
| one batch (`delete-all`) | 2.7 s | **0.94 s** | 2.9x |

The 1.6 s is almost only the benchmark pressing keys (0.06 s per folder): everything is gone 0.03 s after the last key. In v0.1.0 that took 46 s.

The same script on the same files in one batch, best of 3: `rm -rf` 2.3 s, npkill 1.0.0 1.5 s (its first run took 6.6 s).

How much is won depends on the tree: on APFS clones of the same files, one by one took 16.8 s before and 1.7 s after (10x, best of 3, measured with 6 threads).

More threads made it slower: macOS serializes much of unlink(2), so hundreds of threads mostly fight over kernel locks (on the clones: 71 s of CPU time before, 4.7 s with one limit of 6). 4 threads are the fastest here: 6 take about 25 % longer. On disk images with APFS and HFS+, 8 and 16 threads gave no clear gain over 4 either. Network disks were not measured. No single unlink got cheaper. Linux was not measured; there only the common limit is new, not the number of threads.

## Home folder (MacBook, ~/, 805 node_modules, 171 GB), before this change

| | time |
|---|---|
| npkill 1.0.0 `--json` | 106 s |
| purgeon, first run | 40 s |
| purgeon, next runs (size cache) | 5.7 s |

The cached sizes match a fresh `--no-cache` measurement exactly (0 differences across 805 folders). Rescans through the journal have not been timed on this home folder yet. Run `purgeon scan ~ --json` twice; the second run says `"index":"incremental"` and reports its `elapsed_ms`.

## What is and is not 100x

- **A finished delete, with all the space free: no.** Every file has to be unlinked, whichever tool does it. This is the default, and what the progress shows.
- **Folders gone from your projects: yes, after a scan** (see the `--background` rows). That is useful when you want to carry on working, but the space is not free yet at that point.
- **Half of the disk space back: 43x** with real packages. Trees without big files gain nothing here.
- **Cold first scan: no.** Every directory has to be read.
- **Warm rescans: 66x on Linux, 173x on the macOS runner.**

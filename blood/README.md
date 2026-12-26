# varney: purgeon in Blood, a prototype

Can the search and measuring part of purgeon be written in [Blood](https://blood-lang.org)? This finds target folders and adds up their sizes, like `purgeon scan`. It only reads: there is no code here that deletes.

```bash
cd blood
blood test
blood build varney.main -o /tmp/varney && /tmp/varney scan ~/code -t node_modules
```

Needs Blood 0.0.23 and macOS 15 on Apple silicon. `ci.sh` and CI do not build it.

- `src/lister.blood`: `getattrlistbulk(2)`, the twin of `src/lister/macos.rs`.
- `src/walk.blood`: the walker, the twin of `src/walk.rs`.
- `src/main.blood`: the command line and the JSON output.

Left out: deleting, the TUI, profiles and their rules, risky folders, project ages, the size cache, the change journal, and Linux.

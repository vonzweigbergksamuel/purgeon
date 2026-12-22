//! purgeon — a very fast npkill alternative.
//!
//! * Parallel directory walk (one shared work queue, depth-first, all cores).
//! * On macOS, `getattrlistbulk(2)` reads names, types and allocated sizes of a
//!   whole directory per syscall instead of one `lstat` per file.
//! * Sizes of every found folder are computed in parallel *while* the search
//!   keeps going, and results stream into the UI as they arrive.
//! * Deletion moves folders away first (instant, all or nothing), then frees the
//!   space on several threads, big files first, with real progress.
//!
//! No dependencies beyond `std` (+ a few libc symbols declared by hand).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::raw::{c_char, c_int, c_ulong};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ───────────────────────────── options ─────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Tui,
    Scan,
    Delete,
    DeleteAll,
    /// internal: free the space of folders moved into a trash folder
    Reap,
}

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Text,
    Json,
    Ndjson,
}

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Size,
    Path,
    Age,
    None,
}

/// A folder name to look for, with npkill's matching rules: the folder counts
/// if *any* rule holds; a rule holds when every `next_to` name exists beside the
/// folder and every `contains` name exists inside it. No rules = always counts.
#[derive(Clone, PartialEq)]
struct Rule {
    next_to: Vec<String>,
    contains: Vec<String>,
}

#[derive(Clone)]
struct Target {
    name: Vec<u8>,
    rules: Vec<Rule>,
}

impl Target {
    fn plain(name: &str) -> Target {
        Target {
            name: name.as_bytes().to_vec(),
            rules: vec![],
        }
    }

    /// Does the folder `dir` (named like this target) satisfy the rules?
    /// Only called for candidates, so a couple of stats here are cheap.
    fn matches(&self, dir: &Path) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        let parent = dir.parent();
        self.rules.iter().any(|r| {
            r.next_to
                .iter()
                .all(|n| parent.is_some_and(|p| fs::symlink_metadata(p.join(n)).is_ok()))
                && r.contains
                    .iter()
                    .all(|c| fs::symlink_metadata(dir.join(c)).is_ok())
        })
    }

    fn describe(&self) -> String {
        let name = String::from_utf8_lossy(&self.name).into_owned();
        if self.rules.is_empty() {
            return name;
        }
        let rules: Vec<String> = self
            .rules
            .iter()
            .map(|r| {
                let mut parts: Vec<String> =
                    r.next_to.iter().map(|n| format!("next to {n}")).collect();
                parts.extend(r.contains.iter().map(|c| format!("containing {c}")));
                parts.join(" and ")
            })
            .collect();
        format!("{name} ({})", rules.join(" | "))
    }
}

/// Profiles, identical to npkill 1.0's (core/constants/profiles.constants.js).
/// Entry syntax: `name` (always) or `name: rule | rule`, rule = items separated
/// by `,`, `+x` = next to x, `/x` = containing x.
const PROFILES: &[(&str, &str, &[&str])] = &[
    (
        "node",
        "JavaScript / TypeScript (default)",
        &[
            "node_modules",
            ".angular",
            ".nx: +nx.json",
            ".next: +package.json",
            ".nuxt: +package.json",
            ".output: /nitro.json",
            ".svelte-kit: +package.json",
            ".vite: /deps",
            ".turbo: +turbo.json | +turbo.jsonc",
            ".parcel-cache: +package.json",
            "storybook-static: +package.json, +.storybook, /index.html, /iframe.html",
            ".docusaurus: /DONT-EDIT-THIS-FOLDER",
            "coverage: /coverage-final.json | /lcov.info | /clover.xml",
        ],
    ),
    (
        "python",
        "Python",
        &[
            "__pycache__",
            ".pytest_cache: /CACHEDIR.TAG",
            ".mypy_cache: /CACHEDIR.TAG",
            ".ruff_cache: /CACHEDIR.TAG",
            ".tox: +tox.ini | +tox.toml | +pyproject.toml | +setup.cfg",
            ".nox: +noxfile.py",
            ".venv: /pyvenv.cfg",
            "venv: /pyvenv.cfg",
            "env: /pyvenv.cfg",
        ],
    ),
    (
        "java",
        "Java (Maven / Gradle)",
        &[
            "target: +pom.xml",
            "build: +build.gradle | +build.gradle.kts",
            ".gradle: +settings.gradle | +settings.gradle.kts | +build.gradle | +build.gradle.kts",
        ],
    ),
    (
        "android",
        "Android",
        &[
            "build: +build.gradle | +build.gradle.kts",
            ".cxx: +build.gradle | +build.gradle.kts",
        ],
    ),
    ("dotnet", ".NET", &["obj: /project.assets.json"]),
    ("rust", "Rust", &["target: +Cargo.toml"]),
    (
        "elixir",
        "Elixir",
        &["_build: +mix.exs", "deps: +mix.exs", ".elixir_ls"],
    ),
    (
        "haskell",
        "Haskell",
        &["dist-newstyle: /cache", ".stack-work"],
    ),
    (
        "scala",
        "Scala",
        &[
            "target: +build.sbt | +build.properties",
            ".bloop: +build.sbt",
            ".metals: +build.sbt",
        ],
    ),
    (
        "cpp",
        "C / C++ (CMake)",
        &[
            "CMakeFiles: +CMakeCache.txt | +cmake_install.cmake",
            "cmake-build-debug: /CMakeCache.txt",
            "cmake-build-release: /CMakeCache.txt",
        ],
    ),
    ("unity", "Unity", &["Library: +Assets, +ProjectSettings"]),
    (
        "unreal",
        "Unreal Engine",
        &[
            "Intermediate: +Config, +Content",
            "DerivedDataCache: +Config, +Content",
        ],
    ),
    (
        "godot",
        "Godot",
        &[".import: +project.godot", ".godot: +project.godot"],
    ),
    ("clojure", "Clojure", &[".cpcache: +deps.edn"]),
    ("elm", "Elm", &["elm-stuff: +elm.json"]),
    (
        "php",
        "PHP (Composer)",
        &["vendor: +composer.json, /autoload.php"],
    ),
    (
        "dart",
        "Dart / Flutter",
        &[".dart_tool: +pubspec.yaml", "build: +pubspec.yaml"],
    ),
    ("swift", "Swift", &[".build: +Package.swift"]),
    (
        "zig",
        "Zig",
        &[
            ".zig-cache: +build.zig",
            "zig-cache: +build.zig",
            "zig-out: +build.zig",
        ],
    ),
    (
        "terraform",
        "Terraform",
        &[".terraform: +.terraform.lock.hcl"],
    ),
];

fn parse_entry(e: &str) -> Target {
    let (name, rules) = match e.split_once(':') {
        None => return Target::plain(e.trim()),
        Some((n, r)) => (n.trim(), r),
    };
    let rules = rules
        .split('|')
        .map(|r| {
            let mut rule = Rule {
                next_to: vec![],
                contains: vec![],
            };
            for item in r.split(',').map(str::trim) {
                if let Some(x) = item.strip_prefix('+') {
                    rule.next_to.push(x.to_string());
                } else if let Some(x) = item.strip_prefix('/') {
                    rule.contains.push(x.to_string());
                }
            }
            rule
        })
        .collect();
    Target {
        name: name.as_bytes().to_vec(),
        rules,
    }
}

/// Union of targets: same name → union of rules, and a plain entry wins (it always matches).
fn add_target(out: &mut Vec<Target>, t: Target) {
    match out.iter_mut().find(|o| o.name == t.name) {
        None => out.push(t),
        Some(o) if o.rules.is_empty() => {}
        Some(o) if t.rules.is_empty() => o.rules.clear(),
        Some(o) => {
            for r in t.rules {
                if !o.rules.contains(&r) {
                    o.rules.push(r);
                }
            }
        }
    }
}

fn profile_targets(name: &str) -> Option<Vec<Target>> {
    let mut out: Vec<Target> = Vec::new();
    for (pname, _, entries) in PROFILES {
        if name == "all" || *pname == name {
            for e in entries.iter() {
                add_target(&mut out, parse_entry(e));
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

fn print_profiles() {
    println!("Profiles (use -p NAME[,NAME…]; default: node):\n");
    for (name, desc, _) in PROFILES {
        println!("  {name:<10} {desc}");
        for t in profile_targets(name).unwrap() {
            println!("             {}", t.describe());
        }
        println!();
    }
    println!("  all        every profile above");
}

/// npkill's default "don't descend into" list (core/constants/global-ignored.constants.js).
const DEFAULT_IGNORED: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    ".fossil",
    ".Trash",
    ".Trashes",
    "$RECYCLE.BIN",
    "System Volume Information",
    ".Spotlight-V100",
    ".fseventsd",
    ".nvm",
    ".rvm",
    ".rustup",
    ".pyenv",
    ".rbenv",
    ".asdf",
    ".deno",
    ".volta",
    ".bun",
    ".vscode",
    ".vscode-server",
    ".idea",
    ".vs",
    ".settings",
    "node_modules",
    "__pycache__",
    ".cache",
    ".venv",
    "venv",
];

fn target_names(o: &Opts) -> String {
    o.targets
        .iter()
        .map(|t| String::from_utf8_lossy(&t.name).into_owned())
        .collect::<Vec<_>>()
        .join(",")
}

/// Who decided what to look for.
#[derive(Clone, Copy, PartialEq)]
enum TargetsFrom {
    Default,
    /// `-p`
    Profiles,
    /// `-t`
    Names,
}

/// What the TUI looks at, and what a delete does.
#[derive(Clone, Copy, PartialEq)]
enum World {
    Disk,
    /// `--dry-run`: the real folders, but nothing is deleted
    DryRun,
    /// `--demo`: made-up folders. No file is looked at or deleted
    Demo,
}

struct Opts {
    root: PathBuf,
    targets: Vec<Target>,
    targets_from: TargetsFrom,
    /// also look for git worktrees (TUI only)
    worktrees: bool,
    /// also look for files changed in this many last seconds (TUI only, see `Ages`)
    recent: Option<u64>,
    world: World,
    /// user -E names: never reported, never entered
    excludes: Vec<Vec<u8>>,
    /// default ignore list: not entered, but still reported when they are a target
    ignored: Vec<Vec<u8>>,
    exclude_hidden: bool,
    npkill_format: bool,
    include_sensitive: bool,
    select_all: bool,
    no_size: bool,
    no_cache: bool,
    /// path -> (signature, bytes) from earlier runs
    cache: HashMap<PathBuf, (u64, u64)>,
    home_library: Option<PathBuf>,
    threads: usize,
    /// `-j` was given (otherwise deletes use `DELETE_THREADS`)
    threads_set: bool,
    mode: Mode,
    format: Format,
    sort: Sort,
    yes: bool,
    force: bool,
    min_size: u64,
    older_than_days: Option<u64>,
    limit: Option<usize>,
    paths: Vec<PathBuf>,
    /// return once the folders are moved away; the space is freed in the background
    background: bool,
    /// this program, started again as the background reaper
    exe: Option<PathBuf>,
    /// always walk the whole tree, ignore the change journal
    no_index: bool,
}

const HELP: &str = "\
purgeon — find and delete node_modules folders, fast.

USAGE
  purgeon [DIR] [OPTIONS]               interactive TUI (when run in a terminal)
  purgeon scan [DIR] [OPTIONS]          list folders + sizes (default when not a TTY)
  purgeon delete PATH... [OPTIONS]      delete specific folders (agent-safe)
  purgeon delete-all [DIR] -y           delete every folder found under DIR

WHAT TO FIND
  -p, --profiles A,B        Presets: node, python, rust, java, swift, dotnet, php,
                            ruby, elixir, dart, haskell, zig, terraform, all
                            (default: node). `-p` alone lists them.
  -t, --targets A,B         Exact folder names instead of profiles,
                            e.g. -t node_modules  or  -t .turbo,.next
      --node-modules        Shortcut for -t node_modules
  -f, --full                Search from your home folder
  -E, --exclude A,B,...     Folder names not to descend into
  -x, --exclude-hidden-directories
                            Skip folders whose name starts with '.'
      --no-ignore-default   Also look inside .git, .Trash, Library/Caches etc.
      --include-sensitive   Also show folders apps need (inside ~/Library,
                            .app bundles, editor extensions, global npm); ⚠
      --no-size             Don't compute sizes first (fastest)
      --no-index            Walk the whole tree. Default on macOS: after a first
                            scan, rescans only look at what the file system's
                            change journal (FSEvents) says has changed
      --no-cache            Re-measure everything (sizes of unchanged folders
                            are normally reused from ~/.cache/purgeon; also
                            turns the change journal off)
  -s, --sort size|path|age|none
                            Sort order (default: size)
      --min-size SIZE       Only folders at least this big (e.g. 100MB, 1.5GB)
      --older-than DAYS     Only folders whose project was last touched DAYS+ ago
      --limit N             Only the first N results (after sorting; not in the TUI)
  -j, --threads N           Worker threads (default: min(CPUs, 6) to search,
                            16 to delete, on macOS 4)

OUTPUT
      --json                One JSON document (scan / delete / delete-all)
      --ndjson              Stream one JSON event per line while scanning
      --npkill-format       With --json/--ndjson: emit npkill 1.0's JSON schema
      --list                Plain text (default when not a TTY)

DELETE OPTIONS
  -y, --yes                 Required by delete-all
      --dry-run             Show what would be deleted, delete nothing
      --force               delete: allow paths not named TARGET or flagged risky
      --background          Return as soon as the folders are out of the projects
                            and free the space in the background. Default: wait
                            and show progress until the space is free (Ctrl-C
                            hands the rest over to the background)

AGENT USAGE
  purgeon scan ~/code --json --min-size 50MB
  purgeon delete ~/code/a/node_modules ~/code/b/node_modules --json
  Exit codes: 0 ok · 1 some deletions failed / refused · 2 bad usage.
  Deletes return when the disk space is free; \"freed_bytes\" is what was really
  deleted. With --background, \"pending_bytes\" is still being freed.
  `delete` refuses anything that is not a real directory named like a TARGET, and
  paths flagged risky (inside ~/Library, .app bundles, global npm, editors)
  unless --force is given. Symlinks are never followed.

TUI OPTIONS
  -a, --select-all          Start with every type chosen and every folder selected
      --dry-run             Pretend to delete
      --demo                Try the TUI on made-up folders: no file on your disk is
                            looked at or deleted

TUI STEPS
  1 Types      Default (the types of the node profile) is chosen already, so Enter goes on.
               Worktrees deletes whole git worktrees. -p and -t replace the types here
  2 How much   Safe     keeps projects changed in the last 7 days (any file outside the
                        build folders, or their git repository), and worktrees with
                        unsaved work (not committed, or commits on no branch)
               Unsafe   everything of the chosen types
               Manual   every folder in one list, like npkill
  3 Delete     Safe and Unsafe: a checklist of what goes. Space chooses, Enter asks and
               deletes. Manual: space deletes right away (keys below)
  Esc goes back a step

TUI KEYS (list of Manual)
  ↑/↓ k/j move · PgUp/PgDn · g/G top/bottom
  t / v     select/unselect row        a  select / unselect all (visible)
  space / d delete selected rows (or the current row if none) — asks first if >1, or
            if a worktree has unsaved work;
            q while deleting frees the rest of the space in the background
  /         filter by path text        s  cycle sort (size/path/age/found)
  o         open the project in Finder q  quit    ?  show the keys
";

fn die(msg: &str) -> ! {
    eprintln!("purgeon: {msg}\n\nRun `purgeon --help` for usage.");
    std::process::exit(2)
}

fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_uppercase();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mul: u64 = match unit.trim().trim_end_matches("IB").trim_end_matches('B') {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => return None,
    };
    Some((n * mul as f64) as u64)
}

/// Defaults before any argument is read.
fn base_opts(interactive: bool) -> Opts {
    Opts {
        root: PathBuf::from("."),
        targets: profile_targets("node").unwrap(),
        targets_from: TargetsFrom::Default,
        worktrees: false,
        recent: None,
        world: World::Disk,
        excludes: Vec::new(),
        ignored: Vec::new(),
        exclude_hidden: false,
        npkill_format: false,
        include_sensitive: false,
        select_all: false,
        no_size: false,
        no_cache: false,
        cache: HashMap::new(),
        home_library: std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library")),
        threads: thread::available_parallelism()
            .map(|n| n.get().min(6))
            .unwrap_or(6),
        threads_set: false,
        mode: if interactive { Mode::Tui } else { Mode::Scan },
        format: Format::Text,
        sort: Sort::Size,
        yes: false,
        force: false,
        min_size: 0,
        older_than_days: None,
        limit: None,
        paths: Vec::new(),
        background: false,
        exe: std::env::current_exe().ok(),
        no_index: false,
    }
}

fn parse_args() -> Opts {
    let interactive = is_tty(0) && is_tty(1);
    let mut o = base_opts(interactive);
    let mut args = std::env::args_os().skip(1).peekable();
    match args.peek().and_then(|a| a.to_str()) {
        Some("scan" | "list" | "ls") => {
            o.mode = Mode::Scan;
            args.next();
        }
        Some("delete" | "rm") => {
            o.mode = Mode::Delete;
            args.next();
        }
        Some("delete-all") => {
            o.mode = Mode::DeleteAll;
            args.next();
        }
        Some("__reap") => {
            o.mode = Mode::Reap;
            args.next();
        }
        Some("tui") => {
            o.mode = Mode::Tui;
            args.next();
        }
        _ => {}
    }
    let mut positional: Vec<OsString> = Vec::new(); // any bytes: paths need not be UTF-8
    let mut no_ignore_default = false;
    while let Some(raw) = args.next() {
        let a = raw.to_string_lossy().into_owned();
        let mut os_val = |name: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{name} needs a value")))
        };
        let mut val = |name: &str| {
            os_val(name)
                .into_string()
                .unwrap_or_else(|_| die(&format!("{name}: not valid UTF-8")))
        };
        match a.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0)
            }
            "-V" | "--version" => {
                println!("purgeon {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0)
            }
            "-t" | "--target" | "--targets" => {
                o.targets = val(&a)
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(Target::plain)
                    .collect();
                if o.targets.is_empty() {
                    die("empty --targets")
                }
                o.targets_from = TargetsFrom::Names;
            }
            "--node-modules" => {
                o.targets = vec![Target::plain("node_modules")];
                o.targets_from = TargetsFrom::Names;
            }
            "-p" | "--profiles" | "--profile" => {
                let Some(v) = args.next_if(|v| !v.as_bytes().starts_with(b"-")) else {
                    print_profiles();
                    std::process::exit(0)
                };
                let v = v.to_string_lossy();
                let mut ts: Vec<Target> = Vec::new();
                for p in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let Some(more) = profile_targets(p) else {
                        die(&format!("unknown profile '{p}' (see `purgeon -p`)"))
                    };
                    for t in more {
                        add_target(&mut ts, t);
                    }
                }
                o.targets = ts;
                o.targets_from = TargetsFrom::Profiles;
            }
            "-f" | "--full" => {
                positional.push(std::env::var_os("HOME").unwrap_or_else(|| die("HOME not set")))
            }
            "--no-ignore-default" => no_ignore_default = true,
            "--include-sensitive" => o.include_sensitive = true,
            "-a" | "--select-all" => o.select_all = true,
            "--no-size" | "--no-stats" => o.no_size = true,
            "--no-cache" => o.no_cache = true,
            "--background" => o.background = true,
            "--wait" => o.background = false, // the default
            "--no-index" => o.no_index = true,
            "--npkill-format" => o.npkill_format = true,
            "-e" | "--hide-errors" => {}
            "-E" | "--exclude" => o.excludes.extend(
                val(&a)
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.as_bytes().to_vec()),
            ),
            "-x" | "--exclude-hidden-directories" => o.exclude_hidden = true,
            "-s" | "--sort" => {
                o.sort = match val(&a).as_str() {
                    "size" => Sort::Size,
                    "path" => Sort::Path,
                    "age" => Sort::Age,
                    "none" => Sort::None,
                    s => die(&format!("unknown sort '{s}'")),
                }
            }
            "-j" | "--threads" => {
                o.threads_set = true;
                o.threads = val(&a)
                    .parse()
                    .ok()
                    .filter(|&n: &usize| n > 0)
                    .unwrap_or_else(|| die("bad thread count"))
            }
            "--min-size" => {
                o.min_size = parse_size(&val(&a)).unwrap_or_else(|| die("bad --min-size"))
            }
            "--older-than" => {
                o.older_than_days =
                    Some(val(&a).parse().unwrap_or_else(|_| die("bad --older-than")))
            }
            "--limit" => o.limit = Some(val(&a).parse().unwrap_or_else(|_| die("bad --limit"))),
            "--list" => o.format = Format::Text,
            "--json" => o.format = Format::Json,
            "--ndjson" | "--json-stream" => o.format = Format::Ndjson,
            "--delete-all" => o.mode = Mode::DeleteAll,
            "-y" | "--yes" => o.yes = true,
            "--dry-run" if o.world == World::Demo => {}
            "--dry-run" => o.world = World::DryRun,
            "--demo" => o.world = World::Demo,
            "--force" => o.force = true,
            "-d" | "--directory" => positional.push(os_val(&a)),
            s if s.starts_with('-') && s.len() > 1 => die(&format!("unknown option '{s}'")),
            _ => positional.push(raw),
        }
    }
    if !no_ignore_default {
        o.ignored = DEFAULT_IGNORED
            .iter()
            .map(|d| d.as_bytes().to_vec())
            .collect();
    }
    if o.world == World::Demo {
        if o.mode != Mode::Tui || !interactive {
            die("--demo only shows the TUI: run it in a terminal, without a command")
        }
        o.no_cache = true;
    }
    if !o.no_cache && !o.no_size {
        o.cache = cache::load();
    }
    if o.mode == Mode::Tui && !interactive {
        o.mode = Mode::Scan;
    }
    if o.mode == Mode::Tui {
        if o.limit.is_some() {
            die("--limit works with scan and delete-all, not in the TUI")
        }
        let days = o.older_than_days.unwrap_or(0);
        o.recent = Some(days.saturating_mul(86400).max(RECENT_SECS));
    }
    if o.mode == Mode::Tui && o.targets_from == TargetsFrom::Default {
        // The first step of the TUI shows everything there is, and starts with the default.
        o.targets = profile_targets("all").unwrap();
        o.worktrees = true;
    }
    if o.mode == Mode::Reap {
        o.paths = positional.into_iter().map(PathBuf::from).collect();
    } else if o.mode == Mode::Delete {
        if positional.is_empty() {
            die("delete needs at least one PATH")
        }
        o.paths = positional.into_iter().map(PathBuf::from).collect();
    } else {
        if positional.len() > 1 {
            die("only one directory can be given")
        }
        if let Some(p) = positional.pop() {
            o.root = PathBuf::from(p);
        }
        o.root = fs::canonicalize(&o.root)
            .unwrap_or_else(|e| die(&format!("{}: {e}", o.root.display())));
        if o.world == World::Demo {
            o.root = PathBuf::from(demo::ROOT);
        }
    }
    o
}

// ───────────────────────────── libc bits ─────────────────────────────

extern "C" {
    fn isatty(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
}

#[repr(C)]
struct Rlimit {
    cur: u64,
    max: u64,
}
extern "C" {
    fn getrlimit(res: c_int, rl: *mut Rlimit) -> c_int;
    fn setrlimit(res: c_int, rl: *const Rlimit) -> c_int;
}
#[cfg(target_os = "macos")]
const RLIMIT_NOFILE: c_int = 8;
#[cfg(not(target_os = "macos"))]
const RLIMIT_NOFILE: c_int = 7;

/// The walker keeps parent directories open; make sure we may hold plenty of fds.
fn raise_fd_limit() {
    let mut rl = Rlimit { cur: 0, max: 0 };
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut rl) } != 0 {
        return;
    }
    for want in [65536u64, 24576, 10240, 4096] {
        if rl.cur >= want {
            return;
        }
        let new = Rlimit {
            cur: want.min(rl.max),
            max: rl.max,
        };
        if unsafe { setrlimit(RLIMIT_NOFILE, &new) } == 0 {
            return;
        }
    }
}

fn is_tty(fd: c_int) -> bool {
    unsafe { isatty(fd) == 1 }
}

#[repr(C)]
#[derive(Default)]
struct Winsize {
    row: u16,
    col: u16,
    xpix: u16,
    ypix: u16,
}

#[cfg(target_os = "macos")]
const TIOCGWINSZ: c_ulong = 0x4008_7468;
#[cfg(not(target_os = "macos"))]
const TIOCGWINSZ: c_ulong = 0x5413;

fn term_size() -> (usize, usize) {
    let mut ws = Winsize::default();
    let ok = unsafe { ioctl(1, TIOCGWINSZ, &mut ws as *mut Winsize) } == 0;
    if ok && ws.row > 0 && ws.col > 0 {
        (ws.row as usize, ws.col as usize)
    } else {
        (24, 80)
    }
}

// ─────────────────────── listing one directory ───────────────────────
//
// `list_fd` calls `f(name, is_dir, allocated_bytes, mtime)` for every entry.
// Symlinks are never reported as directories, so they are never followed.

/// What to look up besides names. What was not asked for may be 0.
#[derive(Clone, Copy, PartialEq)]
enum Want {
    Names,
    Sizes,
    Times,
}

extern "C" {
    fn openat(fd: c_int, path: *const c_char, oflag: c_int, ...) -> c_int;
}
#[cfg(target_os = "macos")]
mod flags {
    pub const AT_FDCWD: i32 = -2;
    pub const O_DIRECTORY: i32 = 0x0010_0000;
    pub const O_NOFOLLOW: i32 = 0x0100;
    pub const O_CLOEXEC: i32 = 0x0100_0000;
    pub const O_NONBLOCK: i32 = 0x4;
    pub const O_CREAT: i32 = 0x200;
    pub const O_EXCL: i32 = 0x800;
    pub const AT_SYMLINK_NOFOLLOW: i32 = 0x20;
    pub type ModeT = u16;
}
#[cfg(not(target_os = "macos"))]
mod flags {
    pub const AT_FDCWD: i32 = -100;
    // Linux numbers these two differently per architecture.
    const ARM_LIKE: bool = cfg!(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    ));
    pub const O_DIRECTORY: i32 = if ARM_LIKE { 0x4000 } else { 0x1_0000 };
    pub const O_NOFOLLOW: i32 = if ARM_LIKE { 0x8000 } else { 0x2_0000 };
    pub const O_CLOEXEC: i32 = 0x8_0000;
    pub const O_NONBLOCK: i32 = 0x800;
    pub const O_CREAT: i32 = 0x40;
    pub const O_EXCL: i32 = 0x80;
    pub const AT_SYMLINK_NOFOLLOW: i32 = 0x100;
    pub type ModeT = u32;
}
const O_RDONLY: c_int = 0;
const O_WRONLY: c_int = 1;

/// Open a directory relative to its parent's fd (no full-path lookup in the kernel).
/// "Is it a real directory, not a symlink?" and the open are one system call, so nothing
/// can be swapped in between.
fn open_dir(loc: &Loc) -> io::Result<OwnedFd> {
    let pfd = loc
        .parent
        .as_ref()
        .map(|p| p.as_raw_fd())
        .unwrap_or(flags::AT_FDCWD);
    let how = flags::O_DIRECTORY | flags::O_NOFOLLOW | flags::O_CLOEXEC;
    let fd = unsafe { openat(pfd, loc.name.as_ptr(), how) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open (or, with O_CREAT, create) file `name` in an open directory. Never follows a
/// symlink and never blocks on a fifo.
fn open_file_at(dir: &OwnedFd, name: &CStr, how: c_int) -> io::Result<fs::File> {
    let how = how | flags::O_NOFOLLOW | flags::O_NONBLOCK | flags::O_CLOEXEC;
    let fd = unsafe { openat(dir.as_raw_fd(), name.as_ptr(), how, 0o644 as c_int) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// The number of the disk that an open directory is on.
fn device(fd: &OwnedFd) -> io::Result<u64> {
    Ok(fs::File::from(fd.try_clone()?).metadata()?.dev())
}

#[cfg(target_os = "macos")]
mod lister {
    use super::*;
    use std::os::raw::c_void;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    extern "C" {
        fn getattrlistbulk(
            dirfd: c_int,
            alist: *mut AttrList,
            buf: *mut c_void,
            size: usize,
            opts: u64,
        ) -> c_int;
    }

    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
    const VDIR: u32 = 2;

    pub struct Buf(Vec<u64>);
    impl Buf {
        pub fn new() -> Self {
            Buf(vec![0u64; 256 * 1024 / 8])
        }
    }

    #[inline]
    fn rd_u32(b: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
    }
    #[inline]
    fn rd_i32(b: &[u8], at: usize) -> i32 {
        i32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
    }
    #[inline]
    fn rd_u64(b: &[u8], at: usize) -> u64 {
        u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
    }

    pub fn list_fd(
        dir: &OwnedFd,
        buf: &mut Buf,
        want: Want,
        mut f: impl FnMut(&[u8], bool, u64, u64),
    ) -> io::Result<()> {
        let fd = dir.as_raw_fd();
        let times = match want {
            Want::Times => ATTR_CMN_MODTIME,
            _ => 0,
        };
        let mut al = AttrList {
            bitmapcount: 5,
            reserved: 0,
            commonattr: ATTR_CMN_RETURNED_ATTRS
                | ATTR_CMN_NAME
                | ATTR_CMN_ERROR
                | ATTR_CMN_OBJTYPE
                | times,
            volattr: 0,
            dirattr: 0,
            fileattr: ATTR_FILE_ALLOCSIZE,
            forkattr: 0,
        };
        let cap = buf.0.len() * 8;
        loop {
            let n =
                unsafe { getattrlistbulk(fd, &mut al, buf.0.as_mut_ptr() as *mut c_void, cap, 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if n == 0 {
                return Ok(());
            }
            let b: &[u8] = unsafe { std::slice::from_raw_parts(buf.0.as_ptr() as *const u8, cap) };
            let mut p = 0usize;
            for _ in 0..n {
                let base = p;
                let len = rd_u32(b, base) as usize;
                if len == 0 {
                    break;
                }
                p = base + len;
                let mut q = base + 4;
                let ret_common = rd_u32(b, q);
                let ret_file = rd_u32(b, q + 12);
                q += 20; // attribute_set_t
                if ret_common & ATTR_CMN_ERROR != 0 {
                    let err = rd_u32(b, q);
                    q += 4;
                    if err != 0 {
                        continue;
                    }
                }
                let mut name: &[u8] = &[];
                if ret_common & ATTR_CMN_NAME != 0 {
                    let off = rd_i32(b, q) as isize;
                    let nlen = rd_u32(b, q + 4) as usize; // includes trailing NUL
                    let start = (q as isize + off) as usize;
                    name = &b[start..start + nlen.saturating_sub(1)];
                    q += 8;
                }
                let mut objtype = 0;
                if ret_common & ATTR_CMN_OBJTYPE != 0 {
                    objtype = rd_u32(b, q);
                    q += 4;
                }
                let mut mtime = 0;
                if ret_common & ATTR_CMN_MODTIME != 0 {
                    mtime = rd_u64(b, q); // a timespec: seconds, then nanoseconds
                    q += 16;
                }
                let alloc = if ret_file & ATTR_FILE_ALLOCSIZE != 0 {
                    rd_u64(b, q)
                } else {
                    0
                };
                f(name, objtype == VDIR, alloc, mtime);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod lister {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    pub struct Buf;
    impl Buf {
        pub fn new() -> Self {
            Buf
        }
    }

    pub fn list_fd(
        dir: &OwnedFd,
        _buf: &mut Buf,
        want: Want,
        mut f: impl FnMut(&[u8], bool, u64, u64),
    ) -> io::Result<()> {
        for e in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
            let Ok(e) = e else { continue };
            let Ok(ft) = e.file_type() else { continue };
            let is_dir = ft.is_dir();
            let (alloc, mtime) = match want {
                Want::Names => (0, 0),
                _ if is_dir => (0, 0),
                _ => e
                    .metadata()
                    .map(|m| (m.blocks() * 512, m.mtime() as u64))
                    .unwrap_or((0, 0)),
            };
            f(e.file_name().as_bytes(), is_dir, alloc, mtime);
        }
        Ok(())
    }
}

// ───────────────────────────── the walker ─────────────────────────────

struct Found {
    id: usize,
    bytes: AtomicU64,
    pending: AtomicUsize,
}

/// Where a directory is: a name relative to an open parent dir (or an absolute path).
pub struct Loc {
    parent: Option<Arc<OwnedFd>>,
    name: CString,
}

impl Loc {
    fn root(p: &Path) -> Loc {
        Loc {
            parent: None,
            name: CString::new(p.as_os_str().as_bytes()).unwrap_or_default(),
        }
    }
    fn child(parent: &Arc<OwnedFd>, name: &[u8]) -> Loc {
        Loc {
            parent: Some(parent.clone()),
            name: CString::new(name).unwrap_or_default(),
        }
    }
}

/// A folder to delete: its name in an open directory. Everything that deletes goes through
/// this open directory, so swapping a folder on the way there cannot redirect it.
#[derive(Clone)]
struct Doomed {
    dir: Arc<OwnedFd>,
    name: CString,
    /// where it is, for messages
    path: PathBuf,
}

impl Doomed {
    /// A folder that is deleted where it is.
    fn at(path: &Path) -> io::Result<Doomed> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::other("not deletable"));
        };
        Ok(Doomed {
            dir: Arc::new(open_dir(&Loc::root(parent))?),
            name: CString::new(name.as_bytes())?,
            path: path.to_path_buf(),
        })
    }
    fn loc(&self) -> Loc {
        Loc::child(&self.dir, self.name.as_bytes())
    }
}

enum Job {
    Scan(PathBuf, Loc),
    /// Only see whether a file in this directory was changed lately.
    Look(PathBuf, Loc),
    Size(Arc<Found>, Loc),
    Remove(Arc<RmNode>),
    /// First pass of the reaper: unlink only the big files below this directory.
    Big(usize, Loc),
}

/// One directory being deleted. It is removed (rmdir) once all of its children are gone.
struct RmNode {
    /// fd of the directory that contains this one, and this one's name in it.
    parent_fd: Arc<OwnedFd>,
    name: CString,
    /// children still being deleted + 1 for "my own files are not unlinked yet"
    pending: AtomicUsize,
    up: Option<Arc<RmNode>>,
    tree: Arc<RmTree>,
}

struct RmTree {
    id: usize,
    error: Mutex<Option<String>>,
    how: RmMode,
}

#[derive(Clone, Copy)]
struct RmMode {
    /// Something already being gone is fine (trash: another purgeon may be helping).
    gone_ok: bool,
    /// Report the bytes of the files that were deleted (`Event::Freed`).
    count: bool,
}

impl RmTree {
    fn fail(&self, what: &[u8], e: io::Error) {
        if self.how.gone_ok && e.kind() == io::ErrorKind::NotFound {
            return;
        }
        self.error
            .lock()
            .unwrap()
            .get_or_insert_with(|| format!("{}: {e}", String::from_utf8_lossy(what)));
    }
}

extern "C" {
    fn unlinkat(fd: c_int, path: *const c_char, flags: c_int) -> c_int;
}
#[cfg(target_os = "macos")]
const AT_REMOVEDIR: c_int = 0x80;
#[cfg(not(target_os = "macos"))]
const AT_REMOVEDIR: c_int = 0x200;

fn unlink_at(fd: &OwnedFd, name: &CStr, flags: c_int) -> io::Result<()> {
    #[cfg(test)]
    let _now = tests::Unlinking::start();
    if unsafe { unlinkat(fd.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

enum Event {
    /// A folder was found: id, path, size-cache signature. Its size follows.
    Found(usize, PathBuf, u64),
    /// Size of a found folder (from the walker; `start_scan` turns it into `Known`).
    Sized(usize, u64),
    /// Everything about a found folder: id, path, signature, bytes, project mtime.
    Known(usize, PathBuf, u64, u64, Option<u64>),
    /// A folder with a `.git` in it (only with `Opts::worktrees`).
    Repo(PathBuf),
    /// A folder that may not be opened (only with `Opts::worktrees`).
    Closed,
    /// The newest file in this folder, when it was changed lately (see `Opts::recent`).
    Changed(PathBuf, u64),
    /// A git worktree was found. `Known` and `Checked` follow.
    Worktree(usize, worktree::Worktree),
    /// Whether deleting this worktree would lose work.
    Checked(usize, worktree::Work),
    /// How this scan was done: "incremental" (change journal), "full" or "off".
    Index(&'static str),
    ScanDone(Duration),
    Key(Vec<u8>),
    /// Files of this size were just deleted from folder id.
    Freed(usize, u64),
    /// The folder is gone and its space is free, or why not.
    Deleted(usize, Result<(), String>),
    /// The folder is gone; its space is being freed in the background.
    Pending(usize),
}

struct Shared {
    queue: Mutex<VecDeque<Job>>,
    cv: Condvar,
    outstanding: AtomicUsize,
    idle: AtomicUsize,
    next_id: AtomicUsize,
    tx: Sender<Event>,
    opts: Arc<Opts>,
    /// Folders already reported by an incremental scan: the walker skips them.
    known: HashSet<PathBuf>,
    /// per folder that is being deleted (by id): the turns of its disk
    turns: Vec<Arc<Turns>>,
    /// report files changed since then
    changed_since: Option<u64>,
}

impl Shared {
    fn push(&self, job: Job) {
        self.outstanding.fetch_add(1, SeqCst);
        self.queue.lock().unwrap().push_back(job);
        self.cv.notify_one();
    }

    fn finish_one(&self) {
        if self.outstanding.fetch_sub(1, SeqCst) == 1 {
            let _g = self.queue.lock().unwrap();
            self.cv.notify_all();
        }
    }

    /// New work goes on the worker's private stack (no locking);
    /// it is shared only when some other worker is idle.
    fn spawn(&self, job: Job, local: &mut Vec<Job>) {
        self.outstanding.fetch_add(1, SeqCst);
        local.push(job);
    }

    /// Give away the oldest half of the local stack (the biggest subtrees) if anyone is starving.
    fn share(&self, local: &mut Vec<Job>) {
        if local.len() > 1 && self.idle.load(Relaxed) > 0 {
            let n = local.len() / 2;
            let mut q = self.queue.lock().unwrap();
            q.extend(local.drain(..n));
            drop(q);
            self.cv.notify_all();
        }
    }
}

fn worker(sh: Arc<Shared>) {
    let mut buf = lister::Buf::new();
    let mut local: Vec<Job> = Vec::new();
    loop {
        let job = match local.pop() {
            Some(j) => j,
            None => {
                let mut q = sh.queue.lock().unwrap();
                loop {
                    if let Some(j) = q.pop_back() {
                        break j;
                    }
                    if sh.outstanding.load(SeqCst) == 0 {
                        return;
                    }
                    sh.idle.fetch_add(1, SeqCst);
                    q = sh.cv.wait(q).unwrap();
                    sh.idle.fetch_sub(1, SeqCst);
                }
            }
        };
        match job {
            Job::Scan(dir, loc) => scan(&sh, &dir, loc, &mut buf, &mut local),
            Job::Look(dir, loc) => {
                let mut newest = 0;
                if let Ok(fd) = open_dir(&loc) {
                    let _ = lister::list_fd(&fd, &mut buf, Want::Times, |name, is_dir, _, t| {
                        newest = newest.max(file_time(name, is_dir, t));
                    });
                }
                report_change(&sh, &dir, newest);
            }
            Job::Size(found, loc) => size(&sh, found, loc, &mut buf, &mut local),
            Job::Remove(node) => {
                let _turn = sh.turns[node.tree.id].take();
                remove(&sh, node, &mut buf, &mut local)
            }
            Job::Big(id, loc) => {
                let _turn = sh.turns[id].take();
                remove_big(&sh, id, loc, &mut buf, &mut local)
            }
        }
        sh.finish_one();
        sh.share(&mut local);
    }
}

/// When an entry says that somebody worked here. Finder writes a .DS_Store just for looking.
fn file_time(name: &[u8], is_dir: bool, mtime: u64) -> u64 {
    match is_dir || name == b".DS_Store" {
        true => 0,
        false => mtime,
    }
}

fn report_change(sh: &Shared, dir: &Path, newest: u64) {
    if sh.changed_since.is_some_and(|since| newest >= since) {
        let _ = sh.tx.send(Event::Changed(dir.to_path_buf(), newest));
    }
}

fn scan(sh: &Shared, dir: &Path, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let o = &sh.opts;
    let fd = match open_dir(&loc) {
        Ok(fd) => fd,
        Err(e) => {
            if o.worktrees && e.kind() == io::ErrorKind::PermissionDenied {
                let _ = sh.tx.send(Event::Closed);
            }
            return;
        }
    };
    drop(loc);
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut repo = false;
    let mut newest = 0;
    let want = match sh.changed_since {
        Some(_) => Want::Times,
        None => Want::Names,
    };
    let _ = lister::list_fd(&fd, buf, want, |name, is_dir, _, t| {
        repo |= name == b".git";
        newest = newest.max(file_time(name, is_dir, t));
        if is_dir {
            names.push(name.to_vec());
        }
    });
    report_change(sh, dir, newest);
    if repo && o.worktrees {
        let _ = sh.tx.send(Event::Repo(dir.to_path_buf()));
    }
    // Classified after the listing: rules may have to look at the disk.
    let mut subdirs: Vec<Vec<u8>> = Vec::new();
    let mut hits: Vec<Vec<u8>> = Vec::new();
    for name in names {
        match classify(o, dir, &name) {
            Class::Skip => {}
            Class::Found => hits.push(name),
            Class::Enter => subdirs.push(name),
        }
    }
    if hits.is_empty() && subdirs.is_empty() {
        return;
    }
    let fd = Arc::new(fd);
    for name in hits {
        let path = dir.join(OsStr::from_bytes(&name));
        if !sh.known.is_empty() && sh.known.contains(&path) {
            continue; // reported by the incremental scan already
        }
        let id = sh.next_id.fetch_add(1, SeqCst);
        let found = Arc::new(Found {
            id,
            bytes: AtomicU64::new(0),
            pending: AtomicUsize::new(1),
        });
        let sig = if o.no_size {
            0
        } else {
            cache::signature(&path)
        };
        let cached = o
            .cache
            .get(&path)
            .filter(|(s, _)| *s == sig && sig != 0)
            .map(|c| c.1);
        let _ = sh.tx.send(Event::Found(id, path, sig));
        if o.no_size {
            let _ = sh.tx.send(Event::Sized(id, 0));
        } else if let Some(bytes) = cached {
            let _ = sh.tx.send(Event::Sized(id, bytes));
        } else {
            sh.push(Job::Size(found, Loc::child(&fd, &name)));
        }
    }
    for name in subdirs {
        sh.spawn(
            Job::Scan(dir.join(OsStr::from_bytes(&name)), Loc::child(&fd, &name)),
            local,
        );
    }
}

#[derive(PartialEq)]
enum Class {
    /// neither reported nor entered
    Skip,
    /// a TARGET whose rules hold: reported, never entered
    Found,
    /// a normal folder: searched
    Enter,
}

/// What a scan does with directory `name` inside `parent`. The walker and the incremental
/// planner both ask this, so they cannot disagree. Every option used here must be part of
/// `index::fingerprint`.
fn classify(o: &Opts, parent: &Path, name: &[u8]) -> Class {
    if name == trash::MARK.as_bytes() || o.excludes.iter().any(|e| e == name) {
        return Class::Skip;
    }
    // A target whose rules fail is just a normal folder (npkill R21). So is a git checkout
    // that happens to be named like one: it is somebody's work, not the output of a build.
    if let Some(t) = o.targets.iter().find(|t| t.name == name) {
        let dir = parent.join(OsStr::from_bytes(name));
        if t.matches(&dir) && !is_checkout(&dir) {
            return Class::Found;
        }
    }
    let skip = (o.exclude_hidden && name.first() == Some(&b'.'))
        || o.ignored.iter().any(|e| e == name)
        || (!o.include_sensitive && sensitive_dir(o, parent, name));
    match skip {
        true => Class::Skip,
        false => Class::Enter,
    }
}

/// A git repository, worktree or submodule: a folder with a `.git` in it.
fn is_checkout(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(".git")).is_ok()
}

/// Would a full scan get into `dir`?
fn searched(o: &Opts, dir: &Path) -> bool {
    let Ok(rel) = dir.strip_prefix(&o.root) else {
        return false;
    };
    let mut at = o.root.clone();
    rel.iter().all(|name| {
        let enter = classify(o, &at, name.as_bytes()) == Class::Enter;
        at.push(name);
        enter
    })
}

fn size(sh: &Shared, found: Arc<Found>, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let mut sum = 0u64;
    let mut subdirs: Vec<Vec<u8>> = Vec::new();
    if let Ok(fd) = open_dir(&loc) {
        drop(loc);
        let _ = lister::list_fd(&fd, buf, Want::Sizes, |name, is_dir, alloc, _| {
            if is_dir {
                subdirs.push(name.to_vec());
            } else {
                sum += alloc;
            }
        });
        found.bytes.fetch_add(sum, Relaxed);
        if !subdirs.is_empty() {
            let fd = Arc::new(fd);
            found.pending.fetch_add(subdirs.len(), SeqCst);
            for name in subdirs {
                sh.spawn(Job::Size(found.clone(), Loc::child(&fd, &name)), local);
            }
        }
    }
    if found.pending.fetch_sub(1, SeqCst) == 1 {
        let _ = sh.tx.send(Event::Sized(found.id, found.bytes.load(SeqCst)));
    }
}

/// Files at least this big go first when the trash is emptied.
const BIG_FILE: u64 = 256 * 1024;

/// Unlink the big files of one directory and queue its subdirectories. In real installs
/// half of the bytes sit in well under 1 % of the files, so this gives most of the space
/// back long before every small file is unlinked. Errors are left to the full pass.
/// Same safety as `remove`: opened with O_NOFOLLOW relative to the parent, links not followed.
fn remove_big(sh: &Shared, id: usize, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let Ok(fd) = open_dir(&loc) else {
        return;
    };
    drop(loc);
    let mut big: Vec<(CString, u64)> = Vec::new();
    let mut dirs: Vec<Vec<u8>> = Vec::new();
    let _ = lister::list_fd(&fd, buf, Want::Sizes, |name, is_dir, alloc, _| {
        if is_dir {
            dirs.push(name.to_vec());
        } else if alloc >= BIG_FILE {
            big.extend(CString::new(name).map(|c| (c, alloc)));
        }
    });
    for (f, bytes) in &big {
        if unlink_at(&fd, f, 0).is_ok() {
            let _ = sh.tx.send(Event::Freed(id, *bytes));
        }
    }
    if !dirs.is_empty() {
        let fd = Arc::new(fd);
        for d in dirs {
            sh.spawn(Job::Big(id, Loc::child(&fd, &d)), local);
        }
    }
}

/// Delete one directory: unlink its files, queue its subdirectories, rmdir when they are done.
/// Opening uses O_NOFOLLOW relative to the parent fd, and symlinks are unlinked, never followed.
fn remove(sh: &Shared, node: Arc<RmNode>, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let loc = Loc {
        parent: Some(node.parent_fd.clone()),
        name: node.name.clone(),
    };
    match open_dir(&loc) {
        Err(e) => node.tree.fail(node.name.as_bytes(), e),
        Ok(fd) => {
            let count = node.tree.how.count;
            let mut files: Vec<(CString, u64)> = Vec::new();
            let mut dirs: Vec<CString> = Vec::new();
            let want = if count { Want::Sizes } else { Want::Names };
            if let Err(e) = lister::list_fd(&fd, buf, want, |name, is_dir, alloc, _| {
                if let Ok(c) = CString::new(name) {
                    if is_dir {
                        dirs.push(c)
                    } else {
                        files.push((c, alloc))
                    }
                }
            }) {
                node.tree.fail(node.name.as_bytes(), e);
            }
            let mut freed = 0;
            for (f, bytes) in &files {
                match unlink_at(&fd, f, 0) {
                    Ok(()) => freed += bytes,
                    Err(e) => node.tree.fail(f.as_bytes(), e),
                }
            }
            if count && freed > 0 {
                let _ = sh.tx.send(Event::Freed(node.tree.id, freed));
            }
            if !dirs.is_empty() {
                let fd = Arc::new(fd);
                node.pending.fetch_add(dirs.len(), SeqCst);
                for d in dirs {
                    let child = Arc::new(RmNode {
                        parent_fd: fd.clone(),
                        name: d,
                        pending: AtomicUsize::new(1),
                        up: Some(node.clone()),
                        tree: node.tree.clone(),
                    });
                    sh.spawn(Job::Remove(child), local);
                }
            }
        }
    }
    rm_finish(sh, node);
}

fn rm_finish(sh: &Shared, node: Arc<RmNode>) {
    let mut node = node;
    loop {
        if node.pending.fetch_sub(1, SeqCst) != 1 {
            return;
        }
        if let Err(e) = unlink_at(&node.parent_fd, &node.name, AT_REMOVEDIR) {
            node.tree.fail(node.name.as_bytes(), e);
        }
        match &node.up {
            Some(up) => {
                let up = up.clone();
                node = up;
            }
            None => {
                let err = node.tree.error.lock().unwrap().take();
                let _ = sh
                    .tx
                    .send(Event::Deleted(node.tree.id, err.map_or(Ok(()), Err)));
                return;
            }
        }
    }
}

enum Start {
    /// Search below this directory for TARGET folders.
    Scan(PathBuf),
    /// Just measure these folders (ids = their index).
    Measure(Vec<PathBuf>),
    /// Delete these folders, all at once (ids = their index).
    Remove(Vec<Doomed>, RmMode),
    /// Unlink only the big files below these folders (the reaper's first pass).
    RemoveBig(Vec<Doomed>),
    /// Report what the change journal says is unchanged, and walk only what changed.
    Incremental(index::Plan),
}

/// Report a found folder (or queue its measurement), as `scan` does for a new hit.
fn report_hit(sh: &Shared, path: PathBuf, use_cache: bool) {
    let id = sh.next_id.fetch_add(1, SeqCst);
    let sig = cache::signature(&path);
    let cached = use_cache
        .then(|| sh.opts.cache.get(&path))
        .flatten()
        .filter(|(s, _)| *s == sig && sig != 0)
        .map(|c| c.1);
    let loc = Loc::root(&path);
    let _ = sh.tx.send(Event::Found(id, path, sig));
    match cached {
        Some(bytes) => {
            let _ = sh.tx.send(Event::Sized(id, bytes));
        }
        None => sh.push(Job::Size(
            Arc::new(Found {
                id,
                bytes: AtomicU64::new(0),
                pending: AtomicUsize::new(1),
            }),
            loc,
        )),
    }
}

/// Default number of threads that delete on one disk (`-j` overrides it). unlink(2) mostly
/// waits on the file system, so on Linux more threads than CPUs keep it busy. macOS
/// serializes much of it, and more threads only fight over kernel locks (see README).
const DELETE_THREADS: usize = if cfg!(target_os = "macos") { 4 } else { 16 };

impl Opts {
    /// How many threads may delete on one disk at the same time.
    fn delete_threads(&self) -> usize {
        match self.threads_set {
            true => self.threads,
            false => DELETE_THREADS,
        }
    }
}

/// The turns of every disk that something was deleted on, by device number.
static DISKS: Mutex<BTreeMap<u64, Arc<Turns>>> = Mutex::new(BTreeMap::new());

/// Every running delete on one disk takes turns, one per directory. In the TUI each keypress
/// starts a delete with its own workers; without a common limit 24 folders deleted one by
/// one meant 384 threads in unlink(2), more than 10x slower than one delete of all 24.
/// Each disk has its own turns, so a slow or hanging one does not hold up the others.
struct Turns {
    limit: usize,
    taken: Mutex<usize>,
    cv: Condvar,
}

/// A turn, given back when dropped.
struct Turn<'a>(&'a Turns);

impl Turns {
    fn new(limit: usize) -> Turns {
        Turns {
            limit,
            taken: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    /// The turns of the disk that the open directory `dir` is on. The first delete there
    /// sets the limit, which is the same for the whole process (`Opts::delete_threads`).
    fn on_disk_of(dir: &OwnedFd, limit: usize) -> Arc<Turns> {
        let dev = device(dir).unwrap_or(0); // unknown disks share one
        let mut disks = DISKS.lock().unwrap();
        disks
            .entry(dev)
            .or_insert_with(|| Arc::new(Turns::new(limit)))
            .clone()
    }

    /// Wait until fewer than `limit` turns are taken, by anyone, and take one.
    fn take(&self) -> Turn<'_> {
        let mut taken = self.taken.lock().unwrap();
        while *taken >= self.limit {
            taken = self.cv.wait(taken).unwrap();
        }
        *taken += 1;
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.taken.lock().unwrap() -= 1;
        self.0.cv.notify_one();
    }
}

fn start_search(opts: Arc<Opts>, tx: Sender<Event>, start: Start) {
    let (threads, turns) = match &start {
        Start::Remove(list, _) | Start::RemoveBig(list) => {
            let n = opts.delete_threads();
            let turns = list.iter().map(|d| Turns::on_disk_of(&d.dir, n));
            (n, turns.collect())
        }
        _ => (opts.threads, Vec::new()),
    };
    let known: HashSet<PathBuf> = match &start {
        Start::Incremental(p) => p
            .known
            .iter()
            .map(|k| k.0.clone())
            .chain(p.resize.iter().cloned())
            .chain(p.new_hits.iter().cloned())
            .collect(),
        _ => HashSet::new(),
    };
    let sh = Arc::new(Shared {
        queue: Mutex::new(VecDeque::new()),
        cv: Condvar::new(),
        outstanding: AtomicUsize::new(0),
        idle: AtomicUsize::new(0),
        next_id: AtomicUsize::new(0),
        tx: tx.clone(),
        opts: opts.clone(),
        known,
        turns,
        changed_since: opts.recent.map(|secs| now_secs().saturating_sub(secs)),
    });
    match start {
        Start::Incremental(plan) => {
            for (path, e) in plan.known {
                let id = sh.next_id.fetch_add(1, SeqCst);
                let _ = tx.send(Event::Found(id, path.clone(), e.sig));
                let _ = tx.send(Event::Known(id, path, e.sig, e.bytes, e.mtime));
            }
            // Something changed inside these: measure again, never from the size cache.
            for path in plan.resize {
                report_hit(&sh, path, false);
            }
            for path in plan.new_hits {
                report_hit(&sh, path, true);
            }
            for dir in plan.deep {
                let loc = Loc::root(&dir);
                sh.push(Job::Scan(dir, loc));
            }
            for dir in plan.look {
                let loc = Loc::root(&dir);
                sh.push(Job::Look(dir, loc));
            }
        }
        Start::Scan(root) => {
            let loc = Loc::root(&root);
            sh.push(Job::Scan(root, loc))
        }
        Start::Remove(list, how) => {
            for (id, d) in list.into_iter().enumerate() {
                let node = Arc::new(RmNode {
                    parent_fd: d.dir,
                    name: d.name,
                    pending: AtomicUsize::new(1),
                    up: None,
                    tree: Arc::new(RmTree {
                        id,
                        error: Mutex::new(None),
                        how,
                    }),
                });
                sh.push(Job::Remove(node));
            }
        }
        Start::RemoveBig(list) => {
            for (id, d) in list.iter().enumerate() {
                sh.push(Job::Big(id, d.loc()));
            }
        }
        Start::Measure(paths) => {
            sh.next_id.store(paths.len(), SeqCst);
            for (id, path) in paths.into_iter().enumerate() {
                let found = Arc::new(Found {
                    id,
                    bytes: AtomicU64::new(0),
                    pending: AtomicUsize::new(1),
                });
                sh.push(Job::Size(found, Loc::root(&path)));
            }
        }
    }
    let t0 = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let sh = sh.clone();
            thread::spawn(move || worker(sh))
        })
        .collect();
    thread::spawn(move || {
        for h in handles {
            let _ = h.join();
        }
        let _ = tx.send(Event::ScanDone(t0.elapsed()));
    });
}

/// Search `opts.root` for TARGET folders. Uses the change journal when an index from an
/// earlier run is valid (macOS), and writes a fresh index when the search is done.
/// Sends `Index` first, then `Found` + `Known` per folder (never `Sized`), then `ScanDone`.
/// With `Opts::recent`, `Known` comes again for a project that turns out to be younger.
fn start_scan(opts: Arc<Opts>, tx: Sender<Event>) {
    let t0 = Instant::now(); // reading the journal is part of the scan
    thread::spawn(move || {
        // Captured before the walk: whatever changes from here on is replayed next time.
        let stamp = index::enabled(&opts)
            .then(|| index::stamp(&opts.root))
            .flatten();
        let plan = stamp.as_ref().and_then(|st| index::plan(&opts, st));
        let _ = tx.send(Event::Index(match (&stamp, &plan) {
            (None, _) => "off",
            (Some(_), None) => "full",
            (Some(_), Some(_)) => "incremental",
        }));
        let (itx, irx) = channel();
        let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
        let (start, walked) = match plan {
            Some((mut p, walked)) => {
                repos.append(&mut p.repos);
                (Start::Incremental(p), walked)
            }
            None => (Start::Scan(opts.root.clone()), now_secs()),
        };
        let mut next_id = 0;
        start_search(opts.clone(), itx, start);
        let mut pending: HashMap<usize, (PathBuf, u64)> = HashMap::new();
        let mut done: Vec<(PathBuf, u64, u64, Option<u64>)> = Vec::new();
        let mut ids: Vec<usize> = Vec::new(); // of `done`
        let mut changed: BTreeMap<PathBuf, u64> = BTreeMap::new();
        for ev in irx {
            match ev {
                Event::Changed(dir, newest) => {
                    changed.insert(dir, newest);
                }
                Event::Repo(dir) => {
                    repos.insert(dir);
                }
                Event::Found(id, p, sig) => {
                    next_id = next_id.max(id + 1);
                    pending.insert(id, (p.clone(), sig));
                    let _ = tx.send(Event::Found(id, p, sig));
                }
                Event::Sized(id, bytes) => {
                    if let Some((p, sig)) = pending.remove(&id) {
                        let m = project_mtime(&p);
                        done.push((p.clone(), sig, bytes, m));
                        ids.push(id);
                        let _ = tx.send(Event::Known(id, p, sig, bytes, m));
                    }
                }
                Event::Known(id, p, sig, bytes, m) => {
                    pending.remove(&id);
                    done.push((p.clone(), sig, bytes, m));
                    ids.push(id);
                    let _ = tx.send(Event::Known(id, p, sig, bytes, m));
                }
                Event::ScanDone(_) => {
                    // Written before ScanDone is passed on: the caller may exit right after.
                    repos.retain(|d| fs::symlink_metadata(d.join(".git")).is_ok());
                    if let Some(st) = &stamp {
                        index::save(&opts, st, walked, &done, &repos, &changed);
                    }
                    let mut ages = Ages::new(changed);
                    if opts.recent.is_some() {
                        for (id, (p, sig, bytes, m)) in ids.into_iter().zip(done) {
                            let real = p.parent().map_or(m, |dir| ages.of(dir, m));
                            if real != m {
                                let _ = tx.send(Event::Known(id, p, sig, bytes, real));
                            }
                        }
                    }
                    if opts.worktrees {
                        worktree::report(&opts, &repos, &mut ages, next_id, &tx);
                    }
                    let _ = tx.send(Event::ScanDone(t0.elapsed()));
                    break;
                }
                other => {
                    let _ = tx.send(other);
                }
            }
        }
    });
}

// ───────────────────────────── deletion ─────────────────────────────

/// Set when the user wants to leave (Ctrl-C, closed terminal, `q` in the TUI): stop
/// waiting and hand what is in the trash over to the background reaper.
static LEAVE: AtomicBool = AtomicBool::new(false);

/// Ctrl-C / SIGTERM / SIGHUP set `LEAVE`. A second Ctrl-C ends the program right away. The
/// others may arrive twice for one event (from the group and from a parent that passes them
/// on), so repeats do not interrupt the handover.
fn leave_on_signals() {
    extern "C" {
        fn signal(sig: c_int, handler: usize) -> usize;
    }
    const SIG_DFL: usize = 0;
    const SIG_IGN: usize = 1;
    const SIGINT: c_int = 2;
    extern "C" fn on_signal(sig: c_int) {
        LEAVE.store(true, SeqCst);
        if sig == SIGINT {
            unsafe { signal(sig, SIG_DFL) };
        }
    }
    for sig in [1, SIGINT, 15] {
        let h: extern "C" fn(c_int) = on_signal;
        unsafe {
            if signal(sig, h as usize) == SIG_IGN {
                signal(sig, SIG_IGN); // e.g. started with nohup
            }
        }
    }
}

#[derive(PartialEq)]
enum Ended {
    Finished,
    /// The user left first: some of it is not done.
    UserLeft,
}

/// Run a removal to its end, passing on every event. With `can_leave` it stops when the
/// user leaves, and does not even start when they already have.
fn run_removal(
    opts: &Arc<Opts>,
    start: Start,
    can_leave: bool,
    mut on: impl FnMut(Event),
) -> Ended {
    let left = || can_leave && LEAVE.load(SeqCst);
    if left() {
        return Ended::UserLeft;
    }
    let (tx, rx) = channel();
    start_search(opts.clone(), tx, start);
    loop {
        if left() {
            return Ended::UserLeft;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Event::ScanDone(_)) | Err(RecvTimeoutError::Disconnected) => return Ended::Finished,
            Ok(ev) => on(ev),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Why a folder may be deleted, and so what must still hold right before it goes.
#[derive(Clone, Debug, PartialEq)]
enum Grounds {
    /// a build folder: named like a TARGET whose rules hold, and not a git checkout
    Target,
    /// `delete --force`: any real directory
    AnyDir,
    /// A linked git worktree. `agreed`: the unsaved work that the user was told about, and
    /// agreed to lose. Any other unsaved work keeps it.
    Worktree { agreed: Option<String> },
}

/// A folder to delete. It carries its own grounds, so no caller can forget to check it.
#[derive(Clone, Debug, PartialEq)]
struct Request {
    path: PathBuf,
    grounds: Grounds,
}

/// Delete the folders of `requests`. Each folder is first renamed into a trash folder on the same
/// filesystem: all or nothing, so a project never ends up with half a folder. Then its
/// space is freed, here (reporting progress) or by a detached background process
/// (`--background`, or when the user leaves). Folders that cannot be moved are deleted
/// in place. `on` gets any number of `Freed`, then one `Deleted` or `Pending` per request.
///
/// `stop_in_place`: Ctrl-C also stops deletes in place, which nothing can take over. (In the
/// TUI, `q` waits for them instead.)
fn delete_paths(
    opts: &Arc<Opts>,
    requests: &[Request],
    stop_in_place: bool,
    on: &mut dyn FnMut(Event),
) {
    let mut in_place: Vec<usize> = Vec::new();
    let mut in_place_trees: HashMap<usize, worktree::Worktree> = HashMap::new();
    let mut ids: Vec<usize> = Vec::new();
    let mut entries: Vec<Doomed> = Vec::new();
    let mut batches: Vec<trash::Batch> = Vec::new();
    for (i, r) in requests.iter().enumerate() {
        let p = &r.path;
        // Results may come from an index or a scan that ran a while ago (TUI): check each
        // folder again right before it goes.
        let checked = match LEAVE.load(SeqCst) {
            true => Err("interrupted, not deleted".to_string()),
            false => check_deletable(opts, r).map_err(|e| e.changed()),
        };
        let tree = match checked {
            Ok(tree) => tree,
            Err(why) => {
                on(Event::Deleted(i, Err(format!("{}: {why}", p.display()))));
                continue;
            }
        };
        match trash::move_in(p, &mut batches) {
            Ok(entry) => {
                ids.push(i);
                entries.push(entry);
                tree.iter().for_each(worktree::forget);
            }
            Err(_) => {
                in_place.push(i);
                in_place_trees.extend(tree.map(|w| (i, w)));
            }
        }
    }
    let trash_dirs: Vec<PathBuf> = batches.iter().map(|b| b.trash.clone()).collect();
    let mut open: BTreeSet<usize> = ids.iter().copied().collect();
    let mut hand_over = opts.background;
    if !hand_over {
        let ended = trash::free(opts, &entries, true, |ev| match ev {
            Event::Freed(k, b) => on(Event::Freed(ids[k], b)),
            Event::Deleted(k, r) => {
                open.remove(&ids[k]);
                let r = r.map_err(|e| {
                    format!(
                        "{}: moved to {}, but its space could not be freed: {e}",
                        requests[ids[k]].path.display(),
                        entries[k].path.display()
                    )
                });
                on(Event::Deleted(ids[k], r));
            }
            _ => {}
        });
        hand_over = ended == Ended::UserLeft;
    }
    drop(batches); // releases the locks, so a background reaper may take the entries
    if hand_over && !open.is_empty() {
        match trash::spawn_reaper(opts, &trash_dirs) {
            Ok(()) => open.iter().for_each(|&i| on(Event::Pending(i))),
            Err(e) => open.iter().for_each(|&i| {
                let why = format!(
                    "{}: moved to the trash, but the background process that frees its space \
                     could not start ({e}); the next purgeon run tries again",
                    requests[i].path.display()
                );
                on(Event::Deleted(i, Err(why)));
            }),
        }
    } else {
        trash_dirs.iter().for_each(|d| trash::tidy(d));
    }
    let mut slow: Vec<Doomed> = Vec::new();
    in_place.retain(|&i| match Doomed::at(&requests[i].path) {
        Ok(d) => {
            slow.push(d);
            true
        }
        Err(e) => {
            on(Event::Deleted(
                i,
                Err(format!("{}: {e}", requests[i].path.display())),
            ));
            false
        }
    });
    if in_place.is_empty() {
        return;
    }
    let mut open: BTreeSet<usize> = in_place.iter().copied().collect();
    let how = RmMode {
        gone_ok: false,
        count: true,
    };
    let start = Start::Remove(slow, how);
    let started = !(stop_in_place && LEAVE.load(SeqCst));
    run_removal(opts, start, stop_in_place, |ev| match ev {
        Event::Freed(k, b) => on(Event::Freed(in_place[k], b)),
        Event::Deleted(k, r) => {
            let i = in_place[k];
            open.remove(&i);
            in_place_trees
                .get(&i)
                .iter()
                .for_each(|w| worktree::forget(w));
            on(Event::Deleted(
                i,
                r.map_err(|e| format!("{}: {e}", requests[i].path.display())),
            ));
        }
        _ => {}
    });
    for i in open {
        let what = match started {
            true => "interrupted while deleting",
            false => "interrupted, not deleted",
        };
        let why = format!("{}: {what}", requests[i].path.display());
        on(Event::Deleted(i, Err(why)));
    }
}

/// Why a folder may not be deleted.
enum NotDeletable<'a> {
    Missing(io::Error),
    Symlink,
    NotDir,
    NotTarget,
    RulesFail(&'a Target),
    Checkout,
    /// a git worktree that must stay
    Kept(String),
}

impl NotDeletable<'_> {
    /// For the last check before deleting, of a folder that was fine earlier.
    fn changed(&self) -> String {
        match self {
            Self::NotTarget | Self::RulesFail(_) => "no longer looks like a build folder".into(),
            _ => self.to_string(),
        }
    }
}

impl std::fmt::Display for NotDeletable<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Missing(e) => write!(f, "cannot access: {e}"),
            Self::Symlink => write!(f, "is a symlink"),
            Self::NotDir => write!(f, "not a directory"),
            Self::NotTarget => write!(f, "not one of the targets"),
            Self::RulesFail(t) => {
                write!(
                    f,
                    "does not look like a build folder: needs {}",
                    t.describe()
                )
            }
            Self::Checkout => write!(f, "is a git checkout, not a build folder"),
            Self::Kept(why) => write!(f, "{why}"),
        }
    }
}

/// The one check of what may be deleted: a real directory (never a symlink) whose
/// grounds still hold. A worktree is returned, for git to be told that it is gone.
fn check_deletable<'a>(
    opts: &'a Arc<Opts>,
    r: &Request,
) -> Result<Option<worktree::Worktree>, NotDeletable<'a>> {
    let p = &r.path;
    let m = fs::symlink_metadata(p).map_err(NotDeletable::Missing)?;
    if m.file_type().is_symlink() {
        return Err(NotDeletable::Symlink);
    }
    if !m.is_dir() {
        return Err(NotDeletable::NotDir);
    }
    match &r.grounds {
        Grounds::AnyDir => Ok(None),
        Grounds::Worktree { agreed } => worktree::check(opts, p, agreed.as_deref())
            .map(Some)
            .map_err(NotDeletable::Kept),
        Grounds::Target => {
            let name = p.file_name().map(|n| n.as_bytes()).unwrap_or_default();
            match opts.targets.iter().find(|t| t.name == name) {
                None => Err(NotDeletable::NotTarget),
                Some(t) if !t.matches(p) => Err(NotDeletable::RulesFail(t)),
                Some(_) if is_checkout(p) => Err(NotDeletable::Checkout),
                Some(_) => Ok(None),
            }
        }
    }
}

/// Trash folders are named `.purgeon-trash` and hold a marker file of the same name.
/// The reaper only ever deletes entries of a folder that has both.
mod trash {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::process::CommandExt;

    pub const MARK: &str = ".purgeon-trash";
    static SEQ: AtomicUsize = AtomicUsize::new(0);

    extern "C" {
        fn setsid() -> c_int;
        fn flock(fd: c_int, op: c_int) -> c_int;
        fn mkdirat(fd: c_int, path: *const c_char, mode: flags::ModeT) -> c_int;
        fn renameat(from: c_int, a: *const c_char, to: c_int, b: *const c_char) -> c_int;
        fn fchmodat(fd: c_int, path: *const c_char, mode: flags::ModeT, flag: c_int) -> c_int;
    }
    const LOCK_EX: c_int = 2;
    const LOCK_NB: c_int = 4;
    const LOCK_UN: c_int = 8;

    /// 0 = fine, like most system calls.
    fn sys(result: c_int) -> io::Result<()> {
        match result {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn home_trash() -> Option<PathBuf> {
        cache::dir().map(|d| d.join(MARK))
    }

    const NOTE: &str = "purgeon: everything else in this folder is being deleted\n";
    /// Second line of the marker file when the reaper had to give up.
    const STUCK: &str = "stuck: ";

    /// A trash folder, held open. Only a real directory (not a symlink) named MARK that
    /// holds a regular marker file (not a symlink) is one; anything else is never touched.
    ///
    /// It is checked once, on the open directory, and everything after that happens
    /// relative to it: whoever swaps the path for something else changes nothing here.
    struct TrashDir {
        path: PathBuf,
        fd: Arc<OwnedFd>,
    }

    impl TrashDir {
        fn open(path: &Path) -> io::Result<TrashDir> {
            if path.file_name() != Some(OsStr::new(MARK)) {
                return Err(io::Error::other("not a trash folder"));
            }
            let t = TrashDir {
                path: path.to_path_buf(),
                fd: Arc::new(open_dir(&Loc::root(path))?),
            };
            t.marker(O_RDONLY)?;
            Ok(t)
        }

        /// Open `path` as a trash folder, making it one first if needed.
        fn ensure(path: &Path) -> io::Result<TrashDir> {
            fs::create_dir_all(path)?;
            let fd = open_dir(&Loc::root(path))?;
            // O_EXCL never follows or overwrites anything that is already there
            match open_file_at(&fd, &mark(), O_WRONLY | flags::O_CREAT | flags::O_EXCL) {
                Ok(mut f) => f.write_all(NOTE.as_bytes())?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            TrashDir::open(path)
        }

        /// The marker file, if it is a regular file.
        fn marker(&self, how: c_int) -> io::Result<fs::File> {
            let f = open_file_at(&self.fd, &mark(), how)?;
            if !f.metadata()?.is_file() {
                return Err(io::Error::other("not a trash folder"));
            }
            Ok(f)
        }

        fn note(&self) -> String {
            let mut s = String::new();
            if let Ok(mut f) = self.marker(O_RDONLY) {
                let _ = f.read_to_string(&mut s);
            }
            s
        }

        fn set_note(&self, note: &str) -> io::Result<()> {
            let mut f = self.marker(O_WRONLY)?;
            if f.metadata()?.nlink() != 1 {
                return Ok(()); // a hard link to some other file: not ours to change
            }
            f.set_len(0)?;
            f.write_all(note.as_bytes())
        }

        /// Everything in it but the marker and AppleDouble files: (name, is a directory).
        fn entries(&self) -> Vec<(CString, bool)> {
            self.list()
                .into_iter()
                .filter(|(n, _)| !n.as_bytes().starts_with(APPLE_DOUBLE))
                .collect()
        }

        fn list(&self) -> Vec<(CString, bool)> {
            let mut v = Vec::new();
            // Opened anew: listing a directory moves the position of its fd.
            if let Ok(fd) = open_dir(&Loc::child(&self.fd, b".")) {
                let mut buf = lister::Buf::new();
                let _ = lister::list_fd(&fd, &mut buf, Want::Names, |name, is_dir, _, _| {
                    if name != MARK.as_bytes() {
                        v.extend(CString::new(name).map(|n| (n, is_dir)));
                    }
                });
            }
            v
        }

        fn entry(&self, name: CString) -> Doomed {
            Doomed {
                path: self.path.join(OsStr::from_bytes(name.as_bytes())),
                dir: self.fd.clone(),
                name,
            }
        }
    }

    /// Where macOS keeps extended attributes on disks without them (exFAT, some network
    /// disks): file `x` gets a companion `._x`. Entries of a trash folder never start so.
    const APPLE_DOUBLE: &[u8] = b"._";

    fn mark() -> CString {
        CString::new(MARK).unwrap_or_default()
    }

    /// Trash folders outside the cache folder are remembered, one small file each, so a
    /// later run can finish them.
    fn registered(t: &Path) -> io::Result<PathBuf> {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for b in t.as_os_str().as_bytes() {
            h = (h ^ *b as u64).wrapping_mul(0x100_0000_01b3);
        }
        let dir = cache::dir().ok_or_else(|| io::Error::other("no cache folder"))?;
        Ok(dir.join("trashes").join(format!("{h:016x}")))
    }

    fn register(t: &Path) -> io::Result<()> {
        let f = registered(t)?;
        if fs::read(&f).is_ok_and(|b| b == t.as_os_str().as_bytes()) {
            return Ok(());
        }
        if let Some(d) = f.parent() {
            fs::create_dir_all(d)?;
        }
        fs::write(f, t.as_os_str().as_bytes())
    }

    fn unregister(t: &Path) {
        if let Ok(f) = registered(t) {
            let _ = fs::remove_file(f);
        }
    }

    /// Whoever empties an entry holds a lock on it; the system releases it if they die.
    /// `Err` = someone else has it.
    fn claim(d: &Doomed) -> Result<Option<OwnedFd>, ()> {
        let Ok(f) = open_dir(&d.loc()) else {
            return Ok(None); // cannot be opened, so nobody else holds it either
        };
        if unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
            return Err(());
        }
        Ok(Some(f))
    }

    /// The folder in a trash folder that holds everything one delete moved there. It is
    /// locked as a whole until this is dropped: one open file, however many folders.
    pub struct Batch {
        pub trash: PathBuf,
        path: PathBuf,
        dir: Arc<OwnedFd>,
    }

    impl Batch {
        fn new(trash: TrashDir) -> io::Result<Batch> {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let pid = std::process::id();
            let name = CString::new(format!("{pid}-{nanos}-{}", SEQ.fetch_add(1, SeqCst)))?;
            sys(unsafe { mkdirat(trash.fd.as_raw_fd(), name.as_ptr(), 0o700) })?;
            let entry = trash.entry(name);
            match claim(&entry) {
                Ok(Some(lock)) => Ok(Batch {
                    trash: trash.path,
                    path: entry.path,
                    dir: Arc::new(lock),
                }),
                _ => {
                    let _ = unlink_at(&entry.dir, &entry.name, AT_REMOVEDIR);
                    Err(io::Error::other("cannot lock the trash folder"))
                }
            }
        }
    }

    impl Drop for Batch {
        fn drop(&mut self) {
            let _ = fs::remove_dir(&self.path); // only works once it is empty
                                                // Threads that are still deleting share this fd, so closing ours is not enough.
            unsafe { flock(self.dir.as_raw_fd(), LOCK_UN) };
        }
    }

    /// A trash folder on the same filesystem as `p` (rename cannot cross filesystems):
    /// the one in purgeon's cache folder, or else one next to `p` (only if it can be
    /// remembered: a trash folder that nobody finishes would hide the space).
    fn dir_for(p: &Path) -> io::Result<TrashDir> {
        let parent = p.parent().ok_or_else(|| io::Error::other("no parent"))?;
        let dev = fs::symlink_metadata(parent)?.dev();
        if let Some(t) = home_trash() {
            if let Ok(t) = TrashDir::ensure(&t) {
                if device(&t.fd).ok() == Some(dev) {
                    return Ok(t);
                }
            }
        }
        let t = parent.join(MARK);
        register(&t)?;
        TrashDir::ensure(&t).inspect_err(|_| unregister(&t))
    }

    /// Rename `p` into a trash folder, in this delete's batch there. Returns where it is now.
    pub fn move_in(p: &Path, batches: &mut Vec<Batch>) -> io::Result<Doomed> {
        let from = CString::new(p.as_os_str().as_bytes())?;
        let t = dir_for(p)?;
        let path = t.path.clone();
        let b = match batches.iter().position(|b| b.trash == path) {
            Some(i) => i,
            None => match Batch::new(t) {
                Ok(b) => {
                    batches.push(b);
                    batches.len() - 1
                }
                Err(e) => {
                    tidy(&path);
                    return Err(e);
                }
            },
        };
        let b = &batches[b];
        let name = SEQ.fetch_add(1, SeqCst).to_string();
        let to = Doomed {
            path: b.path.join(&name),
            dir: b.dir.clone(),
            name: CString::new(name)?,
        };
        // rename(2) moves a symlink itself, never what it points to.
        let dir = to.dir.as_raw_fd();
        sys(unsafe { renameat(flags::AT_FDCWD, from.as_ptr(), dir, to.name.as_ptr()) })?;
        Ok(to)
    }

    /// Remove a trash folder next to a project once it is empty.
    pub fn tidy(d: &Path) {
        if Some(d) == home_trash().as_deref() {
            return;
        }
        let Ok(t) = TrashDir::open(d) else { return };
        if !t.entries().is_empty() {
            return;
        }
        unregister(d);
        let _ = unlink_at(&t.fd, &mark(), 0);
        for (name, is_dir) in t.list() {
            if !is_dir && name.as_bytes().starts_with(APPLE_DOUBLE) {
                let _ = unlink_at(&t.fd, &name, 0);
            }
        }
        if fs::remove_dir(d).is_err() && fs::symlink_metadata(d).is_ok() {
            // something was moved in just now: keep it a trash folder
            let _ = register(d);
            let _ = TrashDir::ensure(d);
        }
    }

    /// Delete `list` (entries of trash folders), big files first, unlocking read-only
    /// folders when needed. `on` gets `Freed` (with `count`) and one `Deleted` per entry.
    pub fn free(
        opts: &Arc<Opts>,
        list: &[Doomed],
        count: bool,
        mut on: impl FnMut(Event),
    ) -> Ended {
        let how = RmMode {
            gone_ok: true,
            count,
        };
        let mut open: Vec<(usize, String)> = (0..list.len()).map(|i| (i, String::new())).collect();
        for attempt in 0..3 {
            if open.is_empty() {
                return Ended::Finished;
            }
            let ids: Vec<usize> = open.iter().map(|o| o.0).collect();
            let todo: Vec<Doomed> = ids.iter().map(|&i| list[i].clone()).collect();
            if attempt > 0 {
                todo.iter().for_each(|d| unlock(&d.dir, &d.name));
            }
            let mut failed: Vec<(usize, String)> = Vec::new();
            let mut pass = |start| {
                run_removal(opts, start, true, |ev| match ev {
                    Event::Freed(k, b) if count => on(Event::Freed(ids[k], b)),
                    Event::Deleted(k, Ok(())) => on(Event::Deleted(ids[k], Ok(()))),
                    Event::Deleted(k, Err(e)) => failed.push((ids[k], e)),
                    _ => {}
                })
            };
            if attempt == 0 && pass(Start::RemoveBig(todo.clone())) == Ended::UserLeft {
                return Ended::UserLeft;
            }
            if pass(Start::Remove(todo, how)) == Ended::UserLeft {
                return Ended::UserLeft;
            }
            open = failed;
        }
        for (i, e) in open {
            on(Event::Deleted(i, Err(e)));
        }
        Ended::Finished
    }

    /// `purgeon __reap [-j N] DIR...`
    pub fn reaper(opts: &Opts, dirs: &[PathBuf]) -> io::Result<Command> {
        let exe = opts
            .exe
            .as_ref()
            .ok_or_else(|| io::Error::other("cannot find the purgeon program"))?;
        let mut c = Command::new(exe);
        c.arg("__reap");
        if opts.threads_set {
            c.arg("-j").arg(opts.threads.to_string());
        }
        c.args(dirs)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            c.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
        Ok(c)
    }

    /// Start a detached reaper that outlives this process.
    pub fn spawn_reaper(opts: &Opts, dirs: &[PathBuf]) -> io::Result<()> {
        let mut child = reaper(opts, dirs)?.spawn()?;
        // Reap the zombie if we are still around when it finishes (TUI).
        thread::spawn(move || child.wait());
        Ok(())
    }

    /// Finish what an earlier run left (e.g. after a reboot), in every trash folder we
    /// know of, and say so when an earlier attempt could not free some of it.
    pub fn resume_leftovers(opts: &Opts) {
        let mut dirs: Vec<PathBuf> = home_trash().into_iter().collect();
        if let Some(rd) = cache::dir().and_then(|d| fs::read_dir(d.join("trashes")).ok()) {
            for f in rd.flatten() {
                let Ok(b) = fs::read(f.path()) else { continue };
                let d = PathBuf::from(OsStr::from_bytes(&b));
                // Forget it when it is gone, but not when its whole disk is not mounted.
                if !d.exists() && d.parent().is_some_and(Path::exists) {
                    let _ = fs::remove_file(f.path());
                    continue;
                }
                dirs.push(d);
            }
        }
        let mut left: Vec<TrashDir> = dirs.iter().filter_map(|d| TrashDir::open(d).ok()).collect();
        left.retain(|t| {
            let empty = t.entries().is_empty();
            if empty {
                tidy(&t.path);
            }
            !empty
        });
        for t in &left {
            if let Some(why) = t.note().lines().find_map(|l| l.strip_prefix(STUCK)) {
                eprintln!(
                    "purgeon: some deleted folders in {} still take up space ({why}); trying again",
                    t.path.display()
                );
            }
        }
        // One reaper per trash folder is enough.
        left.retain(|t| {
            t.marker(O_RDONLY)
                .is_ok_and(|f| unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0)
        });
        if left.is_empty() {
            return;
        }
        let dirs: Vec<PathBuf> = left.into_iter().map(|t| t.path).collect();
        if let Err(e) = spawn_reaper(opts, &dirs) {
            eprintln!("purgeon: could not start freeing the space of deleted folders: {e}");
        }
    }

    /// Make directory `name` in `dir`, and every directory below it, writable again so its
    /// entries can be unlinked. Only directories are touched (never files: they may have
    /// other hard links), and symlinks are not followed.
    fn unlock(dir: &Arc<OwnedFd>, name: &CStr) {
        let loc = Loc::child(dir, name.to_bytes());
        let fd = match open_dir(&loc) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // a directory we may not read (a file gives another error)
                let how = flags::AT_SYMLINK_NOFOLLOW;
                unsafe { fchmodat(dir.as_raw_fd(), name.as_ptr(), 0o700, how) };
                open_dir(&loc)
            }
            r => r,
        };
        let Ok(d) = fd.map(fs::File::from) else {
            return;
        };
        if let Ok(m) = d.metadata() {
            let mode = m.mode() & 0o7777 | 0o700;
            let _ = d.set_permissions(fs::Permissions::from_mode(mode));
        }
        let fd = Arc::new(OwnedFd::from(d));
        let mut dirs: Vec<CString> = Vec::new();
        {
            // freed before going deeper: it is big on macOS
            let mut buf = lister::Buf::new();
            let _ = lister::list_fd(&fd, &mut buf, Want::Names, |name, is_dir, _, _| {
                if is_dir {
                    dirs.extend(CString::new(name));
                }
            });
        }
        dirs.iter().for_each(|n| unlock(&fd, n));
    }

    pub fn reap(opts: &Arc<Opts>) -> i32 {
        let mut code = 0;
        for d in &opts.paths {
            let Ok(lock) = TrashDir::open(d).and_then(|t| t.marker(O_RDONLY)) else {
                continue;
            };
            // One reaper at a time; it may be about to finish, so wait for our turn.
            unsafe { flock(lock.as_raw_fd(), LOCK_EX) };
            // It may have removed the folder, and a new one may be there by now.
            let Ok(t) = TrashDir::open(d) else { continue };
            let stuck = empty(opts, &t);
            // The next run tells the user when space could not be freed.
            let _ = t.set_note(&match &stuck {
                Some(why) => format!("{NOTE}{STUCK}{}\n", why.replace('\n', " ")),
                None => NOTE.to_string(),
            });
            if stuck.is_some() {
                code = 1;
            }
            tidy(d);
        }
        code
    }

    /// Delete everything in `t` until nothing is left that is ours to delete, or say what
    /// is in the way.
    fn empty(opts: &Arc<Opts>, t: &TrashDir) -> Option<String> {
        let mut stuck: Option<String> = None;
        while stuck.is_none() && t.marker(O_RDONLY).is_ok() {
            let mut mine: Vec<Doomed> = Vec::new();
            let mut locks: Vec<OwnedFd> = Vec::new();
            for (name, is_dir) in t.entries() {
                let e = t.entry(name);
                if !is_dir {
                    match unlink_at(&e.dir, &e.name, 0) {
                        Err(err) if err.kind() != io::ErrorKind::NotFound => {
                            stuck.get_or_insert(format!("{}: {err}", e.path.display()));
                        }
                        _ => {}
                    }
                } else if let Ok(lock) = claim(&e) {
                    locks.extend(lock);
                    mine.push(e); // otherwise another purgeon is emptying it
                }
            }
            if mine.is_empty() {
                break;
            }
            free(opts, &mine, false, |ev| {
                if let Event::Deleted(k, Err(e)) = ev {
                    stuck.get_or_insert(format!("{}: {e}", mine[k].path.display()));
                }
            });
        }
        stuck
    }

    /// Runs `hook` between checking a trash folder and emptying it.
    #[cfg(test)]
    pub fn empty_after(opts: &Arc<Opts>, d: &Path, hook: impl FnOnce()) -> Option<String> {
        let t = TrashDir::open(d).unwrap();
        hook();
        let stuck = empty(opts, &t);
        let _ = t.set_note(NOTE);
        stuck
    }
}

// ───────────────────────────── git worktrees ─────────────────────────────

/// Linked git worktrees (`git worktree add`). Unlike a build folder, one can hold work that
/// is nowhere else, so each is checked with git, and again right before it is deleted.
/// Known by git's own link in both directions, never by name. The main checkout and locked
/// worktrees are never offered.
mod worktree {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    pub struct Worktree {
        pub path: PathBuf,
        /// the repository it belongs to (its `.git` folder)
        pub repo: PathBuf,
        /// None = on no branch (detached)
        pub branch: Option<String>,
        /// when something was last committed, checked out or staged in it
        pub mtime: Option<u64>,
    }

    /// Would deleting a worktree lose work?
    #[derive(Clone, Debug, PartialEq)]
    pub enum Work {
        Checking,
        /// `unsaved` has found nothing
        Saved,
        /// what would be lost, or why nobody can tell
        Unsaved(String),
    }

    /// The path in a file such as `.git` ("gitdir: PATH"), relative to that file.
    fn pointer(file: &Path, prefix: &str) -> Option<PathBuf> {
        if !fs::symlink_metadata(file).ok()?.is_file() {
            return None;
        }
        let bytes = fs::read(file).ok()?;
        let line = bytes.strip_prefix(prefix.as_bytes())?;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        Some(file.parent()?.join(OsStr::from_bytes(line)))
    }

    /// The linked worktree at `dir`, if it is one that may be deleted.
    pub fn at(dir: &Path) -> Option<Worktree> {
        if !fs::symlink_metadata(dir).ok()?.is_dir() {
            return None;
        }
        let link = dir.join(".git");
        let admin = fs::canonicalize(pointer(&link, "gitdir: ")?).ok()?;
        let all = admin.parent()?;
        let back = fs::canonicalize(pointer(&admin.join("gitdir"), "")?).ok()?;
        if all.file_name()? != "worktrees"
            || back != fs::canonicalize(&link).ok()?
            || fs::symlink_metadata(admin.join("locked")).is_ok()
        {
            return None;
        }
        // A locked one inside would go along.
        let real = back.parent()?;
        let inside = |w: &Linked| w.locked && w.dir != real && w.dir.starts_with(real);
        if linked(all.parent()?).iter().any(inside) {
            return None;
        }
        let head = fs::read_to_string(admin.join("HEAD")).ok()?;
        Some(Worktree {
            path: dir.to_path_buf(),
            repo: all.parent()?.to_path_buf(),
            branch: head
                .trim()
                .strip_prefix("ref: refs/heads/")
                .map(str::to_string),
            mtime: mtime(dir).max(activity(dir)),
        })
    }

    fn mtime(p: &Path) -> Option<u64> {
        let t = fs::metadata(p).ok()?.modified().ok()?;
        Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
    }

    /// When something was last committed, checked out or staged in the checkout at `dir`.
    pub fn activity(dir: &Path) -> Option<u64> {
        let git = dir.join(".git");
        let git = pointer(&git, "gitdir: ").unwrap_or(git);
        let files = ["HEAD", "index", "logs/HEAD"];
        files.iter().filter_map(|f| mtime(&git.join(f))).max()
    }

    /// A worktree as its repository knows it.
    struct Linked {
        dir: PathBuf,
        locked: bool,
    }

    /// The worktrees of the repository `git` (its `.git` folder) that exist.
    fn linked(git: &Path) -> Vec<Linked> {
        let entries = fs::read_dir(git.join("worktrees"));
        let entries = entries.into_iter().flatten().flatten().map(|e| e.path());
        let known = |admin: PathBuf| {
            let link = pointer(&admin.join("gitdir"), "")?;
            Some(Linked {
                dir: fs::canonicalize(link.parent()?).ok()?,
                locked: fs::symlink_metadata(admin.join("locked")).is_ok(),
            })
        };
        entries.filter_map(known).collect()
    }

    /// The worktrees below the root that belong to `repos` (folders with a `.git` in them).
    pub fn find(o: &Opts, repos: &BTreeSet<PathBuf>) -> Vec<Worktree> {
        let mut gits: BTreeSet<PathBuf> = BTreeSet::new();
        for dir in repos {
            let git = dir.join(".git");
            let git = pointer(&git, "gitdir: ").unwrap_or(git);
            let Ok(git) = fs::canonicalize(git) else {
                continue;
            };
            gits.insert(match git.parent() {
                // `dir` is a worktree itself
                Some(p) if p.file_name() == Some(OsStr::new("worktrees")) => {
                    p.parent().unwrap_or(p).to_path_buf()
                }
                _ => git,
            });
        }
        let mut found: BTreeMap<PathBuf, Worktree> = BTreeMap::new();
        for git in &gits {
            for Linked { dir, .. } in linked(git) {
                let wanted = dir.strip_prefix(&o.root).is_ok_and(|rel| {
                    let excluded = |c: &OsStr| {
                        let hidden = o.exclude_hidden && c.as_bytes().starts_with(b".");
                        hidden || o.excludes.iter().any(|e| e == c.as_bytes())
                    };
                    !rel.as_os_str().is_empty() && !rel.iter().any(excluded)
                });
                if let Some(w) = wanted.then(|| at(&dir)).flatten() {
                    found.insert(dir, w);
                }
            }
        }
        found.into_values().collect()
    }

    fn git(dir: &Path, args: &[&str]) -> Option<String> {
        let mut c = Command::new("git");
        for (var, _) in std::env::vars_os() {
            if var.as_bytes().starts_with(b"GIT_") {
                c.env_remove(var); // it may point at another repository
            }
        }
        let out = c
            .arg("-C")
            .arg(dir)
            // Looking must not write to the repository, start its helpers, or fetch what a
            // partial clone lacks (see also `brings_commands`).
            .args(["-c", "core.fsmonitor=false"])
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "none")
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Does the repository's own configuration define filters? `git status` runs those, and
    /// the configuration may have come with an unpacked archive: looking at folders must not
    /// run commands from them. The user's own filters (git-lfs) are fine. None = cannot tell.
    fn brings_commands(dir: &Path) -> Option<bool> {
        let all = git(dir, &["config", "--show-scope", "-z", "--list"])?;
        let mut parts = all.split('\0');
        while let (Some(scope), Some(entry)) = (parts.next(), parts.next()) {
            let key = entry.split('\n').next().unwrap_or_default();
            let filter = key.starts_with("filter.")
                && [".clean", ".smudge", ".process"]
                    .iter()
                    .any(|e| key.ends_with(e));
            if filter && !matches!(scope, "system" | "global") {
                return Some(true);
            }
        }
        Some(false)
    }

    /// Other repositories and worktrees inside `w`. git says nothing about those in ignored
    /// folders, where agents like to put worktrees, so this looks everywhere, whatever the
    /// scan was told to leave out. Only build folders are skipped: some package managers keep
    /// checkouts in them. None = a folder cannot be read.
    fn repos_inside(opts: &Opts, w: &Worktree) -> Option<usize> {
        let dir = fs::canonicalize(&w.path).ok()?;
        let mut o = base_opts(false);
        o.root = dir.clone();
        o.targets = opts.targets.clone();
        o.include_sensitive = true;
        o.no_size = true;
        o.worktrees = true;
        o.threads = 2;
        let (tx, rx) = channel();
        start_search(Arc::new(o), tx, Start::Scan(dir.clone()));
        let mut found: BTreeSet<PathBuf> = linked(&w.repo)
            .into_iter()
            .map(|l| l.dir)
            .filter(|d| d.starts_with(&dir))
            .collect();
        for ev in rx {
            match ev {
                Event::Repo(d) => drop(found.insert(d)),
                Event::Closed => return None,
                Event::ScanDone(_) => break,
                _ => {}
            }
        }
        found.remove(&dir);
        Some(found.len())
    }

    /// What deleting `w` would lose. Anything unclear counts. None = nothing. The scan and
    /// the last check both ask this, so they cannot disagree.
    pub fn unsaved(opts: &Opts, w: &Worktree) -> Option<String> {
        let dir = &w.path;
        let mut lost: Vec<String> = Vec::new();
        let mut count = |n: usize, one: &str, many: &str| match n {
            0 => {}
            1 => lost.push(format!("1 {one}")),
            _ => lost.push(format!("{n} {many}")),
        };
        match repos_inside(opts, w) {
            Some(n) => count(
                n,
                "other git repository inside",
                "other git repositories inside",
            ),
            None => return Some("a folder in it cannot be read".into()),
        }
        let admin = pointer(&dir.join(".git"), "gitdir: ");
        let busy = [
            "rebase-merge",
            "rebase-apply",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "BISECT_LOG",
        ];
        let busy = |admin: &PathBuf| busy.iter().any(|f| admin.join(f).exists());
        match brings_commands(dir) {
            Some(false) => {}
            Some(true) => {
                return Some("not checked: its repository has filter commands of its own".into())
            }
            None => return Some("git could not check it".into()),
        }
        let status = [
            "status",
            "--porcelain",
            "--untracked-files=all",
            // A submodule that is checked out was counted above. git would start another
            // git in it, with the configuration found there.
            "--ignore-submodules=dirty",
        ];
        // A branch stays in the repository. Commits on no branch go with the worktree.
        let alone = [
            "rev-list",
            "--count",
            "HEAD",
            "--not",
            "--branches",
            "--remotes",
            "--tags",
        ];
        let changes = git(dir, &status).map(|s| s.lines().count());
        let alone = git(dir, &alone).and_then(|n| n.trim().parse::<usize>().ok());
        let (Some(changes), Some(alone)) = (changes, alone) else {
            return Some("git could not check it".into());
        };
        count(changes, "file not committed", "files not committed");
        count(alone, "commit on no branch", "commits on no branch");
        if admin.as_ref().is_none_or(busy) {
            lost.push("in the middle of a merge or rebase".into());
        }
        (!lost.is_empty()).then(|| lost.join(", "))
    }

    /// The last check, right before `dir` is deleted. `agreed`: see `Grounds::Worktree`.
    pub fn check(opts: &Opts, dir: &Path, agreed: Option<&str>) -> Result<Worktree, String> {
        let w = at(dir).ok_or("no longer a worktree that can be deleted")?;
        match unsaved(opts, &w) {
            None => Ok(w),
            Some(now) if agreed == Some(now.as_str()) => Ok(w),
            Some(now) => Err(format!("kept, it has unsaved work now: {now}")),
        }
    }

    /// Tell git that a deleted worktree is gone, so its branch can be checked out again.
    /// Not important when it fails: `git worktree prune` does the same.
    pub fn forget(w: &Worktree) {
        if fs::symlink_metadata(&w.path).is_ok() {
            return;
        }
        if let Some(path) = w.path.to_str() {
            git(&w.repo, &["worktree", "remove", "--force", path]);
        }
    }

    /// Find, measure and check worktrees, with ids from `first_id`. Sends `Worktree`, then
    /// `Known` and `Checked` for each, and returns when all are done.
    pub fn report(
        opts: &Arc<Opts>,
        repos: &BTreeSet<PathBuf>,
        ages: &mut Ages,
        first_id: usize,
        tx: &Sender<Event>,
    ) {
        let mut found = find(opts, repos);
        for w in &mut found {
            w.mtime = ages.of(&w.path, w.mtime);
        }
        for (i, w) in found.iter().enumerate() {
            let _ = tx.send(Event::Worktree(first_id + i, w.clone()));
        }
        let known = |i: usize, bytes| {
            let w = &found[i];
            let _ = tx.send(Event::Known(
                first_id + i,
                w.path.clone(),
                0,
                bytes,
                w.mtime,
            ));
        };
        let next = AtomicUsize::new(0);
        thread::scope(|s| {
            for _ in 0..found.len().min(4) {
                let (tx, found, next) = (tx.clone(), &found, &next);
                s.spawn(move || {
                    while let Some((i, w)) = {
                        let i = next.fetch_add(1, SeqCst);
                        found.get(i).map(|w| (i, w))
                    } {
                        let work = unsaved(opts, w).map_or(Work::Saved, Work::Unsaved);
                        let _ = tx.send(Event::Checked(first_id + i, work));
                    }
                });
            }
            if opts.no_size {
                (0..found.len()).for_each(|i| known(i, 0));
            } else if !found.is_empty() {
                let (mtx, mrx) = channel();
                let paths = found.iter().map(|w| w.path.clone()).collect();
                start_search(opts.clone(), mtx, Start::Measure(paths));
                for ev in mrx {
                    match ev {
                        Event::Sized(i, bytes) => known(i, bytes),
                        Event::ScanDone(_) => break,
                        _ => {}
                    }
                }
            }
        });
    }
}

// ───────────────────── incremental rescans (change journal) ─────────────────────

/// An index of the folders one scan found, so the next scan only has to look at
/// what the file system's change journal (macOS FSEvents) says has changed since.
///
/// One file per root + options: `cache/purgeon/index-<fnv>.tsv`. The header holds the
/// volume's journal UUID, the journal event id captured *before* the walk, the time of
/// the last full walk and the root; then one `mount \t path` line per mount point below
/// the root and one `bytes \t mtime \t signature \t path` line per folder. Scans that look
/// for git worktrees also remember where the repositories are, and scans for the TUI where
/// files were changed lately.
/// It is used only when the UUID and the mount points match, the last full walk is less
/// than 3 days ago, and none of `--no-index`, `--no-cache`, `--no-size` is given. Anything
/// the replay cannot account for (dropped events, ids wrapped, root moved, mounts) means a
/// full walk.
mod index {
    use super::*;

    // FSEvents event flags (FSEvents.h). The planner itself is platform independent.
    pub const MUST_SCAN_SUB_DIRS: u32 = 0x1;
    pub const USER_DROPPED: u32 = 0x2;
    pub const KERNEL_DROPPED: u32 = 0x4;
    pub const IDS_WRAPPED: u32 = 0x8;
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub const HISTORY_DONE: u32 = 0x10;
    pub const ROOT_CHANGED: u32 = 0x20;
    pub const MOUNT: u32 = 0x40;
    pub const UNMOUNT: u32 = 0x80;
    pub const CREATED: u32 = 0x100;
    pub const REMOVED: u32 = 0x200;
    pub const RENAMED: u32 = 0x800;
    pub const IS_DIR: u32 = 0x20000;
    const FULL_SCAN: u32 =
        USER_DROPPED | KERNEL_DROPPED | IDS_WRAPPED | ROOT_CHANGED | MOUNT | UNMOUNT;

    const MAX_AGE_SECS: u64 = 3 * 86400;
    const MAGIC: &str = "purgeon-index\t3";

    /// Journal position: which journal (volume UUID) and where in it. And the mount points
    /// below the root, which that journal does not cover.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Stamp {
        pub uuid: String,
        pub event_id: u64,
        pub mounts: Vec<PathBuf>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct Entry {
        pub bytes: u64,
        pub mtime: Option<u64>,
        pub sig: u64,
    }

    pub struct Index {
        pub stamp: Stamp,
        /// when the whole tree was last walked; incremental scans keep it
        pub walked: u64,
        pub root: PathBuf,
        pub hits: HashMap<PathBuf, Entry>,
        pub repos: BTreeSet<PathBuf>,
        /// folders with a file that was changed lately
        pub changed: BTreeSet<PathBuf>,
    }

    /// What an incremental scan reports and walks.
    #[derive(Default, Debug)]
    pub struct Plan {
        /// unchanged: reported as they are
        pub known: Vec<(PathBuf, Entry)>,
        /// changed inside: measured again (never from the size cache)
        pub resize: Vec<PathBuf>,
        /// newly matching folders
        pub new_hits: Vec<PathBuf>,
        /// new or changed folders to walk like a normal scan does
        pub deep: Vec<PathBuf>,
        /// folders that have, or had, a `.git` in them
        pub repos: BTreeSet<PathBuf>,
        /// folders that may hold a file that was changed lately
        pub look: BTreeSet<PathBuf>,
    }

    /// Everything on the data volume also has a path without this prefix, and the journal
    /// may use either.
    const DATA_VOLUME: &str = "/System/Volumes/Data";

    pub fn enabled(o: &Opts) -> bool {
        // A root where the data volume shows up under this name cannot be matched with the
        // journal's paths.
        let data = Path::new(DATA_VOLUME);
        let plain_paths = !o.root.starts_with(data) && !data.starts_with(&o.root);
        cfg!(target_os = "macos") && plain_paths && !o.no_index && !o.no_cache && !o.no_size
    }

    fn mix(h: u64, bytes: &[u8]) -> u64 {
        let mut h = h;
        for &b in bytes {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
        (h ^ 0xff).wrapping_mul(0x100_0000_01b3) // separator
    }

    /// Everything that changes which folders a scan finds.
    fn fingerprint(o: &Opts) -> u64 {
        let mut h = mix(0xcbf2_9ce4_8422_2325, MAGIC.as_bytes());
        h = mix(h, o.root.as_os_str().as_bytes());
        for t in &o.targets {
            h = mix(h, &t.name);
            for r in &t.rules {
                h = mix(h, format!("{:?}{:?}", r.next_to, r.contains).as_bytes());
            }
        }
        for e in &o.excludes {
            h = mix(h, b"-E");
            h = mix(h, e);
        }
        for e in &o.ignored {
            h = mix(h, b"-I");
            h = mix(h, e);
        }
        h = mix(h, &[o.exclude_hidden as u8, o.include_sensitive as u8]);
        if let Some(l) = &o.home_library {
            h = mix(h, l.as_os_str().as_bytes());
        }
        if o.worktrees {
            h = mix(h, b"worktrees");
        }
        if let Some(secs) = o.recent {
            h = mix(h, format!("recent {secs}").as_bytes());
        }
        h
    }

    fn file(o: &Opts) -> Option<PathBuf> {
        cache::dir().map(|d| d.join(format!("index-{:016x}.tsv", fingerprint(o))))
    }

    pub fn load(o: &Opts) -> Option<Index> {
        let text = fs::read_to_string(file(o)?).ok()?;
        let mut lines = text.lines();
        let head = lines.next()?.strip_prefix(MAGIC)?.strip_prefix('\t')?;
        let mut it = head.splitn(4, '\t');
        let (uuid, event_id, walked, root) = (it.next()?, it.next()?, it.next()?, it.next()?);
        let mut hits = HashMap::new();
        let mut mounts = Vec::new();
        let mut repos = BTreeSet::new();
        let mut changed = BTreeSet::new();
        for line in lines {
            if let Some(m) = line.strip_prefix("mount\t") {
                mounts.push(PathBuf::from(m));
                continue;
            }
            if let Some(r) = line.strip_prefix("repo\t") {
                repos.insert(PathBuf::from(r));
                continue;
            }
            if let Some(d) = line.strip_prefix("changed\t") {
                changed.insert(PathBuf::from(d));
                continue;
            }
            let mut it = line.splitn(4, '\t');
            let (Some(b), Some(m), Some(s), Some(p)) = (it.next(), it.next(), it.next(), it.next())
            else {
                return None;
            };
            let e = Entry {
                bytes: b.parse().ok()?,
                mtime: if m == "-" {
                    None
                } else {
                    Some(m.parse().ok()?)
                },
                sig: s.parse().ok()?,
            };
            hits.insert(PathBuf::from(p), e);
        }
        Some(Index {
            stamp: Stamp {
                uuid: uuid.to_string(),
                event_id: event_id.parse().ok()?,
                mounts,
            },
            walked: walked.parse().ok()?,
            root: PathBuf::from(root),
            hits,
            repos,
            changed,
        })
    }

    pub fn save(
        o: &Opts,
        st: &Stamp,
        walked: u64,
        hits: &[(PathBuf, u64, u64, Option<u64>)],
        repos: &BTreeSet<PathBuf>,
        changed: &BTreeMap<PathBuf, u64>,
    ) {
        let Some(f) = file(o) else { return };
        let ok = |s: &str| !s.contains('\n') && !s.contains('\t');
        let root = o.root.to_string_lossy();
        if !ok(&st.uuid) || !ok(&root) {
            return;
        }
        let mut out = format!("{MAGIC}\t{}\t{}\t{walked}\t{root}\n", st.uuid, st.event_id);
        for m in &st.mounts {
            // one that cannot be written back exactly never matches: a full walk
            out.push_str(&format!("mount\t{}\n", m.to_string_lossy()));
        }
        // a path we cannot write back exactly: no index, full walk next time
        let exact = |p: &Path| p.to_str().is_some_and(ok);
        let mut paths = hits.iter().map(|h| &h.0).chain(repos).chain(changed.keys());
        if !paths.all(|p| exact(p)) {
            let _ = fs::remove_file(&f);
            return;
        }
        for r in repos {
            out.push_str(&format!("repo\t{}\n", r.display()));
        }
        for d in changed.keys() {
            out.push_str(&format!("changed\t{}\n", d.display()));
        }
        for (p, sig, bytes, m) in hits {
            let ps = p.display();
            let m = m.map_or("-".to_string(), |m| m.to_string());
            out.push_str(&format!("{bytes}\t{m}\t{sig}\t{ps}\n"));
        }
        if let Some(dir) = f.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let tmp = f.with_extension(format!("tmp{}", std::process::id()));
        if fs::write(&tmp, out).is_ok() && fs::rename(&tmp, &f).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }

    pub fn stamp(root: &Path) -> Option<Stamp> {
        fsevents::stamp(root)
    }

    /// Load the index, replay the journal since it was written, and plan the scan. Also
    /// returns when the last full walk was. None = do a full walk.
    pub fn plan(o: &Opts, now: &Stamp) -> Option<(Plan, u64)> {
        let idx = load(o)?;
        let age = now_secs().checked_sub(idx.walked); // None: from the future
        if idx.stamp.uuid != now.uuid
            || idx.stamp.mounts != now.mounts
            || idx.root != o.root
            || idx.stamp.event_id > now.event_id
            || age.is_none_or(|a| a > MAX_AGE_SECS)
        {
            return None;
        }
        // Fewer events to replay: purgeon's own trash, and ~/Library (never walked).
        let cache_dir = cache::dir().map(|d| fs::canonicalize(&d).unwrap_or(d));
        let mut exclude: Vec<PathBuf> = Vec::new();
        if let Some(d) = &cache_dir {
            exclude.push(d.join(trash::MARK));
        }
        if let Some(lib) = o.home_library.as_ref().filter(|_| !o.include_sensitive) {
            // never the cache folder itself: the replay's barrier file is written there
            let holds_cache = cache_dir.as_ref().is_some_and(|d| d.starts_with(lib));
            if lib.starts_with(&o.root) && lib != &o.root && !holds_cache {
                exclude.push(lib.clone());
            }
        }
        let events = fsevents::replay(&o.root, idx.stamp.event_id, &exclude)?;
        let mut repos = idx.repos;
        if o.worktrees {
            repos.extend(changed_repos(&idx.hits, &events));
        }
        let mut look = BTreeSet::new();
        if o.recent.is_some() {
            look = idx.changed;
            look.extend(touched(&idx.hits, &events));
            look.retain(|d| searched(o, d));
        }
        let plan = plan_from(o, idx.hits, &events, &now.mounts)?;
        Some((
            Plan {
                repos,
                look,
                ..plan
            },
            idx.walked,
        ))
    }

    /// Folders in which an entry has changed, without those inside found folders.
    fn touched(hits: &HashMap<PathBuf, Entry>, events: &[(PathBuf, u32)]) -> BTreeSet<PathBuf> {
        let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for dir in events.iter().filter_map(|e| e.0.parent()) {
            if !dirs.contains(dir) {
                dirs.insert(dir.to_path_buf());
            }
        }
        dirs.retain(|d| !d.ancestors().any(|a| hits.contains_key(a)));
        dirs
    }

    /// Folders whose `.git` has changed: they may be repositories the index does not know.
    pub fn changed_repos(
        hits: &HashMap<PathBuf, Entry>,
        events: &[(PathBuf, u32)],
    ) -> BTreeSet<PathBuf> {
        let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
        for (p, _) in events {
            let git = p
                .ancestors()
                .filter(|a| a.file_name() == Some(OsStr::new(".git")));
            repos.extend(git.last().and_then(Path::parent).map(Path::to_path_buf));
        }
        // a walk never looks inside a found folder
        repos.retain(|r| !r.ancestors().any(|a| hits.contains_key(a)));
        repos
    }

    /// What a full scan would do with single paths (see `classify`).
    struct Walk<'a> {
        o: &'a Opts,
        hits: &'a HashMap<PathBuf, Entry>,
        memo: HashMap<PathBuf, bool>,
        listed: HashMap<PathBuf, HashSet<OsString>>,
    }

    impl<'a> Walk<'a> {
        fn new(o: &'a Opts, hits: &'a HashMap<PathBuf, Entry>) -> Walk<'a> {
            Walk {
                o,
                hits,
                memo: HashMap::new(),
                listed: HashMap::new(),
            }
        }

        /// The real directories in `d` (no symlinks), as they are spelled on disk.
        fn dirs_in(&mut self, d: &Path) -> &HashSet<OsString> {
            self.listed.entry(d.to_path_buf()).or_insert_with(|| {
                fs::read_dir(d)
                    .map(|rd| {
                        rd.flatten()
                            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                            .map(|e| e.file_name())
                            .collect()
                    })
                    .unwrap_or_default()
            })
        }

        /// How a full scan classifies `p`, if it gets to its parent at all. The name must
        /// be listed exactly so: on a case-insensitive disk, `Proj` can still be opened
        /// after it was renamed to `proj`.
        fn class(&mut self, p: &Path) -> Class {
            let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
                return Class::Skip;
            };
            if !p.starts_with(&self.o.root) || p == self.o.root {
                return Class::Skip;
            }
            let class = classify(self.o, parent, name.as_bytes());
            if class == Class::Skip || !self.enters(parent) || !self.dirs_in(parent).contains(name)
            {
                return Class::Skip;
            }
            class
        }

        /// Would a full scan enter directory `p`?
        fn enters(&mut self, p: &Path) -> bool {
            if p == self.o.root {
                return true;
            }
            if let Some(&v) = self.memo.get(p) {
                return v;
            }
            let v = !self.hits.contains_key(p) && self.class(p) == Class::Enter;
            self.memo.insert(p.to_path_buf(), v);
            v
        }

        /// Would a full scan report `p` as a found folder?
        fn reports(&mut self, p: &Path) -> bool {
            self.class(p) == Class::Found
        }
    }

    /// The known folder `p` is inside of (or is), if any.
    fn hit_of<'a>(
        hits: &'a HashMap<PathBuf, Entry>,
        root: &Path,
        p: &Path,
        last: &mut Option<&'a Path>,
    ) -> Option<&'a Path> {
        if let Some(l) = *last {
            if p.starts_with(l) {
                return Some(l);
            }
        }
        let mut a = Some(p);
        while let Some(d) = a {
            if d == root || !d.starts_with(root) {
                break;
            }
            if let Some((k, _)) = hits.get_key_value(d) {
                *last = Some(k.as_path());
                return Some(k.as_path());
            }
            a = d.parent();
        }
        None
    }

    /// Paths in `set` (sorted, component-wise) at or below `p`.
    fn under<'a>(set: &'a BTreeSet<PathBuf>, p: &Path) -> Vec<&'a PathBuf> {
        set.range::<Path, _>((std::ops::Bound::Included(p), std::ops::Bound::Unbounded))
            .take_while(|k| k.starts_with(p))
            .collect()
    }

    /// What to check again about a known folder. Ordered: the second includes the first.
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Check {
        /// Is it still a found folder, and how old is its project? Its content has not
        /// changed, so its size holds.
        Identity,
        /// It may be another folder by now, or have other content: measure it too.
        IdentityAndSize,
    }

    #[derive(Default)]
    struct Checks(HashMap<PathBuf, Check>);

    impl Checks {
        fn need(&mut self, p: &Path, c: Check) {
            match self.0.get_mut(p) {
                Some(old) => *old = c.max(*old),
                None => {
                    self.0.insert(p.to_path_buf(), c);
                }
            }
        }
        fn measures(&self, p: &Path) -> bool {
            self.0.get(p) == Some(&Check::IdentityAndSize)
        }
    }

    /// What the journal events mean for the tree.
    #[derive(Default)]
    struct Changes {
        checks: Checks,
        /// folders to walk, unless they turn out to be found folders
        deep: Vec<PathBuf>,
        /// folders whose direct children may have become (or stopped being) found folders
        shallow: BTreeSet<PathBuf>,
    }

    /// None = full walk.
    fn classify_events(
        root: &Path,
        hits: &HashMap<PathBuf, Entry>,
        sorted: &BTreeSet<PathBuf>,
        events: &[(PathBuf, u32)],
        mounts: &[PathBuf],
    ) -> Option<Changes> {
        let mut c = Changes::default();
        let mut gone: HashSet<&Path> = HashSet::new();
        let mut last: Option<&Path> = None;
        for (p, f) in events {
            let f = *f;
            // macOS may report a mount late, after a scan that already knew the disk. It
            // says nothing new then: the disk is always walked.
            if f & FULL_SCAN == MOUNT && mounts.contains(p) {
                continue;
            }
            if f & FULL_SCAN != 0 {
                return None;
            }
            if !p.starts_with(root) {
                if root.starts_with(p) && f & (MUST_SCAN_SUB_DIRS | REMOVED | RENAMED) != 0 {
                    return None; // something above the root changed
                }
                continue;
            }
            if let Some(h) = hit_of(hits, root, p, &mut last) {
                c.checks.need(h, Check::IdentityAndSize);
                continue;
            }
            if f & MUST_SCAN_SUB_DIRS != 0 || (f & IS_DIR != 0 && f & (CREATED | RENAMED) != 0) {
                c.deep.push(p.clone());
            }
            if f & (MUST_SCAN_SUB_DIRS | REMOVED | RENAMED) != 0 {
                gone.insert(p);
            }
            // A folder's rules look at its siblings (next_to) and its children
            // (contains): look at the parent and grandparent of every change again.
            if let Some(par) = p.parent().filter(|d| d.starts_with(root)) {
                c.shallow.insert(par.to_path_buf());
                if let Some(g) = par.parent().filter(|d| d.starts_with(root)) {
                    c.shallow.insert(g.to_path_buf());
                }
            }
        }
        // Removed, renamed or unknown: what is there now may be something else entirely.
        for d in gone {
            for h in under(sorted, d) {
                c.checks.need(h, Check::IdentityAndSize);
            }
        }
        for d in &c.shallow {
            for h in under(sorted, d) {
                if h.parent() == Some(d.as_path()) {
                    c.checks.need(h, Check::Identity);
                }
            }
        }
        Some(c)
    }

    /// Check known folders again. Returns those that are normal folders (or gone) now.
    fn recheck(o: &Opts, hits: &mut HashMap<PathBuf, Entry>, checks: &Checks) -> Vec<PathBuf> {
        let mut dropped: Vec<PathBuf> = Vec::new();
        let mut fresh: Vec<(&PathBuf, Option<u64>, u64)> = Vec::new();
        let mut w = Walk::new(o, hits);
        for h in checks.0.keys() {
            if w.reports(h) {
                // its project may have changed: age and size-cache signature again
                fresh.push((h, project_mtime(h), cache::signature(h)));
            } else {
                dropped.push(h.clone());
            }
        }
        for (h, mtime, sig) in fresh {
            if let Some(e) = hits.get_mut(h) {
                (e.mtime, e.sig) = (mtime, sig);
            }
        }
        for h in &dropped {
            hits.remove(h);
        }
        dropped
    }

    /// The topmost of `dirs`: each subtree is walked once.
    fn topmost(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
        dirs.sort();
        let mut top: Vec<PathBuf> = Vec::new();
        for p in dirs {
            if !top.last().is_some_and(|d| p.starts_with(d)) {
                top.push(p);
            }
        }
        top
    }

    /// Turn the index + the journal events since into a plan. None = full walk.
    ///
    /// `mounts` are the mount points below the root. The journal of the root's disk says
    /// nothing about them, so they are always walked.
    pub fn plan_from(
        o: &Opts,
        mut hits: HashMap<PathBuf, Entry>,
        events: &[(PathBuf, u32)],
        mounts: &[PathBuf],
    ) -> Option<Plan> {
        let sorted: BTreeSet<PathBuf> = hits.keys().cloned().collect();
        let Changes {
            mut checks,
            mut deep,
            shallow,
        } = classify_events(&o.root, &hits, &sorted, events, mounts)?;
        for m in mounts {
            if let Some(h) = hit_of(&hits, &o.root, m, &mut None) {
                checks.need(h, Check::IdentityAndSize);
            } else {
                under(&sorted, m).into_iter().for_each(|h| {
                    hits.remove(h);
                });
                deep.push(m.clone());
            }
        }
        deep.extend(recheck(o, &mut hits, &checks));

        let mut w = Walk::new(o, &hits);
        let mut new_hits: BTreeSet<PathBuf> = BTreeSet::new();
        for d in &shallow {
            if !w.enters(d) {
                continue;
            }
            for name in w.dirs_in(d).clone() {
                let p = d.join(name);
                if !hits.contains_key(&p) && w.reports(&p) {
                    new_hits.insert(p);
                }
            }
        }
        let mut walk: Vec<PathBuf> = Vec::new();
        for p in deep {
            if hits.contains_key(&p) || new_hits.contains(&p) {
                continue;
            }
            if w.reports(&p) {
                new_hits.insert(p);
            } else if w.enters(&p) {
                walk.push(p);
            }
        }
        // A new match hides whatever was found below it (a scan never enters it).
        for h in new_hits.iter().flat_map(|n| under(&sorted, n)) {
            hits.remove(h);
        }
        walk.retain(|p| !new_hits.iter().any(|n| p.starts_with(n)));
        let mut plan = Plan {
            new_hits: new_hits.into_iter().collect(),
            deep: topmost(walk),
            ..Plan::default()
        };
        for (p, e) in hits {
            if checks.measures(&p) {
                plan.resize.push(p);
            } else {
                plan.known.push((p, e));
            }
        }
        Some(plan)
    }

    #[cfg(not(target_os = "macos"))]
    mod fsevents {
        use super::*;
        pub fn stamp(_root: &Path) -> Option<Stamp> {
            None
        }
        pub fn replay(_: &Path, _: u64, _: &[PathBuf]) -> Option<Vec<(PathBuf, u32)>> {
            None
        }
    }

    /// FSEvents through hand-declared CoreServices / CoreFoundation / libdispatch symbols.
    #[cfg(target_os = "macos")]
    mod fsevents {
        use super::*;
        use std::ffi::c_void;
        use std::os::unix::fs::MetadataExt;

        type CFRef = *const c_void;
        type Stream = *mut c_void;
        type Callback =
            extern "C" fn(Stream, *mut c_void, usize, *mut c_void, *const u32, *const u64);

        #[repr(C)]
        struct Context {
            version: isize,
            info: *mut c_void,
            retain: *const c_void,
            release: *const c_void,
            copy_description: *const c_void,
        }

        #[repr(C)]
        struct CFArrayCallBacks {
            version: isize,
            retain: *const c_void,
            release: *const c_void,
            copy_description: *const c_void,
            equal: *const c_void,
        }

        const UTF8: u32 = 0x0800_0100;
        const NO_DEFER: u32 = 0x2;
        const WATCH_ROOT: u32 = 0x4;
        const FILE_EVENTS: u32 = 0x10;

        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            static kCFTypeArrayCallBacks: CFArrayCallBacks;
            fn CFStringCreateWithCString(alloc: CFRef, s: *const c_char, enc: u32) -> CFRef;
            fn CFArrayCreate(
                alloc: CFRef,
                v: *const CFRef,
                n: isize,
                cb: *const CFArrayCallBacks,
            ) -> CFRef;
            fn CFRelease(x: CFRef);
            fn CFUUIDCreateString(alloc: CFRef, uuid: CFRef) -> CFRef;
            fn CFStringGetCString(s: CFRef, buf: *mut c_char, size: isize, enc: u32) -> u8;
        }

        #[link(name = "CoreServices", kind = "framework")]
        extern "C" {
            fn FSEventsGetCurrentEventId() -> u64;
            fn FSEventsCopyUUIDForDevice(dev: i32) -> CFRef;
            fn FSEventStreamCreate(
                alloc: CFRef,
                cb: Callback,
                ctx: *mut Context,
                paths: CFRef,
                since: u64,
                latency: f64,
                flags: u32,
            ) -> Stream;
            fn FSEventStreamSetDispatchQueue(s: Stream, q: *mut c_void);
            fn FSEventStreamSetExclusionPaths(s: Stream, paths: CFRef) -> u8;
            fn FSEventStreamStart(s: Stream) -> u8;
            fn FSEventStreamFlushSync(s: Stream);
            fn FSEventStreamStop(s: Stream);
            fn FSEventStreamInvalidate(s: Stream);
            fn FSEventStreamRelease(s: Stream);
        }

        extern "C" {
            fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
            fn dispatch_sync_f(q: *mut c_void, ctx: *mut c_void, f: extern "C" fn(*mut c_void));
            fn dispatch_release(o: *mut c_void);
            #[cfg_attr(target_arch = "x86_64", link_name = "getfsstat$INODE64")]
            fn getfsstat(buf: *mut StatFs, size: c_int, flags: c_int) -> c_int;
        }

        /// `struct statfs` (sys/mount.h).
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct StatFs {
            _sizes: [u32; 2],
            _counts: [u64; 5],
            _ids: [u32; 6],
            _type: [u8; 16],
            mounted_on: [c_char; 1024],
            _from: [u8; 1024],
            _rest: [u32; 8],
        }
        const _: () = assert!(std::mem::size_of::<StatFs>() == 2168);

        /// The mount points below `root`, sorted. None if they cannot be read.
        fn mounts_below(root: &Path) -> Option<Vec<PathBuf>> {
            const MNT_NOWAIT: c_int = 2;
            let n = unsafe { getfsstat(std::ptr::null_mut(), 0, MNT_NOWAIT) };
            let mut all: Vec<StatFs> = Vec::with_capacity(usize::try_from(n).ok()? + 16);
            let size = all.capacity() * std::mem::size_of::<StatFs>();
            let n = unsafe { getfsstat(all.as_mut_ptr(), size as c_int, MNT_NOWAIT) };
            unsafe { all.set_len(usize::try_from(n).ok()?.min(all.capacity())) };
            let mut v: Vec<PathBuf> = all
                .iter()
                .map(|s| unsafe { CStr::from_ptr(s.mounted_on.as_ptr()) })
                .map(|c| PathBuf::from(OsStr::from_bytes(c.to_bytes())))
                .filter(|p| p.starts_with(root) && p != root)
                .collect();
            v.sort();
            Some(v)
        }

        pub fn stamp(root: &Path) -> Option<Stamp> {
            let dev = fs::metadata(root).ok()?.dev() as i32;
            let event_id = unsafe { FSEventsGetCurrentEventId() };
            let mounts = mounts_below(root)?;
            let uuid = unsafe { FSEventsCopyUUIDForDevice(dev) };
            if uuid.is_null() {
                return None; // this volume keeps no journal
            }
            let s = unsafe { CFUUIDCreateString(std::ptr::null(), uuid) };
            unsafe { CFRelease(uuid) };
            if s.is_null() {
                return None;
            }
            let mut buf = [0 as c_char; 64];
            let ok = unsafe { CFStringGetCString(s, buf.as_mut_ptr(), 64, UTF8) } != 0;
            unsafe { CFRelease(s) };
            let uuid = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().ok()?;
            (ok && !uuid.is_empty()).then(|| Stamp {
                uuid: uuid.to_string(),
                event_id,
                mounts,
            })
        }

        /// Most events one replay may collect before giving up (memory bound).
        const MAX_EVENTS: usize = 500_000;

        #[derive(Default)]
        struct State {
            events: Vec<(PathBuf, u32)>,
            history_done: bool,
            synced: bool,
            overflow: bool,
        }

        struct Ctx {
            state: Mutex<State>,
            cv: Condvar,
            sync_name: Vec<u8>,
        }

        extern "C" fn callback(
            _s: Stream,
            info: *mut c_void,
            n: usize,
            paths: *mut c_void,
            flags: *const u32,
            _ids: *const u64,
        ) {
            let ctx = unsafe { &*(info as *const Ctx) };
            let paths = paths as *const *const c_char;
            let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
            for i in 0..n {
                let f = unsafe { *flags.add(i) };
                let p = unsafe { CStr::from_ptr(*paths.add(i)) }.to_bytes();
                if f & HISTORY_DONE != 0 {
                    st.history_done = true;
                    continue;
                }
                if p.ends_with(&ctx.sync_name) {
                    st.synced = st.history_done;
                    continue;
                }
                if st.events.len() >= MAX_EVENTS {
                    st.overflow = true;
                    continue;
                }
                st.events.push((PathBuf::from(OsStr::from_bytes(p)), f));
            }
            ctx.cv.notify_all();
        }

        extern "C" fn noop(_: *mut c_void) {}

        fn cf_paths(paths: &[&Path]) -> CFRef {
            let strs: Vec<CFRef> = paths
                .iter()
                .filter_map(|p| CString::new(p.as_os_str().as_bytes()).ok())
                .map(|c| unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) })
                .filter(|s| !s.is_null())
                .collect();
            let arr = unsafe {
                CFArrayCreate(
                    std::ptr::null(),
                    strs.as_ptr(),
                    strs.len() as isize,
                    &kCFTypeArrayCallBacks,
                )
            };
            for s in strs {
                unsafe { CFRelease(s) };
            }
            arr
        }

        /// The journal may name paths through the data volume; map them back.
        fn normalize(p: PathBuf) -> PathBuf {
            match p.strip_prefix(DATA_VOLUME) {
                Ok(rest) if !rest.as_os_str().is_empty() => Path::new("/").join(rest),
                _ => p,
            }
        }

        /// Every event under `root` since `since`, ending with a barrier: a file created in
        /// purgeon's cache folder after the history is done. Its event comes after every
        /// change made before this call, so none of those can be missed.
        pub fn replay(root: &Path, since: u64, exclude: &[PathBuf]) -> Option<Vec<(PathBuf, u32)>> {
            let sync_dir = cache::dir()?;
            fs::create_dir_all(&sync_dir).ok()?;
            let sync_dir = fs::canonicalize(&sync_dir).ok()?;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let sync_name = format!(".journal-sync-{}-{nanos}", std::process::id());
            let sync_file = sync_dir.join(&sync_name);
            let ctx = Arc::new(Ctx {
                state: Mutex::new(State::default()),
                cv: Condvar::new(),
                sync_name: format!("/{sync_name}").into_bytes(),
            });
            let mut cctx = Context {
                version: 0,
                info: Arc::as_ptr(&ctx) as *mut c_void,
                retain: std::ptr::null(),
                release: std::ptr::null(),
                copy_description: std::ptr::null(),
            };
            let watch = cf_paths(&[root, &sync_dir]);
            if watch.is_null() {
                return None;
            }
            let stream = unsafe {
                FSEventStreamCreate(
                    std::ptr::null(),
                    callback,
                    &mut cctx,
                    watch,
                    since,
                    0.01,
                    NO_DEFER | WATCH_ROOT | FILE_EVENTS,
                )
            };
            unsafe { CFRelease(watch) };
            if stream.is_null() {
                return None;
            }
            if !exclude.is_empty() {
                let ex: Vec<&Path> = exclude.iter().take(8).map(PathBuf::as_path).collect();
                let arr = cf_paths(&ex);
                if !arr.is_null() {
                    unsafe {
                        FSEventStreamSetExclusionPaths(stream, arr);
                        CFRelease(arr);
                    }
                }
            }
            let label = CString::new("purgeon.fsevents").unwrap_or_default();
            let queue = unsafe { dispatch_queue_create(label.as_ptr(), std::ptr::null()) };
            unsafe { FSEventStreamSetDispatchQueue(stream, queue) };
            let started = unsafe { FSEventStreamStart(stream) } != 0;
            let wait = |pred: &dyn Fn(&State) -> bool, secs: u64| -> bool {
                let deadline = Instant::now() + Duration::from_secs(secs);
                let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
                while !pred(&st) {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    st = ctx
                        .cv
                        .wait_timeout(st, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                true
            };
            let mut ok = started && wait(&|s| s.history_done || s.overflow, 10);
            if ok {
                ok = fs::write(&sync_file, b"").is_ok();
                if ok {
                    unsafe { FSEventStreamFlushSync(stream) };
                    ok = wait(&|s| s.synced || s.overflow, 5);
                }
                let _ = fs::remove_file(&sync_file);
            }
            unsafe {
                if started {
                    FSEventStreamStop(stream);
                }
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                // Wait for a callback that may still be running before `ctx` goes away.
                dispatch_sync_f(queue, std::ptr::null_mut(), noop);
                dispatch_release(queue);
            }
            let st = std::mem::take(&mut *ctx.state.lock().unwrap_or_else(|e| e.into_inner()));
            if !ok || st.overflow {
                return None;
            }
            Some(
                st.events
                    .into_iter()
                    .map(|(p, f)| (normalize(p), f))
                    .collect(),
            )
        }
    }
}

// ───────────────────────────── shared helpers ─────────────────────────────

fn human(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Folders whose node_modules would be hidden as sensitive anyway: don't even walk them.
fn sensitive_dir(o: &Opts, parent: &Path, name: &[u8]) -> bool {
    name.ends_with(b".app")
        || (name == b"Library" && o.home_library.as_deref() == Some(&parent.join("Library")))
}

fn is_risky(p: &Path) -> bool {
    risk_reason(p, Subject::Folder).is_some()
}

/// What a path is judged as.
#[derive(Clone, Copy, PartialEq)]
enum Subject {
    /// a build folder
    Folder,
    /// Agents keep worktrees in hidden folders of the home folder. Those are only a risk for
    /// folders nobody can check, and a worktree is checked with git. All other rules hold.
    Worktree,
}

/// npkill 1.0's sensitivity rules (core/services/files/files.service.js:75-178),
/// plus three extra purgeon rules marked (purgeon).
fn risk_reason(p: &Path, what: Subject) -> Option<&'static str> {
    let s = p.to_string_lossy().to_lowercase().replace('\\', "/");
    let home = std::env::var("HOME")
        .ok()
        .map(|h| h.to_lowercase().trim_end_matches('/').to_string());
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        if let Some(rel) = s.strip_prefix(&format!("{home}/")) {
            let under = |d: &str| rel == d || rel.starts_with(&format!("{d}/"));
            if under(".config") {
                return Some("Contains user configuration data (~/.config)");
            }
            if under(".local/share") {
                return Some("User data folder (~/.local/share)");
            }
            if under("library") {
                return Some("macOS user library (~/Library)");
            }
            if under(".cache") {
                return Some("System-wide cache directory (~/.cache)");
            }
            if under(".npm") || under(".pnpm") {
                return None;
            }
            if rel.starts_with('.') && what == Subject::Folder {
                return Some("Contains unsafe hidden folder");
            }
        }
    }
    let app = s
        .find("/applications/")
        .map(|i| &s[i + 14..])
        .and_then(|r| r.split('/').next())
        .is_some_and(|seg| seg.ends_with(".app"))
        && s.contains(".app/");
    if app {
        return Some("Inside macOS .app package");
    }
    if s.starts_with("//")
        && s.split('/')
            .any(|seg| seg.starts_with('.') && seg.len() > 1)
    {
        return Some("Hidden path in network share");
    }
    if s.contains("/appdata/roaming") {
        return Some("Inside Windows AppData Roaming folder");
    }
    if s.contains("/appdata/local")
        && !(s.contains("/.cache") || s.contains("/.npm") || s.contains("/.pnpm"))
    {
        return Some("Inside Windows AppData Local folder");
    }
    if s.contains("program files/") || s.contains("program files (x86)/") {
        return Some("Inside Program Files folder");
    }
    if s.contains(".app/") {
        return Some("Inside an .app bundle (purgeon)");
    }
    if s.contains("/extensions/") {
        return Some("Editor extension folder (purgeon)");
    }
    if s.contains("/lib/node_modules") {
        return Some("Global npm packages (purgeon)");
    }
    None
}

fn display_path(root: &Path, p: &Path) -> String {
    match p.strip_prefix(root) {
        Ok(r) if r.as_os_str().is_empty() => ".".into(),
        Ok(r) => r.display().to_string(),
        Err(_) => p.display().to_string(),
    }
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// When the project owning `nm` was last touched: newest mtime of the project
/// folder itself and its package.json / lockfiles (cheap: a handful of stats).
fn project_mtime(nm: &Path) -> Option<u64> {
    let proj = nm.parent()?;
    [
        "",
        "package.json",
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lockb",
        "bun.lock",
    ]
    .iter()
    .filter_map(|f| {
        fs::metadata(if f.is_empty() {
            proj.to_path_buf()
        } else {
            proj.join(f)
        })
        .ok()
    })
    .filter_map(|m| m.modified().ok())
    .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
    .map(|d| d.as_secs())
    .max()
}

/// Safe leaves projects alone that were changed this recently.
const RECENT_SECS: u64 = 7 * 86400;

/// When projects were really changed. `project_mtime` only looks at a few files, which is
/// cheap and what npkill's age is about, but it does not notice that somebody edited
/// `src/main.rs`. The TUI promises not to touch projects in use, so it also asks:
/// did the walk see a file below the project that was changed lately, and has anything
/// happened in the git repository it belongs to?
struct Ages {
    /// folder -> its newest file, only of folders where that was lately
    changed: BTreeMap<PathBuf, u64>,
    /// repository -> its last change
    repos: HashMap<PathBuf, u64>,
    /// folder -> the repository it is in
    repo_of: HashMap<PathBuf, Option<PathBuf>>,
}

impl Ages {
    fn new(changed: BTreeMap<PathBuf, u64>) -> Ages {
        let mut a = Ages {
            changed: BTreeMap::new(),
            repos: HashMap::new(),
            repo_of: HashMap::new(),
        };
        for (dir, &newest) in &changed {
            if let Some(repo) = a.repo_of(dir) {
                let t = a.repos.entry(repo).or_default();
                *t = newest.max(*t);
            }
        }
        a.changed = changed;
        a
    }

    /// The nearest folder with a `.git`, from `dir` upwards.
    fn repo_of(&mut self, dir: &Path) -> Option<PathBuf> {
        if let Some(known) = self.repo_of.get(dir) {
            return known.clone();
        }
        let repo = match is_checkout(dir) {
            true => {
                let t = self.repos.entry(dir.to_path_buf()).or_default();
                *t = worktree::activity(dir).unwrap_or(0).max(*t);
                Some(dir.to_path_buf())
            }
            false => dir.parent().and_then(|up| self.repo_of(up)),
        };
        self.repo_of.insert(dir.to_path_buf(), repo.clone());
        repo
    }

    /// The last change of the project in `dir`; `known` is what its own folder says.
    fn of(&mut self, dir: &Path, known: Option<u64>) -> Option<u64> {
        let below = (std::ops::Bound::Included(dir), std::ops::Bound::Unbounded);
        let below = self.changed.range::<Path, _>(below);
        let below = below.take_while(|c| c.0.starts_with(dir)).map(|c| *c.1);
        let below = below.max();
        let repo = self.repo_of(dir).and_then(|r| self.repos.get(&r).copied());
        [known, below, repo.filter(|&t| t > 0)]
            .into_iter()
            .flatten()
            .max()
    }
}

struct Hit {
    path: PathBuf,
    bytes: u64,
    mtime: Option<u64>,
    risky: bool,
}

impl Hit {
    fn json(&self) -> String {
        let age = self
            .mtime
            .map(|m| (now_secs().saturating_sub(m) / 86400).to_string())
            .unwrap_or("null".into());
        format!("{{\"path\":{},\"target\":{},\"bytes\":{},\"size\":{},\"risky\":{},\"project_mtime\":{},\"age_days\":{}}}",
            json_str(&self.path.to_string_lossy()), json_str(&self.path.file_name().unwrap_or_default().to_string_lossy()),
            self.bytes, json_str(&human(self.bytes)), self.risky,
            self.mtime.map(|m| m.to_string()).unwrap_or("null".into()), age)
    }
}

/// `--min-size` and `--older-than`.
fn passes(opts: &Opts, bytes: u64, mtime: Option<u64>) -> bool {
    if bytes < opts.min_size {
        return false;
    }
    if let Some(days) = opts.older_than_days {
        match mtime {
            Some(m) if now_secs().saturating_sub(m) >= days.saturating_mul(86400) => {}
            _ => return false,
        }
    }
    true
}

/// Sizes of unchanged node_modules folders are remembered between runs.
///
/// The signature is the mtime of the folder plus the mtime of the lockfile the
/// package manager writes *inside* node_modules on every install (npm, pnpm, yarn).
/// Folders without such a lockfile are never cached.
mod cache {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    const LOCKS: [&str; 4] = [
        ".package-lock.json",
        ".modules.yaml",
        ".yarn-state.yml",
        ".yarn-integrity",
    ];

    pub fn dir() -> Option<PathBuf> {
        file().and_then(|f| f.parent().map(Path::to_path_buf))
    }

    fn file() -> Option<PathBuf> {
        // The XDG spec: an empty or relative value counts as not set. The trash lives here
        // too, so it must never depend on the current directory.
        let absolute = |var| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let base =
            absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|h| h.join(".cache")))?;
        Some(base.join("purgeon").join("sizes.tsv"))
    }

    fn mix(h: u64, v: u64) -> u64 {
        (h ^ v).wrapping_mul(0x100_0000_01b3)
    }

    const INNER_DIRS: [&str; 5] = [".bin", ".vite", ".vite-temp", ".cache", ".vitest-cache"];
    const PROJECT_LOCKS: [&str; 6] = [
        "bun.lock",
        "bun.lockb",
        "pnpm-lock.yaml",
        "package-lock.json",
        "yarn.lock",
        "npm-shrinkwrap.json",
    ];

    fn stamp(h: u64, m: &fs::Metadata) -> u64 {
        mix(
            mix(h, (m.mtime() as u64) << 32 ^ m.mtime_nsec() as u64),
            m.size(),
        )
    }

    /// 0 = "don't cache". Only node_modules-style folders with a lockfile somewhere get a signature.
    pub fn signature(dir: &Path) -> u64 {
        let Ok(m) = fs::symlink_metadata(dir) else {
            return 0;
        };
        let mut h = stamp(0xcbf2_9ce4_8422_2325, &m);
        let mut any_lock = false;
        for (i, name) in LOCKS.iter().chain(INNER_DIRS.iter()).enumerate() {
            if let Ok(lm) = fs::symlink_metadata(dir.join(name)) {
                any_lock |= i < LOCKS.len();
                h = stamp(mix(h, i as u64 + 1), &lm);
            }
        }
        // Workspace packages / bun projects: use the nearest project lockfile up the tree.
        let mut p = dir.parent();
        for _ in 0..6 {
            let Some(d) = p else { break };
            let mut found = false;
            for (i, l) in PROJECT_LOCKS.iter().enumerate() {
                if let Ok(lm) = fs::symlink_metadata(d.join(l)) {
                    found = true;
                    h = stamp(mix(h, 100 + i as u64), &lm);
                }
            }
            if found {
                any_lock = true;
                break;
            }
            p = d.parent();
        }
        if any_lock {
            h.max(1)
        } else {
            0
        }
    }

    pub fn load() -> HashMap<PathBuf, (u64, u64)> {
        let mut m = HashMap::new();
        let Some(f) = file() else { return m };
        let Ok(text) = fs::read_to_string(f) else {
            return m;
        };
        for line in text.lines() {
            let mut it = line.splitn(3, '\t');
            if let (Some(sig), Some(bytes), Some(path)) = (it.next(), it.next(), it.next()) {
                if let (Ok(sig), Ok(bytes)) = (sig.parse(), bytes.parse()) {
                    m.insert(PathBuf::from(path), (sig, bytes));
                }
            }
        }
        m
    }

    /// Replace everything we knew below `root` with what this run measured.
    pub fn save(root: &Path, measured: &[(PathBuf, u64, u64)]) {
        let Some(f) = file() else { return };
        let mut all = load();
        all.retain(|p, _| !p.starts_with(root));
        for (p, sig, bytes) in measured {
            if *sig != 0 {
                all.insert(p.clone(), (*sig, *bytes));
            }
        }
        let mut out = String::with_capacity(all.len() * 100);
        for (p, (sig, bytes)) in &all {
            let ps = p.to_string_lossy();
            if !ps.contains('\n') && !ps.contains('\t') {
                out.push_str(&format!("{sig}\t{bytes}\t{ps}\n"));
            }
        }
        if let Some(dir) = f.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let tmp = f.with_extension(format!("tmp{}", std::process::id()));
        if fs::write(&tmp, out).is_ok() {
            let _ = fs::rename(&tmp, &f);
        }
    }
}

/// Run a search to completion and return every hit that passes the filters, sorted and limited.
/// With `--ndjson`, also streams each hit to stdout as soon as its size is known.
struct Collected {
    hits: Vec<Hit>,
    took: Duration,
    seen: usize,
    index: &'static str,
}

fn collect_all(opts: &Arc<Opts>) -> Collected {
    let (tx, rx) = channel();
    start_scan(opts.clone(), tx);
    let mut measured: Vec<(PathBuf, u64, u64)> = Vec::new();
    let mut hits: Vec<Hit> = Vec::new();
    let mut took = Duration::ZERO;
    let mut seen = 0usize;
    let mut index = "off";
    let stream = opts.format == Format::Ndjson;
    let mut out = io::stdout().lock();
    for ev in rx {
        match ev {
            Event::Index(i) => index = i,
            Event::Found(..) => seen += 1,
            Event::Known(_, path, sig, bytes, mtime) => {
                measured.push((path.clone(), sig, bytes));
                let h = Hit {
                    mtime,
                    risky: is_risky(&path),
                    path,
                    bytes,
                };
                if passes(opts, h.bytes, h.mtime) && (opts.include_sensitive || !h.risky) {
                    if stream && opts.npkill_format {
                        let _ = writeln!(
                            out,
                            "{{\"version\":1,\"result\":{}}}",
                            npkill_result(&h, None)
                        );
                        let _ = out.flush();
                    } else if stream {
                        let _ = writeln!(out, "{{\"event\":\"result\",{}", &h.json()[1..]);
                        let _ = out.flush();
                    }
                    hits.push(h);
                }
            }
            Event::ScanDone(d) => {
                took = d;
                break;
            }
            _ => {}
        }
    }
    if !opts.no_size && !opts.no_cache {
        cache::save(&opts.root, &measured);
    }
    match opts.sort {
        Sort::Size => hits.sort_by_key(|h| std::cmp::Reverse(h.bytes)),
        Sort::Path => hits.sort_by(|a, b| a.path.cmp(&b.path)),
        Sort::Age => hits.sort_by_key(|h| h.mtime.unwrap_or(0)),
        Sort::None => {}
    }
    if let Some(n) = opts.limit {
        hits.truncate(n);
    }
    Collected {
        hits,
        took,
        seen,
        index,
    }
}

// ───────────────────────────── batch modes ─────────────────────────────

/// One result in npkill 1.0's JSON shape (cli/services/json-output.service.js).
fn npkill_result(h: &Hit, deletion: Option<&Result<(), String>>) -> String {
    let risk = match risk_reason(&h.path, Subject::Folder) {
        Some(r) => format!("{{\"isSensitive\":true,\"reason\":{}}}", json_str(r)),
        None => "{\"isSensitive\":false}".to_string(),
    };
    let del = match deletion {
        None => String::new(),
        Some(Ok(())) => ",\"deletion\":{\"success\":true}".to_string(),
        Some(Err(e)) => format!(
            ",\"deletion\":{{\"success\":false,\"error\":{}}}",
            json_str(e)
        ),
    };
    format!(
        "{{\"path\":{},\"size\":{},\"projectModificationTime\":{},\"riskAnalysis\":{risk}{del}}}",
        json_str(&h.path.to_string_lossy()),
        h.bytes,
        h.mtime
            .map(|m| (m * 1000).to_string())
            .unwrap_or("null".into())
    )
}

fn npkill_document(results: &[String], took: Duration) -> String {
    format!(
        "{{\"version\":1,\"results\":[{}],\"meta\":{{\"resultsCount\":{},\"runDuration\":{}}}}}",
        results.join(","),
        results.len(),
        took.as_millis()
    )
}

fn run_scan(opts: &Arc<Opts>) -> i32 {
    let Collected {
        hits,
        took,
        seen,
        index,
    } = collect_all(opts);
    if opts.npkill_format && opts.format != Format::Text {
        let rs: Vec<String> = hits.iter().map(|h| npkill_result(h, None)).collect();
        if opts.format == Format::Json {
            println!("{}", npkill_document(&rs, took));
        }
        return 0;
    }
    let total: u64 = hits.iter().map(|h| h.bytes).sum();
    let mut out = io::BufWriter::new(io::stdout().lock());
    match opts.format {
        Format::Json => {
            let _ = write!(out, "{{\"root\":{},\"target\":{},\"count\":{},\"total_bytes\":{},\"total\":{},\"scanned_matches\":{},\"elapsed_ms\":{},\"index\":{},\"results\":[",
                json_str(&opts.root.to_string_lossy()), json_str(&target_names(opts)),
                hits.len(), total, json_str(&human(total)), seen, took.as_millis(), json_str(index));
            for (i, h) in hits.iter().enumerate() {
                let _ = write!(out, "{}{}", if i > 0 { "," } else { "" }, h.json());
            }
            let _ = writeln!(out, "]}}");
        }
        Format::Ndjson => {
            let _ = writeln!(
                out,
                "{{\"event\":\"done\",\"count\":{},\"total_bytes\":{},\"elapsed_ms\":{},\"index\":{}}}",
                hits.len(),
                total,
                took.as_millis(),
                json_str(index)
            );
        }
        Format::Text => {
            for h in &hits {
                let age = h
                    .mtime
                    .map(|m| format!("{:>5}d", now_secs().saturating_sub(m) / 86400))
                    .unwrap_or("     ?".into());
                let _ = writeln!(
                    out,
                    "{:>10}  {}  {}{}",
                    human(h.bytes),
                    age,
                    h.path.display(),
                    if h.risky { "  ⚠" } else { "" }
                );
            }
            let _ = out.flush();
            eprintln!(
                "{} folders, {} total, searched in {:.0?}{}",
                hits.len(),
                human(total),
                took,
                if index == "incremental" {
                    " (change journal)"
                } else {
                    ""
                }
            );
        }
    }
    0
}

/// Why a path must not be deleted (None = fine).
fn refuse_reason(opts: &Arc<Opts>, p: &Path) -> Option<String> {
    let request = Request {
        path: p.to_path_buf(),
        grounds: grounds(opts.force),
    };
    match check_deletable(opts, &request) {
        Err(NotDeletable::NotTarget) => Some(format!(
            "not one of the targets {} (use --force or -t)",
            target_names(opts)
        )),
        Err(e @ (NotDeletable::RulesFail(_) | NotDeletable::Checkout)) => {
            Some(format!("{e} (use --force)"))
        }
        Err(e) => Some(e.to_string()),
        Ok(_) if !opts.force && is_risky(p) => Some("risky location (use --force)".into()),
        Ok(_) => None,
    }
}

fn grounds(any_dir: bool) -> Grounds {
    match any_dir {
        true => Grounds::AnyDir,
        false => Grounds::Target,
    }
}

/// Measure sizes of `paths` in parallel.
fn measure(opts: &Arc<Opts>, paths: &[PathBuf]) -> Vec<u64> {
    let (tx, rx) = channel();
    start_search(opts.clone(), tx, Start::Measure(paths.to_vec()));
    let mut sizes = vec![0u64; paths.len()];
    for ev in rx {
        match ev {
            Event::Sized(id, b) => sizes[id] = b,
            Event::ScanDone(_) => break,
            _ => {}
        }
    }
    sizes
}

/// Delete `candidates` (already filtered/validated) and report. Returns exit code.
fn delete_and_report(
    opts: &Arc<Opts>,
    candidates: Vec<Hit>,
    refused: Vec<(PathBuf, String)>,
    any_dir: bool,
) -> i32 {
    let mut deleted: Vec<&Hit> = Vec::new(); // gone from the project
    let mut failed: Vec<(&Hit, String)> = Vec::new();
    let mut pending: u64 = 0; // bytes the background process still has to free
    let mut background = false;
    let mut freed: u64 = 0;
    let would: u64 = candidates.iter().map(|h| h.bytes).sum();
    let t0 = Instant::now();
    let dry_run = opts.world != World::Disk;
    if !dry_run {
        leave_on_signals();
        let request = |h: &Hit| Request {
            path: h.path.clone(),
            grounds: grounds(any_dir),
        };
        let requests: Vec<Request> = candidates.iter().map(request).collect();
        let mut each: Vec<u64> = vec![0; candidates.len()];
        let progress = is_tty(2);
        let mut drawn = Instant::now();
        delete_paths(opts, &requests, true, &mut |ev| match ev {
            Event::Freed(i, b) => {
                freed += b;
                each[i] += b;
                if progress && drawn.elapsed() >= Duration::from_millis(100) {
                    drawn = Instant::now();
                    let of = if would > 0 {
                        format!(" of {}", human(would.max(freed)))
                    } else {
                        String::new()
                    };
                    eprint!(
                        "\r\x1b[2K{}{of} freed · {:.1} s · Ctrl-C: finish in the background",
                        human(freed),
                        t0.elapsed().as_secs_f64()
                    );
                }
            }
            Event::Deleted(i, Ok(())) => deleted.push(&candidates[i]),
            Event::Deleted(i, Err(e)) => failed.push((&candidates[i], e)),
            Event::Pending(i) => {
                background = true;
                pending += candidates[i].bytes.saturating_sub(each[i]);
                deleted.push(&candidates[i]);
            }
            _ => {}
        });
        if progress {
            eprint!("\r\x1b[2K");
        }
    }
    let code = if LEAVE.load(SeqCst) {
        130
    } else if refused.is_empty() && failed.is_empty() {
        0
    } else {
        1
    };
    if opts.npkill_format && opts.format != Format::Text {
        let rs: Vec<String> = candidates
            .iter()
            .map(|h| {
                let r = match failed.iter().find(|(f, _)| f.path == h.path) {
                    Some((_, e)) => Err(e.clone()),
                    None => Ok(()),
                };
                npkill_result(h, Some(&r))
            })
            .collect();
        println!("{}", npkill_document(&rs, t0.elapsed()));
        return if code == 130 || !failed.is_empty() {
            code
        } else {
            0
        };
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    if opts.format == Format::Text {
        for h in &candidates {
            let state = if dry_run {
                "would delete"
            } else if deleted.iter().any(|d| d.path == h.path) {
                "deleted"
            } else {
                "FAILED"
            };
            let _ = writeln!(
                out,
                "{:>10}  {:<12}  {}",
                human(h.bytes),
                state,
                h.path.display()
            );
        }
        for (p, why) in &refused {
            let _ = writeln!(
                out,
                "{:>10}  {:<12}  {}  ({why})",
                "-",
                "refused",
                p.display()
            );
        }
        for (_, e) in &failed {
            let _ = writeln!(out, "error: {e}");
        }
        let _ = out.flush();
        if dry_run {
            eprintln!(
                "dry run: {} folders, {} would be freed",
                candidates.len(),
                human(would)
            );
        } else {
            eprintln!(
                "deleted {} folders, freed {} in {:.0?}{}",
                deleted.len(),
                human(freed),
                t0.elapsed(),
                match (background, pending) {
                    (false, _) => String::new(),
                    (true, 0) => "; the rest is being freed in the background".into(),
                    (true, b) => format!("; {} is still being freed in the background", human(b)),
                }
            );
        }
    } else {
        let list = |v: Vec<String>| v.join(",");
        let _ = writeln!(out,
            "{{\"dry_run\":{},\"background\":{},\"freed_bytes\":{},\"freed\":{},\"pending_bytes\":{},\"would_free_bytes\":{},\"elapsed_ms\":{},\"deleted\":[{}],\"would_delete\":[{}],\"refused\":[{}],\"failed\":[{}]}}",
            dry_run, background, freed, json_str(&human(freed)), pending, would, t0.elapsed().as_millis(),
            list(deleted.iter().map(|h| h.json()).collect()),
            list(if dry_run { candidates.iter().map(|h| h.json()).collect() } else { vec![] }),
            list(refused.iter().map(|(p, r)| format!("{{\"path\":{},\"reason\":{}}}", json_str(&p.to_string_lossy()), json_str(r))).collect()),
            list(failed.iter().map(|(h, e)| format!("{{\"path\":{},\"error\":{}}}", json_str(&h.path.to_string_lossy()), json_str(e))).collect()));
    }
    code
}

fn run_delete(opts: &Arc<Opts>) -> i32 {
    let mut ok: Vec<PathBuf> = Vec::new();
    let mut refused: Vec<(PathBuf, String)> = Vec::new();
    for p in &opts.paths {
        let abs = if p.is_absolute() {
            p.clone()
        } else {
            std::env::current_dir()
                .map(|c| c.join(p))
                .unwrap_or(p.clone())
        };
        // Canonicalize the parent only, so a symlinked final component is still detected.
        let abs = match (
            abs.parent().and_then(|d| fs::canonicalize(d).ok()),
            abs.file_name(),
        ) {
            (Some(d), Some(n)) => d.join(n),
            _ => abs,
        };
        match refuse_reason(opts, &abs) {
            None if !ok.contains(&abs) => ok.push(abs),
            None => {}
            Some(r) => refused.push((abs, r)),
        }
    }
    // Sizes: from the size cache when the folder is unchanged, else measured.
    let mut sizes: Vec<u64> = vec![0; ok.len()];
    let mut todo: Vec<usize> = Vec::new();
    for (i, p) in ok.iter().enumerate() {
        let sig = if opts.no_cache {
            0
        } else {
            cache::signature(p)
        };
        match opts.cache.get(p).filter(|(s, _)| *s == sig && sig != 0) {
            Some((_, b)) => sizes[i] = *b,
            None => todo.push(i),
        }
    }
    let want: Vec<PathBuf> = todo.iter().map(|&i| ok[i].clone()).collect();
    for (i, b) in todo.into_iter().zip(measure(opts, &want)) {
        sizes[i] = b;
    }
    let hits = ok
        .into_iter()
        .zip(sizes)
        .map(|(path, bytes)| Hit {
            mtime: project_mtime(&path),
            risky: is_risky(&path),
            path,
            bytes,
        })
        .collect();
    delete_and_report(opts, hits, refused, opts.force)
}

fn run_delete_all(opts: &Arc<Opts>) -> i32 {
    if !opts.yes && opts.world == World::Disk {
        die("delete-all needs -y (or --dry-run to preview)");
    }
    let hits = collect_all(opts).hits;
    let (risky, safe): (Vec<Hit>, Vec<Hit>) =
        hits.into_iter().partition(|h| h.risky && !opts.force);
    let refused = risky
        .into_iter()
        .map(|h| (h.path, "risky location (use --force)".to_string()))
        .collect();
    delete_and_report(opts, safe, refused, false)
}

// ───────────────────────────── terminal ─────────────────────────────

/// Drawing styled lines of the right width, and reading keys. Knows nothing of folders.
mod term {
    use super::*;

    #[derive(Clone, Copy, PartialEq)]
    pub enum Look {
        Color,
        /// NO_COLOR: only bold and dim
        Mono,
        /// the row under the cursor: reversed, and nothing that could make it hard to read.
        /// Only its bar has a color (not with NO_COLOR).
        Cursor {
            color: bool,
        },
    }

    #[derive(Clone, Copy)]
    pub enum BarColor {
        Size,
        /// the size of something that is not chosen
        Faint,
        Freed,
    }

    /// A styled line that never gets wider than `max` columns.
    pub struct Line {
        pub text: String,
        pub used: usize,
        max: usize,
        look: Look,
    }

    impl Line {
        pub fn new(max: usize, look: Look) -> Line {
            Line {
                text: String::new(),
                used: 0,
                max,
                look,
            }
        }

        pub fn room(&self) -> usize {
            self.max - self.used
        }

        pub fn under_cursor(&mut self) {
            self.look = Look::Cursor {
                color: self.look == Look::Color,
            };
        }

        /// The filled part of a bar.
        pub fn put_bar(&mut self, color: BarColor, text: &str) -> &mut Line {
            // A reversed cell shows its background color as the text color. A plain color would
            // be lost there: the bar would look like a hole in the row.
            let (sgr, reversed) = match color {
                BarColor::Size => ("35", "45"),
                BarColor::Faint => ("2", "100"),
                BarColor::Freed => ("32", "42"),
            };
            match self.look {
                Look::Cursor { .. } => self.put(reversed, text),
                _ => self.put(sgr, text),
            }
        }

        /// Add text in a style (SGR codes such as "1;36"), cut off where the line ends.
        pub fn put(&mut self, sgr: &str, text: &str) -> &mut Line {
            let text = trunc_right(&printable(text), self.room());
            if text.is_empty() {
                return self;
            }
            self.used += width(&text);
            let mut codes: Vec<&str> = sgr
                .split(';')
                .filter(|c| match self.look {
                    Look::Color => !c.is_empty(),
                    Look::Mono => matches!(*c, "1" | "2"),
                    Look::Cursor { color } => {
                        *c == "1" || (color && matches!(*c, "42" | "45" | "100"))
                    }
                })
                .collect();
            if matches!(self.look, Look::Cursor { .. }) {
                codes.push("7");
            }
            if codes.is_empty() {
                self.text.push_str(&text);
            } else {
                self.text
                    .push_str(&format!("\x1b[{}m{text}\x1b[0m", codes.join(";")));
            }
            self
        }
    }

    /// Folder names may hold anything. Characters that could steer the terminal are replaced.
    pub fn printable(s: &str) -> String {
        s.chars()
            .map(|c| match c {
                '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '�',
                c if c.is_control() => '�',
                c => c,
            })
            .collect()
    }

    /// How many terminal columns a character takes.
    pub fn char_width(c: char) -> usize {
        match c as u32 {
            // combining marks (macOS likes "o" + "¨"), joiners and variation selectors
            0x300..=0x36f | 0x200b..=0x200d | 0x20d0..=0x20ff | 0xfe00..=0xfe0f => 0,
            // East Asian wide and emoji
            0x1100..=0x115f
            | 0x2e80..=0x303e
            | 0x3041..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe30..=0xfe6f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1f64f
            | 0x1f680..=0x1f6ff
            | 0x1f900..=0x1faff
            | 0x20000..=0x3fffd => 2,
            _ => 1,
        }
    }

    pub fn width(s: &str) -> usize {
        s.chars().map(char_width).sum()
    }

    /// The start of `s`, at most `w` columns wide.
    pub fn trunc_right(s: &str, w: usize) -> String {
        if width(s) <= w {
            return s.to_string();
        }
        let mut left = w.saturating_sub(1);
        let mut out: String = s
            .chars()
            .take_while(|&c| {
                let fits = char_width(c) <= left;
                left = left.saturating_sub(char_width(c));
                fits
            })
            .collect();
        if w > 0 {
            out.push('…');
        }
        out
    }

    /// The end of `s`, at most `w` columns wide.
    pub fn trunc_left(s: &str, w: usize) -> String {
        if width(s) <= w {
            return s.to_string();
        }
        let mut left = w.saturating_sub(1);
        let mut from = s.len();
        for (i, c) in s.char_indices().rev() {
            if char_width(c) > left {
                break;
            }
            left -= char_width(c);
            from = i;
        }
        format!("{}{}", if w > 0 { "…" } else { "" }, &s[from..])
    }

    /// A bar of `part` out of `whole` in `w` columns: the filled part, and the columns left.
    pub fn bar(part: u64, whole: u64, w: usize) -> (String, usize) {
        let eighths = match whole {
            0 => 0,
            _ => (part.min(whole) as f64 / whole as f64 * (w * 8) as f64).round() as usize,
        };
        let eighths = eighths.max((part > 0 && w > 0) as usize); // something is never nothing
        let mut s = "█".repeat(eighths / 8);
        if eighths % 8 > 0 {
            s.push(['▏', '▎', '▍', '▌', '▋', '▊', '▉'][eighths % 8 - 1]);
        }
        (s, w - eighths.div_ceil(8))
    }

    /// One key press.
    #[derive(Clone, Copy, PartialEq, Debug)]
    pub enum Key {
        Up,
        Down,
        Left,
        Right,
        PageUp,
        PageDown,
        Home,
        End,
        Delete,
        Esc,
        Char(char),
    }

    pub fn parse_keys(mut bytes: &[u8]) -> Vec<Key> {
        const SEQUENCES: &[(&[u8], Key)] = &[
            (b"\x1b[A", Key::Up),
            (b"\x1bOA", Key::Up),
            (b"\x1b[B", Key::Down),
            (b"\x1bOB", Key::Down),
            (b"\x1b[C", Key::Right),
            (b"\x1bOC", Key::Right),
            (b"\x1b[D", Key::Left),
            (b"\x1bOD", Key::Left),
            (b"\x1b[5~", Key::PageUp),
            (b"\x1b[6~", Key::PageDown),
            (b"\x1b[H", Key::Home),
            (b"\x1bOH", Key::Home),
            (b"\x1b[1~", Key::Home),
            (b"\x1b[F", Key::End),
            (b"\x1bOF", Key::End),
            (b"\x1b[4~", Key::End),
            (b"\x1b[3~", Key::Delete),
        ];
        let mut keys = Vec::new();
        while let Some(&first) = bytes.first() {
            let used = if let Some((seq, key)) = SEQUENCES.iter().find(|s| bytes.starts_with(s.0)) {
                keys.push(*key);
                seq.len()
            } else if first == 0x1b {
                if bytes.len() == 1 {
                    keys.push(Key::Esc);
                }
                bytes.len() // an escape sequence we do not know: swallow it
            } else {
                let len = match first {
                    0xf0.. => 4,
                    0xe0.. => 3,
                    0xc0.. => 2,
                    _ => 1,
                }
                .min(bytes.len());
                if let Ok(s) = std::str::from_utf8(&bytes[..len]) {
                    keys.extend(s.chars().map(Key::Char));
                }
                len
            };
            bytes = &bytes[used..];
        }
        keys
    }

    pub fn stty(args: &[&str]) -> Option<String> {
        let out = Command::new("stty")
            .args(args)
            .stdin(Stdio::inherit())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

// ───────────────────────────── TUI ─────────────────────────────

/// The interactive mode. `run` is all that the rest of the program sees. `Tui` decides what
/// is offered, chosen and asked about, and draws it. It never deletes anything itself: folders
/// come in as events (`Tui::apply`), and `delete` hands what has to go to `delete_paths`.
mod tui {
    use super::term::*;
    use super::*;

    #[derive(PartialEq)]
    enum Status {
        Idle,
        Deleting,
        Deleted,
        /// gone, its space is being freed in the background
        Pending,
        /// gone with the folder it was in
        GoneAlong,
        Failed(String),
    }

    /// What step 1 chooses from.
    #[derive(Clone, PartialEq, Eq, Hash)]
    enum Kind {
        /// folders of this name
        Folder(String),
        /// whole git worktrees
        Worktree,
    }

    impl Kind {
        fn name(&self) -> &str {
            match self {
                Kind::Folder(name) => name,
                Kind::Worktree => "worktree",
            }
        }
    }

    struct Item {
        path: PathBuf,
        kind: Kind,
        bytes: Option<u64>,
        mtime: Option<u64>,
        status: Status,
        /// why apps may need it
        risk: Option<&'static str>,
        selected: bool,
        sig: u64,
        /// how much of it is deleted so far
        freed: u64,
        /// it is a git worktree
        tree: Option<Tree>,
    }

    struct Tree {
        branch: Option<String>,
        work: worktree::Work,
    }

    impl Item {
        /// What deleting it would lose.
        fn unsaved(&self) -> Option<String> {
            match &self.tree.as_ref()?.work {
                worktree::Work::Unsaved(what) => Some(what.clone()),
                worktree::Work::Checking => Some("not checked yet, kept if there is any".into()),
                worktree::Work::Saved => None,
            }
        }

        fn gone(&self) -> bool {
            matches!(
                self.status,
                Status::Deleted | Status::Pending | Status::GoneAlong
            )
        }

        /// On what grounds it may be deleted, and what the user agrees to by saying yes now.
        fn request(&self) -> Request {
            let grounds = match &self.tree {
                None => Grounds::Target,
                Some(t) => Grounds::Worktree {
                    agreed: match &t.work {
                        worktree::Work::Unsaved(what) => Some(what.clone()),
                        // Nobody can agree to what is not known yet: the last check decides.
                        worktree::Work::Checking | worktree::Work::Saved => None,
                    },
                },
            };
            Request {
                path: self.path.clone(),
                grounds,
            }
        }
    }

    /// Folders to delete, by id, as they were when the user was asked.
    type Batch = Vec<(usize, Request)>;

    /// What an event means for the screen.
    #[derive(Default)]
    struct Redraw {
        now: bool,
        sort: bool,
    }

    enum Prompt {
        None,
        Filter(String),
        Confirm(Batch),
        Help,
    }

    struct Tui {
        opts: Arc<Opts>,
        items: Vec<Item>,
        order: Vec<usize>, // visible items, sorted
        cursor: usize,     // index into `order`
        scroll: usize,
        sort: Sort,
        filter: String,
        prompt: Prompt,
        scanning: bool,
        took: Duration,
        started: Instant,
        quitting: bool,
        tx: Sender<Event>,
        /// results came from the change journal
        journal: bool,
        /// rows in the list when it was last drawn
        list_h: usize,
        step: Step,
        groups: Vec<Group>,
        /// the types chosen in step 1
        chosen: HashSet<Kind>,
        at_kind: KindRow,
        amount: Amount,
        /// what Safe or Unsafe picked: step 3 shows nothing else
        only: Option<HashSet<usize>>,
        home: Option<PathBuf>,
        color: bool,
    }

    impl Tui {
        fn new(opts: Arc<Opts>, tx: Sender<Event>) -> Tui {
            let home = match opts.world {
                World::Demo => Some(PathBuf::from(demo::HOME)),
                _ => std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok()),
            };
            let groups = groups(&opts);
            let from_start = if opts.select_all { groups.len() } else { 1 };
            let chosen = groups[..from_start].iter().flat_map(|g| g.kinds.clone());
            let chosen: HashSet<Kind> = chosen.collect();
            Tui {
                step: match opts.targets_from {
                    TargetsFrom::Names => Step::Amount, // `-t` has answered step 1
                    _ => Step::Kinds,
                },
                groups,
                chosen,
                at_kind: KindRow::Group(0),
                amount: Amount::Safe,
                only: None,
                sort: opts.sort,
                opts,
                items: Vec::new(),
                order: Vec::new(),
                cursor: 0,
                scroll: 0,
                filter: String::new(),
                prompt: Prompt::None,
                scanning: true,
                took: Duration::ZERO,
                started: Instant::now(),
                quitting: false,
                tx,
                journal: false,
                list_h: 1,
                home,
                color: std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
            }
        }

        /// Take in what the scan, a delete or the keyboard has to say.
        fn apply(&mut self, ev: Event) -> Redraw {
            let (mut now, mut sort) = (false, false);
            match ev {
                Event::Found(id, path, sig) => {
                    let risk = risk_reason(&path, Subject::Folder);
                    self.add(id, Kind::Folder(name_of(&path)), path, risk).sig = sig;
                    sort = true;
                }
                Event::Worktree(id, w) => {
                    let risk = risk_reason(&w.path, Subject::Worktree);
                    let it = self.add(id, Kind::Worktree, w.path, risk);
                    it.mtime = w.mtime;
                    it.tree = Some(Tree {
                        branch: w.branch,
                        work: worktree::Work::Checking,
                    });
                    sort = true;
                }
                Event::Known(id, _, _, bytes, mtime) => {
                    let it = &mut self.items[id];
                    (it.bytes, it.mtime) = (Some(bytes), mtime);
                    sort = true;
                }
                Event::Checked(id, work) => {
                    if let Some(t) = &mut self.items[id].tree {
                        t.work = work;
                    }
                }
                Event::Index(how) => self.journal = how == "incremental",
                Event::ScanDone(took) => {
                    (self.scanning, self.took) = (false, took);
                    now = true;
                }
                Event::Key(k) => {
                    self.handle_keys(&k);
                    now = true;
                }
                Event::Freed(id, bytes) => self.items[id].freed += bytes,
                Event::Pending(id) => {
                    self.gone(id, Status::Pending);
                    now = true;
                }
                Event::Deleted(id, result) => {
                    match result {
                        Ok(()) => self.gone(id, Status::Deleted),
                        Err(why) => {
                            // The row says which folder: leave the room to the reason.
                            let it = &mut self.items[id];
                            let path = format!("{}: ", it.path.display());
                            let why = why.strip_prefix(&path).unwrap_or(&why).to_string();
                            it.status = Status::Failed(why);
                        }
                    }
                    now = true;
                }
                // only between the walk and `start_scan`
                Event::Sized(..) | Event::Repo(_) | Event::Closed | Event::Changed(..) => {}
            }
            Redraw { now, sort }
        }

        fn add(
            &mut self,
            id: usize,
            kind: Kind,
            path: PathBuf,
            risk: Option<&'static str>,
        ) -> &mut Item {
            if self.items.len() <= id {
                // ids may arrive out of order: one without a path is not there yet
                self.items.resize_with(id + 1, || Item {
                    path: PathBuf::new(),
                    kind: Kind::Folder(String::new()),
                    bytes: None,
                    mtime: None,
                    status: Status::Idle,
                    risk: None,
                    selected: false,
                    sig: 0,
                    freed: 0,
                    tree: None,
                });
            }
            let it = &mut self.items[id];
            (it.path, it.kind, it.risk) = (path, kind, risk);
            it.selected = self.opts.select_all && risk.is_none();
            it
        }

        fn is_idle(&self, i: usize) -> bool {
            self.items[i].status == Status::Idle
        }

        /// Found, not hidden as something apps need, and let through by `--min-size` and
        /// `--older-than`.
        fn offered(&self, i: usize) -> bool {
            let it = &self.items[i];
            !it.path.as_os_str().is_empty()
                && (self.opts.include_sensitive || it.risk.is_none())
                && (!self.is_idle(i) || passes(&self.opts, it.bytes.unwrap_or(0), it.mtime))
        }

        /// In the list of step 3?
        fn visible(&self, i: usize) -> bool {
            let path = || self.items[i].path.to_string_lossy().to_lowercase();
            self.offered(i)
                && self.chosen.contains(&self.items[i].kind)
                && self.only.as_ref().is_none_or(|o| o.contains(&i))
                && (self.filter.is_empty() || path().contains(&self.filter.to_lowercase()))
        }

        /// What deleting it would lose, as far as we know: its own work, or that of a worktree
        /// somebody has put inside a build folder.
        fn unsaved(&self, i: usize) -> Option<String> {
            let it = &self.items[i];
            if it.tree.is_some() {
                return it.unsaved();
            }
            let inside = |o: &Item| {
                o.tree.is_some() && o.status == Status::Idle && o.path.starts_with(&it.path)
            };
            let mut inside = self.items.iter().filter(|o| inside(o));
            inside.find_map(|o| Some(format!("{} in worktree {}", o.unsaved()?, name_of(&o.path))))
        }

        fn deleting(&self) -> usize {
            let deleting = |i: &&Item| i.status == Status::Deleting;
            self.items.iter().filter(deleting).count()
        }

        fn freed(&self) -> u64 {
            self.items.iter().map(|i| i.freed).sum()
        }

        /// How much space there will be when the deletes so far are done. One that failed only
        /// counts with what it did free.
        fn goal(&self) -> u64 {
            let goal = |i: &Item| match i.status {
                Status::Deleting | Status::Deleted | Status::Pending => {
                    i.bytes.unwrap_or(0).max(i.freed)
                }
                _ => i.freed,
            };
            self.items.iter().map(goal).sum()
        }

        /// `ids` without what goes along with another of them: the build folders in a worktree,
        /// and a worktree that somebody has put in a build folder.
        fn outermost(&self, ids: &[usize]) -> Vec<usize> {
            let is_tree = |i: usize| self.items[i].tree.is_some();
            let path = |&i: &usize| self.items[i].path.as_path();
            let trees = ids.iter().filter(|&&i| is_tree(i));
            let trees: HashSet<&Path> = trees.map(path).collect();
            if trees.is_empty() {
                return ids.to_vec(); // build folders are never inside each other
            }
            let all: HashSet<&Path> = ids.iter().map(path).collect();
            let free = |i: &usize| {
                let outer = if is_tree(*i) { &all } else { &trees };
                !path(i).ancestors().skip(1).any(|a| outer.contains(a))
            };
            ids.iter().copied().filter(free).collect()
        }

        fn resort(&mut self) {
            let keep = self.order.get(self.cursor).copied();
            self.order = (0..self.items.len()).filter(|&i| self.visible(i)).collect();
            let items = &self.items;
            match self.sort {
                Sort::Size => self.order.sort_by(|&a, &b| {
                    items[b]
                        .bytes
                        .unwrap_or(0)
                        .cmp(&items[a].bytes.unwrap_or(0))
                        .then(a.cmp(&b))
                }),
                Sort::Path => self
                    .order
                    .sort_by(|&a, &b| items[a].path.cmp(&items[b].path)),
                Sort::Age => self.order.sort_by(|&a, &b| {
                    items[a]
                        .mtime
                        .unwrap_or(u64::MAX)
                        .cmp(&items[b].mtime.unwrap_or(u64::MAX))
                        .then(a.cmp(&b))
                }),
                Sort::None => {}
            }
            self.cursor = keep
                .and_then(|k| self.order.iter().position(|&i| i == k))
                .unwrap_or(self.cursor.min(self.order.len().saturating_sub(1)));
        }

        fn selected_ids(&self) -> Vec<usize> {
            self.order
                .iter()
                .copied()
                .filter(|&i| self.items[i].selected && self.is_idle(i))
                .collect()
        }

        fn resort_from_top(&mut self) {
            self.order.clear();
            self.cursor = 0;
            self.resort();
        }

        /// Space/d: delete the selection, or the current row if nothing is selected.
        fn request_delete(&mut self) {
            let sel = self.selected_ids();
            if sel.is_empty() {
                let Some(&id) = self.order.get(self.cursor) else {
                    return;
                };
                if !self.is_idle(id) {
                    return;
                }
                self.delete_or_ask(vec![id]);
            } else {
                self.delete_or_ask(sel);
            }
        }

        /// One folder goes right away, like in npkill. Several, or unsaved work, only after a yes.
        fn delete_or_ask(&mut self, ids: Vec<usize>) {
            match ids[..] {
                [one] if self.unsaved(one).is_none() => self.start_delete(self.batch(&ids)),
                _ => self.ask(ids),
            }
        }

        /// Choose or unchoose the row under the cursor.
        fn toggle_row(&mut self) {
            if let Some(&id) = self.order.get(self.cursor) {
                let it = &mut self.items[id];
                it.selected = !it.selected && it.status == Status::Idle;
            }
        }

        /// The folders of `ids` that can still go, each with its grounds.
        fn batch(&self, ids: &[usize]) -> Batch {
            let ids = self.outermost(ids).into_iter();
            ids.filter(|&i| self.is_idle(i))
                .map(|i| (i, self.items[i].request()))
                .collect()
        }

        fn start_delete(&mut self, mut batch: Batch) {
            batch.retain(|(id, _)| self.items[*id].status == Status::Idle);
            if batch.is_empty() {
                return;
            }
            let mut sizes = Vec::new();
            for (id, _) in &batch {
                let it = &mut self.items[*id];
                (it.status, it.selected) = (Status::Deleting, false);
                sizes.push(it.bytes.unwrap_or(0));
            }
            delete(self.opts.clone(), batch, sizes, self.tx.clone());
        }

        fn ask(&mut self, ids: Vec<usize>) {
            let mut batch = self.batch(&ids);
            // What would lose work goes first, so it cannot hide below the end of the list.
            batch.sort_by_key(|&(i, _)| self.unsaved(i).is_none());
            self.prompt = Prompt::Confirm(batch);
        }

        /// A folder is out of its project. What it means for the others: those inside it went
        /// along, and a worktree is smaller without one of its folders.
        fn gone(&mut self, id: usize, status: Status) {
            let path = std::mem::take(&mut self.items[id].path);
            let bytes = self.items[id].bytes.unwrap_or(0);
            for it in self.items.iter_mut().filter(|i| i.status == Status::Idle) {
                if it.path.starts_with(&path) {
                    it.selected = false;
                    it.status = Status::GoneAlong;
                } else if it.tree.is_some() && path.starts_with(&it.path) {
                    it.bytes = it.bytes.map(|b| b.saturating_sub(bytes));
                }
            }
            self.items[id].path = path;
            self.items[id].status = status;
        }

        fn toggle_all(&mut self) {
            let idle: Vec<usize> = self
                .order
                .iter()
                .copied()
                .filter(|&i| self.is_idle(i))
                .collect();
            let all = idle.iter().all(|&i| self.items[i].selected);
            for i in idle {
                self.items[i].selected = !all;
            }
        }

        fn handle_keys(&mut self, bytes: &[u8]) {
            for key in parse_keys(bytes) {
                match self.prompt {
                    Prompt::None => match self.step {
                        Step::Kinds => self.kinds_key(key),
                        Step::Amount => self.amount_key(key),
                        Step::List => self.list_key(key),
                    },
                    Prompt::Filter(_) => self.filter_key(key),
                    Prompt::Confirm(_) => {
                        let prompt = std::mem::replace(&mut self.prompt, Prompt::None);
                        if let (Prompt::Confirm(batch), Key::Char('y' | 'Y')) = (prompt, key) {
                            self.start_delete(batch);
                        }
                    }
                    Prompt::Help => self.prompt = Prompt::None,
                }
            }
        }

        /// Typing a filter: the list follows every letter, and the arrows still move in it.
        fn filter_key(&mut self, key: Key) {
            let Prompt::Filter(text) = &mut self.prompt else {
                return;
            };
            match key {
                Key::Char('\r' | '\n') => {
                    self.prompt = Prompt::None;
                    return;
                }
                Key::Esc | Key::Char('\x03') => {
                    self.prompt = Prompt::None;
                    self.filter.clear();
                }
                Key::Char('\x7f' | '\x08') => {
                    text.pop();
                    self.filter = text.clone();
                }
                Key::Char(c) if !c.is_control() => {
                    text.push(c);
                    self.filter = text.clone();
                }
                Key::Char(_) => return,
                _ => return self.move_cursor(key),
            }
            self.resort();
        }

        fn move_cursor(&mut self, key: Key) {
            let last = self.order.len().saturating_sub(1);
            self.cursor = match key {
                Key::Up => self.cursor.saturating_sub(1),
                Key::Down => (self.cursor + 1).min(last),
                Key::PageUp => self.cursor.saturating_sub(self.list_h),
                Key::PageDown => (self.cursor + self.list_h).min(last),
                Key::Home => 0,
                Key::End => last,
                _ => self.cursor,
            };
        }

        fn list_key(&mut self, key: Key) {
            match key {
                Key::Up | Key::Char('k') => self.move_cursor(Key::Up),
                Key::Down | Key::Char('j') => self.move_cursor(Key::Down),
                Key::PageUp | Key::Char('u' | '\x15') => self.move_cursor(Key::PageUp),
                Key::PageDown | Key::Char('\x04') => self.move_cursor(Key::PageDown),
                Key::Home | Key::Char('g') => self.move_cursor(Key::Home),
                Key::End | Key::Char('G') => self.move_cursor(Key::End),
                // Safe and Unsafe: a checklist. Space only chooses, and Enter asks.
                Key::Char(' ' | 't' | 'v') if self.only.is_some() => self.toggle_row(),
                Key::Delete | Key::Char('d' | '\r' | '\n') if self.only.is_some() => {
                    let ids = self.selected_ids();
                    if !ids.is_empty() {
                        self.ask(ids);
                    }
                }
                Key::Delete | Key::Char(' ' | 'd') => self.request_delete(),
                Key::Char('t' | 'v') => {
                    self.toggle_row();
                    self.move_cursor(Key::Down);
                }
                Key::Char('a') => self.toggle_all(),
                Key::Char('s') => {
                    self.sort = match self.sort {
                        Sort::Size => Sort::Path,
                        Sort::Path => Sort::Age,
                        Sort::Age => Sort::None,
                        Sort::None => Sort::Size,
                    };
                    self.resort_from_top(); // a new order is read from its start
                }
                Key::Char('/') => {
                    self.filter.clear();
                    self.prompt = Prompt::Filter(String::new());
                    self.resort();
                }
                Key::Char('?') => self.prompt = Prompt::Help,
                Key::Char('o') => self.open_project(),
                Key::Esc if !self.filter.is_empty() => {
                    self.filter.clear();
                    self.resort();
                }
                Key::Esc | Key::Left => self.back_to_amount(),
                Key::Char('q' | '\x03') => self.quitting = true,
                Key::Right | Key::Char(_) => {}
            }
        }

        fn open_project(&self) {
            if self.opts.world == World::Demo {
                return;
            }
            let project = self
                .order
                .get(self.cursor)
                .and_then(|&id| self.items[id].path.parent());
            if let Some(project) = project {
                let opener = if cfg!(target_os = "macos") {
                    "open"
                } else {
                    "xdg-open"
                };
                let _ = Command::new(opener)
                    .arg(project)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }

        /// How many folders, and how big together. What lies in a worktree counts once.
        fn sum(&self, ids: &[usize]) -> (usize, u64) {
            self.outermost(ids).iter().fold((0, 0), |(n, b), &i| {
                (n + 1, b + self.items[i].bytes.unwrap_or(0))
            })
        }

        fn line(&self, max: usize) -> Line {
            Line::new(max, if self.color { Look::Color } else { Look::Mono })
        }

        /// One line with something at both ends. The right side goes first when room is short.
        fn sides(
            &self,
            cols: usize,
            left: impl FnOnce(&mut Line),
            right: impl FnOnce(&mut Line),
        ) -> String {
            let mut r = self.line(cols.saturating_sub(12));
            right(&mut r);
            let mut l = self.line(cols.saturating_sub(r.used + 2));
            left(&mut l);
            let gap = cols.saturating_sub(l.used + r.used + 1);
            format!("{}{}{}", l.text, " ".repeat(gap), r.text)
        }

        fn spinner(&self) -> &'static str {
            ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
                [(self.started.elapsed().as_millis() / 80) as usize % 10]
        }

        /// The full path, with the home folder as `~`.
        fn full_path(&self, p: &Path) -> String {
            match self.home.as_deref().and_then(|h| p.strip_prefix(h).ok()) {
                Some(rel) if rel.as_os_str().is_empty() => "~".into(),
                Some(rel) => format!("~/{}", rel.display()),
                None => p.display().to_string(),
            }
        }

        // ── step 1: which types ──

        /// Everything found that is still there and may be offered, by type.
        fn by_kind(&self) -> HashMap<&Kind, Vec<usize>> {
            let mut kinds: HashMap<&Kind, Vec<usize>> = HashMap::new();
            for (i, it) in self.items.iter().enumerate() {
                if self.is_idle(i) && self.offered(i) {
                    kinds.entry(&it.kind).or_default().push(i);
                }
            }
            kinds
        }

        /// The rows of step 1: groups with their types below them, biggest first.
        fn kind_rows(&self, kinds: &HashMap<&Kind, Vec<usize>>) -> Vec<KindRow> {
            let mut rows = Vec::new();
            for (g, group) in self.groups.iter().enumerate() {
                let mut found: Vec<(&Kind, u64)> = group
                    .kinds
                    .iter()
                    .filter_map(|k| Some((k, self.sum(kinds.get(k)?).1)))
                    .collect();
                if group.always || !found.is_empty() {
                    rows.push(KindRow::Group(g));
                }
                if group.open && !group.solo {
                    found.sort_by_key(|f| std::cmp::Reverse(f.1));
                    rows.extend(found.iter().map(|f| KindRow::Kind(f.0.clone())));
                }
            }
            rows
        }

        fn kind_cursor(&self, rows: &[KindRow]) -> usize {
            rows.iter().position(|r| *r == self.at_kind).unwrap_or(0)
        }

        /// The types a row of step 1 stands for.
        fn kinds_of<'a>(&'a self, row: &'a KindRow) -> &'a [Kind] {
            match row {
                KindRow::Group(g) => &self.groups[*g].kinds,
                KindRow::Kind(k) => std::slice::from_ref(k),
            }
        }

        /// Choose all of `kinds`, or none when all are chosen already.
        fn toggle_kinds(&mut self, kinds: Vec<Kind>) {
            if kinds.iter().all(|k| self.chosen.contains(k)) {
                kinds.iter().for_each(|k| {
                    self.chosen.remove(k);
                });
            } else {
                self.chosen.extend(kinds);
            }
        }

        fn kinds_key(&mut self, key: Key) {
            let rows = self.kind_rows(&self.by_kind());
            let at = self.kind_cursor(&rows);
            match key {
                Key::Up | Key::Char('k') => self.at_kind = rows[at.saturating_sub(1)].clone(),
                Key::Down | Key::Char('j') => {
                    self.at_kind = rows[(at + 1).min(rows.len() - 1)].clone()
                }
                Key::Char(' ' | 't' | 'v') => {
                    let kinds = self.kinds_of(&rows[at]).to_vec();
                    self.toggle_kinds(kinds);
                }
                Key::Char('a') => {
                    let kinds: Vec<Kind> = rows
                        .iter()
                        .flat_map(|r| self.kinds_of(r).to_vec())
                        .collect();
                    self.toggle_kinds(kinds);
                }
                Key::Left | Key::Right => {
                    if let KindRow::Group(g) = rows[at] {
                        self.groups[g].open = key == Key::Right;
                    }
                }
                Key::Char('\r' | '\n') if !self.chosen.is_empty() => self.step = Step::Amount,
                Key::Esc | Key::Char('q' | '\x03') => self.quitting = true,
                _ => {}
            }
        }

        /// Everything of the chosen types.
        fn chosen_ids(&self) -> Vec<usize> {
            (0..self.items.len())
                .filter(|&i| {
                    self.is_idle(i) && self.offered(i) && self.chosen.contains(&self.items[i].kind)
                })
                .collect()
        }

        fn kinds_body(&self, h: usize, cols: usize) -> Vec<String> {
            let kinds = self.by_kind();
            let rows = self.kind_rows(&kinds);
            let at = self.kind_cursor(&rows);
            let name_w = rows
                .iter()
                .map(|r| match r {
                    KindRow::Group(g) => width(self.groups[*g].name),
                    KindRow::Kind(k) => width(k.name()) + 3,
                })
                .max()
                .unwrap_or(0)
                .min(cols / 2);
            // Rows of one type have a bar; groups only add those up.
            let single = |r: &KindRow| match r {
                KindRow::Group(g) => self.groups[*g].solo,
                KindRow::Kind(_) => true,
            };
            let biggest = rows
                .iter()
                .filter(|r| single(r))
                .filter_map(|r| Some(self.sum(kinds.get(&self.kinds_of(r)[0])?).1))
                .max()
                .unwrap_or(0);
            let lines = rows.iter().enumerate().map(|(i, row)| {
                let names = self.kinds_of(row);
                let ids: Vec<usize> = names
                    .iter()
                    .filter_map(|k| kinds.get(k))
                    .flatten()
                    .copied()
                    .collect();
                let (n, bytes) = self.sum(&ids);
                let on = names.iter().filter(|k| self.chosen.contains(*k)).count();
                let mut l = self.line(cols);
                if i == at {
                    l.under_cursor();
                }
                l.put("1;36", if i == at { "▸ " } else { "  " });
                let (sgr, name) = match row {
                    KindRow::Group(g) => {
                        let group = &self.groups[*g];
                        let fold = match (group.solo, group.open) {
                            (true, _) => "  ",
                            (_, true) => "▼ ",
                            (_, false) => "▶ ",
                        };
                        l.put("2", fold);
                        ("1", group.name)
                    }
                    KindRow::Kind(k) => {
                        let last = !matches!(rows.get(i + 1), Some(KindRow::Kind(_)));
                        l.put("2", if last { "  └─ " } else { "  ├─ " });
                        ("", k.name())
                    }
                };
                let (mark_sgr, mark) = match on {
                    0 => ("2", "○"),
                    _ if on == names.len() => ("1;36", "●"),
                    _ => ("36", "◐"),
                };
                l.put(mark_sgr, mark).put("", " ");
                let left = (name_w + 6).saturating_sub(l.used);
                let name = trunc_right(name, left);
                l.put(if on > 0 { sgr } else { "2" }, &name);
                l.put("", &" ".repeat((name_w + 6).saturating_sub(l.used)));
                if n == 0 {
                    let none = if self.scanning { "…" } else { "none found" };
                    l.put("2", &format!("  {none:>10}"));
                } else {
                    let size = match self.opts.no_size {
                        true => "-".into(),
                        false => human(bytes),
                    };
                    let sgr = if on > 0 { "1" } else { "2" };
                    l.put(sgr, &format!("  {size:>10}"));
                    l.put("2", &format!("  {:<12}", folders(n)));
                    if single(row) && cols >= 72 && !self.opts.no_size {
                        let (full, _) = bar(bytes, biggest, 16);
                        let color = if on > 0 {
                            BarColor::Size
                        } else {
                            BarColor::Faint
                        };
                        l.put_bar(color, &full);
                    }
                }
                if i == at {
                    l.put("", &" ".repeat(l.room()));
                }
                l.text
            });
            window(lines.collect(), at, h)
        }

        // ── step 2: how much of it ──

        /// What Safe or Unsafe would delete.
        fn preset(&self, how: Amount) -> Vec<usize> {
            let old =
                |m: Option<u64>| m.is_some_and(|m| now_secs().saturating_sub(m) >= RECENT_SECS);
            let ids = self.chosen_ids().into_iter().filter(|&i| {
                let it = &self.items[i];
                how == Amount::Unsafe
                    || (it.risk.is_none() && old(it.mtime) && self.unsaved(i).is_none())
            });
            self.outermost(&ids.collect::<Vec<_>>())
        }

        fn amount_key(&mut self, key: Key) {
            let at = AMOUNTS.iter().position(|a| *a == self.amount).unwrap_or(0);
            match key {
                Key::Up | Key::Char('k') => self.amount = AMOUNTS[at.saturating_sub(1)],
                Key::Down | Key::Char('j') => self.amount = AMOUNTS[(at + 1).min(2)],
                Key::Char('\r' | '\n') => self.go(self.amount),
                Key::Char('s') => self.go(Amount::Safe),
                Key::Char('u') => self.go(Amount::Unsafe),
                Key::Char('m') => self.go(Amount::Manual),
                Key::Esc | Key::Left => self.step = Step::Kinds,
                Key::Char('q' | '\x03') => self.quitting = true,
                _ => {}
            }
        }

        /// On to step 3: every folder of the chosen types, or a checklist of what a preset picks.
        fn go(&mut self, how: Amount) {
            self.amount = how;
            if how != Amount::Manual {
                let ids: HashSet<usize> = self.preset(how).into_iter().collect();
                if self.scanning || ids.is_empty() {
                    return; // the screen says so
                }
                for (i, it) in self.items.iter_mut().enumerate() {
                    it.selected = ids.contains(&i);
                }
                self.only = Some(ids);
            }
            self.step = Step::List;
            self.filter.clear();
            self.resort_from_top();
        }

        fn back_to_amount(&mut self) {
            if self.only.take().is_some() {
                // What a preset picked is not a choice for the list of Manual.
                let all = self.opts.select_all;
                for it in &mut self.items {
                    it.selected = all && it.risk.is_none() && it.status == Status::Idle;
                }
            }
            self.step = Step::Amount;
        }

        fn amount_body(&self, h: usize, cols: usize) -> Vec<String> {
            let chosen = self.chosen_ids();
            let unsaved = chosen.iter().filter(|&&i| self.unsaved(i).is_some());
            let unsaved = unsaved.count();
            let trees = self.chosen.contains(&Kind::Worktree);
            let mut lines = Vec::new();
            let mut at = 0;
            for how in AMOUNTS {
                let cursor = how == self.amount;
                if cursor {
                    at = lines.len();
                }
                let mut l = self.line(cols);
                if cursor {
                    l.under_cursor();
                }
                let name = match how {
                    Amount::Safe => "Safe",
                    Amount::Unsafe => "Unsafe",
                    Amount::Manual => "Manual",
                };
                l.put("1;36", if cursor { "▸ " } else { "  " });
                l.put("1", &format!("{name:<8}"));
                if how != Amount::Manual {
                    let (n, bytes) = self.sum(&self.preset(how));
                    if !self.opts.no_size {
                        l.put("1", &format!("{:>10}", human(bytes)));
                    }
                    l.put("", &format!("  {}", folders(n)));
                }
                if cursor {
                    l.put("", &" ".repeat(l.room()));
                }
                lines.push(l.text);
                if h < 8 {
                    continue; // no room to explain
                }
                let mut l = self.line(cols);
                l.put("", "          ");
                match how {
                    Amount::Safe if trees => {
                        l.put(
                            "2",
                            "Keeps projects changed in the last 7 days and worktrees with unsaved work",
                        );
                    }
                    Amount::Safe => {
                        l.put("2", "Keeps projects changed in the last 7 days");
                    }
                    Amount::Unsafe => {
                        if unsaved > 0 {
                            let what = match unsaved {
                                1 => "1 folder".into(),
                                n => format!("{n} folders"),
                            };
                            l.put("31", &format!("Unsaved work in {what} is lost. "));
                        }
                        l.put("2", "Everything of the types you chose");
                    }
                    Amount::Manual => {
                        l.put("2", "One list of everything: space deletes right away");
                    }
                }
                lines.push(l.text);
                if h >= 11 {
                    lines.push(String::new());
                }
            }
            window(lines, at, h)
        }

        /// Where the user is: done steps, this one, and what is left.
        fn stepper(&self, cols: usize) -> String {
            let mut l = self.line(cols);
            let now = match self.step {
                Step::Kinds => 0,
                Step::Amount => 1,
                Step::List => 2,
            };
            l.put("", " ");
            for (i, name) in ["Types", "How much", "Delete"].iter().enumerate() {
                if i > 0 {
                    l.put("2", " ── ");
                }
                let (sgr, mark) = match i.cmp(&now) {
                    std::cmp::Ordering::Less => ("32", "✓"),
                    std::cmp::Ordering::Equal => ("1;36", "●"),
                    std::cmp::Ordering::Greater => ("2", "○"),
                };
                l.put(sgr, &format!("{mark} {name}"));
            }
            l.text
        }

        /// The two lines below steps 1 and 2.
        fn step_details(&self, cols: usize) -> [String; 2] {
            let (mut a, mut b) = (self.line(cols), self.line(cols));
            let (n, bytes) = self.sum(&self.chosen_ids());
            if self.chosen.is_empty() {
                a.put("33", " Nothing chosen yet");
            } else if self.opts.no_size {
                a.put("1", &format!(" {} chosen", folders(n)));
            } else {
                a.put("1", &format!(" {}", human(bytes)))
                    .put("", &format!(" in {} chosen", folders(n)));
            }
            if self.step == Step::Amount {
                if self.scanning {
                    b.put(
                        "33",
                        " Still searching. Safe and Unsafe can be chosen when it is done",
                    );
                } else if self.amount != Amount::Manual && self.preset(self.amount).is_empty() {
                    b.put("33", " There is nothing to delete this way");
                }
                return [a.text, b.text];
            }
            let rows = self.kind_rows(&self.by_kind());
            b.put(
                "2",
                &match &rows[self.kind_cursor(&rows)] {
                    KindRow::Group(g) => format!(" {}", self.groups[*g].about),
                    KindRow::Kind(k) => format!(" {}", about_kind(k.name())),
                },
            );
            [a.text, b.text]
        }

        fn title(&self, cols: usize) -> String {
            self.sides(
                cols,
                |l| {
                    l.put("1;35", " purgeon");
                    let room = l.room().saturating_sub(2);
                    l.put(
                        "",
                        &format!("  {}", trunc_left(&self.full_path(&self.opts.root), room)),
                    );
                },
                |r| {
                    let world = match self.opts.world {
                        World::Disk => "",
                        World::DryRun => "DRY RUN, nothing is deleted   ",
                        World::Demo => "DEMO, nothing is real   ",
                    };
                    r.put("1;33", world);
                    if self.scanning {
                        let t = short_time(self.started.elapsed());
                        r.put("33", &format!("{} searching… {t}", self.spinner()));
                    } else {
                        let how = if self.journal { "rescanned" } else { "scanned" };
                        r.put("32", &format!("✓ {how} in {}", short_time(self.took)));
                    }
                },
            )
        }

        /// The headline: how much there is to win.
        fn totals(&self, cols: usize) -> String {
            let idle = |&i: &usize| self.is_idle(i);
            let left: Vec<usize> = self.order.iter().copied().filter(idle).collect();
            let (n, bytes) = self.sum(&left);
            let mut l = self.line(cols);
            if n == 0 && !self.order.is_empty() {
                l.put("1", " Nothing left to delete here");
            } else if self.only.is_some() {
                let (chosen, bytes) = self.sum(&self.selected_ids());
                let count = format!("{chosen} of {} will be deleted", folders(n));
                if chosen == 0 {
                    l.put("1", " Nothing chosen")
                        .put("", &format!(", {} left", folders(n)));
                } else if self.opts.no_size {
                    l.put("1", &format!(" {count}"));
                } else {
                    l.put("1", &format!(" {}", human(bytes)))
                        .put("", &format!(" in {count}"));
                }
            } else if self.opts.no_size {
                l.put("1", &format!(" {}", folders(n)))
                    .put("", " can be deleted");
            } else {
                l.put("1", &format!(" {}", human(bytes)))
                    .put("", &format!(" can be freed in {}", folders(n)));
            }
            let sensitive = self.items.iter().filter(|i| i.risk.is_some()).count();
            if sensitive > 0 && !self.opts.include_sensitive {
                l.put("2", &format!(" · {sensitive} sensitive hidden"));
            }
            l.text
        }

        /// What is going on right now: freed space, the selection, the filter. None = nothing.
        fn activity(&self, cols: usize) -> Option<String> {
            let mut parts: Vec<Vec<(&str, String)>> = Vec::new();
            let freed = self.freed();
            if self.deleting() > 0 {
                let of = self.goal();
                let (full, rest) = bar(freed, of, 20.min(cols / 4));
                parts.push(vec![
                    ("33", format!("{} freeing ", self.spinner())),
                    ("32", full),
                    ("2", "░".repeat(rest)),
                    ("", format!(" {} of {}", human(freed), human(of))),
                ]);
            } else if freed > 0 {
                parts.push(vec![("1;32", format!("✓ {} freed", human(freed)))]);
            }
            let failed: Vec<&String> = self
                .items
                .iter()
                .filter_map(|i| match &i.status {
                    Status::Failed(e) => Some(e),
                    _ => None,
                })
                .collect();
            match failed[..] {
                [] => {}
                [e] => parts.push(vec![
                    ("1;31", "✗ 1 failed".into()),
                    ("31", format!(": {e}")),
                ]),
                _ => parts.push(vec![("1;31", format!("✗ {} failed", failed.len()))]),
            }
            let (n, bytes) = self.sum(&self.selected_ids());
            if n > 0 && self.only.is_none() {
                let size = match self.opts.no_size {
                    true => String::new(),
                    false => format!(", {}", human(bytes)),
                };
                parts.push(vec![("1;36", format!("● {n} selected{size}"))]);
            }
            if !self.filter.is_empty() {
                parts.push(vec![
                    ("", "filter ".into()),
                    ("1;36", self.filter.clone()),
                    ("", format!(" ({})", folders(self.order.len()))),
                ]);
            }
            if parts.is_empty() {
                return None;
            }
            let mut l = self.line(cols);
            for (i, part) in parts.iter().enumerate() {
                l.put("", if i == 0 { " " } else { "   " });
                for (sgr, text) in part {
                    l.put(sgr, text);
                }
            }
            Some(l.text)
        }

        fn columns(&self, cols: usize) -> Columns {
            let name_w = |&i: &usize| width(self.items[i].kind.name());
            Columns {
                bar: match cols {
                    _ if self.opts.no_size => 0,
                    0..=71 => 0,
                    72..=99 => 6,
                    100..=129 => 10,
                    _ => 16,
                },
                age: cols >= 44,
                folder: match cols {
                    0..=59 => 0,
                    _ => self
                        .order
                        .iter()
                        .map(name_w)
                        .max()
                        .unwrap_or(0)
                        .clamp(6, 18),
                },
                biggest: self
                    .order
                    .iter()
                    .filter_map(|&i| self.items[i].bytes)
                    .max()
                    .unwrap_or(0),
            }
        }

        fn heading(&self, c: &Columns, cols: usize) -> String {
            let on = |s: Sort| if self.sort == s { "1" } else { "2" };
            let mark = |s: Sort, up: &'static str| if self.sort == s { up } else { "" };
            let mut l = self.line(cols);
            l.put(
                on(Sort::Size),
                &format!("    {:>9}", format!("{}SIZE", mark(Sort::Size, "▼ "))),
            );
            if c.bar > 0 {
                l.put("", &" ".repeat(c.bar + 2));
            }
            if c.age {
                let age = format!("AGE{}", mark(Sort::Age, " ▼"));
                l.put(on(Sort::Age), &format!("  {age:<9}"));
            }
            if c.folder > 0 {
                l.put("2", &format!("  {:<w$}", "FOLDER", w = c.folder));
            }
            l.put(
                on(Sort::Path),
                &format!("  PROJECT{}", mark(Sort::Path, " ▲")),
            );
            l.text
        }

        fn row(&self, id: usize, cursor: bool, c: &Columns, cols: usize) -> String {
            let it = &self.items[id];
            let mut l = self.line(cols);
            if cursor {
                l.under_cursor();
            }
            let gone = it.gone();
            let (mark_sgr, mark) = match &it.status {
                Status::Idle if matches!(self.prompt, Prompt::Confirm(_)) => ("1;31", "●"),
                Status::Idle if it.selected => ("1;36", "●"),
                Status::Idle => ("2", "○"),
                Status::Deleting => ("33", self.spinner()),
                Status::Deleted | Status::Pending | Status::GoneAlong => ("32", "✓"),
                Status::Failed(_) => ("1;31", "✗"),
            };
            l.put("", if cursor { "▸ " } else { "  " })
                .put(mark_sgr, mark);

            let size = match it.bytes {
                _ if self.opts.no_size => "-".into(),
                Some(b) => human(b),
                None => "…".into(),
            };
            let size_sgr = match it.bytes {
                _ if gone => "2",
                Some(b) if b >= 1 << 30 => "1",
                Some(b) if b >= 10 << 20 => "",
                _ => "2",
            };
            l.put(size_sgr, &format!(" {size:>9}"));

            if c.bar > 0 {
                l.put("", "  ");
                let bytes = it.bytes.unwrap_or(0);
                if it.status == Status::Deleting {
                    let (full, rest) = bar(it.freed, bytes, c.bar);
                    l.put_bar(BarColor::Freed, &full)
                        .put("2", &"░".repeat(rest));
                } else {
                    let show = if gone { 0 } else { bytes };
                    let (full, rest) = bar(show, c.biggest, c.bar);
                    l.put_bar(BarColor::Size, &full).put("", &" ".repeat(rest));
                }
            }
            if c.age {
                let (sgr, text) = match &it.status {
                    Status::Idle => ("", it.mtime.map(age_text).unwrap_or_default()),
                    Status::Deleting => ("33", "deleting".into()),
                    Status::Pending => ("32", "removed".into()),
                    Status::Deleted | Status::GoneAlong => ("32", "deleted".into()),
                    Status::Failed(_) => ("1;31", "failed".into()),
                };
                l.put(sgr, &format!("  {text:<9}"));
            }
            let name = it.kind.name();
            if c.folder > 0 {
                let short = trunc_right(name, c.folder);
                let pad = " ".repeat(c.folder - width(&short));
                l.put(if gone { "2" } else { "" }, &format!("  {short}{pad}"));
            }
            l.put("", "  ");
            if it.risk.is_some() || (!gone && self.unsaved(id).is_some()) {
                l.put("1;33", "⚠ ");
            }
            // The project's own name carries the row; the folders above it step back.
            let whole = c.folder == 0 || it.tree.is_some();
            let project = match it.path.parent() {
                Some(p) if !whole => display_path(&self.opts.root, p),
                _ => display_path(&self.opts.root, &it.path),
            };
            let project = trunc_left(&project, l.room());
            let own = match whole && it.tree.is_none() {
                true => project.trim_end_matches(name).trim_end_matches('/'),
                false => &project,
            };
            let split = own.rfind('/').map_or(0, |i| i + 1);
            let (above, own_name) = project.split_at(split);
            l.put("2", above).put(
                match (gone, it.selected) {
                    (true, _) => "2",
                    (_, true) => "1;36",
                    _ => "1",
                },
                own_name,
            );
            l.put("", &" ".repeat(l.room()));
            l.text
        }

        /// The middle of the screen: the folders, or what a prompt puts in their place.
        fn list(&mut self, h: usize, cols: usize) -> Vec<String> {
            let c = self.columns(cols);
            let text = |sgr: &str, s: &str| {
                let mut l = self.line(cols);
                l.put(sgr, s);
                l.text
            };
            if let Prompt::Help = self.prompt {
                let first = match self.only {
                    Some(_) => CHECKLIST_KEYS,
                    None => MANUAL_KEYS,
                };
                return first
                    .iter()
                    .chain(KEYS)
                    .map(|(key, what)| {
                        let mut l = self.line(cols);
                        l.put("1;36", &format!("   {key:<15}")).put("", what);
                        l.text
                    })
                    .collect();
            }
            if let Prompt::Confirm(batch) = &self.prompt {
                let ids: Vec<usize> = batch.iter().map(|b| b.0).collect();
                // Exactly what is about to go, also when it is scrolled out of the list.
                let n = if ids.len() > h { h - 1 } else { ids.len() };
                let mut out: Vec<String> = ids[..n]
                    .iter()
                    .map(|&i| self.row(i, false, &c, cols))
                    .collect();
                if n < ids.len() {
                    let (more, bytes) = self.sum(&ids[n..]);
                    out.push(text(
                        "2",
                        &format!("    … and {more} more, {}", human(bytes)),
                    ));
                }
                return out;
            }
            if self.order.is_empty() {
                let names = trunc_right(
                    &target_names(&self.opts).replace(',', ", "),
                    cols.saturating_sub(17),
                );
                return if self.scanning {
                    vec![text("2", &format!("   Looking for {names}"))]
                } else if !self.filter.is_empty() {
                    vec![text(
                        "",
                        "   No folder matches the filter. Press esc to clear it.",
                    )]
                } else {
                    vec![
                        text("1", "   Nothing to clean up here."),
                        text("2", &format!("   Looked for {names}")),
                        text(
                            "2",
                            "   Try another folder, or every profile: purgeon ~/code -p all",
                        ),
                    ]
                };
            }
            let n = self.order.len();
            self.scroll = self
                .scroll
                .min(self.cursor)
                .max((self.cursor + 1).saturating_sub(h))
                .min(n.saturating_sub(h));
            let bar_at = |row: usize| {
                // The part of the list on screen, as a scroll bar.
                let size = (h * h / n).max(1);
                let top = self.scroll * (h - size) / (n - h);
                if (top..top + size).contains(&row) {
                    "█"
                } else {
                    "│"
                }
            };
            (0..h.min(n))
                .map(|row| {
                    let at = self.scroll + row;
                    let line = self.row(self.order[at], at == self.cursor, &c, cols - cols.min(2));
                    if n <= h || cols < 8 {
                        return line;
                    }
                    let mut l = self.line(2);
                    l.put("2", &format!(" {}", bar_at(row)));
                    line + &l.text
                })
                .collect()
        }

        /// Two lines about the row under the cursor, or about what is being asked.
        fn details(&self, cols: usize) -> [String; 2] {
            let (mut a, mut b) = (self.line(cols), self.line(cols));
            if let Prompt::Confirm(batch) = &self.prompt {
                a.put("1;31", &format!(" {}", self.question(batch)));
                // For a worktree, exactly what a yes agrees to.
                let lost = |(i, r): &(usize, Request)| match &r.grounds {
                    Grounds::Worktree { agreed: Some(what) } => Some(what.clone()),
                    _ => self.unsaved(*i),
                };
                let lost: Vec<String> = batch.iter().filter_map(lost).collect();
                match &lost[..] {
                    [] => {}
                    [what] => {
                        b.put("1;31", &format!(" ⚠ Unsaved work: {what}."));
                    }
                    _ => {
                        let n = lost.len();
                        b.put("1;31", &format!(" ⚠ {n} folders have unsaved work."));
                    }
                }
                b.put("", " There is no undo.");
                return [a.text, b.text];
            }
            let it = match self.order.get(self.cursor) {
                Some(&i) if !matches!(self.prompt, Prompt::Help) => &self.items[i],
                _ => return [a.text, b.text],
            };
            a.put(
                "",
                &format!(
                    " {}",
                    trunc_left(&self.full_path(&it.path), cols.saturating_sub(1))
                ),
            );
            match &it.status {
                Status::Idle => {
                    let age = match it.mtime.map(age_text) {
                        Some(t) if t == "today" => " Project last changed today".into(),
                        Some(t) => format!(" Project last changed {t} ago"),
                        None => String::new(),
                    };
                    b.put("2", &age);
                    if let Some(t) = &it.tree {
                        let on = t.branch.as_ref().map(|b| format!("on branch {b}"));
                        b.put("2", &format!(", {}", on.unwrap_or("on no branch".into())));
                    }
                    match self.unsaved(self.order[self.cursor]) {
                        Some(what) => {
                            b.put("33", &format!(" ⚠ Unsaved work: {what}"));
                        }
                        None if it.tree.is_some() => {
                            b.put("32", ", all work is saved");
                        }
                        None => {}
                    }
                    if let Some(why) = it.risk {
                        b.put("33", &format!(" ⚠ Apps may need this: {why}"));
                    }
                }
                Status::Deleting => {
                    let (freed, of) = (human(it.freed), human(it.bytes.unwrap_or(0).max(it.freed)));
                    b.put("33", &format!(" Freeing its space: {freed} of {of}"));
                }
                Status::Pending => {
                    b.put("32", " Removed. Its space is being freed in the background");
                }
                Status::GoneAlong => {
                    b.put("32", " Gone with the folder it was in");
                }
                Status::Deleted if self.opts.world == World::DryRun => {
                    b.put("32", " Would have been deleted (dry run)");
                }
                Status::Deleted => {
                    b.put("32", " Deleted, and its space is free");
                }
                Status::Failed(e) => {
                    b.put("31", &format!(" Could not be deleted: {e}"));
                }
            }
            [a.text, b.text]
        }

        fn question(&self, batch: &[(usize, Request)]) -> String {
            let what = match batch {
                [(_, one)] => self.full_path(&one.path),
                _ => folders(batch.len()),
            };
            let bytes = batch.iter().filter_map(|b| self.items[b.0].bytes);
            let bytes: u64 = bytes.sum();
            let size = match self.opts.no_size {
                true => String::new(),
                false => format!(" ({})", human(bytes)),
            };
            let dry = match self.opts.world {
                World::Disk => "",
                World::DryRun => " (dry run)",
                World::Demo => " (demo)",
            };
            format!("Delete {what}{size}?{dry}")
        }

        /// The bottom line: the keys that matter now, and what they will do.
        fn keys(&self, compact: bool, cols: usize) -> String {
            let hint = |l: &mut Line, key: &str, what: &str| {
                let gap = if l.used == 0 { " " } else { "   " };
                if width(gap) + width(key) + 1 + width(what) <= l.room() {
                    l.put("", gap).put("1;36", key).put("", &format!(" {what}"));
                }
            };
            match &self.prompt {
                Prompt::Filter(t) => self.sides(
                    cols,
                    |l| {
                        l.put("1;36", " / ").put("1", t).put("", "▏");
                    },
                    |r| {
                        hint(r, "enter", "keep");
                        hint(r, "esc", "clear");
                    },
                ),
                Prompt::Confirm(batch) => {
                    let mut l = self.line(cols);
                    if compact {
                        let room = cols.saturating_sub(18);
                        l.put(
                            "1;31",
                            &trunc_right(&format!(" {}", self.question(batch)), room),
                        );
                    }
                    hint(&mut l, "y", "delete");
                    hint(&mut l, "n", "cancel");
                    l.text
                }
                Prompt::Help => {
                    let mut l = self.line(cols);
                    hint(&mut l, "any key", "back to the list");
                    l.text
                }
                Prompt::None if self.quitting && self.deleting() > 0 => {
                    let mut l = self.line(cols);
                    let what = folders(self.deleting());
                    l.put("33", &format!(" Leaving: {what} go on in the background…"));
                    l.text
                }
                Prompt::None => self.sides(
                    cols,
                    |l| {
                        match self.step {
                            Step::Kinds => {
                                if !self.chosen.is_empty() {
                                    hint(l, "enter", "next");
                                }
                                hint(l, "space", "choose");
                                hint(l, "↑↓", "move");
                                hint(l, "a", "all");
                                hint(l, "←→", "fold");
                                return hint(l, "q", "quit");
                            }
                            Step::Amount => {
                                hint(l, "enter", "next");
                                hint(l, "esc", "back");
                                hint(l, "↑↓", "move");
                                return hint(l, "q", "quit");
                            }
                            Step::List => {}
                        }
                        let selected = self.selected_ids().len();
                        let current = self.order.get(self.cursor).map(|&i| &self.items[i].status);
                        if self.only.is_some() {
                            if selected > 0 {
                                hint(l, "enter", &format!("delete {selected}"));
                            }
                            if current == Some(&Status::Idle) {
                                hint(l, "space", "choose");
                            }
                            hint(l, "↑↓", "move");
                            hint(l, "a", "all");
                            hint(l, "/", "filter");
                            hint(l, "s", "sort");
                            hint(l, "esc", "back");
                            return hint(l, "q", "quit");
                        }
                        hint(l, "↑↓", "move");
                        if selected > 0 {
                            hint(l, "space", &format!("delete {selected} selected"));
                        } else if current == Some(&Status::Idle) {
                            hint(l, "space", "delete this");
                        }
                        hint(l, "t", "select");
                        hint(l, "a", "all");
                        hint(l, "/", "filter");
                        hint(l, "s", "sort");
                        hint(l, "esc", "back");
                        hint(l, "q", "quit");
                    },
                    |r| {
                        if self.step == Step::List {
                            hint(r, "?", "help");
                        }
                    },
                ),
            }
        }

        /// The whole screen as lines, none wider than `cols`.
        fn frame(&mut self, rows: usize, cols: usize) -> Vec<String> {
            let compact = rows < 16; // little room: the list matters most
            let activity = self.activity(cols);
            let bold = |text: &str| {
                let mut l = self.line(cols);
                l.put("1", text);
                l.text
            };
            let mut out = vec![self.title(cols)];
            if !compact {
                out.push(self.stepper(cols));
            }
            if rows >= 22 {
                out.push(String::new());
            }
            match self.step {
                Step::Kinds => out.push(bold(" What do you want to clean up?")),
                Step::Amount => out.push(bold(" How much of it should go?")),
                // the warning must be read, also when there is no room for the details
                Step::List if compact && matches!(self.prompt, Prompt::Confirm(_)) => {
                    let [_, warning] = self.details(cols);
                    out.push(warning);
                }
                Step::List if compact => out.extend(activity.clone().or(Some(self.totals(cols)))),
                Step::List => out.push(self.totals(cols)),
            }
            if !compact {
                out.push(activity.unwrap_or_default());
            }
            if self.step == Step::List {
                out.push(match &self.prompt {
                    Prompt::Help => bold(" KEYS"),
                    _ => self.heading(&self.columns(cols), cols),
                });
            }
            let foot = if compact { 1 } else { 4 };
            self.list_h = rows.saturating_sub(out.len() + foot).max(1);
            let mut body = match self.step {
                Step::Kinds => self.kinds_body(self.list_h, cols),
                Step::Amount => self.amount_body(self.list_h, cols),
                Step::List => self.list(self.list_h, cols),
            };
            body.resize(self.list_h, String::new());
            out.append(&mut body);
            if !compact {
                let n = self.order.len();
                let order = match self.sort {
                    Sort::Size => "largest first",
                    Sort::Path => "by path",
                    Sort::Age => "oldest first",
                    Sort::None => "in the order found",
                };
                let listed = matches!(self.prompt, Prompt::None | Prompt::Filter(_));
                let mut l = self.line(cols);
                if self.step == Step::List && listed && n > 0 {
                    let last = (self.scroll + self.list_h).min(n);
                    let first = self.scroll + 1;
                    l.put("2", &format!("── {first}–{last} of {n}, {order} "));
                }
                l.put("2", &"─".repeat(l.room()));
                out.push(l.text);
                out.extend(match self.step {
                    Step::List => self.details(cols),
                    _ => self.step_details(cols),
                });
            }
            out.push(self.keys(compact, cols));
            out.truncate(rows);
            out
        }

        fn draw(&mut self, (rows, cols): (usize, usize), out: &mut impl Write) {
            // ?2026: terminals that know it show the frame in one go, without flicker.
            let mut s = String::from("\x1b[?2026h\x1b[H");
            for (i, line) in self.frame(rows, cols).iter().enumerate() {
                s.push_str(if i == 0 { "\x1b[2K" } else { "\r\n\x1b[2K" });
                s.push_str(line);
            }
            s.push_str("\x1b[?2026l");
            let _ = out.write_all(s.as_bytes());
            let _ = out.flush();
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Step {
        /// 1: which types of folders
        Kinds,
        /// 2: safe, unsafe or manual
        Amount,
        /// 3: the folders themselves
        List,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Amount {
        Safe,
        Unsafe,
        Manual,
    }

    const AMOUNTS: [Amount; 3] = [Amount::Safe, Amount::Unsafe, Amount::Manual];

    /// Types that are chosen together in step 1.
    struct Group {
        name: &'static str,
        about: &'static str,
        kinds: Vec<Kind>,
        open: bool,
        /// one type, that is the group itself: no rows below it
        solo: bool,
        /// listed also when nothing was found
        always: bool,
    }

    #[derive(Clone, PartialEq)]
    enum KindRow {
        Group(usize),
        Kind(Kind),
    }

    /// The groups of step 1. The first one is chosen from the start.
    fn groups(o: &Opts) -> Vec<Group> {
        let kinds = |ts: &[Target]| -> Vec<Kind> {
            ts.iter()
                .map(|t| Kind::Folder(String::from_utf8_lossy(&t.name).into_owned()))
                .collect()
        };
        let group = |name, about, kinds| Group {
            name,
            about,
            kinds,
            open: true,
            solo: false,
            always: false,
        };
        let all = kinds(&o.targets);
        let mut groups = if o.targets_from != TargetsFrom::Default {
            let about = "The types given on the command line";
            vec![group("All types", about, all)]
        } else {
            let default = kinds(&profile_targets("node").unwrap());
            let more = all.into_iter().filter(|k| !default.contains(k)).collect();
            let about = "JavaScript and TypeScript folders that an install or a build brings back";
            let default = group("Default", about, default);
            let about = "Build and cache folders of Python, Rust, Java, Swift and others";
            vec![default, group("Other languages", about, more)]
        };
        groups[0].always = true;
        if o.worktrees {
            let about = "Whole git worktrees, not only their build folders. Branches are kept";
            let mut trees = group("Worktrees", about, vec![Kind::Worktree]);
            (trees.solo, trees.always) = (true, true);
            groups.insert(1, trees);
        }
        groups
    }

    /// Which languages a type belongs to.
    fn about_kind(kind: &str) -> String {
        let of: Vec<&str> = PROFILES
            .iter()
            .filter(|p| p.2.iter().any(|e| parse_entry(e).name == kind.as_bytes()))
            .map(|p| p.1.trim_end_matches(" (default)"))
            .collect();
        of.join(", ")
    }

    /// The part of `lines` that fits in `h`, with line `at` in it.
    fn window(mut lines: Vec<String>, at: usize, h: usize) -> Vec<String> {
        let from = (at + 1).saturating_sub(h);
        lines.drain(..from);
        lines.truncate(h);
        lines
    }

    /// The columns of the list that fit; a width of 0 leaves the column out.
    struct Columns {
        bar: usize,
        age: bool,
        folder: usize,
        /// the size a full bar stands for
        biggest: u64,
    }

    const MANUAL_KEYS: &[(&str, &str)] = &[
        (
            "space  d  del",
            "delete this folder now, or the selected ones if there are any",
        ),
        ("t", "select or unselect this folder"),
    ];

    const CHECKLIST_KEYS: &[(&str, &str)] = &[
        ("space  t", "choose or unchoose this folder"),
        ("enter  d  del", "delete what is chosen, after a question"),
    ];

    const KEYS: &[(&str, &str)] = &[
        ("↑ ↓  k j", "move"),
        ("PgUp PgDn", "move a page"),
        ("g G", "first / last"),
        ("a", "select or unselect everything in the list"),
        ("/", "filter by path"),
        ("s", "sort by size, path, age or in the order found"),
        ("o", "open the project in the file manager"),
        ("esc  ←", "clear the filter, or go back a step"),
        (
            "q",
            "quit; space still being freed goes on in the background",
        ),
    ];

    fn name_of(p: &Path) -> String {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    fn folders(n: usize) -> String {
        format!("{n} folder{}", if n == 1 { "" } else { "s" })
    }

    fn age_text(mtime: u64) -> String {
        let count = |n: u64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
        match now_secs().saturating_sub(mtime) / 86400 {
            0 => "today".into(),
            d @ 1..=59 => count(d, "day"),
            d @ 60..=729 => count(d / 30, "month"),
            d => count(d / 365, "year"),
        }
    }

    fn short_time(d: Duration) -> String {
        match d.as_millis() {
            ms @ 0..=999 => format!("{ms} ms"),
            _ => format!("{:.1} s", d.as_secs_f64()),
        }
    }

    // Only these two know whether the folders are real.

    fn scan_world(opts: Arc<Opts>, tx: Sender<Event>) {
        match opts.world {
            World::Demo => demo::scan(opts, tx),
            World::Disk | World::DryRun => start_scan(opts, tx),
        }
    }

    /// Delete `batch`, whose folders have these `sizes`, all at once: selecting everything is as
    /// fast as `delete-all`.
    fn delete(opts: Arc<Opts>, batch: Batch, sizes: Vec<u64>, tx: Sender<Event>) {
        let (ids, requests): (Vec<usize>, Vec<Request>) = batch.into_iter().unzip();
        thread::spawn(move || match opts.world {
            World::Demo => {
                let paths = requests.into_iter().map(|r| r.path);
                for (id, (path, bytes)) in ids.into_iter().zip(paths.zip(sizes)) {
                    demo::delete(id, &path, bytes, &tx);
                }
            }
            World::DryRun => {
                thread::sleep(Duration::from_millis(300));
                for (id, bytes) in ids.into_iter().zip(sizes) {
                    let _ = tx.send(Event::Freed(id, bytes));
                    let _ = tx.send(Event::Deleted(id, Ok(())));
                }
            }
            World::Disk => delete_paths(&opts, &requests, false, &mut |ev| {
                let _ = tx.send(match ev {
                    Event::Freed(i, b) => Event::Freed(ids[i], b),
                    Event::Deleted(i, r) => Event::Deleted(ids[i], r),
                    Event::Pending(i) => Event::Pending(ids[i]),
                    _ => return,
                });
            }),
        });
    }

    pub fn run(opts: Arc<Opts>) -> i32 {
        leave_on_signals();
        let saved = stty(&["-g"]);
        stty(&[
            "-icanon", "-echo", "-isig", "-ixon", "min", "1", "time", "0",
        ]);
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J");

        let (tx, rx): (Sender<Event>, Receiver<Event>) = channel();
        {
            let tx = tx.clone();
            thread::spawn(move || {
                let mut stdin = io::stdin().lock();
                let mut b = [0u8; 64];
                while let Ok(n) = stdin.read(&mut b) {
                    if n == 0 || tx.send(Event::Key(b[..n].to_vec())).is_err() {
                        break;
                    }
                }
            });
        }
        scan_world(opts.clone(), tx.clone());

        let mut ui = Tui::new(opts, tx);
        let mut last_draw = Instant::now() - Duration::from_secs(1);
        let mut dirty = true;
        let mut size = term_size();
        let mut signalled = false;
        loop {
            let first = match rx.recv_timeout(Duration::from_millis(80)) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mut urgent = false;
            let mut need_sort = false;
            for ev in first
                .into_iter()
                .chain(std::iter::from_fn(|| rx.try_recv().ok()))
            {
                let redraw = ui.apply(ev);
                urgent |= redraw.now;
                need_sort |= redraw.sort;
                dirty = true;
            }
            // A closed terminal or `kill` leaves like `q` does.
            signalled |= !ui.quitting && LEAVE.load(SeqCst);
            ui.quitting |= signalled;
            if ui.quitting {
                LEAVE.store(true, SeqCst); // what is still being freed goes on in the background
                if ui.deleting() == 0 {
                    break;
                }
            }
            if need_sort {
                ui.resort();
            }
            if ui.scanning || ui.deleting() > 0 {
                dirty = true; // keep the spinner moving
            }
            if term_size() != size {
                size = term_size();
                let _ = out.write_all(b"\x1b[2J");
                dirty = true;
                urgent = true;
            }
            if dirty && (urgent || last_draw.elapsed() >= Duration::from_millis(50)) {
                ui.draw(size, &mut out);
                last_draw = Instant::now();
                dirty = false;
            }
        }

        let _ = out.write_all(b"\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
        if let Some(s) = saved {
            stty(&[&s]);
        }
        if !ui.scanning && !ui.opts.no_size && !ui.opts.no_cache {
            let measured: Vec<(PathBuf, u64, u64)> = ui
                .items
                .iter()
                .filter(|i| i.status == Status::Idle && !i.path.as_os_str().is_empty())
                .filter_map(|i| i.bytes.map(|b| (i.path.clone(), i.sig, b)))
                .collect();
            cache::save(&ui.opts.root, &measured);
        }
        let n_deleted = ui
            .items
            .iter()
            .filter(|i| matches!(i.status, Status::Deleted | Status::Pending))
            .count();
        let pending = ui.items.iter().any(|i| i.status == Status::Pending);
        // Not println!: that panics when the terminal is gone.
        let _ = writeln!(
            out,
            "purgeon: deleted {n_deleted} folder(s), freed {}{}.",
            human(ui.freed()),
            match ui.opts.world {
                World::Demo => " (demo: nothing was)",
                World::DryRun => " (dry run)",
                World::Disk if pending => "; the rest is being freed in the background",
                World::Disk => "",
            }
        );
        match signalled {
            true => 130,
            false => 0,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A TUI over folders that do not exist; `(path, bytes)` below /work.
        fn tui(found: &[(&str, u64)]) -> Tui {
            let mut o = base_opts(true);
            o.root = PathBuf::from("/work");
            let mut ui = Tui::new(Arc::new(o), std::sync::mpsc::channel().0);
            (ui.home, ui.color) = (Some("/work/me".into()), true);
            ui.step = Step::List;
            for (id, (path, bytes)) in found.iter().enumerate() {
                let path = Path::new("/work").join(path);
                let mtime = Some(now_secs() - 86400 * 40 * id as u64);
                find(&mut ui, id, path, *bytes, mtime);
                ui.chosen.insert(ui.items[id].kind.clone());
            }
            ui.scanning = false;
            ui.resort();
            ui
        }

        /// What a scan sends for one folder.
        fn find(ui: &mut Tui, id: usize, path: PathBuf, bytes: u64, mtime: Option<u64>) {
            ui.apply(Event::Found(id, path.clone(), 0));
            ui.apply(Event::Known(id, path, 0, bytes, mtime));
        }

        /// The text of a screen, without its styling.
        fn plain(lines: &[String]) -> Vec<String> {
            let strip = |l: &String| {
                let mut parts = l.split('\x1b');
                let mut out = parts.next().unwrap().to_string();
                for p in parts {
                    assert!(p.starts_with('['), "a stray escape in {l:?}");
                    out += p.split_once('m').expect("only styling inside a line").1;
                }
                out
            };
            lines.iter().map(strip).collect()
        }

        fn screen(ui: &mut Tui, rows: usize, cols: usize) -> String {
            plain(&ui.frame(rows, cols)).join("\n")
        }

        fn under_cursor(ui: &Tui) -> String {
            display_path(&ui.opts.root, &ui.items[ui.order[ui.cursor]].path)
        }

        const FOUND: &[(&str, u64)] = &[
            ("me/shop/node_modules", 3 << 30),
            ("räksmörgås/node_modules", 200 << 20),
            ("ra\u{308}ka/.next", 90 << 20),
            (
                "日本語プロジェクト/a/very/long/way/down/to/the/日本語/node_modules",
                7 << 20,
            ),
            ("evil\x1b[2J\u{202e}\n/node_modules", 5000),
            ("node_modules", 10),
            ("emoji 🎉🎉/storybook-static", 0),
        ];

        #[test]
        fn every_screen_fits_every_terminal() {
            type Change = fn(&mut Tui);
            let changes: &[Change] = &[
                |_| {},
                |ui| ui.step = Step::Kinds,
                |ui| (ui.step, ui.scanning) = (Step::Kinds, true),
                |ui| (ui.step, ui.at_kind) = (Step::Kinds, KindRow::Group(1)),
                |ui| ui.step = Step::Amount,
                |ui| {
                    ui.step = Step::Amount;
                    ui.handle_keys(b"u");
                },
                |ui| ui.handle_keys(b"tttt"),
                |ui| ui.handle_keys(b"a "),
                |ui| ui.handle_keys(b"?"),
                |ui| ui.handle_keys("/räk".as_bytes()),
                |ui| ui.handle_keys(b"/no such folder"),
                |ui| ui.handle_keys(b"sG"),
                |ui| {
                    ui.items[0].status = Status::Deleting;
                    ui.items[0].freed = 1 << 30;
                    ui.items[1].status = Status::Deleted;
                    ui.items[2].status = Status::Pending;
                    ui.items[3].status = Status::Failed("Permission denied (os error 13)".into());
                    ui.items[4].risk = Some("for a test");
                },
                |ui| {
                    ui.scanning = true;
                    ui.items.iter_mut().for_each(|i| i.bytes = None);
                },
                |ui| {
                    ui.items.clear();
                    ui.resort();
                },
            ];
            for (n, change) in changes.iter().enumerate() {
                for color in [true, false] {
                    for rows in [1, 2, 3, 5, 8, 12, 15, 16, 21, 22, 24, 40] {
                        for cols in
                            (1..14).chain([20, 43, 44, 59, 60, 71, 72, 80, 99, 100, 130, 200])
                        {
                            let mut ui = tui(FOUND);
                            make_tree(&mut ui, 3, worktree::Work::Unsaved("git\x1b".into()));
                            ui.color = color;
                            change(&mut ui);
                            let lines = ui.frame(rows, cols);
                            assert!(lines.len() <= rows, "{n}: {rows}x{cols}");
                            for l in plain(&lines) {
                                assert!(width(&l) <= cols, "{n}: {rows}x{cols}: {l:?}");
                                assert!(!l.contains(char::is_control), "{n}: {l:?}");
                            }
                        }
                    }
                }
            }
        }

        #[test]
        fn the_row_under_the_cursor_is_always_on_screen() {
            let many: Vec<(String, u64)> = (0..50)
                .map(|i| (format!("p{i:02}/target"), 99 - i))
                .collect();
            let many: Vec<(&str, u64)> = many.iter().map(|(p, b)| (p.as_str(), *b)).collect();
            for rows in [5, 10, 24] {
                let mut ui = tui(&many);
                for key in [
                    "G", "k", "u", "j", "g", "\x04", "\x1b[6~", "\x1b[5~", "\x1b[F", "\x1b[H",
                ] {
                    screen(&mut ui, rows, 80);
                    ui.handle_keys(key.as_bytes());
                    let s = screen(&mut ui, rows, 80);
                    let row = s.lines().find(|l| l.starts_with('▸')).expect(&s);
                    let project = under_cursor(&ui);
                    assert!(
                        row.contains(project.trim_end_matches("/target")),
                        "{key:?}: {s}"
                    );
                }
            }
        }

        #[test]
        fn the_screen_says_what_space_will_do() {
            let mut ui = tui(FOUND);
            let s = screen(&mut ui, 24, 100);
            assert!(s.contains("space delete this"), "{s}");
            assert!(s.contains("~/shop/node_modules"), "{s}");
            ui.handle_keys(b"tt");
            let s = screen(&mut ui, 24, 100);
            assert!(s.contains("space delete 2 selected"), "{s}");
            assert!(s.contains("● 2 selected, 3.2 GB"), "{s}");
            ui.handle_keys(b" ");
            let s = screen(&mut ui, 24, 100);
            assert!(s.contains("Delete 2 folders (3.2 GB)?"), "{s}");
            assert!(s.contains("shop") && s.contains("räksmörgås"), "{s}");
            assert!(!s.contains("storybook"), "only what will be deleted: {s}");
            ui.handle_keys(b"n");
            assert!(ui.items.iter().all(|i| i.status == Status::Idle));
            assert_eq!(ui.selected_ids().len(), 2, "cancelling keeps the selection");
        }

        #[test]
        fn a_long_delete_question_says_how_many_do_not_fit() {
            let many: Vec<String> = (0..50).map(|i| format!("p{i:02}/target")).collect();
            let many: Vec<(&str, u64)> = many.iter().map(|p| (p.as_str(), 1 << 20)).collect();
            let mut ui = tui(&many);
            ui.handle_keys(b"a ");
            let s = screen(&mut ui, 24, 80);
            let listed = s.lines().filter(|l| l.contains(" target ")).count();
            let more = format!("… and {} more, {}.0 MB", 50 - listed, 50 - listed);
            assert!(listed > 5 && s.contains(&more), "{s}");
        }

        #[test]
        fn while_searching_the_cursor_stays_with_its_folder() {
            let mut o = base_opts(true);
            (o.root, o.world) = ("/work".into(), World::DryRun);
            let mut ui = Tui::new(Arc::new(o), channel().0);
            (ui.step, ui.scanning) = (Step::List, true);
            ui.chosen.insert(Kind::Folder("target".into()));
            for (path, bytes) in [
                ("small/target", 1),
                ("big/target", 100),
                ("huge/target", 1000),
            ] {
                let path = Path::new("/work").join(path);
                let id = ui.items.len();
                find(&mut ui, id, path, bytes, None);
                ui.resort();
                assert_eq!(under_cursor(&ui), "small/target");
            }
            // So space deletes what it was aimed at, however the list moves meanwhile.
            ui.handle_keys(b" ");
            let deleting = |i: &Item| i.status == Status::Deleting;
            let which: Vec<bool> = ui.items.iter().map(deleting).collect();
            assert_eq!(which, [true, false, false]);
        }

        #[test]
        fn the_filter_takes_any_letter_and_the_arrows_still_move() {
            let mut ui = tui(FOUND);
            ui.handle_keys("/RÄKx\x7f".as_bytes());
            assert_eq!(ui.filter, "RÄK");
            assert_eq!(under_cursor(&ui), "räksmörgås/node_modules");
            ui.handle_keys(b"\x7f\x7f\x7fnode\x1b[B");
            assert!(matches!(ui.prompt, Prompt::Filter(_)));
            assert_eq!(
                under_cursor(&ui),
                "日本語プロジェクト/a/very/long/way/down/to/the/日本語/node_modules"
            );
            ui.handle_keys(b"\r");
            assert!(matches!(ui.prompt, Prompt::None));
            assert_eq!(ui.order.len(), 5);
            ui.handle_keys(b"\x1b");
            assert!(ui.filter.is_empty() && ui.step == Step::List);
            ui.handle_keys(b"\x1b");
            assert!(ui.step == Step::Amount);
        }

        #[test]
        fn the_bar_keeps_its_color_under_the_cursor() {
            let mut ui = tui(FOUND);
            let mut row = |change: fn(&mut Tui)| {
                change(&mut ui);
                let lines = ui.frame(24, 100);
                let row = lines.iter().find(|l| l.contains('▸'));
                row.expect("a cursor").clone()
            };
            let list = row(|_| {});
            assert!(list.contains("\x1b[45;7m█"), "{list:?}");
            let freeing = row(|ui| {
                ui.items[0].status = Status::Deleting;
                ui.items[0].freed = 2 << 30;
            });
            assert!(freeing.contains("\x1b[42;7m█"), "{freeing:?}");
            ui.items[0].status = Status::Idle;
            (ui.step, ui.at_kind) = (
                Step::Kinds,
                KindRow::Kind(Kind::Folder("node_modules".into())),
            );
            let mut row = |color, key: &[u8]| {
                ui.color = color;
                ui.handle_keys(key);
                let lines = ui.frame(24, 100);
                let row = lines.iter().find(|l| l.contains('▸'));
                row.expect("a cursor").clone()
            };
            assert!(row(true, b"").contains("\x1b[45;7m█"));
            assert!(row(true, b" ").contains("\x1b[100;7m█"), "not chosen");
            assert!(row(false, b" ").contains("\x1b[7m█"), "NO_COLOR");
        }

        #[test]
        fn text_is_cut_by_columns() {
            assert_eq!(width("a\u{308}日🎉"), 5);
            assert_eq!(trunc_left("abc日本", 5), "…日本");
            assert_eq!(trunc_left("abc日本", 4), "…本");
            assert_eq!(trunc_right("日本abc", 4), "日…");
            assert_eq!(trunc_right("abc", 0), "");
            assert_eq!(bar(1, 1_000_000, 4), ("▏".into(), 3));
            assert_eq!(bar(9, 9, 4), ("████".into(), 0));
            assert_eq!(bar(0, 0, 4), ("".into(), 4));
            let ago = |days: u64| age_text(now_secs() - days * 86400);
            assert_eq!([ago(0), ago(1), ago(59)], ["today", "1 day", "59 days"]);
            assert_eq!(
                [ago(60), ago(729), ago(730)],
                ["2 months", "24 months", "2 years"]
            );
        }

        fn make_tree(ui: &mut Tui, id: usize, work: worktree::Work) {
            let tree = worktree::Worktree {
                path: ui.items[id].path.clone(),
                repo: "/work/.git".into(),
                branch: Some("fix/räk".to_string()),
                mtime: ui.items[id].mtime,
            };
            ui.apply(Event::Worktree(id, tree));
            ui.apply(Event::Checked(id, work));
            ui.chosen.insert(Kind::Worktree);
            ui.resort();
        }

        #[test]
        fn step_1_starts_with_the_default_chosen() {
            let mut o = base_opts(true);
            o.targets = profile_targets("all").unwrap();
            o.worktrees = true;
            let mut ui = Tui::new(Arc::new(o), std::sync::mpsc::channel().0);
            ui.scanning = false;
            for (path, bytes) in [
                ("/a/node_modules", 100),
                ("/a/.next", 200),
                ("/b/target", 400),
            ] {
                let id = ui.items.len();
                find(&mut ui, id, path.into(), bytes, None);
            }
            let s = screen(&mut ui, 24, 100);
            for row in [
                "▼ ● Default ",
                "├─ ● .next ",
                "└─ ● node_modules ",
                "○ Worktrees ",
                "▼ ○ Other languages",
                "└─ ○ target ",
                "300 B in 2 folders chosen",
                "enter next",
            ] {
                assert!(s.contains(row), "{row:?}: {s}");
            }
            // one type less, and one from outside the default
            ui.handle_keys(b"j jjj ");
            let s = screen(&mut ui, 24, 100);
            for row in [
                "▼ ◐ Default ",
                "├─ ○ .next ",
                "● Other languages",
                "500 B in 2 folders chosen",
            ] {
                assert!(s.contains(row), "{row:?}: {s}");
            }
            // folded, the group still counts
            ui.handle_keys(b"\x1b[D");
            let s = screen(&mut ui, 24, 100);
            assert!(
                s.contains("▶ ● Other languages") && !s.contains(" target "),
                "{s}"
            );
            ui.handle_keys(b"aa");
            assert!(ui.chosen.is_empty());
            ui.handle_keys(b"\r");
            assert!(ui.step == Step::Kinds, "nothing chosen: nowhere to go");
            ui.handle_keys(b"a\r");
            assert!(ui.step == Step::Amount);
            ui.handle_keys(b"\x1b");
            assert!(ui.step == Step::Kinds && !ui.quitting);
        }

        #[test]
        fn enter_enter_asks_about_exactly_the_safe_folders() {
            use worktree::Work::*;
            let mut ui = tui(&[
                ("new/node_modules", 1),
                ("old/node_modules", 2),
                ("risky/node_modules", 4),
                ("saved", 8),
                ("saved/node_modules", 7),
                ("unsaved", 16),
                ("unsaved/node_modules", 15),
                ("unchecked", 32),
                ("undated/node_modules", 64),
            ]);
            ui.items[2].risk = Some("for a test");
            ui.items[8].mtime = None;
            make_tree(&mut ui, 3, Saved);
            make_tree(&mut ui, 5, Unsaved("1 file not committed".into()));
            make_tree(&mut ui, 7, Checking);
            let sorted = |mut v: Vec<usize>| {
                v.sort();
                v
            };
            assert_eq!(sorted(ui.preset(Amount::Safe)), [1, 3, 6]);
            assert_eq!(sorted(ui.preset(Amount::Unsafe)), [0, 1, 3, 5, 7, 8]);

            (ui.step, ui.scanning) = (Step::Kinds, true);
            ui.handle_keys(b"\r\r");
            assert!(
                ui.step == Step::Amount,
                "not before everything is found and checked"
            );
            ui.scanning = false;
            ui.handle_keys(b"\r");
            assert!(matches!(ui.prompt, Prompt::None), "first the checklist");
            assert_eq!(sorted(ui.selected_ids()), [1, 3, 6]);
            assert_eq!(sorted(ui.order.clone()), [1, 3, 6]);
            // largest first: unsaved/node_modules, saved, old/node_modules
            ui.handle_keys(b" j "); // space only chooses
            assert_eq!(ui.selected_ids(), [1]);
            ui.handle_keys(b"k "); // and chooses again
            assert_eq!(sorted(ui.selected_ids()), [1, 6]);
            let s = screen(&mut ui, 24, 100);
            assert!(s.contains("17 B in 2 of 3 folders will be deleted"), "{s}");
            assert!(s.contains("enter delete 2 "), "{s}");
            ui.handle_keys(b"\r");
            assert_eq!(sorted(asked(&ui)), [1, 6]);
            ui.handle_keys(b"n");
            assert_eq!(
                sorted(ui.selected_ids()),
                [1, 6],
                "no: back to the checklist"
            );
            ui.handle_keys(b"aa\r");
            assert!(matches!(ui.prompt, Prompt::None), "nothing chosen");
            assert!(ui.items.iter().all(|i| i.status == Status::Idle));

            ui.handle_keys(b"\x1bu\r");
            ui.handle_keys(b"\x1b");
            ui.handle_keys(b"u\r");
            assert_eq!(
                sorted(asked(&ui)[..2].to_vec()),
                [5, 7],
                "what loses work goes first"
            );
            for (rows, cols) in [(24, 100), (10, 40)] {
                let s = screen(&mut ui, rows, cols);
                assert!(s.contains("2 folders have unsaved work"), "{s}");
            }
            // Manual starts from nothing selected, or its space would delete all of these.
            ui.handle_keys(b"n");
            ui.handle_keys(b"\x1b");
            ui.handle_keys(b"m");
            assert!(ui.only.is_none() && ui.order.len() == 8);
            assert!(ui.selected_ids().is_empty());
        }

        /// What the question on screen is about.
        fn asked(ui: &Tui) -> Vec<usize> {
            match &ui.prompt {
                Prompt::Confirm(batch) => batch.iter().map(|b| b.0).collect(),
                _ => panic!("no question"),
            }
        }

        /// The unsaved work that a yes would agree to lose.
        fn agreed(ui: &Tui) -> Vec<Option<String>> {
            let Prompt::Confirm(batch) = &ui.prompt else {
                panic!("no question");
            };
            let agreed = |r: &Request| match &r.grounds {
                Grounds::Worktree { agreed } => agreed.clone(),
                g => panic!("not as a worktree: {g:?}"),
            };
            batch.iter().map(|b| agreed(&b.1)).collect()
        }

        #[test]
        fn a_yes_only_agrees_to_what_the_question_said() {
            use worktree::Work::*;
            let mut ui = tui(&[("a", 1)]);
            make_tree(&mut ui, 0, Checking);
            ui.handle_keys(b" ");
            assert_eq!(agreed(&ui), [None], "nobody knows yet what would be lost");
            let s = screen(&mut ui, 24, 100);
            assert!(s.contains("not checked yet, kept if there is any"), "{s}");
            // git answers while the question is open: neither the question nor the yes changes
            ui.apply(Event::Checked(0, Unsaved("3 files not committed".into())));
            assert_eq!(agreed(&ui), [None]);
            ui.handle_keys(b"n ");
            assert_eq!(agreed(&ui), [Some("3 files not committed".into())]);
            let s = screen(&mut ui, 24, 100);
            assert!(s.contains("Unsaved work: 3 files not committed."), "{s}");
        }

        #[test]
        fn a_build_folder_with_an_unsaved_worktree_in_it_is_asked_about() {
            use worktree::Work::*;
            let mut ui = tui(&[("old", 1), ("app/build", 10), ("app/build/site", 4)]);
            make_tree(&mut ui, 2, Unsaved("1 file not committed".into()));
            assert_eq!(ui.preset(Amount::Safe), [] as [usize; 0]);
            assert_eq!(ui.preset(Amount::Unsafe), [0, 1], "the worktree goes along");
            ui.handle_keys(b"g ");
            assert_eq!(asked(&ui), [1], "one folder, but not without a question");
            let s = screen(&mut ui, 24, 100);
            assert!(s.contains("1 file not committed in worktree site"), "{s}");
            ui.handle_keys(b"n");
            ui.apply(Event::Checked(2, Saved));
            assert_eq!(ui.preset(Amount::Safe), [1]);
            ui.gone(1, Status::Deleted);
            assert!(ui.items[2].status == Status::GoneAlong);
        }

        #[test]
        fn progress_only_counts_what_can_still_come() {
            let mut ui = tui(&[("a/target", 100), ("b/target", 1000), ("c", 50), ("c/x", 9)]);
            make_tree(&mut ui, 2, worktree::Work::Saved);
            for it in ui.items.iter_mut().take(3) {
                it.status = Status::Deleting;
            }
            assert_eq!((ui.deleting(), ui.freed(), ui.goal()), (3, 0, 1150));
            ui.apply(Event::Freed(1, 10));
            ui.apply(Event::Deleted(1, Err("Permission denied".into())));
            assert_eq!((ui.deleting(), ui.freed(), ui.goal()), (2, 10, 160));
            ui.apply(Event::Freed(2, 60)); // more than was measured
            ui.apply(Event::Deleted(2, Ok(())));
            assert_eq!((ui.deleting(), ui.freed(), ui.goal()), (1, 70, 170));
            assert!(ui.items[3].status == Status::GoneAlong);
        }

        #[test]
        fn filters_from_the_command_line_hold_in_the_tui() {
            let mut o = base_opts(true);
            (o.min_size, o.older_than_days) = (100, Some(30));
            let mut ui = Tui::new(Arc::new(o), channel().0);
            let days_ago = |d: u64| Some(now_secs() - d * 86400);
            for (id, (bytes, mtime)) in [
                (100, days_ago(30)),
                (99, days_ago(30)),
                (100, days_ago(29)),
                (100, None),
            ]
            .into_iter()
            .enumerate()
            {
                find(
                    &mut ui,
                    id,
                    format!("/{id}/node_modules").into(),
                    bytes,
                    mtime,
                );
            }
            assert_eq!(ui.preset(Amount::Unsafe), [0]);
            ui.gone(0, Status::Deleted);
            ui.items[0].mtime = days_ago(0);
            assert!(ui.visible(0), "a deleted folder stays in the list");
        }

        #[test]
        fn worktrees_in_hidden_home_folders_are_offered_unless_apps_need_them() {
            let home = std::env::var("HOME").unwrap();
            let risk = |p: &str, what| risk_reason(&Path::new(&home).join(p), what);
            for (path, worktree_too) in [
                (".agents/worktrees/a", false),
                (".vscode/extensions/a", true),
                (".tool/lib/node_modules/a", true),
                (".x/Some.app/a", true),
                (".config/a", true),
                ("Library/a", true),
            ] {
                assert!(risk(path, Subject::Folder).is_some(), "{path}");
                let found = risk(path, Subject::Worktree).is_some();
                assert_eq!(found, worktree_too, "{path}");
            }
        }

        #[test]
        fn unsaved_work_is_never_deleted_without_a_question() {
            let mut ui = tui(&[("tree", 10), ("tree/node_modules", 9)]);
            make_tree(&mut ui, 0, worktree::Work::Unsaved("x".into()));
            for keys in ["g ", "gt "] {
                ui.handle_keys(keys.as_bytes());
                assert_eq!(asked(&ui), [0], "{keys}");
                ui.handle_keys(b"n");
            }
            ui.handle_keys(b"a ");
            // its node_modules goes along: one folder, counted once
            let s = screen(&mut ui, 24, 100);
            assert!(s.contains("Delete ") && s.contains("(10 B)?"), "{s}");
            ui.handle_keys(b"n");
            ui.gone(1, Status::Deleted);
            assert_eq!(
                ui.items[0].bytes,
                Some(1),
                "smaller without its node_modules"
            );
            ui.items[1].status = Status::Idle;
            ui.gone(0, Status::Pending);
            assert!(
                ui.items[1].status == Status::GoneAlong,
                "gone with its worktree"
            );
        }
    }
}

// ───────────────────────────── demo ─────────────────────────────

/// `--demo`: the TUI over made-up folders. It is fed the same events as by a real scan and
/// a real delete, but nothing here opens, lists or deletes a file.
mod demo {
    use super::*;
    use worktree::Work;

    pub const HOME: &str = "/demo";
    pub const ROOT: &str = "/demo/code";
    /// Deleting this one fails, to show what that looks like.
    const STUCK: &str = "client/legacy-shop/node_modules";

    const MB: u64 = 1 << 20;

    /// Path below the root, size in MB, days since the project was changed.
    const FOLDERS: &[(&str, u64, u64)] = &[
        ("webshop/apps/storefront/node_modules", 1843, 2),
        ("webshop/apps/storefront/.next", 612, 2),
        ("webshop/apps/admin/node_modules", 934, 2),
        ("webshop/.turbo", 341, 2),
        ("portfolio-2022/node_modules", 702, 940),
        ("portfolio-2022/.next", 118, 940),
        (
            "client/dashboard/packages/design-system/node_modules",
            488,
            211,
        ),
        ("client/dashboard/node_modules", 455, 211),
        ("client/dashboard/.turbo", 96, 211),
        ("client/dashboard/coverage", 7, 211),
        (STUCK, 267, 1200),
        ("playground/three-js-test/node_modules", 310, 402),
        ("playground/svelte-demo/node_modules", 188, 377),
        ("playground/svelte-demo/.svelte-kit", 4, 377),
        ("playground/räksmörgås/node_modules", 64, 30),
        ("playground/日本語プロジェクト/node_modules", 52, 12),
        ("blog/node_modules", 143, 58),
        ("blog/.next", 71, 58),
        ("tools/release-bot/node_modules", 22, 0),
        ("tools/Recorder.app/Contents/node_modules", 80, 90),
        ("rust/raytracer/target", 2410, 120),
        ("rust/cli/target", 780, 1),
        ("ml/notebooks/.venv", 1210, 300),
        ("ml/notebooks/__pycache__", 3, 300),
        ("ios/Camera/.build", 540, 64),
        ("webshop/.claude/worktrees/fix-login/node_modules", 1790, 21),
        (
            "webshop/.claude/worktrees/new-checkout/node_modules",
            1801,
            34,
        ),
        (
            "webshop/.claude/worktrees/review-2412/node_modules",
            1795,
            1,
        ),
    ];

    /// Path, size, age, branch, and what would be lost ("" = nothing).
    const WORKTREES: &[(&str, u64, u64, Option<&str>, &str)] = &[
        (
            "webshop/.claude/worktrees/fix-login",
            1832,
            21,
            Some("fix-login"),
            "",
        ),
        (
            "webshop/.claude/worktrees/new-checkout",
            1846,
            34,
            Some("new-checkout"),
            "3 files not committed",
        ),
        (
            "webshop/.claude/worktrees/review-2412",
            1838,
            1,
            Some("review-2412"),
            "",
        ),
        (
            "webshop/.claude/worktrees/spike",
            41,
            90,
            None,
            "2 commits on no branch",
        ),
    ];

    /// What `-t` or `-p` asked for, by name only: there is no disk to check rules on.
    pub fn scan(opts: Arc<Opts>, tx: Sender<Event>) {
        thread::spawn(move || {
            let t0 = Instant::now();
            let root = Path::new(ROOT);
            let days_ago = |days: u64| Some(now_secs().saturating_sub(days * 86400));
            let wanted = |p: &str| {
                let name = p.rsplit('/').next().unwrap_or(p).as_bytes();
                opts.targets.iter().any(|t| t.name == name)
            };
            // 60 more, so that there is something to scroll in
            let small = (1..=60).map(|i| {
                (
                    format!("experiments/exp-{i:02}/node_modules"),
                    61 - i,
                    i * 9,
                )
            });
            let folders: Vec<(String, u64, u64)> = FOLDERS
                .iter()
                .map(|f| (f.0.to_string(), f.1, f.2))
                .chain(small)
                .filter(|f| wanted(&f.0))
                .collect();
            for (id, (path, mb, days)) in folders.iter().enumerate() {
                thread::sleep(Duration::from_millis(25));
                let path = root.join(path);
                let _ = tx.send(Event::Found(id, path.clone(), 0));
                let _ = tx.send(Event::Known(id, path, 0, mb * MB, days_ago(*days)));
            }
            let trees = if opts.worktrees { WORKTREES } else { &[] };
            for (i, (path, mb, days, branch, lost)) in trees.iter().enumerate() {
                let (id, path) = (folders.len() + i, root.join(path));
                let tree = worktree::Worktree {
                    path: path.clone(),
                    repo: root.join("webshop/.git"),
                    branch: branch.map(str::to_string),
                    mtime: days_ago(*days),
                };
                let _ = tx.send(Event::Worktree(id, tree));
                thread::sleep(Duration::from_millis(150));
                let _ = tx.send(Event::Known(id, path, 0, mb * MB, days_ago(*days)));
                let _ = tx.send(Event::Checked(
                    id,
                    match *lost {
                        "" => Work::Saved,
                        lost => Work::Unsaved(lost.into()),
                    },
                ));
            }
            let _ = tx.send(Event::ScanDone(t0.elapsed()));
        });
    }

    /// Pretend to free a folder, about 2 GB a second.
    pub fn delete(id: usize, path: &Path, bytes: u64, tx: &Sender<Event>) {
        if path == Path::new(ROOT).join(STUCK) {
            let why = format!("{}: Permission denied (this is the demo)", path.display());
            let _ = tx.send(Event::Deleted(id, Err(why)));
            return;
        }
        let mut left = bytes;
        while left > 0 && !LEAVE.load(SeqCst) {
            thread::sleep(Duration::from_millis(20));
            let now = left.min(40 * MB);
            left -= now;
            let _ = tx.send(Event::Freed(id, now));
        }
        let _ = tx.send(match left {
            0 => Event::Deleted(id, Ok(())),
            _ => Event::Pending(id),
        });
    }
}

fn main() {
    raise_fd_limit();
    let opts = Arc::new(parse_args());
    if opts.mode != Mode::Reap && opts.world == World::Disk {
        trash::resume_leftovers(&opts);
    }
    let code = match opts.mode {
        Mode::Tui => tui::run(opts),
        Mode::Scan => run_scan(&opts),
        Mode::Delete => run_delete(&opts),
        Mode::DeleteAll => run_delete_all(&opts),
        Mode::Reap => trash::reap(&opts),
    };
    std::process::exit(code)
}

// ───────────────────────────── unit tests ─────────────────────────────
//
// The incremental planner, driven with the events FSEvents delivers for each change,
// must give exactly what a full walk of the changed tree gives. These run on every OS;
// tests/incremental.rs checks the real journal on macOS.

#[cfg(test)]
mod tests {
    use super::index::*;
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    const FILE: u32 = 0x10000;
    const MODIFIED: u32 = 0x1000;
    const SYMLINK: u32 = 0x40000;

    /// A throwaway tree under $TMPDIR/purgeon-tests, removed on drop.
    struct Tmp(PathBuf);
    static N: AtomicUsize = AtomicUsize::new(0);

    impl Tmp {
        fn new(name: &str) -> Tmp {
            let d = std::env::temp_dir().join("purgeon-tests").join(format!(
                "unit-{name}-{}-{}",
                std::process::id(),
                N.fetch_add(1, SeqCst)
            ));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(".purgeon-fixture"), "safe to delete").unwrap();
            Tmp(fs::canonicalize(d).unwrap())
        }
        /// A path inside the tree; anything that could leave it is a test bug.
        fn p(&self, rel: &str) -> PathBuf {
            let rel = Path::new(rel.trim_start_matches("./"));
            assert!(
                rel.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
                "fixture path must stay inside the tree: {rel:?}"
            );
            self.0.join(rel)
        }
        fn file(&self, rel: &str, size: usize) -> PathBuf {
            let p = self.p(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, vec![b'x'; size]).unwrap();
            p
        }
        /// A fake npm project in `rel` ("." = the tree itself).
        fn project(&self, rel: &str, pkgs: usize) -> PathBuf {
            self.file(&format!("{rel}/package.json"), 20);
            for i in 0..pkgs {
                self.file(
                    &format!("{rel}/node_modules/pkg{i}/index.js"),
                    1000 + i * 4096,
                );
            }
            self.file(&format!("{rel}/node_modules/.package-lock.json"), 50);
            self.p(&format!("{rel}/node_modules"))
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn opts(t: &Tmp, profiles: &str) -> Arc<Opts> {
        let mut o = base_opts(false);
        o.root = t.0.clone();
        o.targets = Vec::new();
        for p in profiles.split(',') {
            for x in profile_targets(p).unwrap() {
                add_target(&mut o.targets, x);
            }
        }
        o.ignored = DEFAULT_IGNORED
            .iter()
            .map(|d| d.as_bytes().to_vec())
            .collect();
        o.home_library = None;
        o.threads = 2;
        Arc::new(o)
    }

    type Result = BTreeMap<PathBuf, (u64, Option<u64>)>;

    fn run(o: &Arc<Opts>, start: Start) -> Result {
        let (tx, rx) = channel();
        start_search(o.clone(), tx, start);
        let mut paths: HashMap<usize, PathBuf> = HashMap::new();
        let mut out = Result::new();
        for ev in rx {
            match ev {
                Event::Found(id, p, _) => {
                    assert!(paths.insert(id, p).is_none(), "id reported twice");
                }
                Event::Sized(id, b) => {
                    let p = paths[&id].clone();
                    let m = project_mtime(&p);
                    assert!(out.insert(p, (b, m)).is_none(), "path reported twice");
                }
                Event::Known(_, p, _, b, m) => {
                    assert!(out.insert(p, (b, m)).is_none(), "path reported twice");
                }
                Event::ScanDone(_) => break,
                _ => {}
            }
        }
        out
    }

    /// May `p` go, as a build folder or as any folder?
    fn allowed<'a>(
        o: &'a Arc<Opts>,
        p: &Path,
        any_dir: bool,
    ) -> std::result::Result<(), NotDeletable<'a>> {
        let request = Request {
            path: p.to_path_buf(),
            grounds: grounds(any_dir),
        };
        check_deletable(o, &request).map(drop)
    }

    fn full(o: &Arc<Opts>) -> Result {
        run(o, Start::Scan(o.root.clone()))
    }

    fn index_of(o: &Arc<Opts>) -> HashMap<PathBuf, Entry> {
        full(o)
            .into_iter()
            .map(|(p, (bytes, mtime))| {
                let sig = cache::signature(&p);
                (p, Entry { bytes, mtime, sig })
            })
            .collect()
    }

    /// Replay `events` against `idx` and check the result equals a fresh full walk.
    fn check(o: &Arc<Opts>, idx: HashMap<PathBuf, Entry>, events: &[(PathBuf, u32)]) -> Plan {
        let plan = plan_from(o, idx, events, &[]).expect("no full scan needed");
        let summary = format!("{plan:?}");
        let got = run(o, Start::Incremental(plan_clone(&plan)));
        assert_eq!(got, full(o), "incremental != full walk\nplan: {summary}");
        plan
    }

    fn plan_clone(p: &Plan) -> Plan {
        Plan {
            known: p.known.clone(),
            resize: p.resize.clone(),
            new_hits: p.new_hits.clone(),
            deep: p.deep.clone(),
            repos: p.repos.clone(),
            look: p.look.clone(),
        }
    }

    fn ev(p: &Path, f: u32) -> (PathBuf, u32) {
        (p.to_path_buf(), f)
    }

    /// What the journal reports for a tree that was just created (or removed): one event
    /// per entry, the folder itself first.
    fn tree_events(p: &Path, what: u32) -> Vec<(PathBuf, u32)> {
        let mut v = Vec::new();
        let m = fs::symlink_metadata(p).unwrap();
        if m.is_dir() {
            v.push(ev(p, what | IS_DIR));
            let mut kids: Vec<_> = fs::read_dir(p)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .collect();
            kids.sort();
            for k in kids {
                v.extend(tree_events(&k, what));
            }
        } else {
            v.push(ev(
                p,
                what | if m.file_type().is_symlink() {
                    SYMLINK
                } else {
                    FILE
                },
            ));
        }
        v
    }

    fn rm_tree(p: &Path) -> Vec<(PathBuf, u32)> {
        let v = tree_events(p, REMOVED);
        fs::remove_dir_all(p).unwrap();
        v
    }

    fn base(t: &Tmp) {
        t.project("a", 2);
        t.project("b", 3);
        t.project("c/inner", 1);
        t.project("deep/x/y/z", 1);
    }

    #[test]
    fn nothing_changed_means_nothing_is_walked() {
        let t = Tmp::new("noop");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        let plan = check(&o, idx, &[]);
        assert_eq!(plan.known.len(), 4);
        assert!(plan.deep.is_empty() && plan.resize.is_empty() && plan.new_hits.is_empty());
    }

    #[test]
    fn add_a_project() {
        let t = Tmp::new("add");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        t.project("new/proj", 2);
        let plan = check(&o, idx, &tree_events(&t.p("new"), CREATED));
        assert_eq!(plan.known.len(), 4);
        // only the new folder is walked
        assert_eq!(plan.deep, vec![t.p("new")]);
    }

    #[test]
    fn install_into_an_existing_project() {
        let t = Tmp::new("install");
        t.file("p/package.json", 10);
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        t.project("p", 2);
        check(&o, idx, &tree_events(&t.p("p/node_modules"), CREATED));
    }

    #[test]
    fn delete_one() {
        let t = Tmp::new("del");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        let evs = rm_tree(&t.p("b/node_modules"));
        let plan = check(&o, idx, &evs);
        assert_eq!(plan.known.len(), 3);
    }

    #[test]
    fn grow_one() {
        let t = Tmp::new("grow");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        let f = t.file("a/node_modules/pkg0/big.js", 300_000);
        let g = t.p("a/node_modules/pkg0/index.js");
        fs::write(&g, vec![b'y'; 70_000]).unwrap();
        let plan = check(&o, idx, &[ev(&f, CREATED | FILE), ev(&g, MODIFIED | FILE)]);
        assert_eq!(plan.resize, vec![t.p("a/node_modules")]);
    }

    #[test]
    fn rename_a_folder_holding_projects() {
        let t = Tmp::new("rename");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        fs::rename(t.p("c"), t.p("c2")).unwrap();
        fs::rename(t.p("deep/x"), t.p("x-moved")).unwrap();
        check(
            &o,
            idx,
            &[
                ev(&t.p("c"), RENAMED | IS_DIR),
                ev(&t.p("c2"), RENAMED | IS_DIR),
                ev(&t.p("deep/x"), RENAMED | IS_DIR),
                ev(&t.p("x-moved"), RENAMED | IS_DIR),
            ],
        );
    }

    #[test]
    fn rename_away_and_back() {
        let t = Tmp::new("roundtrip");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        fs::rename(t.p("c"), t.p("tmp")).unwrap();
        fs::rename(t.p("tmp"), t.p("c")).unwrap();
        let r = RENAMED | IS_DIR;
        check(
            &o,
            idx,
            &[
                ev(&t.p("c"), r),
                ev(&t.p("tmp"), r),
                ev(&t.p("tmp"), r),
                ev(&t.p("c"), r),
            ],
        );
    }

    #[test]
    fn rename_a_found_folder() {
        let t = Tmp::new("rename-hit");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        // node_modules → nm-old (a normal folder now), and a nested one appears inside it
        fs::rename(t.p("a/node_modules"), t.p("a/nm-old")).unwrap();
        t.project("a/nm-old/pkg0", 1);
        let mut evs = vec![
            ev(&t.p("a/node_modules"), RENAMED | IS_DIR),
            ev(&t.p("a/nm-old"), RENAMED | IS_DIR),
        ];
        evs.extend(tree_events(&t.p("a/nm-old/pkg0/node_modules"), CREATED));
        check(&o, idx, &evs);
    }

    #[test]
    fn remove_package_json_under_a_rule_based_target() {
        // `.next` counts only next to package.json; without it, it is a normal folder
        // that is walked (and the node_modules inside it is found).
        let t = Tmp::new("rules");
        base(&t);
        t.file("web/package.json", 10);
        t.file("web/.next/cache/x.js", 5000);
        t.project("web/.next/server", 1);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        assert!(idx.contains_key(&t.p("web/.next")));
        assert!(!idx.contains_key(&t.p("web/.next/server/node_modules")));
        fs::remove_file(t.p("web/package.json")).unwrap();
        let plan = check(&o, idx, &[ev(&t.p("web/package.json"), REMOVED | FILE)]);
        assert_eq!(plan.deep, vec![t.p("web/.next")]);
        // and back: package.json again → .next is found again, the inner one is hidden
        let idx = index_of(&o);
        t.file("web/package.json", 10);
        check(&o, idx, &[ev(&t.p("web/package.json"), CREATED | FILE)]);
    }

    #[test]
    fn rust_target_appears_when_cargo_toml_is_added() {
        let t = Tmp::new("cargo");
        t.file("r/target/debug/app", 9000);
        t.project("r/target/x", 1); // found while `target` is a normal folder
        let o = opts(&t, "node,rust");
        let idx = index_of(&o);
        assert!(idx.contains_key(&t.p("r/target/x/node_modules")));
        t.file("r/Cargo.toml", 10);
        let plan = check(&o, idx, &[ev(&t.p("r/Cargo.toml"), CREATED | FILE)]);
        assert_eq!(plan.new_hits, vec![t.p("r/target")]);
    }

    #[test]
    fn contains_rule_satisfied_later() {
        // dotnet `obj` counts only when it contains project.assets.json
        let t = Tmp::new("contains");
        t.file("d/obj/Debug/x.dll", 7000);
        let o = opts(&t, "dotnet,node");
        let idx = index_of(&o);
        assert!(idx.is_empty());
        let f = t.file("d/obj/project.assets.json", 100);
        check(&o, idx, &[ev(&f, CREATED | FILE)]);
        // and removing it again
        let o2 = opts(&t, "dotnet,node");
        let idx = index_of(&o2);
        assert_eq!(idx.len(), 1);
        fs::remove_file(&f).unwrap();
        check(&o2, idx, &[ev(&f, REMOVED | FILE)]);
    }

    #[test]
    fn touching_a_project_updates_its_age() {
        let t = Tmp::new("age");
        base(&t);
        let o = opts(&t, "node");
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        for f in ["a/package.json", "a"] {
            fs::File::options()
                .write(true)
                .open(t.p(f))
                .or_else(|_| fs::File::open(t.p(f)))
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        let idx = index_of(&o);
        assert_eq!(idx[&t.p("a/node_modules")].mtime, Some(1_000_000_000));
        fs::write(t.p("a/package.json"), "{}").unwrap();
        check(&o, idx, &[ev(&t.p("a/package.json"), MODIFIED | FILE)]);
    }

    #[test]
    fn changes_in_ignored_or_hidden_folders_change_nothing() {
        let t = Tmp::new("ignored");
        base(&t);
        let mut o = opts(&t, "node");
        Arc::get_mut(&mut o).unwrap().exclude_hidden = true;
        let idx = index_of(&o);
        t.project(".hidden/p", 1);
        t.file(".git/objects/ab/cdef", 100);
        t.project("venv/q", 1);
        let mut evs = tree_events(&t.p(".hidden"), CREATED);
        evs.extend(tree_events(&t.p(".git"), CREATED));
        evs.extend(tree_events(&t.p("venv"), CREATED));
        let plan = check(&o, idx, &evs);
        assert!(plan.deep.is_empty() && plan.new_hits.is_empty());
    }

    #[test]
    fn symlinks_are_not_followed() {
        let t = Tmp::new("links");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        symlink(t.p("b"), t.p("link-to-b")).unwrap();
        symlink(t.p("b/node_modules"), t.p("c/node_modules")).unwrap();
        check(
            &o,
            idx,
            &[
                ev(&t.p("link-to-b"), CREATED | SYMLINK),
                ev(&t.p("c/node_modules"), CREATED | SYMLINK),
            ],
        );
    }

    #[test]
    fn replaced_found_folder_is_measured_again() {
        let t = Tmp::new("replace");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        let mut evs = rm_tree(&t.p("a/node_modules"));
        t.project("a", 6);
        evs.extend(tree_events(&t.p("a/node_modules"), CREATED));
        check(&o, idx, &evs);
    }

    #[test]
    fn must_scan_sub_dirs_walks_that_folder() {
        let t = Tmp::new("mustscan");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        t.project("deep/x/new", 1);
        fs::remove_dir_all(t.p("deep/x/y")).unwrap();
        let plan = check(&o, idx, &[ev(&t.p("deep/x"), MUST_SCAN_SUB_DIRS)]);
        assert_eq!(plan.deep, vec![t.p("deep/x")]);
    }

    #[test]
    fn a_folder_swapped_for_another_is_measured_again() {
        let t = Tmp::new("swap");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        fs::rename(t.p("a"), t.p("tmp")).unwrap();
        fs::rename(t.p("b"), t.p("a")).unwrap();
        let evs: Vec<_> = ["a", "tmp", "b"]
            .iter()
            .map(|d| ev(&t.p(d), RENAMED | IS_DIR))
            .collect();
        let plan = check(&o, idx, &evs);
        assert_eq!(plan.resize, vec![t.p("a/node_modules")]);
    }

    #[test]
    fn must_scan_sub_dirs_measures_what_is_below() {
        let t = Tmp::new("mustsize");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        t.file("deep/x/y/z/node_modules/pkg0/big.js", 300_000);
        check(&o, idx, &[ev(&t.p("deep/x"), MUST_SCAN_SUB_DIRS)]);
    }

    #[test]
    fn a_rename_that_only_changes_case_is_not_two_projects() {
        let t = Tmp::new("case");
        t.project("Proj", 1);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        fs::rename(t.p("Proj"), t.p("proj")).unwrap();
        let evs = [
            ev(&t.p("Proj"), RENAMED | IS_DIR),
            ev(&t.p("proj"), RENAMED | IS_DIR),
        ];
        check(&o, idx, &evs);
    }

    #[test]
    fn other_disks_below_the_root_are_always_walked() {
        // The journal says nothing about them: here, no event at all.
        let t = Tmp::new("mounts");
        base(&t);
        t.project("disk/old", 1);
        t.project("disk/stays", 1);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        fs::remove_dir_all(t.p("disk/old")).unwrap();
        t.project("disk/new", 2);
        t.file("disk/stays/node_modules/more.js", 90_000);
        // a late report of that mount changes nothing …
        let disk = [t.p("disk")];
        let late = |f| plan_from(&o, index_of(&o), &[ev(&disk[0], f)], &disk);
        assert_eq!(late(MOUNT).unwrap().deep, disk);
        // … but an unmount, lost events or another disk mean a full walk
        assert!(late(UNMOUNT).is_none());
        assert!(late(MOUNT | KERNEL_DROPPED).is_none());
        assert!(plan_from(&o, index_of(&o), &[ev(&t.p("a"), MOUNT)], &disk).is_none());
        let plan = plan_from(&o, idx, &[], &disk).unwrap();
        assert_eq!(plan.known.len(), 4);
        assert_eq!(plan.deep, vec![t.p("disk")]);
        assert_eq!(run(&o, Start::Incremental(plan)), full(&o));
    }

    #[test]
    fn a_trash_folder_swapped_for_a_symlink_redirects_nothing() {
        let t = Tmp::new("trash-swap");
        let mark = trash::MARK;
        t.file(&format!("p/{mark}/{mark}"), 5);
        t.file(&format!("p/{mark}/1-old/a.js"), 10);
        t.file(&format!("p/{mark}/1-old/big.bin"), 1_000_000);
        t.file(&format!("p/{mark}/loose"), 10);
        fs::set_permissions(
            t.p(&format!("p/{mark}/1-old")),
            std::os::unix::fs::PermissionsExt::from_mode(0o555),
        )
        .unwrap();
        // the victim has the same names, even a marker
        for f in [mark, "notes.txt", "loose", "1-old/a.js"] {
            t.file(&format!("victim/{f}"), 10);
        }
        t.file("victim/1-old/big.bin", 1_000_000);
        let d = t.p(&format!("p/{mark}"));
        let stuck = trash::empty_after(&opts(&t, "node"), &d, || {
            fs::rename(&d, t.p("p/moved")).unwrap();
            symlink(t.p("victim"), &d).unwrap();
        });
        assert_eq!(stuck, None);
        for f in [mark, "notes.txt", "loose", "1-old/a.js"] {
            assert_eq!(
                fs::read(t.p(&format!("victim/{f}"))).unwrap(),
                b"xxxxxxxxxx"
            );
        }
        assert!(t.p("victim/1-old/big.bin").exists());
        // the real trash folder was emptied, wherever it is now
        assert!(!t.p("p/moved/1-old").exists() && !t.p("p/moved/loose").exists());
    }

    #[test]
    fn root_level_changes() {
        let t = Tmp::new("rootlevel");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        t.project(".", 1); // the root itself becomes a project
        check(&o, idx, &tree_events(&t.p("node_modules"), CREATED));
    }

    #[test]
    fn lost_or_moved_history_means_a_full_walk() {
        let t = Tmp::new("full");
        base(&t);
        let o = opts(&t, "node");
        for f in [
            USER_DROPPED,
            KERNEL_DROPPED,
            IDS_WRAPPED,
            ROOT_CHANGED,
            MOUNT,
            UNMOUNT,
        ] {
            assert!(plan_from(&o, index_of(&o), &[ev(&t.p("a"), f)], &[]).is_none());
        }
        // the root (or a folder above it) was moved or removed
        let up = t.0.parent().unwrap();
        assert!(plan_from(&o, index_of(&o), &[ev(up, RENAMED | IS_DIR)], &[]).is_none());
        // unrelated paths elsewhere are ignored
        let other = Path::new("/somewhere/else/node_modules");
        assert!(plan_from(&o, index_of(&o), &[ev(other, CREATED | IS_DIR)], &[]).is_some());
    }

    #[test]
    fn folders_are_checked_again_right_before_deleting() {
        let t = Tmp::new("changed");
        let nm = t.project("a", 1);
        t.file("r/target/x", 10);
        symlink(&nm, t.p("b-node_modules-link")).unwrap();
        fs::create_dir_all(t.p("c")).unwrap();
        symlink(&nm, t.p("c/node_modules")).unwrap();
        let o = opts(&t, "node,rust");
        assert!(allowed(&o, &nm, false).is_ok());
        let why = |p: &Path| {
            let e = allowed(&o, p, false).err();
            e.map(|e| e.changed()).unwrap_or_default()
        };
        assert!(why(&t.p("c/node_modules")).contains("symlink"));
        assert!(why(&t.p("gone/node_modules")).contains("cannot access"));
        assert!(why(&t.p("a/package.json")).contains("not a directory"));
        assert!(why(&t.p("r/target")).contains("no longer")); // no Cargo.toml
        assert!(why(&t.p("r")).contains("no longer")); // not a target name
                                                       // `delete --force` may name any real directory, but never a symlink
        assert!(allowed(&o, &t.p("r"), true).is_ok());
        assert!(allowed(&o, &t.p("c/node_modules"), true).is_err());
    }

    #[test]
    fn index_file_round_trip() {
        let t = Tmp::new("file");
        base(&t);
        let cache = t.p("cache");
        let o = opts(&t, "node");
        // index::save/load use cache::dir(), which reads XDG_CACHE_HOME
        // (only this test sets it, to a folder inside its own tree).
        std::env::set_var("XDG_CACHE_HOME", &cache);
        let st = Stamp {
            uuid: "ABC-123".into(),
            event_id: 42,
            mounts: vec!["/x/disk".into()],
        };
        let hits: Vec<_> = full(&o)
            .into_iter()
            .map(|(p, (b, m))| (p.clone(), cache::signature(&p), b, m))
            .collect();
        let repos = BTreeSet::from([t.p("a")]);
        let changed = BTreeMap::from([(t.p("b/src"), 99)]);
        index::save(&o, &st, 1234, &hits, &repos, &changed);
        let idx = index::load(&o).expect("index written");
        std::env::remove_var("XDG_CACHE_HOME");
        assert_eq!(idx.stamp, st);
        assert_eq!(idx.root, o.root);
        assert_eq!(idx.walked, 1234);
        assert_eq!(idx.repos, repos);
        assert_eq!(idx.changed, BTreeSet::from([t.p("b/src")]));
        assert_eq!(idx.hits.len(), 4);
        for (p, sig, b, m) in hits {
            assert_eq!(
                idx.hits[&p],
                Entry {
                    bytes: b,
                    mtime: m,
                    sig
                }
            );
        }
        assert!(fs::read_dir(cache.join("purgeon"))
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("index-")));
    }

    #[test]
    fn opening_a_folder_never_follows_a_symlink() {
        // One system call decides, so there is no moment to swap in a symlink.
        let t = Tmp::new("nofollow");
        t.file("real/x.js", 10);
        symlink(t.p("real"), t.p("link")).unwrap();
        assert!(open_dir(&Loc::root(&t.p("real"))).is_ok());
        assert!(open_dir(&Loc::root(&t.p("link"))).is_err());
        assert!(open_dir(&Loc::root(&t.p("real/x.js"))).is_err());
        let parent = Arc::new(open_dir(&Loc::root(&t.0)).unwrap());
        let child = |n: &str| Loc::child(&parent, n.as_bytes());
        assert!(open_dir(&child("real")).is_ok());
        assert!(open_dir(&child("link")).is_err());
    }

    /// Run one `#[ignore]`d test in a process of its own, with the cache inside `t`.
    fn run_child(t: &Tmp, name: &str) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("tests::{name}"), "--ignored"])
            .env("XDG_CACHE_HOME", t.p("cache"))
            .env("PURGEON_TEST_TREE", &t.0)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    /// In such a test: the tree to work in. None when somebody runs it directly.
    fn child_tree() -> Option<PathBuf> {
        let root = PathBuf::from(std::env::var_os("PURGEON_TEST_TREE")?);
        assert!(root.join(".purgeon-fixture").is_file());
        Some(root)
    }

    #[test]
    fn a_background_process_that_cannot_start_is_reported() {
        // Needs its own XDG_CACHE_HOME, so the check runs in a process of its own.
        let t = Tmp::new("no-reaper");
        t.project("a", 2);
        run_child(&t, "no_reaper_child");
    }

    #[test]
    #[ignore = "run by a_background_process_that_cannot_start_is_reported"]
    fn no_reaper_child() {
        let Some(root) = child_tree() else { return };
        let nm = root.join("a/node_modules");
        let mut o = base_opts(false);
        o.mode = Mode::Delete;
        o.force = true;
        o.background = true;
        o.exe = Some(root.join("no-such-program"));
        let mut got = Vec::new();
        let request = Request {
            path: nm.clone(),
            grounds: Grounds::AnyDir,
        };
        delete_paths(&Arc::new(o), &[request], true, &mut |ev| {
            got.push(match ev {
                Event::Deleted(0, Err(e)) => e,
                _ => "unexpected event".into(),
            })
        });
        assert_eq!(got.len(), 1);
        assert!(got[0].contains("could not start"), "{got:?}");
        assert!(!nm.exists());
    }

    /// How many threads are in unlink_at right now, and the most there ever were.
    pub struct Unlinking;
    static UNLINKING: AtomicUsize = AtomicUsize::new(0);
    static MOST_UNLINKING: AtomicUsize = AtomicUsize::new(0);
    impl Unlinking {
        pub fn start() -> Unlinking {
            MOST_UNLINKING.fetch_max(UNLINKING.fetch_add(1, SeqCst) + 1, SeqCst);
            Unlinking
        }
    }
    impl Drop for Unlinking {
        fn drop(&mut self) {
            UNLINKING.fetch_sub(1, SeqCst);
        }
    }

    #[test]
    fn deletes_at_the_same_time_share_one_thread_limit() {
        // The counter is for the whole process, so the check runs in one of its own.
        let t = Tmp::new("slots");
        for i in 0..12 {
            t.project(&format!("p{i}"), 60);
        }
        run_child(&t, "shared_limit_child");
    }

    #[test]
    #[ignore = "run by deletes_at_the_same_time_share_one_thread_limit"]
    fn shared_limit_child() {
        let Some(root) = child_tree() else { return };
        let mut o = base_opts(false);
        o.threads = 2;
        o.threads_set = true;
        let o = Arc::new(o);
        // What pressing space on one folder after the other does in the TUI.
        let deletes: Vec<_> = (0..12)
            .map(|i| {
                let (o, nm) = (o.clone(), root.join(format!("p{i}/node_modules")));
                thread::spawn(move || {
                    let request = Request {
                        path: nm.clone(),
                        grounds: Grounds::Target,
                    };
                    let mut ok = false;
                    delete_paths(&o, &[request], false, &mut |ev| {
                        if let Event::Deleted(0, r) = ev {
                            ok = r.is_ok();
                        }
                    });
                    ok && !nm.exists()
                })
            })
            .collect();
        for d in deletes {
            assert!(d.join().unwrap());
        }
        // Each delete's own thread also removes its batch folder in the trash, outside
        // the limit, but with remove_dir, which is not counted.
        let most = MOST_UNLINKING.load(SeqCst);
        assert!((1..=2).contains(&most), "{most} threads at once");
    }

    #[test]
    fn a_busy_disk_does_not_hold_up_deletes_on_another() {
        let (slow, fast) = (Arc::new(Turns::new(1)), Arc::new(Turns::new(1)));
        let _hanging = slow.take();
        let (tx, rx) = channel();
        for (name, disk) in [("slow", slow.clone()), ("fast", fast)] {
            let tx = tx.clone();
            thread::spawn(move || {
                let _turn = disk.take();
                let _ = tx.send(name);
            });
        }
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok("fast"));
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn folders_on_one_disk_share_their_turns() {
        let t = Tmp::new("disks");
        t.file("a/x", 1);
        t.file("b/x", 1);
        let turns = |p: PathBuf| Turns::on_disk_of(&open_dir(&Loc::root(&p)).unwrap(), 2);
        assert!(Arc::ptr_eq(&turns(t.p("a")), &turns(t.p("b"))));
        // /dev is a file system of its own, on macOS and on Linux
        assert!(!Arc::ptr_eq(&turns(t.p("a")), &turns("/dev".into())));
    }

    #[test]
    fn the_background_process_gets_the_thread_count() {
        let args = |o: &Opts| -> Vec<String> {
            let c = trash::reaper(o, &["/t/.purgeon-trash".into()]).unwrap();
            c.get_args().map(|a| a.to_string_lossy().into()).collect()
        };
        let mut o = base_opts(false);
        o.exe = Some("/bin/purgeon".into());
        assert_eq!(args(&o), ["__reap", "/t/.purgeon-trash"]);
        o.threads = 3;
        o.threads_set = true;
        assert_eq!(args(&o), ["__reap", "-j", "3", "/t/.purgeon-trash"]);
    }

    // ── git worktrees ──

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-C",
            ])
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {err}");
    }

    /// `main` with one commit, and worktrees of it on branches of their own.
    fn repo_with(t: &Tmp, trees: &[&str]) -> Opts {
        let main = t.p("main");
        fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "trunk"]);
        fs::write(main.join(".gitignore"), "ignored\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "a"]);
        for w in trees {
            let path = t.p(w);
            git(&main, &["worktree", "add", "-q", path.to_str().unwrap()]);
        }
        repo_opts(t)
    }

    fn repo_opts(t: &Tmp) -> Opts {
        let mut o = base_opts(true);
        (o.root, o.worktrees) = (t.p(""), true);
        o.exe = Some(t.p("no-such-program"));
        o
    }

    fn found(o: &Opts, repos: &[PathBuf]) -> Vec<PathBuf> {
        let repos = repos.iter().cloned().collect();
        worktree::find(o, &repos)
            .into_iter()
            .map(|w| w.path)
            .collect()
    }

    #[test]
    fn finds_linked_worktrees_and_nothing_else() {
        let t = Tmp::new("wt-find");
        let mut o = repo_with(&t, &["w1", "sub/w2", "locked", "skip/w3", "moved"]);
        let main = t.p("main");
        git(
            &main,
            &["worktree", "lock", t.p("locked").to_str().unwrap()],
        );
        // Not (or no longer) worktrees: a repository of its own, a link git does not know, a
        // symlink to a worktree, and a worktree moved behind git's back.
        fs::create_dir_all(t.p("own")).unwrap();
        git(&t.p("own"), &["init", "-q"]);
        fs::create_dir_all(t.p("fake")).unwrap();
        fs::copy(t.p("w1/.git"), t.p("fake/.git")).unwrap();
        symlink(t.p("w1"), t.p("link")).unwrap();
        fs::rename(t.p("moved"), t.p("moved-away")).unwrap();
        o.excludes = vec![b"skip".to_vec()];
        let want = vec![t.p("sub/w2"), t.p("w1")];
        // from the repository, or from any worktree of it
        assert_eq!(found(&o, std::slice::from_ref(&main)), want);
        assert_eq!(found(&o, &[t.p("w1")]), want);
        for not in [
            "main",
            "own",
            "fake",
            "link",
            "locked",
            "moved-away",
            "none",
        ] {
            assert_eq!(worktree::at(&t.p(not)), None, "{not}");
        }
        // -x: nothing in hidden folders
        git(
            &main,
            &["worktree", "add", "-q", t.p(".agents/w4").to_str().unwrap()],
        );
        assert_eq!(found(&o, std::slice::from_ref(&main)).len(), 3);
        o.exclude_hidden = true;
        assert_eq!(found(&o, std::slice::from_ref(&main)), want);
        // Only below the folder that is searched, never that folder itself.
        o.root = t.p("sub");
        assert_eq!(found(&o, std::slice::from_ref(&main)), [t.p("sub/w2")]);
        o.root = t.p("sub/w2");
        assert!(found(&o, &[main]).is_empty());
    }

    fn unsaved(o: &Opts, dir: &Path) -> Option<String> {
        worktree::unsaved(o, &worktree::at(dir).expect("a worktree"))
    }

    #[test]
    fn knows_what_a_worktree_would_lose() {
        let t = Tmp::new("wt-work");
        let o = repo_with(
            &t,
            &[
                "clean", "new", "edited", "commit", "alone", "merge", "broken",
            ],
        );
        let commit = ["commit", "-q", "--allow-empty", "-m", "b"];
        fs::write(t.p("clean/ignored"), "x").unwrap();
        for i in 0..50 {
            t.file(&format!("new/folder/{i}"), 1);
        }
        fs::write(t.p("edited/.gitignore"), "x").unwrap();
        git(&t.p("commit"), &commit); // stays, on its branch
        git(&t.p("alone"), &["checkout", "-q", "--detach"]);
        assert_eq!(unsaved(&o, &t.p("alone")), None);
        // another message: the same commit as above would be on a branch
        git(&t.p("alone"), &["commit", "-q", "--allow-empty", "-m", "c"]);
        fs::write(t.p("alone/file"), "x").unwrap();
        fs::write(t.p("main/.git/worktrees/merge/MERGE_HEAD"), "x").unwrap();
        fs::write(t.p("main/.git/worktrees/broken/HEAD"), "x").unwrap();
        for (dir, want) in [
            ("clean", None),
            ("commit", None),
            ("new", Some("50 files not committed")),
            ("edited", Some("1 file not committed")),
            ("alone", Some("1 file not committed, 1 commit on no branch")),
            ("merge", Some("in the middle of a merge or rebase")),
            ("broken", Some("git could not check it")),
        ] {
            assert_eq!(unsaved(&o, &t.p(dir)).as_deref(), want, "{dir}");
        }
    }

    #[test]
    fn looking_at_a_worktree_runs_no_command_from_its_repository() {
        let t = Tmp::new("wt-filter");
        let o = repo_with(&t, &["w"]);
        let (main, w, ran) = (t.p("main"), t.p("w"), t.p("ran"));
        fs::write(w.join(".gitattributes"), "* filter=x\n").unwrap();
        fs::write(w.join("a"), "x").unwrap();
        git(&w, &["add", "."]);
        git(&w, &["commit", "-q", "-m", "b"]);
        assert_eq!(unsaved(&o, &w), None);
        let command = format!("touch '{}'; cat", ran.display());
        // a name with `=` cannot be overridden with `git -c`
        for (key, attributes) in [
            ("filter.x.clean", "* filter=x\n"),
            ("filter.a=b.process", "* filter=a=b\n"),
        ] {
            git(&main, &["config", key, &command]);
            fs::write(w.join(".gitattributes"), attributes).unwrap();
            fs::write(w.join("a"), "y").unwrap(); // or git would not have to run it
            let why = unsaved(&o, &w).unwrap();
            assert!(why.contains("filter commands of its own"), "{key}: {why}");
            assert!(!ran.exists(), "{key}");
            git(&main, &["config", "--unset", key]);
        }
        // the trap works: this is what git does by itself
        git(&main, &["config", "filter.x.clean", &command]);
        fs::write(w.join(".gitattributes"), "* filter=x\n").unwrap();
        git(&w, &["status"]);
        assert!(ran.exists());
    }

    #[test]
    fn a_repository_inside_a_worktree_counts_as_unsaved_work() {
        let t = Tmp::new("wt-inside");
        let o = Arc::new(repo_with(&t, &["outer", "plain"]));
        let inner = t.p("outer/ignored/inner"); // git status does not mention it
        git(
            &t.p("main"),
            &["worktree", "add", "-q", inner.to_str().unwrap()],
        );
        let (tx, rx) = channel();
        start_scan(o.clone(), tx);
        let (mut paths, mut works) = (HashMap::new(), HashMap::new());
        for ev in rx {
            match ev {
                Event::Worktree(id, w) => drop(paths.insert(id, w.path)),
                Event::Checked(id, w) => drop(works.insert(id, w)),
                Event::ScanDone(_) => break,
                _ => {}
            }
        }
        let work = |p: &Path| works[paths.iter().find(|x| x.1 == p).unwrap().0].clone();
        assert_eq!(paths.len(), 3);
        assert_eq!(work(&t.p("plain")), worktree::Work::Saved);
        assert_eq!(work(&inner), worktree::Work::Saved);
        let inside = "1 other git repository inside";
        assert_eq!(
            work(&t.p("outer")),
            worktree::Work::Unsaved(inside.to_string())
        );

        // A repository may also be where a scan was told not to look, or never looks. It is
        // found by the last check too, when it came after the scan.
        let mut o = repo_opts(&t);
        o.exclude_hidden = true;
        o.excludes = vec![b"skip".to_vec()];
        o.ignored = vec![b".cache".to_vec()];
        o.targets = vec![Target::plain("node_modules"), Target::plain("build")];
        let hide = [
            "ignored/.hidden/a",
            "ignored/skip/a",
            "ignored/.cache/a",
            "ignored/build",
        ];
        for place in hide {
            assert!(worktree::check(&o, &t.p("plain"), None).is_ok());
            let dir = t.p("plain").join(place);
            fs::create_dir_all(&dir).unwrap();
            git(&dir, &["init", "-q"]);
            let why = worktree::check(&o, &t.p("plain"), None).unwrap_err();
            assert!(why.contains(inside), "{place}: {why}");
            fs::remove_dir_all(t.p("plain/ignored")).unwrap();
        }
        // what a package manager checked out can be fetched again
        let package = t.p("plain/ignored/node_modules/x");
        fs::create_dir_all(&package).unwrap();
        git(&package, &["init", "-q"]);
        assert!(worktree::check(&o, &t.p("plain"), None).is_ok());
        // but a worktree of the same repository is known wherever it is
        let hidden = t.p("plain/ignored/node_modules/tree");
        let add = ["worktree", "add", "-q", hidden.to_str().unwrap()];
        git(&t.p("main"), &add);
        assert!(worktree::check(&o, &t.p("plain"), None).is_err());
        assert!(worktree::check(&o, &t.p("plain"), Some(inside)).is_ok());
        // and a locked one keeps everything around it, also after a yes
        git(
            &t.p("main"),
            &["worktree", "lock", hidden.to_str().unwrap()],
        );
        assert_eq!(worktree::at(&t.p("plain")), None);
        assert!(worktree::check(&o, &t.p("plain"), Some(inside)).is_err());
    }

    #[test]
    fn a_folder_that_cannot_be_read_may_hold_work() {
        use std::os::unix::fs::PermissionsExt;
        let t = Tmp::new("wt-closed");
        let o = repo_with(&t, &["w"]);
        let closed = t.p("w/ignored/closed");
        fs::create_dir_all(&closed).unwrap();
        let mode = |m| fs::set_permissions(&closed, fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        let root = fs::read_dir(&closed).is_ok(); // root may read everything
        let why = unsaved(&o, &t.p("w"));
        mode(0o755);
        let want = (!root).then_some("a folder in it cannot be read");
        assert_eq!(why.as_deref(), want);
    }

    #[test]
    fn worktrees_are_checked_again_right_before_they_go() {
        let t = Tmp::new("wt-last");
        let o = repo_with(&t, &["ok", "edited", "agreed", "locked"]);
        let o = Arc::new(o);
        let paths = ["ok", "edited", "agreed", "locked", "main"].map(|p| t.p(p));
        // all of this after the user has seen the list
        fs::write(paths[1].join("file"), "x").unwrap();
        fs::write(paths[2].join("file"), "x").unwrap();
        git(&paths[4], &["worktree", "lock", paths[3].to_str().unwrap()]);
        let check = |p: &Path, agreed: Option<&str>| {
            let request = Request {
                path: p.to_path_buf(),
                grounds: Grounds::Worktree {
                    agreed: agreed.map(str::to_string),
                },
            };
            check_deletable(&o, &request).is_ok()
        };
        let one = Some("1 file not committed");
        for (i, p) in paths.iter().enumerate() {
            assert_eq!(check(p, None), i == 0, "{p:?}");
            assert_eq!(check(p, one), i < 3, "{p:?}");
        }
        // more than the user was told about
        fs::write(paths[2].join("another"), "x").unwrap();
        assert!(!check(&paths[2], one));
        assert!(check(&paths[2], Some("2 files not committed")));
    }

    #[test]
    fn a_checkout_is_never_a_build_folder() {
        let t = Tmp::new("wt-target");
        let mut o = repo_with(&t, &["main/build", "main/plain"]);
        o.targets = vec![Target::plain("build")];
        o.ignored = vec![b".git".to_vec()];
        fs::create_dir_all(t.p("own/build")).unwrap();
        git(&t.p("own/build"), &["init", "-q"]);
        t.file("real/build/x", 1);
        let o = Arc::new(o);
        let found: Vec<PathBuf> = full(&o).into_keys().collect();
        assert_eq!(found, [t.p("real/build")]);
        for (dir, ok) in [
            ("main/build", false),
            ("own/build", false),
            ("real/build", true),
        ] {
            assert_eq!(allowed(&o, &t.p(dir), false).is_ok(), ok, "{dir}");
        }
    }

    // ── how old a project is ──

    /// Make everything in the tree look as if it was last touched in 2020.
    fn make_old(t: &Tmp) {
        let ok = Command::new("find")
            .arg(&t.0)
            .args(["-exec", "touch", "-h", "-t", "202001010000", "{}", "+"])
            .status();
        assert!(ok.unwrap().success());
    }

    /// The projects that count as changed lately, after a scan with `start`.
    fn young(t: &Tmp, o: &Arc<Opts>, start: Start) -> Vec<String> {
        let (tx, rx) = channel();
        start_search(o.clone(), tx, start);
        let (mut projects, mut changed) = (Vec::new(), BTreeMap::new());
        for ev in rx {
            match ev {
                Event::Found(_, p, _) => projects.push(p.parent().unwrap().to_path_buf()),
                Event::Changed(dir, newest) => drop(changed.insert(dir, newest)),
                Event::ScanDone(_) => break,
                _ => {}
            }
        }
        let mut ages = Ages::new(changed);
        let since = now_secs() - RECENT_SECS;
        projects.retain(|p| ages.of(p, project_mtime(&p.join("x"))) >= Some(since));
        projects.sort();
        projects.iter().map(|p| display_path(&t.0, p)).collect()
    }

    #[test]
    fn an_edited_source_file_makes_a_project_young() {
        let t = Tmp::new("ages");
        for p in [
            "edited", "ds", "hit", "still", "repo/a", "repo/b", "commit/a",
        ] {
            t.project(p, 1);
            t.file(&format!("{p}/src/deep/main.rs"), 1);
        }
        for r in ["repo", "commit"] {
            git(&t.p(r), &["init", "-q"]);
            t.file(&format!("{r}/.git/logs/HEAD"), 1);
        }
        let mut o = Arc::into_inner(opts(&t, "node")).unwrap();
        o.recent = Some(RECENT_SECS);
        let o = Arc::new(o);
        let scan = || Start::Scan(t.0.clone());
        make_old(&t);
        assert!(young(&t, &o, scan()).is_empty());
        // Writing to a file leaves the time of its folder alone.
        let edits = [
            "edited/src/deep/main.rs",
            "repo/a/src/deep/main.rs",
            "commit/.git/logs/HEAD",
        ];
        edits.iter().for_each(|f| drop(t.file(f, 2)));
        t.file("hit/node_modules/pkg0/index.js", 2); // not the project itself
        t.file("ds/src/.DS_Store", 1);
        make_dir_old(&t.p("ds/src"));
        let want = ["commit/a", "edited", "repo/a", "repo/b"];
        assert_eq!(young(&t, &o, scan()), want);

        // Only these folders have to be looked at again when the journal names them.
        let dirs = ["edited/src/deep", "repo/a/src/deep", "ds/src", "gone"];
        let plan = Plan {
            known: index_of(&o).into_iter().collect(),
            look: dirs.iter().map(|d| t.p(d)).collect(),
            ..Plan::default()
        };
        assert_eq!(young(&t, &o, Start::Incremental(plan)), want);
    }

    fn make_dir_old(dir: &Path) {
        let mut touch = Command::new("touch");
        touch.args(["-t", "202001010000"]).arg(dir);
        assert!(touch.status().unwrap().success());
    }

    #[test]
    fn only_folders_a_scan_gets_into_count() {
        let t = Tmp::new("searched");
        t.project("a", 1);
        t.file("a/src/x", 1);
        t.file("a/.git/x", 1);
        let o = opts(&t, "node");
        assert!(searched(&o, &t.0) && searched(&o, &t.p("a/src")));
        for not in ["a/.git", "a/node_modules/pkg0"] {
            assert!(!searched(&o, &t.p(not)), "{not}");
        }
        assert!(!searched(&o, Path::new("/elsewhere")));
    }

    #[test]
    fn remembers_repositories_between_scans() {
        let t = Tmp::new("wt-index");
        let hits = HashMap::from([(
            t.p("a/node_modules"),
            Entry {
                bytes: 1,
                mtime: None,
                sig: 0,
            },
        )]);
        let events = [
            "b/.git",
            "c/.git/worktrees/x/HEAD",
            "c/d/file",
            "a/node_modules/p/.git/HEAD",
            "e/.gitignore",
        ]
        .map(|p| ev(&t.p(p), 0));
        let want = BTreeSet::from([t.p("b"), t.p("c")]);
        assert_eq!(changed_repos(&hits, &events), want);
    }
}

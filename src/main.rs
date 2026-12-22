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

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::raw::{c_char, c_int, c_ulong};
use std::os::unix::ffi::OsStrExt;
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

struct Opts {
    root: PathBuf,
    targets: Vec<Target>,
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
    /// `-j` was given (otherwise deletion uses more threads than scanning)
    threads_set: bool,
    mode: Mode,
    format: Format,
    sort: Sort,
    yes: bool,
    dry_run: bool,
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
      --limit N             Only the first N results (after sorting)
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
  -a, --select-all          Start with every result selected
      --dry-run             Pretend to delete

TUI KEYS
  ↑/↓ k/j move · PgUp/PgDn · g/G top/bottom
  t / v     select/unselect row        a  select / unselect all (visible)
  space / d delete selected rows (or the current row if none) — asks first if >1;
            q while deleting frees the rest of the space in the background
  /         filter by path text        s  cycle sort (size/path/age/found)
  o         open the project in Finder q/Esc quit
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
        dry_run: false,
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
            }
            "--node-modules" => o.targets = vec![Target::plain("node_modules")],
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
            "--dry-run" => o.dry_run = true,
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
    if !o.no_cache && !o.no_size {
        o.cache = cache::load();
    }
    if o.mode == Mode::Tui && !interactive {
        o.mode = Mode::Scan;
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
// `list_dir` calls `f(name, is_dir, allocated_bytes)` for every entry.
// Symlinks are never reported as directories, so they are never followed.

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
        _need_size: bool,
        mut f: impl FnMut(&[u8], bool, u64),
    ) -> io::Result<()> {
        let fd = dir.as_raw_fd();
        let mut al = AttrList {
            bitmapcount: 5,
            reserved: 0,
            commonattr: ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_NAME | ATTR_CMN_ERROR | ATTR_CMN_OBJTYPE,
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
                let alloc = if ret_file & ATTR_FILE_ALLOCSIZE != 0 {
                    rd_u64(b, q)
                } else {
                    0
                };
                f(name, objtype == VDIR, alloc);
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
        need_size: bool,
        mut f: impl FnMut(&[u8], bool, u64),
    ) -> io::Result<()> {
        for e in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
            let Ok(e) = e else { continue };
            let Ok(ft) = e.file_type() else { continue };
            let is_dir = ft.is_dir();
            let alloc = if need_size && !is_dir {
                e.metadata().map(|m| m.blocks() * 512).unwrap_or(0)
            } else {
                0
            };
            f(e.file_name().as_bytes(), is_dir, alloc);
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
    /// how many workers this search has
    threads: usize,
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
            Job::Size(found, loc) => size(&sh, found, loc, &mut buf, &mut local),
            Job::Remove(node) => {
                let _slot = DELETE_SLOTS.take(sh.threads);
                remove(&sh, node, &mut buf, &mut local)
            }
            Job::Big(id, loc) => {
                let _slot = DELETE_SLOTS.take(sh.threads);
                remove_big(&sh, id, loc, &mut buf, &mut local)
            }
        }
        sh.finish_one();
        sh.share(&mut local);
    }
}

fn scan(sh: &Shared, dir: &Path, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let o = &sh.opts;
    let Ok(fd) = open_dir(&loc) else {
        return;
    };
    drop(loc);
    let mut names: Vec<Vec<u8>> = Vec::new();
    let _ = lister::list_fd(&fd, buf, false, |name, is_dir, _| {
        if is_dir {
            names.push(name.to_vec());
        }
    });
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
    // A target whose rules fail is just a normal folder (npkill R21).
    if let Some(t) = o.targets.iter().find(|t| t.name == name) {
        if t.matches(&parent.join(OsStr::from_bytes(name))) {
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

fn size(sh: &Shared, found: Arc<Found>, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let mut sum = 0u64;
    let mut subdirs: Vec<Vec<u8>> = Vec::new();
    if let Ok(fd) = open_dir(&loc) {
        drop(loc);
        let _ = lister::list_fd(&fd, buf, true, |name, is_dir, alloc| {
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
    let _ = lister::list_fd(&fd, buf, true, |name, is_dir, alloc| {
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
            if let Err(e) = lister::list_fd(&fd, buf, count, |name, is_dir, alloc| {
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

/// Default number of threads that delete (`-j` overrides it). unlink(2) mostly waits on the
/// file system, so on Linux more threads than CPUs keep it busy (~25 % faster than 6 on a
/// small tree with 4 CPUs). APFS serializes much of it: on an M4 Pro 4 threads are the
/// fastest, 6 take ~25 % longer and 16 more than that, because they fight over kernel locks.
/// More threads do not help on a cold disk either.
const DELETE_THREADS: usize = if cfg!(target_os = "macos") { 4 } else { 16 };

/// Every running delete takes its turns here, one per directory. In the TUI each keypress
/// starts a delete with its own workers; without a common limit 24 folders deleted one by
/// one meant 384 threads in unlink(2), more than 10x slower than one delete of all 24.
static DELETE_SLOTS: Slots = Slots::new();

struct Slots {
    used: Mutex<usize>,
    cv: Condvar,
}

/// A turn, given back when dropped.
struct Slot<'a>(&'a Slots);

impl Slots {
    const fn new() -> Slots {
        Slots {
            used: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    /// Wait until fewer than `limit` turns are taken, by anyone, and take one.
    fn take(&self, limit: usize) -> Slot<'_> {
        let mut used = self.used.lock().unwrap();
        while *used >= limit.max(1) {
            used = self.cv.wait(used).unwrap();
        }
        *used += 1;
        Slot(self)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *self.0.used.lock().unwrap() -= 1;
        self.0.cv.notify_one();
    }
}

fn start_search(opts: Arc<Opts>, tx: Sender<Event>, start: Start) {
    let is_remove = matches!(start, Start::Remove(..) | Start::RemoveBig(_));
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
    let threads = if is_remove && !opts.threads_set {
        DELETE_THREADS
    } else {
        opts.threads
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
        threads,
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
        let (start, walked) = match plan {
            Some((p, walked)) => (Start::Incremental(p), walked),
            None => (Start::Scan(opts.root.clone()), now_secs()),
        };
        start_search(opts.clone(), itx, start);
        let mut pending: HashMap<usize, (PathBuf, u64)> = HashMap::new();
        let mut done: Vec<(PathBuf, u64, u64, Option<u64>)> = Vec::new();
        for ev in irx {
            match ev {
                Event::Found(id, p, sig) => {
                    pending.insert(id, (p.clone(), sig));
                    let _ = tx.send(Event::Found(id, p, sig));
                }
                Event::Sized(id, bytes) => {
                    if let Some((p, sig)) = pending.remove(&id) {
                        let m = project_mtime(&p);
                        done.push((p.clone(), sig, bytes, m));
                        let _ = tx.send(Event::Known(id, p, sig, bytes, m));
                    }
                }
                Event::Known(id, p, sig, bytes, m) => {
                    pending.remove(&id);
                    done.push((p.clone(), sig, bytes, m));
                    let _ = tx.send(Event::Known(id, p, sig, bytes, m));
                }
                Event::ScanDone(_) => {
                    let took = t0.elapsed();
                    // Written before ScanDone is passed on: the caller may exit right after.
                    if let Some(st) = &stamp {
                        index::save(&opts, st, walked, &done);
                    }
                    let _ = tx.send(Event::ScanDone(took));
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

#[derive(Clone, Copy)]
struct DeletePolicy {
    /// `delete --force`: any real directory may go, not only TARGET folders.
    any_dir: bool,
    /// Ctrl-C also stops deletes in place, which nothing can take over. (In the TUI, `q`
    /// waits for them instead.)
    stop_in_place: bool,
}

/// Delete `paths`. Each folder is first renamed into a trash folder on the same
/// filesystem: all or nothing, so a project never ends up with half a folder. Then its
/// space is freed, here (reporting progress) or by a detached background process
/// (`--background`, or when the user leaves). Folders that cannot be moved are deleted
/// in place. `on` gets any number of `Freed`, then one `Deleted` or `Pending` per path.
fn delete_paths(
    opts: &Arc<Opts>,
    paths: &[PathBuf],
    policy: DeletePolicy,
    on: &mut dyn FnMut(Event),
) {
    let mut in_place: Vec<usize> = Vec::new();
    let mut ids: Vec<usize> = Vec::new();
    let mut entries: Vec<Doomed> = Vec::new();
    let mut batches: Vec<trash::Batch> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        let fail = if LEAVE.load(SeqCst) {
            Some("interrupted, not deleted".to_string())
        } else {
            // Results may come from an index or a scan that ran a while ago (TUI): check
            // each folder again right before it goes.
            check_deletable(opts, p, policy.any_dir)
                .err()
                .map(|e| e.changed())
        };
        if let Some(why) = fail {
            on(Event::Deleted(i, Err(format!("{}: {why}", p.display()))));
            continue;
        }
        match trash::move_in(p, &mut batches) {
            Ok(entry) => {
                ids.push(i);
                entries.push(entry);
            }
            Err(_) => in_place.push(i),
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
                        paths[ids[k]].display(),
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
                    paths[i].display()
                );
                on(Event::Deleted(i, Err(why)));
            }),
        }
    } else {
        trash_dirs.iter().for_each(|d| trash::tidy(d));
    }
    let mut slow: Vec<Doomed> = Vec::new();
    in_place.retain(|&i| match Doomed::at(&paths[i]) {
        Ok(d) => {
            slow.push(d);
            true
        }
        Err(e) => {
            on(Event::Deleted(
                i,
                Err(format!("{}: {e}", paths[i].display())),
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
    let started = !(policy.stop_in_place && LEAVE.load(SeqCst));
    run_removal(opts, start, policy.stop_in_place, |ev| match ev {
        Event::Freed(k, b) => on(Event::Freed(in_place[k], b)),
        Event::Deleted(k, r) => {
            let i = in_place[k];
            open.remove(&i);
            on(Event::Deleted(
                i,
                r.map_err(|e| format!("{}: {e}", paths[i].display())),
            ));
        }
        _ => {}
    });
    for i in open {
        let what = match started {
            true => "interrupted while deleting",
            false => "interrupted, not deleted",
        };
        let why = format!("{}: {what}", paths[i].display());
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
        }
    }
}

/// The one rule for what may be deleted: a real directory (never a symlink) and, unless
/// `any_dir`, named like a TARGET whose rules hold.
fn check_deletable<'a>(opts: &'a Opts, p: &Path, any_dir: bool) -> Result<(), NotDeletable<'a>> {
    let m = fs::symlink_metadata(p).map_err(NotDeletable::Missing)?;
    if m.file_type().is_symlink() {
        return Err(NotDeletable::Symlink);
    }
    if !m.is_dir() {
        return Err(NotDeletable::NotDir);
    }
    if any_dir {
        return Ok(());
    }
    let name = p.file_name().map(|n| n.as_bytes()).unwrap_or_default();
    match opts.targets.iter().find(|t| t.name == name) {
        None => Err(NotDeletable::NotTarget),
        Some(t) if !t.matches(p) => Err(NotDeletable::RulesFail(t)),
        Some(_) => Ok(()),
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
                let _ = lister::list_fd(&fd, &mut buf, false, |name, is_dir, _| {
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

    fn device(fd: &OwnedFd) -> io::Result<u64> {
        Ok(fs::File::from(fd.try_clone()?).metadata()?.dev())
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

    /// Start a detached `purgeon __reap DIR...` that outlives this process.
    pub fn spawn_reaper(opts: &Opts, dirs: &[PathBuf]) -> io::Result<()> {
        let exe = opts
            .exe
            .as_ref()
            .ok_or_else(|| io::Error::other("cannot find the purgeon program"))?;
        let mut c = Command::new(exe);
        c.arg("__reap")
            .args(dirs)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            c.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
        let mut child = c.spawn()?;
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
            let _ = lister::list_fd(&fd, &mut buf, false, |name, is_dir, _| {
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

// ───────────────────── incremental rescans (change journal) ─────────────────────

/// An index of the folders one scan found, so the next scan only has to look at
/// what the file system's change journal (macOS FSEvents) says has changed since.
///
/// One file per root + options: `cache/purgeon/index-<fnv>.tsv`. The header holds the
/// volume's journal UUID, the journal event id captured *before* the walk, the time of
/// the last full walk and the root; then one `mount \t path` line per mount point below
/// the root and one `bytes \t mtime \t signature \t path` line per folder.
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
    const MAGIC: &str = "purgeon-index\t2";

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
        for line in lines {
            if let Some(m) = line.strip_prefix("mount\t") {
                mounts.push(PathBuf::from(m));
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
        })
    }

    pub fn save(o: &Opts, st: &Stamp, walked: u64, hits: &[(PathBuf, u64, u64, Option<u64>)]) {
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
        for (p, sig, bytes, m) in hits {
            let ps = p.to_string_lossy();
            if !ok(&ps) || p.to_str().is_none() {
                // a path we cannot write back exactly: no index, full walk next time
                let _ = fs::remove_file(&f);
                return;
            }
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
        plan_from(o, idx.hits, &events, &now.mounts).map(|p| (p, idx.walked))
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
    risk_reason(p).is_some()
}

/// npkill 1.0's sensitivity rules (core/services/files/files.service.js:75-178),
/// plus three extra purgeon rules marked (purgeon).
fn risk_reason(p: &Path) -> Option<&'static str> {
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
            if rel.starts_with('.') {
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

fn passes(opts: &Opts, h: &Hit) -> bool {
    if h.bytes < opts.min_size {
        return false;
    }
    if let Some(days) = opts.older_than_days {
        match h.mtime {
            Some(m) if now_secs().saturating_sub(m) >= days * 86400 => {}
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
                if passes(opts, &h) && (opts.include_sensitive || !h.risky) {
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
    let risk = match risk_reason(&h.path) {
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
fn refuse_reason(opts: &Opts, p: &Path) -> Option<String> {
    match check_deletable(opts, p, opts.force) {
        Err(NotDeletable::NotTarget) => Some(format!(
            "not one of the targets {} (use --force or -t)",
            target_names(opts)
        )),
        Err(e @ NotDeletable::RulesFail(_)) => Some(format!("{e} (use --force)")),
        Err(e) => Some(e.to_string()),
        Ok(()) if !opts.force && is_risky(p) => Some("risky location (use --force)".into()),
        Ok(()) => None,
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
    if !opts.dry_run {
        leave_on_signals();
        let paths: Vec<PathBuf> = candidates.iter().map(|h| h.path.clone()).collect();
        let mut each: Vec<u64> = vec![0; candidates.len()];
        let progress = is_tty(2);
        let mut drawn = Instant::now();
        let policy = DeletePolicy {
            any_dir,
            stop_in_place: true,
        };
        delete_paths(opts, &paths, policy, &mut |ev| match ev {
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
            let state = if opts.dry_run {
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
        if opts.dry_run {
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
            opts.dry_run, background, freed, json_str(&human(freed)), pending, would, t0.elapsed().as_millis(),
            list(deleted.iter().map(|h| h.json()).collect()),
            list(if opts.dry_run { candidates.iter().map(|h| h.json()).collect() } else { vec![] }),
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
    if !opts.yes && !opts.dry_run {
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

// ───────────────────────────── TUI ─────────────────────────────

#[derive(PartialEq)]
enum Status {
    Idle,
    Deleting,
    Deleted,
    /// gone, its space is being freed in the background
    Pending,
    Failed(String),
}

struct Item {
    path: PathBuf,
    bytes: Option<u64>,
    mtime: Option<u64>,
    status: Status,
    risky: bool,
    selected: bool,
    sig: u64,
}

enum Prompt {
    None,
    Filter(String),
    Confirm(Vec<usize>),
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
    freed: u64,
    deleting: usize,
    hidden_sensitive: usize,
    quitting: bool,
    tx: Sender<Event>,
    message: String,
    /// results came from the change journal
    journal: bool,
}

impl Tui {
    fn item_mut(&mut self, id: usize) -> &mut Item {
        if self.items.len() <= id {
            self.items.resize_with(id + 1, || Item {
                path: PathBuf::new(),
                bytes: None,
                mtime: None,
                status: Status::Idle,
                risky: false,
                selected: false,
                sig: 0,
            });
        }
        &mut self.items[id]
    }

    fn visible(&self, i: usize) -> bool {
        let it = &self.items[i];
        !it.path.as_os_str().is_empty()
            && (self.opts.include_sensitive || !it.risky)
            && (self.filter.is_empty()
                || it
                    .path
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(&self.filter.to_lowercase()))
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
            .filter(|&i| self.items[i].selected && self.items[i].status == Status::Idle)
            .collect()
    }

    /// Space/d: delete the selection, or the current row if nothing is selected.
    fn request_delete(&mut self) {
        let sel = self.selected_ids();
        if sel.is_empty() {
            if let Some(&id) = self.order.get(self.cursor) {
                self.start_delete(vec![id]);
            }
        } else if sel.len() == 1 {
            self.start_delete(sel);
        } else {
            self.prompt = Prompt::Confirm(sel);
        }
    }

    fn start_delete(&mut self, ids: Vec<usize>) {
        let mut batch: Vec<(usize, PathBuf)> = Vec::new();
        for id in ids {
            let it = &mut self.items[id];
            if it.status != Status::Idle {
                continue;
            }
            it.status = Status::Deleting;
            it.selected = false;
            self.deleting += 1;
            batch.push((id, it.path.clone()));
        }
        if batch.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let opts = self.opts.clone();
        // One parallel deletion for the whole batch, so selecting everything is as fast as `delete-all`.
        thread::spawn(move || {
            if opts.dry_run {
                thread::sleep(Duration::from_millis(300));
                for (id, _) in batch {
                    let _ = tx.send(Event::Deleted(id, Ok(())));
                }
                return;
            }
            let paths: Vec<PathBuf> = batch.iter().map(|b| b.1.clone()).collect();
            let policy = DeletePolicy {
                any_dir: false,
                stop_in_place: false,
            };
            delete_paths(&opts, &paths, policy, &mut |ev| {
                let _ = tx.send(match ev {
                    Event::Freed(i, b) => Event::Freed(batch[i].0, b),
                    Event::Deleted(i, r) => Event::Deleted(batch[i].0, r),
                    Event::Pending(i) => Event::Pending(batch[i].0),
                    _ => return,
                });
            });
        });
    }

    fn toggle_all(&mut self) {
        let idle: Vec<usize> = self
            .order
            .iter()
            .copied()
            .filter(|&i| self.items[i].status == Status::Idle)
            .collect();
        let all = idle.iter().all(|&i| self.items[i].selected);
        for i in idle {
            self.items[i].selected = !all;
        }
    }

    fn handle_keys(&mut self, bytes: &[u8]) {
        // Prompts take the keyboard first.
        match &mut self.prompt {
            Prompt::Filter(text) => {
                let mut rest: &[u8] = &[];
                for (k, &c) in bytes.iter().enumerate() {
                    match c {
                        b'\r' | b'\n' => {
                            self.filter = std::mem::take(text);
                            self.prompt = Prompt::None;
                            rest = &bytes[k + 1..];
                            break;
                        }
                        0x1b | 3 => {
                            self.prompt = Prompt::None;
                            self.filter.clear();
                            break;
                        }
                        0x7f | 8 => {
                            text.pop();
                        }
                        c if c >= 0x20 => text.push(c as char),
                        _ => {}
                    }
                }
                if let Prompt::Filter(t) = &self.prompt {
                    self.filter = t.clone(); // live filtering while typing
                }
                self.resort();
                if !rest.is_empty() {
                    self.handle_keys(rest);
                }
                return;
            }
            Prompt::Confirm(ids) => {
                if bytes.first().map(|b| b.to_ascii_lowercase()) == Some(b'y') {
                    let ids = std::mem::take(ids);
                    self.prompt = Prompt::None;
                    self.start_delete(ids);
                } else {
                    self.prompt = Prompt::None;
                }
                if bytes.len() > 1 {
                    self.handle_keys(&bytes[1..]);
                }
                return;
            }
            Prompt::None => {}
        }
        let (rows, _) = term_size();
        let page = rows.saturating_sub(5).max(1);
        let n = self.order.len();
        let mut i = 0;
        while i < bytes.len() {
            let rest = &bytes[i..];
            let (adv, act): (usize, &str) =
                if rest.starts_with(b"\x1b[A") || rest.starts_with(b"\x1bOA") {
                    (3, "up")
                } else if rest.starts_with(b"\x1b[B") || rest.starts_with(b"\x1bOB") {
                    (3, "down")
                } else if rest.starts_with(b"\x1b[5~") {
                    (4, "pgup")
                } else if rest.starts_with(b"\x1b[6~") {
                    (4, "pgdn")
                } else if rest.starts_with(b"\x1b[H") {
                    (3, "top")
                } else if rest.starts_with(b"\x1b[F") {
                    (3, "bottom")
                } else if rest.starts_with(b"\x1b[3~") {
                    (4, "del")
                } else if rest[0] == 0x1b && rest.len() == 1 {
                    (1, "esc")
                } else if rest[0] == 0x1b {
                    (rest.len(), "") // unknown escape sequence: swallow it
                } else {
                    (
                        1,
                        match rest[0] {
                            b'k' => "up",
                            b'j' => "down",
                            b'u' | 0x15 => "pgup",
                            0x04 => "pgdn",
                            b'g' => "top",
                            b'G' => "bottom",
                            b' ' | b'd' => "del",
                            b't' | b'v' => "mark",
                            b'a' => "all",
                            b's' => "sort",
                            b'/' => "filter",
                            b'o' => "open",
                            b'q' | 3 => "quit",
                            _ => "",
                        },
                    )
                };
            i += adv;
            match act {
                "up" => self.cursor = self.cursor.saturating_sub(1),
                "down" => self.cursor = (self.cursor + 1).min(n.saturating_sub(1)),
                "pgup" => self.cursor = self.cursor.saturating_sub(page),
                "pgdn" => self.cursor = (self.cursor + page).min(n.saturating_sub(1)),
                "top" => self.cursor = 0,
                "bottom" => self.cursor = n.saturating_sub(1),
                "del" => {
                    self.request_delete();
                    if matches!(self.prompt, Prompt::Confirm(_)) {
                        if i < bytes.len() {
                            self.handle_keys(&bytes[i..]);
                        }
                        return;
                    }
                }
                "mark" => {
                    if let Some(&id) = self.order.get(self.cursor) {
                        let it = &mut self.items[id];
                        if it.status == Status::Idle {
                            it.selected = !it.selected;
                        }
                        self.cursor = (self.cursor + 1).min(n.saturating_sub(1));
                    }
                }
                "all" => self.toggle_all(),
                "sort" => {
                    self.sort = match self.sort {
                        Sort::Size => Sort::Path,
                        Sort::Path => Sort::Age,
                        Sort::Age => Sort::None,
                        Sort::None => Sort::Size,
                    };
                    self.resort();
                }
                "filter" => {
                    self.prompt = Prompt::Filter(String::new());
                    self.handle_keys(&bytes[i..]);
                    return;
                }
                "open" => {
                    if let Some(&id) = self.order.get(self.cursor) {
                        if let Some(parent) = self.items[id].path.parent() {
                            let opener = if cfg!(target_os = "macos") {
                                "open"
                            } else {
                                "xdg-open"
                            };
                            let _ = Command::new(opener)
                                .arg(parent)
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .spawn();
                        }
                    }
                }
                "esc" => {
                    if !self.filter.is_empty() {
                        self.filter.clear();
                        self.resort();
                    } else {
                        self.quitting = true
                    }
                }
                "quit" => self.quitting = true,
                _ => {}
            }
        }
    }

    fn draw(&mut self, out: &mut impl Write) {
        let (rows, cols) = term_size();
        let list_h = rows.saturating_sub(4).max(1);
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + list_h {
            self.scroll = self.cursor + 1 - list_h;
        }
        let shown =
            |i: &&Item| i.status == Status::Idle && (self.opts.include_sensitive || !i.risky);
        let total: u64 = self
            .order
            .iter()
            .map(|&i| &self.items[i])
            .filter(shown)
            .filter_map(|i| i.bytes)
            .sum();
        let sel: Vec<usize> = self.selected_ids();
        let sel_bytes: u64 = sel.iter().filter_map(|&i| self.items[i].bytes).sum();
        let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
            [(self.started.elapsed().as_millis() / 80) as usize % 10];
        let state = if self.scanning {
            format!(
                "\x1b[33m{spinner} searching… {:.1}s\x1b[0m",
                self.started.elapsed().as_secs_f64()
            )
        } else {
            format!(
                "\x1b[32m✓ {:.0?}{}\x1b[0m",
                self.took,
                if self.journal { " (journal)" } else { "" }
            )
        };
        let mut s = String::with_capacity(8192);
        s.push_str("\x1b[H");
        let dry = if self.opts.dry_run {
            "  \x1b[1;33m[DRY RUN]\x1b[0m"
        } else {
            ""
        };
        s.push_str(&format!(
            "\x1b[2K \x1b[1;35mpurgeon\x1b[0m  {}  \x1b[2m{}\x1b[0m{dry}\r\n",
            trunc_left(
                &self.opts.root.display().to_string(),
                cols.saturating_sub(30)
            ),
            trunc_left(&target_names(&self.opts), 30)
        ));
        let mut line2 = format!(
            " {} found · \x1b[1m{}\x1b[0m reclaimable · freed \x1b[1;32m{}\x1b[0m · {}",
            self.order.len(),
            human(total),
            if self.deleting > 0 {
                let of: u64 = self
                    .items
                    .iter()
                    .filter(|i| matches!(i.status, Status::Deleting | Status::Deleted))
                    .filter_map(|i| i.bytes)
                    .sum();
                format!("{} of {}", human(self.freed), human(of.max(self.freed)))
            } else {
                human(self.freed)
            },
            state
        );
        if !sel.is_empty() {
            line2.push_str(&format!(
                " · \x1b[1;36m{} selected ({})\x1b[0m",
                sel.len(),
                human(sel_bytes)
            ));
        }
        if !self.filter.is_empty() {
            line2.push_str(&format!(" · filter \x1b[36m/{}\x1b[0m", self.filter));
        }
        s.push_str(&format!("\x1b[2K{line2}\r\n"));
        s.push_str("\x1b[2K\x1b[2m          SIZE    AGE  PATH\x1b[0m\r\n");
        let path_w = cols.saturating_sub(23);
        let now = now_secs();
        for row in 0..list_h {
            s.push_str("\x1b[2K");
            if let Some(&id) = self.order.get(self.scroll + row) {
                let it = &self.items[id];
                let cur = self.scroll + row == self.cursor;
                let size = match it.bytes {
                    Some(_) if self.opts.no_size => format!("{:>10}", "-"),
                    Some(b) => format!("{:>10}", human(b)),
                    None => format!("{:>10}", "…"),
                };
                let age = match it.mtime {
                    Some(m) => format!("{:>5}d", now.saturating_sub(m) / 86400),
                    None => format!("{:>6}", ""),
                };
                let color = match it.bytes {
                    Some(b) if b >= 1 << 30 => "\x1b[31m",
                    Some(b) if b >= 100 << 20 => "\x1b[33m",
                    _ => "",
                };
                let tag = match &it.status {
                    Status::Idle if it.risky => " ⚠".to_string(),
                    Status::Idle => String::new(),
                    Status::Deleting => " [deleting…]".into(),
                    Status::Pending => " [deleted, freeing in the background]".into(),
                    Status::Deleted => {
                        if self.opts.dry_run {
                            " [deleted (dry run)]".into()
                        } else {
                            " [deleted]".into()
                        }
                    }
                    Status::Failed(e) => format!(" [failed: {e}]"),
                };
                let path = trunc_left(
                    &display_path(&self.opts.root, &it.path),
                    path_w.saturating_sub(tag.chars().count()),
                );
                if cur {
                    s.push_str("\x1b[7m");
                }
                if matches!(it.status, Status::Deleted | Status::Pending) {
                    s.push_str("\x1b[2m");
                }
                let mark = if it.selected {
                    "\x1b[36m●\x1b[39m"
                } else if matches!(it.status, Status::Deleted | Status::Pending) {
                    "\x1b[32m✓\x1b[39m"
                } else {
                    " "
                };
                s.push_str(&format!(
                    " {}{mark} {color}{size}\x1b[39m {age}  {path}",
                    if cur { "▸" } else { " " }
                ));
                let tag_color = match it.status {
                    Status::Deleted => "\x1b[32m",
                    Status::Failed(_) => "\x1b[31m",
                    _ => "\x1b[33m",
                };
                s.push_str(&format!("{tag_color}{tag}\x1b[39m"));
                if cur {
                    let used = 23 + path.chars().count() + tag.chars().count();
                    s.push_str(&" ".repeat(cols.saturating_sub(used)));
                }
                s.push_str("\x1b[0m");
            } else if row == 0 && self.order.is_empty() {
                s.push_str(if self.scanning {
                    "   searching…"
                } else if !self.filter.is_empty() {
                    "   no match for the filter"
                } else {
                    "   nothing found 🎉"
                });
            }
            s.push_str("\r\n");
        }
        let bottom = match &self.prompt {
            Prompt::Filter(t) => format!(
                "\x1b[0m filter: \x1b[36m{t}\x1b[0m▏  \x1b[2m(enter keep · esc clear)\x1b[0m"
            ),
            Prompt::Confirm(ids) => {
                let b: u64 = ids.iter().filter_map(|&i| self.items[i].bytes).sum();
                format!(
                    "\x1b[0m\x1b[1;31m Delete {} folders ({})?\x1b[0m  y / n",
                    ids.len(),
                    human(b)
                )
            }
            Prompt::None if self.quitting && self.deleting > 0 => format!(
                "\x1b[2m leaving: handing {} deletion(s) over to the background…\x1b[0m",
                self.deleting
            ),
            Prompt::None if !self.message.is_empty() => format!("\x1b[31m {}\x1b[0m", self.message),
            Prompt::None => {
                let hidden = if self.hidden_sensitive > 0 && !self.opts.include_sensitive {
                    format!(" · {} sensitive hidden", self.hidden_sensitive)
                } else {
                    String::new()
                };
                format!("\x1b[2m ↑↓ move · t select · a all · space delete · / filter · s sort: {} · o open · q quit{hidden}\x1b[0m",
                    match self.sort { Sort::Size => "size", Sort::Path => "path", Sort::Age => "age", Sort::None => "found" })
            }
        };
        s.push_str(&format!("\x1b[2K{bottom}"));
        let _ = out.write_all(s.as_bytes());
        let _ = out.flush();
    }
}

fn trunc_left(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n <= w {
        return s.to_string();
    }
    if w <= 1 {
        return "…".chars().take(w).collect();
    }
    let skip = n - (w - 1);
    format!("…{}", s.chars().skip(skip).collect::<String>())
}

fn stty(args: &[&str]) -> Option<String> {
    let out = Command::new("stty")
        .args(args)
        .stdin(Stdio::inherit())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_tui(opts: Arc<Opts>) -> i32 {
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
    start_scan(opts.clone(), tx.clone());

    let mut ui = Tui {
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
        freed: 0,
        deleting: 0,
        hidden_sensitive: 0,
        quitting: false,
        tx,
        message: String::new(),
        journal: false,
    };
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut dirty = true;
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
            match ev {
                Event::Found(id, p, sig) => {
                    let select_all = ui.opts.select_all;
                    let risky = is_risky(&p);
                    if risky {
                        ui.hidden_sensitive += 1;
                    }
                    let it = ui.item_mut(id);
                    it.risky = risky;
                    it.selected = select_all && !risky;
                    it.sig = sig;
                    it.path = p;
                    need_sort = true;
                }
                Event::Known(id, _, _, b, mtime) => {
                    let it = ui.item_mut(id);
                    it.bytes = Some(b);
                    it.mtime = mtime;
                    need_sort = true;
                }
                Event::Index(i) => ui.journal = i == "incremental",
                Event::Sized(..) => {}
                Event::ScanDone(d) => {
                    ui.scanning = false;
                    ui.took = d;
                    urgent = true;
                }
                Event::Key(k) => {
                    ui.handle_keys(&k);
                    urgent = true;
                }
                Event::Freed(_, b) => ui.freed += b,
                Event::Pending(id) => {
                    ui.deleting -= 1;
                    ui.items[id].status = Status::Pending;
                    urgent = true;
                }
                Event::Deleted(id, r) => {
                    ui.deleting -= 1;
                    match r {
                        Ok(()) => {
                            if ui.opts.dry_run {
                                ui.freed += ui.items[id].bytes.unwrap_or(0);
                            }
                            ui.items[id].status = Status::Deleted;
                        }
                        Err(e) => {
                            ui.message = format!("delete failed: {e}");
                            ui.items[id].status = Status::Failed(e);
                        }
                    }
                    urgent = true;
                }
            }
            dirty = true;
        }
        // A closed terminal or `kill` leaves like `q` does.
        signalled |= !ui.quitting && LEAVE.load(SeqCst);
        ui.quitting |= signalled;
        if ui.quitting {
            LEAVE.store(true, SeqCst); // what is still being freed goes on in the background
            if ui.deleting == 0 {
                break;
            }
        }
        if need_sort {
            ui.resort();
        }
        if ui.scanning {
            dirty = true; // keep the spinner moving
        }
        if dirty && (urgent || last_draw.elapsed() >= Duration::from_millis(50)) {
            ui.draw(&mut out);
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
        human(ui.freed),
        if ui.opts.dry_run {
            " (dry run)"
        } else if pending {
            "; the rest is being freed in the background"
        } else {
            ""
        }
    );
    match signalled {
        true => 130,
        false => 0,
    }
}

fn main() {
    raise_fd_limit();
    let opts = Arc::new(parse_args());
    if opts.mode != Mode::Reap && !opts.dry_run {
        trash::resume_leftovers(&opts);
    }
    let code = match opts.mode {
        Mode::Tui => run_tui(opts),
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
    struct Tree(PathBuf);
    static N: AtomicUsize = AtomicUsize::new(0);

    impl Tree {
        fn new(name: &str) -> Tree {
            let d = std::env::temp_dir().join("purgeon-tests").join(format!(
                "unit-{name}-{}-{}",
                std::process::id(),
                N.fetch_add(1, SeqCst)
            ));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(".purgeon-fixture"), "safe to delete").unwrap();
            Tree(fs::canonicalize(d).unwrap())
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

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn opts(t: &Tree, profiles: &str) -> Arc<Opts> {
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

    fn base(t: &Tree) {
        t.project("a", 2);
        t.project("b", 3);
        t.project("c/inner", 1);
        t.project("deep/x/y/z", 1);
    }

    #[test]
    fn nothing_changed_means_nothing_is_walked() {
        let t = Tree::new("noop");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        let plan = check(&o, idx, &[]);
        assert_eq!(plan.known.len(), 4);
        assert!(plan.deep.is_empty() && plan.resize.is_empty() && plan.new_hits.is_empty());
    }

    #[test]
    fn add_a_project() {
        let t = Tree::new("add");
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
        let t = Tree::new("install");
        t.file("p/package.json", 10);
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        t.project("p", 2);
        check(&o, idx, &tree_events(&t.p("p/node_modules"), CREATED));
    }

    #[test]
    fn delete_one() {
        let t = Tree::new("del");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        let evs = rm_tree(&t.p("b/node_modules"));
        let plan = check(&o, idx, &evs);
        assert_eq!(plan.known.len(), 3);
    }

    #[test]
    fn grow_one() {
        let t = Tree::new("grow");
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
        let t = Tree::new("rename");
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
        let t = Tree::new("roundtrip");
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
        let t = Tree::new("rename-hit");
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
        let t = Tree::new("rules");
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
        let t = Tree::new("cargo");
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
        let t = Tree::new("contains");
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
        let t = Tree::new("age");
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
        let t = Tree::new("ignored");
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
        let t = Tree::new("links");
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
        let t = Tree::new("replace");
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
        let t = Tree::new("mustscan");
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
        let t = Tree::new("swap");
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
        let t = Tree::new("mustsize");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        t.file("deep/x/y/z/node_modules/pkg0/big.js", 300_000);
        check(&o, idx, &[ev(&t.p("deep/x"), MUST_SCAN_SUB_DIRS)]);
    }

    #[test]
    fn a_rename_that_only_changes_case_is_not_two_projects() {
        let t = Tree::new("case");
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
        let t = Tree::new("mounts");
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
        let t = Tree::new("trash-swap");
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
        let t = Tree::new("rootlevel");
        base(&t);
        let o = opts(&t, "node");
        let idx = index_of(&o);
        t.project(".", 1); // the root itself becomes a project
        check(&o, idx, &tree_events(&t.p("node_modules"), CREATED));
    }

    #[test]
    fn lost_or_moved_history_means_a_full_walk() {
        let t = Tree::new("full");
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
        let t = Tree::new("changed");
        let nm = t.project("a", 1);
        t.file("r/target/x", 10);
        symlink(&nm, t.p("b-node_modules-link")).unwrap();
        fs::create_dir_all(t.p("c")).unwrap();
        symlink(&nm, t.p("c/node_modules")).unwrap();
        let o = opts(&t, "node,rust");
        assert!(check_deletable(&o, &nm, false).is_ok());
        let why = |p: &Path| {
            let e = check_deletable(&o, p, false).err();
            e.map(|e| e.changed()).unwrap_or_default()
        };
        assert!(why(&t.p("c/node_modules")).contains("symlink"));
        assert!(why(&t.p("gone/node_modules")).contains("cannot access"));
        assert!(why(&t.p("a/package.json")).contains("not a directory"));
        assert!(why(&t.p("r/target")).contains("no longer")); // no Cargo.toml
        assert!(why(&t.p("r")).contains("no longer")); // not a target name
                                                       // `delete --force` may name any real directory, but never a symlink
        assert!(check_deletable(&o, &t.p("r"), true).is_ok());
        assert!(check_deletable(&o, &t.p("c/node_modules"), true).is_err());
    }

    #[test]
    fn index_file_round_trip() {
        let t = Tree::new("file");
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
        index::save(&o, &st, 1234, &hits);
        let idx = index::load(&o).expect("index written");
        std::env::remove_var("XDG_CACHE_HOME");
        assert_eq!(idx.stamp, st);
        assert_eq!(idx.root, o.root);
        assert_eq!(idx.walked, 1234);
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
        let t = Tree::new("nofollow");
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

    #[test]
    fn a_background_process_that_cannot_start_is_reported() {
        // Needs its own XDG_CACHE_HOME, so the check runs in a process of its own.
        let t = Tree::new("no-reaper");
        t.project("a", 2);
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::no_reaper_child", "--ignored"])
            .env("XDG_CACHE_HOME", t.p("cache"))
            .env("PURGEON_TEST_TREE", &t.0)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    #[test]
    #[ignore = "run by a_background_process_that_cannot_start_is_reported"]
    fn no_reaper_child() {
        let Some(root) = std::env::var_os("PURGEON_TEST_TREE").map(PathBuf::from) else {
            return;
        };
        assert!(root.join(".purgeon-fixture").is_file());
        let nm = root.join("a/node_modules");
        let mut o = base_opts(false);
        o.mode = Mode::Delete;
        o.force = true;
        o.background = true;
        o.exe = Some(root.join("no-such-program"));
        let mut got = Vec::new();
        let policy = DeletePolicy {
            any_dir: true,
            stop_in_place: true,
        };
        delete_paths(&Arc::new(o), std::slice::from_ref(&nm), policy, &mut |ev| {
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
        let t = Tree::new("slots");
        for i in 0..12 {
            t.project(&format!("p{i}"), 60);
        }
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::shared_limit_child", "--ignored"])
            .env("XDG_CACHE_HOME", t.p("cache"))
            .env("PURGEON_TEST_TREE", &t.0)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    #[test]
    #[ignore = "run by deletes_at_the_same_time_share_one_thread_limit"]
    fn shared_limit_child() {
        let Some(root) = std::env::var_os("PURGEON_TEST_TREE").map(PathBuf::from) else {
            return;
        };
        assert!(root.join(".purgeon-fixture").is_file());
        let mut o = base_opts(false);
        o.threads = 2;
        o.threads_set = true;
        let o = Arc::new(o);
        // What pressing space on one folder after the other does in the TUI.
        let deletes: Vec<_> = (0..12)
            .map(|i| {
                let (o, nm) = (o.clone(), root.join(format!("p{i}/node_modules")));
                thread::spawn(move || {
                    let policy = DeletePolicy {
                        any_dir: false,
                        stop_in_place: false,
                    };
                    let mut ok = false;
                    delete_paths(&o, std::slice::from_ref(&nm), policy, &mut |ev| {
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
}

//! purgeon — a very fast npkill alternative.
//!
//! * Parallel directory walk (one shared work queue, depth-first, all cores).
//! * On macOS, `getattrlistbulk(2)` reads names, types and allocated sizes of a
//!   whole directory per syscall instead of one `lstat` per file.
//! * Sizes of every found folder are computed in parallel *while* the search
//!   keeps going, and results stream into the UI as they arrive.
//! * Deletion runs in the background, spread over several threads.
//!
//! No dependencies beyond `std` (+ a few libc symbols declared by hand).

use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::raw::{c_int, c_ulong};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};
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
    /// delete in place and wait, instead of move-to-trash + background reaper
    wait: bool,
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
      --no-size             Don't compute sizes (fastest)
      --no-index            Walk the whole tree (don't use the change journal)
      --no-cache            Re-measure everything (sizes of unchanged folders
                            are normally reused from ~/.cache/purgeon)
  -s, --sort size|path|age|none
                            Sort order (default: size)
      --min-size SIZE       Only folders at least this big (e.g. 100MB, 1.5GB)
      --older-than DAYS     Only folders whose project was last touched DAYS+ ago
      --limit N             Only the first N results (after sorting)
  -j, --threads N           Worker threads (default: min(CPUs, 6))

OUTPUT
      --json                One JSON document (scan / delete / delete-all)
      --ndjson              Stream one JSON event per line while scanning
      --npkill-format       With --json/--ndjson: emit npkill 1.0's JSON schema
      --list                Plain text (default when not a TTY)

DELETE OPTIONS
  -y, --yes                 Required by delete-all
      --dry-run             Show what would be deleted, delete nothing
      --force               delete: allow paths not named TARGET or flagged risky
      --wait                Delete in place and wait until the space is free.
                            Default: folders are moved into a trash folder on the
                            same disk (instant) and a background process frees
                            the space.

AGENT USAGE
  purgeon scan ~/code --json --min-size 50MB
  purgeon delete ~/code/a/node_modules ~/code/b/node_modules --json
  Exit codes: 0 ok · 1 some deletions failed / refused · 2 bad usage.
  `delete` refuses anything that is not a real directory named like a TARGET, and
  paths flagged risky (inside ~/Library, .app bundles, global npm, editors)
  unless --force is given. Symlinks are never followed.

TUI OPTIONS
  -a, --select-all          Start with every result selected
      --dry-run             Pretend to delete

TUI KEYS
  ↑/↓ k/j move · PgUp/PgDn · g/G top/bottom
  t / v     select/unselect row        a  select / unselect all (visible)
  space / d delete selected rows (or the current row if none) — asks first if >1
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

fn parse_args() -> Opts {
    let interactive = is_tty(0) && is_tty(1);
    let mut o = Opts {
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
        wait: false,
        no_index: false,
    };
    let mut args = std::env::args().skip(1).peekable();
    match args.peek().map(String::as_str) {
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
    let mut positional: Vec<String> = Vec::new();
    let mut no_ignore_default = false;
    while let Some(a) = args.next() {
        let mut val = |name: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{name} needs a value")))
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
                let Some(v) = args.next_if(|v| !v.starts_with('-')) else {
                    print_profiles();
                    std::process::exit(0)
                };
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
                positional.push(std::env::var("HOME").unwrap_or_else(|_| die("HOME not set")))
            }
            "--no-ignore-default" => no_ignore_default = true,
            "--include-sensitive" => o.include_sensitive = true,
            "-a" | "--select-all" => o.select_all = true,
            "--no-size" | "--no-stats" => o.no_size = true,
            "--no-cache" => o.no_cache = true,
            "--wait" => o.wait = true,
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
            "-d" | "--directory" => positional.push(val(&a)),
            s if s.starts_with('-') && s.len() > 1 => die(&format!("unknown option '{s}'")),
            s => positional.push(s.to_string()),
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

#[cfg(target_os = "macos")]
mod lister {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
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

    extern "C" {
        fn openat(fd: c_int, path: *const std::os::raw::c_char, oflag: c_int, ...) -> c_int;
    }
    const AT_FDCWD: c_int = -2;
    const O_FLAGS: c_int = 0x0010_0000 /*O_DIRECTORY*/ | 0x0100 /*O_NOFOLLOW*/ | 0x0100_0000 /*O_CLOEXEC*/;

    /// Open a directory relative to its parent's fd (no full-path lookup in the kernel).
    pub fn open_dir(loc: &Loc) -> io::Result<OwnedFd> {
        let pfd = loc
            .parent
            .as_ref()
            .map(|p| p.as_raw_fd())
            .unwrap_or(AT_FDCWD);
        let fd = unsafe { openat(pfd, loc.name.as_ptr(), O_FLAGS) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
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
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::fs::MetadataExt;

    pub struct Buf;
    impl Buf {
        pub fn new() -> Self {
            Buf
        }
    }

    pub fn open_dir(loc: &Loc) -> io::Result<OwnedFd> {
        let p = match &loc.parent {
            Some(pfd) => PathBuf::from(format!("/proc/self/fd/{}", pfd.as_raw_fd()))
                .join(OsStr::from_bytes(loc.name.as_bytes())),
            None => PathBuf::from(OsStr::from_bytes(loc.name.as_bytes())),
        };
        let m = fs::symlink_metadata(&p)?;
        if !m.is_dir() {
            return Err(io::Error::other("not a directory"));
        }
        Ok(fs::File::open(p)?.into())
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

enum Job {
    Scan(PathBuf, Loc),
    Size(Arc<Found>, Loc),
    Remove(Arc<RmNode>),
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
}

impl RmTree {
    fn fail(&self, what: &[u8], e: io::Error) {
        self.error
            .lock()
            .unwrap()
            .get_or_insert_with(|| format!("{}: {e}", String::from_utf8_lossy(what)));
    }
}

extern "C" {
    fn unlinkat(fd: c_int, path: *const std::os::raw::c_char, flags: c_int) -> c_int;
}
#[cfg(target_os = "macos")]
const AT_REMOVEDIR: c_int = 0x80;
#[cfg(not(target_os = "macos"))]
const AT_REMOVEDIR: c_int = 0x200;

fn unlink_at(fd: &OwnedFd, name: &CString, flags: c_int) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if unsafe { unlinkat(fd.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

enum Event {
    Found(usize, PathBuf, u64),
    Sized(usize, u64),
    ScanDone(Duration),
    Key(Vec<u8>),
    Deleted(usize, Result<(), String>),
}

struct Shared {
    queue: Mutex<VecDeque<Job>>,
    cv: Condvar,
    outstanding: AtomicUsize,
    idle: AtomicUsize,
    next_id: AtomicUsize,
    tx: Sender<Event>,
    opts: Arc<Opts>,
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
            Job::Remove(node) => remove(&sh, node, &mut buf, &mut local),
        }
        sh.finish_one();
        sh.share(&mut local);
    }
}

fn scan(sh: &Shared, dir: &Path, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let o = &sh.opts;
    let Ok(fd) = lister::open_dir(&loc) else {
        return;
    };
    drop(loc);
    let mut subdirs: Vec<Vec<u8>> = Vec::new();
    let mut hits: Vec<(Vec<u8>, usize)> = Vec::new();
    let enterable = |name: &[u8]| {
        !(o.exclude_hidden && name.first() == Some(&b'.'))
            && !o.ignored.iter().any(|e| e == name)
            && (o.include_sensitive || !sensitive_dir(o, dir, name))
    };
    let _ = lister::list_fd(&fd, buf, false, |name, is_dir, _| {
        if !is_dir || name == trash::MARK.as_bytes() || o.excludes.iter().any(|e| e == name) {
            return;
        }
        if let Some(ti) = o.targets.iter().position(|t| t.name == name) {
            hits.push((name.to_vec(), ti));
        } else if enterable(name) {
            subdirs.push(name.to_vec());
        }
    });
    if hits.is_empty() && subdirs.is_empty() {
        return;
    }
    // A candidate whose rules fail is just a normal folder (npkill R21).
    let (hits, failed): (Vec<_>, Vec<_>) = hits
        .into_iter()
        .partition(|(n, ti)| o.targets[*ti].matches(&dir.join(OsStr::from_bytes(n))));
    subdirs.extend(failed.into_iter().map(|(n, _)| n).filter(|n| enterable(n)));
    if hits.is_empty() && subdirs.is_empty() {
        return;
    }
    let fd = Arc::new(fd);
    for (name, _) in hits {
        let path = dir.join(OsStr::from_bytes(&name));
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

fn size(sh: &Shared, found: Arc<Found>, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let mut sum = 0u64;
    let mut subdirs: Vec<Vec<u8>> = Vec::new();
    if let Ok(fd) = lister::open_dir(&loc) {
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

/// Delete one directory: unlink its files, queue its subdirectories, rmdir when they are done.
/// Opening uses O_NOFOLLOW relative to the parent fd, and symlinks are unlinked, never followed.
fn remove(sh: &Shared, node: Arc<RmNode>, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let loc = Loc {
        parent: Some(node.parent_fd.clone()),
        name: node.name.clone(),
    };
    match lister::open_dir(&loc) {
        Err(e) => node.tree.fail(node.name.as_bytes(), e),
        Ok(fd) => {
            let mut files: Vec<CString> = Vec::new();
            let mut dirs: Vec<CString> = Vec::new();
            if let Err(e) = lister::list_fd(&fd, buf, false, |name, is_dir, _| {
                if let Ok(c) = CString::new(name) {
                    if is_dir {
                        dirs.push(c)
                    } else {
                        files.push(c)
                    }
                }
            }) {
                node.tree.fail(node.name.as_bytes(), e);
            }
            for f in &files {
                if let Err(e) = unlink_at(&fd, f, 0) {
                    node.tree.fail(f.as_bytes(), e);
                }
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
    Remove(Vec<PathBuf>),
}

fn start_search(opts: Arc<Opts>, tx: Sender<Event>, start: Start) {
    let sh = Arc::new(Shared {
        queue: Mutex::new(VecDeque::new()),
        cv: Condvar::new(),
        outstanding: AtomicUsize::new(0),
        idle: AtomicUsize::new(0),
        next_id: AtomicUsize::new(0),
        tx: tx.clone(),
        opts: opts.clone(),
    });
    match start {
        Start::Scan(root) => {
            let loc = Loc::root(&root);
            sh.push(Job::Scan(root, loc))
        }
        Start::Remove(paths) => {
            sh.next_id.store(paths.len(), SeqCst);
            for (id, path) in paths.into_iter().enumerate() {
                let tree = Arc::new(RmTree {
                    id,
                    error: Mutex::new(None),
                });
                let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                    let _ = tx.send(Event::Deleted(
                        id,
                        Err(format!("{}: not deletable", path.display())),
                    ));
                    continue;
                };
                let parent_fd = match lister::open_dir(&Loc::root(parent)) {
                    Ok(fd) => Arc::new(fd),
                    Err(e) => {
                        let _ = tx.send(Event::Deleted(
                            id,
                            Err(format!("{}: {e}", parent.display())),
                        ));
                        continue;
                    }
                };
                let node = Arc::new(RmNode {
                    parent_fd,
                    name: CString::new(name.as_bytes()).unwrap_or_default(),
                    pending: AtomicUsize::new(1),
                    up: None,
                    tree,
                });
                sh.push(Job::Remove(node));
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
    let handles: Vec<_> = (0..opts.threads)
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

// ───────────────────────────── deletion ─────────────────────────────

/// Delete all `paths` in parallel; one result per path, in order.
fn remove_many(opts: &Arc<Opts>, paths: &[PathBuf]) -> Vec<Result<(), String>> {
    let mut res: Vec<Result<(), String>> = vec![Err("not processed".into()); paths.len()];
    if paths.is_empty() {
        return res;
    }
    let (tx, rx) = channel();
    start_search(opts.clone(), tx, Start::Remove(paths.to_vec()));
    for ev in rx {
        match ev {
            Event::Deleted(id, r) => {
                res[id] = r.map_err(|e| format!("{}: {e}", paths[id].display()))
            }
            Event::ScanDone(_) => break,
            _ => {}
        }
    }
    res
}

/// Delete `paths`. Unless `--wait`, each folder is renamed into a trash folder on the
/// same filesystem (one syscall, instant) and a detached background process frees the
/// space. Folders that cannot be moved are deleted in place, as with `--wait`.
fn delete_paths(opts: &Arc<Opts>, paths: &[PathBuf]) -> Vec<Result<(), String>> {
    if opts.wait {
        return remove_many(opts, paths);
    }
    let mut res: Vec<Result<(), String>> = Vec::with_capacity(paths.len());
    let mut in_place: Vec<usize> = Vec::new();
    let mut trash_dirs: Vec<PathBuf> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        match trash::move_in(p) {
            Ok(t) => {
                if !trash_dirs.contains(&t) {
                    trash_dirs.push(t);
                }
                res.push(Ok(()));
            }
            Err(_) => {
                in_place.push(i);
                res.push(Err(String::new()));
            }
        }
    }
    if !trash_dirs.is_empty() {
        trash::spawn_reaper(&trash_dirs);
    }
    if !in_place.is_empty() {
        let slow: Vec<PathBuf> = in_place.iter().map(|&i| paths[i].clone()).collect();
        for (i, r) in in_place.into_iter().zip(remove_many(opts, &slow)) {
            res[i] = r;
        }
    }
    res
}

/// Trash folders are named `.purgeon-trash` and hold a marker file of the same name.
/// The reaper only ever deletes entries of a folder that has both.
mod trash {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::process::CommandExt;

    pub const MARK: &str = ".purgeon-trash";
    static SEQ: AtomicUsize = AtomicUsize::new(0);

    extern "C" {
        fn setsid() -> c_int;
        fn flock(fd: c_int, op: c_int) -> c_int;
    }
    const LOCK_EX: c_int = 2;
    const LOCK_NB: c_int = 4;

    fn home_trash() -> Option<PathBuf> {
        cache::dir().map(|d| d.join(MARK))
    }

    fn ensure(dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let m = dir.join(MARK);
        if !m.is_file() {
            fs::write(
                &m,
                "purgeon: everything else in this folder is being deleted in the background\n",
            )?;
        }
        Ok(())
    }

    /// A trash folder on the same filesystem as `p` (rename cannot cross filesystems):
    /// the one in purgeon's cache folder, or else one next to `p`.
    fn dir_for(p: &Path) -> io::Result<PathBuf> {
        let parent = p.parent().ok_or_else(|| io::Error::other("no parent"))?;
        let dev = fs::symlink_metadata(parent)?.dev();
        if let Some(t) = home_trash() {
            if ensure(&t).is_ok() && fs::metadata(&t).map(|m| m.dev()).ok() == Some(dev) {
                return Ok(t);
            }
        }
        let t = parent.join(MARK);
        ensure(&t)?;
        Ok(t)
    }

    /// Rename `p` into a trash folder; returns that trash folder.
    pub fn move_in(p: &Path) -> io::Result<PathBuf> {
        let t = dir_for(p)?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dest = t.join(format!(
            "{}-{}-{}",
            std::process::id(),
            nanos,
            SEQ.fetch_add(1, SeqCst)
        ));
        // rename(2) moves a symlink itself, never what it points to.
        fs::rename(p, &dest)?;
        Ok(t)
    }

    /// Start a detached `purgeon __reap DIR...` that outlives this process.
    pub fn spawn_reaper(dirs: &[PathBuf]) {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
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
        if let Ok(mut child) = c.spawn() {
            // Reap the zombie if we are still around when it finishes (TUI).
            thread::spawn(move || child.wait());
        }
    }

    /// Finish what an earlier run left (e.g. after a reboot).
    pub fn resume_leftovers() {
        let Some(t) = home_trash() else { return };
        let Ok(rd) = fs::read_dir(&t) else { return };
        if rd.flatten().any(|e| e.file_name() != MARK) {
            spawn_reaper(&[t]);
        }
    }

    /// Make every directory below `p` writable again so its entries can be unlinked.
    /// Only directories are touched (never files: they may have other hard links).
    fn unlock(p: &Path) {
        let Ok(m) = fs::symlink_metadata(p) else {
            return;
        };
        if !m.is_dir() {
            return;
        }
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(m.mode() & 0o7777 | 0o700));
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                unlock(&e.path());
            }
        }
    }

    pub fn reap(opts: &Arc<Opts>) -> i32 {
        for d in &opts.paths {
            // Only a real directory (not a symlink) named MARK that holds a regular
            // marker file (not a symlink) is a trash folder; anything else is never touched.
            let real_dir = fs::symlink_metadata(d).is_ok_and(|m| m.is_dir());
            let marked = fs::symlink_metadata(d.join(MARK)).is_ok_and(|m| m.is_file());
            if d.file_name() != Some(OsStr::new(MARK)) || !real_dir || !marked {
                continue;
            }
            let Ok(lock) = fs::File::open(d.join(MARK)) else {
                continue;
            };
            if unsafe { flock(lock.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
                continue; // another reaper is on it
            }
            let mut stuck = 0;
            loop {
                let Ok(rd) = fs::read_dir(d) else { break };
                let entries: Vec<PathBuf> = rd
                    .flatten()
                    .filter(|e| e.file_name() != MARK)
                    .map(|e| e.path())
                    .collect();
                if entries.is_empty() {
                    break;
                }
                let (dirs, other): (Vec<PathBuf>, Vec<PathBuf>) = entries
                    .into_iter()
                    .partition(|p| fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false));
                for o in other {
                    let _ = fs::remove_file(o);
                }
                let res = remove_many(opts, &dirs);
                let failed: Vec<&PathBuf> = dirs
                    .iter()
                    .zip(&res)
                    .filter(|(_, r)| r.is_err())
                    .map(|(p, _)| p)
                    .collect();
                if failed.is_empty() {
                    stuck = 0;
                } else {
                    failed.into_iter().for_each(|p| unlock(p));
                    stuck += 1;
                    if stuck > 2 {
                        break;
                    }
                }
            }
            // A trash folder next to a project is removed when it is empty.
            if Some(d) != home_trash().as_ref() {
                let _ = fs::remove_file(d.join(MARK));
                if fs::remove_dir(d).is_err() {
                    let _ = ensure(d);
                }
            }
        }
        0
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
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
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
fn collect_all(opts: &Arc<Opts>) -> (Vec<Hit>, Duration, usize) {
    let (tx, rx) = channel();
    start_search(opts.clone(), tx, Start::Scan(opts.root.clone()));
    let mut paths: Vec<Option<(PathBuf, u64)>> = Vec::new();
    let mut measured: Vec<(PathBuf, u64, u64)> = Vec::new();
    let mut hits: Vec<Hit> = Vec::new();
    let mut took = Duration::ZERO;
    let mut seen = 0usize;
    let stream = opts.format == Format::Ndjson;
    let mut out = io::stdout().lock();
    for ev in rx {
        match ev {
            Event::Found(id, p, sig) => {
                if paths.len() <= id {
                    paths.resize(id + 1, None);
                }
                paths[id] = Some((p, sig));
                seen += 1;
            }
            Event::Sized(id, bytes) => {
                // Found is always sent before its Size job is queued, so the path is known.
                let Some((path, sig)) = paths.get_mut(id).and_then(Option::take) else {
                    continue;
                };
                measured.push((path.clone(), sig, bytes));
                let h = Hit {
                    mtime: project_mtime(&path),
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
    (hits, took, seen)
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
    let (hits, took, seen) = collect_all(opts);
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
            let _ = write!(out, "{{\"root\":{},\"target\":{},\"count\":{},\"total_bytes\":{},\"total\":{},\"scanned_matches\":{},\"elapsed_ms\":{},\"results\":[",
                json_str(&opts.root.to_string_lossy()), json_str(&target_names(opts)),
                hits.len(), total, json_str(&human(total)), seen, took.as_millis());
            for (i, h) in hits.iter().enumerate() {
                let _ = write!(out, "{}{}", if i > 0 { "," } else { "" }, h.json());
            }
            let _ = writeln!(out, "]}}");
        }
        Format::Ndjson => {
            let _ = writeln!(
                out,
                "{{\"event\":\"done\",\"count\":{},\"total_bytes\":{},\"elapsed_ms\":{}}}",
                hits.len(),
                total,
                took.as_millis()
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
                "{} folders, {} total, searched in {:.0?}",
                hits.len(),
                human(total),
                took
            );
        }
    }
    0
}

/// Why a path must not be deleted (None = fine).
fn refuse_reason(opts: &Opts, p: &Path) -> Option<String> {
    let meta = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) => return Some(format!("cannot access: {e}")),
    };
    if meta.file_type().is_symlink() {
        return Some("is a symlink".into());
    }
    if !meta.is_dir() {
        return Some("not a directory".into());
    }
    if opts.force {
        return None;
    }
    let name = p.file_name().map(|n| n.as_bytes()).unwrap_or_default();
    let Some(t) = opts.targets.iter().find(|t| t.name == name) else {
        return Some(format!(
            "not one of the targets {} (use --force or -t)",
            target_names(opts)
        ));
    };
    if !t.matches(p) {
        return Some(format!(
            "does not look like a build folder: needs {} (use --force)",
            t.describe()
        ));
    }
    if is_risky(p) {
        return Some("risky location (use --force)".into());
    }
    None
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
) -> i32 {
    let mut deleted: Vec<&Hit> = Vec::new();
    let mut failed: Vec<(&Hit, String)> = Vec::new();
    let t0 = Instant::now();
    if !opts.dry_run {
        let paths: Vec<PathBuf> = candidates.iter().map(|h| h.path.clone()).collect();
        for (h, r) in candidates.iter().zip(delete_paths(opts, &paths)) {
            match r {
                Ok(()) => deleted.push(h),
                Err(e) => failed.push((h, e)),
            }
        }
    }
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
        return if failed.is_empty() { 0 } else { 1 };
    }
    let freed: u64 = deleted.iter().map(|h| h.bytes).sum();
    let would: u64 = candidates.iter().map(|h| h.bytes).sum();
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
        for (h, e) in &failed {
            let _ = writeln!(out, "error: {}: {e}", h.path.display());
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
                if opts.wait {
                    ""
                } else {
                    " (disk space is released in the background)"
                }
            );
        }
    } else {
        let list = |v: Vec<String>| v.join(",");
        let _ = writeln!(out,
            "{{\"dry_run\":{},\"background\":{},\"freed_bytes\":{},\"freed\":{},\"would_free_bytes\":{},\"elapsed_ms\":{},\"deleted\":[{}],\"would_delete\":[{}],\"refused\":[{}],\"failed\":[{}]}}",
            opts.dry_run, !opts.wait && !opts.dry_run, freed, json_str(&human(freed)), would, t0.elapsed().as_millis(),
            list(deleted.iter().map(|h| h.json()).collect()),
            list(if opts.dry_run { candidates.iter().map(|h| h.json()).collect() } else { vec![] }),
            list(refused.iter().map(|(p, r)| format!("{{\"path\":{},\"reason\":{}}}", json_str(&p.to_string_lossy()), json_str(r))).collect()),
            list(failed.iter().map(|(h, e)| format!("{{\"path\":{},\"error\":{}}}", json_str(&h.path.to_string_lossy()), json_str(e))).collect()));
    }
    if refused.is_empty() && failed.is_empty() {
        0
    } else {
        1
    }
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
    let sizes = measure(opts, &ok);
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
    delete_and_report(opts, hits, refused)
}

fn run_delete_all(opts: &Arc<Opts>) -> i32 {
    if !opts.yes && !opts.dry_run {
        die("delete-all needs -y (or --dry-run to preview)");
    }
    let (hits, _, _) = collect_all(opts);
    let (risky, safe): (Vec<Hit>, Vec<Hit>) =
        hits.into_iter().partition(|h| h.risky && !opts.force);
    let refused = risky
        .into_iter()
        .map(|h| (h.path, "risky location (use --force)".to_string()))
        .collect();
    delete_and_report(opts, safe, refused)
}

// ───────────────────────────── TUI ─────────────────────────────

#[derive(PartialEq)]
enum Status {
    Idle,
    Deleting,
    Deleted,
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
            for ((id, _), r) in batch.into_iter().zip(delete_paths(&opts, &paths)) {
                let _ = tx.send(Event::Deleted(id, r));
            }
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
            format!("\x1b[32m✓ {:.0?}\x1b[0m", self.took)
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
            human(self.freed),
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
                if matches!(it.status, Status::Deleted) {
                    s.push_str("\x1b[2m");
                }
                let mark = if it.selected {
                    "\x1b[36m●\x1b[39m"
                } else if matches!(it.status, Status::Deleted) {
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
                "\x1b[2m waiting for {} deletion(s) to finish…\x1b[0m",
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
    start_search(opts.clone(), tx.clone(), Start::Scan(opts.root.clone()));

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
    };
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut dirty = true;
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
                Event::Sized(id, b) => {
                    let it = ui.item_mut(id);
                    it.bytes = Some(b);
                    it.mtime = project_mtime(&it.path);
                    need_sort = true;
                }
                Event::ScanDone(d) => {
                    ui.scanning = false;
                    ui.took = d;
                    urgent = true;
                }
                Event::Key(k) => {
                    ui.handle_keys(&k);
                    urgent = true;
                }
                Event::Deleted(id, r) => {
                    ui.deleting -= 1;
                    let b = ui.items[id].bytes.unwrap_or(0);
                    match r {
                        Ok(()) => {
                            ui.freed += b;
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
        if ui.quitting && ui.deleting == 0 {
            break;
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
        .filter(|i| i.status == Status::Deleted)
        .count();
    println!(
        "purgeon: deleted {n_deleted} folder(s), freed {}{}.",
        human(ui.freed),
        if ui.opts.dry_run { " (dry run)" } else { "" }
    );
    0
}

fn main() {
    raise_fd_limit();
    let opts = Arc::new(parse_args());
    if opts.mode != Mode::Reap && !opts.dry_run {
        trash::resume_leftovers();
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

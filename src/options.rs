//! The command line: `--help`, the options and how they are parsed.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::{fs, thread};

use crate::os::is_tty;
use crate::targets::{add_target, print_profiles, profile_targets, Target};
use crate::{cache, demo};

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Tui,
    Scan,
    Delete,
    DeleteAll,
    /// internal: free the space of folders moved into a trash folder
    Reap,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Format {
    Text,
    Json,
    Ndjson,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Sort {
    Size,
    Path,
    Age,
    None,
}

/// npkill's default "don't descend into" list (core/constants/global-ignored.constants.js).
pub const DEFAULT_IGNORED: &[&str] = &[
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

pub fn target_names(o: &Opts) -> String {
    let trees = o.worktrees.then(|| WORKTREES.to_string());
    o.targets
        .iter()
        .map(|t| String::from_utf8_lossy(&t.name).into_owned())
        .chain(trees)
        .collect::<Vec<_>>()
        .join(",")
}

/// Given to `-p` like a profile. Not part of `all`: a worktree is not a build folder.
pub const WORKTREES: &str = "worktrees";

/// Who decided what to look for.
#[derive(Clone, Copy, PartialEq)]
pub enum TargetsFrom {
    Default,
    /// `-p`
    Profiles,
    /// `-t`
    Names,
}

/// What the TUI looks at, and what a delete does.
#[derive(Clone, Copy, PartialEq)]
pub enum World {
    Disk,
    /// `--dry-run`: the real folders, but nothing is deleted
    DryRun,
    /// `--demo`: made-up folders. No file is looked at or deleted
    Demo,
}

pub struct Opts {
    pub root: PathBuf,
    pub targets: Vec<Target>,
    pub targets_from: TargetsFrom,
    /// also look for git worktrees
    pub worktrees: bool,
    /// also find out when the files outside the build folders were changed (see `Ages`)
    pub ages: bool,
    pub world: World,
    /// user -E names: never reported, never entered
    pub excludes: Vec<Vec<u8>>,
    /// default ignore list: not entered, but still reported when they are a target
    pub ignored: Vec<Vec<u8>>,
    pub exclude_hidden: bool,
    pub npkill_format: bool,
    pub include_sensitive: bool,
    pub select_all: bool,
    pub no_size: bool,
    pub no_cache: bool,
    /// path -> (signature, bytes) from earlier runs
    pub cache: HashMap<PathBuf, (u64, u64)>,
    pub home_library: Option<PathBuf>,
    pub threads: usize,
    /// `-j` was given (otherwise deletes use `DELETE_THREADS`)
    pub threads_set: bool,
    pub mode: Mode,
    pub format: Format,
    pub sort: Sort,
    pub yes: bool,
    pub force: bool,
    pub min_size: u64,
    pub older_than_days: Option<u64>,
    pub limit: Option<usize>,
    pub paths: Vec<PathBuf>,
    /// return once the folders are moved away; the space is freed in the background
    pub background: bool,
    /// this program, started again as the background reaper
    pub exe: Option<PathBuf>,
    /// always walk the whole tree, ignore the change journal
    pub no_index: bool,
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
                            ruby, elixir, dart, haskell, zig, terraform, xcode,
                            expo, astro, pnpm, all (default: node), and worktrees
                            (whole git worktrees; not part of all).
                            `-p` alone lists them.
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
      --older-than DAYS     Only folders whose project was last changed DAYS+ ago: any
                            file outside the build folders, or its git repository
      --limit N             Only the first N results (after sorting; not in the TUI)
  -j, --threads N           Worker threads (default: min(CPUs, 6) to search,
                            16 to delete, on macOS 4)

OUTPUT
      --json                One JSON document (scan / delete / delete-all)
      --ndjson              One JSON event per line and folder
      --npkill-format       With --json/--ndjson: emit npkill 1.0's JSON schema
      --list                Plain text (default when not a TTY)

DELETE OPTIONS
  -y, --yes                 Required by delete-all
      --dry-run             Show what would be deleted, delete nothing
      --force               delete: allow paths not named TARGET or flagged risky, and
                            worktrees (-p worktrees) with unsaved work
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
  purgeon scan ~/code --json -p worktrees
  purgeon delete ~/code/a-fix -p worktrees --json
  \"unsaved\" says what deleting a worktree would lose (null = nothing). `delete`
  refuses those without --force, and delete-all always keeps them.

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

pub fn die(msg: &str) -> ! {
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
pub fn base_opts(interactive: bool) -> Opts {
    Opts {
        root: PathBuf::from("."),
        targets: profile_targets("node").unwrap(),
        targets_from: TargetsFrom::Default,
        worktrees: false,
        ages: false,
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

pub fn parse_args() -> Opts {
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
                (o.targets_from, o.worktrees) = (TargetsFrom::Names, false);
            }
            "--node-modules" => {
                o.targets = vec![Target::plain("node_modules")];
                (o.targets_from, o.worktrees) = (TargetsFrom::Names, false);
            }
            "-p" | "--profiles" | "--profile" => {
                let Some(v) = args.next_if(|v| !v.as_bytes().starts_with(b"-")) else {
                    print_profiles();
                    std::process::exit(0)
                };
                let v = v.to_string_lossy();
                let mut ts: Vec<Target> = Vec::new();
                o.worktrees = false;
                for p in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if p == WORKTREES {
                        o.worktrees = true;
                        continue;
                    }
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
    if o.mode == Mode::Tui && o.limit.is_some() {
        die("--limit works with scan and delete-all, not in the TUI")
    }
    o.ages = matches!(o.mode, Mode::Tui | Mode::Scan | Mode::DeleteAll);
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

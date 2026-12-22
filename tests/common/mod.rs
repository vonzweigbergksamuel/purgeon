//! Test helpers: throwaway fixture trees, a sandboxed way to run the binary,
//! and a tiny JSON parser (so the test suite has zero dependencies).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const BIN: &str = env!("CARGO_BIN_EXE_purgeon");

/// A fixture directory that is deleted when dropped. Everything a test does
/// happens below it, and HOME / XDG_CACHE_HOME point inside it too.
pub struct Fx {
    pub root: PathBuf,
}

static N: AtomicUsize = AtomicUsize::new(0);

impl Fx {
    pub fn new(name: &str) -> Fx {
        let base = std::env::temp_dir().join("purgeon-tests");
        let root = base.join(format!(
            "{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("work")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(root.join(".purgeon-fixture"), "safe to delete").unwrap();
        Fx {
            root: fs::canonicalize(root).unwrap(),
        }
    }

    /// Where projects live (the directory scanned by default).
    pub fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    /// A path inside the fixture's work folder; anything that could leave it is a test bug.
    pub fn p(&self, rel: &str) -> PathBuf {
        assert!(
            Path::new(rel)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "fixture path must stay inside the fixture: {rel:?}"
        );
        self.work().join(rel)
    }

    /// Create a file with `size` bytes (and all parent folders).
    pub fn file(&self, rel: &str, size: usize) -> PathBuf {
        let p = self.p(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![b'x'; size]).unwrap();
        p
    }

    pub fn dir(&self, rel: &str) -> PathBuf {
        let p = self.p(rel);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// A small fake npm project with `pkgs` packages of `files` files each.
    pub fn project(&self, rel: &str, pkgs: usize, files: usize) -> PathBuf {
        self.file(&format!("{rel}/package.json"), 20);
        for p in 0..pkgs {
            for f in 0..files {
                self.file(
                    &format!("{rel}/node_modules/pkg{p}/lib/f{f}.js"),
                    1000 + f * 37,
                );
            }
        }
        self.file(&format!("{rel}/node_modules/.package-lock.json"), 50);
        self.p(&format!("{rel}/node_modules"))
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.work(), args)
    }

    pub fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        self.run_env(cwd, args, &[])
    }

    /// Run with extra environment variables (on top of the sandboxed HOME / XDG_CACHE_HOME).
    pub fn run_env(&self, cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
        let mut c = self.command(BIN);
        c.args(args).current_dir(cwd);
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().expect("run purgeon")
    }

    /// Make it look as if nobody has touched anything here for years.
    pub fn age(&self) {
        let ok = Command::new("find")
            .arg(self.work())
            .args(["-exec", "touch", "-h", "-t", "202001010000", "{}", "+"])
            .status();
        assert!(ok.unwrap().success());
    }

    /// Run git in `dir`, without the settings of whoever runs the tests.
    pub fn git(&self, dir: &Path, args: &[&str]) {
        assert!(dir.starts_with(&self.root));
        let out = self
            .command("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {err}");
    }

    /// `program`, sandboxed: started in the work folder, with HOME and the cache in the fixture.
    pub fn command(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.current_dir(self.work())
            .env("HOME", self.root.join("home"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env_remove("NO_COLOR");
        // A shell starts background jobs (`cargo test &`) with Ctrl-C ignored, and purgeon
        // respects that: undo it, so that tests can interrupt.
        extern "C" {
            fn signal(sig: i32, handler: usize) -> usize;
        }
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut c, || {
                for sig in [HUP, INT, TERM] {
                    signal(sig, 0); // SIG_DFL
                }
                Ok(())
            });
        }
        c
    }

    /// purgeon's trash folder inside this fixture's cache.
    pub fn trash(&self) -> PathBuf {
        self.root.join("cache/purgeon/.purgeon-trash")
    }

    /// Run with `--json` and parse stdout.
    pub fn json(&self, args: &[&str]) -> (Json, i32) {
        let mut a: Vec<&str> = args.to_vec();
        a.push("--json");
        let out = self.run(&a);
        let text = String::from_utf8(out.stdout).expect("utf8 stdout");
        let j = Json::parse(&text).unwrap_or_else(|e| {
            panic!(
                "invalid JSON ({e}):\n{text}\nstderr: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (j, out.status.code().unwrap_or(-1))
    }
}

/// Entries of a trash folder other than its marker file (empty if it does not exist).
pub fn trash_entries(t: &Path) -> Vec<PathBuf> {
    fs::read_dir(t)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name() != ".purgeon-trash")
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Wait until the background reaper has emptied (or removed) trash folder `t`.
pub fn wait_trash_empty(t: &Path, timeout: Duration) -> bool {
    let t0 = Instant::now();
    loop {
        if trash_entries(t).is_empty() {
            return true;
        }
        if t0.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub const HUP: i32 = 1;
pub const INT: i32 = 2;
pub const TERM: i32 = 15;

/// Send a signal right away (starting `kill` takes too long on a busy machine).
pub fn signal(child: &std::process::Child, sig: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    assert_eq!(unsafe { kill(child.id() as i32, sig) }, 0);
}

/// For tests that interrupt a delete: on a busy machine it may be done before the signal
/// arrives. `attempt` returns false then, and is tried again.
pub fn in_time(attempt: impl Fn() -> bool) {
    assert!(
        (0..10).any(|_| attempt()),
        "the delete always finished first"
    );
}

/// purgeon's TUI in a pseudo terminal.
pub struct Term {
    pub child: std::process::Child,
    keys: fs::File,
    screen: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl Term {
    pub fn start(fx: &Fx, args: &[&str]) -> Term {
        use std::ffi::CStr;
        use std::io::Read;
        use std::os::fd::FromRawFd;
        use std::os::raw::{c_char, c_int};
        extern "C" {
            fn posix_openpt(flags: c_int) -> c_int;
            fn grantpt(fd: c_int) -> c_int;
            fn unlockpt(fd: c_int) -> c_int;
            fn ptsname(fd: c_int) -> *const c_char;
        }
        static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(()); // ptsname
        let (keys, tty) = {
            let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
            unsafe {
                let fd = posix_openpt(2); // O_RDWR
                assert!(fd >= 0 && grantpt(fd) == 0 && unlockpt(fd) == 0);
                let name = CStr::from_ptr(ptsname(fd)).to_str().unwrap().to_string();
                (fs::File::from_raw_fd(fd), name)
            }
        };
        let tty = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(tty)
            .unwrap();
        let child = fx
            .command(BIN)
            .args(args)
            .stdin(tty.try_clone().unwrap())
            .stdout(tty.try_clone().unwrap())
            .stderr(tty)
            .spawn()
            .unwrap();
        let screen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (mut from, to) = (keys.try_clone().unwrap(), screen.clone());
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n @ 1..) = from.read(&mut b) {
                to.lock().unwrap().extend(&b[..n]);
            }
        });
        Term {
            child,
            keys,
            screen,
        }
    }

    pub fn press(&mut self, keys: &str) {
        std::io::Write::write_all(&mut self.keys, keys.as_bytes()).unwrap();
    }

    /// Everything drawn so far, without the styling.
    fn drawn(&self) -> String {
        let raw = String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned();
        let mut parts = raw.split("\x1b[");
        let mut out = parts.next().unwrap_or_default().to_string();
        for p in parts {
            let end = p.find(|c: char| c.is_ascii_alphabetic());
            out += end.map_or("", |i| &p[i + 1..]);
        }
        out
    }

    pub fn shows(&self, text: &str) -> bool {
        self.drawn().contains(text)
    }

    /// Wait until `text` has been drawn.
    pub fn wait_for(&self, text: &str, timeout: Duration) {
        let t0 = Instant::now();
        loop {
            let s = self.drawn();
            if s.contains(text) {
                return;
            }
            assert!(t0.elapsed() < timeout, "no {text:?} on screen:\n{s:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A small disk image, mounted inside the fixture; unmounted when dropped.
#[cfg(target_os = "macos")]
pub struct Disk {
    pub at: PathBuf,
}

#[cfg(target_os = "macos")]
impl Disk {
    pub fn mount(fx: &Fx, rel: &str, fs_name: &str) -> Disk {
        let at = fx.dir(rel);
        let image = fx.root.join(format!("{}.dmg", rel.replace('/', "-")));
        let run = |args: &[&str]| {
            let out = Command::new("hdiutil").args(args).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "hdiutil {args:?}: {err}");
        };
        let (at_s, image) = (at.to_str().unwrap(), image.to_str().unwrap());
        if !Path::new(image).exists() {
            run(&[
                "create", "-size", "20m", "-fs", fs_name, "-volname", "PURGEON", image,
            ]);
        }
        run(&["attach", image, "-nobrowse", "-mountpoint", at_s]);
        Disk { at }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Disk {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.at)
            .output();
    }
}

/// Wait until `p` no longer exists.
pub fn wait_gone(p: &Path, timeout: Duration) -> bool {
    let t0 = Instant::now();
    while exists(p) {
        if t0.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

impl Drop for Fx {
    fn drop(&mut self) {
        // Let a background reaper started by this test finish before removing the tree.
        wait_trash_empty(&self.trash(), Duration::from_secs(10));
        // Make everything writable again (tests chmod things) and remove it.
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.root)
            .output();
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Disk usage the way `du` counts it: allocated blocks of every non-directory entry, no symlink following.
pub fn du_files(p: &Path) -> u64 {
    let m = fs::symlink_metadata(p).unwrap();
    if m.is_dir() {
        fs::read_dir(p)
            .unwrap()
            .map(|e| du_files(&e.unwrap().path()))
            .sum()
    } else {
        m.blocks() * 512
    }
}

pub fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

// ───────────── minimal JSON ─────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    pub fn parse(s: &str) -> Result<Json, String> {
        let b = s.as_bytes();
        let mut i = 0;
        let v = parse_value(b, &mut i)?;
        skip_ws(b, &mut i);
        if i != b.len() {
            return Err(format!("trailing data at {i}"));
        }
        Ok(v)
    }
    pub fn get(&self, k: &str) -> &Json {
        match self {
            Json::Obj(m) => m
                .get(k)
                .unwrap_or_else(|| panic!("missing key {k} in {self:?}")),
            _ => panic!("not an object: {self:?}"),
        }
    }
    pub fn has(&self, k: &str) -> bool {
        matches!(self, Json::Obj(m) if m.contains_key(k))
    }
    pub fn arr(&self) -> &Vec<Json> {
        match self {
            Json::Arr(a) => a,
            _ => panic!("not an array: {self:?}"),
        }
    }
    pub fn str(&self) -> &str {
        match self {
            Json::Str(s) => s,
            _ => panic!("not a string: {self:?}"),
        }
    }
    pub fn u64(&self) -> u64 {
        match self {
            Json::Num(n) => *n as u64,
            _ => panic!("not a number: {self:?}"),
        }
    }
    pub fn bool(&self) -> bool {
        match self {
            Json::Bool(b) => *b,
            _ => panic!("not a bool: {self:?}"),
        }
    }
    /// `results[].path` (or any array of objects with "path") as a sorted list.
    pub fn paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .arr()
            .iter()
            .map(|r| r.get("path").str().to_string())
            .collect();
        v.sort();
        v
    }
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
}

fn parse_value(b: &[u8], i: &mut usize) -> Result<Json, String> {
    skip_ws(b, i);
    match b.get(*i) {
        Some(b'{') => {
            *i += 1;
            let mut m = BTreeMap::new();
            skip_ws(b, i);
            if b.get(*i) == Some(&b'}') {
                *i += 1;
                return Ok(Json::Obj(m));
            }
            loop {
                skip_ws(b, i);
                let Json::Str(k) = parse_value(b, i)? else {
                    return Err("key not string".into());
                };
                skip_ws(b, i);
                if b.get(*i) != Some(&b':') {
                    return Err(format!("expected : at {i}"));
                }
                *i += 1;
                let v = parse_value(b, i)?;
                if m.insert(k.clone(), v).is_some() {
                    return Err(format!("duplicate key {k}"));
                }
                skip_ws(b, i);
                match b.get(*i) {
                    Some(b',') => *i += 1,
                    Some(b'}') => {
                        *i += 1;
                        return Ok(Json::Obj(m));
                    }
                    _ => return Err(format!("expected , or }} at {i}")),
                }
            }
        }
        Some(b'[') => {
            *i += 1;
            let mut a = Vec::new();
            skip_ws(b, i);
            if b.get(*i) == Some(&b']') {
                *i += 1;
                return Ok(Json::Arr(a));
            }
            loop {
                a.push(parse_value(b, i)?);
                skip_ws(b, i);
                match b.get(*i) {
                    Some(b',') => *i += 1,
                    Some(b']') => {
                        *i += 1;
                        return Ok(Json::Arr(a));
                    }
                    _ => return Err(format!("expected , or ] at {i}")),
                }
            }
        }
        Some(b'"') => {
            *i += 1;
            let mut out = Vec::new();
            loop {
                match b.get(*i) {
                    None => return Err("unterminated string".into()),
                    Some(b'"') => {
                        *i += 1;
                        return String::from_utf8(out)
                            .map(Json::Str)
                            .map_err(|e| e.to_string());
                    }
                    Some(b'\\') => {
                        *i += 1;
                        match b.get(*i) {
                            Some(b'"') => out.push(b'"'),
                            Some(b'\\') => out.push(b'\\'),
                            Some(b'/') => out.push(b'/'),
                            Some(b'n') => out.push(b'\n'),
                            Some(b't') => out.push(b'\t'),
                            Some(b'r') => out.push(b'\r'),
                            Some(b'b') => out.push(8),
                            Some(b'f') => out.push(12),
                            Some(b'u') => {
                                let h = std::str::from_utf8(&b[*i + 1..*i + 5])
                                    .map_err(|e| e.to_string())?;
                                let c = u32::from_str_radix(h, 16).map_err(|e| e.to_string())?;
                                let ch = char::from_u32(c).ok_or("bad \\u")?;
                                out.extend(ch.to_string().as_bytes());
                                *i += 4;
                            }
                            _ => return Err("bad escape".into()),
                        }
                        *i += 1;
                    }
                    Some(&c) if c < 0x20 => {
                        return Err(format!("raw control char in string at {i}"))
                    }
                    Some(&c) => {
                        out.push(c);
                        *i += 1;
                    }
                }
            }
        }
        Some(b't') if b[*i..].starts_with(b"true") => {
            *i += 4;
            Ok(Json::Bool(true))
        }
        Some(b'f') if b[*i..].starts_with(b"false") => {
            *i += 5;
            Ok(Json::Bool(false))
        }
        Some(b'n') if b[*i..].starts_with(b"null") => {
            *i += 4;
            Ok(Json::Null)
        }
        Some(c) if *c == b'-' || c.is_ascii_digit() => {
            let st = *i;
            *i += 1;
            while *i < b.len()
                && (b[*i].is_ascii_digit() || matches!(b[*i], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                *i += 1;
            }
            std::str::from_utf8(&b[st..*i])
                .unwrap()
                .parse()
                .map(Json::Num)
                .map_err(|e| format!("{e}"))
        }
        _ => Err(format!("unexpected byte at {i}")),
    }
}

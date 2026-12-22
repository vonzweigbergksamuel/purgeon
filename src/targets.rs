//! What counts as a build folder: targets, their rules, and the profiles that group them.

use std::fs;
use std::path::Path;

/// A folder name to look for, with npkill's matching rules: the folder counts
/// if *any* rule holds; a rule holds when every `next_to` name exists beside the
/// folder and every `contains` name exists inside it. No rules = always counts.
#[derive(Clone, PartialEq)]
pub struct Rule {
    pub next_to: Vec<String>,
    pub contains: Vec<String>,
}

#[derive(Clone)]
pub struct Target {
    pub name: Vec<u8>,
    pub rules: Vec<Rule>,
}

impl Target {
    pub fn plain(name: &str) -> Target {
        Target {
            name: name.as_bytes().to_vec(),
            rules: vec![],
        }
    }

    /// Does the folder `dir` (named like this target) satisfy the rules?
    /// Only called for candidates, so a couple of stats here are cheap.
    pub fn matches(&self, dir: &Path) -> bool {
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

    pub fn describe(&self) -> String {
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
pub const PROFILES: &[(&str, &str, &[&str])] = &[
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

pub fn parse_entry(e: &str) -> Target {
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
pub fn add_target(out: &mut Vec<Target>, t: Target) {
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

pub fn profile_targets(name: &str) -> Option<Vec<Target>> {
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

pub fn print_profiles() {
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

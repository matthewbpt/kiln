//! Repository rules, checked instead of written down. A failure names the rule and what broke it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// `crates/<dir>` for every workspace member, with its parsed manifest.
fn manifests() -> Vec<(String, toml::Table)> {
    let mut crates: Vec<_> = std::fs::read_dir(root().join("crates"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|dir| dir.join("Cargo.toml").exists())
        .map(|dir| {
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            let manifest = read(&dir.join("Cargo.toml"))
                .parse::<toml::Table>()
                .unwrap();
            (name, manifest)
        })
        .collect();
    crates.sort_by(|a, b| a.0.cmp(&b.0));
    crates
}

/// Every dependency table of a manifest, target-specific ones included.
fn dependency_tables(manifest: &toml::Table) -> Vec<&toml::Table> {
    let kinds = ["dependencies", "dev-dependencies", "build-dependencies"];
    let mut tables: Vec<&toml::Table> = kinds
        .iter()
        .filter_map(|kind| manifest.get(*kind)?.as_table())
        .collect();
    if let Some(targets) = manifest.get("target").and_then(|t| t.as_table()) {
        for target in targets.values().filter_map(|t| t.as_table()) {
            tables.extend(
                kinds
                    .iter()
                    .filter_map(|kind| target.get(*kind)?.as_table()),
            );
        }
    }
    tables
}

fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, files);
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
}

/// Non-test sources: each crate's `src/` and `build.rs`.
fn source_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    for (name, _) in manifests() {
        let dir = root().join("crates").join(name);
        rust_files(&dir.join("src"), &mut files);
        if dir.join("build.rs").exists() {
            files.push(dir.join("build.rs"));
        }
    }
    files
}

fn relative(path: &Path) -> String {
    let root = root().canonicalize().unwrap();
    let path = path.canonicalize().unwrap();
    path.strip_prefix(&root).unwrap().display().to_string()
}

/// A dependency used by two crates is pinned once, in the root `[workspace.dependencies]`, so every
/// crate gets the same version and features. In particular `serde_json`'s `preserve_order` then
/// holds in `cargo test -p <crate>` too, not only through workspace feature unification.
#[test]
fn shared_dependencies_come_from_the_workspace() {
    let mut users: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
    for (krate, manifest) in manifests() {
        for table in dependency_tables(&manifest) {
            for (dep, spec) in table {
                let from_workspace = spec.get("workspace").and_then(|w| w.as_bool()) == Some(true);
                let local = spec.get("path").is_some();
                if !local {
                    users
                        .entry(dep.clone())
                        .or_default()
                        .push((krate.clone(), from_workspace));
                }
            }
        }
    }
    let mut broken = Vec::new();
    for (dep, uses) in &users {
        let crates: BTreeSet<_> = uses.iter().map(|(c, _)| c).collect();
        if crates.len() > 1 {
            for (krate, from_workspace) in uses {
                if !from_workspace {
                    broken.push(format!("{krate}: `{dep}` (also used by {crates:?})"));
                }
            }
        }
    }
    assert!(
        broken.is_empty(),
        "dependencies shared by several crates must be `dep.workspace = true`, pinned in the root \
         Cargo.toml's [workspace.dependencies]:\n{}",
        broken.join("\n")
    );
}

#[test]
fn serde_json_keeps_insertion_order() {
    let manifest = read(&root().join("Cargo.toml"))
        .parse::<toml::Table>()
        .unwrap();
    let features = &manifest["workspace"]["dependencies"]["serde_json"]["features"];
    assert!(
        features
            .as_array()
            .is_some_and(|f| f.iter().any(|f| f.as_str() == Some("preserve_order"))),
        "serde_json must keep `preserve_order`: T3's JSON is in insertion order"
    );
}

/// Our crates are `kiln-*`, live in a folder of their name and say what they own (the crate map
/// `cargo metadata` prints, instead of a table in AGENTS.md).
#[test]
fn crates_are_kiln_and_describe_themselves() {
    let mut broken = Vec::new();
    for (dir, manifest) in manifests() {
        let package = manifest["package"].as_table().unwrap();
        let name = package["name"].as_str().unwrap();
        if name != dir || !name.starts_with("kiln-") {
            broken.push(format!(
                "crates/{dir}: package `{name}` must be `kiln-*`, named as its folder"
            ));
        }
        if package
            .get("description")
            .and_then(|d| d.as_str())
            .is_none_or(str::is_empty)
        {
            broken.push(format!(
                "crates/{dir}: no `description` (say what the crate owns)"
            ));
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// These crates are pure: no I/O, so their logic is tested without a runtime, disk or network.
#[test]
fn pure_crates_do_no_io() {
    const PURE: [&str; 3] = ["kiln-protocol", "kiln-domain", "kiln-search"];
    const IO_CRATES: [&str; 9] = [
        "tokio",
        "rusqlite",
        "reqwest",
        "axum",
        "portable-pty",
        "tokio-tungstenite",
        "libc",
        "notify-rust",
        "tower-http",
    ];
    const IO_PATHS: [&str; 5] = [
        "std::fs",
        "std::net",
        "std::process",
        "tokio::",
        "std::env::var",
    ];
    let mut broken = Vec::new();
    for (krate, manifest) in manifests()
        .iter()
        .filter(|(c, _)| PURE.contains(&c.as_str()))
    {
        if let Some(deps) = manifest.get("dependencies").and_then(|d| d.as_table()) {
            for dep in deps.keys().filter(|d| IO_CRATES.contains(&d.as_str())) {
                broken.push(format!("{krate} depends on `{dep}`"));
            }
        }
        let mut files = Vec::new();
        rust_files(&root().join("crates").join(krate).join("src"), &mut files);
        for file in files {
            for (n, line) in read(&file).lines().enumerate() {
                for io in IO_PATHS.iter().filter(|io| line.contains(*io)) {
                    broken.push(format!("{}:{}: `{io}`", relative(&file), n + 1));
                }
            }
        }
    }
    assert!(
        broken.is_empty(),
        "pure crates ({PURE:?}) must not do I/O; move it to kiln-store, kiln-server or kiln-git:\n{}",
        broken.join("\n")
    );
}

/// Kiln's own settings are `KILN_*`. Other names are read only because another program owns them:
/// the agents' homes, the system's, T3's (for compatibility), Cargo's.
#[test]
fn environment_variables_are_kiln_or_owned_by_someone_else() {
    const OWNED_ELSEWHERE: &[&str] = &[
        // System.
        "HOME",
        "PATH",
        "SHELL",
        "TZ",
        "HOSTNAME",
        "XDG_DATA_HOME",
        // The agents' own homes, read where they are.
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "GEMINI_HOME",
        "ANTIGRAVITY_DATA_DIR",
        "VIBE_HOME",
        // T3 Code's, honoured as T3 does.
        "T3CODE_CODEX_LAUNCH_ARGS",
        // Cargo and build scripts.
        "OUT_DIR",
        "CARGO_MANIFEST_DIR",
        "CARGO_CFG_TARGET_OS",
        "CARGO_CFG_TARGET_ARCH",
        "CARGO_FEATURE_TAILSCALE",
        "MACOSX_DEPLOYMENT_TARGET",
    ];
    let mut broken = Vec::new();
    for file in source_files() {
        let text = read(&file);
        for (n, line) in text.lines().enumerate() {
            for call in ["env::var(\"", "env::var_os(\"", "env_var(\""] {
                let mut rest = line;
                while let Some(at) = rest.find(call) {
                    rest = &rest[at + call.len()..];
                    let name: String = rest.chars().take_while(|c| *c != '"').collect();
                    if !name.starts_with("KILN_") && !OWNED_ELSEWHERE.contains(&name.as_str()) {
                        broken.push(format!("{}:{}: `{name}`", relative(&file), n + 1));
                    }
                }
            }
        }
    }
    assert!(
        broken.is_empty(),
        "Kiln's environment variables are `KILN_*`; a variable another program owns goes in \
         OWNED_ELSEWHERE with that owner:\n{}",
        broken.join("\n")
    );
}

/// One instruction file for every agent: Claude Code reads CLAUDE.md, the others AGENTS.md.
#[test]
fn claude_md_is_agents_md() {
    let link = std::fs::read_link(root().join("CLAUDE.md")).expect("CLAUDE.md must be a symlink");
    assert_eq!(link, Path::new("AGENTS.md"));
}

/// The root instructions hold only what no check here can catch. A rule that can be checked
/// belongs in this crate, clippy, the type system or a test, not in AGENTS.md.
#[test]
fn agent_instructions_stay_small() {
    const BUDGET: usize = 2_500;
    let size = read(&root().join("AGENTS.md")).len();
    assert!(
        size <= BUDGET,
        "AGENTS.md is {size} bytes, over its {BUDGET}-byte budget: turn the new rule into a check \
         (crates/kiln-repo-lints) or cut something"
    );
}

/// Every repository path the Markdown names exists, so deleting a doc cannot leave stale pointers.
/// Specs are skipped: they name files still to be written. `docs/` paths other than ours are T3's.
#[test]
fn markdown_names_only_files_that_exist() {
    const OURS: [&str; 8] = [
        "crates/",
        "scripts/",
        "docs/reference/",
        "docs/specs/",
        "docs/img/",
        "docs/agents/",
        "docs/PLAN.md",
        "docs/DONE.md",
    ];
    let mut docs = vec![root().join("AGENTS.md"), root().join("README.md")];
    for dir in ["docs", "docs/reference"] {
        if let Ok(entries) = std::fs::read_dir(root().join(dir)) {
            docs.extend(
                entries
                    .map(|e| e.unwrap().path())
                    .filter(|p| p.extension().is_some_and(|e| e == "md")),
            );
        }
    }
    let mut broken = Vec::new();
    for doc in docs {
        let text = read(&doc);
        for quoted in text.split('`').skip(1).step_by(2) {
            let path = quoted.split("::").next().unwrap();
            let path = match path.split_once(':') {
                Some((file, line)) if line.chars().all(|c| c.is_ascii_digit() || c == '-') => file,
                _ => path,
            };
            let path = path.trim_end_matches('/');
            let named = OURS.iter().any(|p| path.starts_with(p));
            let concrete = !path.contains(['*', '{', '<', ' ', '$']);
            if named && concrete && !root().join(path).exists() {
                broken.push(format!("{}: `{quoted}`", relative(&doc)));
            }
        }
    }
    assert!(
        broken.is_empty(),
        "paths named in Markdown that do not exist:\n{}",
        broken.join("\n")
    );
}

/// Clickable elements carry an accessible name (`accessibility_label`, `aria_label`, a `label` or a
/// `tooltip`; a menu item's text is its name)
/// near their `on_click`. A ratchet: a file may have fewer unnamed handlers than its baseline,
/// never more. Lower the baseline when you fix some.
#[test]
fn clickable_elements_have_accessible_names() {
    const WINDOW: usize = 12;
    const NAMES: [&str; 6] = [
        "accessibility_label",
        ".aria_label(",
        ".label(",
        ".tooltip(",
        "Button::new",
        "PopupMenuItem::new",
    ];
    let baseline: BTreeMap<String, usize> =
        read(&root().join("crates/kiln-repo-lints/tests/unnamed_click_baseline.txt"))
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .map(|l| {
                let (count, file) = l.split_once(' ').unwrap();
                (file.to_owned(), count.parse().unwrap())
            })
            .collect();
    let mut files = Vec::new();
    rust_files(&root().join("crates/kiln-app/src"), &mut files);
    let mut broken = Vec::new();
    let mut counts = BTreeMap::new();
    for file in files {
        let text = read(&file);
        let lines: Vec<&str> = text.lines().collect();
        let unnamed = (0..lines.len())
            .filter(|&n| lines[n].contains(".on_click("))
            .filter(|&n| {
                let window = &lines[n.saturating_sub(WINDOW)..(n + WINDOW).min(lines.len())];
                !window
                    .iter()
                    .any(|l| NAMES.iter().any(|name| l.contains(name)))
            })
            .count();
        let name = relative(&file);
        let allowed = baseline.get(&name).copied().unwrap_or(0);
        if unnamed > allowed {
            broken.push(format!("{name}: {unnamed} unnamed (baseline {allowed})"));
        }
        if unnamed > 0 {
            counts.insert(name, unnamed);
        }
    }
    let current: String = counts.iter().map(|(f, c)| format!("{c} {f}\n")).collect();
    assert!(
        broken.is_empty(),
        "give new clickable elements an accessible name (`.accessibility_label(..)`) and an \
         accessible Click routed through the same handler:\n{}\n\ncurrent counts:\n{current}",
        broken.join("\n")
    );
}

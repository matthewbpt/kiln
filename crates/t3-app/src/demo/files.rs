//! A made-up project folder for the demo backend: what the file tree lists and the viewer opens.
//! Every demo thread sees the same files.

use crate::model::{EntryKind, FileBody, FileEntry};

const README: &str = "# t3-rust

A native **Rust** reimplementation of [T3 Code](https://github.com/pingdotgg/t3code): a GUI
harness for coding agents.

## Layout

| Crate         | Owns                                            |
| ------------- | ----------------------------------------------- |
| `t3-protocol` | Wire types matching `packages/contracts`        |
| `t3-domain`   | Orchestrator: commands → events → projections   |
| `t3-app`      | The GPUI desktop app                            |

See the [plan](docs/PLAN.md) and the [protocol notes](docs/reference/protocol.md).

## Getting started

```sh
cargo run -p t3-app --bin t3r
```

- [x] Server and protocol
- [x] Sidebar and threads
- [ ] Everything else

> Wire compatibility is a hard requirement: match the TypeScript implementation exactly.
";

const PLAN: &str = "# Plan

The ticket list. Each ticket names the crates it touches and what \"done\" means.

## Tickets

1. **UI8**: sidebar menus and organizing.
2. **UI9**: a file viewer: project tree, tabs, markdown and code.

Back to the [README](../README.md).
";

const PROTOCOL: &str = "# Protocol

Frames are JSON, one per WebSocket message. See [the plan](../PLAN.md) for the schedule.
";

const MAIN_RS: &str = r#"//! The desktop app.

use std::rc::Rc;

use t3_app::backend::Backend;
use t3_app::launch::{LaunchOptions, launch};

fn main() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let options = LaunchOptions::new(t3_server::default_home());
    let launched = runtime.block_on(launch(runtime.handle().clone(), options))?;
    let backend: Rc<dyn Backend> = Rc::new(launched.backend.clone());
    // Opens the window and runs until it closes.
    t3_app::run(backend);
    Ok(())
}
"#;

const UI_MOD_RS: &str = r#"//! The workspace view.

pub struct Workspace {
    sidebar_width: f32,
}

impl Workspace {
    /// Wider than the minimum, narrower than the maximum.
    pub fn clamp_width(width: f32) -> f32 {
        width.clamp(200., 480.)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_is_clamped() {
        assert_eq!(Workspace::clamp_width(10.), 200.);
        assert_eq!(Workspace::clamp_width(900.), 480.);
    }
}
"#;

const LIB_RS: &str = "//! Orchestrator: commands in, events out. Pure, no I/O.\n\npub mod command;\npub mod event;\n";

const CARGO_TOML: &str = r#"[workspace]
resolver = "3"
members = ["crates/*"]

[workspace.package]
version = "0.1.0"
edition = "2024"

[workspace.dependencies]
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["full"] }
"#;

const GITIGNORE: &str = "/target\n.DS_Store\n";

/// Path, then contents (`None`: a binary file of that many bytes).
enum Content {
    Text(&'static str),
    Binary(u64),
}

fn files() -> Vec<(&'static str, Content)> {
    use Content::{Binary, Text};
    vec![
        ("README.md", Text(README)),
        ("Cargo.toml", Text(CARGO_TOML)),
        (".gitignore", Text(GITIGNORE)),
        ("docs/PLAN.md", Text(PLAN)),
        ("docs/reference/protocol.md", Text(PROTOCOL)),
        ("crates/t3-app/src/main.rs", Text(MAIN_RS)),
        ("crates/t3-app/src/ui/mod.rs", Text(UI_MOD_RS)),
        ("crates/t3-domain/src/lib.rs", Text(LIB_RS)),
        ("assets/logo.png", Binary(48_213)),
        ("target/debug/t3r", Binary(51_380_224)),
    ]
}

fn is_ignored(path: &str) -> bool {
    path == "target" || path.starts_with("target/")
}

/// The entries directly in `directory` ("" is the top), as a server lists them.
pub(super) fn list(directory: &str) -> Result<Vec<FileEntry>, String> {
    let prefix = if directory.is_empty() {
        String::new()
    } else {
        format!("{directory}/")
    };
    let mut entries: Vec<FileEntry> = Vec::new();
    for (path, _) in files() {
        let Some(rest) = path.strip_prefix(prefix.as_str()) else {
            continue;
        };
        let (name, kind) = match rest.split_once('/') {
            Some((dir, _)) => (dir, EntryKind::Directory),
            None => (rest, EntryKind::File),
        };
        let path = format!("{prefix}{name}");
        if !entries.iter().any(|e| e.path == path) {
            entries.push(FileEntry {
                ignored: is_ignored(&path),
                path,
                kind,
            });
        }
    }
    if entries.is_empty() && !directory.is_empty() {
        return Err(format!("ENOENT: no such directory '{directory}'"));
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

pub(super) fn read(path: &str) -> Result<FileBody, String> {
    match files().into_iter().find(|(p, _)| *p == path) {
        Some((_, Content::Text(text))) => Ok(FileBody::Text {
            contents: text.to_owned(),
            byte_length: text.len() as u64,
            truncated: false,
        }),
        Some((_, Content::Binary(size))) => Ok(FileBody::Binary {
            byte_length: Some(size),
        }),
        None => Err(format!("ENOENT: no such file '{path}'")),
    }
}

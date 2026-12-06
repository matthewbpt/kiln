//! A made-up project folder for the demo backend: what the file tree lists and the viewer opens.
//! Every demo thread sees the same files.

use crate::model::{EntryKind, FileBody, FileEntry};

const README: &str = "# kiln

A native **Rust** reimplementation of [T3 Code](https://github.com/pingdotgg/t3code): a GUI
harness for coding agents.

## Layout

| Crate         | Owns                                            |
| ------------- | ----------------------------------------------- |
| `kiln-protocol` | Wire types matching `packages/contracts`        |
| `kiln-domain`   | Orchestrator: commands → events → projections   |
| `kiln-app`      | The GPUI desktop app                            |

See the [plan](docs/PLAN.md) and the [protocol notes](docs/reference/protocol.md).

## Getting started

```sh
cargo run -p kiln-app --bin kiln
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

use kiln_app::backend::Backend;
use kiln_app::launch::{LaunchOptions, launch};

fn main() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let options = LaunchOptions::new(kiln_server::default_home());
    let launched = runtime.block_on(launch(runtime.handle().clone(), options))?;
    let backend: Rc<dyn Backend> = Rc::new(launched.backend.clone());
    // Opens the window and runs until it closes.
    kiln_app::run(backend);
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

const DIAGRAM_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="360" height="200" viewBox="0 0 360 200">
  <rect width="360" height="200" rx="14" fill="#f4f1ff"/>
  <rect x="24" y="30" width="100" height="44" rx="8" fill="#7c5cff"/>
  <rect x="130" y="130" width="100" height="44" rx="8" fill="#3aa675"/>
  <rect x="236" y="30" width="100" height="44" rx="8" fill="#e8873a"/>
  <path d="M124 52 L180 52 L180 130 M236 52 L180 52" stroke="#444" stroke-width="3" fill="none"/>
</svg>"##;

/// A file long enough to scroll: 160 small functions.
fn events_rs() -> &'static str {
    static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TEXT.get_or_init(|| {
        let mut text = String::from("//! Domain events, one handler each.\n\n");
        for n in 1..=160 {
            text.push_str(&format!(
                "pub fn handle_event_{n}(state: &mut State) -> bool {{\n    state.count += {n};\n    state.count % 2 == 0\n}}\n\n"
            ));
        }
        text
    })
}

fn files() -> Vec<(&'static str, Content)> {
    use Content::{Binary, Text};
    vec![
        ("README.md", Text(README)),
        ("Cargo.toml", Text(CARGO_TOML)),
        (".gitignore", Text(GITIGNORE)),
        ("docs/PLAN.md", Text(PLAN)),
        ("docs/reference/protocol.md", Text(PROTOCOL)),
        ("crates/kiln-app/src/main.rs", Text(MAIN_RS)),
        ("crates/kiln-app/src/ui/mod.rs", Text(UI_MOD_RS)),
        ("crates/kiln-domain/src/lib.rs", Text(LIB_RS)),
        ("crates/kiln-domain/src/events.rs", Text(events_rs())),
        ("assets/logo.png", Binary(48_213)),
        ("assets/diagram.svg", Text(DIAGRAM_SVG)),
        ("assets/panorama.png", Binary(120_586_240)),
        ("assets/app.icns", Binary(271_834)),
        ("target/debug/kiln", Binary(51_380_224)),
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

/// What `@query` finds: every file and folder whose path holds the query's letters in order,
/// names that start with it first (a stand-in for the server's search).
pub(super) fn search(query: &str, limit: usize, kind: Option<EntryKind>) -> Vec<FileEntry> {
    let query = query.trim().to_lowercase();
    let mut all: Vec<FileEntry> = Vec::new();
    for (path, _) in files() {
        let mut so_far = String::new();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if !so_far.is_empty() {
                so_far.push('/');
            }
            so_far.push_str(part);
            let kind = if parts.peek().is_some() {
                EntryKind::Directory
            } else {
                EntryKind::File
            };
            if !all.iter().any(|e| e.path == so_far) {
                all.push(FileEntry {
                    ignored: is_ignored(&so_far),
                    path: so_far.clone(),
                    kind,
                });
            }
        }
    }
    let subsequence = |needle: &str, haystack: &str| {
        let mut rest = haystack.chars();
        needle.chars().all(|n| rest.any(|h| h == n))
    };
    let rank = |entry: &FileEntry| {
        let path = entry.path.to_lowercase();
        let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
        if query.is_empty() {
            Some(3)
        } else if name.starts_with(&query) {
            Some(0)
        } else if name.contains(&query) {
            Some(1)
        } else if path.contains(&query) {
            Some(2)
        } else if subsequence(&query, &path) {
            Some(3)
        } else {
            None
        }
    };
    let mut ranked: Vec<(u8, usize, FileEntry)> = all
        .into_iter()
        .filter(|entry| kind.is_none_or(|kind| entry.kind == kind))
        .filter_map(|e| Some((rank(&e)?, e.path.len(), e)))
        .collect();
    ranked.sort_by_key(|(rank, len, _)| (*rank, *len));
    ranked.into_iter().take(limit).map(|(_, _, e)| e).collect()
}

/// What the image fetch (`assets.createUrl` + GET) gives for the demo's images: a generated
/// gradient for the PNG, the SVG as is, a too-large notice for the panorama.
pub(super) fn read_image(path: &str) -> Result<FileBody, String> {
    match path {
        "assets/logo.png" => {
            let (width, height) = (320u32, 180u32);
            let pixels = image::RgbaImage::from_fn(width, height, |x, y| {
                image::Rgba([
                    (40 + x * 200 / width) as u8,
                    (90 + y * 120 / height) as u8,
                    230u8.saturating_sub((x * 120 / width) as u8),
                    255,
                ])
            });
            let mut bytes = Vec::new();
            image::DynamicImage::ImageRgba8(pixels)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .map_err(|e| e.to_string())?;
            Ok(FileBody::Image {
                bytes: bytes.into(),
                mime: "image/png",
            })
        }
        "assets/diagram.svg" => Ok(FileBody::Image {
            bytes: DIAGRAM_SVG.as_bytes().into(),
            mime: "image/svg+xml",
        }),
        "assets/panorama.png" => Ok(FileBody::TooLarge {
            byte_length: 120_586_240,
        }),
        _ => Err("Workspace asset was not found.".to_owned()),
    }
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

//! File paths in the transcript: which text names a file of the thread's workspace, and where
//! (line, column). A port of the rules of T3's `markdownLinks.ts` / `fileLinks.ts` for the shapes
//! agents write: markdown link destinations (`path:42`, `path#L42`, `file:///…`) and inline code
//! or words of tool output that look like a path (`crates/foo/src/bar.rs:42`).
//!
//! Only paths inside the workspace root resolve; the result is relative to it. Whether the file
//! exists is the viewer's business (it says so when it cannot read it).

use std::ops::Range;

/// A file of the workspace and the place in it a reference points at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLink {
    /// Relative to the workspace root, `/`-separated.
    pub path: String,
    /// 1-based.
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub end_line: Option<u32>,
}

/// The scheme of the links `linkify` writes, which the transcript's click handler reads back.
pub const LINK_SCHEME: &str = "t3-file:";

impl FileLink {
    /// The destination `linkify` gives this file in markdown.
    pub fn href(&self) -> String {
        let mut href = format!("{LINK_SCHEME}{}", encode(&self.path));
        if let Some(line) = self.line {
            href.push_str(&format!("#L{line}"));
            if let Some(column) = self.column {
                href.push_str(&format!("C{column}"));
            }
            if let Some(end) = self.end_line {
                href.push_str(&format!("-L{end}"));
            }
        }
        href
    }
}

fn encode(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a markdown link destination points at in the workspace at `root`, or `None` for web
/// links, anchors and anything outside it.
pub fn resolve_href(href: &str, root: &str) -> Option<FileLink> {
    let href = href.trim();
    let href = href
        .strip_prefix('<')
        .and_then(|h| h.strip_suffix('>'))
        .unwrap_or(href);
    if let Some(rest) = href.strip_prefix(LINK_SCHEME) {
        return locate(&decode(rest), root);
    }
    if let Some(rest) = href.strip_prefix("file://") {
        // `file:///abs/path` (an empty host); `file://host/…` is not this machine.
        return locate(&decode(rest.strip_prefix('/').map(|_| rest)?), root);
    }
    if href.is_empty() || href.starts_with('#') || href.starts_with("//") {
        return None;
    }
    // `https:`, `mailto:`, … A path has no scheme; `foo.rs:42` looks like one but a number
    // follows its colon, and a one-letter "scheme" is a Windows drive.
    if let Some((scheme, rest)) = href.split_once(':')
        && scheme.len() > 1
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && !rest.starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    locate(&decode(href), root)
}

/// `path[:line[:col]]`, `path:line-end`, `path#L12`, `path#L12C3`, `path#L12-L20` → a link.
fn locate(target: &str, root: &str) -> Option<FileLink> {
    let (target, hash) = match target.split_once('#') {
        Some((t, h)) => (t, Some(h)),
        None => (target, None),
    };
    let target = target.split('?').next().unwrap_or(target);
    let (path, mut position) = split_position(target);
    if let Some(hash) = hash
        && position.line.is_none()
    {
        position = parse_hash(hash);
    }
    let path = within_root(path, root)?;
    Some(FileLink {
        path,
        line: position.line,
        column: position.column,
        end_line: position.end_line,
    })
}

#[derive(Default)]
struct Position {
    line: Option<u32>,
    column: Option<u32>,
    end_line: Option<u32>,
}

fn split_position(target: &str) -> (&str, Position) {
    // `:12`, `:12:3`, `:12-20` at the end.
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some((rest, last)) = target.rsplit_once(':') {
        if let Some((a, b)) = last.split_once('-')
            && digits(a)
            && digits(b)
        {
            return (
                rest,
                Position {
                    line: a.parse().ok(),
                    column: None,
                    end_line: b.parse().ok(),
                },
            );
        }
        if digits(last) {
            if let Some((rest2, line)) = rest.rsplit_once(':')
                && digits(line)
            {
                return (
                    rest2,
                    Position {
                        line: line.parse().ok(),
                        column: last.parse().ok(),
                        end_line: None,
                    },
                );
            }
            return (
                rest,
                Position {
                    line: last.parse().ok(),
                    ..Position::default()
                },
            );
        }
    }
    (target, Position::default())
}

/// `L12`, `L12C3`, `L12-L20` (GitHub style).
fn parse_hash(hash: &str) -> Position {
    let Some(rest) = hash.strip_prefix('L') else {
        return Position::default();
    };
    let number = |s: &str| s.parse::<u32>().ok();
    let (first, end) = match rest.split_once("-L") {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let (line, column) = match first.split_once('C') {
        Some((l, c)) => (number(l), number(c)),
        None => (number(first), None),
    };
    Position {
        line,
        column,
        end_line: end.and_then(number),
    }
}

/// `path` as a path relative to `root`, or `None` when it is outside it (or is the root).
fn within_root(path: &str, root: &str) -> Option<String> {
    if path.is_empty() || path.starts_with("~/") || path == "~" {
        return None;
    }
    let relative: &str = if path.starts_with('/') {
        let root = root.trim_end_matches('/');
        path.strip_prefix(root)?.strip_prefix('/')?
    } else {
        path
    };
    let mut parts: Vec<&str> = Vec::new();
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

// ---- text that looks like a path ---------------------------------------------------------------

const GENERIC_TLDS: &[&str] = &[
    "com", "net", "org", "io", "dev", "app", "ai", "co", "edu", "gov", "info", "biz", "xyz", "me",
    "tv", "gg", "cloud", "site", "online", "tech", "store", "link",
];
const COUNTRY_TLDS: &[&str] = &[
    "uk", "de", "fr", "nl", "se", "no", "fi", "dk", "pl", "ch", "at", "be", "es", "it", "pt", "eu",
    "us", "ca", "au", "nz", "jp", "kr", "cn", "br", "ru", "mx", "ie", "cz", "tr", "sg", "hk",
];
const EXTENSIONLESS: &[&str] = &[
    "Makefile",
    "makefile",
    "Dockerfile",
    "Justfile",
    "justfile",
    "Rakefile",
    "Gemfile",
    "Procfile",
    "LICENSE",
    "README",
    "CHANGELOG",
    "CODEOWNERS",
];

fn has_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && !ext.is_empty()
            && ext
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// Whether `text` (inline code, or a word of tool output) reads as a file of the workspace, and
/// which. Needs a `/` or a `:line`, as T3 does, so `main` and `v1.2` stay words.
pub fn path_in_text(text: &str, root: &str) -> Option<FileLink> {
    let text = text.trim();
    if text.is_empty()
        || text.contains(['`', '<', '>', '"', '\'', ' ', '\t', '\n', '*', '|', '='])
        || text.contains("://")
    {
        return None;
    }
    let (path, position) = split_position(text);
    let has_position = position.line.is_some();
    if !has_position && !text.contains('/') {
        return None;
    }
    if path
        .split('/')
        .any(|s| s.len() >= 3 && s.chars().all(|c| c == '.' || c == '…') || s == "…")
    {
        return None;
    }
    let explicit = path.starts_with("./") || path.starts_with("../") || path.starts_with('/');
    if !explicit {
        if path.ends_with('/') {
            return None;
        }
        let first = path.split('/').next().unwrap_or(path);
        if looks_like_hostname(first, has_position) {
            return None;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        // `1.2.3`, `v2.10-beta`: versions, not files.
        let version = name.char_indices().any(|(i, c)| {
            c.is_ascii_digit()
                && name[i + 1..].starts_with('.')
                && name[i + 2..].starts_with(|d: char| d.is_ascii_digit())
        });
        if version
            && !name
                .rsplit_once('.')
                .is_some_and(|(_, e)| e.chars().any(|c| c.is_ascii_alphabetic()))
        {
            return None;
        }
        if !has_extension(name) && !EXTENSIONLESS.contains(&name) {
            return None;
        }
    }
    locate(text, root)
}

fn looks_like_hostname(segment: &str, has_position: bool) -> bool {
    if segment.starts_with('.') {
        return false;
    }
    let lowered = segment.to_ascii_lowercase();
    if lowered == "localhost"
        || (lowered.contains('.') && lowered.chars().all(|c| c.is_ascii_digit() || c == '.'))
    {
        return true;
    }
    let Some(last) = lowered.rsplit('.').next().filter(|_| lowered.contains('.')) else {
        return false;
    };
    GENERIC_TLDS.contains(&last) || (!has_position && COUNTRY_TLDS.contains(&last))
}

/// Inline code spans of `markdown` that name a workspace file become links (the span's text
/// stays, in code style). Fenced code and existing links are left as they are.
pub fn linkify(markdown: &str, root: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let run = |c: char| trimmed.chars().take_while(|&x| x == c).count();
        if let Some((c, n)) = fence {
            if run(c) >= n && trimmed.trim_start_matches(c).trim().is_empty() {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        let (ticks, tildes) = (run('`'), run('~'));
        if ticks >= 3 || tildes >= 3 {
            fence = Some(if ticks >= 3 {
                ('`', ticks)
            } else {
                ('~', tildes)
            });
            out.push_str(line);
            continue;
        }
        linkify_line(line, root, &mut out);
    }
    out
}

fn linkify_line(line: &str, root: &str, out: &mut String) {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut text_start = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let open = i;
        let mut n = 0;
        while i < bytes.len() && bytes[i] == b'`' {
            n += 1;
            i += 1;
        }
        // The closing run of exactly the same length.
        let mut j = i;
        let close = loop {
            let Some(at) = line[j..].find('`').map(|p| j + p) else {
                break None;
            };
            let mut m = 0;
            while at + m < bytes.len() && bytes[at + m] == b'`' {
                m += 1;
            }
            if m == n {
                break Some(at);
            }
            j = at + m;
        };
        let Some(close) = close else {
            continue;
        };
        let code = &line[i..close];
        let end = close + n;
        // Already inside a link text (`[`a.rs`](…)`): leave it.
        let in_link = line[..open].ends_with('[') && line[end..].starts_with("](");
        if !in_link
            && n == 1
            && let Some(link) = path_in_text(code, root)
        {
            out.push_str(&line[text_start..open]);
            out.push_str(&format!("[`{code}`]({})", link.href()));
            text_start = end;
        }
        i = end;
    }
    out.push_str(&line[text_start..]);
}

/// The words of `text` that name a workspace file, as byte ranges (tool output).
pub fn path_spans(text: &str, root: &str) -> Vec<(Range<usize>, FileLink)> {
    let mut spans = Vec::new();
    let mut offset = 0;
    for word in text.split_inclusive(char::is_whitespace) {
        let start = offset;
        offset += word.len();
        let trimmed = word.trim_end();
        let lead = trimmed.len() - trimmed.trim_start_matches(['(', '[', '{', '"', '\'']).len();
        let body = trimmed[lead..].trim_end_matches([')', ']', '}', '"', '\'', ',', ';', '.']);
        let body = body.trim_end_matches(':');
        if body.is_empty() {
            continue;
        }
        if let Some(link) = path_in_text(body, root) {
            let from = start + lead;
            spans.push((from..from + body.len(), link));
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/work/t3-rust";

    fn link(path: &str, line: Option<u32>) -> FileLink {
        FileLink {
            path: path.into(),
            line,
            column: None,
            end_line: None,
        }
    }

    #[test]
    fn link_destinations_resolve_inside_the_workspace_only() {
        let cases: &[(&str, Option<FileLink>)] = &[
            (
                "crates/foo/src/bar.rs",
                Some(link("crates/foo/src/bar.rs", None)),
            ),
            (
                "crates/foo/src/bar.rs:42",
                Some(link("crates/foo/src/bar.rs", Some(42))),
            ),
            ("./src/a.rs#L7", Some(link("src/a.rs", Some(7)))),
            ("src/a%20b.rs", Some(link("src/a b.rs", None))),
            ("/work/t3-rust/src/a.rs:9", Some(link("src/a.rs", Some(9)))),
            (
                "file:///work/t3-rust/src/a.rs#L3",
                Some(link("src/a.rs", Some(3))),
            ),
            ("<src/a.rs:1>", Some(link("src/a.rs", Some(1)))),
            ("src/../lib/a.rs", Some(link("lib/a.rs", None))),
            ("/etc/hosts", None),
            ("/work/t3-rust-other/a.rs", None),
            ("../escape.rs", None),
            ("src/../../escape.rs", None),
            ("~/notes.md", None),
            ("https://example.com/a.rs", None),
            ("mailto:me@example.com", None),
            ("#section", None),
            ("", None),
            ("/work/t3-rust", None),
        ];
        for (href, want) in cases {
            assert_eq!(resolve_href(href, ROOT), *want, "{href}");
        }
    }

    #[test]
    fn positions_come_in_every_shape_agents_write() {
        let at = |href: &str| {
            let l = resolve_href(href, ROOT).unwrap();
            (l.line, l.column, l.end_line)
        };
        assert_eq!(at("a.rs:12:5"), (Some(12), Some(5), None));
        assert_eq!(at("a.rs:12-20"), (Some(12), None, Some(20)));
        assert_eq!(at("a.rs#L12C5"), (Some(12), Some(5), None));
        assert_eq!(at("a.rs#L12-L20"), (Some(12), None, Some(20)));
        assert_eq!(at("a.rs"), (None, None, None));
    }

    #[test]
    fn an_own_link_round_trips() {
        let original = FileLink {
            path: "src/a b/é.rs".into(),
            line: Some(4),
            column: Some(2),
            end_line: Some(9),
        };
        assert_eq!(resolve_href(&original.href(), ROOT), Some(original));
    }

    #[test]
    fn text_is_a_path_only_when_it_reads_like_one() {
        for yes in [
            "crates/foo/src/bar.rs:42",
            "crates/t3-app/src/ui/files.rs",
            "./a.rs",
            "src/main.rs:10:3",
            "foo.rs:42",
            "docs/Makefile",
            "/work/t3-rust/Cargo.toml",
        ] {
            assert!(path_in_text(yes, ROOT).is_some(), "{yes}");
        }
        for no in [
            "main",
            "v1.2.3",
            "foo.rs",
            "std::fmt",
            "https://a.com/x.rs",
            "example.com/page",
            "localhost:3000",
            "I/O",
            "a/b/",
            "src/.../x.rs",
            "cargo test",
            "--flag=src/a.rs",
            "/usr/bin/env",
            "1.2.3/readme.md:xx",
        ] {
            assert!(path_in_text(no, ROOT).is_none(), "{no}");
        }
    }

    #[test]
    fn inline_code_paths_become_links_and_the_rest_is_untouched() {
        let md = "See `crates/a/src/b.rs:42` and `cargo test`, also ``x/y.rs`` here.\n\
                  ```\n`crates/a/src/c.rs` stays\n```\n\
                  Already [`crates/a/src/d.rs`](https://example.com) linked, plain crates/a/e.rs too.\n";
        let out = linkify(md, ROOT);
        assert!(
            out.contains("[`crates/a/src/b.rs:42`](t3-file:crates/a/src/b.rs#L42)"),
            "{out}"
        );
        assert!(out.contains("`cargo test`") && !out.contains("[`cargo test`]"));
        // Double-backtick spans and fenced code are left alone.
        assert!(out.contains("``x/y.rs``"));
        assert!(out.contains("\n`crates/a/src/c.rs` stays\n"));
        assert!(out.contains("[`crates/a/src/d.rs`](https://example.com)"));
        assert!(out.contains("plain crates/a/e.rs too"));
    }

    #[test]
    fn words_of_tool_output_are_found_with_their_byte_ranges() {
        let text = "error[E0308]: mismatched types\n  --> crates/a/src/b.rs:12:5\nsee (src/c.rs:3), \"d/e.rs\".";
        let spans = path_spans(text, ROOT);
        let found: Vec<(&str, Option<u32>)> = spans
            .iter()
            .map(|(r, l)| (&text[r.clone()], l.line))
            .collect();
        assert_eq!(
            found,
            [
                ("crates/a/src/b.rs:12:5", Some(12)),
                ("src/c.rs:3", Some(3)),
                ("d/e.rs", None),
            ]
        );
    }
}

//! Unified (git) diff text → files, hunks and lines, plus the flat row list the diff panel
//! virtualizes over, and the panel's per-thread state.

use super::{Command, ThreadId};

/// How a file changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    /// Binary content differs; there are no lines to show.
    Binary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    /// `\ No newline at end of file`.
    Marker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// The `@@ -a,b +c,d @@ section` line.
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    /// The path after the change (the path before it for deletions).
    pub path: String,
    /// Set for renames.
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub additions: u32,
    pub deletions: u32,
    pub hunks: Vec<Hunk>,
}

/// The marker the server appends to a diff it cut off at its size limit.
pub const TRUNCATED_MARKER: &str = "\n\n[truncated]";

/// A parsed diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedDiff {
    pub files: Vec<FileDiff>,
    pub truncated: bool,
}

/// `path` or `"quoted\tpath"` as git prints it.
fn unquote(raw: &str) -> String {
    let raw = raw.trim_end_matches('\t');
    let Some(inner) = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) else {
        return raw.to_owned();
    };
    let mut out = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
            match bytes[i] {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                d @ b'0'..=b'7' => {
                    let mut value = u32::from(d - b'0');
                    let mut taken = 1;
                    while taken < 3 && i + 1 < bytes.len() && matches!(bytes[i + 1], b'0'..=b'7') {
                        i += 1;
                        value = value * 8 + u32::from(bytes[i] - b'0');
                        taken += 1;
                    }
                    out.push(value as u8);
                }
                other => out.push(other),
            }
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `a/foo` → `foo`.
fn strip_prefix(path: &str) -> String {
    let path = unquote(path);
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(&path)
        .to_owned()
}

/// Paths from `diff --git a/x b/y`.
fn git_header_paths(rest: &str) -> (String, String) {
    // `a/x b/y`: split at the last ` b/` so spaces in paths survive.
    if let Some(ix) = rest.rfind(" b/").or_else(|| rest.rfind(" \"b/")) {
        return (
            strip_prefix(&rest[..ix]),
            strip_prefix(rest[ix + 1..].trim()),
        );
    }
    let mut parts = rest.splitn(2, ' ');
    (
        strip_prefix(parts.next().unwrap_or("")),
        strip_prefix(parts.next().unwrap_or("")),
    )
}

/// `@@ -a,b +c,d @@` → (a, c).
fn hunk_starts(header: &str) -> Option<(u32, u32)> {
    let rest = header.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(' ')?;
    let new = rest.strip_prefix('+')?.split(' ').next()?;
    let start = |range: &str| range.split(',').next()?.parse().ok();
    Some((start(old)?, start(new)?))
}

pub fn parse(text: &str) -> ParsedDiff {
    let (text, truncated) = match text.strip_suffix(TRUNCATED_MARKER) {
        Some(rest) => (rest, true),
        None => (text, false),
    };
    let mut files: Vec<FileDiff> = Vec::new();
    let mut current: Option<FileDiff> = None;
    let (mut old_no, mut new_no) = (0u32, 0u32);
    let mut in_hunk = false;

    for raw in text.split_terminator('\n') {
        // A carriage return is part of a file's line, and only that.
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            files.extend(current.take());
            let (old, new) = git_header_paths(rest);
            current = Some(FileDiff {
                path: new,
                old_path: (old != new_path_of(rest)).then_some(old),
                status: FileStatus::Modified,
                additions: 0,
                deletions: 0,
                hunks: Vec::new(),
            });
            in_hunk = false;
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if in_hunk && !line.starts_with("@@") && !line.starts_with("diff ") {
            let hunk = file.hunks.last_mut().expect("in a hunk");
            let (kind, text) = match line.as_bytes().first() {
                Some(b'+') => (LineKind::Added, &raw[1..]),
                Some(b'-') => (LineKind::Removed, &raw[1..]),
                Some(b'\\') => (LineKind::Marker, line),
                _ => (LineKind::Context, raw.get(1..).unwrap_or("")),
            };
            let (old, new) = match kind {
                LineKind::Added => {
                    file.additions += 1;
                    new_no += 1;
                    (None, Some(new_no - 1))
                }
                LineKind::Removed => {
                    file.deletions += 1;
                    old_no += 1;
                    (Some(old_no - 1), None)
                }
                LineKind::Context => {
                    old_no += 1;
                    new_no += 1;
                    (Some(old_no - 1), Some(new_no - 1))
                }
                LineKind::Marker => (None, None),
            };
            hunk.lines.push(DiffLine {
                kind,
                old_no: old,
                new_no: new,
                text: text.to_owned(),
            });
            continue;
        }
        if line.starts_with("@@") {
            if let Some((o, n)) = hunk_starts(line) {
                old_no = o;
                new_no = n;
            }
            in_hunk = true;
            file.hunks.push(Hunk {
                header: line.to_owned(),
                lines: Vec::new(),
            });
        } else if line.starts_with("new file mode") {
            file.status = FileStatus::Added;
        } else if line.starts_with("deleted file mode") {
            file.status = FileStatus::Deleted;
        } else if let Some(from) = line.strip_prefix("rename from ") {
            file.status = FileStatus::Renamed;
            file.old_path = Some(unquote(from));
        } else if let Some(to) = line.strip_prefix("rename to ") {
            file.path = unquote(to);
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            file.status = FileStatus::Binary;
        } else if let Some(path) = line.strip_prefix("+++ ") {
            if path != "/dev/null" {
                file.path = strip_prefix(path);
            }
        } else if let Some(path) = line.strip_prefix("--- ")
            && path == "/dev/null"
        {
            file.status = FileStatus::Added;
        }
    }
    files.extend(current);
    ParsedDiff { files, truncated }
}

fn new_path_of(rest: &str) -> String {
    git_header_paths(rest).1
}

/// One row of the flattened diff panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffRow {
    File {
        index: usize,
        collapsed: bool,
    },
    Hunk {
        file: usize,
        hunk: usize,
    },
    Line {
        file: usize,
        hunk: usize,
        line: usize,
    },
    /// A file with nothing to show (binary, rename only).
    Note {
        file: usize,
    },
}

/// Rows for the panel: each file's header, then (unless collapsed) its hunks and lines.
pub fn flatten(files: &[FileDiff], collapsed: &dyn Fn(&str) -> bool) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let is_collapsed = collapsed(&file.path);
        rows.push(DiffRow::File {
            index,
            collapsed: is_collapsed,
        });
        if is_collapsed {
            continue;
        }
        if file.hunks.is_empty() {
            rows.push(DiffRow::Note { file: index });
        }
        for (hunk_ix, hunk) in file.hunks.iter().enumerate() {
            rows.push(DiffRow::Hunk {
                file: index,
                hunk: hunk_ix,
            });
            for line in 0..hunk.lines.len() {
                rows.push(DiffRow::Line {
                    file: index,
                    hunk: hunk_ix,
                    line,
                });
            }
        }
    }
    rows
}

/// What a diff covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiffScope {
    /// Everything since the thread began, through its latest turn.
    FullThread,
    /// One turn (1-based, as the server counts checkpoints).
    Turn(u64),
}

/// A diff request as the server wants it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffRequest {
    /// `orchestration.getFullThreadDiff` through this turn count.
    Full { to: u64 },
    /// `orchestration.getTurnDiff` from `n - 1` to `n`.
    Turn { n: u64 },
}

impl DiffScope {
    pub fn request(self, turn_count: u64) -> DiffRequest {
        match self {
            Self::FullThread => DiffRequest::Full { to: turn_count },
            Self::Turn(n) => DiffRequest::Turn { n },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffState {
    Loading,
    Loaded(std::sync::Arc<ParsedDiff>),
    Failed(String),
}

/// The diff panel's data for every thread: turn counts, the chosen scope, loaded diffs and
/// collapsed files.
#[derive(Debug, Default)]
pub struct DiffPanelState {
    /// The turns that have a diff, by thread (they have gaps after a rewind).
    turns: std::collections::HashMap<ThreadId, Vec<u64>>,
    scopes: std::collections::HashMap<ThreadId, DiffScope>,
    results: std::collections::HashMap<(ThreadId, DiffScope), DiffState>,
    collapsed: std::collections::HashSet<(ThreadId, String)>,
}

impl DiffPanelState {
    /// Records which turns (checkpoints) a thread has; `true` when that changed.
    pub fn set_turns(&mut self, thread: &ThreadId, turns: Vec<u64>) -> bool {
        self.turns.insert(thread.clone(), turns.clone()) != Some(turns)
    }

    /// The turns that have a diff, oldest first.
    pub fn turns(&self, thread: &ThreadId) -> &[u64] {
        self.turns.get(thread).map_or(&[], Vec::as_slice)
    }

    /// The latest turn: how far "all turns" reaches.
    pub fn turn_count(&self, thread: &ThreadId) -> u64 {
        self.turns(thread).last().copied().unwrap_or(0)
    }

    pub fn scope(&self, thread: &ThreadId) -> DiffScope {
        self.scopes
            .get(thread)
            .copied()
            .unwrap_or(DiffScope::FullThread)
    }

    pub fn state(&self, thread: &ThreadId) -> Option<&DiffState> {
        self.results.get(&(thread.clone(), self.scope(thread)))
    }

    /// Switches scope; returns the command to load it unless it is already loaded.
    pub fn set_scope(&mut self, thread: &ThreadId, scope: DiffScope) -> Option<Command> {
        self.scopes.insert(thread.clone(), scope);
        match self.results.get(&(thread.clone(), scope)) {
            Some(DiffState::Loaded(_) | DiffState::Loading) => None,
            _ => self.load(thread),
        }
    }

    /// (Re)loads the current scope. Shows what was loaded meanwhile instead of a spinner.
    pub fn load(&mut self, thread: &ThreadId) -> Option<Command> {
        let scope = self.scope(thread);
        let key = (thread.clone(), scope);
        if !matches!(self.results.get(&key), Some(DiffState::Loaded(_))) {
            self.results.insert(key, DiffState::Loading);
        }
        Some(Command::LoadDiff {
            thread_id: thread.clone(),
            scope,
            request: scope.request(self.turn_count(thread)),
        })
    }

    /// The server's answer. `Ok` is the diff text.
    pub fn finish(&mut self, thread: &ThreadId, scope: DiffScope, result: Result<String, String>) {
        let state = match result {
            Ok(text) => DiffState::Loaded(std::sync::Arc::new(parse(&text))),
            Err(message) => DiffState::Failed(message),
        };
        self.results.insert((thread.clone(), scope), state);
    }

    /// Forgets everything about a removed thread.
    pub fn forget(&mut self, thread: &ThreadId) {
        self.turns.remove(thread);
        self.scopes.remove(thread);
        self.results.retain(|(t, _), _| t != thread);
        self.collapsed.retain(|(t, _)| t != thread);
    }

    pub fn is_collapsed(&self, thread: &ThreadId, path: &str) -> bool {
        self.collapsed.contains(&(thread.clone(), path.to_owned()))
    }

    pub fn toggle_collapsed(&mut self, thread: &ThreadId, path: &str) {
        let key = (thread.clone(), path.to_owned());
        if !self.collapsed.remove(&key) {
            self.collapsed.insert(key);
        }
    }

    /// Collapses every file of the current diff, or expands them all when all are collapsed.
    pub fn toggle_all(&mut self, thread: &ThreadId) {
        let Some(DiffState::Loaded(diff)) = self.state(thread) else {
            return;
        };
        let paths: Vec<String> = diff.files.iter().map(|f| f.path.clone()).collect();
        let all = paths.iter().all(|p| self.is_collapsed(thread, p));
        for path in paths {
            let key = (thread.clone(), path);
            if all {
                self.collapsed.remove(&key);
            } else {
                self.collapsed.insert(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,5 +1,6 @@ fn main
 use std::io;
-use std::fs;
+use std::path::Path;
+use std::env;
 
 fn main() {
     println!(\"hi\");
@@ -20,3 +21,3 @@ mod tests
 ctx
-old
+new
\\ No newline at end of file
diff --git a/NOTES.md b/NOTES.md
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/NOTES.md
@@ -0,0 +1,2 @@
+# Notes
+hello
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 4444444..0000000
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old name.rs b/new name.rs
similarity index 100%
rename from old name.rs
rename to new name.rs
diff --git a/logo.png b/logo.png
index 5555555..6666666 100644
Binary files a/logo.png and b/logo.png differ
";

    #[test]
    fn parses_files_with_status_and_counts() {
        let d = parse(DIFF);
        let summary: Vec<_> = d
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status, f.additions, f.deletions))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("src/lib.rs", FileStatus::Modified, 3, 2),
                ("NOTES.md", FileStatus::Added, 2, 0),
                ("gone.txt", FileStatus::Deleted, 0, 1),
                ("new name.rs", FileStatus::Renamed, 0, 0),
                ("logo.png", FileStatus::Binary, 0, 0),
            ]
        );
        assert_eq!(d.files[3].old_path.as_deref(), Some("old name.rs"));
        assert!(!d.truncated);
    }

    #[test]
    fn line_numbers_follow_the_hunk_headers_on_both_sides() {
        let d = parse(DIFF);
        let hunk = &d.files[0].hunks[0];
        assert_eq!(hunk.header, "@@ -1,5 +1,6 @@ fn main");
        let numbers: Vec<_> = hunk
            .lines
            .iter()
            .map(|l| (l.kind, l.old_no, l.new_no))
            .collect();
        assert_eq!(
            numbers,
            vec![
                (LineKind::Context, Some(1), Some(1)),
                (LineKind::Removed, Some(2), None),
                (LineKind::Added, None, Some(2)),
                (LineKind::Added, None, Some(3)),
                (LineKind::Context, Some(3), Some(4)),
                (LineKind::Context, Some(4), Some(5)),
                (LineKind::Context, Some(5), Some(6)),
            ]
        );
        assert_eq!(hunk.lines[1].text, "use std::fs;");
        // The empty context line (just a space) keeps an empty text.
        assert_eq!(hunk.lines[4].text, "");
        // The second hunk restarts numbering and keeps the no-newline marker.
        let second = &d.files[0].hunks[1];
        assert_eq!(second.lines[1].old_no, Some(21));
        assert_eq!(second.lines[2].new_no, Some(22));
        assert_eq!(second.lines[3].kind, LineKind::Marker);
    }

    #[test]
    fn truncated_diffs_are_flagged_and_still_parse() {
        let cut =
            format!("diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-x\n+y{TRUNCATED_MARKER}");
        let d = parse(&cut);
        assert!(d.truncated);
        assert_eq!((d.files[0].additions, d.files[0].deletions), (1, 1));
    }

    #[test]
    fn quoted_paths_are_decoded() {
        let d = parse(
            "diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\n--- \"a/caf\\303\\251.txt\"\n+++ \"b/caf\\303\\251.txt\"\n@@ -1 +1 @@\n-a\n+b\n",
        );
        assert_eq!(d.files[0].path, "café.txt");
    }

    #[test]
    fn the_panel_loads_the_current_scope_once_and_keeps_results_per_scope() {
        let t = ThreadId::new("t1");
        let mut panel = DiffPanelState::default();
        panel.set_turns(&t, vec![1, 2, 3]);
        let Some(Command::LoadDiff { scope, request, .. }) = panel.load(&t) else {
            panic!("expected a load");
        };
        assert_eq!(
            (scope, request),
            (DiffScope::FullThread, DiffRequest::Full { to: 3 })
        );
        assert_eq!(panel.state(&t), Some(&DiffState::Loading));

        panel.finish(&t, DiffScope::FullThread, Ok(DIFF.to_owned()));
        let Some(DiffState::Loaded(d)) = panel.state(&t) else {
            panic!()
        };
        assert_eq!(d.files.len(), 5);

        // A turn is a separate request; going back to the full diff reuses the loaded one.
        assert_eq!(
            panel.set_scope(&t, DiffScope::Turn(2)),
            Some(Command::LoadDiff {
                thread_id: t.clone(),
                scope: DiffScope::Turn(2),
                request: DiffRequest::Turn { n: 2 }
            })
        );
        assert_eq!(panel.set_scope(&t, DiffScope::FullThread), None);
        // A reload keeps showing the old diff while it refreshes.
        assert!(panel.load(&t).is_some());
        assert!(matches!(panel.state(&t), Some(DiffState::Loaded(_))));
    }

    #[test]
    fn failures_are_kept_until_a_retry_and_turn_counts_report_changes() {
        let t = ThreadId::new("t1");
        let mut panel = DiffPanelState::default();
        panel.load(&t);
        panel.finish(&t, DiffScope::FullThread, Err("no such method".into()));
        assert_eq!(
            panel.state(&t),
            Some(&DiffState::Failed("no such method".into()))
        );
        panel.load(&t);
        assert_eq!(
            panel.state(&t),
            Some(&DiffState::Loading),
            "a retry shows loading"
        );
        assert!(panel.set_turns(&t, vec![1, 2]));
        assert!(!panel.set_turns(&t, vec![1, 2]));
        assert!(panel.set_turns(&t, vec![1, 3]));
        // After a rewind the turns have gaps; "all turns" reaches the latest ordinal.
        assert_eq!(panel.turn_count(&t), 3);
        assert_eq!(panel.turns(&t), [1, 3]);
    }

    #[test]
    fn files_collapse_individually_and_all_at_once() {
        let t = ThreadId::new("t1");
        let mut panel = DiffPanelState::default();
        panel.load(&t);
        panel.finish(&t, DiffScope::FullThread, Ok(DIFF.to_owned()));
        panel.toggle_collapsed(&t, "NOTES.md");
        assert!(panel.is_collapsed(&t, "NOTES.md"));
        assert!(!panel.is_collapsed(&t, "src/lib.rs"));
        // Not all collapsed yet: collapse everything, then expand everything.
        panel.toggle_all(&t);
        assert!(panel.is_collapsed(&t, "src/lib.rs"));
        panel.toggle_all(&t);
        assert!(!panel.is_collapsed(&t, "NOTES.md"));
        panel.forget(&t);
        assert_eq!(panel.state(&t), None);
    }

    #[test]
    fn empty_input_has_no_files() {
        assert_eq!(parse(""), ParsedDiff::default());
    }

    #[test]
    fn flattening_lists_headers_then_hunks_and_lines_unless_collapsed() {
        let d = parse(DIFF);
        let rows = flatten(&d.files, &|path| path == "src/lib.rs");
        assert_eq!(
            rows[0],
            DiffRow::File {
                index: 0,
                collapsed: true
            }
        );
        // Collapsed: straight to the next file.
        assert_eq!(
            rows[1],
            DiffRow::File {
                index: 1,
                collapsed: false
            }
        );
        assert_eq!(rows[2], DiffRow::Hunk { file: 1, hunk: 0 });
        assert_eq!(
            rows[3],
            DiffRow::Line {
                file: 1,
                hunk: 0,
                line: 0
            }
        );

        let open = flatten(&d.files, &|_| false);
        let lines = open
            .iter()
            .filter(|r| matches!(r, DiffRow::Line { .. }))
            .count();
        assert_eq!(lines, 7 + 4 + 2 + 1);
        // Files with no hunks get a note row (rename-only, binary).
        assert_eq!(
            open.iter()
                .filter(|r| matches!(r, DiffRow::Note { .. }))
                .count(),
            2
        );
    }
}

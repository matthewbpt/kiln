//! Lines selected in the changes view, and the comment they become (spec:
//! `docs/reference/selection-quotes.md`). A line is named by its place among its file's lines in
//! the diff, as T3's `startIndex` and `endIndex` are.

use std::ops::RangeInclusive;

use kiln_protocol::composer_context::review_comment::{ExcerptLine, LineChange, ReviewComment};

use super::diff::{DiffLine, DiffRow, DiffScope, FileDiff, Hunk, LineKind, ParsedDiff};

/// Lines of one file, from where the selection began to where it is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineSelection {
    pub file: usize,
    pub anchor: usize,
    pub head: usize,
}

/// `@@ -a,b +c,d @@`: where each side's first line is. A side with no lines names the one before.
fn hunk_positions(header: &str) -> (u32, u32) {
    let side = |range: Option<&str>| {
        let mut parts = range.unwrap_or_default().split(',');
        let start: u32 = parts.next().and_then(|n| n.parse().ok()).unwrap_or(1);
        if parts.next() == Some("0") {
            start + 1
        } else {
            start
        }
    };
    let mut words = header.split(' ').skip(1);
    let old = side(words.next().and_then(|r| r.strip_prefix('-')));
    let new = side(words.next().and_then(|r| r.strip_prefix('+')));
    (old, new)
}

fn change(line: &DiffLine) -> Option<LineChange> {
    match line.kind {
        LineKind::Context => Some(LineChange::Context),
        LineKind::Added => Some(LineChange::Added),
        LineKind::Removed => Some(LineChange::Removed),
        LineKind::Marker => None,
    }
}

fn hunk_lines(hunk: &Hunk) -> impl Iterator<Item = ExcerptLine> + '_ {
    let (mut old, mut new) = hunk_positions(&hunk.header);
    hunk.lines.iter().filter_map(move |line| {
        let change = change(line)?;
        let at = ExcerptLine {
            change,
            old,
            new,
            content: line.text.clone(),
        };
        old += u32::from(change != LineChange::Added);
        new += u32::from(change != LineChange::Removed);
        Some(at)
    })
}

/// The place of a hunk's line among its file's lines. `None` for "\ No newline at end of file".
pub fn line_index(file: &FileDiff, hunk: usize, line: usize) -> Option<usize> {
    let lines = |lines: &[DiffLine]| lines.iter().filter(|l| change(l).is_some()).count();
    let within = &file.hunks.get(hunk)?.lines;
    change(within.get(line)?)?;
    let before: usize = file.hunks[..hunk].iter().map(|h| lines(&h.lines)).sum();
    Some(before + lines(&within[..line]))
}

/// What a diff's comments call it: T3's section id and title.
fn section(scope: DiffScope) -> (String, String) {
    match scope {
        DiffScope::FullThread => ("all-turns".to_owned(), "All turns".to_owned()),
        DiffScope::Turn(n) => (format!("turn:{n}"), format!("Turn {n}")),
    }
}

impl LineSelection {
    pub fn at(file: usize, line: usize) -> Self {
        Self {
            file,
            anchor: line,
            head: line,
        }
    }

    pub fn range(&self) -> RangeInclusive<usize> {
        self.anchor.min(self.head)..=self.anchor.max(self.head)
    }

    pub fn contains(&self, file: usize, line: usize) -> bool {
        self.file == file && self.range().contains(&line)
    }

    /// The same selection reaching to `line`; one in another file starts over there.
    pub fn extended_to(self, file: usize, line: usize) -> Self {
        if self.file == file {
            Self { head: line, ..self }
        } else {
            Self::at(file, line)
        }
    }

    /// The lines as they are in `diff` now, as a comment with nothing said yet.
    pub fn comment(&self, id: &str, scope: DiffScope, diff: &ParsedDiff) -> Option<ReviewComment> {
        let file = diff.files.get(self.file)?;
        let lines: Vec<ExcerptLine> = file.hunks.iter().flat_map(hunk_lines).collect();
        let (section_id, title) = section(scope);
        ReviewComment::on_lines(
            id,
            (&section_id, &title),
            &file.path,
            &lines,
            self.range(),
            "",
        )
    }
}

/// The arrow keys: the selection one line on (`1`) or back (`-1`) among the lines shown, and its
/// row. From no selection, the first line. `extend` (Shift) moves its end only, within its file.
pub fn step(
    rows: &[DiffRow],
    diff: &ParsedDiff,
    selection: Option<LineSelection>,
    delta: isize,
    extend: bool,
) -> Option<(LineSelection, usize)> {
    let lines: Vec<(usize, usize, usize)> = rows
        .iter()
        .enumerate()
        .filter_map(|(row, kind)| match *kind {
            DiffRow::Line { file, hunk, line } => {
                Some((row, file, line_index(&diff.files[file], hunk, line)?))
            }
            _ => None,
        })
        .collect();
    let current = selection.and_then(|s| {
        let at = lines
            .iter()
            .position(|&(_, file, line)| (file, line) == (s.file, s.head))?;
        Some((s, at))
    });
    let Some((selection, at)) = current else {
        let &(row, file, line) = lines.first()?;
        return Some((LineSelection::at(file, line), row));
    };
    let to = at.saturating_add_signed(delta).min(lines.len() - 1);
    let (row, file, line) = lines[to];
    if !extend {
        return Some((LineSelection::at(file, line), row));
    }
    if file != selection.file {
        return Some((selection, lines[at].0));
    }
    Some((selection.extended_to(file, line), row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::diff::{flatten, parse};

    const DIFF: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,2 @@ fn main
 use std::io;
-use std::fs;
+use std::env;
\\ No newline at end of file
@@ -20,2 +20,1 @@
 ctx
-old
diff --git a/NOTES.md b/NOTES.md
new file mode 100644
--- /dev/null
+++ b/NOTES.md
@@ -0,0 +1,2 @@
+# Notes
+hello
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
";

    fn comment(file: usize, anchor: usize, head: usize) -> ReviewComment {
        LineSelection { file, anchor, head }
            .comment("id", DiffScope::Turn(2), &parse(DIFF))
            .unwrap()
    }

    #[test]
    fn a_selection_is_captured_with_its_side_file_and_numbers() {
        let made = comment(0, 1, 1);
        assert_eq!(made.label, "lib.rs L2 (before)");
        assert_eq!(made.diff, "@@ -2,1 +1,0 @@\n-use std::fs;");
        assert_eq!(
            (&*made.section_id, &*made.section_title),
            ("turn:2", "Turn 2")
        );
        // Across hunks; the no-newline marker is not a line.
        let made = comment(0, 4, 2);
        assert_eq!((made.start_index, made.end_index), (2, 4));
        assert_eq!(
            made.diff,
            "@@ -2,0 +2,1 @@\n+use std::env;\n@@ -20,2 +20,1 @@\n ctx\n-old"
        );
        // A new file and a deleted one, as T3 prints them.
        assert_eq!(comment(1, 0, 1).diff, "@@ -0,0 +1,2 @@\n+# Notes\n+hello");
        assert_eq!(comment(1, 0, 1).label, "NOTES.md L1 to L2");
        assert_eq!(comment(2, 0, 0).diff, "@@ -1,1 +0,0 @@\n-bye");
        assert_eq!(comment(2, 0, 0).file_path, "gone.txt");
    }

    #[test]
    fn a_line_that_is_gone_makes_no_comment() {
        let gone = LineSelection::at(2, 1);
        assert_eq!(
            gone.comment("id", DiffScope::FullThread, &parse(DIFF)),
            None
        );
        let gone = LineSelection::at(3, 0);
        assert_eq!(
            gone.comment("id", DiffScope::FullThread, &parse(DIFF)),
            None
        );
    }

    #[test]
    fn arrows_walk_the_lines_shown_and_shift_stays_in_the_file() {
        let diff = parse(DIFF);
        let rows = flatten(&diff.files, &|path| path == "NOTES.md");
        let go = |from, delta, extend| step(&rows, &diff, from, delta, extend).unwrap();
        let (first, row) = go(None, 1, false);
        assert_eq!((first, row), (LineSelection::at(0, 0), 2));
        assert_eq!(go(Some(first), -1, false).0, first);
        let (two, _) = go(Some(first), 1, true);
        assert_eq!(two.range(), 0..=1);
        // Past the marker and the next hunk's header.
        let last = LineSelection::at(0, 2);
        let (next, row) = go(Some(last), 1, false);
        assert_eq!((next, row), (LineSelection::at(0, 3), 7));
        // Over the collapsed file, but never extending into another one.
        let end = LineSelection::at(0, 4);
        assert_eq!(go(Some(end), 1, false).0, LineSelection::at(2, 0));
        assert_eq!(go(Some(end), 1, true), (end, 8));
    }

    #[test]
    fn a_change_of_line_endings_can_be_told_from_the_excerpt() {
        let diff = parse(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@ top\r\n-foo\r\n+foo\n",
        );
        assert_eq!(diff.files[0].hunks[0].header, "@@ -1 +1 @@ top");
        let lines = LineSelection::at(0, 0).extended_to(0, 1);
        let made = lines.comment("id", DiffScope::FullThread, &diff).unwrap();
        assert_eq!(made.diff, "@@ -1,1 +1,1 @@\n-foo\r\n+foo");
    }
}

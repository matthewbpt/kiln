//! A comment on lines of a diff: T3's `review-comment` record, the excerpt and range label it
//! holds (`packages/shared/src/diffExcerpt.ts`, `apps/web/src/reviewCommentContext.ts`), and its
//! chip's label (`apps/web/src/lib/composerContextRecords.ts`).

use std::ops::RangeInclusive;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::{clamp_text, kind_scoped_id, reference, sanitize_label, utf16_len, valid_record};

pub(super) const KIND: &str = "review-comment";
/// The contract's limits on a record's `text` and `diff`, in UTF-16 code units.
const TEXT_MAX_UTF16: usize = 16_000;
const DIFF_MAX_UTF16: usize = 32_000;
const SHORT_STRING_MAX_UTF16: usize = 2_048;
const FENCE_LANGUAGE_MAX_UTF16: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineChange {
    Context,
    Added,
    Removed,
}

impl LineChange {
    fn marker(self) -> &'static str {
        match self {
            Self::Context => " ",
            Self::Added => "+",
            Self::Removed => "-",
        }
    }
}

/// One line of a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExcerptLine {
    pub change: LineChange,
    /// Where the line sits in the old and the new file. On the side it is not in, the line that
    /// would come next there.
    pub old: u32,
    pub new: u32,
    pub content: String,
}

impl ExcerptLine {
    fn in_old(&self) -> bool {
        self.change != LineChange::Added
    }

    fn in_new(&self) -> bool {
        self.change != LineChange::Removed
    }

    /// Its number in the new file, or in the old one for a removed line.
    fn number(&self) -> u32 {
        if self.in_new() { self.new } else { self.old }
    }
}

/// The lines as a unified diff. They can span hunks, so each run of consecutive lines gets a
/// header of its own and keeps its line numbers.
fn format_excerpt(lines: &[ExcerptLine]) -> String {
    let follows = |a: &ExcerptLine, b: &ExcerptLine| {
        b.old == a.old + u32::from(a.in_old()) && b.new == a.new + u32::from(a.in_new())
    };
    // A side with no lines names the line before the change, as unified diffs do.
    let range = |position: u32, count: usize| {
        let start = if count == 0 {
            position.saturating_sub(1)
        } else {
            position
        };
        format!("{start},{count}")
    };
    let mut out = Vec::new();
    for run in lines.chunk_by(follows) {
        out.push(format!(
            "@@ -{} +{} @@",
            range(run[0].old, run.iter().filter(|l| l.in_old()).count()),
            range(run[0].new, run.iter().filter(|l| l.in_new()).count()),
        ));
        out.extend(
            run.iter()
                .map(|l| format!("{}{}", l.change.marker(), l.content)),
        );
    }
    out.join("\n")
}

/// "12", "+12 to +15" (all added), "-3" (removed), or a count when the numbers run backwards.
fn format_range(lines: &[ExcerptLine]) -> String {
    let (first, last) = (&lines[0], &lines[lines.len() - 1]);
    let (start, end) = (first.number(), last.number());
    if start > end {
        return format!("{} lines", lines.len());
    }
    let marker = if lines.iter().all(|l| l.change == first.change) {
        first.change.marker().trim()
    } else {
        ""
    };
    if start == end {
        format!("{marker}{start}")
    } else {
        format!("{marker}{start} to {marker}{end}")
    }
}

static DIFF_RANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([+-]?)([0-9]+)(?: to ([+-]?)([0-9]+))?$").unwrap());

static PULL_REQUEST_SECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^pull-request:([0-9]+)$").unwrap());

/// "app.ts L3 to L4", or "app.ts L3 (before)" for removed lines. A comment from a pull request
/// starts with its number: "#42 app.ts L3" (`reviewCommentContextLabel`).
pub(super) fn chip_label(section_id: &str, file_path: &str, range_label: &str) -> String {
    let file = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    let range = DIFF_RANGE
        .captures(range_label)
        .filter(|c| c.get(3).is_none_or(|end| end.as_str() == &c[1]))
        .map_or_else(
            || range_label.to_owned(),
            |c| {
                let end = c
                    .get(4)
                    .map(|end| format!(" to L{}", end.as_str()))
                    .unwrap_or_default();
                let before = if &c[1] == "-" { " (before)" } else { "" };
                format!("L{}{end}{before}", &c[2])
            },
        );
    let pull_request = PULL_REQUEST_SECTION
        .captures(section_id)
        .map(|c| format!("#{} ", &c[1]))
        .unwrap_or_default();
    sanitize_label(&format!("{pull_request}{file} {range}"), KIND)
}

/// The language a file is quoted in, by its name (`inferReviewCommentFenceLanguage`).
pub(super) fn fence_language(path: &str) -> String {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_lowercase();
    let language = match name.rsplit_once('.') {
        Some((_, extension)) if !extension.is_empty() => extension,
        _ => "text",
    };
    // T3 has no such check, and a server refuses the whole message for a longer one.
    if utf16_len(language) > FENCE_LANGUAGE_MAX_UTF16 {
        return "text".to_owned();
    }
    language.to_owned()
}

/// A person's comment on lines of a diff, with the lines as they were.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewComment {
    /// The record's `contextId`, which the link in the message text names.
    pub context_id: String,
    /// The file and lines, as the chip shows them.
    pub label: String,
    /// Which diff it is about.
    pub section_id: String,
    pub section_title: String,
    pub file_path: String,
    /// The lines' places among the file's lines in that diff, from 0.
    pub start_index: u64,
    pub end_index: u64,
    pub range_label: String,
    /// The comment.
    pub text: String,
    /// The lines, as a unified diff without file headers.
    pub diff: String,
    /// `None` reads as "diff"; T3 quotes files with their language here.
    pub fence_language: Option<String>,
    /// The pull request it stands for, when it is one rather than a comment.
    pub pull_request: Option<Value>,
}

impl ReviewComment {
    /// A comment on `range` of `lines` (one file's lines in a diff). `producer_id` (a UUID, say)
    /// names it in its draft; `section` is the id and title of the diff. `None` when the file
    /// has no such lines.
    pub fn on_lines(
        producer_id: &str,
        section: (&str, &str),
        file_path: &str,
        lines: &[ExcerptLine],
        range: RangeInclusive<usize>,
        text: &str,
    ) -> Option<Self> {
        let (start, end) = (*range.start(), *range.end());
        let lines = lines.get(range).filter(|lines| !lines.is_empty())?;
        let range_label = format_range(lines);
        Some(
            Self {
                context_id: kind_scoped_id(KIND, producer_id),
                label: chip_label(section.0, file_path, &range_label),
                section_id: section.0.to_owned(),
                section_title: section.1.to_owned(),
                file_path: file_path.to_owned(),
                start_index: start as u64,
                end_index: end as u64,
                range_label,
                text: String::new(),
                diff: clamp_text(&format_excerpt(lines), DIFF_MAX_UTF16),
                fence_language: Some("diff".to_owned()),
                pull_request: None,
            }
            .with_text(text),
        )
    }

    /// The same lines with another comment, cut to the contract's limit.
    pub fn with_text(self, text: &str) -> Self {
        Self {
            text: clamp_text(text.trim(), TEXT_MAX_UTF16),
            ..self
        }
    }

    /// The comment a valid review-comment record holds.
    pub fn from_record(record: &Value) -> Option<Self> {
        let valid = valid_record(record).filter(|r| r["kind"] == KIND)?;
        let text = |key: &str| valid[key].as_str().unwrap_or_default().to_owned();
        Some(Self {
            context_id: text("contextId"),
            label: text("label"),
            section_id: text("sectionId"),
            section_title: text("sectionTitle"),
            file_path: text("filePath"),
            start_index: valid["startIndex"].as_u64()?,
            end_index: valid["endIndex"].as_u64()?,
            range_label: text("rangeLabel"),
            text: text("text"),
            diff: text("diff"),
            fence_language: valid
                .contains_key("fenceLanguage")
                .then(|| text("fenceLanguage")),
            pull_request: valid.get("pullRequest").cloned(),
        })
    }

    /// The link a message carries in its text.
    pub fn reference(&self) -> String {
        reference(KIND, &self.context_id, &self.label)
    }

    pub fn record(&self) -> Value {
        let mut record = json!({
            "version": 1,
            "contextId": self.context_id,
            "kind": KIND,
            "label": self.label,
            "sectionId": self.section_id,
            "sectionTitle": self.section_title,
            "filePath": self.file_path,
            "startIndex": self.start_index,
            "endIndex": self.end_index,
            "rangeLabel": self.range_label,
            "text": self.text,
            "diff": self.diff,
        });
        if let Some(language) = &self.fence_language {
            record["fenceLanguage"] = json!(language);
        }
        if let Some(pull_request) = &self.pull_request {
            record["pullRequest"] = pull_request.clone();
        }
        record
    }
}

/// Whether a record's own fields are within the contract (`ReviewCommentContextRecord`).
pub(super) fn valid_fields(record: &Map<String, Value>) -> bool {
    let string = |value: Option<&Value>, max: usize| {
        value
            .and_then(Value::as_str)
            .is_some_and(|s| utf16_len(s) <= max)
    };
    let field = |key: &str, max: usize| string(record.get(key), max);
    let filled = |key: &str, max: usize| field(key, max) && record[key] != "";
    let index = |key: &str| record.get(key).and_then(Value::as_u64);
    let pull_request = |value: &Value| {
        value["number"].as_u64().is_some_and(|n| n > 0)
            && ["title", "url", "headBranch", "baseBranch"]
                .iter()
                .all(|key| string(value.get(key), SHORT_STRING_MAX_UTF16))
            && matches!(value["state"].as_str(), Some("open" | "closed" | "merged"))
            && value["isDraft"].is_boolean()
    };
    filled("sectionId", 255)
        && field("sectionTitle", SHORT_STRING_MAX_UTF16)
        && filled("filePath", SHORT_STRING_MAX_UTF16)
        && matches!((index("startIndex"), index("endIndex")), (Some(a), Some(b)) if b >= a)
        && field("rangeLabel", SHORT_STRING_MAX_UTF16)
        && field("text", TEXT_MAX_UTF16)
        && field("diff", DIFF_MAX_UTF16)
        && (!record.contains_key("fenceLanguage")
            || field("fenceLanguage", FENCE_LANGUAGE_MAX_UTF16))
        && record.get("pullRequest").is_none_or(pull_request)
}

/// The record as the agent reads it.
pub(super) fn payload(record: &Map<String, Value>) -> String {
    let text = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default();
    let number = |key: &str| record.get(key).and_then(Value::as_u64).unwrap_or_default();
    let mut out = format!(
        "file: {}\nrange: {} ({}-{})\nsection: {}",
        text("filePath"),
        text("rangeLabel"),
        number("startIndex"),
        number("endIndex"),
        text("sectionTitle")
    );
    let mut block = |name: &str, body: &str| {
        out.push_str(&format!("\n{name}:"));
        for line in body.split('\n') {
            out.push_str(&format!("\n  {line}"));
        }
    };
    let comment = text("text").trim();
    if !comment.is_empty() {
        block("comment", comment);
    }
    if !text("diff").trim().is_empty() {
        let language = record
            .get("fenceLanguage")
            .and_then(Value::as_str)
            .unwrap_or("diff");
        block(language, text("diff").trim_end_matches('\n'));
    }
    out
}

#[cfg(test)]
mod tests;

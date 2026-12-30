//! The texts that wake the agent (`pullRequestWatchMessage`, `pullRequestWatchEndMessage`,
//! `combinePullRequestWatchWakes`, the reactor's give-up texts), and the remark snippets in them.

use std::sync::LazyLock;

use kiln_protocol::orchestration::{Notification, NotificationOutcome};
use serde_json::json;

use super::{Change, Check, CheckStatus, Report, WAKE_LIMIT};

const LISTED_ITEMS: usize = 10;
const SNIPPET_LENGTH: usize = 200;
// `told.rs` reads these back.
pub(super) const CHECKS_FAILED: &str = "- Checks failed";
pub(super) const CHECKS_FINISHED: &str = "- Every check has finished";
/// Begins the line of one check or comment.
pub(super) const ITEM: &str = "  - ";
/// How many failed reads in a row end a watch (`READ_FAILURE_LIMIT`).
pub const READ_FAILURE_LIMIT: u32 = 8;

/// A message that wakes the agent, and the notification it carries.
#[derive(Clone, Debug, PartialEq)]
pub struct Wake {
    pub text: String,
    pub notification: Notification,
}

fn monitor(outcome: NotificationOutcome, summary: String) -> Notification {
    Notification {
        source: json!({"kind": "monitor"}),
        outcome,
        summary,
        detail: None,
    }
}

// GitHub renders these, so in a remark's prose they are presentation, not what the reviewer said.
// Lowercase only: `Promise<T>` is a type argument.
const TAG_NAMES: &str = "a|abbr|b|blockquote|br|caption|cite|code|dd|del|details|div|dl|dt|em|h[1-6]|hr|i|img|ins|kbd|li|mark|ol|p|picture|pre|q|s|samp|small|source|span|strike|strong|sub|summary|sup|table|tbody|td|tfoot|th|thead|tr|tt|ul|var";

// A code span comes first so its tags stay literal; it cannot cross a blank line. A tag stops at
// the next `<`, which keeps unclosed openers from rescanning the rest of the body.
static PROSE_MARKUP: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(&format!(
        "(?<!`)(?<ticks>`+)(?!`)(?:(?!\\n[ \\t\\r]*\\n)[\\s\\S])*?(?<!`)\\k<ticks>(?!`)|<(?<closing>/?)(?<name>{TAG_NAMES})(?=[\\s/>])(?:[^<>\"']|\"[^\"]*\"|'[^']*')*>"
    ))
    .expect("valid pattern")
});

fn without_tags(prose: &str) -> String {
    use std::collections::HashMap;
    // An opener glued to an identifier is a type argument (`Vec<code>`); it and its closer stay.
    let mut kept: HashMap<String, usize> = HashMap::new();
    let mut text = String::new();
    let mut from = 0;
    for found in PROSE_MARKUP.captures_iter(prose) {
        let Ok(found) = found else { break };
        let Some(name) = found.name("name") else {
            continue;
        };
        let whole = found.get(0).expect("whole match");
        let name = name.as_str().to_owned();
        let held = kept.get(&name).copied().unwrap_or(0);
        if found.name("closing").is_some_and(|c| c.as_str() == "/") {
            if held > 0 {
                kept.insert(name, held - 1);
                continue;
            }
        } else if prose[..whole.start()]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            kept.insert(name, held + 1);
            continue;
        }
        text.push_str(&prose[from..whole.start()]);
        text.push(' ');
        from = whole.end();
    }
    text.push_str(&prose[from..]);
    text
}

static FENCE_CLOSER: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^ {0,3}(`{3,}|~{3,})[ \t]*\r?$").expect("valid"));
static FENCE_OPENER: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^ {0,3}(`{3,}|~{3,})([\s\S]*)$").expect("valid"));
static INDENTED: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^(?: {4}| {0,3}\t)\s*\S").expect("valid"));
static HTML_COMMENT: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"<!--[\s\S]*?-->").expect("valid"));
static WHITESPACE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\s+").expect("valid"));

/// Drops HTML tags from Markdown prose. Fenced and indented code blocks pass through untouched.
fn without_markup(body: &str) -> String {
    let mut parts: Vec<String> = vec![];
    let mut prose: Vec<&str> = vec![];
    let mut fence: Option<String> = None;
    let mut after_text = false;
    let flush = |prose: &mut Vec<&str>, parts: &mut Vec<String>| {
        if !prose.is_empty() {
            parts.push(without_tags(&prose.join("\n")));
        }
        prose.clear();
    };
    for line in body.split('\n') {
        if let Some(open) = &fence {
            if let Some(closer) = FENCE_CLOSER.captures(line).and_then(|c| c.get(1))
                && closer.as_str().chars().next() == open.chars().next()
                && closer.as_str().len() >= open.len()
            {
                fence = None;
            }
            flush(&mut prose, &mut parts);
            parts.push(line.to_owned());
            after_text = false;
            continue;
        }
        let opener = FENCE_OPENER.captures(line);
        let opens = opener.as_ref().and_then(|c| {
            let marker = c.get(1)?.as_str();
            let rest = c.get(2).map_or("", |r| r.as_str());
            (!(marker.starts_with('`') && rest.contains('`'))).then(|| marker.to_owned())
        });
        if let Some(marker) = opens {
            fence = Some(marker);
            flush(&mut prose, &mut parts);
            parts.push(line.to_owned());
            after_text = false;
        } else if !after_text && INDENTED.is_match(line) {
            // Indented code needs a blank line before it; after text the indent is a continuation.
            flush(&mut prose, &mut parts);
            parts.push(line.to_owned());
            after_text = false;
        } else {
            prose.push(line);
            after_text = !line.trim().is_empty();
        }
    }
    flush(&mut prose, &mut parts);
    parts.join("\n")
}

/// The remark's text on one line, cut to 200 UTF-16 units as T3 counts them, never inside a
/// character.
fn snippet(body: &str) -> String {
    let uncommented = HTML_COMMENT.replace_all(body, " ");
    let text = WHITESPACE
        .replace_all(&without_markup(&uncommented), " ")
        .trim()
        .to_owned();
    if text.encode_utf16().count() <= SNIPPET_LENGTH {
        return text;
    }
    let mut units = 0;
    let mut cut = String::new();
    for c in text.chars() {
        units += c.len_utf16();
        if units > SNIPPET_LENGTH - 3 {
            break;
        }
        cut.push(c);
    }
    cut.push_str("...");
    cut
}

fn listed<T>(items: &[T], line: impl Fn(&T) -> String) -> Vec<String> {
    let mut lines: Vec<String> = items.iter().take(LISTED_ITEMS).map(line).collect();
    if items.len() > LISTED_ITEMS {
        lines.push(format!("{ITEM}and {} more", items.len() - LISTED_ITEMS));
    }
    lines
}

pub(super) fn url_suffix(url: &Option<String>) -> String {
    match url.as_deref() {
        Some(url) if !url.is_empty() => format!(" {url}"),
        _ => String::new(),
    }
}

pub(super) fn failed_check_line(check: &Check) -> String {
    let status = if check.status == CheckStatus::Failure {
        String::new()
    } else {
        format!(" ({})", check.status.as_str())
    };
    format!("{ITEM}{}{status}{}", check.name, url_suffix(&check.url))
}

pub(super) fn remarks_heading(count: usize) -> String {
    let noun = if count == 1 { "comment" } else { "comments" };
    format!("- {count} new {noun}:")
}

/// The first line of the news on one pull request.
pub(super) fn update_header(number: u64, url: &str) -> String {
    format!("Update on pull request #{number} ({url}), which T3 Code is watching for you:")
}

/// ` on abc1234`, or nothing for a commit that isn't known.
pub(super) fn on_commit(head_sha: Option<&str>) -> String {
    head_sha
        .map(|sha| format!(" on {}", sha.chars().take(7).collect::<String>()))
        .unwrap_or_default()
}

fn change_lines(change: &Change, base_branch: &str, commit: &str) -> Vec<String> {
    match change {
        Change::ChecksFailed(failed) => std::iter::once(format!("{CHECKS_FAILED}{commit}:"))
            .chain(listed(failed, failed_check_line))
            .collect(),
        Change::ChecksFinished { passed, failing } => std::iter::once(format!(
            "{CHECKS_FINISHED}{commit}: {passed} passed, {} still failing:",
            failing.len()
        ))
        .chain(listed(failing, failed_check_line))
        .collect(),
        Change::ChecksAwaitingApproval(checks) => std::iter::once(format!(
            "- Checks are waiting for approval or action from a maintainer{commit}:"
        ))
        .chain(listed(checks, |c| {
            format!("{ITEM}{}{}", c.name, url_suffix(&c.url))
        }))
        .collect(),
        Change::ChecksPassed { count, required } => vec![format!(
            "- All {count} {}{} passed{commit}.",
            if *required { "required " } else { "" },
            if *count == 1 { "check" } else { "checks" }
        )],
        Change::Remarks(remarks) => std::iter::once(remarks_heading(remarks.len()))
            .chain(listed(remarks, |remark| {
                let place = remark
                    .path
                    .as_ref()
                    .map(|path| format!(" on {path}"))
                    .unwrap_or_default();
                let body = snippet(&remark.body);
                let said = if body.is_empty() {
                    remark
                        .review_state
                        .clone()
                        .unwrap_or_else(|| "reviewed".into())
                } else {
                    format!("\"{body}\"")
                };
                format!(
                    "{ITEM}{}{place}: {said}{}",
                    remark.author.as_deref().unwrap_or("someone"),
                    url_suffix(&remark.url)
                )
            }))
            .collect(),
        Change::NoChecks { minutes } => vec![format!(
            "- No checks have reported{commit} after {minutes} minutes. None may be configured to run on this change."
        )],
        Change::NeedsRebase => vec![format!(
            "- The branch requires a rebase onto {base_branch}."
        )],
        Change::Conflicting => vec![format!("- The branch now conflicts with {base_branch}.")],
        Change::MergeQueueRemoved { reason } => vec![format!(
            "- It was removed from the merge queue without merging{}.",
            reason
                .as_ref()
                .map(|reason| format!(": {reason}"))
                .unwrap_or_default()
        )],
    }
}

fn summary_of(change: &Change) -> &'static str {
    match change {
        Change::ChecksFailed(_) => "checks failed",
        Change::ChecksPassed { .. } => "checks passed",
        Change::ChecksFinished { .. } => "checks finished",
        Change::ChecksAwaitingApproval(_) => "checks await approval",
        Change::Remarks(_) => "new comments",
        Change::NoChecks { .. } => "no checks reported",
        Change::Conflicting => "merge conflict",
        Change::NeedsRebase => "rebase required",
        Change::MergeQueueRemoved { .. } => "removed from merge queue",
    }
}

const WATCHING_CLOSING: &str = "Look into each item and act on it as your task requires. This PR stays linked and watched, so do not link, watch, or list it again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first so the thread returns to their inbox.";
const WATCHING_CLOSING_PLURAL: &str = "Look into each item and act on it as your task requires. Each PR T3 Code still watches stays linked and watched, so do not link, watch, or list them again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request for each first so the thread returns to their inbox.";

/// `pullRequestWatchMessage`: the wake for the news in `report`.
pub fn watch_message(
    number: u64,
    url: &str,
    base_branch: &str,
    head_sha: Option<&str>,
    report: &Report,
) -> Wake {
    let commit = on_commit(head_sha);
    let mut lines = vec![update_header(number, url)];
    for change in &report.changes {
        lines.extend(change_lines(change, base_branch, &commit));
    }
    lines.push(String::new());
    lines.push(if report.exhausted {
        format!(
            "T3 Code stopped watching after {WAKE_LIMIT} comment-only updates in a row. Call watch_pull_request to watch it again."
        )
    } else {
        WATCHING_CLOSING.to_owned()
    });
    let failed = report.changes.iter().any(|change| {
        matches!(
            change,
            Change::ChecksFailed(_)
                | Change::ChecksFinished { .. }
                | Change::Conflicting
                | Change::NeedsRebase
                | Change::MergeQueueRemoved { .. }
        )
    });
    let mut summary: Vec<&str> = report.changes.iter().map(summary_of).collect();
    if report.exhausted {
        summary.push("stopped watching");
    }
    let outcome = if failed {
        NotificationOutcome::Failed
    } else if report
        .changes
        .iter()
        .all(|c| matches!(c, Change::ChecksPassed { .. }))
    {
        NotificationOutcome::Completed
    } else {
        NotificationOutcome::Updated
    };
    Wake {
        text: lines.join("\n"),
        notification: monitor(outcome, format!("#{number}: {}", summary.join(", "))),
    }
}

/// `pullRequestWatchEndMessage`: the pull request merged or closed, so the watch ended.
pub fn end_message(
    number: u64,
    url: &str,
    merged: bool,
    base_branch: &str,
    merge_commit_sha: Option<&str>,
    merged_by: Option<&str>,
) -> Wake {
    let how = if merged {
        format!(
            "was merged into {base_branch}{}{}",
            merged_by.map(|by| format!(" by {by}")).unwrap_or_default(),
            merge_commit_sha
                .map(|sha| format!(" as {}", sha.chars().take(7).collect::<String>()))
                .unwrap_or_default()
        )
    } else {
        "was closed without merging".to_owned()
    };
    let mut text = format!("Pull request #{number} ({url}) {how}, so T3 Code stopped watching it.");
    if !merged {
        text.push_str(" If it is reopened, call watch_pull_request to watch it again.");
    }
    Wake {
        text,
        notification: monitor(
            if merged {
                NotificationOutcome::Completed
            } else {
                NotificationOutcome::Updated
            },
            format!(
                "#{number}: {}, stopped watching",
                if merged { "merged" } else { "closed" }
            ),
        ),
    }
}

/// The watch ended because the host failed to answer [`READ_FAILURE_LIMIT`] times in a row.
pub fn give_up_message(number: u64, url: &str) -> Wake {
    Wake {
        text: format!(
            "T3 Code stopped watching pull request #{number} ({url}) because it failed to read it from the host {READ_FAILURE_LIMIT} times in a row. Check it yourself, and call watch_pull_request only if it is still open."
        ),
        notification: monitor(
            NotificationOutcome::Failed,
            format!("#{number}: stopped watching, could not read it"),
        ),
    }
}

/// The watch ended because this server cannot use the host; `why` is the host's own setup
/// instruction, never a subprocess's output.
pub fn unusable_host_message(number: u64, url: &str, why: &str) -> Wake {
    Wake {
        text: format!(
            "T3 Code stopped watching pull request #{number} ({url}) because the T3 Code server cannot use the host: {why} Fix that on the server, then call watch_pull_request only if it is still open."
        ),
        notification: monitor(
            NotificationOutcome::Failed,
            format!("#{number}: stopped watching, host not set up on the server"),
        ),
    }
}

/// `combinePullRequestWatchWakes`: one wake for news on several pull requests, with the closing
/// instructions said once.
pub fn combine_wakes(wakes: &[Wake]) -> Wake {
    if let [only] = wakes {
        return only.clone();
    }
    let closing = format!("\n\n{WATCHING_CLOSING}");
    let watching = wakes.iter().any(|wake| wake.text.ends_with(&closing));
    let mut parts: Vec<String> = wakes
        .iter()
        .map(|wake| {
            wake.text
                .strip_suffix(&closing)
                .unwrap_or(&wake.text)
                .to_owned()
        })
        .collect();
    if watching {
        parts.push(WATCHING_CLOSING_PLURAL.to_owned());
    }
    let outcomes: Vec<NotificationOutcome> =
        wakes.iter().map(|wake| wake.notification.outcome).collect();
    let outcome = if outcomes.contains(&NotificationOutcome::Failed) {
        NotificationOutcome::Failed
    } else if outcomes
        .iter()
        .all(|outcome| *outcome == NotificationOutcome::Completed)
    {
        NotificationOutcome::Completed
    } else {
        NotificationOutcome::Updated
    };
    Wake {
        text: parts.join("\n\n"),
        notification: monitor(
            outcome,
            wakes
                .iter()
                .map(|wake| wake.notification.summary.as_str())
                .collect::<Vec<_>>()
                .join("; "),
        ),
    }
}

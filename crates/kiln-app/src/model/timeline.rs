//! The transcript as the conversation shows it, after T3's `MessagesTimeline.logic.ts`.
//!
//! - A finished turn folds: its prompt, one "Worked for 23s" row, then its final answer. The row
//!   opens the work in between (`deriveTurnFolds`). The running turn, a failed one and one the
//!   user stopped stay open. What a fold never hides: questions, pending approvals, secret
//!   cards, running task cards, the turn's latest compaction, notifications (they start a turn
//!   of their own), proposed plans and the files a turn changed.
//! - Consecutive tool calls of a turn become one row, "Ran 5 commands and changed 1 file", that
//!   opens into a line per call (`deriveMessagesTimelineRows`' work groups); a lone call shows
//!   its own line.
//! - A `delegate_task` call whose task has a card shows only the card
//!   (`withoutSubagentDelegationRows`).
//!
//! Pure: rows refer to transcript items by index, and carry their labels.

use std::sync::Arc;

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};

use super::LinkCardStatus;
use super::types::{ItemId, ItemKind, SecretCardStatus, ToolCallKind, ToolStatus, TranscriptItem};

pub mod tools;

#[cfg(test)]
mod tests;

/// What the rows are built from.
pub struct TimelineInput<'a> {
    pub items: &'a [Arc<TranscriptItem>],
    /// A turn is going (or waiting on the user): the latest turn stays open.
    pub working: bool,
    /// The agent can make progress without user input.
    pub show_activity: bool,
    /// Folds the user opened, by [`TimelineRow::TurnFold::key`].
    pub expanded_turns: &'a HashSet<String>,
    /// Tool groups the user opened, by [`TimelineRow::WorkGroup::anchor`].
    pub expanded_groups: &'a HashSet<ItemId>,
    /// The thread's folder, to show paths relative to it.
    pub root: Option<&'a str>,
    /// A thread's title by id, for `Read thread "…"`.
    pub thread_title: &'a dyn Fn(&str) -> Option<String>,
}

/// One row of the conversation.
#[derive(Clone, Debug, PartialEq)]
pub enum TimelineRow {
    /// A transcript item as it is, by index.
    Item(usize),
    /// The provider's reasoning preview.
    Reasoning {
        ix: usize,
        label: String,
        active: bool,
    },
    /// The turn is active during a pause in visible output.
    Thinking,
    /// "Worked for 23s": the folded work of a finished turn.
    TurnFold {
        key: String,
        label: String,
        expanded: bool,
    },
    /// A tool call on its own.
    Tool(WorkLine),
    /// Consecutive tool calls under one summary; open, a line per call.
    WorkGroup {
        /// The first call's id: what keeps the group open.
        anchor: ItemId,
        summary: String,
        lines: Vec<WorkLine>,
        expanded: bool,
        /// The summary shows a running tool or the latest command in the active turn.
        live: bool,
        /// A call failed.
        failed: bool,
    },
}

/// One tool call's line.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkLine {
    pub ix: usize,
    pub label: String,
}

impl TimelineRow {
    /// The transcript items the row shows.
    pub fn item_indices(&self) -> Vec<usize> {
        match self {
            Self::Item(ix) | Self::Reasoning { ix, .. } | Self::Tool(WorkLine { ix, .. }) => {
                vec![*ix]
            }
            Self::WorkGroup { lines, .. } => lines.iter().map(|line| line.ix).collect(),
            Self::Thinking | Self::TurnFold { .. } => Vec::new(),
        }
    }
}

/// Whether the item starts a response: a prompt, or a notification that woke the agent
/// (`timelineEntryStartsResponse`).
fn starts_response(item: &TranscriptItem) -> bool {
    matches!(
        item.kind,
        ItemKind::UserMessage { .. }
            | ItemKind::Notice {
                notification: true,
                ..
            }
    )
}

/// Whether the item belongs to its turn's work, so a fold may hide it (`timelineEntryFoldRunId`).
/// Prompts, proposed plans, changed files and run-less notices stand on their own.
fn in_turn(item: &TranscriptItem) -> bool {
    match &item.kind {
        ItemKind::AssistantMessage { .. }
        | ItemKind::Reasoning { .. }
        | ItemKind::ToolCall { .. }
        | ItemKind::Plan { .. }
        | ItemKind::Approval { .. }
        | ItemKind::Question { .. }
        | ItemKind::Task(_)
        | ItemKind::SecretRequest(_)
        | ItemKind::LinkRequest(_)
        | ItemKind::McpSignIn(_)
        | ItemKind::Notice {
            notification: false,
            ..
        } => true,
        ItemKind::Error { .. } => item.turn.run_id.is_some(),
        ItemKind::UserMessage { .. }
        | ItemKind::ProposedPlan { .. }
        | ItemKind::Handoff { .. }
        | ItemKind::Fork { .. }
        | ItemKind::HtmlRender(_)
        | ItemKind::TurnChanges(_)
        | ItemKind::Notice {
            notification: true, ..
        }
        | ItemKind::Interrupted => false,
    }
}

fn is_compaction(item: &TranscriptItem) -> bool {
    matches!(
        item.kind,
        ItemKind::Notice {
            notification: false,
            ..
        }
    )
}

fn tool_entry(item: &TranscriptItem) -> Option<tools::ToolEntry<'_>> {
    match &item.kind {
        ItemKind::ToolCall { call, status, .. } => Some(tools::ToolEntry {
            call,
            status: *status,
        }),
        _ => None,
    }
}

/// A call's line; a call of no known kind shows its own name and summary.
fn line_label(
    item: &TranscriptItem,
    label: impl FnOnce(&tools::ToolEntry<'_>) -> String,
) -> String {
    match &item.kind {
        ItemKind::ToolCall {
            call: ToolCallKind::Other,
            name,
            summary,
            ..
        } => format!("{name} {summary}").trim().to_owned(),
        _ => tool_entry(item)
            .map(|entry| label(&entry))
            .unwrap_or_default(),
    }
}

/// When the item last changed: a message's last word, else when it started (`timelineEntryEnd`).
fn item_end(item: &TranscriptItem) -> DateTime<Utc> {
    match item.kind {
        ItemKind::AssistantMessage { .. } => item.turn.updated_at.unwrap_or(item.created_at),
        _ => item.created_at,
    }
}

/// T3's `formatDuration`: "820ms", "4.2s", "23s", "2m 5s", "1h 3m 5s", "2h".
pub fn format_duration(ms: i64) -> String {
    if ms < 0 {
        return "0ms".to_owned();
    }
    if ms < 1_000 {
        return format!("{}ms", ms.max(1));
    }
    if ms < 10_000 {
        let tenths = (ms as f64 / 100.).round() / 10.;
        return if tenths.fract() == 0. {
            format!("{}s", tenths as i64)
        } else {
            format!("{tenths:.1}s")
        };
    }
    let total = (ms as f64 / 1_000.).round() as i64;
    if total < 60 {
        return format!("{total}s");
    }
    let (hours, minutes, seconds) = (total / 3_600, total % 3_600 / 60, total % 60);
    match (hours, minutes, seconds) {
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, s) if m > 0 => format!("{h}h {m}m {s}s"),
        (h, _, s) if s > 0 => format!("{h}h {s}s"),
        (h, ..) => format!("{h}h"),
    }
}

/// T3's `formatElapsedSeconds` for a task card: "45s", "2m 05s", "1h 03m".
pub fn format_elapsed(ms: i64) -> String {
    let seconds = (ms / 1_000).max(0);
    let minutes = seconds / 60;
    if minutes == 0 {
        return format!("{seconds}s");
    }
    let hours = minutes / 60;
    if hours == 0 {
        return format!("{minutes}m {:02}s", seconds % 60);
    }
    format!("{hours}h {:02}m", minutes % 60)
}

/// The work between one response's start and the next: a turn, or the part of it after a steer.
struct Segment {
    /// The fold key: the run, or `run:steer:<prompt>` for a later part of the same run.
    key: String,
    /// The run's first segment says "Worked for"; a later one "Continued for".
    continued: bool,
    /// Where the response started (the prompt's time), for the duration.
    start: Option<DateTime<Utc>>,
    /// The position the fold row goes before.
    anchor: usize,
    /// Positions (in the shown items) of its members.
    members: Vec<usize>,
    /// Whether the segment follows the last response boundary.
    latest: bool,
}

/// The conversation's rows.
pub fn timeline_rows(input: &TimelineInput<'_>) -> Vec<TimelineRow> {
    let items = input.items;

    // The delegations a task card already shows, and runs the user stopped.
    let carded: HashSet<(&str, &str)> = items
        .iter()
        .filter_map(|item| match (&item.kind, &item.turn.run_id) {
            (ItemKind::Task(card), Some(run)) if card.app_owned => {
                Some((run.as_str(), card.subagent_id.as_str()))
            }
            _ => None,
        })
        .collect();
    let interrupted: HashSet<&str> = items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::Interrupted))
        .filter_map(|item| item.turn.run_id.as_deref())
        .collect();
    let shown: Vec<usize> = (0..items.len())
        .filter(|&ix| {
            let item = &items[ix];
            if matches!(item.kind, ItemKind::Interrupted)
                || matches!(&item.kind, ItemKind::Reasoning { text, streaming }
                    if text.trim().is_empty() && !(*streaming && input.show_activity && ix + 1 == items.len()))
            {
                return false;
            }
            let ItemKind::ToolCall { call, status, .. } = &item.kind else {
                return true;
            };
            let Some(run) = item.turn.run_id.as_deref() else {
                return true;
            };
            if *status == ToolStatus::Failed || !tools::is_delegate(call) {
                return true;
            }
            !tools::delegated_task_id(call).is_some_and(|task| carded.contains(&(run, &task)))
        })
        .collect();

    // Runs that failed show every step on its own (`itemizedFailedRunIds`) and never fold.
    let failed_runs: HashSet<&str> = shown
        .iter()
        .map(|&ix| &items[ix])
        .filter(|item| matches!(item.kind, ItemKind::Error { .. }))
        .filter_map(|item| item.turn.run_id.as_deref())
        .collect();

    // Split the turns' work into segments, one per response.
    let last_boundary = shown.iter().rposition(|&ix| starts_response(&items[ix]));
    let mut segments: Vec<Segment> = Vec::new();
    let mut by_key: HashMap<(String, Option<usize>), usize> = HashMap::new();
    let mut runs_seen: HashSet<String> = HashSet::new();
    let mut boundary: Option<usize> = None;
    let mut pending_anchor: Option<(DateTime<Utc>, usize)> = None;
    for (pos, &ix) in shown.iter().enumerate() {
        let item = &items[ix];
        if starts_response(item) {
            boundary = Some(pos);
            pending_anchor = (pos + 1 < shown.len()).then_some((item.created_at, pos + 1));
            continue;
        }
        if !in_turn(item) {
            continue;
        }
        // Run-less work folds with the prompt it answers; before any prompt it never folds.
        let run = match (&item.turn.run_id, boundary) {
            (Some(run), _) => run.clone(),
            (None, Some(b)) => format!("runless:{}", items[shown[b]].id.as_str()),
            (None, None) => continue,
        };
        let slot = by_key.entry((run.clone(), boundary)).or_insert_with(|| {
            let continued = !runs_seen.insert(run.clone());
            let key = match (continued, boundary) {
                (true, Some(b)) => format!("{run}:steer:{}", items[shown[b]].id.as_str()),
                _ => run.clone(),
            };
            let (start, anchor) = match pending_anchor.take() {
                Some((at, anchor)) => (Some(at), anchor),
                None => (None, pos),
            };
            segments.push(Segment {
                key,
                continued,
                start,
                anchor,
                members: Vec::new(),
                latest: boundary == last_boundary,
            });
            segments.len() - 1
        });
        segments[*slot].members.push(pos);
    }

    // Which segments fold, and what they hide.
    struct Fold {
        key: String,
        label: String,
        hidden: HashSet<usize>,
    }
    let mut folds: HashMap<usize, Fold> = HashMap::new();
    for segment in &segments {
        let run = items[shown[segment.members[0]]].turn.run_id.as_deref();
        let open = (input.working && segment.latest)
            || run.is_some_and(|run| failed_runs.contains(run) || interrupted.contains(run));
        let streaming = segment.members.iter().any(|&pos| {
            matches!(
                items[shown[pos]].kind,
                ItemKind::AssistantMessage {
                    streaming: true,
                    ..
                }
            )
        });
        if open || streaming {
            continue;
        }
        let terminal = segment
            .members
            .iter()
            .rposition(|&pos| matches!(items[shown[pos]].kind, ItemKind::AssistantMessage { .. }));
        let terminal_index = terminal.unwrap_or(segment.members.len());
        let latest_compaction = segment
            .members
            .iter()
            .rfind(|&&pos| is_compaction(&items[shown[pos]]));
        let mut hidden = HashSet::new();
        for (index, &pos) in segment.members.iter().enumerate() {
            if Some(index) == terminal {
                continue;
            }
            let item = &items[shown[pos]];
            let compaction = is_compaction(item);
            let trailing_work = matches!(
                &item.kind,
                ItemKind::ToolCall { status, .. } if *status != ToolStatus::Running
            ) && !tool_entry(item).is_some_and(|entry| tools::failed(&entry));
            if !compaction && index > terminal_index && !trailing_work {
                continue;
            }
            let kept = Some(&pos) == latest_compaction
                || matches!(
                    &item.kind,
                    ItemKind::SecretRequest(_)
                        | ItemKind::LinkRequest(_)
                        | ItemKind::McpSignIn(_)
                        | ItemKind::Question { .. }
                )
                || matches!(&item.kind, ItemKind::Task(card) if card.status.is_active())
                || item.is_pending_approval();
            if !kept {
                hidden.insert(pos);
            }
        }
        if !hidden.iter().any(|&pos| !is_compaction(&items[shown[pos]])) {
            continue;
        }
        // Task cards after the answer were spawned once the turn settled: no turn time.
        let last = segment
            .members
            .iter()
            .enumerate()
            .rev()
            .find(|(index, pos)| {
                *index <= terminal_index || !matches!(items[shown[**pos]].kind, ItemKind::Task(_))
            })
            .map(|(_, &pos)| &items[shown[pos]]);
        let first = &items[shown[segment.members[0]]];
        let start = segment.start.unwrap_or(first.created_at);
        let end = [
            terminal.map(|t| item_end(&items[shown[segment.members[t]]])),
            last.map(|item| item_end(item)),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(start);
        let duration = format_duration((end - start).num_milliseconds().max(0));
        let label = if segment.continued {
            format!("Continued for {duration}")
        } else {
            format!("Worked for {duration}")
        };
        folds.insert(
            segment.anchor,
            Fold {
                key: segment.key.clone(),
                label,
                hidden,
            },
        );
    }
    let mut collapsed: HashSet<usize> = HashSet::new();
    for fold in folds.values() {
        if !input.expanded_turns.contains(&fold.key) {
            collapsed.extend(fold.hidden.iter().copied());
        }
    }
    let latest_start = last_boundary.map_or(0, |b| b + 1);

    // The rows.
    let mut rows = Vec::new();
    let mut pos = 0;
    while pos < shown.len() {
        if let Some(fold) = folds.get(&pos) {
            rows.push(TimelineRow::TurnFold {
                key: fold.key.clone(),
                label: fold.label.clone(),
                expanded: input.expanded_turns.contains(&fold.key),
            });
        }
        let ix = shown[pos];
        let item = &items[ix];
        if collapsed.contains(&pos) {
            pos += 1;
            continue;
        }
        if let ItemKind::Reasoning { text, streaming } = &item.kind {
            let active = *streaming && input.show_activity && pos + 1 == shown.len();
            // Codex can append multiple summary sections to the same reasoning item.
            let label = text
                .lines()
                .rev()
                .map(str::trim)
                .find_map(|line| line.strip_prefix("**")?.strip_suffix("**"))
                .filter(|heading| !heading.trim().is_empty())
                .or_else(|| text.trim().lines().next())
                .unwrap_or("Thinking");
            rows.push(TimelineRow::Reasoning {
                ix,
                label: label.to_owned(),
                active,
            });
            pos += 1;
            continue;
        }
        if tool_entry(item).is_none() {
            rows.push(TimelineRow::Item(ix));
            pos += 1;
            continue;
        }
        let run = item.turn.run_id.as_deref();
        if run.is_some_and(|run| failed_runs.contains(run)) {
            rows.push(TimelineRow::Tool(WorkLine {
                ix,
                label: line_label(item, |e| {
                    tools::entry_label(e, input.root, input.thread_title)
                }),
            }));
            pos += 1;
            continue;
        }
        // The calls that follow it in the same run.
        let mut end = pos + 1;
        while end < shown.len()
            && !folds.contains_key(&end)
            && !collapsed.contains(&end)
            && items[shown[end]].turn.run_id.as_deref() == run
            && tool_entry(&items[shown[end]]).is_some()
        {
            end += 1;
        }
        let members: Vec<usize> = shown[pos..end].to_vec();
        let entries: Vec<tools::ToolEntry<'_>> = members
            .iter()
            .filter_map(|&ix| tool_entry(&items[ix]))
            .collect();
        let live_entry = if input.working && pos >= latest_start {
            entries
                .iter()
                .rposition(|entry| entry.status == ToolStatus::Running)
                .or_else(|| {
                    // T3 keeps a quick command visible as live activity until more work arrives.
                    let last = entries.last()?;
                    (input.show_activity
                        && end == shown.len()
                        && last.status == ToolStatus::Completed
                        && matches!(last.call, ToolCallKind::Command { .. }))
                    .then_some(entries.len() - 1)
                })
        } else {
            None
        };
        let lines: Vec<WorkLine> = members
            .iter()
            .map(|&ix| WorkLine {
                ix,
                label: line_label(&items[ix], |e| {
                    tools::entry_label(e, input.root, input.thread_title)
                }),
            })
            .collect();
        if let Some(activity) = live_entry {
            let anchor = item.id.clone();
            rows.push(TimelineRow::WorkGroup {
                summary: line_label(&items[members[activity]], |e| {
                    tools::live_label(e, input.root, input.thread_title)
                }),
                expanded: input.expanded_groups.contains(&anchor),
                anchor,
                lines,
                live: true,
                failed: false,
            });
        } else if members.len() == 1 {
            rows.push(TimelineRow::Tool(WorkLine {
                ix,
                label: line_label(item, |e| {
                    tools::single_label(e, input.root, input.thread_title)
                }),
            }));
        } else {
            let anchor = item.id.clone();
            rows.push(TimelineRow::WorkGroup {
                summary: tools::summarize(&entries),
                expanded: input.expanded_groups.contains(&anchor),
                anchor,
                lines,
                live: false,
                failed: entries.iter().any(tools::failed),
            });
        }
        pos = end;
    }
    if input.show_activity {
        let show_thinking = match rows.last() {
            Some(TimelineRow::Reasoning { active, .. }) => !active,
            Some(TimelineRow::WorkGroup { live, .. }) => !live,
            Some(TimelineRow::Item(ix)) => match &items[*ix].kind {
                ItemKind::AssistantMessage { streaming, .. }
                | ItemKind::ProposedPlan { streaming, .. } => !streaming,
                ItemKind::Task(card) => !card.status.is_active(),
                ItemKind::SecretRequest(card) => card.status != SecretCardStatus::Pending,
                ItemKind::LinkRequest(card) => card.status != LinkCardStatus::Pending,
                _ => true,
            },
            _ => true,
        };
        if show_thinking {
            rows.push(TimelineRow::Thinking);
        }
    }
    rows
}

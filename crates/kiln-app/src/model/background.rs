//! Background work at the end of the timeline, above the composer (T3's
//! `backgroundWorkNowItem`, `presentPendingBackgroundWork` and `BackgroundWorkDetails`): the
//! commands, monitors and subagents an agent left running after its turn, each with what
//! started it.
//!
//! The client derives the tasks from the thread's projection (`client::map::background_work`,
//! T3's `deriveThreadPendingBackgroundTasks`); this module words them.

use chrono::{DateTime, Utc};

use super::ThreadId;
use super::timeline::tools::command_display;

/// What kind of work a task is (`OrchestrationV2PendingBackgroundTask.kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackgroundKind {
    Subagent,
    Command,
    Monitor,
    BackgroundTask,
}

impl BackgroundKind {
    /// `BACKGROUND_WORK_KINDS`: subagents first, then commands, monitors, background tasks.
    fn order(self) -> u8 {
        match self {
            Self::Subagent => 0,
            Self::Command => 1,
            Self::Monitor => 2,
            Self::BackgroundTask => 3,
        }
    }

    fn singular(self) -> &'static str {
        match self {
            Self::Subagent => "subagent",
            Self::Command => "command",
            Self::Monitor => "monitor",
            Self::BackgroundTask => "background task",
        }
    }

    fn plural(self) -> &'static str {
        match self {
            Self::Subagent => "subagents",
            Self::Command => "commands",
            Self::Monitor => "monitors",
            Self::BackgroundTask => "background tasks",
        }
    }

    /// `backgroundWorkKindHoldsCompletion`: commands and monitors hold only when awaited.
    fn holds(self) -> bool {
        matches!(self, Self::Subagent | Self::BackgroundTask)
    }
}

/// One piece of pending background work, with the turn item that started it when there is one.
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundTask {
    pub task_id: String,
    pub kind: BackgroundKind,
    /// What the provider (or the turn item) calls it, trimmed; `None` when blank.
    pub description: Option<String>,
    /// `t3_background_wait` holds the thread until it ends.
    pub awaited: bool,
    /// The shell command: the task's own, or its `command_execution` item's input.
    pub command: Option<String>,
    /// When its turn item started, for the elapsed time.
    pub started_at: Option<DateTime<Utc>>,
    /// Its command item's output, while that item still runs (T3 streams no other).
    pub output: Option<String>,
    /// A subagent's latest progress line, and when it was written.
    pub activity: Option<(String, DateTime<Utc>)>,
}

impl BackgroundTask {
    /// `backgroundWorkHoldsCompletion`: the agent waits on it, so the thread is not done.
    fn holds_thread(&self) -> bool {
        self.awaited || self.kind.holds()
    }
}

/// One task in Details (`BackgroundWorkDetails`).
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundDetail {
    pub task_id: String,
    pub title: String,
    /// `Waiting` when it holds the thread, else `Running`.
    pub status: &'static str,
    pub command: Option<String>,
    /// The end of the command's output, while it runs.
    pub output_tail: Option<String>,
}

/// The line above the composer.
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundWorkNow {
    /// `Running · npm run dev`, `Running 2 commands`, `Waiting on a subagent`, …
    pub title: String,
    /// The muted text after the title: a subagent's progress, or the tasks' labels.
    pub description: Option<String>,
    /// Shown as a ticking elapsed time; one task only.
    pub started_at: Option<DateTime<Utc>>,
    /// Every task is a command or monitor (a terminal icon; otherwise a dashed circle).
    pub commands_only: bool,
    pub details: Vec<BackgroundDetail>,
}

impl super::AppState {
    pub(super) fn set_background_work(&mut self, thread: ThreadId, tasks: Vec<BackgroundTask>) {
        if tasks.is_empty() {
            self.background.remove(&thread);
            if self.background_details.as_ref() == Some(&thread) {
                self.background_details = None;
            }
        } else {
            self.background.insert(thread, tasks);
        }
    }

    /// The background-work line of `thread`, when its agent left work running. As in T3, a task
    /// that ends leaves the line at once.
    pub fn background_work(&self, thread: &ThreadId) -> Option<BackgroundWorkNow> {
        present(self.background.get(thread)?)
    }

    pub fn background_details_open(&self, thread: &ThreadId) -> bool {
        self.background_details.as_ref() == Some(thread)
    }

    pub fn toggle_background_details(&mut self, thread: &ThreadId) {
        self.background_details = if self.background_details_open(thread) {
            None
        } else {
            Some(thread.clone())
        };
    }

    /// When the open thread's elapsed time next changes (it counts seconds).
    pub fn background_tick(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let thread = self.selected.as_ref()?;
        self.background_work(thread)?.started_at?;
        Some(now + chrono::Duration::seconds(1))
    }
}

/// Lines of output Details keeps from the end of a command's output.
pub const OUTPUT_TAIL_LINES: usize = 12;

/// The line for `tasks`, or `None` when nothing runs in the background.
pub fn present(tasks: &[BackgroundTask]) -> Option<BackgroundWorkNow> {
    if tasks.is_empty() {
        return None;
    }
    let waiting = tasks.iter().any(BackgroundTask::holds_thread);
    let mut rows: Vec<(&BackgroundTask, String)> =
        tasks.iter().map(|task| (task, label(task))).collect();
    rows.sort_by_key(|(task, _)| task.kind.order());
    let title = match &rows[..] {
        [(only, label)] if label != only.kind.singular() => {
            format!("{} · {label}", if waiting { "Waiting" } else { "Running" })
        }
        [(only, _)] => {
            let noun = only.kind.singular();
            if waiting {
                format!("Waiting on a {noun}")
            } else {
                format!("Running a {noun}")
            }
        }
        _ => {
            let mut counts: Vec<(BackgroundKind, usize)> = Vec::new();
            for (task, _) in &rows {
                match counts.iter_mut().find(|(kind, _)| *kind == task.kind) {
                    Some((_, count)) => *count += 1,
                    None => counts.push((task.kind, 1)),
                }
            }
            let groups: Vec<String> = counts
                .into_iter()
                .map(|(kind, count)| {
                    let noun = if count == 1 {
                        kind.singular()
                    } else {
                        kind.plural()
                    };
                    format!("{count} {noun}")
                })
                .collect();
            let groups = join_with_and(&groups);
            if waiting {
                format!("Waiting on {groups}")
            } else {
                format!("Running {groups}")
            }
        }
    };
    let activity = |task: &BackgroundTask| {
        task.activity.as_ref().and_then(|(text, at)| {
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            (!text.is_empty()).then_some((text, *at))
        })
    };
    let description = match &rows[..] {
        [(only, _)] => activity(only).map(|(text, _)| text),
        _ => match rows
            .iter()
            .filter_map(|(task, label)| activity(task).map(|(text, at)| (label, text, at)))
            .max_by_key(|(_, _, at)| *at)
        {
            Some((label, text, _)) => Some(format!("{label}: {text}")),
            None => Some(
                rows.iter()
                    .map(|(_, label)| label.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        },
    };
    Some(BackgroundWorkNow {
        title,
        description,
        started_at: match &rows[..] {
            [(only, _)] => only.started_at,
            _ => None,
        },
        commands_only: tasks
            .iter()
            .all(|task| task.kind != BackgroundKind::Subagent),
        details: tasks.iter().map(detail).collect(),
    })
}

/// What a task is called: its description (a command's without its shell wrapper), or its kind.
fn label(task: &BackgroundTask) -> String {
    let label = task
        .description
        .as_deref()
        .map(|description| match task.kind {
            BackgroundKind::Command | BackgroundKind::Monitor => command_display(description),
            BackgroundKind::Subagent => super::tasks::display_title(description.trim())
                .trim()
                .to_owned(),
            BackgroundKind::BackgroundTask => description.trim().to_owned(),
        });
    match label {
        Some(label) if !label.is_empty() => label,
        _ => task.kind.singular().to_owned(),
    }
}

/// `{items} and {last}`.
fn join_with_and(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [only] => only.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// One task as Details shows it: titled by its description unless that only repeats the command.
fn detail(task: &BackgroundTask) -> BackgroundDetail {
    let command = task.command.clone();
    let description = task.description.as_deref().map(str::trim);
    let title = match (description, command.as_deref()) {
        (Some(description), command)
            if !description.is_empty() && Some(description) != command.map(str::trim) =>
        {
            description.to_owned()
        }
        (_, Some(_)) => "Command".to_owned(),
        _ => task.kind.singular().to_owned(),
    };
    BackgroundDetail {
        task_id: task.task_id.clone(),
        title,
        status: if task.holds_thread() {
            "Waiting"
        } else {
            "Running"
        },
        command,
        output_tail: task
            .output
            .as_deref()
            .map(|output| output_tail(output, OUTPUT_TAIL_LINES))
            .filter(|tail| !tail.is_empty()),
    }
}

/// The last `lines` lines of `output`, without trailing blank lines.
pub fn output_tail(output: &str, lines: usize) -> String {
    let kept: Vec<&str> = output.trim_end().lines().collect();
    kept[kept.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn task(id: &str, kind: BackgroundKind, description: Option<&str>) -> BackgroundTask {
        BackgroundTask {
            task_id: id.into(),
            kind,
            description: description.map(Into::into),
            awaited: false,
            command: None,
            started_at: None,
            output: None,
            activity: None,
        }
    }

    use BackgroundKind::{Command, Monitor, Subagent};

    #[test]
    fn nothing_running_shows_no_line() {
        assert_eq!(present(&[]), None);
    }

    /// T3: "names a command by its script, not the shell that wraps it".
    #[test]
    fn a_command_is_named_by_its_script_not_the_shell_that_wraps_it() {
        let now = present(&[task(
            "call_1",
            Command,
            Some("/bin/zsh -lc \"mv a.ts b.ts\ncat > b.ts <<'EOF'\nexport {};\nEOF\""),
        )])
        .unwrap();
        assert_eq!(
            now.title,
            "Running · mv a.ts b.ts\ncat > b.ts <<'EOF'\nexport {};\nEOF"
        );
    }

    #[test]
    fn one_task_reads_running_or_waiting_with_its_name_and_ticks_from_its_start() {
        let mut dev = task("t1", Command, Some("npm run dev"));
        dev.started_at = Some(at("2026-12-05T10:00:00Z"));
        let now = present(std::slice::from_ref(&dev)).unwrap();
        assert_eq!(now.title, "Running · npm run dev");
        assert_eq!(now.started_at, dev.started_at);
        assert!(now.commands_only);
        assert_eq!(now.description, None);

        // An awaited command holds the thread: the agent waits on it.
        dev.awaited = true;
        assert_eq!(present(&[dev]).unwrap().title, "Waiting · npm run dev");
    }

    #[test]
    fn an_unnamed_task_reads_by_its_kind() {
        let title = |kind| present(&[task("t", kind, None)]).unwrap().title;
        assert_eq!(title(Command), "Running a command");
        assert_eq!(title(Monitor), "Running a monitor");
        // Subagents and background tasks hold the thread.
        assert_eq!(title(Subagent), "Waiting on a subagent");
        assert_eq!(
            title(BackgroundKind::BackgroundTask),
            "Waiting on a background task"
        );
    }

    /// `formatSubagentDisplayTitle`.
    #[test]
    fn a_subagent_is_named_as_its_card_is() {
        let now = present(&[task("a", Subagent, Some("Subagent: Fix the tests"))]).unwrap();
        assert_eq!(now.title, "Waiting · Fix the tests");
    }

    #[test]
    fn several_tasks_are_counted_by_kind_and_listed() {
        let now = present(&[
            task("a", Command, Some("npm run dev")),
            task("b", Monitor, Some("tail -f log")),
            task("c", Command, Some("cargo watch")),
        ])
        .unwrap();
        assert_eq!(now.title, "Running 2 commands and 1 monitor");
        // Listed in kind order: commands, then monitors.
        assert_eq!(
            now.description.as_deref(),
            Some("npm run dev, cargo watch, tail -f log")
        );
        assert_eq!(now.started_at, None, "no single start to count from");

        let now = present(&[
            task("a", Command, None),
            task("b", Subagent, Some("Review the diff")),
            task("c", Command, None),
        ])
        .unwrap();
        assert_eq!(now.title, "Waiting on 1 subagent and 2 commands");
        assert!(!now.commands_only);
    }

    #[test]
    fn a_subagents_progress_is_the_description() {
        let mut review = task("a", Subagent, Some("Review the diff"));
        review.activity = Some(("Reading\n  src/lib.rs".into(), at("2026-12-05T10:00:00Z")));
        let now = present(std::slice::from_ref(&review)).unwrap();
        assert_eq!(now.description.as_deref(), Some("Reading src/lib.rs"));

        // With several, the newest progress, after its task's name.
        let mut docs = task("b", Subagent, Some("Write the docs"));
        docs.activity = Some(("Drafting".into(), at("2026-12-05T10:01:00Z")));
        let now = present(&[review, docs, task("c", Command, Some("npm test"))]).unwrap();
        assert_eq!(now.description.as_deref(), Some("Write the docs: Drafting"));
    }

    #[test]
    fn details_show_each_command_and_the_tail_of_its_output() {
        let mut dev = task("t1", Command, Some("npm run dev"));
        dev.command = Some("npm run dev".into());
        dev.output = Some((1..=20).map(|n| format!("line {n}\n")).collect());
        let mut review = task("t2", Subagent, Some("Review the diff"));
        review.awaited = true;
        let now = present(&[dev, review]).unwrap();
        assert_eq!(
            now.details,
            [
                // A description that only repeats the command titles it `Command`.
                BackgroundDetail {
                    task_id: "t1".into(),
                    title: "Command".into(),
                    status: "Running",
                    command: Some("npm run dev".into()),
                    output_tail: Some(
                        (9..=20)
                            .map(|n| format!("line {n}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ),
                },
                BackgroundDetail {
                    task_id: "t2".into(),
                    title: "Review the diff".into(),
                    status: "Waiting",
                    command: None,
                    output_tail: None,
                },
            ]
        );
    }

    #[test]
    fn the_output_tail_keeps_the_last_lines() {
        assert_eq!(output_tail("a\nb\nc\n\n", 2), "b\nc");
        assert_eq!(output_tail("only", 5), "only");
        assert_eq!(output_tail("\n\n", 5), "");
    }
}

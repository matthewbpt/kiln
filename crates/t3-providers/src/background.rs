//! Background work a provider runs past its turn (background shells, monitors, subagents), and
//! the notice a provider-started turn carries when that work reports back. The summary wording
//! is T3's `backgroundWorkNotification` (`packages/provider-core/src/server/notification.ts`).

use serde::Serialize;

/// What kind of work it is (`OrchestrationV2PendingBackgroundTask.kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundKind {
    Subagent,
    Command,
    Monitor,
    BackgroundTask,
}

impl BackgroundKind {
    fn nouns(self) -> (&'static str, &'static str) {
        match self {
            Self::Subagent => ("Subagent", "subagents"),
            Self::Command => ("Command", "commands"),
            Self::Monitor => ("Monitor", "monitors"),
            Self::BackgroundTask => ("Background task", "background tasks"),
        }
    }
}

/// A piece of background work the provider still runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTask {
    pub task_id: String,
    pub kind: BackgroundKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The tool call that started it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// `t3_background_wait` holds the thread in Working until it ends.
    pub awaited: bool,
}

/// How a piece of work ended (`OrchestrationV2Notification.outcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeOutcome {
    Completed,
    Failed,
    Cancelled,
    Updated,
    Unknown,
}

/// One finished (or updated) piece of work.
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundReport {
    pub kind: BackgroundKind,
    pub label: Option<String>,
    pub outcome: NoticeOutcome,
    /// Commands only.
    pub exit_code: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NoticeSource {
    pub kind: BackgroundKind,
}

/// What a provider-started turn is about (`OrchestrationV2Notification`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WakeNotice {
    pub source: NoticeSource,
    pub outcome: NoticeOutcome,
    pub summary: String,
}

impl WakeNotice {
    /// `backgroundWorkNotification(reports)`, or T3's fallback when nothing reported
    /// (`ProviderContinuationService`: "Background activity updated").
    pub fn from_reports(reports: &[BackgroundReport]) -> Self {
        let Some(first) = reports.first() else {
            return Self {
                source: NoticeSource {
                    kind: BackgroundKind::BackgroundTask,
                },
                outcome: NoticeOutcome::Updated,
                summary: "Background activity updated".into(),
            };
        };
        let kind = if reports.iter().all(|r| r.kind == first.kind) {
            first.kind
        } else {
            BackgroundKind::BackgroundTask
        };
        Self {
            source: NoticeSource { kind },
            outcome: combined_outcome(reports.iter().map(|r| r.outcome)),
            summary: summary(reports),
        }
    }
}

const LABEL_MAX: usize = 80;

/// The label's first line, cut to 80 characters (`reportLabel`).
fn report_label(label: Option<&str>) -> Option<String> {
    let line = label?.trim().lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= LABEL_MAX {
        return Some(line.to_owned());
    }
    Some(format!(
        "{}…",
        line.chars().take(LABEL_MAX - 1).collect::<String>()
    ))
}

fn outcome_verb(kind: BackgroundKind, outcome: NoticeOutcome) -> &'static str {
    match outcome {
        NoticeOutcome::Failed => "failed",
        NoticeOutcome::Cancelled => "was stopped",
        NoticeOutcome::Updated if kind == BackgroundKind::Monitor => "reported new output",
        NoticeOutcome::Updated => "updated",
        NoticeOutcome::Completed | NoticeOutcome::Unknown => "finished",
    }
}

fn combined_outcome(outcomes: impl Iterator<Item = NoticeOutcome> + Clone) -> NoticeOutcome {
    let has = |o| outcomes.clone().any(|x| x == o);
    if has(NoticeOutcome::Failed) {
        NoticeOutcome::Failed
    } else if has(NoticeOutcome::Cancelled) {
        NoticeOutcome::Cancelled
    } else if outcomes.clone().all(|o| o == NoticeOutcome::Completed) {
        NoticeOutcome::Completed
    } else if has(NoticeOutcome::Updated) {
        NoticeOutcome::Updated
    } else {
        NoticeOutcome::Unknown
    }
}

fn exit_suffix(report: &BackgroundReport) -> String {
    match (report.kind, report.exit_code) {
        (BackgroundKind::Command, Some(code)) => format!(" (exit {code})"),
        _ => String::new(),
    }
}

fn named(report: &BackgroundReport, capitalize: bool, verb: Option<&str>) -> String {
    let noun = report.kind.nouns().0;
    let noun = if capitalize {
        noun.to_owned()
    } else {
        noun.to_lowercase()
    };
    let label = report_label(report.label.as_deref())
        .map(|l| format!(" \"{l}\""))
        .unwrap_or_default();
    let verb = verb.map(|v| format!(" {v}")).unwrap_or_default();
    format!("{noun}{label}{verb}{}", exit_suffix(report))
}

fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// `reportsSummary`.
fn summary(reports: &[BackgroundReport]) -> String {
    let first = &reports[0];
    if reports.len() == 1 {
        return named(first, true, Some(outcome_verb(first.kind, first.outcome)));
    }
    let group_of = |o: NoticeOutcome| match o {
        NoticeOutcome::Unknown => NoticeOutcome::Completed,
        o => o,
    };
    let order = [
        NoticeOutcome::Failed,
        NoticeOutcome::Cancelled,
        NoticeOutcome::Updated,
        NoticeOutcome::Completed,
    ];
    let groups: Vec<(NoticeOutcome, usize)> = order
        .iter()
        .map(|g| {
            (
                *g,
                reports.iter().filter(|r| group_of(r.outcome) == *g).count(),
            )
        })
        .filter(|(_, n)| *n > 0)
        .collect();
    let group_verb = |g: NoticeOutcome, n: usize| match g {
        NoticeOutcome::Failed => "failed",
        NoticeOutcome::Cancelled if n == 1 => "was stopped",
        NoticeOutcome::Cancelled => "were stopped",
        NoticeOutcome::Updated => "updated",
        _ => "finished",
    };
    let unlabelled = reports
        .iter()
        .all(|r| report_label(r.label.as_deref()).is_none());
    if reports.len() > 3 || unlabelled {
        let same_kind = reports.iter().all(|r| r.kind == first.kind);
        let (noun, nouns) = if same_kind {
            first.kind.nouns()
        } else {
            BackgroundKind::BackgroundTask.nouns()
        };
        let parts: Vec<String> = groups
            .iter()
            .enumerate()
            .map(|(i, (g, n))| {
                let what = if i == 0 {
                    format!(
                        " {}",
                        if *n == 1 {
                            noun.to_lowercase()
                        } else {
                            nouns.to_owned()
                        }
                    )
                } else {
                    String::new()
                };
                format!("{n}{what} {}", group_verb(*g, *n))
            })
            .collect();
        return join_names(&parts);
    }
    if groups.len() > 1 {
        let parts: Vec<String> = reports
            .iter()
            .enumerate()
            .map(|(i, r)| named(r, i == 0, Some(outcome_verb(r.kind, r.outcome))))
            .collect();
        return join_names(&parts);
    }
    let parts: Vec<String> = reports
        .iter()
        .enumerate()
        .map(|(i, r)| named(r, i == 0, None))
        .collect();
    format!(
        "{} {}",
        join_names(&parts),
        group_verb(groups[0].0, reports.len())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(
        kind: BackgroundKind,
        label: Option<&str>,
        outcome: NoticeOutcome,
    ) -> BackgroundReport {
        BackgroundReport {
            kind,
            label: label.map(String::from),
            outcome,
            exit_code: None,
        }
    }

    #[test]
    fn several_reports_are_summed_up_like_t3() {
        use BackgroundKind::*;
        use NoticeOutcome::*;
        let two = WakeNotice::from_reports(&[
            report(Command, Some("build"), Completed),
            report(Command, Some("test"), Completed),
        ]);
        assert_eq!(
            two.summary,
            "Command \"build\" and command \"test\" finished"
        );
        let mixed = WakeNotice::from_reports(&[
            report(Command, Some("build"), Failed),
            report(Monitor, Some("logs"), Updated),
        ]);
        assert_eq!(
            mixed.summary,
            "Command \"build\" failed and monitor \"logs\" reported new output"
        );
        assert_eq!(mixed.outcome, Failed);
        assert_eq!(mixed.source.kind, BackgroundTask);
        let unlabelled = WakeNotice::from_reports(&[
            report(Command, None, Completed),
            report(Command, None, Failed),
        ]);
        assert_eq!(unlabelled.summary, "1 command failed and 1 finished");
    }

    #[test]
    fn nothing_reported_reads_as_background_activity() {
        let notice = WakeNotice::from_reports(&[]);
        assert_eq!(notice.summary, "Background activity updated");
        assert_eq!(notice.outcome, NoticeOutcome::Updated);
    }
}

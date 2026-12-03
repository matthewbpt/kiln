//! What a delegated-completion wake shows in the transcript: a one-line `notification` item in
//! place of the wake's user message (`delegatedCompletionNotification` in T3's
//! `provider-core/src/server/notification.ts`). The provider still gets the full detail as the
//! message text ([`super::wake_text`]).

use kiln_protocol::orchestration::{
    DelegatedCompletionRef, ItemStatus, Notification, NotificationOutcome, Subagent, SubagentOrigin,
};
use serde_json::json;

const LABEL_MAX_UTF16: usize = 80;

/// The notification a wake for `completion` shows. `tasks` are the parent's tasks; the count of
/// those its run delegated gives "2 of 3".
pub fn completion_notification(
    completion: &DelegatedCompletionRef,
    tasks: &[Subagent],
) -> Notification {
    let task_ids = &completion.task_ids;
    let reports: Vec<Option<&Subagent>> = task_ids
        .iter()
        .map(|id| tasks.iter().find(|task| &task.id == id))
        .collect();
    let outcomes: Vec<NotificationOutcome> = reports
        .iter()
        .map(|task| task.map_or(NotificationOutcome::Unknown, task_outcome))
        .collect();
    let outcome = combined_outcome(&outcomes);
    let verb = match outcome {
        NotificationOutcome::Failed => "failed",
        NotificationOutcome::Cancelled => "stopped",
        _ => "finished",
    };
    if let [task] = reports.as_slice() {
        let child = task.and_then(|task| task.child_thread_id.as_ref());
        let mut source = json!({"kind": "delegated_task", "taskIds": task_ids});
        if let Some(child) = child {
            source["childThreadId"] = json!(child);
        }
        let label = task
            .and_then(|task| report_label(task_label(task)))
            .map_or(String::new(), |label| format!(" \"{label}\""));
        return Notification {
            source,
            outcome,
            summary: format!("Delegated task{label} {verb}"),
            detail: None,
        };
    }
    let labels: Vec<String> = reports
        .iter()
        .filter_map(|task| task.and_then(|task| report_label(task_label(task))))
        .collect();
    let delegated_by_run = tasks
        .iter()
        .filter(|task| {
            task.origin == SubagentOrigin::AppOwned
                && task.run_id.as_ref() == Some(&completion.parent_run_id)
        })
        .count();
    let count = if delegated_by_run > task_ids.len() {
        format!("{} of {delegated_by_run}", task_ids.len())
    } else {
        task_ids.len().to_string()
    };
    let labels = if labels.is_empty() {
        String::new()
    } else {
        format!(": {}", labels.join(", "))
    };
    Notification {
        source: json!({"kind": "delegated_task", "taskIds": task_ids}),
        outcome,
        summary: format!("{count} delegated tasks {verb}{labels}"),
        detail: None,
    }
}

fn task_outcome(task: &Subagent) -> NotificationOutcome {
    match task.status {
        ItemStatus::Failed => NotificationOutcome::Failed,
        ItemStatus::Cancelled | ItemStatus::Interrupted => NotificationOutcome::Cancelled,
        ItemStatus::Completed => NotificationOutcome::Completed,
        _ => NotificationOutcome::Unknown,
    }
}

/// `task.title?.trim() || task.prompt`.
fn task_label(task: &Subagent) -> &str {
    match task.title.as_deref().map(str::trim) {
        Some(title) if !title.is_empty() => title,
        _ => &task.prompt,
    }
}

/// `combinedOutcome`: any failure wins, then any cancellation; all completed is completed.
fn combined_outcome(outcomes: &[NotificationOutcome]) -> NotificationOutcome {
    use NotificationOutcome as O;
    if outcomes.contains(&O::Failed) {
        O::Failed
    } else if outcomes.contains(&O::Cancelled) {
        O::Cancelled
    } else if !outcomes.is_empty() && outcomes.iter().all(|&outcome| outcome == O::Completed) {
        O::Completed
    } else if outcomes.contains(&O::Updated) {
        O::Updated
    } else {
        O::Unknown
    }
}

/// The label's first line, cut to 80 UTF-16 units with an ellipsis (`reportLabel`).
fn report_label(label: &str) -> Option<String> {
    let first = label.trim().split('\n').next()?.trim();
    if first.is_empty() {
        return None;
    }
    let units: Vec<u16> = first.encode_utf16().collect();
    if units.len() <= LABEL_MAX_UTF16 {
        return Some(first.to_owned());
    }
    let mut end = LABEL_MAX_UTF16 - 1;
    // Never split a surrogate pair.
    if (0xd800..=0xdbff).contains(&units[end - 1]) && (0xdc00..=0xdfff).contains(&units[end]) {
        end -= 1;
    }
    Some(format!("{}…", String::from_utf16_lossy(&units[..end])))
}

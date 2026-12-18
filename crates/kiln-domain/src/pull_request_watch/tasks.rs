//! Watches as the thread's pending background work (`pullRequestWatchTasks` in T3's
//! `orchestrationV2PendingBackgroundWork.ts`).

use kiln_protocol::orchestration::{
    PendingBackgroundTask, PendingBackgroundTaskKind, PullRequestLink, PullRequestState, WatchUntil,
};

/// Every watch task id starts with this; clients use it to tell watches from monitors.
pub const WATCH_TASK_PREFIX: &str = "pull-request-watch:";

/// `tasks` with a `monitor` task for each visible watched pull request, replacing any task with
/// the same id. While a run is active T3 reports no background work, so no watch is added.
pub fn with_watch_tasks(
    mut tasks: Vec<PendingBackgroundTask>,
    links: &[PullRequestLink],
    active_run: bool,
) -> Vec<PendingBackgroundTask> {
    if active_run {
        return tasks;
    }
    for task in links.iter().filter_map(watch_task) {
        tasks.retain(|existing| existing.task_id != task.task_id);
        tasks.push(task);
    }
    tasks
}

fn watch_task(link: &PullRequestLink) -> Option<PendingBackgroundTask> {
    let watch = link.watch.as_ref().filter(|_| link.is_visible())?;
    // Once every check finished, a person moves the PR next: the watch stays on but holds
    // nothing, unless the agent said it acts on the PR itself. A merged PR's watch holds until
    // its read wakes the agent, so settling on merge waits.
    let holds = watch.checks_pending != Some(false)
        || watch.until == Some(WatchUntil::Merged)
        || link.state() == Some(PullRequestState::Merged);
    Some(PendingBackgroundTask {
        kind: PendingBackgroundTaskKind::Monitor,
        task_id: format!(
            "{WATCH_TASK_PREFIX}{}/{}#{}",
            link.host.to_lowercase(),
            link.repository.to_lowercase(),
            link.number
        ),
        command: None,
        item_id: None,
        source_thread_id: None,
        description: Some(format!("Watching pull request #{}", link.number)),
        parent_task_id: None,
        native_item_id: None,
        run_id: None,
        awaited: holds.then_some(true),
        provider_instance_id: None,
        child_thread_id: None,
    })
}

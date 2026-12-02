//! The `scheduled_tasks` table: saves, run transitions and the guards that keep them apart.

use chrono::{DateTime, Utc};
use kiln_protocol::ids::{ProjectId, ScheduledTaskId, ThreadId};
use kiln_protocol::scheduled_task::{RunStatus, Schedule, ScheduledTask, ThreadMode};
use kiln_protocol::time::Timestamp;
use kiln_store::{RunCompletion, SaveScheduledTask, Store, WebhookWrite};
use serde_json::json;

fn at(text: &str) -> Timestamp {
    Timestamp::new(
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc),
    )
}

fn task(id: &str, created: &str) -> ScheduledTask {
    serde_json::from_value(json!({
        "id": id, "title": "Check", "prompt": "look", "enabled": true,
        "schedule": {"type": "interval", "everyMs": 900000},
        "projectId": "project-1", "threadId": null, "threadMode": "new_thread",
        "workspaceStrategy": {"type": "root"},
        "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "createdBy": "user", "creationSource": "web",
        "createdAt": created, "updatedAt": created,
        "nextRunAt": "2030-01-01T10:15:00.000Z", "lastRunAt": null,
        "lastRunStatus": "never", "lastRunError": null, "runCount": 0
    }))
    .unwrap()
}

fn save(task: ScheduledTask) -> SaveScheduledTask {
    SaveScheduledTask {
        task,
        require_existing: false,
        kept_schedule: None,
        unbound_thread: None,
        webhook: WebhookWrite::none(),
    }
}

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("state.sqlite")).unwrap();
    (dir, store)
}

#[test]
fn a_saved_task_reads_back_as_the_wire_task() {
    let (_dir, store) = store();
    let task = task("scheduled-task:a", "2030-01-01T10:00:00.000Z");
    assert!(store.save_scheduled_task(&save(task.clone())).unwrap());
    let stored = store.scheduled_task(&task.id).unwrap().unwrap();
    assert_eq!(stored.task, task);
}

#[test]
fn tasks_list_newest_created_first() {
    let (_dir, store) = store();
    store
        .save_scheduled_task(&save(task(
            "scheduled-task:old",
            "2030-01-01T10:00:00.000Z",
        )))
        .unwrap();
    store
        .save_scheduled_task(&save(task(
            "scheduled-task:new",
            "2030-01-02T10:00:00.000Z",
        )))
        .unwrap();
    let ids: Vec<_> = store
        .scheduled_tasks()
        .unwrap()
        .into_iter()
        .map(|t| t.task.id.to_string())
        .collect();
    assert_eq!(ids, ["scheduled-task:new", "scheduled-task:old"]);
}

#[test]
fn require_existing_refuses_a_deleted_task_instead_of_recreating_it() {
    let (_dir, store) = store();
    let mut edit = save(task("scheduled-task:gone", "2030-01-01T10:00:00.000Z"));
    edit.require_existing = true;
    assert!(!store.save_scheduled_task(&edit).unwrap());
    assert!(store.scheduled_tasks().unwrap().is_empty());
}

#[test]
fn a_settings_save_keeps_run_state_and_a_thread_the_first_run_bound() {
    let (_dir, store) = store();
    let mut original = task("scheduled-task:a", "2030-01-01T10:00:00.000Z");
    original.thread_mode = Some(ThreadMode::Continue);
    store.save_scheduled_task(&save(original.clone())).unwrap();
    let id = original.id.clone();
    store
        .mark_scheduled_task_running(&id, at("2030-01-01T10:15:00.000Z"))
        .unwrap();
    store
        .bind_scheduled_task_thread(&original, &ThreadId::new("thread-1"))
        .unwrap();
    // The settings form opened before the run: it knows no thread and no run.
    let mut edit = original.clone();
    edit.title = "Renamed".into();
    store.save_scheduled_task(&save(edit)).unwrap();
    let stored = store.scheduled_task(&id).unwrap().unwrap().task;
    assert_eq!(stored.title, "Renamed");
    assert_eq!(stored.thread_id, Some(ThreadId::new("thread-1")));
    assert_eq!(stored.last_run_status, RunStatus::Running);
    assert_eq!(stored.run_count, 0);
}

#[test]
fn a_save_that_leaves_the_schedule_alone_keeps_the_next_run_a_run_moved() {
    let (_dir, store) = store();
    let original = task("scheduled-task:a", "2030-01-01T10:00:00.000Z");
    store.save_scheduled_task(&save(original.clone())).unwrap();
    // A run finishes and moves the next run on while the form is open.
    store
        .mark_scheduled_task_running(&original.id, at("2030-01-01T10:15:00.000Z"))
        .unwrap();
    store
        .complete_scheduled_task_run(&RunCompletion {
            id: original.id.clone(),
            started_at: at("2030-01-01T10:15:00.000Z"),
            completed_at: at("2030-01-01T10:15:01.000Z"),
            next_run_at: Some(at("2030-01-01T10:30:01.000Z")),
            status: RunStatus::Succeeded,
            error: None,
        })
        .unwrap();
    let mut edit = save(original.clone());
    edit.kept_schedule = Some(original.schedule.clone());
    store.save_scheduled_task(&edit).unwrap();
    let stored = store.scheduled_task(&original.id).unwrap().unwrap().task;
    assert_eq!(stored.next_run_at, Some(at("2030-01-01T10:30:01.000Z")));
    assert_eq!(stored.run_count, 1);
    assert_eq!(stored.last_run_status, RunStatus::Succeeded);
}

#[test]
fn a_completion_stamps_only_the_run_that_started_it() {
    let (_dir, store) = store();
    let task = task("scheduled-task:a", "2030-01-01T10:00:00.000Z");
    store.save_scheduled_task(&save(task.clone())).unwrap();
    store
        .mark_scheduled_task_running(&task.id, at("2030-01-01T10:15:00.000Z"))
        .unwrap();
    let completion = |started: &str| RunCompletion {
        id: task.id.clone(),
        started_at: at(started),
        completed_at: at("2030-01-01T10:16:00.000Z"),
        next_run_at: None,
        status: RunStatus::Failed,
        error: Some("boom".into()),
    };
    assert!(
        !store
            .complete_scheduled_task_run(&completion("2030-01-01T09:00:00.000Z"))
            .unwrap()
    );
    assert!(
        store
            .complete_scheduled_task_run(&completion("2030-01-01T10:15:00.000Z"))
            .unwrap()
    );
    // Already complete: a second completion finds nothing running.
    assert!(
        !store
            .complete_scheduled_task_run(&completion("2030-01-01T10:15:00.000Z"))
            .unwrap()
    );
}

#[test]
fn due_tasks_are_enabled_unfinished_and_soonest_first() {
    let (_dir, store) = store();
    let mut late = task("scheduled-task:late", "2030-01-01T10:00:00.000Z");
    late.next_run_at = Some(at("2030-01-01T11:00:00.000Z"));
    let mut soon = task("scheduled-task:soon", "2030-01-01T10:01:00.000Z");
    soon.next_run_at = Some(at("2030-01-01T10:30:00.000Z"));
    let mut paused = task("scheduled-task:paused", "2030-01-01T10:02:00.000Z");
    paused.enabled = false;
    paused.next_run_at = None;
    let mut future = task("scheduled-task:future", "2030-01-01T10:03:00.000Z");
    future.next_run_at = Some(at("2030-01-02T00:00:00.000Z"));
    for t in [&late, &soon, &paused, &future] {
        store.save_scheduled_task(&save((*t).clone())).unwrap();
    }
    store
        .mark_scheduled_task_running(&late.id, at("2030-01-01T10:20:00.000Z"))
        .unwrap();
    let due = store
        .due_scheduled_tasks(at("2030-01-01T12:00:00.000Z"))
        .unwrap();
    let ids: Vec<_> = due.iter().map(|t| t.task.id.to_string()).collect();
    assert_eq!(ids, ["scheduled-task:soon"]);
}

#[test]
fn a_spent_one_time_task_is_deleted_only_after_a_completed_run_at_or_after_its_time() {
    let (_dir, store) = store();
    let mut once = task("scheduled-task:once", "2030-01-01T10:00:00.000Z");
    once.schedule = Schedule::Once {
        run_at: "2030-01-01T12:00:00.000Z".into(),
    };
    once.next_run_at = Some(at("2030-01-01T12:00:00.000Z"));
    store.save_scheduled_task(&save(once.clone())).unwrap();
    let ran = |at_text: &str| {
        store
            .mark_scheduled_task_running(&once.id, at(at_text))
            .unwrap();
        store
            .complete_scheduled_task_run(&RunCompletion {
                id: once.id.clone(),
                started_at: at(at_text),
                completed_at: at(at_text),
                next_run_at: None,
                status: RunStatus::Succeeded,
                error: None,
            })
            .unwrap();
    };
    // A manual run before its time does not use it up.
    ran("2030-01-01T11:00:00.000Z");
    assert!(
        !store
            .delete_spent_once_task(&once.id, at("2030-01-01T11:00:00.000Z"))
            .unwrap()
    );
    ran("2030-01-01T12:00:00.000Z");
    assert!(
        store
            .delete_spent_once_task(&once.id, at("2030-01-01T12:00:00.000Z"))
            .unwrap()
    );
    assert!(store.scheduled_task(&once.id).unwrap().is_none());
}

#[test]
fn deleting_a_thread_takes_its_tasks_and_moving_it_follows() {
    let (_dir, store) = store();
    let mut bound = task("scheduled-task:bound", "2030-01-01T10:00:00.000Z");
    bound.thread_mode = Some(ThreadMode::Continue);
    bound.thread_id = Some(ThreadId::new("thread-1"));
    let other = task("scheduled-task:other", "2030-01-01T10:01:00.000Z");
    store.save_scheduled_task(&save(bound.clone())).unwrap();
    store.save_scheduled_task(&save(other.clone())).unwrap();
    assert_eq!(
        store
            .move_scheduled_tasks(&[ThreadId::new("thread-1")], &ProjectId::new("project-2"))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .scheduled_task(&bound.id)
            .unwrap()
            .unwrap()
            .task
            .project_id,
        ProjectId::new("project-2")
    );
    let removed = store
        .delete_scheduled_tasks_for_thread(&ThreadId::new("thread-1"))
        .unwrap();
    assert_eq!(removed, vec![ScheduledTaskId::new("scheduled-task:bound")]);
    assert!(store.scheduled_task(&other.id).unwrap().is_some());
}

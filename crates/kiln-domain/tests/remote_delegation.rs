//! A task that runs in a linked environment: recorded on the parent without a child thread,
//! then completed with what the thread there ended as. The parent wakes as for a local child.

mod support;

use kiln_domain::{
    RemoteTaskChild, RemoteTaskRequest, TurnOutcome, remote_complete, remote_request,
};
use kiln_protocol::ids::{self, CommandId, ThreadId};
use kiln_protocol::orchestration::{
    CompletionDeliveryState, CompletionWake, ItemStatus, RunStatus, TurnItemBody,
};
use serde_json::json;
use support::{Harness, capture_landed, dispatch_message, turn_ended, turn_started};

const COMMAND: &str = "c-remote";

fn parent() -> Harness {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "build it",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(1)).unwrap();
    h
}

fn request(h: &Harness, wake: CompletionWake) -> RemoteTaskRequest {
    let run = ids::run(&ThreadId::from(support::THREAD), 1);
    RemoteTaskRequest {
        command_id: CommandId::from(COMMAND),
        parent_run_id: run.clone(),
        parent_node_id: ids::root_node(&run),
        task: "look at the other machine".into(),
        title: Some("Remote look".into()),
        driver: "remote".into(),
        model_selection: h.projection().thread.model_selection.clone(),
        remote_child: RemoteTaskChild {
            environment_id: "env-b".into(),
            thread_id: "thread-b".into(),
            label: "Machine B".into(),
            title: Some("Remote look".into()),
            run_id: None,
        },
        completion_wake: Some(wake),
    }
}

fn record(h: &mut Harness, wake: CompletionWake) {
    let request = request(h, wake);
    h.tick(1000);
    let now = h.now();
    let plan = remote_request(
        h.projection.as_ref().unwrap(),
        &request,
        &h.caps,
        now,
        &mut h.ids,
    )
    .unwrap();
    h.commit(&plan);
}

fn complete(h: &mut Harness, status: ItemStatus, result: &str) -> kiln_domain::Plan {
    let task = ids::delegated_task_node(&CommandId::from(COMMAND));
    h.tick(1000);
    let now = h.now();
    let plan = remote_complete(
        h.projection.as_ref().unwrap(),
        &task,
        status,
        result.into(),
        None,
        CommandId::from("done"),
        &h.caps,
        now,
        &mut h.ids,
    )
    .unwrap();
    h.commit(&plan);
    plan
}

fn parent_finishes(h: &mut Harness) {
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(1)).unwrap();
}

#[test]
fn a_remote_task_is_recorded_without_a_child_thread() {
    let mut h = parent();
    record(&mut h, CompletionWake::Always);
    let task = &h.projection().subagents[0];
    assert_eq!(task.id, ids::delegated_task_node(&CommandId::from(COMMAND)));
    assert_eq!(task.child_thread_id, None);
    assert_eq!(task.driver.as_str(), "remote");
    assert_eq!(task.status, ItemStatus::Running);
    assert_eq!(task.completion_wake, Some(CompletionWake::Always));
    let child = RemoteTaskChild::of(task).unwrap();
    assert_eq!(child.thread_id.as_str(), "thread-b");
    assert_eq!(child.label, "Machine B");
    assert!(h.projection().nodes.iter().any(|n| n.id == task.id));
    let item = h
        .projection()
        .turn_items
        .iter()
        .filter_map(|i| i.known())
        .find(|i| matches!(i.body, TurnItemBody::Subagent(_)))
        .unwrap();
    let TurnItemBody::Subagent(body) = &item.body else {
        unreachable!()
    };
    assert!(body.remote_child.is_some() && body.child_thread_id.is_none());

    // A retry records nothing new.
    let again = request(&h, CompletionWake::Always);
    let now = h.now();
    let plan = remote_request(
        h.projection.as_ref().unwrap(),
        &again,
        &h.caps,
        now,
        &mut h.ids,
    )
    .unwrap();
    assert!(plan.events.is_empty());
}

#[test]
fn completing_a_remote_task_wakes_an_idle_parent_with_the_result() {
    let mut h = parent();
    record(&mut h, CompletionWake::Always);
    parent_finishes(&mut h);
    let plan = complete(&mut h, ItemStatus::Completed, "the other machine says hi");
    let task = &h.projection().subagents[0];
    assert_eq!(task.status, ItemStatus::Completed);
    assert_eq!(task.result.as_deref(), Some("the other machine says hi"));
    assert_eq!(
        task.completion_delivery.as_ref().unwrap().state,
        CompletionDeliveryState::Claimed
    );
    let wake = h.projection().runs.last().unwrap();
    assert_eq!(wake.status, RunStatus::Starting);
    let message = h
        .projection()
        .messages
        .iter()
        .find(|m| m.id == wake.user_message_id)
        .unwrap();
    assert!(
        message.text.contains("the other machine says hi")
            && message.text.contains("Delegated task"),
        "{}",
        message.text
    );
    assert!(!plan.effects.is_empty(), "the wake run starts");

    // The first result stands.
    let again = complete(&mut h, ItemStatus::Failed, "late");
    assert!(again.events.is_empty());
}

#[test]
fn a_task_cancelled_before_its_result_does_not_wake_the_parent() {
    let mut h = parent();
    record(&mut h, CompletionWake::Always);
    parent_finishes(&mut h);
    let task = ids::delegated_task_node(&CommandId::from(COMMAND));
    h.dispatch(json!({"type": "delegated_task.completion-delivery.dispose",
        "commandId": "dispose", "parentThreadId": support::THREAD, "taskId": task}))
        .unwrap();
    let runs = h.projection().runs.len();
    complete(&mut h, ItemStatus::Completed, "too late");
    let task = &h.projection().subagents[0];
    assert_eq!(
        task.status,
        ItemStatus::Interrupted,
        "a stopped task never reads as done"
    );
    assert_eq!(h.projection().runs.len(), runs, "no wake");
}

#[test]
fn a_settled_only_remote_task_leaves_delivery_to_the_blocking_wait() {
    let mut h = parent();
    record(&mut h, CompletionWake::SettledOnly);
    let runs = h.projection().runs.len();
    complete(&mut h, ItemStatus::Completed, "result");
    assert_eq!(h.projection().runs.len(), runs);
    assert_eq!(
        h.projection().subagents[0].result.as_deref(),
        Some("result")
    );
}

/// TASK1 (`delegated_task.remote.request` for a follow-up, T3 `Orchestrator.ts:10705-10716`): a
/// task sent to a remote thread whose task already finished binds to the parent's latest run
/// (`followUpOwnerRun`), even after that run ended, as a local follow-up does. A fresh task
/// still needs an active run.
#[test]
fn a_follow_up_to_a_finished_remote_task_binds_to_the_parents_latest_run() {
    let mut h = parent();
    record(&mut h, CompletionWake::Always);
    complete(&mut h, ItemStatus::Failed, "usage limit");
    parent_finishes(&mut h);
    // The wake reads the result and ends: the parent is idle, its latest run completed.
    h.ingest(turn_started(2)).unwrap();
    h.ingest(turn_ended(2, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(2)).unwrap();
    let latest = h.projection().runs.last().unwrap().clone();
    assert!(
        h.projection()
            .runs
            .iter()
            .all(|r| !matches!(r.status, RunStatus::Running | RunStatus::Starting)),
        "{:?}",
        h.projection()
            .runs
            .iter()
            .map(|r| r.status)
            .collect::<Vec<_>>()
    );

    let selection = h.projection().thread.model_selection.clone();
    let fresh = |command: &str, remote_thread: &str| RemoteTaskRequest {
        command_id: CommandId::from(command),
        parent_run_id: latest.id.clone(),
        parent_node_id: latest.root_node_id.clone().unwrap(),
        task: "Continue where you left off.".into(),
        title: None,
        driver: "remote".into(),
        model_selection: selection.clone(),
        remote_child: RemoteTaskChild {
            environment_id: "env-b".into(),
            thread_id: remote_thread.into(),
            label: "Machine B".into(),
            title: None,
            run_id: Some("run-b-2".into()),
        },
        completion_wake: Some(CompletionWake::Always),
    };
    // Not a follow-up: another thread there needs a live run.
    let other = fresh("c-other", "thread-c");
    let now = h.now();
    let projection = h.projection().clone();
    assert!(remote_request(&projection, &other, &h.caps, now, &mut h.ids).is_err());

    let follow_up = fresh("c-follow-up", "thread-b");
    let plan = remote_request(&projection, &follow_up, &h.caps, now, &mut h.ids).unwrap();
    h.commit(&plan);
    let task = h
        .projection()
        .subagents
        .iter()
        .find(|t| t.id == ids::delegated_task_node(&CommandId::from("c-follow-up")))
        .unwrap();
    assert_eq!(task.status, ItemStatus::Running);
    assert_eq!(task.run_id.as_ref(), Some(&latest.id));
    // The first task keeps its result.
    assert_eq!(h.projection().subagents[0].status, ItemStatus::Failed);
}

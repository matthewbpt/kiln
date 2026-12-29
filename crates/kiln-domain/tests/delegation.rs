//! Delegation lifecycle: `delegate_task` creates a linked child thread; the child's terminal run
//! becomes a completion record on the parent and a queued wake message carrying the result;
//! reading the result acknowledges it (no duplicate wake); cancelling stops the child.
//! Scenarios read given (events applied) / when (command or provider input) / then.

mod support;

use std::collections::HashMap;

use kiln_domain::{
    Caps, Plan, ProviderInput, Rejection, SequentialIds, TurnOutcome, WorkState, apply,
    child_settled, decide, empty_projection, ingest, subagent_follow_up, wake_settled, work_state,
};
use kiln_protocol::ids::{self, CommandId, NodeId, ThreadId};
use kiln_protocol::orchestration::{
    Command, CompletionDeliveryState, CompletionWake, EventBody, ItemStatus, MessageRole,
    NodeStatus, RunStatus, ThreadProjection, ThreadRelationship, TurnItemBody,
};
use kiln_protocol::time::Timestamp;
use serde_json::{Value, json};
use support::{Harness, dispatch_message, turn_started};

const PARENT: &str = "thread-1";
const TASK_COMMAND: &str = "c-delegate";

/// Several threads at once: events are routed to the projection their `threadId` names.
struct World {
    threads: HashMap<ThreadId, ThreadProjection>,
    caps: Caps,
    ids: SequentialIds,
    clock_ms: i64,
}

impl World {
    /// A parent thread whose first run is running.
    fn with_running_parent() -> Self {
        let mut parent = Harness::with_thread();
        parent
            .dispatch(dispatch_message(
                "m1",
                "build it",
                json!({"type": "start_immediately"}),
            ))
            .unwrap();
        parent.ingest(turn_started(1)).unwrap();
        let mut threads = HashMap::new();
        let projection = parent.projection().clone();
        threads.insert(projection.thread.id.clone(), projection);
        World {
            threads,
            caps: parent.caps.clone(),
            ids: SequentialIds::new(),
            clock_ms: parent.clock_ms,
        }
    }

    fn now(&self) -> Timestamp {
        Timestamp::new(chrono::DateTime::from_timestamp_millis(self.clock_ms).unwrap())
    }

    fn commit(&mut self, plan: &Plan) {
        for event in &plan.events {
            if let EventBody::ThreadCreated(thread) = &event.body {
                self.threads.insert(
                    thread.id.clone(),
                    empty_projection((**thread).clone(), event.occurred_at),
                );
            }
            let projection = self
                .threads
                .get_mut(&event.thread_id)
                .unwrap_or_else(|| panic!("event for unknown thread {}", event.thread_id));
            apply(projection, event);
        }
    }

    fn thread(&self, id: &str) -> &ThreadProjection {
        &self.threads[&ThreadId::from(id)]
    }

    fn parent(&self) -> &ThreadProjection {
        self.thread(PARENT)
    }

    fn child(&self) -> &ThreadProjection {
        self.thread(child_id().as_str())
    }

    /// Decides a command against the thread it names (or its parent, for delegation).
    fn dispatch(&mut self, command: Value) -> Result<Plan, Rejection> {
        let command: Command = serde_json::from_value(command).expect("command decodes");
        self.clock_ms += 1000;
        let thread_id = match &command {
            Command::DelegatedTaskRequest {
                parent_thread_id, ..
            }
            | Command::DelegatedTaskWakePolicy {
                parent_thread_id, ..
            }
            | Command::DelegatedTaskCompletionDeliveryAcknowledge {
                parent_thread_id, ..
            }
            | Command::DelegatedTaskCompletionDeliveryDispose {
                parent_thread_id, ..
            } => parent_thread_id.clone(),
            Command::ThreadStop { thread_id, .. } => thread_id.clone(),
            other => panic!("unexpected {}", other.command_type()),
        };
        let plan = decide(
            &command,
            self.threads.get(&thread_id),
            &self.caps,
            self.now(),
            &mut self.ids,
        )?;
        self.commit(&plan);
        Ok(plan)
    }

    fn ingest_child(&mut self, input: ProviderInput) -> Plan {
        self.clock_ms += 1000;
        let now = self.now();
        let plan = ingest(
            &input,
            &self.threads[&child_id()],
            &self.caps,
            now,
            &mut self.ids,
        )
        .expect("child ingest");
        self.commit(&plan);
        plan
    }

    /// The server's hook after committing events on a delegated child.
    fn settle_child(&mut self) -> Result<Plan, Rejection> {
        self.clock_ms += 1000;
        let now = self.now();
        let plan = child_settled(
            &self.threads[&ThreadId::from(PARENT)],
            &self.threads[&child_id()],
            &self.caps,
            now,
            &mut self.ids,
        )?;
        self.commit(&plan);
        Ok(plan)
    }
}

fn child_id() -> ThreadId {
    ids::delegated_task_thread(&CommandId::from(TASK_COMMAND))
}

fn task_id() -> NodeId {
    ids::delegated_task_node(&CommandId::from(TASK_COMMAND))
}

fn parent_run() -> kiln_protocol::ids::RunId {
    ids::run(&ThreadId::from(PARENT), 1)
}

fn delegate_command(wake: Option<&str>) -> Value {
    let mut command = json!({
        "type": "delegated_task.request",
        "commandId": TASK_COMMAND,
        "createdBy": "agent",
        "creationSource": "mcp",
        "parentThreadId": PARENT,
        "parentRunId": parent_run(),
        "parentNodeId": ids::root_node(&parent_run()),
        "task": "find the bug",
        "title": "Bug hunt",
        "modelSelection": {"instanceId": "codex", "model": "gpt-5.4"},
        "runtimeMode": "approval-required",
        "interactionMode": "plan",
    });
    if let Some(wake) = wake {
        command["completionWake"] = json!(wake);
    }
    command
}

fn child_started(world: &mut World) {
    let child = child_id();
    let driver = world.caps.driver.clone();
    world.ingest_child(ProviderInput::TurnStarted(kiln_domain::TurnStarted {
        run_id: ids::run(&child, 1),
        provider_turn_id: ids::provider_turn(&driver, "child-turn-1"),
        native_turn_ref: None,
        native_thread_ref: None,
        provider_session: None,
    }));
}

fn child_says(world: &mut World, text: &str) {
    child_says_with(world, text, None);
}

/// The child's answer, optionally sent with T3's `delivery` marker (`"async"`: mid-turn, apart
/// from the turn's answer).
fn child_says_with(world: &mut World, text: &str, delivery: Option<&str>) {
    let child = child_id();
    let driver = world.caps.driver.clone();
    let run = ids::run(&child, 1);
    let item = serde_json::from_value(json!({
        "id": ids::turn_item_from_provider_item(&driver, "child-answer"),
        "threadId": child, "runId": run, "nodeId": ids::root_node(&run),
        "providerThreadId": null,
        "providerTurnId": ids::provider_turn(&driver, "child-turn-1"),
        "nativeItemRef": null, "parentItemId": null, "ordinal": 0, "status": "completed",
        "title": null, "startedAt": "2026-11-27T21:42:06.000Z", "completedAt": null,
        "updatedAt": "2026-11-27T21:42:06.000Z",
        "type": "assistant_message",
        "messageId": ids::message_from_provider_item(&driver, "child-answer"),
        "text": text, "streaming": false, "delivery": delivery,
    }))
    .unwrap();
    world.ingest_child(ProviderInput::ItemUpdated {
        run_id: run,
        item,
        message: None,
    });
}

fn child_finishes(world: &mut World, outcome: TurnOutcome) {
    let run_id = ids::run(&child_id(), 1);
    world.ingest_child(ProviderInput::TurnCompleted { run_id, outcome });
}

// --- slice 1: delegating creates a linked child thread -----------------------------------

#[test]
fn a_terminal_threads_delegated_child_takes_its_task() {
    let mut world = World::with_running_parent();
    world.caps.terminal = true;
    world.dispatch(delegate_command(None)).unwrap();
    let child = world.child();
    assert_eq!(child.runs.len(), 1);
    assert_eq!(child.messages[0].text, "find the bug");
}

/// Nothing can be sent to a Terminal thread: its agent reads the result itself.
#[test]
fn a_terminal_threads_task_settles_without_a_wake() {
    for (wake, parent_ended) in [
        (Some("always"), false),
        (Some("settled_only"), false),
        (Some("settled_only"), true),
    ] {
        let mut world = World::with_running_parent();
        world.caps.terminal = true;
        world.dispatch(delegate_command(wake)).unwrap();
        child_started(&mut world);
        child_says(&mut world, "the bug is in parse()");
        child_finishes(&mut world, TurnOutcome::Completed);
        if parent_ended {
            world.threads.get_mut(&ThreadId::from(PARENT)).unwrap().runs[0].status =
                RunStatus::Completed;
        }
        world.settle_child().unwrap();

        let parent = world.parent();
        let task = &parent.subagents[0];
        assert_eq!(task.result.as_deref(), Some("the bug is in parse()"));
        assert_eq!(task.status, ItemStatus::Completed);
        let delivery = task.completion_delivery.as_ref().unwrap();
        assert_eq!(delivery.state, CompletionDeliveryState::Disposed);
        assert_eq!(parent.runs.len(), 1);
        assert!(parent.runs[0].delegated_completion.is_none());

        // Neither a repeat nor a wait that ran out offers it again.
        assert!(world.settle_child().unwrap().events.is_empty());
        if wake == Some("settled_only") {
            world
                .dispatch(json!({
                    "type": "delegated_task.wake-policy", "commandId": "c-wake",
                    "parentThreadId": PARENT, "taskId": task_id(), "completionWake": "always",
                }))
                .unwrap();
        }
        assert_eq!(world.parent().runs.len(), 1);
        assert_eq!(world.child().runs[0].status, RunStatus::Completed);
    }
}

#[test]
fn delegating_creates_a_child_thread_linked_to_the_parent_run_and_node() {
    let mut world = World::with_running_parent();

    let plan = world.dispatch(delegate_command(Some("always"))).unwrap();

    // Ids follow the protocol derivations from the command id.
    assert_eq!(child_id().as_str(), "thread:delegated-task:c-delegate");
    let child = world.child();
    let lineage = &child.thread.lineage;
    assert_eq!(lineage.parent_thread_id.as_ref().unwrap().as_str(), PARENT);
    assert_eq!(
        lineage.relationship_to_parent,
        Some(ThreadRelationship::Subagent)
    );
    assert_eq!(lineage.root_thread_id.as_str(), PARENT);
    assert_eq!(child.thread.title, "Bug hunt");
    assert_eq!(
        child.thread.runtime_mode,
        kiln_protocol::orchestration::RuntimeMode::ApprovalRequired
    );
    assert_eq!(
        child.thread.interaction_mode,
        kiln_protocol::orchestration::InteractionMode::Plan
    );
    assert_eq!(child.thread.project_id.as_str(), "project-1");
    assert!(matches!(
        &child.thread.forked_from,
        Some(kiln_protocol::orchestration::ThreadForkedFrom::Node { node_id }) if *node_id == task_id()
    ));

    // The child's first run is the task, started at once, with the task as its user message.
    assert_eq!(child.runs.len(), 1);
    assert_eq!(child.runs[0].status, RunStatus::Starting);
    let message = &child.messages[0];
    assert_eq!(
        message.id,
        ids::delegated_task_message(&CommandId::from(TASK_COMMAND))
    );
    assert_eq!(message.text, "find the bug");
    assert_eq!(message.role, MessageRole::User);
    assert_eq!(message.sender_thread_id.as_ref().unwrap().as_str(), PARENT);
    assert!(plan
        .effects
        .iter()
        .any(|e| matches!(&e.request, kiln_domain::Effect::ProviderTurnStart { run_id } if *run_id == child.runs[0].id)));

    // The parent records the task as an app-owned subagent of its run, plus its node and item.
    let parent = world.parent();
    let task = &parent.subagents[0];
    assert_eq!(task.id, task_id());
    assert_eq!(task.run_id.as_ref(), Some(&parent_run()));
    assert_eq!(task.parent_node_id, ids::root_node(&parent_run()));
    assert_eq!(task.child_thread_id.as_ref(), Some(&child_id()));
    assert_eq!(task.status, ItemStatus::Running);
    assert_eq!(task.completion_wake, Some(CompletionWake::Always));
    assert_eq!(task.prompt, "find the bug");
    assert_eq!(task.title.as_deref(), Some("Bug hunt"));
    assert_eq!(task.model.as_deref(), Some("gpt-5.4"));
    assert!(task.result.is_none());
    assert!(
        parent.nodes.iter().any(
            |n| n.id == task_id() && n.kind == kiln_protocol::orchestration::NodeKind::Subagent
        )
    );
    let item = parent
        .turn_items
        .iter()
        .filter_map(|i| i.known())
        .find(|i| matches!(i.body, TurnItemBody::Subagent(_)))
        .expect("a subagent turn item");
    assert_eq!(item.node_id.as_ref(), Some(&task_id()));
}

#[test]
fn delegating_from_a_run_that_is_not_active_is_rejected() {
    let mut world = World::with_running_parent();
    world.ingest_parent_done();
    let rejection = world.dispatch(delegate_command(None)).unwrap_err();
    assert_eq!(
        rejection.to_string(),
        format!("Parent run {} is not active.", parent_run())
    );
}

impl World {
    fn ingest_parent_done(&mut self) {
        self.clock_ms += 1000;
        let now = self.now();
        let plan = ingest(
            &ProviderInput::TurnCompleted {
                run_id: parent_run(),
                outcome: TurnOutcome::Completed,
            },
            &self.threads[&ThreadId::from(PARENT)],
            &self.caps,
            now,
            &mut self.ids,
        )
        .unwrap();
        self.commit(&plan);
    }
}

#[test]
fn work_state_of_a_fresh_child_is_working() {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    assert_eq!(work_state(world.child()), WorkState::Working);
}

// --- slice 2: the child finishes, the parent gets the result and a queued wake ---------------

fn finished_child(wake: &str, answer: &str) -> World {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some(wake))).unwrap();
    child_started(&mut world);
    child_says(&mut world, answer);
    child_finishes(&mut world, TurnOutcome::Completed);
    world
}

fn wake_run(world: &World) -> &kiln_protocol::orchestration::Run {
    world
        .parent()
        .runs
        .iter()
        .find(|run| run.ordinal == 2)
        .expect("a wake run")
}

#[test]
fn a_finished_child_records_its_result_and_queues_a_wake_with_the_result_inline() {
    let mut world = finished_child("always", "the bug is in foo.rs");
    assert_eq!(work_state(world.child()), WorkState::ResultAvailable);

    let plan = world.settle_child().unwrap();
    assert!(!plan.events.is_empty());

    let parent = world.parent();
    let task = &parent.subagents[0];
    assert_eq!(task.status, ItemStatus::Completed);
    assert_eq!(task.result.as_deref(), Some("the bug is in foo.rs"));
    assert_eq!(
        task.completion_delivery.as_ref().unwrap().state,
        CompletionDeliveryState::Claimed
    );
    let item = parent
        .turn_items
        .iter()
        .filter_map(|i| i.known())
        .find_map(|i| match &i.body {
            TurnItemBody::Subagent(s) => Some((i.status, s.result.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        item,
        (ItemStatus::Completed, Some("the bug is in foo.rs".into()))
    );

    // The spawning run is still live, so the wake queues behind it.
    let wake = wake_run(&world);
    assert_eq!(wake.status, RunStatus::Queued);
    let message = parent
        .messages
        .iter()
        .find(|m| m.id == wake.user_message_id)
        .unwrap();
    assert_eq!(
        message.text,
        format!(
            "Delegated task {} (Bug hunt) in child thread {} [completed]:\nthe bug is in foo.rs",
            task_id(),
            child_id()
        )
    );
    let reference = message.delegated_completion.as_ref().unwrap();
    assert_eq!(reference.parent_run_id, parent_run());
    assert_eq!(reference.generation, 1);
    assert_eq!(reference.task_ids, vec![task_id()]);

    // The cohort on the spawning run names the pending delivery.
    let cohort = world.parent().runs[0]
        .delegated_completion
        .as_ref()
        .unwrap();
    assert_eq!(cohort.next_generation, 2);
    let delivery = cohort.delivery.as_ref().unwrap();
    assert_eq!(delivery.message_id, message.id);
    assert_eq!(delivery.task_ids, vec![task_id()]);

    // Settling twice does not wake twice.
    assert!(world.settle_child().unwrap().events.is_empty());
}

#[test]
fn a_child_report_keeps_an_async_last_message_like_t3() {
    // T3's `resultOfRun` takes the run's last assistant text whatever its delivery.
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);
    child_says_with(&mut world, "sent mid-turn", Some("async"));
    child_finishes(&mut world, TurnOutcome::Completed);
    world.settle_child().unwrap();

    assert_eq!(
        world.parent().subagents[0].result.as_deref(),
        Some("sent mid-turn")
    );
}

#[test]
fn an_idle_parent_starts_a_run_for_the_wake() {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);
    child_says(&mut world, "done");
    child_finishes(&mut world, TurnOutcome::Completed);
    // The parent's own turn ends first and its checkpoint lands.
    world.ingest_parent_done();
    let now = world.now();
    let plan = ingest(
        &support::capture_landed(1),
        &world.threads[&ThreadId::from(PARENT)],
        &world.caps,
        now,
        &mut world.ids,
    )
    .unwrap();
    world.commit(&plan);

    let plan = world.settle_child().unwrap();
    let wake = wake_run(&world);
    assert_eq!(wake.status, RunStatus::Starting);
    assert!(plan
        .effects
        .iter()
        .any(|e| matches!(&e.request, kiln_domain::Effect::ProviderTurnStart { run_id } if *run_id == wake.id)));
}

#[test]
fn a_long_result_is_replaced_by_a_pointer_past_16kb() {
    let big = "x".repeat(17_000);
    let mut world = finished_child("always", &big);
    world.settle_child().unwrap();
    let wake = wake_run(&world);
    let message = world
        .parent()
        .messages
        .iter()
        .find(|m| m.id == wake.user_message_id)
        .unwrap();
    assert_eq!(
        message.text,
        format!(
            "Delegated task {id} (Bug hunt) in child thread {child} [completed]. Use task_status with taskId {id} to read the result.",
            id = task_id(),
            child = child_id()
        )
    );
    // The result itself is still on the task.
    assert_eq!(
        world.parent().subagents[0].result.as_deref(),
        Some(big.as_str())
    );
}

#[test]
fn results_share_the_16kb_budget_in_order() {
    let tasks: Vec<_> = (0..2)
        .map(|n| kiln_protocol::orchestration::Subagent {
            result: Some("y".repeat(9_000)),
            id: format!("task-{n}").into(),
            status: ItemStatus::Completed,
            ..sample_task()
        })
        .collect();
    let text = kiln_domain::wake_text(&["task-0".into(), "task-1".into()], &tasks);
    assert!(text.starts_with("Delegated task task-0 (Bug hunt) in child thread "));
    assert!(text.contains("[completed]:\nyyy"));
    assert!(text.ends_with("[completed]. Use task_status with taskId task-1 to read the result."));
    assert_eq!(kiln_domain::WAKE_INLINE_BYTES, 16_000);
}

fn sample_task() -> kiln_protocol::orchestration::Subagent {
    let world = {
        let mut w = World::with_running_parent();
        w.dispatch(delegate_command(Some("always"))).unwrap();
        w
    };
    world.parent().subagents[0].clone()
}

#[test]
fn a_settled_only_task_does_not_wake_while_the_spawning_run_is_live() {
    let mut world = finished_child("settled_only", "quiet");
    let plan = world.settle_child().unwrap();
    assert!(!plan.events.is_empty());
    assert_eq!(world.parent().runs.len(), 1, "no wake run");
    let task = &world.parent().subagents[0];
    assert_eq!(task.status, ItemStatus::Completed);
    assert!(task.completion_delivery.is_none());
    assert!(world.parent().runs[0].delegated_completion.is_none());
}

#[test]
fn switching_a_finished_task_to_always_wakes_the_parent() {
    let mut world = finished_child("settled_only", "late");
    world.settle_child().unwrap();
    world
        .dispatch(json!({
            "type": "delegated_task.wake-policy", "commandId": "c-wake",
            "parentThreadId": PARENT, "taskId": task_id(), "completionWake": "always",
        }))
        .unwrap();
    assert_eq!(wake_run(&world).status, RunStatus::Queued);
    assert_eq!(
        world.parent().subagents[0].completion_wake,
        Some(CompletionWake::Always)
    );
}

#[test]
fn a_failed_child_reports_its_failure() {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);
    child_finishes(
        &mut world,
        TurnOutcome::Failed(kiln_protocol::orchestration::ProviderFailure {
            class: kiln_protocol::orchestration::ProviderFailureClass::Unknown,
            message: "boom".into(),
            code: None,
            retryable: None,
            reset_at: None,
            verification_url: None,
        }),
    );
    world.settle_child().unwrap();
    let task = &world.parent().subagents[0];
    assert_eq!(task.status, ItemStatus::Failed);
    assert!(
        task.result
            .as_deref()
            .unwrap()
            .contains("Child task ended with status failed")
            || task.result.as_deref().unwrap().contains("boom")
    );
}

// --- slice 3: reading the result acknowledges it ---------------------------------------------

fn ack_command(id: &str) -> Value {
    json!({
        "type": "delegated_task.completion-delivery.acknowledge", "commandId": id,
        "parentThreadId": PARENT, "taskId": task_id(), "observedByRunId": null,
    })
}

#[test]
fn reading_the_result_cancels_the_queued_wake_so_it_never_duplicates() {
    let mut world = finished_child("always", "answer");
    world.settle_child().unwrap();
    assert_eq!(wake_run(&world).status, RunStatus::Queued);

    world.dispatch(ack_command("c-ack")).unwrap();

    let task = &world.parent().subagents[0];
    assert_eq!(
        task.completion_delivery.as_ref().unwrap().state,
        CompletionDeliveryState::Acknowledged
    );
    assert_eq!(wake_run(&world).status, RunStatus::Cancelled);
    let cohort = world.parent().runs[0]
        .delegated_completion
        .as_ref()
        .unwrap();
    assert!(cohort.delivery.is_none());
    // Reading again is a harmless no-op.
    world.dispatch(ack_command("c-ack-2")).unwrap();
    assert_eq!(
        world.parent().subagents[0]
            .completion_delivery
            .as_ref()
            .unwrap()
            .state,
        CompletionDeliveryState::Acknowledged
    );
}

#[test]
fn acknowledging_a_finished_settled_only_task_leaves_no_wake_for_later() {
    let mut world = finished_child("settled_only", "x");
    world.settle_child().unwrap();
    world.dispatch(ack_command("c-ack")).unwrap();
    // A later switch to always finds nothing to deliver.
    world
        .dispatch(json!({
            "type": "delegated_task.wake-policy", "commandId": "c-wake",
            "parentThreadId": PARENT, "taskId": task_id(), "completionWake": "always",
        }))
        .unwrap();
    assert_eq!(world.parent().runs.len(), 1);
}

#[test]
fn acknowledging_an_unknown_task_is_rejected() {
    let mut world = World::with_running_parent();
    let rejection = world.dispatch(ack_command("c-ack")).unwrap_err();
    assert!(
        rejection
            .to_string()
            .contains("is not an app-owned task of thread thread-1")
    );
}

// --- slice 4: cancelling stops the child, with no wake -----------------------------------------

#[test]
fn cancelling_stops_the_child_and_the_parent_is_not_woken() {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);

    // task_cancel: dispose the delivery, then stop the child.
    world
        .dispatch(json!({
            "type": "delegated_task.completion-delivery.dispose", "commandId": "c-dispose",
            "parentThreadId": PARENT, "taskId": task_id(),
        }))
        .unwrap();
    let plan = world
        .dispatch(json!({"type": "thread.stop", "commandId": "c-stop", "threadId": child_id()}))
        .unwrap();
    assert!(
        plan.effects
            .iter()
            .any(|e| matches!(e.request, kiln_domain::Effect::ProviderTurnInterrupt { .. }))
    );

    // The provider confirms the interrupt.
    child_finishes(&mut world, TurnOutcome::Interrupted);
    world.settle_child().unwrap();

    let task = &world.parent().subagents[0];
    assert_eq!(task.status, ItemStatus::Interrupted);
    assert_eq!(
        task.completion_delivery.as_ref().unwrap().state,
        CompletionDeliveryState::Disposed
    );
    assert_eq!(world.parent().runs.len(), 1, "no wake run");
}

/// T3 ends only provider-native subagents with the run (`cascadeTerminalizeRunOwnedSubagents`):
/// a delegated task runs in its own thread, and the shell's tally keeps the parent in Working.
#[test]
fn a_delegated_task_stays_open_when_its_parents_run_ends() {
    for outcome in [TurnOutcome::Completed, TurnOutcome::Interrupted] {
        let mut world = World::with_running_parent();
        world.dispatch(delegate_command(Some("always"))).unwrap();
        child_started(&mut world);
        let now = world.now();
        let plan = ingest(
            &ProviderInput::TurnCompleted {
                run_id: parent_run(),
                outcome,
            },
            &world.threads[&ThreadId::from(PARENT)],
            &world.caps,
            now,
            &mut world.ids,
        )
        .unwrap();
        world.commit(&plan);

        let statuses = |world: &World| {
            let parent = world.parent();
            let node = parent.nodes.iter().find(|n| n.id == task_id()).unwrap();
            let item = parent
                .turn_items
                .iter()
                .filter_map(|item| item.known())
                .find(|item| item.node_id.as_ref() == Some(&task_id()))
                .unwrap();
            (node.status, item.status)
        };
        assert_eq!(statuses(&world), (NodeStatus::Running, ItemStatus::Running));
        let shell = kiln_domain::thread_shell(world.parent());
        assert_eq!(shell.active_run_id, None);
        assert_eq!(shell.running_subagent_count, Some(1));

        child_says(&mut world, "Found it.");
        child_finishes(&mut world, TurnOutcome::Completed);
        world.settle_child().unwrap();
        assert_eq!(
            statuses(&world),
            (NodeStatus::Completed, ItemStatus::Completed)
        );
        let shell = kiln_domain::thread_shell(world.parent());
        assert_eq!(shell.running_subagent_count, None);
    }
}

// --- slice 5: waiting_for_children ---------------------------------------------------------------

#[test]
fn a_finished_child_with_live_grandchild_work_waits_for_children_and_wakes_nobody() {
    let mut world = finished_child("always", "partial");
    // The child itself delegated and that task is still running.
    let mut grandchild = sample_task();
    grandchild.id = NodeId::from("grandchild-task");
    grandchild.status = ItemStatus::Running;
    let child = world.threads.get_mut(&child_id()).unwrap();
    child.subagents.push(grandchild);

    assert_eq!(work_state(world.child()), WorkState::WaitingForChildren);
    assert!(world.settle_child().unwrap().events.is_empty());
    assert!(world.parent().subagents[0].result.is_none());

    // Once the grandchild is done the child's result is available again.
    world.threads.get_mut(&child_id()).unwrap().subagents[0].status = ItemStatus::Completed;
    assert_eq!(work_state(world.child()), WorkState::ResultAvailable);
    world.settle_child().unwrap();
    assert_eq!(world.parent().subagents[0].status, ItemStatus::Completed);
}

#[test]
fn the_task_snapshot_reports_status_work_state_and_summary() {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    let snapshot = kiln_domain::task_snapshot(world.parent(), world.child(), &task_id()).unwrap();
    assert_eq!(snapshot.status, kiln_domain::TaskStatus::Starting);
    assert_eq!(snapshot.work_state, WorkState::Working);
    assert_eq!(snapshot.child_run_id, Some(ids::run(&child_id(), 1)));
    assert!(snapshot.summary.is_none());

    child_started(&mut world);
    assert_eq!(
        kiln_domain::task_snapshot(world.parent(), world.child(), &task_id())
            .unwrap()
            .status,
        kiln_domain::TaskStatus::Running
    );
    child_says(&mut world, "ok");
    child_finishes(&mut world, TurnOutcome::Completed);
    world.settle_child().unwrap();
    let snapshot = kiln_domain::task_snapshot(world.parent(), world.child(), &task_id()).unwrap();
    assert_eq!(snapshot.status, kiln_domain::TaskStatus::Completed);
    assert_eq!(snapshot.work_state, WorkState::ResultAvailable);
    assert_eq!(snapshot.summary.as_deref(), Some("ok"));
    assert_eq!(
        snapshot.latest_terminal_status,
        Some(kiln_domain::TaskStatus::Completed)
    );
    assert!(kiln_domain::task_snapshot(world.parent(), world.child(), &"nope".into()).is_none());
}

// --- the wake's own run ending ------------------------------------------------------------------

impl World {
    fn ingest_parent(&mut self, input: ProviderInput) {
        self.clock_ms += 1000;
        let now = self.now();
        let plan = ingest(
            &input,
            &self.threads[&ThreadId::from(PARENT)],
            &self.caps,
            now,
            &mut self.ids,
        )
        .expect("parent ingest");
        self.commit(&plan);
    }

    fn wake_settled(&mut self, ordinal: u64) -> Plan {
        self.clock_ms += 1000;
        let now = self.now();
        let plan = wake_settled(
            &self.threads[&ThreadId::from(PARENT)],
            &ids::run(&ThreadId::from(PARENT), ordinal),
            &self.caps,
            now,
            &mut self.ids,
        )
        .unwrap();
        self.commit(&plan);
        plan
    }

    /// The parent's first turn ends and the queued wake becomes its second run, started.
    fn wake_starts(&mut self) {
        self.ingest_parent(ProviderInput::TurnCompleted {
            run_id: parent_run(),
            outcome: TurnOutcome::Completed,
        });
        self.ingest_parent(support::capture_landed(1));
        assert_eq!(wake_run(self).status, RunStatus::Starting);
        self.ingest_parent(turn_started(2));
    }
}

fn delivery_state(world: &World) -> CompletionDeliveryState {
    world.parent().subagents[0]
        .completion_delivery
        .as_ref()
        .unwrap()
        .state
}

#[test]
fn a_wake_that_completes_delivers_its_tasks() {
    let mut world = finished_child("always", "answer");
    world.settle_child().unwrap();
    world.wake_starts();
    // Still running: nothing to settle yet.
    assert!(world.wake_settled(2).events.is_empty());

    world.ingest_parent(support::turn_ended(2, TurnOutcome::Completed));
    world.wake_settled(2);

    assert_eq!(delivery_state(&world), CompletionDeliveryState::Delivered);
    assert!(
        world.parent().runs[0]
            .delegated_completion
            .as_ref()
            .unwrap()
            .delivery
            .is_none()
    );
    // Settling again changes nothing, and the task no longer holds its parent's completion.
    assert!(world.wake_settled(2).events.is_empty());
}

#[test]
fn an_interrupted_wake_offers_its_results_again() {
    let mut world = finished_child("always", "answer");
    world.settle_child().unwrap();
    world.wake_starts();

    world.ingest_parent(support::turn_ended(2, TurnOutcome::Interrupted));
    world.wake_settled(2);

    // The result was not delivered, so it goes into a fresh wake.
    assert_eq!(delivery_state(&world), CompletionDeliveryState::Claimed);
    let again = world
        .parent()
        .runs
        .iter()
        .find(|run| run.ordinal == 3)
        .expect("a second wake run");
    assert_eq!(again.status, RunStatus::Starting);
    let cohort = world.parent().runs[0]
        .delegated_completion
        .as_ref()
        .unwrap();
    assert_eq!(cohort.delivery.as_ref().unwrap().generation, 2);
    assert_eq!(cohort.next_generation, 3);
}

fn usage_limit_failure() -> kiln_protocol::orchestration::ProviderFailure {
    serde_json::from_value(json!({
        "class": "usage_limit", "message": "Claude API rate limit reached. Try again later.",
        "code": "api_error_429", "retryable": true, "resetAt": "2026-12-03T16:40:00.000Z"
    }))
    .unwrap()
}

fn wakes_carrying_the_task(world: &World) -> usize {
    world
        .parent()
        .messages
        .iter()
        .filter(|message| {
            message
                .delegated_completion
                .as_ref()
                .is_some_and(|wake| wake.task_ids.contains(&task_id()))
        })
        .count()
}

/// ORC5: a wake that fails (a usage limit) still delivered its message, as T3's
/// `finalizeDelegatedCompletionDelivery` reads it: only a cancelled wake is offered again.
/// Offering it again started a run that failed on the same limit, in a loop.
#[test]
fn a_wake_that_fails_on_the_usage_limit_delivers_its_tasks_and_offers_no_new_wake() {
    let mut world = finished_child("always", "answer");
    world.settle_child().unwrap();
    world.wake_starts();

    world.ingest_parent(support::turn_ended(
        2,
        TurnOutcome::Failed(usage_limit_failure()),
    ));
    world.wake_settled(2);

    assert_eq!(delivery_state(&world), CompletionDeliveryState::Delivered);
    assert!(
        !world.parent().runs.iter().any(|run| run.ordinal == 3),
        "no second wake run: {:?}",
        world
            .parent()
            .runs
            .iter()
            .map(|r| r.status)
            .collect::<Vec<_>>()
    );
    assert!(
        world.parent().runs[0]
            .delegated_completion
            .as_ref()
            .unwrap()
            .delivery
            .is_none()
    );
    assert_eq!(wakes_carrying_the_task(&world), 1);
}

/// Settling is replayed after a restart; a result already delivered is never woken again.
#[test]
fn replaying_settlement_after_a_failed_wake_delivers_the_result_only_once() {
    let mut world = finished_child("always", "answer");
    world.settle_child().unwrap();
    world.wake_starts();
    world.ingest_parent(support::turn_ended(
        2,
        TurnOutcome::Failed(usage_limit_failure()),
    ));
    world.wake_settled(2);

    for _ in 0..3 {
        assert!(world.settle_child().unwrap().events.is_empty());
        assert!(world.wake_settled(2).events.is_empty());
    }
    assert_eq!(wakes_carrying_the_task(&world), 1);
    assert_eq!(world.parent().runs.len(), 2);
}

#[test]
fn an_ordinary_run_ending_settles_nothing() {
    let mut world = World::with_running_parent();
    world.ingest_parent_done();
    assert!(world.wake_settled(1).events.is_empty());
}

// --- slice 6: follow-ups to a finished child (ORC2) --------------------------------------------

impl World {
    /// Decides a `message.dispatch` on the child, then the follow-up step the server runs in the
    /// same commit (`recordSubagentFollowup`).
    fn send_to_child(&mut self, command: Value) -> Plan {
        let command: Command = serde_json::from_value(command).expect("command decodes");
        self.clock_ms += 1000;
        let now = self.now();
        let mut plan = decide(
            &command,
            Some(&self.threads[&child_id()]),
            &self.caps,
            now,
            &mut self.ids,
        )
        .expect("child dispatch");
        let follow_up = subagent_follow_up(
            &command,
            &plan,
            &self.threads[&child_id()],
            &self.threads[&ThreadId::from(PARENT)],
            &self.caps,
            now,
            &mut self.ids,
        )
        .expect("follow-up");
        plan.events.extend(follow_up.events);
        plan.effects.extend(follow_up.effects);
        self.commit(&plan);
        plan
    }
}

fn child_turn_started(world: &mut World, ordinal: u64) {
    let child = child_id();
    let driver = world.caps.driver.clone();
    world.ingest_child(ProviderInput::TurnStarted(kiln_domain::TurnStarted {
        run_id: ids::run(&child, ordinal),
        provider_turn_id: ids::provider_turn(&driver, &format!("child-turn-{ordinal}")),
        native_turn_ref: None,
        native_thread_ref: None,
        provider_session: None,
    }));
}

fn child_turn_says(world: &mut World, ordinal: u64, text: &str) {
    let child = child_id();
    let driver = world.caps.driver.clone();
    let run = ids::run(&child, ordinal);
    let native = format!("child-answer-{ordinal}");
    let item = serde_json::from_value(json!({
        "id": ids::turn_item_from_provider_item(&driver, &native),
        "threadId": child, "runId": run, "nodeId": ids::root_node(&run),
        "providerThreadId": null,
        "providerTurnId": ids::provider_turn(&driver, &format!("child-turn-{ordinal}")),
        "nativeItemRef": null, "parentItemId": null, "ordinal": 0, "status": "completed",
        "title": null, "startedAt": "2026-11-27T21:42:06.000Z", "completedAt": null,
        "updatedAt": "2026-11-27T21:42:06.000Z",
        "type": "assistant_message",
        "messageId": ids::message_from_provider_item(&driver, &native),
        "text": text, "streaming": false,
    }))
    .unwrap();
    world.ingest_child(ProviderInput::ItemUpdated {
        run_id: run,
        item,
        message: None,
    });
}

fn child_turn_ends(world: &mut World, ordinal: u64, outcome: TurnOutcome) {
    let run_id = ids::run(&child_id(), ordinal);
    world.ingest_child(ProviderInput::TurnCompleted { run_id, outcome });
}

const FOLLOW_UP_COMMAND: &str = "c-follow-up";

fn follow_up_id() -> NodeId {
    ids::delegated_task_node(&CommandId::from(FOLLOW_UP_COMMAND))
}

/// `t3_thread_send` from the parent to the child.
fn parent_sends(command_id: &str, text: &str, mode: &str) -> Value {
    json!({
        "type": "message.dispatch", "createdBy": "agent", "creationSource": "mcp",
        "commandId": command_id, "threadId": child_id(),
        "messageId": format!("message:{command_id}"), "text": text, "attachments": [],
        "senderThreadId": PARENT, "dispatchMode": {"type": mode},
    })
}

/// The bug: the child's run was interrupted (a server restart) and its task reported so.
fn interrupted_child() -> World {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);
    child_finishes(&mut world, TurnOutcome::Interrupted);
    world.settle_child().unwrap();
    assert_eq!(world.parent().subagents[0].status, ItemStatus::Interrupted);
    world
}

fn child_run(world: &World, ordinal: u64) -> &kiln_protocol::orchestration::Run {
    world
        .child()
        .runs
        .iter()
        .find(|run| run.ordinal == ordinal)
        .expect("child run")
}

fn subagent<'a>(world: &'a World, id: &NodeId) -> &'a kiln_protocol::orchestration::Subagent {
    world
        .parent()
        .subagents
        .iter()
        .find(|task| &task.id == id)
        .expect("task")
}

#[test]
fn a_send_to_a_finished_child_creates_a_follow_up_task_on_the_parent() {
    let mut world = interrupted_child();

    world.send_to_child(parent_sends(
        FOLLOW_UP_COMMAND,
        "carry on",
        "start_immediately",
    ));

    // The child's new run belongs to a new task.
    let run = child_run(&world, 2);
    assert_eq!(run.delegated_task_id.as_ref(), Some(&follow_up_id()));
    // The parent records it on its live run, as `delegate_task` would, and always wakes for it.
    let task = subagent(&world, &follow_up_id());
    assert_eq!(task.run_id.as_ref(), Some(&parent_run()));
    assert_eq!(task.parent_node_id, ids::root_node(&parent_run()));
    assert_eq!(task.child_thread_id.as_ref(), Some(&child_id()));
    assert_eq!(task.prompt, "carry on");
    assert_eq!(task.title.as_deref(), Some("Bug hunt"));
    assert_eq!(task.completion_wake, Some(CompletionWake::Always));
    assert_eq!(
        task.completion_delivery.as_ref().unwrap().state,
        CompletionDeliveryState::Pending
    );
    assert_eq!(task.status, ItemStatus::Running);
    assert!(task.result.is_none());
    let parent = world.parent();
    assert!(parent.nodes.iter().any(|node| node.id == follow_up_id()
        && node.kind == kiln_protocol::orchestration::NodeKind::Subagent));
    assert!(
        parent
            .turn_items
            .iter()
            .filter_map(|item| item.known())
            .any(|item| {
                matches!(&item.body, TurnItemBody::Subagent(s) if s.subagent_id == follow_up_id())
            })
    );
    // The original task keeps its result.
    assert_eq!(subagent(&world, &task_id()).status, ItemStatus::Interrupted);

    // The task reports the follow-up's run, not the child's first one.
    let snapshot =
        kiln_domain::task_snapshot(world.parent(), world.child(), &follow_up_id()).unwrap();
    assert_eq!(snapshot.child_run_id.as_ref(), Some(&run.id));
    assert_eq!(snapshot.work_state, WorkState::Working);
}

#[test]
fn a_finished_follow_up_records_its_result_and_wakes_the_parent() {
    let mut world = interrupted_child();
    world.send_to_child(parent_sends(
        FOLLOW_UP_COMMAND,
        "carry on",
        "start_immediately",
    ));
    child_turn_started(&mut world, 2);
    child_turn_says(&mut world, 2, "fixed it");
    child_turn_ends(&mut world, 2, TurnOutcome::Completed);

    world.settle_child().unwrap();

    let task = subagent(&world, &follow_up_id());
    assert_eq!(task.status, ItemStatus::Completed);
    assert_eq!(task.result.as_deref(), Some("fixed it"));
    // The wake carries it: the first result's wake is still queued, so it joins that one.
    let wake = wake_run(&world);
    assert_eq!(wake.status, RunStatus::Queued);
    let message = world
        .parent()
        .messages
        .iter()
        .find(|m| m.id == wake.user_message_id)
        .unwrap();
    assert!(
        message
            .delegated_completion
            .as_ref()
            .unwrap()
            .task_ids
            .contains(&follow_up_id())
    );
    assert!(message.text.contains("fixed it"), "{}", message.text);
    let snapshot =
        kiln_domain::task_snapshot(world.parent(), world.child(), &follow_up_id()).unwrap();
    assert_eq!(snapshot.work_state, WorkState::ResultAvailable);
    assert_eq!(snapshot.summary.as_deref(), Some("fixed it"));
    // Settling again changes nothing.
    assert!(world.settle_child().unwrap().events.is_empty());
}

/// TASK1, from the live data: limit recovery sent "Continue where you left off." to a child the
/// usage limit had stopped, making a follow-up task, and the provider process then failed to
/// start, so the follow-up's only run failed with no `startedAt`. The task stayed Working for
/// hours ("Running 9h 47m") and never woke the parent.
#[test]
fn a_follow_up_whose_run_fails_before_it_starts_settles_as_failed() {
    let mut world = interrupted_child();
    world.send_to_child(parent_sends(
        FOLLOW_UP_COMMAND,
        "Continue where you left off.",
        "start_immediately",
    ));
    child_turn_ends(
        &mut world,
        2,
        TurnOutcome::Failed(kiln_protocol::orchestration::ProviderFailure {
            class: kiln_protocol::orchestration::ProviderFailureClass::ProviderError,
            message: "failed to start the provider process: claude: No such file or directory"
                .into(),
            code: None,
            retryable: None,
            reset_at: None,
            verification_url: None,
        }),
    );
    assert!(child_run(&world, 2).started_at.is_none());

    world.settle_child().unwrap();

    let task = subagent(&world, &follow_up_id());
    assert_eq!(task.status, ItemStatus::Failed);
    assert!(
        task.result
            .as_deref()
            .is_some_and(|r| r.contains("failed to start the provider process")),
        "{:?}",
        task.result
    );
    let snapshot =
        kiln_domain::task_snapshot(world.parent(), world.child(), &follow_up_id()).unwrap();
    assert_eq!(snapshot.work_state, WorkState::ResultAvailable);
    assert_eq!(snapshot.status, kiln_domain::TaskStatus::Failed);
    // The parent is woken for it, once.
    assert!(world.settle_child().unwrap().events.is_empty());
}

#[test]
fn a_follow_up_after_the_wake_was_delivered_wakes_the_parent_again() {
    let mut world = interrupted_child();
    // The first wake runs and completes; the parent's spawning run is over.
    world.wake_starts();
    world.ingest_parent(support::turn_ended(2, TurnOutcome::Completed));
    world.ingest_parent(support::capture_landed(2));
    world.wake_settled(2);
    // A later parent turn (3) sends the follow-up.
    let now = world.now();
    let plan = decide(
        &serde_json::from_value(dispatch_message(
            "m3",
            "resume it",
            json!({"type": "start_immediately"}),
        ))
        .unwrap(),
        world.threads.get(&ThreadId::from(PARENT)),
        &world.caps,
        now,
        &mut world.ids,
    )
    .unwrap();
    world.commit(&plan);
    world.ingest_parent(support::turn_started(3));

    world.send_to_child(parent_sends(
        FOLLOW_UP_COMMAND,
        "carry on",
        "start_immediately",
    ));
    let owner = ids::run(&ThreadId::from(PARENT), 3);
    assert_eq!(
        subagent(&world, &follow_up_id()).run_id.as_ref(),
        Some(&owner)
    );
    child_turn_started(&mut world, 2);
    child_turn_says(&mut world, 2, "fixed it");
    child_turn_ends(&mut world, 2, TurnOutcome::Completed);
    world.ingest_parent(support::turn_ended(3, TurnOutcome::Completed));

    world.settle_child().unwrap();

    let wake = world
        .parent()
        .runs
        .iter()
        .find(|run| run.ordinal == 4)
        .expect("a wake for the follow-up");
    let message = world
        .parent()
        .messages
        .iter()
        .find(|m| m.id == wake.user_message_id)
        .unwrap();
    assert_eq!(
        message.delegated_completion.as_ref().unwrap().task_ids,
        vec![follow_up_id()]
    );
}

#[test]
fn a_wake_into_the_child_adopts_its_open_follow_up() {
    let mut world = interrupted_child();
    world.send_to_child(parent_sends(
        FOLLOW_UP_COMMAND,
        "carry on",
        "start_immediately",
    ));
    child_turn_started(&mut world, 2);

    // A provider notification queues a run behind the follow-up's.
    world.send_to_child(json!({
        "type": "message.dispatch", "createdBy": "agent", "creationSource": "server",
        "commandId": "c-notify", "threadId": child_id(), "messageId": "message:notify",
        "text": "background job done", "attachments": [],
        "notification": {"source": {"kind": "background_task"}, "outcome": "completed",
                         "summary": "background job done"},
        "dispatchMode": {"type": "queue_after_active"},
    }));

    assert_eq!(
        child_run(&world, 3).delegated_task_id.as_ref(),
        Some(&follow_up_id())
    );
    assert_eq!(world.parent().subagents.len(), 2, "no new task");
}

#[test]
fn a_run_the_child_queues_for_itself_continues_its_task() {
    let mut world = interrupted_child();
    world.send_to_child(parent_sends(
        FOLLOW_UP_COMMAND,
        "carry on",
        "start_immediately",
    ));
    child_turn_started(&mut world, 2);

    let plan = world.send_to_child(json!({
        "type": "message.dispatch", "createdBy": "agent", "creationSource": "mcp",
        "commandId": "c-self", "threadId": child_id(), "messageId": "message:self",
        "text": "next step", "attachments": [], "senderThreadId": child_id(),
        "dispatchMode": {"type": "queue_after_active"},
    }));

    assert_eq!(
        child_run(&world, 3).delegated_task_id.as_ref(),
        Some(&follow_up_id())
    );
    assert!(
        plan.events
            .iter()
            .all(|event| event.thread_id == child_id())
    );
    assert_eq!(world.parent().subagents.len(), 2);
}

#[test]
fn a_send_while_the_original_task_is_open_makes_no_follow_up() {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);

    let plan = world.send_to_child(parent_sends("c-more", "also this", "queue_after_active"));

    assert!(
        plan.events
            .iter()
            .all(|event| event.thread_id == child_id())
    );
    assert_eq!(child_run(&world, 2).delegated_task_id, None);
    assert_eq!(world.parent().subagents.len(), 1);
}

#[test]
fn a_send_from_another_thread_makes_no_follow_up() {
    let mut world = interrupted_child();
    let mut command = parent_sends("c-other", "hi", "start_immediately");
    command["senderThreadId"] = json!("thread-other");

    let plan = world.send_to_child(command);

    assert!(
        plan.events
            .iter()
            .all(|event| event.thread_id == child_id())
    );
    assert_eq!(child_run(&world, 2).delegated_task_id, None);
}

// --- ORC4: a wake shows as a notification, the provider gets the detail ----------------------

/// The parent's turn item for the wake run's input.
fn wake_item(world: &World) -> &kiln_protocol::orchestration::KnownTurnItem {
    let id = ids::user_turn_item(&wake_run(world).user_message_id);
    world
        .parent()
        .turn_items
        .iter()
        .filter_map(|i| i.known())
        .find(|i| i.id == id)
        .expect("the wake's input item")
}

fn land_parent_turn(world: &mut World) {
    world.ingest_parent_done();
    let now = world.now();
    let plan = ingest(
        &support::capture_landed(1),
        &world.threads[&ThreadId::from(PARENT)],
        &world.caps,
        now,
        &mut world.ids,
    )
    .unwrap();
    world.commit(&plan);
}

#[test]
fn a_wake_starting_on_an_idle_parent_is_a_notification_item_not_a_user_message() {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);
    child_says(&mut world, "the bug is in foo.rs");
    child_finishes(&mut world, TurnOutcome::Completed);
    land_parent_turn(&mut world);
    world.settle_child().unwrap();

    let item = serde_json::to_value(wake_item(&world)).unwrap();
    assert_eq!(item["type"], "notification");
    assert_eq!(item["outcome"], "completed");
    assert_eq!(item["summary"], "Delegated task \"Bug hunt\" finished");
    assert_eq!(
        item["source"],
        json!({"kind": "delegated_task", "taskIds": [task_id()], "childThreadId": child_id()})
    );
    assert!(item.get("text").is_none() && item.get("messageId").is_none());
    // The message (the provider's input) keeps the full detail.
    let message = world
        .parent()
        .messages
        .iter()
        .find(|m| m.id == wake_run(&world).user_message_id)
        .unwrap();
    assert!(message.text.ends_with("[completed]:\nthe bug is in foo.rs"));
}

#[test]
fn a_queued_wake_becomes_a_notification_item_when_it_starts() {
    let mut world = finished_child("always", "done");
    world.settle_child().unwrap();
    assert_eq!(wake_run(&world).status, RunStatus::Queued);
    land_parent_turn(&mut world);
    assert_ne!(wake_run(&world).status, RunStatus::Queued);
    assert!(matches!(
        &wake_item(&world).body,
        TurnItemBody::Notification(n) if n.summary == "Delegated task \"Bug hunt\" finished"
    ));
}

#[test]
fn completion_notification_summaries_follow_t3() {
    use kiln_domain::completion_notification;
    use kiln_protocol::orchestration::{DelegatedCompletionRef, NotificationOutcome};
    let base = sample_task();
    let task = |id: &str, title: Option<&str>, status: ItemStatus| {
        kiln_protocol::orchestration::Subagent {
            id: id.into(),
            title: title.map(str::to_owned),
            prompt: format!("{id} prompt\nsecond line"),
            status,
            ..base.clone()
        }
    };
    let reference = |ids: &[&str]| DelegatedCompletionRef {
        parent_run_id: base.run_id.clone().unwrap(),
        generation: 1,
        task_ids: ids.iter().map(|&id| NodeId::from(id)).collect(),
    };
    let tasks = vec![
        task("a", Some("Review src/math.ts"), ItemStatus::Completed),
        task("b", Some("Write tests"), ItemStatus::Completed),
        task("c", None, ItemStatus::Failed),
        task("d", Some(" "), ItemStatus::Interrupted),
    ];

    let one = completion_notification(&reference(&["a"]), &tasks);
    assert_eq!(
        one.summary,
        "Delegated task \"Review src/math.ts\" finished"
    );
    assert_eq!(one.outcome, NotificationOutcome::Completed);
    // No title: the prompt's first line.
    let failed = completion_notification(&reference(&["c"]), &tasks);
    assert_eq!(failed.summary, "Delegated task \"c prompt\" failed");
    assert_eq!(failed.outcome, NotificationOutcome::Failed);
    let stopped = completion_notification(&reference(&["d"]), &tasks);
    assert_eq!(stopped.summary, "Delegated task \"d prompt\" stopped");
    assert_eq!(stopped.outcome, NotificationOutcome::Cancelled);
    // An unknown task: no label, outcome unknown.
    let unknown = completion_notification(&reference(&["zz"]), &tasks);
    assert_eq!(unknown.summary, "Delegated task finished");
    assert_eq!(unknown.outcome, NotificationOutcome::Unknown);
    assert_eq!(
        unknown.source,
        json!({"kind": "delegated_task", "taskIds": ["zz"]})
    );

    // Several: counted out of what the run delegated, labels listed, no childThreadId.
    let two = completion_notification(&reference(&["a", "b"]), &tasks);
    assert_eq!(
        two.summary,
        "2 of 4 delegated tasks finished: Review src/math.ts, Write tests"
    );
    assert_eq!(
        two.source,
        json!({"kind": "delegated_task", "taskIds": ["a", "b"]})
    );
    let all = completion_notification(&reference(&["a", "b", "c", "d"]), &tasks);
    assert_eq!(
        all.summary,
        "4 delegated tasks failed: Review src/math.ts, Write tests, c prompt, d prompt"
    );

    // Long labels are cut to 80 characters.
    let long = vec![task("e", Some(&"a".repeat(100)), ItemStatus::Completed)];
    assert_eq!(
        completion_notification(&reference(&["e"]), &long).summary,
        format!("Delegated task \"{}…\" finished", "a".repeat(79))
    );
}

/// T3's own `notificationTurnItem` output (`delegated_completion_notice.json`): the wake's
/// user-message item becomes this notification, byte for byte (key order included).
#[test]
fn completion_notification_items_match_t3_fixture() {
    use kiln_protocol::orchestration::{DelegatedCompletionRef, Subagent, TurnItem};
    let fixture: Value = serde_json::from_str(include_str!(
        "../../kiln-protocol/tests/fixtures/delegated_completion_notice.json"
    ))
    .unwrap();
    let base = sample_task();
    let tasks: Vec<Subagent> = fixture["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| Subagent {
            id: t["id"].as_str().unwrap().into(),
            run_id: Some(t["runId"].as_str().unwrap().into()),
            title: t["title"].as_str().map(str::to_owned),
            prompt: t["prompt"].as_str().unwrap().to_owned(),
            status: serde_json::from_value(t["status"].clone()).unwrap(),
            child_thread_id: Some(t["childThreadId"].as_str().unwrap().into()),
            ..base.clone()
        })
        .collect();
    let message: TurnItem = serde_json::from_value(fixture["userMessage"].clone()).unwrap();
    for case in fixture["cases"].as_array().unwrap() {
        let completion = DelegatedCompletionRef {
            parent_run_id: fixture["parentRunId"].as_str().unwrap().into(),
            generation: 1,
            task_ids: serde_json::from_value(case["taskIds"].clone()).unwrap(),
        };
        let mut item = message.clone();
        let TurnItem::Known(known) = &mut item else {
            panic!("a known item")
        };
        std::sync::Arc::make_mut(known).body =
            TurnItemBody::Notification(kiln_domain::completion_notification(&completion, &tasks));
        assert_eq!(
            serde_json::to_string(&item).unwrap(),
            serde_json::to_string(&case["item"]).unwrap(),
            "{}",
            case["taskIds"]
        );
    }
}

// --- the model that ran -------------------------------------------------------------------------

fn child_reports(world: &mut World, model: &str) {
    let run_id = ids::run(&child_id(), 1);
    world.ingest_child(ProviderInput::TurnModel {
        run_id,
        model: model.to_owned(),
    });
}

fn child_ran(model: Option<&str>) -> World {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);
    if let Some(model) = model {
        child_reports(&mut world, model);
    }
    child_says(&mut world, "done");
    child_finishes(&mut world, TurnOutcome::Completed);
    world.settle_child().unwrap();
    world
}

fn requested_model(world: &World) -> String {
    world.child().runs[0].model_selection.model.clone()
}

#[test]
fn a_provider_that_reports_no_model_leaves_it_unsaid() {
    let world = child_ran(None);
    let run = &world.child().runs[0];
    // The requested model is not stored in its place.
    assert_eq!(world.child().provider_turns[0].model, None);
    assert_eq!(kiln_domain::executed_model(world.child(), run), None);
    let task = &world.parent().subagents[0];
    assert_eq!(task.executed_model, None);
    assert_eq!(task.result.as_deref(), Some("done"));
}

#[test]
fn a_task_that_ran_on_another_model_says_so_above_its_result() {
    let world = child_ran(Some("gpt-5.4-mini"));
    let requested = requested_model(&world);
    let task = &world.parent().subagents[0];
    assert_eq!(task.executed_model.as_deref(), Some("gpt-5.4-mini"));
    assert_eq!(
        task.result,
        Some(format!(
            "Requested model {requested}; the provider reported running gpt-5.4-mini.\n\ndone"
        ))
    );
    let snapshot = kiln_domain::task_snapshot(world.parent(), world.child(), &task_id()).unwrap();
    assert_eq!(snapshot.executed_model.as_deref(), Some("gpt-5.4-mini"));
}

#[test]
fn a_task_that_ran_on_the_requested_model_has_no_note() {
    let mut world = World::with_running_parent();
    world.dispatch(delegate_command(Some("always"))).unwrap();
    child_started(&mut world);
    let requested = requested_model(&world);
    child_reports(&mut world, &requested);
    child_says(&mut world, "done");
    child_finishes(&mut world, TurnOutcome::Completed);
    world.settle_child().unwrap();
    let task = &world.parent().subagents[0];
    assert_eq!(task.executed_model.as_ref(), Some(&requested));
    assert_eq!(task.result.as_deref(), Some("done"));
}

//! `thread.fork` and what a fork's first message and context need. Cases from T3's
//! `ThreadForkService.test.ts` and `ThreadFork.execution.test.ts`.

mod support;

use kiln_domain::{ForkDelivery, ProviderInput, Rejection, TurnOutcome, decide, fork_timeline};
use kiln_protocol::orchestration::{
    Command, ContextTransferStatus, EventBody, ProviderThreadForkedFrom, RunStatus,
    ThreadForkedFrom, ThreadProjection, ThreadRelationship, TurnItemBody, TurnItemVisibility,
};
use serde_json::{Value, json};
use support::*;

/// A thread with `turns` finished and checkpointed turns.
fn source(turns: u64) -> Harness {
    let mut h = Harness::with_thread();
    for ordinal in 1..=turns {
        h.dispatch(dispatch_message(
            &format!("m{ordinal}"),
            &format!("ask {ordinal}"),
            json!({"type": "start_immediately"}),
        ))
        .unwrap();
        turn(&mut h, ordinal);
        h.ingest(capture_landed(ordinal)).unwrap();
    }
    h
}

fn turn(h: &mut Harness, ordinal: u64) {
    h.ingest(turn_started(ordinal)).unwrap();
    h.ingest(assistant_item(
        ordinal,
        &format!("a{ordinal}"),
        &format!("answer {ordinal}"),
        false,
    ))
    .unwrap();
    h.ingest(turn_ended(ordinal, TurnOutcome::Completed))
        .unwrap();
}

fn fork_command(point: Value, patch: Value) -> Command {
    let mut command = json!({
        "type": "thread.fork", "commandId": "mcp:c1", "sourceThreadId": THREAD,
        "targetThreadId": "mcp:c1:fork", "sourcePoint": point,
        "createdBy": "agent", "creationSource": "mcp",
    });
    command
        .as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
    serde_json::from_value(command).unwrap()
}

fn fork(h: &mut Harness, point: Value, patch: Value) -> Result<kiln_domain::Plan, Rejection> {
    h.tick(1000);
    decide(
        &fork_command(point, patch),
        h.projection.as_ref(),
        &h.caps,
        h.now(),
        &mut h.ids,
    )
}

fn latest_stable() -> Value {
    json!({"type": "latest_stable"})
}

/// The fork as a projection, with its inherited rows.
fn forked(h: &mut Harness) -> ThreadProjection {
    let plan = fork(h, latest_stable(), json!({})).unwrap();
    let mut projection = None;
    for event in &plan.events {
        if let EventBody::ThreadCreated(thread) = &event.body {
            projection = Some(kiln_domain::empty_projection(
                (**thread).clone(),
                event.occurred_at,
            ));
        }
        kiln_domain::apply(projection.as_mut().unwrap(), event);
    }
    let mut projection = projection.unwrap();
    projection.visible_turn_items = fork_timeline(&projection, h.projection()).into();
    projection
}

#[test]
fn a_fork_copies_the_setup_and_leaves_the_source_state_behind() {
    let mut h = source(1);
    for command in [
        json!({"type": "thread.pin", "commandId": "pin", "threadId": THREAD}),
        json!({"type": "thread.settle", "commandId": "settle", "threadId": THREAD}),
    ] {
        h.dispatch(command).unwrap();
    }
    let plan = fork(&mut h, latest_stable(), json!({"title": "Another way"})).unwrap();
    assert_eq!(
        event_types(&plan),
        ["thread.created", "context-transfer.created"]
    );
    assert!(plan.effects.is_empty());
    assert!(
        plan.events
            .iter()
            .all(|e| e.thread_id.as_str() == "mcp:c1:fork")
    );

    let EventBody::ThreadCreated(thread) = &plan.events[0].body else {
        panic!("thread.created first");
    };
    let source = &h.projection().thread;
    assert_eq!(thread.title, "Another way");
    assert_eq!(thread.project_id, source.project_id);
    assert_eq!(thread.model_selection, source.model_selection);
    assert_eq!(thread.runtime_mode, source.runtime_mode);
    assert_eq!(thread.branch, source.branch);
    assert_eq!(thread.worktree_path, source.worktree_path);
    assert_eq!(thread.lineage.parent_thread_id, Some(source.id.clone()));
    assert_eq!(
        thread.lineage.relationship_to_parent,
        Some(ThreadRelationship::Fork)
    );
    assert_eq!(thread.lineage.root_thread_id, source.lineage.root_thread_id);
    assert_eq!(
        thread.forked_from,
        Some(ThreadForkedFrom::Run {
            thread_id: source.id.clone(),
            run_id: run_id(1),
        })
    );
    assert_eq!(thread.active_provider_thread_id, None);
    assert_eq!(thread.pinned_at, Some(None));
    assert_eq!(thread.settled_override, Some(None));
    assert_eq!(thread.last_visited_at, Some(None));
    assert_eq!(thread.title_renamed, Some(false));

    let EventBody::ContextTransferCreated(transfer) = &plan.events[1].body else {
        panic!("the transfer second");
    };
    assert_eq!(
        transfer.id.as_str(),
        "context-transfer:type:fork:source-thread:thread-1:target-thread:mcp%3Ac1%3Afork:"
            .to_owned()
            + &transfer.id.as_str()[transfer.id.as_str().len() - 36..]
    );
    assert_eq!(transfer.status, ContextTransferStatus::Pending);
    assert_eq!(transfer.source_point.run_id, Some(run_id(1)));
    assert!(transfer.source_point.checkpoint_id.is_some());
    assert_eq!(
        transfer.source_point.provider_turn_ref,
        Some(native_ref("turn-1"))
    );
    assert_eq!(
        transfer.source_point.provider_thread_ref,
        Some(native_ref("native-thread-1"))
    );
    assert_eq!(transfer.target_run_id, None);
    assert_eq!(transfer.error, None);
}

#[test]
fn an_untitled_fork_is_named_after_its_source() {
    let mut h = source(1);
    let title = format!("{} fork", h.projection().thread.title);
    let plan = fork(&mut h, latest_stable(), json!({})).unwrap();
    let EventBody::ThreadCreated(thread) = &plan.events[0].body else {
        panic!("thread.created first");
    };
    assert_eq!(thread.title, title);
}

#[test]
fn latest_stable_skips_a_completed_run_with_no_checkpoint() {
    let mut h = source(1);
    h.dispatch(dispatch_message(
        "m2",
        "ask 2",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    turn(&mut h, 2);
    let plan = fork(&mut h, latest_stable(), json!({})).unwrap();
    let EventBody::ContextTransferCreated(transfer) = &plan.events[1].body else {
        panic!("the transfer second");
    };
    assert_eq!(transfer.source_point.run_id, Some(run_id(1)));
}

#[test]
fn a_checkpoint_names_its_run() {
    let mut h = source(2);
    let checkpoint = h.run(1).checkpoint_id.clone().unwrap();
    let plan = fork(
        &mut h,
        json!({"type": "checkpoint", "checkpointId": checkpoint}),
        json!({}),
    )
    .unwrap();
    let EventBody::ContextTransferCreated(transfer) = &plan.events[1].body else {
        panic!("the transfer second");
    };
    assert_eq!(transfer.source_point.run_id, Some(run_id(1)));
}

#[test]
fn a_source_point_that_names_no_run_is_refused() {
    let mut h = source(0);
    for (point, kind) in [
        (latest_stable(), "latest_stable"),
        (json!({"type": "run", "runId": "nope"}), "run"),
        (
            json!({"type": "checkpoint", "checkpointId": "nope"}),
            "checkpoint",
        ),
    ] {
        assert_eq!(
            fork(&mut h, point, json!({})).unwrap_err().to_string(),
            format!("No stable source run was found for fork source {kind}.")
        );
    }
}

#[test]
fn an_unfinished_run_cannot_be_forked() {
    let mut h = source(0);
    h.dispatch(dispatch_message(
        "m1",
        "ask",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.ingest(turn_started(1)).unwrap();
    let run = run_id(1);
    assert_eq!(h.run_status(1), RunStatus::Running);
    assert_eq!(
        fork(&mut h, json!({"type": "run", "runId": run}), json!({}))
            .unwrap_err()
            .to_string(),
        format!(
            "Fork source run {run} is running; in-progress and rolled-back runs cannot be forked."
        )
    );
}

#[test]
fn side_chats_are_not_supported() {
    let mut h = source(1);
    let refused = fork(&mut h, latest_stable(), json!({"sideChat": true})).unwrap_err();
    assert_eq!(refused, Rejection::Unsupported("side chats".into()));
}

#[test]
fn a_fork_shows_the_source_up_to_the_fork_run_then_a_marker() {
    let mut h = source(2);
    let run = run_id(1);
    let plan = fork(&mut h, json!({"type": "run", "runId": run}), json!({})).unwrap();
    let EventBody::ThreadCreated(thread) = &plan.events[0].body else {
        panic!("thread.created first");
    };
    let fork = kiln_domain::empty_projection((**thread).clone(), h.now());
    let rows = fork_timeline(&fork, h.projection());
    let texts: Vec<String> = rows
        .iter()
        .map(|row| match &row.item.known().unwrap().body {
            TurnItemBody::UserMessage(m) => m.text.clone(),
            TurnItemBody::AssistantMessage(m) => m.text.clone(),
            TurnItemBody::Fork(_) => "<fork>".to_owned(),
            TurnItemBody::Checkpoint(_) => "<checkpoint>".to_owned(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(texts, ["ask 1", "answer 1", "<checkpoint>", "<fork>"]);
    assert_eq!(rows[0].visibility, TurnItemVisibility::Inherited);
    assert_eq!(rows[0].source_thread_id.as_str(), THREAD);
    assert_eq!(rows[3].visibility, TurnItemVisibility::Synthetic);
    assert_eq!(
        rows[3].source_item_id.as_str(),
        "turn-item:fork:mcp:c1:fork"
    );
    let marker = rows[3].item.known().unwrap();
    assert_eq!(marker.title.as_deref(), Some("Forked from conversation"));
    assert_eq!(marker.ordinal, 0);
    assert_eq!(
        rows.iter().map(|r| r.position).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
}

#[test]
fn local_rows_follow_the_inherited_ones() {
    let mut h = source(1);
    let mut fork = forked(&mut h);
    let inherited = fork.visible_turn_items.len();
    let mut item = fork.visible_turn_items[0].item.known().unwrap().clone();
    item.id = "local".into();
    item.thread_id = fork.thread.id.clone();
    item.run_id = None;
    let mut projection = fork.clone();
    std::sync::Arc::make_mut(&mut projection.turn_items).push(item.into());
    kiln_domain::refresh_visible_turn_items(&mut projection);
    fork = projection;
    assert_eq!(fork.visible_turn_items.len(), inherited + 1);
    let last = fork.visible_turn_items.last().unwrap();
    assert_eq!(last.visibility, TurnItemVisibility::Local);
    assert_eq!(last.position, inherited as u64);
}

/// A harness on the fork of a one-turn thread, as the server would hold it.
fn on_fork() -> (Harness, Harness) {
    let source = source(1);
    let h = on_fork_of(&source);
    (source, h)
}

/// A harness on a fork of `source` from its latest stable turn.
fn on_fork_of(source: &Harness) -> Harness {
    let mut at_source = Harness {
        projection: source.projection.clone(),
        ..Harness::new()
    };
    at_source.clock_ms = source.clock_ms;
    let mut h = Harness::new();
    h.clock_ms = source.clock_ms + 10_000;
    let plan = fork(&mut at_source, latest_stable(), json!({})).unwrap();
    h.commit(&plan);
    let projection = h.projection.as_mut().unwrap();
    projection.visible_turn_items = fork_timeline(projection, source.projection()).into();
    h
}

fn say(h: &mut Harness, id: &str, patch: Value) -> Result<kiln_domain::Plan, Rejection> {
    let mut command = dispatch_message(id, "carry on", json!({"type": "start_immediately"}));
    command["threadId"] = json!("mcp:c1:fork");
    command
        .as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
    h.dispatch(command)
}

fn transfer_of(h: &Harness) -> &kiln_protocol::orchestration::ContextTransfer {
    &h.projection().context_transfers[0]
}

fn run_of(h: &Harness) -> kiln_protocol::ids::RunId {
    h.projection().runs[0].id.clone()
}

#[test]
fn the_first_message_claims_the_pending_transfer_before_anything_else() {
    let (_, mut h) = on_fork();
    h.caps.fork_from = Some(kiln_protocol::orchestration::ProviderThreadForkedFrom {
        provider_thread_id: "source-provider-thread".into(),
        provider_turn_id: Some("source-turn".into()),
        checkpoint_id: None,
    });
    let plan = say(&mut h, "f1", json!({})).unwrap();
    assert_eq!(event_types(&plan)[0], "context-transfer.updated");
    let transfer = transfer_of(&h);
    assert_eq!(transfer.status, ContextTransferStatus::Pending);
    assert_eq!(transfer.target_run_id, Some(run_of(&h)));
    assert_eq!(
        transfer.target_provider_instance_id,
        Some(h.projection().thread.provider_instance_id.clone())
    );
    assert_eq!(
        h.projection().provider_threads[0].forked_from,
        h.caps.fork_from
    );
}

#[test]
fn a_fresh_session_supersedes_the_transfer() {
    let (_, mut h) = on_fork();
    say(&mut h, "f1", json!({"freshContext": true})).unwrap();
    assert_eq!(transfer_of(&h).status, ContextTransferStatus::Superseded);
    assert_eq!(
        transfer_of(&h).error.as_deref(),
        Some("Superseded by a fresh session.")
    );
    assert_eq!(h.projection().provider_threads[0].forked_from, None);
}

#[test]
fn a_scheduled_fresh_session_waits_for_the_fork_to_be_applied() {
    let (_, mut h) = on_fork();
    let refused = say(
        &mut h,
        "f1",
        json!({"freshContext": true, "scheduledTaskId": "task-1"}),
    )
    .unwrap_err();
    assert_eq!(
        refused.to_string(),
        "A fresh session can't start while a fork or merge is still being applied."
    );
}

fn delivered(source: &Harness, h: &mut Harness, delivery: ForkDelivery) -> kiln_domain::Plan {
    say(h, "f1", json!({})).unwrap();
    let _ = source;
    let run_id = run_of(h);
    h.ingest(ProviderInput::ForkResolved { run_id, delivery })
        .unwrap()
}

#[test]
fn a_native_fork_consumes_the_transfer() {
    let (source, mut h) = on_fork();
    delivered(
        &source,
        &mut h,
        ForkDelivery::Native {
            forked_from: ProviderThreadForkedFrom {
                provider_thread_id: "source-provider-thread".into(),
                provider_turn_id: None,
                checkpoint_id: None,
            },
        },
    );
    let transfer = transfer_of(&h);
    assert_eq!(transfer.status, ContextTransferStatus::Consumed);
    assert_eq!(
        transfer.resolution.as_ref().unwrap()["strategy"],
        "native_fork"
    );
    assert!(transfer.consumed_at.is_some());
    assert!(h.projection().context_handoffs.is_empty());
}

#[test]
fn a_portable_fork_hands_the_inherited_history_over() {
    let (source, mut h) = on_fork();
    let runs = source.projection().runs.clone();
    delivered(
        &source,
        &mut h,
        ForkDelivery::Portable { source_runs: runs },
    );
    let handoff = &h.projection().context_handoffs[0];
    assert_eq!(handoff.thread_id.as_str(), THREAD);
    assert_eq!(handoff.target_run_id, run_of(&h));
    let history = handoff.history.as_ref().unwrap();
    let texts: Vec<&str> = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["ask 1", "answer 1"]);
    let transfer = transfer_of(&h);
    assert_eq!(transfer.status, ContextTransferStatus::Consumed);
    assert_eq!(
        transfer.resolution,
        Some(json!({"strategy": "portable_context", "contextHandoffId": handoff.id}))
    );
    let titles: Vec<_> = h
        .item_of(|body| matches!(body, TurnItemBody::Handoff(_)))
        .iter()
        .map(|item| item.title.clone().unwrap())
        .collect();
    assert_eq!(titles, ["Fork context"]);
}

#[test]
fn a_portable_fork_leaves_out_what_the_source_cleared() {
    let mut source = source(1);
    source
        .dispatch(dispatch_message(
            "m2",
            "ask 2",
            json!({"type": "start_immediately"}),
        ))
        .unwrap();
    turn(&mut source, 2);
    source.ingest(capture_landed(2)).unwrap();
    let mut runs = source.projection().runs.clone();
    runs[1].fresh_context = Some(true);
    let mut h = on_fork_of(&source);
    delivered(
        &source,
        &mut h,
        ForkDelivery::Portable { source_runs: runs },
    );
    let history = h.projection().context_handoffs[0].history.clone().unwrap();
    let texts: Vec<&str> = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["ask 2", "answer 2"]);
}

#[test]
fn a_native_fork_that_fails_falls_back_to_the_history() {
    let (source, mut h) = on_fork();
    h.caps.fork_from = Some(kiln_protocol::orchestration::ProviderThreadForkedFrom {
        provider_thread_id: "source-provider-thread".into(),
        provider_turn_id: None,
        checkpoint_id: None,
    });
    let runs = source.projection().runs.clone();
    delivered(
        &source,
        &mut h,
        ForkDelivery::NativeFailed {
            source_runs: runs,
            reason: "gone".into(),
        },
    );
    assert_eq!(
        transfer_of(&h).status,
        ContextTransferStatus::ResolvedPortable
    );
    assert_eq!(h.projection().context_handoffs.len(), 1);
    assert_eq!(h.projection().provider_threads[0].forked_from, None);
    let notices = h.item_of(|body| matches!(body, TurnItemBody::SystemNotice(_)));
    assert_eq!(notices[0].title.as_deref(), Some("Native fork failed"));
    let TurnItemBody::SystemNotice(notice) = &notices[0].body else {
        unreachable!()
    };
    assert_eq!(
        notice.message,
        "Could not fork the source conversation natively (gone). Started a fresh session with its history."
    );
}

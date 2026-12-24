//! Switching a thread to another provider: the commands, what the next run is handed, and the
//! queue. Modelled on T3's `ProviderSwitch.integration.test.ts` and
//! `Orchestrator.control-reads.test.ts`.

mod support;

use kiln_domain::handoff::History;
use kiln_domain::{
    Effect, HandoffCaps, InstanceCaps, Plan, ProviderInput, Rejection, TurnOutcome, TurnStarted,
};
use kiln_protocol::ids::{self, ProviderDriverKind};
use kiln_protocol::orchestration::{
    ContextHandoff, ContextTransfer, EventBody, HandoffStrategy, NotificationOutcome, ProviderRef,
    ProviderSession, RunStatus, ThreadHistoryOrigin, TurnItem, TurnItemBody,
};
use serde_json::{Value, json};
use support::*;

const CODEX_SESSION: &str = "provider-session:codex:thread-1";
const CLAUDE_SESSION: &str = "provider-session:claude:thread-1";

/// The thread runs on `codex`; `claudeAgent` is there to switch to.
fn harness() -> Harness {
    let mut h = Harness::with_thread();
    for (instance, session) in [("codex", CODEX_SESSION), ("claudeAgent", CLAUDE_SESSION)] {
        h.caps.instances.insert(
            instance.into(),
            InstanceCaps {
                driver: instance.into(),
                provider_session_id: session.into(),
                handoff: HandoffCaps {
                    full: true,
                    delta: true,
                },
            },
        );
    }
    h
}

fn selection(instance: &str) -> Value {
    let model = if instance == "codex" {
        "gpt-5.5"
    } else {
        "claude-opus-5-5"
    };
    json!({"instanceId": instance, "model": model})
}

/// A message sent as the app does: it always names its model.
fn send(h: &mut Harness, id: &str, instance: &str) -> Result<Plan, Rejection> {
    send_with(h, id, instance, json!({}))
}

fn send_with(h: &mut Harness, id: &str, instance: &str, patch: Value) -> Result<Plan, Rejection> {
    let mut command = dispatch_message(id, id, json!({"type": "start_immediately"}));
    command["modelSelection"] = selection(instance);
    command
        .as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
    h.dispatch(command)
}

fn set(h: &mut Harness, kind: &str, id: &str, instance: &str) -> Result<Plan, Rejection> {
    h.dispatch(json!({"type": kind, "commandId": id, "threadId": THREAD,
        "modelSelection": selection(instance)}))
}

fn started(ordinal: u64, instance: &str) -> ProviderInput {
    let driver = ProviderDriverKind::from(instance);
    let id = if instance == "codex" {
        CODEX_SESSION
    } else {
        CLAUDE_SESSION
    };
    let mut session = fixture("stored_events.json")
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["event"]["type"] == "provider-session.attached")
        .expect("an attached session fixture")["event"]["payload"]
        .clone();
    session["id"] = json!(id);
    session["driver"] = json!(driver);
    session["providerInstanceId"] = json!(instance);
    session["status"] = json!("ready");
    let session: ProviderSession = serde_json::from_value(session).unwrap();
    let native: ProviderRef = serde_json::from_value(json!({
        "driver": instance, "nativeId": format!("native-{instance}"), "strength": "strong"}))
    .unwrap();
    ProviderInput::TurnStarted(TurnStarted {
        run_id: run_id(ordinal),
        provider_turn_id: ids::provider_turn(&driver, &format!("turn-{ordinal}")),
        native_turn_ref: None,
        native_thread_ref: Some(native),
        provider_session: Some(session),
    })
}

/// Runs the turn of a run that was just started: it answers, ends and is checkpointed.
fn finish(h: &mut Harness, ordinal: u64, instance: &str, outcome: TurnOutcome) {
    let completed = outcome == TurnOutcome::Completed;
    h.ingest(started(ordinal, instance)).unwrap();
    let native = format!("a{ordinal}");
    h.ingest(assistant_item(
        ordinal,
        &native,
        &format!("answer {ordinal}"),
        false,
    ))
    .unwrap();
    h.ingest(turn_ended(ordinal, outcome)).unwrap();
    if completed {
        h.ingest(capture_landed(ordinal)).unwrap();
    }
}

fn handoff(plan: &Plan) -> &ContextHandoff {
    plan.events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::ContextHandoffUpdated(handoff) => Some(&**handoff),
            _ => None,
        })
        .expect("a handoff")
}

fn transfer(plan: &Plan) -> &ContextTransfer {
    plan.events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::ContextTransferCreated(transfer) => Some(&**transfer),
            _ => None,
        })
        .expect("a transfer")
}

fn has_handoff(plan: &Plan) -> bool {
    event_types(plan).contains(&"context-handoff.updated")
}

/// The user texts a handoff covers, with how each run ended.
fn covered(handoff: &ContextHandoff) -> Vec<(String, String)> {
    let history: History = serde_json::from_value(handoff.history.clone().unwrap()).unwrap();
    history
        .messages
        .into_iter()
        .filter(|message| message.kind == "user_message")
        .map(|message| (message.text, message.run_status.unwrap()))
        .collect()
}

fn detached(plan: &Plan) -> Vec<&str> {
    plan.effects
        .iter()
        .filter_map(|effect| match &effect.request {
            Effect::ProviderSessionDetach {
                provider_session_id,
                ..
            } => Some(provider_session_id.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn an_active_turn_refuses_another_provider_and_allows_another_model() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    h.ingest(started(1, "codex")).unwrap();
    let before = (h.projection().clone(), h.events.len(), h.effects.len());
    for kind in ["provider.switch", "thread.model-selection.set"] {
        let refused = set(&mut h, kind, "c1", "claudeAgent").unwrap_err();
        assert_eq!(refused, Rejection::ProviderSelectionBusy(THREAD.into()));
        assert_eq!(
            refused.to_string(),
            "Thread thread-1 has an active turn. Wait for it to finish, then retry the provider selection change."
        );
    }
    assert_eq!(
        before,
        (h.projection().clone(), h.events.len(), h.effects.len())
    );
    let plan = h
        .dispatch(json!({"type": "thread.model-selection.set", "commandId": "c2",
            "threadId": THREAD, "modelSelection": {"instanceId": "codex", "model": "gpt-5.5-mini"}}))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.model-selection-updated"]);
}

#[test]
fn background_work_refuses_another_provider() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    h.caps.session_busy = true;
    for kind in ["provider.switch", "thread.model-selection.set"] {
        assert_eq!(
            set(&mut h, kind, "c1", "claudeAgent")
                .unwrap_err()
                .to_string(),
            "The current session is still running background agents or commands, and this change would end them. Wait for them to finish, or press Stop, then try again."
        );
    }
    assert_eq!(
        send(&mut h, "m2", "claudeAgent").unwrap_err().to_string(),
        "The previous provider is still running background agents or commands, and switching would end them. Wait for them to finish, or press Stop, then send the message again."
    );
    send(&mut h, "m3", "codex").expect("the same provider keeps its work");
}

#[test]
fn a_switch_moves_the_thread_and_lets_go_of_the_old_session() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);

    let plan = set(&mut h, "provider.switch", "c1", "claudeAgent").unwrap();
    assert_eq!(
        event_types(&plan),
        ["thread.provider-switched", "provider-session.detached"]
    );
    assert_eq!(
        plan.effects[0].id,
        format!("effect:c1:provider-session.detach:{CODEX_SESSION}")
    );
    assert_eq!(detached(&plan), [CODEX_SESSION]);
    let thread = &h.projection().thread;
    assert_eq!(thread.provider_instance_id.as_str(), "claudeAgent");
    assert_eq!(thread.model_selection.model, "claude-opus-5-5");
    assert!(h.projection().provider_sessions.is_empty());

    // It says so even when nothing changes; setting the model says what changed.
    let plan = set(&mut h, "provider.switch", "c2", "claudeAgent").unwrap();
    assert_eq!(event_types(&plan), ["thread.provider-switched"]);
    let plan = set(&mut h, "thread.model-selection.set", "c3", "codex").unwrap();
    assert_eq!(event_types(&plan), ["thread.provider-switched"]);
}

#[test]
fn a_message_on_another_provider_hands_the_conversation_over() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    let plan = send(&mut h, "m2", "claudeAgent").unwrap();

    assert_eq!(
        event_types(&plan),
        [
            "thread.provider-switched",
            "provider-thread.updated",
            "context-transfer.created",
            "context-handoff.updated",
            "run.created",
            "run-attempt.created",
            "node.updated",
            "turn-item.updated",
            "message.updated",
            "turn-item.updated",
            "provider-session.detached",
        ]
    );
    assert_eq!(
        effect_types(&plan),
        ["provider-session.detach", "provider-turn.start"]
    );

    let handoff = handoff(&plan);
    let transfer = transfer(&plan);
    assert!(handoff.id.as_str().starts_with(
        "context-handoff:thread:thread-1:from-provider-instance:codex:to-provider-instance:claudeAgent:"
    ));
    assert!(transfer.id.as_str().starts_with(
        "context-transfer:type:provider_handoff:source-thread:thread-1:target-thread:thread-1:"
    ));
    assert_eq!(handoff.strategy, HandoffStrategy::FullThreadSummary);
    assert_eq!(covered(handoff), [("m1".into(), "completed".into())]);
    assert!(handoff.summary_text.contains("run-status=completed]\nm1"));
    assert!(handoff.summary_text.contains("answer 1"));
    assert_eq!(handoff.delivery, None);
    assert_eq!(
        transfer.resolution,
        Some(json!({"strategy": "portable_context", "contextHandoffId": handoff.id}))
    );
    assert_eq!(transfer.source_point.run_id, Some(run_id(1)));
    assert_eq!(transfer.base_point, None);

    let run = h.run(2);
    assert_eq!(run.provider_instance_id.as_str(), "claudeAgent");
    assert_eq!(run.context_handoff_id.as_ref(), Some(&handoff.id));
    let thread = h
        .projection()
        .provider_threads
        .iter()
        .find(|thread| Some(&thread.id) == run.provider_thread_id.as_ref())
        .unwrap();
    assert_eq!(thread.driver.as_str(), "claudeAgent");
    assert_eq!(
        thread.provider_session_id.as_ref().unwrap().as_str(),
        CLAUDE_SESSION
    );
    assert_eq!(thread.handoff_ids, std::slice::from_ref(&handoff.id));
    assert_eq!(
        h.projection().thread.active_provider_thread_id.as_ref(),
        Some(&thread.id)
    );

    // The marker sits between the earlier run and the message.
    let order: Vec<&str> = {
        let mut items = h.turn_items();
        items.sort_by_key(|item| item.ordinal);
        items
            .iter()
            .map(|item| match &item.body {
                TurnItemBody::UserMessage(body) => body.text.as_str(),
                TurnItemBody::AssistantMessage(body) => body.text.as_str(),
                TurnItemBody::Handoff(_) => "handoff",
                _ => "other",
            })
            .filter(|kind| *kind != "other")
            .collect()
    };
    assert_eq!(order, ["m1", "answer 1", "handoff", "m2"]);
    let marker = h.item_of(|body| matches!(body, TurnItemBody::Handoff(_)))[0];
    assert_eq!(marker.title.as_deref(), Some("Provider handoff"));
    assert_eq!(
        marker.id.as_str(),
        ids::run_signal_turn_item(&run_id(2), &format!("context-handoff:{}", handoff.id)).as_str()
    );
    let TurnItemBody::Handoff(body) = &marker.body else {
        unreachable!()
    };
    assert_eq!(body.from_provider_instance_ids[0].as_str(), "codex");
    assert_eq!(body.to_provider_instance_id.as_str(), "claudeAgent");
}

#[test]
fn returning_to_a_provider_sends_only_what_it_missed() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    send(&mut h, "m2", "claudeAgent").unwrap();
    finish(&mut h, 2, "claudeAgent", TurnOutcome::Completed);
    let codex_thread = h.run(1).provider_thread_id.clone();

    let plan = send(&mut h, "m3", "codex").unwrap();
    let back = handoff(&plan);
    assert_eq!(back.strategy, HandoffStrategy::DeltaSinceTargetLastSeen);
    assert_eq!(covered(back), [("m2".into(), "completed".into())]);
    assert_eq!(back.covered_run_ordinals.from, 2);
    let base = transfer(&plan).base_point.clone().unwrap();
    assert_eq!(base.run_id, Some(run_id(1)));
    assert_eq!(h.run(3).provider_thread_id, codex_thread, "resumed");
    finish(&mut h, 3, "codex", TurnOutcome::Completed);

    // The pick can move there and back before anything is sent.
    set(&mut h, "provider.switch", "c1", "claudeAgent").unwrap();
    let plan = send(&mut h, "m4", "codex").unwrap();
    assert!(!has_handoff(&plan), "{:?}", event_types(&plan));
}

#[test]
fn runs_the_provider_never_took_are_told_and_unstarted_ones_are_not() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(
        &mut h,
        1,
        "codex",
        TurnOutcome::Failed(
            serde_json::from_value(json!({"class": "unknown", "message": "boom"})).unwrap(),
        ),
    );
    send(&mut h, "m2", "codex").unwrap();
    h.ingest(started(2, "codex")).unwrap();
    // Taken back while it waited: no provider ever saw it.
    send(&mut h, "m3", "codex").unwrap();
    h.dispatch(
        json!({"type": "queued-run.cancel", "commandId": "c3", "threadId": THREAD,
        "runId": run_id(3)}),
    )
    .unwrap();
    assert_eq!(h.run_status(3), RunStatus::Cancelled);
    h.ingest(turn_ended(2, TurnOutcome::Interrupted)).unwrap();

    let plan = send(&mut h, "m4", "claudeAgent").unwrap();
    assert_eq!(
        covered(handoff(&plan)),
        [
            ("m1".into(), "failed".into()),
            ("m2".into(), "interrupted".into())
        ]
    );
}

#[test]
fn a_refused_prompt_is_covered_again() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    let plan = send(&mut h, "m2", "claudeAgent").unwrap();
    let row = handoff(&plan).clone();
    h.ingest(started(2, "claudeAgent")).unwrap();
    let mut offered = row.clone();
    offered.delivery = Some(
        json!({"nativeThreadId": "native-claudeAgent", "status": "pending",
        "itemIds": []}),
    );
    h.ingest(ProviderInput::HandoffsUpdated {
        run_id: run_id(2),
        handoffs: vec![offered],
    })
    .unwrap();
    h.ingest(ProviderInput::PromptRefused {
        run_id: run_id(2),
        handoffs: vec![row],
        failure: serde_json::from_value(json!({"class": "unknown", "message": "no"})).unwrap(),
    })
    .unwrap();
    assert_eq!(h.run_status(2), RunStatus::Failed);
    assert_eq!(h.projection().context_handoffs[0].delivery, None);
    let turn = h.projection().provider_turns.last().unwrap();
    assert_eq!(turn.prompt_dropped, Some(true));

    // The next run there still owes the first handoff, and a later return covers the lost run.
    send(&mut h, "m3", "claudeAgent").unwrap();
    let owed = kiln_domain::handoff::pending_handoffs(h.projection(), h.run(3));
    assert_eq!(owed.len(), 1);
}

#[test]
fn a_fresh_start_ends_what_a_handoff_reaches_back_to() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    send_with(&mut h, "m2", "codex", json!({"freshContext": true})).unwrap();
    finish(&mut h, 2, "codex", TurnOutcome::Completed);
    let plan = send(&mut h, "m3", "claudeAgent").unwrap();
    assert_eq!(covered(handoff(&plan)), [("m2".into(), "completed".into())]);

    // A fresh start on another provider is told nothing.
    finish(&mut h, 3, "claudeAgent", TurnOutcome::Completed);
    let plan = send_with(&mut h, "m4", "codex", json!({"freshContext": true})).unwrap();
    assert!(!has_handoff(&plan));
    assert_eq!(detached(&plan), [CLAUDE_SESSION]);
}

#[test]
fn a_message_for_another_provider_waits_for_the_turn_and_then_switches() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    h.ingest(started(1, "codex")).unwrap();
    let plan = send_with(
        &mut h,
        "m2",
        "claudeAgent",
        json!({"dispatchMode": {"type": "steer_active", "targetRunId": run_id(1)}}),
    )
    .unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert!(!event_types(&plan).contains(&"thread.provider-switched"));
    h.ingest(assistant_item(1, "a1", "answer 1", false))
        .unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    let plan = h.ingest(capture_landed(1)).unwrap();

    let types = event_types(&plan);
    let at = types
        .iter()
        .position(|kind| *kind == "thread.provider-switched")
        .expect("the queued run switches the thread");
    assert_eq!(
        types[at..],
        [
            "thread.provider-switched",
            "context-transfer.created",
            "context-handoff.updated",
            "turn-item.updated",
            "provider-session.detached",
            "node.updated",
            "run-attempt.updated",
            "provider-thread.updated",
            "turn-item.updated",
            "run.updated",
        ]
    );
    assert_eq!(detached(&plan), [CODEX_SESSION]);
    assert_eq!(covered(handoff(&plan)), [("m1".into(), "completed".into())]);
    let run = h.run(2);
    assert_eq!(run.status, RunStatus::Starting);
    assert_ne!(run.provider_thread_id, h.run(1).provider_thread_id);
    assert_eq!(
        h.projection().thread.provider_instance_id.as_str(),
        "claudeAgent"
    );
}

#[test]
fn a_queued_switch_that_would_end_background_work_holds_the_queue() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    h.ingest(started(1, "codex")).unwrap();
    send(&mut h, "m2", "claudeAgent").unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.caps.session_busy = true;
    h.ingest(capture_landed(1)).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run(2).queue_held, Some(true));

    let resume = |id: &str| json!({"type": "queue.resume", "commandId": id, "threadId": THREAD});
    assert!(
        h.dispatch(resume("r1"))
            .unwrap_err()
            .to_string()
            .starts_with("The previous provider is still running background agents")
    );
    h.caps.session_busy = false;
    h.dispatch(resume("r2")).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Starting);
}

#[test]
fn a_queued_message_can_be_moved_to_another_provider() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    h.ingest(started(1, "codex")).unwrap();
    send(&mut h, "m2", "codex").unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
    h.dispatch(
        json!({"type": "queued-run.edit", "commandId": "e1", "threadId": THREAD,
        "runId": run_id(2), "text": "edited", "modelSelection": selection("claudeAgent")}),
    )
    .unwrap();
    assert_eq!(h.run(2).provider_instance_id.as_str(), "claudeAgent");
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    let plan = h.ingest(capture_landed(1)).unwrap();
    assert!(has_handoff(&plan));
    assert_eq!(h.run_status(2), RunStatus::Starting);
}

#[test]
fn what_the_old_provider_began_itself_goes_with_its_session() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    h.ingest(started(1, "codex")).unwrap();
    send(&mut h, "m2", "claudeAgent").unwrap();
    let mut wake = dispatch_message("wake", "wake", json!({"type": "queue_after_active"}));
    wake["createdBy"] = json!("agent");
    wake["creationSource"] = json!("provider");
    wake["notification"] = json!({"source": {"kind": "monitor"}, "summary": "done",
        "outcome": NotificationOutcome::Completed});
    h.dispatch(wake).unwrap();
    assert_eq!(
        h.run(3).provider_instance_id.as_str(),
        "codex",
        "the turn is the running provider's, whatever is queued before it"
    );
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(1)).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Starting);
    assert_eq!(h.run_status(3), RunStatus::Cancelled);
}

#[test]
fn a_provider_that_takes_no_handoff_is_refused() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    h.caps
        .instances
        .get_mut(&"claudeAgent".into())
        .unwrap()
        .handoff
        .full = false;
    assert!(matches!(
        send(&mut h, "m2", "claudeAgent"),
        Err(Rejection::Unsupported(_))
    ));
}

#[test]
fn a_late_report_of_a_detached_session_is_cleared() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    let row = h.projection().provider_sessions[0].clone();
    set(&mut h, "provider.switch", "c1", "claudeAgent").unwrap();
    let closed = || ProviderInput::SessionDetached {
        provider_session_id: CODEX_SESSION.into(),
        reason: None,
    };
    assert_eq!(h.ingest(closed()).unwrap(), Plan::default());
    h.ingest(ProviderInput::SessionUpdated(Box::new(row)))
        .unwrap();
    let plan = h.ingest(closed()).unwrap();
    assert_eq!(event_types(&plan), ["provider-session.detached"]);
}

#[test]
fn a_rewind_stays_within_the_conversation_the_thread_is_in() {
    let rollback = |id: &str, ordinal: u64| {
        let scope = ids::checkpoint_scope(&THREAD.into(), "root");
        json!({"type": "checkpoint.rollback", "commandId": id, "threadId": THREAD,
            "scopeId": scope, "checkpointId": ids::checkpoint(&scope, &ordinal.to_string()),
            "restoreFiles": false})
    };
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    set(&mut h, "provider.switch", "c1", "claudeAgent").unwrap();
    assert_eq!(
        h.dispatch(rollback("rb1", 1)).unwrap_err().to_string(),
        kiln_domain::PROVIDER_CHANGED_MESSAGE
    );
    send(&mut h, "m2", "claudeAgent").unwrap();
    finish(&mut h, 2, "claudeAgent", TurnOutcome::Completed);
    assert_eq!(
        h.dispatch(rollback("rb2", 1)).unwrap_err().to_string(),
        kiln_domain::OTHER_CONVERSATION_MESSAGE
    );
    h.dispatch(rollback("rb3", 2)).unwrap();
}

/// An imported conversation belongs to no run, and a provider new to the thread has not seen it.
#[test]
fn a_provider_new_to_an_imported_thread_is_told_the_imported_conversation() {
    let mut h = harness();
    {
        let p = h.projection.as_mut().unwrap();
        p.thread.history_origin = Some(ThreadHistoryOrigin::V1Import);
        let mut items: Vec<TurnItem> = vec![];
        for (ordinal, text) in [(2, "imported second"), (1, "imported first")] {
            items.push(
                serde_json::from_value(json!({
                    "id": format!("import:{ordinal}"), "threadId": THREAD, "runId": null,
                    "nodeId": null, "providerThreadId": null, "providerTurnId": null,
                    "nativeItemRef": null, "parentItemId": null, "ordinal": ordinal,
                    "status": "completed", "title": null, "startedAt": null, "completedAt": null,
                    "updatedAt": "2026-01-01T00:00:00.000Z", "type": "user_message",
                    "messageId": format!("im-{ordinal}"), "text": text, "attachments": [],
                    "createdBy": "user", "creationSource": "server", "inputIntent": "turn_start"
                }))
                .unwrap(),
            );
        }
        p.turn_items = std::sync::Arc::new(items);
    }
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    let plan = send(&mut h, "m2", "claudeAgent").unwrap();
    let text = &handoff(&plan).summary_text;
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle}: {text}"))
    };
    assert!(at("imported first") < at("imported second"));
    assert!(at("imported second") < at("]\nm1"));
    finish(&mut h, 2, "claudeAgent", TurnOutcome::Completed);
    // Codex has seen it: what it missed is only Claude's run.
    let plan = send(&mut h, "m3", "codex").unwrap();
    assert!(!handoff(&plan).summary_text.contains("imported first"));
}

#[test]
fn a_queued_message_waits_while_its_provider_is_gone() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    h.ingest(started(1, "codex")).unwrap();
    send(&mut h, "m2", "claudeAgent").unwrap();
    let claude = h.caps.instances.remove(&"claudeAgent".into()).unwrap();
    h.ingest(turn_ended(1, TurnOutcome::Completed)).unwrap();
    h.ingest(capture_landed(1)).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Queued);
    assert_eq!(h.run(2).queue_held, Some(true));
    assert_eq!(h.projection().thread.provider_instance_id.as_str(), "codex");
    let start = |id: &str| {
        json!({"type": "queued-run.start", "commandId": id, "threadId": THREAD,
               "runId": run_id(2)})
    };
    assert_eq!(
        h.dispatch(start("s1")).unwrap_err().to_string(),
        "Provider instance claudeAgent is not available."
    );
    h.caps.instances.insert("claudeAgent".into(), claude);
    h.dispatch(start("s2")).unwrap();
    assert_eq!(h.run_status(2), RunStatus::Starting);
}

#[test]
fn a_refusal_that_arrives_after_the_run_ended_is_still_recorded() {
    let mut h = harness();
    send(&mut h, "m1", "codex").unwrap();
    finish(&mut h, 1, "codex", TurnOutcome::Completed);
    send(&mut h, "m2", "claudeAgent").unwrap();
    h.ingest(started(2, "claudeAgent")).unwrap();
    h.ingest(turn_ended(2, TurnOutcome::Interrupted)).unwrap();
    h.ingest(ProviderInput::PromptRefused {
        run_id: run_id(2),
        handoffs: vec![],
        failure: serde_json::from_value(json!({"class": "unknown", "message": "gone"})).unwrap(),
    })
    .unwrap();
    assert_eq!(h.run_status(2), RunStatus::Interrupted);
    assert_eq!(
        h.projection()
            .provider_turns
            .iter()
            .find(|turn| turn.id == ids::provider_turn(&"claudeAgent".into(), "turn-2"))
            .unwrap()
            .prompt_dropped,
        Some(true)
    );
}

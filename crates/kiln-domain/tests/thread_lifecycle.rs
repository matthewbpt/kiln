//! Thread creation and the flags a user flips on a thread, against `thread.create` and friends
//! from the TS command fixtures.

mod support;

use kiln_domain::Rejection;
use kiln_protocol::orchestration::{
    EventBody, SettledOverride, ShellThreadStatus, ThreadChange, TurnItem,
};
use serde_json::json;
use support::*;

fn cmd(kind: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut command = json!({"type": kind, "commandId": format!("cmd-{kind}"), "threadId": THREAD});
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

#[test]
fn create_emits_thread_created_with_the_command_fields() {
    let mut h = Harness::new();
    let plan = h
        .dispatch(fixture_command("thread.create", json!({})))
        .unwrap();

    assert_eq!(event_types(&plan), ["thread.created"]);
    let EventBody::ThreadCreated(thread) = &plan.events[0].body else {
        panic!("expected thread.created");
    };
    assert_eq!(thread.id.as_str(), THREAD);
    assert_eq!(thread.project_id.as_str(), "project-1");
    assert_eq!(thread.provider_instance_id.as_str(), "codex");
    assert_eq!(thread.lineage.root_thread_id.as_str(), THREAD);
    assert_eq!(thread.created_at, h.now());
    assert!(thread.archived_at.is_none() && thread.deleted_at.is_none());

    let shell = h.shell();
    assert_eq!(shell.status, ShellThreadStatus::Idle);
    assert_eq!(shell.latest_run_id, None);
    assert_eq!(shell.item_count, 0);
}

#[test]
fn created_thread_round_trips_through_the_wire_encoding() {
    let mut h = Harness::new();
    let plan = h
        .dispatch(fixture_command("thread.create", json!({})))
        .unwrap();
    let json = serde_json::to_value(&plan.events[0]).unwrap();
    let back: kiln_protocol::orchestration::DomainEvent =
        serde_json::from_value(json.clone()).unwrap();
    assert_eq!(back, plan.events[0]);
    assert_eq!(json["type"], "thread.created");
    assert_eq!(json["payload"]["settledOverride"], serde_json::Value::Null);
    assert!(json["payload"].get("pinnedAt").is_none());
}

#[test]
fn creating_an_existing_thread_is_rejected() {
    let mut h = Harness::with_thread();
    let error = h
        .dispatch(fixture_command(
            "thread.create",
            json!({"commandId": "again"}),
        ))
        .unwrap_err();
    assert!(matches!(error, Rejection::ThreadAlreadyExists(_)));
}

#[test]
fn commands_for_a_missing_thread_are_rejected() {
    let mut h = Harness::new();
    let error = h.dispatch(cmd("thread.archive", json!({}))).unwrap_err();
    assert!(matches!(error, Rejection::ThreadNotFound(_)));
}

#[test]
fn archive_and_unarchive_flip_archived_at() {
    let mut h = Harness::with_thread();
    let plan = h.dispatch(cmd("thread.archive", json!({}))).unwrap();
    assert_eq!(event_types(&plan), ["thread.archived"]);
    assert_eq!(h.shell().archived_at, Some(h.now()));

    let again = h.dispatch(cmd("thread.archive", json!({}))).unwrap_err();
    assert_eq!(again.to_string(), "Thread thread-1 is already archived.");

    h.dispatch(cmd("thread.unarchive", json!({}))).unwrap();
    assert_eq!(h.shell().archived_at, None);
    let again = h.dispatch(cmd("thread.unarchive", json!({}))).unwrap_err();
    assert!(matches!(again, Rejection::ThreadNotArchived(_)));
}

#[test]
fn pin_and_unpin_set_the_flag_and_order_key() {
    let mut h = Harness::with_thread();
    let plan = h
        .dispatch(cmd("thread.pin", json!({"orderKey": "a0"})))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.pinned"]);
    let shell = h.shell();
    assert_eq!(shell.pinned_at, Some(Some(h.now())));
    assert_eq!(shell.pin_order_key, Some(Some("a0".to_owned())));

    h.dispatch(cmd("thread.unpin", json!({}))).unwrap();
    let shell = h.shell();
    assert_eq!(shell.pinned_at, Some(None));
    assert_eq!(shell.pin_order_key, Some(None));
}

#[test]
fn settle_then_unsettle_moves_the_override_and_pin_promotes_a_settled_thread() {
    let mut h = Harness::with_thread();
    h.dispatch(cmd("thread.pin", json!({}))).unwrap();
    h.dispatch(cmd("thread.settle", json!({}))).unwrap();
    let shell = h.shell();
    assert_eq!(shell.settled_override, Some(SettledOverride::Settled));
    assert_eq!(shell.settled_at, Some(h.now()));
    assert_eq!(shell.pinned_at, Some(None), "settling unpins");

    h.dispatch(cmd("thread.pin", json!({}))).unwrap();
    let shell = h.shell();
    assert_eq!(shell.settled_override, Some(SettledOverride::Active));
    assert_eq!(shell.settled_at, None);
    assert!(shell.pinned_at.flatten().is_some());

    h.dispatch(cmd("thread.unsettle", json!({"reason": "user"})))
        .unwrap();
    assert_eq!(h.shell().settled_override, Some(SettledOverride::Active));
}

#[test]
fn flag_commands_on_an_archived_thread_are_rejected() {
    let mut h = Harness::with_thread();
    h.dispatch(cmd("thread.archive", json!({}))).unwrap();
    for kind in ["thread.pin", "thread.unpin", "thread.settle"] {
        let error = h.dispatch(cmd(kind, json!({}))).unwrap_err();
        assert!(matches!(error, Rejection::ThreadArchived(_)), "{kind}");
    }
}

#[test]
fn visit_records_read_state_only_and_ignores_a_stale_visit() {
    let mut h = Harness::with_thread();
    let at = h.now().to_string();
    let plan = h
        .dispatch(cmd(
            "thread.visit",
            json!({"visitedAt": at, "opened": true}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.visit-recorded"]);
    let json = serde_json::to_value(&plan.events[0]).unwrap();
    assert_eq!(json["payload"]["opens"]["score"], 1);
    assert_eq!(json["payload"]["lastVisitedAt"], at.as_str());
    assert!(
        json["payload"].get("title").is_none(),
        "only read state travels"
    );
    let before = h.projection().thread.updated_at;

    let plan = h
        .dispatch(cmd("thread.visit", json!({"visitedAt": at})))
        .unwrap();
    assert!(plan.events.is_empty(), "a stale visit produces no events");
    assert_eq!(h.projection().thread.updated_at, before);
    assert_eq!(
        h.shell().last_visited_at,
        Some(Some(
            h.projection().thread.last_visited_at.flatten().unwrap()
        ))
    );
}

#[test]
fn a_visit_from_search_records_the_query_as_a_pick() {
    let mut h = Harness::with_thread();
    let at = h.now().to_string();
    let plan = h
        .dispatch(cmd(
            "thread.visit",
            json!({"visitedAt": at, "opened": true, "searchQuery": "  Fix  Sidebar "}),
        ))
        .unwrap();
    let opens = serde_json::to_value(&plan.events[0]).unwrap()["payload"]["opens"].clone();
    assert_eq!(opens["score"], 1);
    assert_eq!(opens["picks"][0]["query"], "fix sidebar");
    assert_eq!(opens["picks"][0]["at"], opens["openedAt"]);
    // The server's clock times the open, in epoch milliseconds.
    assert_eq!(
        opens["openedAt"].as_i64().unwrap(),
        h.now().as_datetime().timestamp_millis()
    );

    // A second open within ten minutes adds the pick, not another open.
    let later = h.tick(60_000).to_string();
    let plan = h
        .dispatch(cmd(
            "thread.visit",
            json!({"visitedAt": later, "opened": true, "searchQuery": "sidebar"}),
        ))
        .unwrap();
    let opens = serde_json::to_value(&plan.events[0]).unwrap()["payload"]["opens"].clone();
    assert_eq!(opens["score"], 1);
    assert_eq!(opens["picks"][0]["query"], "sidebar");
    assert_eq!(opens["picks"][1]["query"], "fix sidebar");

    // An open without a query keeps the picks and, a day on, decays the count.
    let day = h.tick(24 * 3600 * 1000).to_string();
    let plan = h
        .dispatch(cmd(
            "thread.visit",
            json!({"visitedAt": day, "opened": true}),
        ))
        .unwrap();
    let opens = serde_json::to_value(&plan.events[0]).unwrap()["payload"]["opens"].clone();
    assert!(opens["score"].as_f64().unwrap() > 1.9 && opens["score"].as_f64().unwrap() < 2.0);
    assert_eq!(opens["picks"].as_array().unwrap().len(), 2);
}

#[test]
fn metadata_update_renames_and_guards_against_races() {
    let mut h = Harness::with_thread();
    let plan = h
        .dispatch(cmd(
            "thread.metadata.update",
            json!({"title": "Renamed", "branch": "t3/abc", "worktreePath": "/tmp/wt"}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.metadata-updated"]);
    let shell = h.shell();
    assert_eq!(shell.title, "Renamed");
    assert_eq!(shell.branch.as_deref(), Some("t3/abc"));
    assert_eq!(h.projection().thread.title_renamed, Some(true));

    let error = h
        .dispatch(cmd(
            "thread.metadata.update",
            json!({"title": "Nope", "expectedBranch": "other"}),
        ))
        .unwrap_err();
    assert!(matches!(error, Rejection::BranchChanged(_)));
    let error = h
        .dispatch(cmd(
            "thread.metadata.update",
            json!({"expectedWorktreePath": null_string()}),
        ))
        .unwrap_err();
    assert!(matches!(error, Rejection::WorktreeChanged(_)));
}

fn null_string() -> serde_json::Value {
    serde_json::Value::String("/somewhere/else".into())
}

#[test]
fn mode_and_model_changes_emit_their_own_events() {
    let mut h = Harness::with_thread();
    let plan = h
        .dispatch(cmd(
            "thread.runtime-mode.set",
            json!({"runtimeMode": "auto"}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.runtime-mode-updated"]);
    h.dispatch(cmd(
        "thread.interaction-mode.set",
        json!({"interactionMode": "default"}),
    ))
    .unwrap();
    let plan = h
        .dispatch(cmd(
            "thread.model-selection.set",
            json!({"modelSelection": {"instanceId": "codex", "model": "gpt-5.5"}}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.model-selection-updated"]);
    let shell = h.shell();
    assert_eq!(shell.model_selection.model, "gpt-5.5");

    let plan = h
        .dispatch(cmd(
            "thread.model-selection.set",
            json!({"modelSelection": {"instanceId": "claudeAgent", "model": "claude-opus-5-5"}}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.provider-switched"]);
}

#[test]
fn delete_is_soft_and_blocks_every_later_command() {
    let mut h = Harness::with_thread();
    let plan = h.dispatch(cmd("thread.delete", json!({}))).unwrap();
    assert_eq!(event_types(&plan), ["thread.deleted"]);
    assert!(matches!(
        &plan.events[0].body,
        EventBody::ThreadChanged(ThreadChange::Deleted, _)
    ));
    assert!(h.shell().deleted_at.is_some());

    let error = h.dispatch(cmd("thread.archive", json!({}))).unwrap_err();
    assert_eq!(error.to_string(), "Thread thread-1 is deleted.");
    // Stopping a deleted thread is a quiet no-op.
    let stop = h.dispatch(cmd("thread.stop", json!({}))).unwrap();
    assert!(stop.events.is_empty());
}

#[test]
fn delete_only_if_unused_leaves_a_used_thread_alone() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "m1",
        "hello",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    let plan = h
        .dispatch(cmd("thread.delete", json!({"onlyIfUnused": true})))
        .unwrap();
    assert!(plan.events.is_empty());
    assert!(h.shell().deleted_at.is_none());
}

#[test]
fn adopting_a_folder_moves_the_thread_to_the_project_and_clears_its_worktree() {
    let mut h = Harness::with_thread();
    h.dispatch(cmd(
        "thread.metadata.update",
        json!({"worktreePath": "/work/folder"}),
    ))
    .unwrap();
    let plan = h
        .dispatch(cmd(
            "thread.project.adopt-folder",
            json!({"projectId": "project-2"}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.metadata-updated"]);
    let thread = &h.projection().thread;
    assert_eq!(thread.project_id.as_str(), "project-2");
    assert_eq!(thread.worktree_path, None);
}

#[test]
fn a_thread_with_a_run_in_progress_cannot_adopt_a_folder() {
    let mut h = Harness::with_thread();
    h.dispatch(dispatch_message(
        "a",
        "work",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    let refused = h
        .dispatch(cmd(
            "thread.project.adopt-folder",
            json!({"projectId": "project-2"}),
        ))
        .unwrap_err();
    assert!(
        refused.to_string().contains("still has work in progress"),
        "{refused}"
    );
}

#[test]
fn snoozing_hides_the_thread_until_a_future_time_and_unsnoozing_wakes_it() {
    let mut h = Harness::with_thread();
    let past = h
        .dispatch(cmd(
            "thread.snooze",
            json!({"snoozedUntil": "2000-01-01T00:00:00.000Z"}),
        ))
        .unwrap_err();
    assert!(past.to_string().contains("future"), "{past}");

    let plan = h
        .dispatch(cmd(
            "thread.snooze",
            json!({"snoozedUntil": "2099-01-01T00:00:00.000Z"}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.snoozed"]);
    assert!(h.projection().thread.snoozed_until.flatten().is_some());

    let plan = h
        .dispatch(cmd("thread.unsnooze", json!({"reason": "user"})))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.unsnoozed"]);
    let thread = &h.projection().thread;
    assert!(thread.snoozed_until.flatten().is_none());
    assert!(thread.last_snooze_wake_at.flatten().is_some());
}

#[test]
fn a_thread_with_a_queued_run_cannot_be_snoozed() {
    let mut h = Harness::with_thread_and_caps(queue_only_caps());
    h.dispatch(dispatch_message(
        "a",
        "one",
        json!({"type": "start_immediately"}),
    ))
    .unwrap();
    h.dispatch(dispatch_message(
        "b",
        "two",
        json!({"type": "queue_after_active"}),
    ))
    .unwrap();
    let refused = h
        .dispatch(cmd(
            "thread.snooze",
            json!({"snoozedUntil": "2099-01-01T00:00:00.000Z"}),
        ))
        .unwrap_err();
    assert!(refused.to_string().contains("queued run"), "{refused}");
}

#[test]
fn marking_unread_needs_a_finished_run() {
    let mut h = Harness::with_thread();
    let refused = h
        .dispatch(cmd("thread.mark-unread", json!({})))
        .unwrap_err();
    assert!(
        refused.to_string().contains("no completed run"),
        "{refused}"
    );
}

#[test]
fn auto_settle_settles_an_untouched_thread_at_the_time_it_was_decided_for() {
    let mut h = Harness::with_thread();
    let snapshot_at = h.now().to_string();
    h.tick(1_000);
    let plan = h
        .dispatch(cmd(
            "thread.auto-settle",
            json!({"snapshotAt": snapshot_at, "settledAt": "2026-01-01T00:00:00.000Z"}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.settled"]);
    let shell = h.shell();
    assert_eq!(shell.settled_override, Some(SettledOverride::Settled));
    assert_eq!(
        shell.settled_at.unwrap().to_string(),
        "2026-01-01T00:00:00.000Z"
    );
}

#[test]
fn auto_settle_yields_to_changes_since_the_sweep_and_to_the_users_own_choice() {
    let mut h = Harness::with_thread();
    let before = h.now().to_string();
    h.tick(1_000);
    // A rename after the sweep looked: the thread changed, so it is left alone.
    h.dispatch(cmd("thread.metadata.update", json!({"title": "Renamed"})))
        .unwrap();
    let refused = h
        .dispatch(cmd("thread.auto-settle", json!({"snapshotAt": before})))
        .unwrap_err();
    assert!(refused.to_string().contains("changed before"), "{refused}");

    // Any explicit override (even the user bringing it back) opts out.
    h.tick(1_000);
    let now = h.now().to_string();
    h.dispatch(cmd("thread.unsettle", json!({"reason": "user"})))
        .unwrap();
    h.tick(1_000);
    let refused = h
        .dispatch(cmd("thread.auto-settle", json!({"snapshotAt": now})))
        .unwrap_err();
    assert!(refused.to_string().contains("changed before"), "{refused}");
}

#[test]
fn auto_settle_set_opts_a_thread_out_and_back_in() {
    let mut h = Harness::with_thread();
    let plan = h
        .dispatch(cmd("thread.auto-settle.set", json!({"enabled": false})))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.auto-settle-set"]);
    assert!(
        h.projection()
            .thread
            .auto_settle_disabled_at
            .flatten()
            .is_some()
    );

    let plan = h
        .dispatch(cmd("thread.auto-settle.set", json!({"enabled": true})))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.auto-settle-set"]);
    assert!(
        h.projection()
            .thread
            .auto_settle_disabled_at
            .flatten()
            .is_none()
    );
}

#[test]
fn commands_share_untouched_timeline_items_in_a_large_thread() {
    use std::sync::Arc;

    let mut h = running_thread();
    let mut projection = h.projection().clone();
    let template = projection.turn_items[0].known().unwrap();
    projection.turn_items = Arc::new(
        (0..2350)
            .map(|ordinal| {
                let mut item = template.clone();
                item.id = format!("history:{ordinal}").into();
                item.ordinal = ordinal;
                item.into()
            })
            .collect(),
    );
    kiln_domain::refresh_visible_turn_items(&mut projection);
    let mut next = projection.clone();

    let visited_at = h.now();
    let root_node_id = h.run(1).root_node_id.clone().unwrap();
    let mut decide_and_apply = |next: &mut _, command| {
        let command = serde_json::from_value(command).unwrap();
        let plan = kiln_domain::decide(&command, Some(next), &h.caps, h.now(), &mut h.ids).unwrap();
        assert!(!plan.events.is_empty());
        for event in &plan.events {
            kiln_domain::apply(next, event);
        }
    };
    decide_and_apply(
        &mut next,
        cmd(
            "thread.visit",
            json!({"visitedAt": visited_at, "opened": true}),
        ),
    );
    assert!(Arc::ptr_eq(&projection.turn_items, &next.turn_items));
    assert!(Arc::ptr_eq(
        &projection.visible_turn_items,
        &next.visible_turn_items,
    ));

    decide_and_apply(
        &mut next,
        cmd(
            "link_request.record",
            json!({
                "runId": run_id(1),
                "nodeId": root_node_id,
                "turnItemId": "link-card",
                "linkStatus": "pending",
                "reason": "Run the tests",
            }),
        ),
    );
    assert_eq!(projection.turn_items.len(), 2350);
    assert_eq!(next.turn_items.len(), 2351);
    for (before, after) in projection.turn_items.iter().zip(next.turn_items.iter()) {
        let (TurnItem::Known(before), TurnItem::Known(after)) = (before, after) else {
            panic!("expected known turn items");
        };
        assert!(Arc::ptr_eq(before, after));
    }
}

/// A Terminal thread's work happens in its CLI: the thread is in use before anything is recorded.
#[test]
fn a_terminal_thread_takes_no_messages_and_is_never_unused() {
    let mut h = Harness::with_thread();
    h.caps.terminal = true;
    for mode in ["start_immediately", "queue_after_active"] {
        let refused = h
            .dispatch(dispatch_message("m1", "hello", json!({"type": mode})))
            .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "This thread runs in the terminal. Open its terminal to reply."
        );
    }
    let plan = h
        .dispatch(cmd("thread.delete", json!({"onlyIfUnused": true})))
        .unwrap();
    assert!(plan.events.is_empty());
    let moved = h.dispatch(cmd(
        "thread.metadata.update",
        json!({"worktreePath": "/work/elsewhere", "expectedEmpty": true}),
    ));
    assert!(matches!(moved, Err(Rejection::ThreadNotEmpty(_))));
    h.dispatch(cmd("thread.delete", json!({}))).unwrap();
    assert!(h.shell().deleted_at.is_some());
}

/// The CLI holds the conversation, so Kiln can neither rewind it nor move it to another model.
#[test]
fn a_terminal_thread_is_rewound_and_configured_in_its_terminal_alone() {
    let mut h = Harness::with_thread();
    h.caps.terminal = true;
    let model = json!({"modelSelection": {"instanceId": "codex", "model": "other"}});
    let rewind = json!({"scopeId": "scope", "checkpointId": "checkpoint"});
    for (command, why) in [
        (
            cmd("checkpoint.rollback", rewind),
            "This thread runs in the terminal. Open its terminal to rewind the conversation.",
        ),
        (
            cmd("thread.model-selection.set", model.clone()),
            "This thread runs in the terminal. Open its terminal to change the model. The provider can't be changed.",
        ),
        (
            cmd("provider.switch", model),
            "This thread runs in the terminal. Open its terminal to change the model. The provider can't be changed.",
        ),
    ] {
        assert_eq!(h.dispatch(command).unwrap_err().to_string(), why);
    }
}

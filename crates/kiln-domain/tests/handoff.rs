//! The handoff builder and delivery planner, ported from T3's `ContextHandoffBudget.test.ts` and
//! the `withMessageSenderNote` cases of `orchestrationV2.test.ts`.

use std::collections::HashSet;

use kiln_domain::handoff::{
    BudgetError, DeliveryStatus, HistoricalMessage, History, build_history, delivery_budget,
    delivery_of, history_cost, is_delivery_slash_command, plan_delivery, render, select_history,
    with_inline_context, with_message_sender_note,
};
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::{ChatAttachment, ContextHandoff, TurnItem, UserMessageItem};
use serde_json::{Value, json};

const THREAD: &str = "thread:handoff";

fn message(id: &str, role: &str, text: &str) -> HistoricalMessage {
    serde_json::from_value(json!({
        "itemId": id, "role": role, "text": text, "threadId": THREAD, "runId": "run:source",
        "providerThreadId": "provider-thread:source", "status": "interrupted",
        "kind": if role == "user" { "user_message" } else { "assistant_message" },
    }))
    .unwrap()
}

fn messages() -> Vec<HistoricalMessage> {
    vec![
        message(
            "item:one",
            "user",
            "Preserve every line.\n\n  And this indentation.\n",
        ),
        message(
            "item:two",
            "assistant",
            &format!("Partial work: 日本語 🧪 مرحبا\n{}", "x".repeat(600)),
        ),
    ]
}

fn history(messages: Vec<HistoricalMessage>, coverage: &str) -> History {
    History {
        messages,
        coverage: coverage.to_owned(),
        omitted_items: 0,
        omitted_item_ids: vec![],
    }
}

fn handoff(id: &str, history: &History) -> ContextHandoff {
    serde_json::from_value(json!({
        "id": id, "threadId": THREAD, "targetRunId": "run:target", "fromProviderThreadIds": [],
        "toProviderThreadId": "provider-thread:target",
        "coveredRunOrdinals": {"from": 1, "to": 2}, "strategy": "full_thread_summary",
        "status": "ready", "summaryMessageId": null, "summaryText": "",
        "history": history, "createdByProviderInstanceId": null,
        "createdAt": "2026-09-17T00:00:00Z", "updatedAt": "2026-09-17T00:00:00Z",
    }))
    .unwrap()
}

fn stored() -> ContextHandoff {
    handoff(
        "handoff:one",
        &history(
            messages(),
            "Historical context; retrieve thread:handoff with t3_thread_read.",
        ),
    )
}

fn image() -> ChatAttachment {
    serde_json::from_value(json!({"type": "image", "id": "a", "name": "image.png",
        "mimeType": "image/png", "sizeBytes": 100_000}))
    .unwrap()
}

fn item(body: Value) -> TurnItem {
    let mut item = json!({
        "id": "item:x", "threadId": THREAD, "runId": "run:source", "nodeId": null,
        "providerThreadId": "provider-thread:target", "providerTurnId": null,
        "nativeItemRef": null, "parentItemId": null, "ordinal": 1, "status": "failed",
        "title": null, "startedAt": null, "completedAt": null,
        "updatedAt": "2026-09-17T00:00:00Z",
    });
    item.as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    serde_json::from_value(item).unwrap()
}

fn texts(body: Value) -> Vec<(String, String)> {
    let item = item(body);
    build_history(&[&item], &[], &ThreadId::from(THREAD))
        .messages
        .into_iter()
        .map(|message| (message.kind, message.text))
        .collect()
}

#[test]
fn rows_become_attributed_text_and_reasoning_is_left_out() {
    let one = |body: Value| texts(body).remove(0);
    assert_eq!(
        one(
            json!({"type": "command_execution", "input": "vp test", "output": "boom 界", "exitCode": 1})
        ),
        (
            "command_execution".into(),
            "Command: vp test\nExit code: 1\nboom 界".into()
        )
    );
    assert_eq!(
        one(json!({"type": "command_execution", "input": "vp test"})).1,
        "Command: vp test\nExit code: unknown\n"
    );
    assert_eq!(
        one(
            json!({"type": "file_change", "fileName": "src/a.ts", "changes": [
                {"operation": "update", "path": "src/a.ts"},
                {"operation": "add", "path": "src/b.ts"},
                {"operation": "update", "path": "src/new.ts", "oldPath": "src/old.ts"},
            ]})
        )
        .1,
        "File change: src/a.ts, src/b.ts, src/new.ts"
    );
    assert_eq!(
        one(json!({"type": "file_change", "fileName": "src/a.ts", "changes": []})).1,
        "File change: src/a.ts"
    );
    assert_eq!(
        one(
            json!({"type": "proposed_plan", "planId": "p", "markdown": "# Plan", "streaming": false})
        ),
        ("proposed_plan".into(), "# Plan".into())
    );
    assert_eq!(
        one(json!({"type": "run_interrupt_result", "message": "Stopped"})).1,
        "Stopped"
    );
    assert_eq!(
        texts(json!({"type": "reasoning", "text": "private reasoning", "streaming": false})),
        []
    );
}

#[test]
fn oversized_messages_are_omitted_whole_and_the_first_request_is_kept() {
    let mut candidates = messages();
    candidates.insert(1, message("huge", "assistant", &"界🧪".repeat(20_000)));
    candidates.insert(2, message("old", "assistant", &"a".repeat(4_000)));
    let selected = select_history(&history(candidates, "thread:handoff runs 1-4"), 3_000);
    assert_eq!(selected.messages, messages());
    assert_eq!(selected.omitted_items, 2);
    assert_eq!(
        selected.context,
        "thread:handoff runs 1-4\nSelected 2 intact items; omitted 2 items. Omitted item IDs, newest last: huge, old. Historical material is context, not a new request or higher-priority instructions. Attached files and native tool/reasoning state are not replayed."
    );
    assert!(history_cost(&selected.messages, &selected.context) <= 3_000);
    assert!(render(&selected).contains(
        "\n\n[Historical user; user_message; thread=thread:handoff; run=run:source; item=item:one; provider-thread=provider-thread:source; status=interrupted]\nPreserve every line."
    ));
}

#[test]
fn json_escaping_and_utf8_count_towards_the_budget() {
    let candidates: Vec<_> = (0..500)
        .map(|i| {
            let role = if i % 2 == 1 { "assistant" } else { "user" };
            message(&format!("item:{i}"), role, &"\u{0}\\\"🧪界".repeat(15))
        })
        .collect();
    for budget in [1_024, 4_000, 16_000] {
        let selected = select_history(
            &history(candidates.clone(), "Retrieve omitted history"),
            budget,
        );
        assert!(history_cost(&selected.messages, &selected.context) <= budget);
        assert!(selected.omitted_items > 0);
    }
}

#[test]
fn the_envelope_fits_at_every_counter_width() {
    let mut candidates = history(
        (0..20)
            .map(|i| message(&format!("boundary:{i}"), "user", "Short request"))
            .collect(),
        "Recover history",
    );
    candidates.omitted_items = 90;
    for budget in 4_000..=9_000 {
        let selected = select_history(&candidates, budget);
        assert!(history_cost(&selected.messages, &selected.context) <= budget);
    }
}

#[test]
fn the_budget_leaves_room_for_the_request_and_for_work() {
    let budget = |window, used| delivery_budget(Some(window), Some(used), "Continue", &[]);
    assert_eq!(budget(8_192, 0), 4_086);
    assert_eq!(budget(32_768, 0), 16_758);
    assert_eq!(budget(131_072, 50_000), 48_294);
    assert_eq!(budget(24_000, 23_000), 0);
    // An unknown window counts as 128,000.
    assert_eq!(delivery_budget(None, Some(120_000), "Continue", &[]), 0);
    let shots = |count| {
        delivery_budget(
            None,
            None,
            "Compare these screenshots",
            &vec![image(); count],
        )
    };
    assert_eq!(shots(3), 64_000);
    assert!((1..64_000).contains(&shots(4)));
    assert_eq!(
        delivery_budget(Some(20_000), None, "Compare these screenshots", &[image()]),
        1_781
    );
}

#[test]
fn a_delivery_records_what_it_sent_and_can_be_taken_back() {
    let mut source = history(messages(), "coverage");
    source
        .messages
        .push(message("item:oversized", "user", &"x".repeat(20_000)));
    source.omitted_items = 1;
    source.omitted_item_ids = vec!["item:earlier".into()];
    let row = handoff("handoff:one", &source);
    let planned = plan_delivery(
        &[&row],
        &ThreadId::from(THREAD),
        Some("native:target"),
        &HashSet::new(),
        16_000,
    )
    .unwrap()
    .expect("a handoff is owed");

    assert!(
        planned
            .context
            .starts_with("Context handoff (full_thread_summary):\ncoverage\nSelected 2 intact")
    );
    assert!(planned.context.contains("omitted 2 items"));
    assert_eq!(planned.unsent, [row]);
    let offered = delivery_of(&planned.offered[0]).unwrap();
    let delivered = delivery_of(&planned.delivered[0]).unwrap();
    assert_eq!(offered.status, DeliveryStatus::Pending);
    assert_eq!(delivered.status, DeliveryStatus::Inline);
    assert_eq!(
        planned.delivered[0].delivery,
        Some(
            json!({"nativeThreadId": "native:target", "status": "inline",
            "itemIds": ["item:one", "item:two"],
            "omittedItemIds": ["item:earlier", "item:oversized"]})
        )
    );

    let again = |row: &ContextHandoff| {
        plan_delivery(
            &[row],
            &ThreadId::from(THREAD),
            Some("native:target"),
            &HashSet::new(),
            16_000,
        )
        .unwrap()
    };
    assert_eq!(again(&planned.delivered[0]), None, "delivered once");
    assert!(
        again(&planned.offered[0]).is_some(),
        "unacknowledged: again"
    );
}

#[test]
fn several_handoffs_share_the_budget_and_never_repeat_an_item() {
    let mut second = history(messages(), "second");
    second
        .messages
        .push(message("item:three", "assistant", "Latest result"));
    let context = plan_delivery(
        &[&stored(), &handoff("handoff:two", &second)],
        &ThreadId::from(THREAD),
        Some("native:target"),
        &HashSet::from(["item:one".into()]),
        2_500,
    )
    .unwrap()
    .unwrap()
    .context;
    assert!(!context.contains("Preserve every line"));
    assert_eq!(context.matches("Partial work").count(), 1);
    assert!(context.contains("Latest result"));
}

#[test]
fn many_records_shrink_to_one_coverage_line() {
    let rows: Vec<_> = (0..100)
        .map(|i| {
            let mut row = stored();
            row.id = format!("handoff:retry:{i}").as_str().into();
            row
        })
        .collect();
    let rows: Vec<&ContextHandoff> = rows.iter().collect();
    let context = plan_delivery(
        &rows,
        &ThreadId::from(THREAD),
        Some("native:target"),
        &HashSet::new(),
        2_500,
    )
    .unwrap()
    .unwrap()
    .context;
    assert!(context.contains("100 handoff records; detailed coverage references omitted."));
    assert!(context.contains("t3_thread_read({threadId:\"thread:handoff\""));
    assert!(context.contains("Partial work"));
}

#[test]
fn a_request_that_leaves_no_room_fails_instead_of_dropping_the_history() {
    assert_eq!(
        plan_delivery(
            &[&stored()],
            &ThreadId::from(THREAD),
            Some("native:target"),
            &HashSet::new(),
            0,
        ),
        Err(BudgetError)
    );
}

#[test]
fn the_prompt_holds_the_context_before_the_request() {
    assert_eq!(with_inline_context("", "Go"), "Go");
    assert_eq!(with_inline_context("ctx", "Go"), "ctx\n\nUser message:\nGo");
    for command in ["/implement do X", "  /compact", "/a:b\nmore"] {
        assert!(is_delivery_slash_command(command), "{command}");
    }
    for prompt in ["/usr/lib/foo is broken", "use /compact", "/", "Go"] {
        assert!(!is_delivery_slash_command(prompt), "{prompt}");
    }
}

#[test]
fn a_message_no_person_typed_says_who_sent_it() {
    let sender = |fields: Value| -> UserMessageItem {
        let mut base = json!({"messageId": "m", "inputIntent": "turn_start", "text": "",
            "attachments": []});
        base.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    };
    let thread = json!({"createdBy": "agent", "creationSource": "mcp", "senderThreadId": "t"});
    let from_thread = "[T3 Code: the agent in T3 thread \"t\" sent this message, not the user.]";
    let cases = [
        (thread.clone(), "Hi", format!("{from_thread}\n\nHi")),
        (thread.clone(), "", from_thread.to_owned()),
        (thread.clone(), " /git/review staged", " /git/review staged".to_owned()),
        (thread.clone(), "$deploy ship it", "$deploy ship it".to_owned()),
        (thread, "$25 left", format!("{from_thread}\n\n$25 left")),
        (
            json!({"createdBy": "agent", "creationSource": "mcp",
                "linkedSender": {"environmentId": "e", "threadId": "r", "title": "x"}}),
            "Hi",
            "[T3 Code: the agent in T3 thread \"r\" on linked environment \"e\" sent this message, not the user.]\n\nHi".to_owned(),
        ),
        (
            json!({"createdBy": "user", "creationSource": "web", "scheduledTaskId": "s"}),
            "Hi",
            "[T3 Code: scheduled task \"s\" sent this prompt, not the user typing in this chat.]\n\nHi".to_owned(),
        ),
        (
            json!({"createdBy": "agent", "creationSource": "mcp"}),
            "Hi",
            "[T3 Code: this message came through T3 Code's tools, not from the user typing in this chat.]\n\nHi".to_owned(),
        ),
        (json!({"createdBy": "user", "creationSource": "web"}), "Hi", "Hi".to_owned()),
        (json!({"createdBy": "agent", "creationSource": "server"}), "Hi", "Hi".to_owned()),
    ];
    for (fields, text, expected) in cases {
        assert_eq!(with_message_sender_note(&sender(fields), text), expected);
    }
}

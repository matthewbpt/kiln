//! Claude's own subagents (its `Agent` tool) through T3's recorded transcripts: each one a
//! `subagent.updated` snapshot, its conversation as child-thread items, none of it in the parent
//! turn. The assertions port T3's `FX/<name>/*output.ts`.

mod support;

use kiln_providers::events::{
    ItemStatus, NativeSubagent, ProviderEvent, TurnItem, TurnItemKind, TurnStatus,
};
use kiln_providers::provider::RuntimeMode;
use support::*;

/// The last snapshot of each subagent, in the order they started.
fn subagents(events: &[ProviderEvent]) -> Vec<NativeSubagent> {
    let mut seen: Vec<NativeSubagent> = Vec::new();
    for event in events {
        if let ProviderEvent::SubagentUpdated { subagent } = event {
            match seen.iter_mut().find(|s| s.task_id == subagent.task_id) {
                Some(known) => *known = subagent.clone(),
                None => seen.push(subagent.clone()),
            }
        }
    }
    seen
}

fn subagent<'a>(all: &'a [NativeSubagent], task_id: &str) -> &'a NativeSubagent {
    all.iter()
        .find(|s| s.task_id == task_id)
        .unwrap_or_else(|| panic!("no subagent {task_id}"))
}

/// The child thread's items, last snapshot of each, in the order they first appeared.
fn child_items(events: &[ProviderEvent], task_id: &str) -> Vec<TurnItem> {
    let mut items: Vec<TurnItem> = Vec::new();
    for event in events {
        if let ProviderEvent::SubagentItemUpdated {
            task_id: owner,
            turn_item,
        } = event
            && owner == task_id
        {
            match items.iter_mut().find(|i| i.id == turn_item.id) {
                Some(known) => *known = turn_item.clone(),
                None => items.push(turn_item.clone()),
            }
        }
    }
    items
}

fn kind(item: &TurnItem) -> &'static str {
    match &item.kind {
        TurnItemKind::AssistantMessage { .. } => "assistant_message",
        TurnItemKind::Reasoning { .. } => "reasoning",
        TurnItemKind::DynamicTool { .. } => "dynamic_tool",
        TurnItemKind::CommandExecution { .. } => "command_execution",
        TurnItemKind::UserMessage { .. } => "user_message",
        _ => "other",
    }
}

fn text(item: &TurnItem) -> &str {
    match &item.kind {
        TurnItemKind::AssistantMessage { text, .. } | TurnItemKind::Reasoning { text, .. } => text,
        TurnItemKind::CommandExecution { input, .. } => input,
        _ => "",
    }
}

/// The parent turn's own items (the conversation, not a subagent's).
fn parent_items(events: &[ProviderEvent]) -> Vec<TurnItem> {
    let mut items: Vec<TurnItem> = Vec::new();
    for event in events {
        if let ProviderEvent::TurnItemUpdated { turn_item } = event {
            match items.iter_mut().find(|i| i.id == turn_item.id) {
                Some(known) => *known = turn_item.clone(),
                None => items.push(turn_item.clone()),
            }
        }
    }
    items
}

const PACKAGE_TASK: &str = "a35c9b7d354c20172";
const TSCONFIG_TASK: &str = "a3d3213ffad1bd057";

/// T3's `subagent` recording: two foreground `Agent` calls read a file each.
#[tokio::test]
async fn foreground_subagents_become_child_threads_and_stay_out_of_the_parent() {
    let replay = replay("subagent");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;

    let parent = parent_items(&seen);
    assert!(
        parent
            .iter()
            .all(|i| !matches!(i.kind, TurnItemKind::DynamicTool { .. })),
        "subagent tools must not be projected into the parent thread: {parent:?}"
    );
    assert!(parent.iter().all(|i| i.parent_item_id.is_none()));
    let ProviderEvent::TurnTerminal(terminal) = seen.last().unwrap() else {
        panic!("ends with the terminal");
    };
    assert_eq!(terminal.status, TurnStatus::Completed);

    let all = subagents(&seen);
    assert_eq!(all.len(), 2);
    let package = subagent(&all, PACKAGE_TASK);
    assert_eq!(
        package.prompt,
        "Read the file `package.json` in the current working directory and return its full contents."
    );
    assert_eq!(package.title.as_deref(), Some("Read package.json"));
    assert_eq!(package.status, ItemStatus::Completed);
    assert_eq!(
        package.progress.as_deref(),
        Some("Summarizing package.json")
    );
    assert!(
        package
            .result
            .as_ref()
            .unwrap()
            .contains("claude-read-only-fixture")
    );
    assert_eq!(package.provider_turn_id, "turn-1");
    assert_eq!(package.owner_task_id, None);
    assert_eq!(package.model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(package.ordinal, 1);
    let tsconfig = subagent(&all, TSCONFIG_TASK);
    assert_eq!(tsconfig.progress.as_deref(), Some("Reading tsconfig.json"));
    assert!(tsconfig.result.as_ref().unwrap().contains("ES2022"));
    assert_eq!(tsconfig.ordinal, 2);

    for task in [package, tsconfig] {
        let items = child_items(&seen, &task.task_id);
        let kinds: Vec<_> = items.iter().map(kind).collect();
        assert_eq!(kinds, ["dynamic_tool", "assistant_message"], "{items:?}");
        assert!(items.iter().all(|i| i.status == ItemStatus::Completed));
        assert_eq!(items[1].id, format!("task:{}:result", task.task_id));
        let result = task.result.as_ref().unwrap();
        assert!(text(&items[1]).contains(&result[..40]));
        // The progress line is the row's, not the child's.
        assert!(
            items
                .iter()
                .all(|i| text(i) != task.progress.as_deref().unwrap())
        );
    }
}

/// The foreground `Agent` result is the fuller report: it replaces the notification's summary.
#[tokio::test]
async fn a_foreground_result_replaces_the_summary() {
    let replay = replay("subagent");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    session.close().await;

    let results: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::SubagentUpdated { subagent } if subagent.task_id == TSCONFIG_TASK => {
                Some((subagent.status, subagent.result.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(results.first().unwrap().0, ItemStatus::Running);
    assert!(results.contains(&(ItemStatus::Completed, Some("Read tsconfig.json".into()))));
    let last = results.last().unwrap();
    assert_eq!(last.0, ItemStatus::Completed);
    assert!(
        last.1
            .as_ref()
            .unwrap()
            .starts_with("Here are the full contents")
    );
}

/// T3's `claude_background_subagent_after_root`: the subagent keeps working after the turn that
/// launched it ended. Its narration and commands land in its child thread as they happen, its
/// launch's acknowledgement does not end it, its notification does.
#[tokio::test]
async fn a_background_subagent_fills_its_child_thread_between_turns() {
    let replay = replay("claude_background_subagent_after_root");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let first = collect_turn(&mut events).await;
    let launched = subagents(&first);
    assert_eq!(launched.len(), 1);
    assert_eq!(
        launched[0].status,
        ItemStatus::Running,
        "the ack does not end it"
    );
    let parent = parent_items(&first);
    assert!(
        parent.iter().any(|i| text(i).trim() == "ROOT_STARTED"),
        "{parent:?}"
    );

    let idle = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::WakeRequested { .. })
    })
    .await;
    let task_id = &launched[0].task_id;
    let ended = subagent(&subagents(&idle), task_id).clone();
    assert_eq!(ended.status, ItemStatus::Completed);
    assert_eq!(ended.result.as_deref(), Some("SUB_FINAL_REPORT"));
    // Background progress is not shown (`CA:12618-12642`).
    assert_eq!(ended.progress, None);
    let items = child_items(&idle, task_id);
    let replies: Vec<_> = items
        .iter()
        .filter(|i| kind(i) == "assistant_message")
        .map(|i| text(i).trim())
        .collect();
    assert_eq!(replies, ["SUB_STEP_1", "SUB_STEP_2", "SUB_FINAL_REPORT"]);
    let commands: Vec<_> = items
        .iter()
        .filter(|i| kind(i) == "command_execution")
        .map(|i| (text(i), i.status))
        .collect();
    assert_eq!(
        commands,
        [
            ("sleep 3 && echo SUB_DONE_1", ItemStatus::Completed),
            ("sleep 3 && echo SUB_DONE_2", ItemStatus::Completed),
        ]
    );
    assert_eq!(
        items.iter().filter(|i| kind(i) == "reasoning").count(),
        1,
        "{items:?}"
    );

    session
        .start_wake_turn(turn("turn-2", "msg-2", ""))
        .await
        .unwrap();
    let woke = collect_turn(&mut events).await;
    assert!(
        woke.iter()
            .all(|e| !matches!(e, ProviderEvent::SubagentItemUpdated { .. })),
        "the wake stores none of the subagent's work"
    );
    let parent = parent_items(&woke);
    assert!(parent.iter().any(|i| text(i).trim() == "ROOT_WAKE_DONE"));
    for leaked in ["SUB_STEP_1", "SUB_STEP_2", "SUB_FINAL_REPORT"] {
        assert!(parent.iter().all(|i| text(i).trim() != leaked));
    }
    replay.script.finished().await.unwrap();
    session.close().await;
}

/// T3's `claude_nested_subagent_model`: a subagent with model `haiku` launches one with no model,
/// which runs on its owner's.
#[tokio::test]
async fn a_nested_subagent_hangs_off_its_owner_and_runs_on_its_model() {
    let replay = replay("claude_nested_subagent_model");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    let seen = collect_turn(&mut events).await;
    replay.script.finished().await.unwrap();
    session.close().await;

    let all = subagents(&seen);
    let outer = subagent(&all, "a457ca677bc1ecd82");
    let nested = subagent(&all, "aac1d7a2af5371c7d");
    assert_eq!(outer.status, ItemStatus::Completed);
    assert_eq!(nested.status, ItemStatus::Completed);
    assert_eq!(outer.owner_task_id, None);
    assert_eq!(nested.owner_task_id.as_deref(), Some("a457ca677bc1ecd82"));
    assert_eq!(nested.provider_turn_id, "turn-1");
    assert_eq!(outer.model.as_deref(), Some("claude-haiku-4-5"));
    assert_eq!(nested.model.as_deref(), Some("claude-haiku-4-5"));
    assert!(nested.result.as_ref().unwrap().contains("NESTED_LEAF_OK"));
    assert!(
        parent_items(&seen)
            .iter()
            .any(|i| text(i).contains("NESTED_LEAF_OK"))
    );
}

/// T3's `claude_nested_background_subagent_wake`: the grandchild's end reports to its owner; only
/// the child's end wakes the root.
#[tokio::test]
async fn only_a_top_level_background_subagent_wakes_the_root() {
    let replay = replay("claude_nested_background_subagent_wake");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    session
        .start_turn(turn("turn-1", "msg-1", &replay.prompts()[0]))
        .await
        .unwrap();
    collect_turn(&mut events).await;
    let idle = collect_until(&mut events, |e| {
        matches!(e, ProviderEvent::WakeRequested { .. })
    })
    .await;
    let all = subagents(&idle);
    let child = subagent(&all, "a5d7d869cbb05c754");
    let grandchild = subagent(&all, "a412f30077dfd84dd");
    assert_eq!(child.status, ItemStatus::Completed);
    assert_eq!(grandchild.status, ItemStatus::Completed);
    assert_eq!(
        grandchild.owner_task_id.as_deref(),
        Some("a5d7d869cbb05c754")
    );
    assert_eq!(grandchild.provider_turn_id, "turn-1");
    let wake = serde_json::to_value(idle.last().unwrap()).unwrap();
    assert_eq!(wake["detail"], "CHILD_DONE");
    assert_eq!(wake["notice"]["source"]["kind"], "subagent", "{wake}");
    assert!(
        !wake["notice"]["summary"]
            .as_str()
            .unwrap()
            .contains("Background subagent task"),
        "{wake}"
    );
    session.close().await;
}

/// T3's `claude_background_subagent_lifecycle`: two background subagents; B is stopped. Only
/// `task_notification` settles them: A completed, B cancelled. (Resuming A with `SendMessage` is
/// out of scope: it stays as its first run left it.)
#[tokio::test]
async fn background_subagents_settle_on_their_notifications() {
    let replay = replay("claude_background_subagent_lifecycle");
    let (session, mut events) = open(&replay, RuntimeMode::FullAccess).await;
    let prompts = replay.prompts();
    let mut seen = Vec::new();
    session
        .start_turn(turn("turn-1", "msg-1", &prompts[0]))
        .await
        .unwrap();
    seen.extend(collect_turn(&mut events).await);
    seen.extend(
        collect_until(&mut events, |e| {
            matches!(e, ProviderEvent::WakeRequested { .. })
        })
        .await,
    );
    session
        .start_wake_turn(turn("wake-1", "msg-w1", ""))
        .await
        .unwrap();
    seen.extend(collect_turn(&mut events).await);
    session
        .start_turn(turn("turn-2", "msg-2", &prompts[1]))
        .await
        .unwrap();
    seen.extend(collect_turn(&mut events).await);
    session.close().await;

    let all = subagents(&seen);
    let a = subagent(&all, "a1a715b7d0bdfefea");
    let b = subagent(&all, "af44d5c14aa3ce867");
    assert_eq!(a.status, ItemStatus::Completed);
    assert_eq!(a.model.as_deref(), Some("claude-haiku-4-5"));
    assert_eq!(b.status, ItemStatus::Cancelled);
    let a_items = child_items(&seen, &a.task_id);
    let order: Vec<_> = a_items
        .iter()
        .map(|i| match kind(i) {
            "reasoning" => "thinking".to_owned(),
            _ => text(i).trim().to_owned(),
        })
        .collect();
    assert_eq!(order, ["thinking", "A_FIRST"]);
    assert!(a_items.iter().all(|i| i.status == ItemStatus::Completed));
    assert!(text(&a_items[0]).contains("\"A_FIRST\""));
    assert_eq!(a_items[0].title.as_deref(), Some("Thinking"));
    let b_items = child_items(&seen, &b.task_id);
    let thinking: Vec<_> = b_items.iter().filter(|i| kind(i) == "reasoning").collect();
    assert_eq!(thinking.len(), 1);
    assert!(text(thinking[0]).contains("B_DONE"));
    // B's command never finished: it ends with B, interrupted.
    for item in &b_items {
        assert!(
            !matches!(item.status, ItemStatus::Running | ItemStatus::Pending),
            "{item:?}"
        );
    }
    let parent: Vec<_> = parent_items(&seen)
        .into_iter()
        .filter(|i| kind(i) == "assistant_message")
        .map(|i| text(&i).trim().to_owned())
        .collect();
    assert!(!parent.contains(&"A_FIRST".to_owned()), "{parent:?}");
}

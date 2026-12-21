//! A provider's own subagents (Claude's `Agent` tool): the parent's row, node and card, and the
//! read-only child thread with the subagent's conversation and no runs (`SP:53-181`, `CA:9007-9120`).

mod support;

use kiln_domain::{
    Rejection, SubagentInput, SubagentReport, apply, empty_projection, ingest_subagent,
    orphaned_subagents, subagent_child_thread,
};
use kiln_protocol::ids::{self, ProviderDriverKind, ThreadId};
use kiln_protocol::orchestration::{
    EventBody, ItemStatus, NodeKind, NodeStatus, SubagentOrigin, ThreadProjection,
    ThreadRelationship, TurnItem, TurnItemBody,
};
use serde_json::json;
use support::*;

const TASK: &str = "a35c9b7d354c20172";

fn report(status: ItemStatus) -> SubagentReport {
    SubagentReport {
        run_id: Some(run_id(1)),
        native_thread: None,
        provider_turn_id: Some("provider-turn:1".into()),
        task_id: TASK.into(),
        owner_task_id: None,
        title: Some("Read package.json".into()),
        prompt: "Read the file `package.json` and return its contents.".into(),
        model: Some("claude-haiku-4-5".into()),
        status,
        progress: None,
        result: None,
        ordinal: 1,
    }
}

fn tool_call(status: &str) -> SubagentInput {
    let driver = ProviderDriverKind::from("codex");
    let item: TurnItem = serde_json::from_value(json!({
        "id": ids::turn_item_from_provider_item(&driver, "toolu_read"),
        "threadId": THREAD,
        "runId": run_id(1),
        "nodeId": ids::root_node(&run_id(1)),
        "providerThreadId": null,
        "providerTurnId": "provider-turn:1",
        "nativeItemRef": {"driver": "codex", "nativeId": "toolu_read", "strength": "strong"},
        "parentItemId": null,
        "ordinal": 0,
        "status": status,
        "title": "Read",
        "startedAt": "2026-11-27T21:42:06.000Z",
        "completedAt": null,
        "updatedAt": "2026-11-27T21:42:06.000Z",
        "type": "dynamic_tool",
        "toolName": "Read",
        "input": {"file_path": "package.json"},
    }))
    .unwrap();
    SubagentInput::Item {
        task_id: TASK.into(),
        item,
        message: None,
    }
}

/// The parent (a harness with a running turn) and the child thread, built from the events.
struct World {
    parent: Harness,
    child: Option<ThreadProjection>,
}

impl World {
    fn new() -> Self {
        Self {
            parent: running_thread(),
            child: None,
        }
    }

    fn child_id(&self) -> ThreadId {
        let input = SubagentInput::Updated(report(ItemStatus::Running));
        subagent_child_thread(&input, self.parent.projection(), &self.parent.caps).unwrap()
    }

    fn ingest(&mut self, input: SubagentInput) -> Result<kiln_domain::Plan, Rejection> {
        let now = self.parent.tick(1000);
        let parent = self.parent.projection.as_ref().expect("thread exists");
        let plan = ingest_subagent(
            &input,
            parent,
            self.child.as_ref(),
            &self.parent.caps,
            now,
            &mut self.parent.ids,
        )?;
        for event in &plan.events {
            if event.thread_id.as_str() == THREAD {
                apply(self.parent.projection.as_mut().unwrap(), event);
                continue;
            }
            if let EventBody::ThreadCreated(thread) = &event.body {
                self.child = Some(empty_projection((**thread).clone(), event.occurred_at));
            }
            apply(self.child.as_mut().expect("created first"), event);
        }
        Ok(plan)
    }

    fn child(&self) -> &ThreadProjection {
        self.child.as_ref().expect("child exists")
    }
}

fn types_by_thread(plan: &kiln_domain::Plan) -> Vec<String> {
    plan.events
        .iter()
        .map(|event| {
            let side = if event.thread_id.as_str() == THREAD {
                "parent"
            } else {
                "child"
            };
            format!("{side} {}", event.body.event_type())
        })
        .collect()
}

#[test]
fn a_started_subagent_gets_a_row_a_card_and_a_hidden_child_thread() {
    let mut world = World::new();
    let plan = world
        .ingest(SubagentInput::Updated(report(ItemStatus::Running)))
        .unwrap();
    assert_eq!(
        types_by_thread(&plan),
        [
            "child thread.created",
            "parent node.updated",
            "parent subagent.updated",
            "child node.updated",
            "child message.updated",
            "child turn-item.updated",
            "parent turn-item.updated",
        ]
    );

    let parent = world.parent.projection();
    let run = world.parent.run(1);
    let row = &parent.subagents[0];
    let node_id = ids::node_from_provider_item(&"codex".into(), &format!("task:{TASK}"));
    assert_eq!(row.id, node_id);
    assert_eq!(row.origin, SubagentOrigin::ProviderNative);
    assert_eq!(row.run_id.as_ref(), Some(&run.id));
    assert_eq!(Some(&row.parent_node_id), run.root_node_id.as_ref());
    assert_eq!(row.provider_thread_id, None);
    assert_eq!(row.child_thread_id, Some(world.child_id()));
    assert_eq!(
        row.native_task_ref.as_ref().unwrap().native_id.as_deref(),
        Some(TASK)
    );
    assert_eq!(row.status, ItemStatus::Running);
    assert_eq!(row.model.as_deref(), Some("claude-haiku-4-5"));
    assert_eq!(
        row.model_selection.as_ref().unwrap().model,
        "claude-haiku-4-5"
    );
    let node = parent.nodes.iter().find(|n| n.id == node_id).unwrap();
    assert_eq!(node.kind, NodeKind::Subagent);
    assert!(!node.counts_for_run);
    let card = world
        .parent
        .item_of(|b| matches!(b, TurnItemBody::Subagent(_)))[0]
        .clone();
    assert_eq!(card.title.as_deref(), Some("Read package.json"));
    assert_eq!(card.node_id.as_ref(), Some(&node_id));

    let child = world.child();
    let thread = &child.thread;
    assert_eq!(thread.id.as_str(), world.child_id().as_str());
    assert!(thread.id.as_str().starts_with("thread:subagent:"));
    assert_eq!(
        thread
            .lineage
            .parent_thread_id
            .as_ref()
            .map(|id| id.as_str()),
        Some(THREAD)
    );
    assert_eq!(
        thread.lineage.relationship_to_parent,
        Some(ThreadRelationship::Subagent)
    );
    assert_eq!(
        serde_json::to_value(thread.creation_source).unwrap(),
        "provider"
    );
    assert_eq!(serde_json::to_value(thread.created_by).unwrap(), "agent");
    assert_eq!(thread.title, "Read package.json");
    assert_eq!(thread.model_selection.model, "claude-haiku-4-5");
    assert_eq!(thread.active_provider_thread_id, None);
    assert!(child.runs.is_empty());
    assert!(child.provider_threads.is_empty());
    assert!(child.provider_turns.is_empty());
    let root = &child.nodes[0];
    assert_eq!(root.kind, NodeKind::RootTurn);
    assert_eq!(root.run_id, None);
    assert_eq!(root.status, NodeStatus::Running);
    let prompt = child.turn_items[0].known().unwrap();
    assert_eq!(prompt.ordinal, 100);
    assert_eq!(prompt.run_id, None);
    let TurnItemBody::UserMessage(body) = &prompt.body else {
        panic!("the prompt opens the child: {prompt:?}");
    };
    assert_eq!(
        body.sender_thread_id.as_ref().map(|id| id.as_str()),
        Some(THREAD)
    );
    assert_eq!(child.messages[0].text, report(ItemStatus::Running).prompt);
}

#[test]
fn the_subagents_tool_calls_land_in_its_child_under_their_own_nodes() {
    let mut world = World::new();
    world
        .ingest(SubagentInput::Updated(report(ItemStatus::Running)))
        .unwrap();
    let plan = world.ingest(tool_call("running")).unwrap();
    assert_eq!(
        types_by_thread(&plan),
        ["child node.updated", "child turn-item.updated"]
    );
    world.ingest(tool_call("completed")).unwrap();

    let child = world.child();
    let call = child
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|i| matches!(i.body, TurnItemBody::DynamicTool(_)))
        .unwrap();
    assert_eq!(call.ordinal, 101);
    assert_eq!(call.run_id, None);
    assert_eq!(call.provider_turn_id, None);
    assert_eq!(call.status, ItemStatus::Completed);
    let node = child
        .nodes
        .iter()
        .find(|n| Some(&n.id) == call.node_id.as_ref())
        .unwrap();
    assert_eq!(node.kind, NodeKind::ToolCall);
    assert_eq!(node.status, NodeStatus::Completed);
    assert_eq!(Some(&child.nodes[0].id), node.parent_node_id.as_ref());
    assert!(
        world
            .parent
            .item_of(|b| matches!(b, TurnItemBody::DynamicTool(_)))
            .is_empty()
    );
}

#[test]
fn an_ended_subagent_ends_its_row_root_and_open_work() {
    let mut world = World::new();
    world
        .ingest(SubagentInput::Updated(report(ItemStatus::Running)))
        .unwrap();
    world.ingest(tool_call("running")).unwrap();
    let mut done = report(ItemStatus::Interrupted);
    done.progress = Some("Reading package.json".into());
    world.ingest(SubagentInput::Updated(done)).unwrap();

    let row = &world.parent.projection().subagents[0];
    assert_eq!(row.status, ItemStatus::Interrupted);
    assert!(row.completed_at.is_some());
    let card = world
        .parent
        .item_of(|b| matches!(b, TurnItemBody::Subagent(_)))[0]
        .clone();
    assert_eq!(card.status, ItemStatus::Interrupted);
    let TurnItemBody::Subagent(body) = &card.body else {
        unreachable!()
    };
    assert_eq!(body.progress.as_deref(), Some("Reading package.json"));
    let child = world.child();
    assert!(
        child
            .nodes
            .iter()
            .all(|n| n.status == NodeStatus::Interrupted)
    );
    assert!(
        child
            .turn_items
            .iter()
            .filter_map(TurnItem::known)
            .all(|i| !matches!(i.status, ItemStatus::Running | ItemStatus::Pending))
    );
    // Still one card and one row.
    assert_eq!(world.parent.projection().subagents.len(), 1);
    assert_eq!(
        world
            .parent
            .item_of(|b| matches!(b, TurnItemBody::Subagent(_)))
            .len(),
        1
    );
}

#[test]
fn the_child_takes_no_messages() {
    let mut world = World::new();
    world
        .ingest(SubagentInput::Updated(report(ItemStatus::Running)))
        .unwrap();
    let child = world.child().clone();
    let command = serde_json::from_value(json!({
        "type": "message.dispatch",
        "commandId": "cmd-to-child",
        "createdBy": "user",
        "creationSource": "web",
        "threadId": child.thread.id,
        "messageId": "m-child",
        "text": "hello?",
        "attachments": [],
        "dispatchMode": {"type": "start_immediately"},
    }))
    .unwrap();
    let rejection = kiln_domain::decide(
        &command,
        Some(&child),
        &world.parent.caps,
        world.parent.now(),
        &mut world.parent.ids,
    )
    .unwrap_err();
    assert_eq!(
        rejection.to_string(),
        "This subagent is run by its provider and cannot take messages. Message the parent thread instead."
    );

    // A metadata update that would continue the thread is a send too.
    let command = serde_json::from_value(json!({
        "type": "thread.metadata.update",
        "commandId": "cmd-continue-child",
        "threadId": child.thread.id,
        "continuation": {"messageId": "m-continue", "text": "and then?"},
    }))
    .unwrap();
    let rejection = kiln_domain::decide(
        &command,
        Some(&child),
        &world.parent.caps,
        world.parent.now(),
        &mut world.parent.ids,
    )
    .unwrap_err();
    assert!(
        matches!(rejection, Rejection::SubagentReadOnly(_)),
        "{rejection:?}"
    );
}

#[test]
fn a_restart_cancels_the_subagents_it_left_running() {
    let mut world = World::new();
    world
        .ingest(SubagentInput::Updated(report(ItemStatus::Running)))
        .unwrap();
    let orphans = orphaned_subagents(world.parent.projection());
    assert_eq!(orphans.len(), 1);
    let plan = world
        .ingest(SubagentInput::Updated(orphans[0].clone()))
        .unwrap();
    assert!(!types_by_thread(&plan).contains(&"child thread.metadata-updated".to_owned()));
    assert_eq!(
        world.parent.projection().subagents[0].status,
        ItemStatus::Cancelled
    );
    assert_eq!(world.child().nodes[0].status, NodeStatus::Cancelled);
    assert!(orphaned_subagents(world.parent.projection()).is_empty());
}

#[test]
fn a_nested_subagent_hangs_off_its_owner_and_lives_under_the_root_thread() {
    let mut world = World::new();
    world
        .ingest(SubagentInput::Updated(report(ItemStatus::Running)))
        .unwrap();
    let mut nested = report(ItemStatus::Running);
    nested.task_id = "nested-task".into();
    nested.owner_task_id = Some(TASK.into());
    nested.ordinal = 2;
    let plan = ingest_subagent(
        &SubagentInput::Updated(nested),
        world.parent.projection.as_ref().unwrap(),
        None,
        &world.parent.caps,
        world.parent.now(),
        &mut world.parent.ids,
    )
    .unwrap();
    let row = plan
        .events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::SubagentUpdated(row) => Some(row.clone()),
            _ => None,
        })
        .unwrap();
    let owner = ids::node_from_provider_item(&"codex".into(), &format!("task:{TASK}"));
    assert_eq!(row.parent_node_id, owner);
    assert_eq!(row.thread_id.as_str(), THREAD);
    let created = plan
        .events
        .iter()
        .find_map(|e| match &e.body {
            EventBody::ThreadCreated(thread) => Some(thread.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        created
            .lineage
            .parent_thread_id
            .as_ref()
            .map(|id| id.as_str()),
        Some(THREAD)
    );
}

#[test]
fn a_thread_that_is_not_this_parents_subagent_is_never_taken_over() {
    let mut world = World::new();
    // Something else already sits at the subagent's thread id: a plain thread.
    let mut stranger = running_thread().projection().clone();
    stranger.thread.id = world.child_id();
    world.child = Some(stranger);
    let refused = world
        .ingest(SubagentInput::Updated(report(ItemStatus::Running)))
        .unwrap_err();
    assert!(matches!(refused, Rejection::Invalid(_)), "{refused:?}");
}

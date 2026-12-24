//! Mirroring diffs, on the real shell and thread fixtures.

use chrono::{TimeZone, Utc};
use kiln_client::shell::ShellState;
use kiln_client::supervisor::ConnectionState as Supervised;
use kiln_protocol::orchestration as wire;
use serde_json::Value;

use super::*;
use crate::model::*;

fn fixture(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/../kiln-protocol/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn shell_state() -> ShellState {
    let mut state = ShellState::default();
    for item in fixture("shell_stream.json").into_iter().take(2) {
        state.apply(serde_json::from_value(item).unwrap());
    }
    state
}

fn env(state: &Supervised) -> Environment {
    map::environment("env-1", "Box", EnvironmentKind::Remote, state)
}

#[test]
fn the_first_sync_announces_the_environment_projects_and_threads() {
    let mut mirror = EnvMirror::default();
    let updates = mirror.sync(env(&Supervised::Ready), &shell_state());
    assert!(
        matches!(&updates[0], Update::EnvironmentUpserted(e) if e.connection == ConnectionState::Connected)
    );
    let projects = updates
        .iter()
        .find_map(|update| match update {
            Update::InitialProjects {
                environment_id,
                projects,
            } if environment_id.as_str() == "env-1" => Some(projects),
            _ => None,
        })
        .expect("first project snapshot");
    assert_eq!(projects[0].environment_id, EnvironmentId::new("env-1"));
    let threads = updates
        .iter()
        .filter(|u| matches!(u, Update::ThreadUpserted(_)))
        .count();
    assert_eq!((projects.len(), threads), (1, 2));
}

#[test]
fn an_unchanged_state_produces_no_updates_and_a_connection_change_only_the_environment() {
    let mut mirror = EnvMirror::default();
    let state = shell_state();
    mirror.sync(env(&Supervised::Ready), &state);
    assert!(mirror.sync(env(&Supervised::Ready), &state).is_empty());
    let updates = mirror.sync(env(&Supervised::AuthFailed { error: "no".into() }), &state);
    assert_eq!(updates.len(), 1);
    assert!(
        matches!(&updates[0], Update::EnvironmentUpserted(e) if e.connection == ConnectionState::AuthFailed)
    );
}

#[test]
fn changed_and_vanished_threads_and_projects_are_diffed() {
    let mut mirror = EnvMirror::default();
    let mut state = shell_state();
    mirror.sync(env(&Supervised::Ready), &state);

    let first = state.threads.keys().next().unwrap().clone();
    state.threads.get_mut(&first).unwrap().title = "Renamed".into();
    let second = state.threads.keys().nth(1).unwrap().clone();
    state.threads.remove(&second);
    state.projects.clear();

    let updates = mirror.sync(env(&Supervised::Ready), &state);
    assert!(
        updates
            .iter()
            .any(|u| matches!(u, Update::ThreadUpserted(t) if t.title == "Renamed"))
    );
    assert!(
        updates
            .iter()
            .any(|u| matches!(u, Update::ThreadRemoved(id) if id.as_str() == second.as_str()))
    );
    assert!(
        updates
            .iter()
            .any(|u| matches!(u, Update::ProjectRemoved(id) if id.as_str() == "project-a"))
    );
}

#[test]
fn archived_threads_arrive_flagged() {
    let mut mirror = EnvMirror::default();
    let mut state = shell_state();
    let (id, thread) = state.threads.pop_first().unwrap();
    state.archived_threads.insert(id, thread);
    let updates = mirror.sync(env(&Supervised::Ready), &state);
    assert_eq!(
        updates
            .iter()
            .filter(|u| matches!(u, Update::ThreadUpserted(t) if t.archived))
            .count(),
        1
    );
}

// ---- transcript diffs --------------------------------------------------------------------

fn items() -> Vec<Arc<TranscriptItem>> {
    let snapshot = fixture("thread_snapshots.json").remove(0);
    let projection: wire::ThreadProjection =
        serde_json::from_value(snapshot["projection"].clone()).unwrap();
    map::shared_transcript(&projection)
}

fn tid() -> ThreadId {
    ThreadId::new("t")
}

#[test]
fn the_first_projection_loads_the_whole_transcript() {
    let mut next = items();
    let updates = transcript_updates(&tid(), None, &mut next);
    assert!(
        matches!(&updates[..], [Update::TranscriptLoaded { items, .. }] if items.len() == next.len())
    );
}

#[test]
fn streamed_changes_become_item_upserts() {
    let prev = items();
    let mut next = prev.clone();
    // The last item changes in place and a new one is appended.
    if let ItemKind::AssistantMessage { markdown, .. }
    | ItemKind::UserMessage { text: markdown, .. } =
        &mut Arc::make_mut(next.last_mut().unwrap()).kind
    {
        markdown.push_str(" more");
    } else if let ItemKind::ToolCall { detail, .. } =
        &mut Arc::make_mut(next.last_mut().unwrap()).kind
    {
        detail.push_str(" more");
    }
    next.push(Arc::new(TranscriptItem {
        turn: Default::default(),
        id: ItemId::new("new"),
        created_at: Utc.timestamp_opt(1_800_000_000, 0).unwrap(),
        kind: ItemKind::UserMessage {
            text: "hi".into(),
            attachments: Vec::new(),
            context: Vec::new(),
        },
    }));
    let updates = transcript_updates(&tid(), Some(&prev), &mut next);
    let upserted: Vec<_> = updates
        .iter()
        .map(|u| match u {
            Update::ItemUpserted { item, .. } => item.id.0.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        upserted,
        [prev.last().unwrap().id.0.clone(), "new".to_string()]
    );
}

#[test]
fn an_unchanged_projection_sends_nothing_and_a_reordering_reloads() {
    let prev = items();
    assert!(transcript_updates(&tid(), Some(&prev), &mut prev.clone()).is_empty());
    let mut reordered = prev.clone();
    reordered.swap(0, 1);
    assert!(matches!(
        &transcript_updates(&tid(), Some(&prev), &mut reordered)[..],
        [Update::TranscriptLoaded { .. }]
    ));
    let mut shorter = prev[..prev.len() - 1].to_vec();
    assert!(matches!(
        &transcript_updates(&tid(), Some(&prev), &mut shorter)[..],
        [Update::TranscriptLoaded { .. }]
    ));
}

#[test]
fn broadcasts_and_reloads_share_unchanged_transcript_items() {
    let mut hub = Hub::default();
    let (first_rx, second_rx) = (hub.subscribe(), hub.subscribe());
    for receiver in [&first_rx, &second_rx] {
        assert!(matches!(receiver.try_recv(), Ok(Update::Snapshot(_))));
    }
    let mut prev = items();
    for update in transcript_updates(&tid(), None, &mut prev) {
        hub.broadcast(update);
    }
    let loaded = |receiver: &async_channel::Receiver<Update>| {
        let Update::TranscriptLoaded { items, .. } = receiver.try_recv().unwrap() else {
            panic!("expected a transcript load");
        };
        items
    };
    let first = loaded(&first_rx);
    let second = loaded(&second_rx);
    assert!(Arc::ptr_eq(&first[0], &second[0]));

    // Independently mapped items have the same values but different allocations.
    let mut next = items();
    next.swap(0, 1);
    for update in transcript_updates(&tid(), Some(&prev), &mut next) {
        hub.broadcast(update);
    }
    let reloaded = loaded(&first_rx);
    assert!(Arc::ptr_eq(&first[0], &reloaded[1]));
    assert!(Arc::ptr_eq(&reloaded[1], &loaded(&second_rx)[1]));

    let mut model = crate::model::AppState::default();
    model.apply(Update::TranscriptLoaded {
        thread_id: tid(),
        items: reloaded,
    });
    assert!(Arc::ptr_eq(&first[0], &model.transcript(&tid()).items()[1]));
}

//! Slice 1: committed events show up in the thread projection and the shells.

mod common;

use std::collections::BTreeMap;

use kiln_protocol::orchestration::{
    ConversationMessage, DomainEvent, EventBody, Run, ShellThreadStatus, TurnItem,
};
use kiln_store::{Commit, NewEvent};

#[test]
fn committed_events_reflect_in_projection_and_shells() {
    let t = common::open();
    let events = common::busiest_thread_events();
    let thread_id = match &events[0] {
        NewEvent::Thread(e) => e.thread_id.clone(),
        _ => unreachable!(),
    };

    let committed = t
        .store
        .commit(Commit {
            events: events.clone(),
            ..Commit::default()
        })
        .unwrap();
    assert!(!committed.replayed);
    assert_eq!(committed.events.len(), events.len());
    let sequences: Vec<u64> = committed.events.iter().map(|e| e.sequence).collect();
    assert_eq!(sequences, (1..=events.len() as u64).collect::<Vec<_>>());
    assert_eq!(committed.sequence, events.len() as u64);
    assert_eq!(t.store.head_sequence().unwrap(), events.len() as u64);

    // Expected entities: the last event per id wins (events carry whole entities).
    let mut runs = BTreeMap::new();
    let mut items = BTreeMap::new();
    let mut messages = BTreeMap::new();
    for e in &events {
        let NewEvent::Thread(DomainEvent { body, .. }) = e else {
            continue;
        };
        match body {
            EventBody::RunCreated(r) | EventBody::RunUpdated(r) => {
                runs.insert(r.id.to_string(), Run::clone(r));
            }
            EventBody::TurnItemUpdated(i) => {
                if let TurnItem::Known(k) = i {
                    items.insert(k.id.to_string(), i.clone());
                }
            }
            EventBody::MessageUpdated(m) => {
                messages.insert(m.id.to_string(), ConversationMessage::clone(m));
            }
            _ => {}
        }
    }

    let projection = t.store.thread_projection(&thread_id).unwrap().unwrap();
    assert_eq!(projection.thread.id, thread_id);
    assert_eq!(projection.runs.len(), runs.len());
    for run in &projection.runs {
        assert_eq!(run, &runs[run.id.as_str()]);
    }
    assert!(
        projection
            .runs
            .windows(2)
            .all(|w| w[0].ordinal < w[1].ordinal)
    );
    assert_eq!(projection.messages.len(), messages.len());
    assert_eq!(projection.turn_items.len(), items.len());
    let ordinals: Vec<u64> = projection
        .turn_items
        .iter()
        .map(|i| i.known().unwrap().ordinal)
        .collect();
    assert!(
        ordinals.windows(2).all(|w| w[0] < w[1]),
        "ordered by ordinal"
    );
    assert_eq!(projection.visible_turn_items.len(), items.len());
    for (position, visible) in projection.visible_turn_items.iter().enumerate() {
        assert_eq!(visible.position, position as u64);
        assert_eq!(visible.source_thread_id, thread_id);
        assert_eq!(&visible.item, &projection.turn_items[position]);
    }
    assert!(!projection.provider_turns.is_empty());
    assert!(!projection.checkpoints.is_empty());

    // Shell: status follows the latest run; counts follow the items.
    let snapshot = t.store.shell_snapshot().unwrap();
    assert_eq!(snapshot.snapshot_sequence, events.len() as u64);
    assert_eq!(snapshot.threads.len(), 1);
    let shell = &snapshot.threads[0];
    let latest = runs.values().max_by_key(|r| r.ordinal).unwrap();
    assert_eq!(shell.id, thread_id);
    assert_eq!(shell.latest_run_id.as_ref(), Some(&latest.id));
    assert_eq!(
        serde_json::to_value(shell.status).unwrap(),
        serde_json::to_value(latest.status).unwrap()
    );
    assert_ne!(shell.status, ShellThreadStatus::Idle);
    assert_eq!(shell.item_count, items.len() as u64);

    assert!(t.store.thread_projection(&"nope".into()).unwrap().is_none());
}

fn project_event(id: &str, title: &str, kind: &str) -> NewEvent {
    use kiln_store::{ProjectEvent, ProjectEventBody};
    let shell = serde_json::from_value(serde_json::json!({
        "id": "project-1", "title": title, "workspaceRoot": "/tmp/p",
        "defaultModelSelection": null, "scripts": [],
        "createdAt": "2026-11-29T00:00:00.000Z", "updatedAt": "2026-11-29T00:00:00.000Z"
    }))
    .unwrap();
    NewEvent::Project(ProjectEvent {
        id: id.into(),
        project_id: "project-1".into(),
        occurred_at: "2026-11-29T00:00:00.000Z".parse().unwrap(),
        body: match kind {
            "created" => ProjectEventBody::Created(Box::new(shell)),
            "updated" => ProjectEventBody::MetaUpdated(Box::new(shell)),
            _ => ProjectEventBody::Deleted {
                deleted_at: "2026-11-29T01:00:00.000Z".into(),
            },
        },
    })
}

#[test]
fn projects_share_the_sequence_and_show_in_shells() {
    let t = common::open();
    let threads = common::busiest_thread_events();
    t.store
        .write_events(vec![project_event("e1", "One", "created")])
        .unwrap();
    t.store.write_events(threads).unwrap();
    t.store
        .write_events(vec![project_event("e2", "Renamed", "updated")])
        .unwrap();

    let snapshot = t.store.shell_snapshot().unwrap();
    assert_eq!(snapshot.projects.len(), 1);
    assert_eq!(snapshot.projects[0].title, "Renamed");
    assert_eq!(snapshot.snapshot_sequence, t.store.head_sequence().unwrap());
    // The project's events are in the same log, in order.
    let log = t.store.read_events_after(0, None, None).unwrap();
    assert_eq!(log.first().unwrap().sequence, 1);
    assert_eq!(log.last().unwrap().sequence, snapshot.snapshot_sequence);
    assert!(matches!(log[0].event, NewEvent::Project(_)));

    t.store
        .write_events(vec![project_event("e3", "", "deleted")])
        .unwrap();
    assert!(t.store.shell_snapshot().unwrap().projects.is_empty());

    // An update does not undelete; only `project.created` does.
    t.store
        .write_events(vec![project_event("e4", "Late edit", "updated")])
        .unwrap();
    assert!(t.store.shell_snapshot().unwrap().projects.is_empty());
    t.store
        .write_events(vec![project_event("e5", "Back", "created")])
        .unwrap();
    assert_eq!(t.store.shell_snapshot().unwrap().projects[0].title, "Back");
}

#[test]
fn events_read_back_equal_what_was_written() {
    let t = common::open();
    let events = common::busiest_thread_events();
    t.store.write_events(events.clone()).unwrap();
    let back = t.store.read_events_after(0, None, None).unwrap();
    assert_eq!(back.len(), events.len());
    for (written, read) in events.iter().zip(&back) {
        assert_eq!(&read.event, written);
        assert_eq!(read.command_id, None);
    }
    // Per-thread reads and limits.
    let thread_id = match &events[0] {
        NewEvent::Thread(e) => e.thread_id.clone(),
        _ => unreachable!(),
    };
    assert_eq!(
        t.store
            .read_events_after(0, Some(&thread_id), Some(3))
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        t.store.read_events_after(5, None, None).unwrap()[0].sequence,
        6
    );
}

#[test]
fn a_project_and_a_thread_snapshot_can_be_read_by_id() {
    let t = common::open();
    assert!(t.store.project(&"project-1".into()).unwrap().is_none());
    t.store
        .write_events(vec![project_event("e1", "One", "created")])
        .unwrap();
    assert_eq!(
        t.store.project(&"project-1".into()).unwrap().unwrap().title,
        "One"
    );
    assert_eq!(t.store.projects().unwrap().len(), 1);
    t.store
        .write_events(vec![project_event("e2", "", "deleted")])
        .unwrap();
    assert!(t.store.project(&"project-1".into()).unwrap().is_none());

    let events = common::busiest_thread_events();
    let NewEvent::Thread(created) = &events[0] else {
        unreachable!()
    };
    let thread_id = created.thread_id.clone();
    let (head, none) = t.store.thread_snapshot(&"nope".into()).unwrap();
    assert!((head, none.is_none()) == (t.store.head_sequence().unwrap(), true));
    t.store.write_events(events).unwrap();
    let (head, projection) = t.store.thread_snapshot(&thread_id).unwrap();
    assert_eq!(head, t.store.head_sequence().unwrap());
    assert_eq!(projection.unwrap().thread.id, thread_id);
}

#[test]
fn a_link_update_changes_the_stored_pull_request_without_moving_the_thread() {
    use kiln_protocol::orchestration::{
        LinkSource, PullRequestLink, PullRequestSnapshot, PullRequestState,
    };

    let t = common::open();
    let mut events = common::busiest_thread_events();
    let link = |state: PullRequestState, title: &str| PullRequestLink {
        host: "github.com".into(),
        repository: "acme/app".into(),
        number: 7,
        url: "https://github.com/acme/app/pull/7".into(),
        repository_web_url: None,
        source: LinkSource::Agent,
        linked_at: "2026-11-29T11:00:00.000Z".into(),
        snapshot: Some(PullRequestSnapshot {
            state,
            title: title.into(),
            head_branch: "feature".into(),
            base_branch: "main".into(),
            is_draft: false,
            updated_at: Some("2026-11-29T11:30:00Z".into()),
            synced_at: "2026-11-29T11:31:00.000Z".into(),
            closed_at: None,
            merged_at: None,
            author: None,
            additions: None,
            deletions: None,
            changed_files: None,
            review_decision: None,
            checks_state: None,
            mergeability: None,
            rebase_required: None,
        }),
        stack: None,
        watch: None,
        ended_watch: None,
    };
    // Every event that carries the whole thread would otherwise replace its links again.
    for event in &mut events {
        let NewEvent::Thread(event) = event else {
            continue;
        };
        match &mut event.body {
            EventBody::ThreadCreated(thread) => {
                thread.pull_requests = Some(vec![link(PullRequestState::Open, "Before")]);
            }
            EventBody::ThreadChanged(_, thread) => {
                thread.pull_requests = Some(vec![link(PullRequestState::Open, "Before")]);
            }
            _ => {}
        }
    }
    let NewEvent::Thread(created) = &events[0] else {
        unreachable!()
    };
    let thread_id = created.thread_id.clone();
    let created = created.clone();
    let mut update = created;
    update.id = "event:link-updated".into();
    let mut watched = link(PullRequestState::Merged, "After");
    watched.watch = Some(
        serde_json::from_value(serde_json::json!({
            "startedAt": "2026-11-29T11:00:00.000Z", "headSha": null, "failedChecks": [],
            "passed": true, "remarksThrough": "2026-11-29T11:00:00.000Z", "remarkIds": [],
            "conflicting": false, "wakes": 0, "checksPending": false,
        }))
        .unwrap(),
    );
    update.body = EventBody::ThreadPullRequestLinkUpdated(Box::new(watched));
    events.push(NewEvent::Thread(update));
    t.store
        .commit(Commit {
            events,
            ..Commit::default()
        })
        .unwrap();

    let stored = t.store.thread_projection(&thread_id).unwrap().unwrap();
    let snapshot = t.store.shell_snapshot().unwrap();
    let shell = snapshot.threads[0].clone();
    for links in [
        stored.thread.pull_requests.clone().unwrap(),
        shell.pull_requests.clone().unwrap(),
    ] {
        let snapshot = links[0].snapshot.as_ref().unwrap();
        assert_eq!(snapshot.state, PullRequestState::Merged);
        assert_eq!(snapshot.title, "After");
    }
    assert_eq!(
        shell.updated_at, stored.thread.updated_at,
        "the shell follows the stored thread"
    );
    // The fixture thread's run is still active, and T3 reports no background work then.
    assert!(shell.active_run_id.is_some());
    assert_eq!(shell.pending_background_tasks, Some(vec![]));
}

#[test]
fn a_watched_pull_request_is_pending_background_work_of_an_idle_thread() {
    use kiln_protocol::orchestration::PullRequestLink;

    let t = common::open();
    let NewEvent::Thread(mut created) = common::busiest_thread_events().remove(0) else {
        unreachable!()
    };
    let EventBody::ThreadCreated(thread) = &mut created.body else {
        unreachable!()
    };
    let link: PullRequestLink = serde_json::from_value(serde_json::json!({
        "host": "github.com", "repository": "acme/app", "number": 7,
        "url": "https://github.com/acme/app/pull/7", "source": "agent",
        "linkedAt": "2026-11-29T11:00:00.000Z", "snapshot": null, "stack": null,
        "watch": {
            "startedAt": "2026-11-29T11:00:00.000Z", "headSha": null, "failedChecks": [],
            "passed": false, "remarksThrough": "2026-11-29T11:00:00.000Z", "remarkIds": [],
            "conflicting": false, "wakes": 0, "checksPending": true,
        },
    }))
    .unwrap();
    thread.pull_requests = Some(vec![link]);
    t.store
        .write_events(vec![NewEvent::Thread(created)])
        .unwrap();

    let shell = t.store.shell_snapshot().unwrap().threads.remove(0);
    assert_eq!(shell.active_run_id, None);
    let tasks = shell.pending_background_tasks.unwrap();
    assert_eq!(
        serde_json::to_value(&tasks).unwrap(),
        serde_json::json!([{
            "kind": "monitor",
            "taskId": "pull-request-watch:github.com/acme/app#7",
            "description": "Watching pull request #7",
            "awaited": true,
        }])
    );
}

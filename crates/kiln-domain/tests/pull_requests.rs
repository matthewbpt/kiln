//! Linking, unlinking, syncing and watching pull requests, after `Orchestrator.ts:5366-5720`.

mod support;

use kiln_domain::Rejection;
use kiln_protocol::orchestration::{
    EventBody, LinkSource, PullRequestState, ThreadChange, pull_request_badge,
};
use serde_json::{Value, json};
use support::*;

const URL: &str = "https://github.com/acme/app/pull/7";

fn cmd(kind: &str, extra: Value) -> Value {
    let mut command =
        json!({"type": kind, "commandId": format!("cmd-{kind}-{}", rand_id()), "threadId": THREAD});
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

fn rand_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn key(number: u64) -> Value {
    json!({"host": "github.com", "repository": "acme/app", "number": number})
}

fn with_key(kind: &str, number: u64, extra: Value) -> Value {
    let mut command = cmd(kind, key(number));
    for (k, v) in extra.as_object().unwrap() {
        command[k] = v.clone();
    }
    command
}

fn link(h: &mut Harness, number: u64, source: &str) {
    h.dispatch(with_key(
        "thread.pull-request.link",
        number,
        json!({"url": format!("https://github.com/acme/app/pull/{number}"), "source": source}),
    ))
    .unwrap();
}

fn snapshot(state: &str, head: &str, base: &str) -> Value {
    json!({"state": state, "title": "Add things", "headBranch": head, "baseBranch": base,
        "isDraft": false, "updatedAt": "2026-11-27T22:00:00Z", "syncedAt": "2026-11-27T22:01:00.000Z",
        "mergedAt": if state == "merged" { json!("2026-11-27T22:00:00Z") } else { Value::Null },
        "checksState": "pending"})
}

#[test]
fn linking_appends_a_link_and_emits_the_whole_thread() {
    let mut h = Harness::with_thread();
    let plan = h
        .dispatch(with_key(
            "thread.pull-request.link",
            7,
            json!({"url": URL, "source": "agent"}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.pull-request-synced"]);
    let EventBody::ThreadChanged(ThreadChange::PullRequestSynced, thread) = &plan.events[0].body
    else {
        panic!("expected the whole thread");
    };
    let links = thread.pull_requests.as_ref().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].source, LinkSource::Agent);
    assert_eq!(links[0].url, URL);
    assert!(links[0].snapshot.is_none() && links[0].stack.is_none());
    assert_eq!(links[0].linked_at, h.now().to_string());
    assert_eq!(h.shell().pull_requests.unwrap().len(), 1);
}

#[test]
fn linking_the_same_pull_request_again_changes_nothing() {
    let mut h = Harness::with_thread();
    link(&mut h, 7, "agent");
    let before = h.projection().thread.pull_requests.clone();
    let updated_at = h.projection().thread.updated_at;
    // Host and repository are compared lower-cased.
    h.dispatch(cmd(
        "thread.pull-request.link",
        json!({"host": "GitHub.com", "repository": "Acme/App", "number": 7, "url": URL, "source": "manual"}),
    ))
    .unwrap();
    assert_eq!(h.projection().thread.pull_requests, before);
    assert_eq!(
        h.projection().thread.updated_at,
        updated_at,
        "no change is no activity"
    );
}

#[test]
fn a_manual_link_keeps_the_branch_pull_request_as_a_link() {
    let mut h = Harness::with_thread();
    let branch = json!({"projectId": "project-1", "repository": "acme/app", "number": 3,
        "url": "https://github.com/acme/app/pull/3"});
    h.dispatch(cmd(
        "thread.pull-request.sync",
        json!({"projectId": "project-1", "snapshotSequence": 1,
            "expected": {"workspaceRoot": "/work/project-1", "branch": null, "worktreePath": null,
                "linkedPullRequest": null, "branchPullRequest": null},
            "branchPullRequest": branch}),
    ))
    .unwrap();
    link(&mut h, 7, "manual");
    let numbers: Vec<u64> = h
        .projection()
        .thread
        .links()
        .iter()
        .map(|l| l.number)
        .collect();
    assert_eq!(
        numbers,
        vec![3, 7],
        "the branch's PR comes first, as a manual link"
    );
}

#[test]
fn an_agent_link_does_not_keep_the_branch_pull_request() {
    let mut h = Harness::with_thread();
    h.dispatch(cmd(
        "thread.pull-request.sync",
        json!({"projectId": "project-1", "snapshotSequence": 1,
            "expected": {"workspaceRoot": "/work/project-1", "branch": null, "worktreePath": null,
                "linkedPullRequest": null, "branchPullRequest": null},
            "branchPullRequest": {"projectId": "project-1", "repository": "acme/app", "number": 3,
                "url": "https://github.com/acme/app/pull/3"}}),
    ))
    .unwrap();
    link(&mut h, 7, "agent");
    assert_eq!(h.projection().thread.links().len(), 1);
}

#[test]
fn unlinking_removes_a_plain_link_and_tombstones_a_stack_member() {
    let mut h = Harness::with_thread();
    link(&mut h, 7, "manual");
    link(&mut h, 8, "stack");
    h.dispatch(with_key("thread.pull-request.unlink", 7, json!({})))
        .unwrap();
    h.dispatch(with_key("thread.pull-request.unlink", 8, json!({})))
        .unwrap();
    let links = h.projection().thread.links();
    assert_eq!(
        links.len(),
        1,
        "the plain link is gone, the stack one stays"
    );
    assert_eq!(links[0].number, 8);
    assert_eq!(links[0].source, LinkSource::StackDismissed);
    assert_eq!(pull_request_badge(&links), None, "tombstones are invisible");

    // Linking it again by hand brings it back; a stack sync would not.
    link(&mut h, 8, "stack");
    assert_eq!(
        h.projection().thread.links()[0].source,
        LinkSource::StackDismissed
    );
    link(&mut h, 8, "manual");
    assert_eq!(h.projection().thread.links()[0].source, LinkSource::Manual);
}

#[test]
fn unlinking_an_unknown_pull_request_is_not_an_error() {
    let mut h = Harness::with_thread();
    let updated_at = h.projection().thread.updated_at;
    let plan = h
        .dispatch(with_key("thread.pull-request.unlink", 99, json!({})))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.pull-request-synced"]);
    assert!(h.projection().thread.links().is_empty());
    assert_eq!(h.projection().thread.updated_at, updated_at);
}

#[test]
fn a_snapshot_sync_updates_one_link_without_moving_updated_at() {
    let mut h = Harness::with_thread();
    link(&mut h, 7, "agent");
    let updated_at = h.projection().thread.updated_at;
    h.tick(60_000);
    let plan = h
        .dispatch(with_key(
            "thread.pull-request-link.sync",
            7,
            json!({"snapshot": snapshot("merged", "feature", "main"), "stack": null}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.pull-request-link-updated"]);
    let EventBody::ThreadPullRequestLinkUpdated(updated) = &plan.events[0].body else {
        panic!("expected the link");
    };
    assert_eq!(updated.number, 7);
    let thread = &h.projection().thread;
    assert_eq!(thread.updated_at, updated_at, "a poll is not activity");
    assert_eq!(h.projection().updated_at, updated_at);
    let snapshot = thread.links()[0].snapshot.clone().unwrap();
    assert_eq!(snapshot.state, PullRequestState::Merged);
    assert_eq!(snapshot.title, "Add things");
    // The shell the sidebar reads carries the new state.
    assert_eq!(
        h.shell().pull_requests.unwrap()[0]
            .snapshot
            .as_ref()
            .unwrap()
            .state,
        PullRequestState::Merged
    );
}

#[test]
fn a_snapshot_sync_for_a_link_the_thread_lost_emits_nothing() {
    let mut h = Harness::with_thread();
    let plan = h
        .dispatch(with_key(
            "thread.pull-request-link.sync",
            7,
            json!({"snapshot": snapshot("open", "a", "main"), "stack": null}),
        ))
        .unwrap();
    assert!(plan.events.is_empty());
}

fn expected(branch: Value) -> Value {
    json!({"workspaceRoot": "/work/project-1", "branch": branch, "worktreePath": null,
        "linkedPullRequest": null, "branchPullRequest": null})
}

#[test]
fn discovery_sets_the_branch_pull_request_only_if_the_thread_is_as_it_read_it() {
    let mut h = Harness::with_thread();
    let branch_pr = json!({"projectId": "project-1", "repository": "acme/app", "number": 5,
        "url": "https://github.com/acme/app/pull/5"});
    let updated_at = h.projection().thread.updated_at;
    // The thread has no branch, so an `expected` branch of "feature" is stale.
    let stale = h
        .dispatch(cmd(
            "thread.pull-request.sync",
            json!({"projectId": "project-1", "snapshotSequence": 1,
                "expected": expected(json!("feature")), "branchPullRequest": branch_pr}),
        ))
        .unwrap_err();
    assert_eq!(
        stale.to_string(),
        "Thread thread-1 changed before pull request discovery."
    );
    let plan = h
        .dispatch(cmd(
            "thread.pull-request.sync",
            json!({"projectId": "project-1", "snapshotSequence": 1,
                "expected": expected(Value::Null), "branchPullRequest": branch_pr}),
        ))
        .unwrap();
    assert_eq!(event_types(&plan), ["thread.pull-request-synced"]);
    let thread = &h.projection().thread;
    assert_eq!(
        thread
            .branch_pull_request
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .number,
        5
    );
    assert_eq!(thread.updated_at, updated_at, "discovery is not activity");
    // Another project root means the checkout moved.
    h.caps.workspace_root = "/elsewhere".into();
    let moved = h
        .dispatch(cmd(
            "thread.pull-request.sync",
            json!({"projectId": "project-1", "snapshotSequence": 1,
                "expected": json!({"workspaceRoot": "/work/project-1", "branch": null, "worktreePath": null,
                    "linkedPullRequest": null, "branchPullRequest": branch_pr}),
                "branchPullRequest": null}),
        ))
        .unwrap_err();
    assert!(matches!(moved, Rejection::Invalid(_)));
}

#[test]
fn discovery_replaces_a_legacy_link_that_ended_with_the_open_one() {
    let mut h = Harness::with_thread();
    let old = json!({"projectId": "project-1", "repository": "acme/app", "number": 1,
        "url": "https://github.com/acme/app/pull/1"});
    let new = json!({"projectId": "project-1", "repository": "acme/app", "number": 2,
        "url": "https://github.com/acme/app/pull/2"});
    let base = json!({"workspaceRoot": "/work/project-1", "branch": null, "worktreePath": null});
    let with = |linked: &Value, branch: &Value| {
        let mut e = base.clone();
        e["linkedPullRequest"] = linked.clone();
        e["branchPullRequest"] = branch.clone();
        e
    };
    h.dispatch(cmd(
        "thread.pull-request.sync",
        json!({"projectId": "project-1", "snapshotSequence": 1,
            "expected": with(&Value::Null, &Value::Null), "branchPullRequest": old, "linkedPullRequest": old}),
    ))
    .unwrap();
    assert_eq!(h.projection().thread.links()[0].number, 1);
    h.dispatch(cmd(
        "thread.pull-request.sync",
        json!({"projectId": "project-1", "snapshotSequence": 2,
            "expected": with(&old, &old), "branchPullRequest": new, "linkedPullRequest": new}),
    ))
    .unwrap();
    let links = h.projection().thread.links();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].number, 2);
    assert_eq!(links[0].source, LinkSource::Manual);
}

#[test]
fn unlinking_the_last_visible_link_clears_the_legacy_link_too() {
    let mut h = Harness::with_thread();
    let pr = json!({"projectId": "project-1", "repository": "acme/app", "number": 1,
        "url": "https://github.com/acme/app/pull/1"});
    h.dispatch(cmd(
        "thread.pull-request.sync",
        json!({"projectId": "project-1", "snapshotSequence": 1,
            "expected": expected(Value::Null), "branchPullRequest": pr, "linkedPullRequest": pr}),
    ))
    .unwrap();
    assert!(
        h.projection()
            .thread
            .linked_pull_request
            .clone()
            .flatten()
            .is_some()
    );
    h.dispatch(with_key("thread.pull-request.unlink", 1, json!({})))
        .unwrap();
    assert_eq!(h.projection().thread.linked_pull_request, Some(None));
    assert!(h.projection().thread.links().is_empty());
}

#[test]
fn watching_records_a_watch_on_the_link_and_unwatching_keeps_its_history() {
    let mut h = Harness::with_thread();
    link(&mut h, 7, "agent");
    h.dispatch(with_key(
        "thread.pull-request.watch",
        7,
        json!({"watching": true, "until": "merged"}),
    ))
    .unwrap();
    let watch = h.projection().thread.links()[0].watch.clone().unwrap();
    assert_eq!(
        watch.until,
        Some(kiln_protocol::orchestration::WatchUntil::Merged)
    );
    assert_eq!(watch.started_at, h.now().to_string());
    assert_eq!(
        watch.awaiting_baseline,
        Some(kiln_protocol::orchestration::AwaitingBaseline::All)
    );

    h.dispatch(with_key(
        "thread.pull-request.watch",
        7,
        json!({"watching": false}),
    ))
    .unwrap();
    let link = &h.projection().thread.links()[0];
    assert!(link.watch.is_none());
    assert!(
        link.ended_watch.is_some(),
        "watching again resumes from here"
    );
}

#[test]
fn watching_can_link_the_pull_request_first() {
    let mut h = Harness::with_thread();
    h.dispatch(with_key(
        "thread.pull-request.watch",
        7,
        json!({"watching": true, "link": {"url": URL, "source": "agent"}}),
    ))
    .unwrap();
    let links = h.projection().thread.links();
    assert_eq!(links.len(), 1);
    assert!(links[0].watch.is_some());
    // Without `link`, an unknown pull request is not watched.
    h.dispatch(with_key(
        "thread.pull-request.watch",
        9,
        json!({"watching": true}),
    ))
    .unwrap();
    assert_eq!(h.projection().thread.links().len(), 1);
}

#[test]
fn a_settled_or_archived_thread_cannot_start_a_watch() {
    let mut h = Harness::with_thread();
    link(&mut h, 7, "agent");
    h.dispatch(cmd("thread.settle", json!({}))).unwrap();
    let error = h
        .dispatch(with_key(
            "thread.pull-request.watch",
            7,
            json!({"watching": true}),
        ))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Thread thread-1 is settled or archived and cannot watch pull requests."
    );
    // Stopping a watch is always allowed.
    h.dispatch(with_key(
        "thread.pull-request.watch",
        7,
        json!({"watching": false}),
    ))
    .unwrap();
}

#[test]
fn commands_on_a_deleted_thread_are_rejected() {
    let mut h = Harness::with_thread();
    h.dispatch(cmd("thread.delete", json!({}))).unwrap();
    let error = h
        .dispatch(with_key(
            "thread.pull-request.link",
            7,
            json!({"url": URL, "source": "manual"}),
        ))
        .unwrap_err();
    assert!(matches!(error, Rejection::ThreadDeleted(_)));
}

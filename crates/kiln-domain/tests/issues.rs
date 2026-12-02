//! Linking and unlinking issues, after `Orchestrator.ts:5477-5500`.

mod support;

use kiln_domain::Rejection;
use kiln_protocol::orchestration::{EventBody, IssueLinkSource, ThreadChange};
use serde_json::{Value, json};
use support::*;

fn cmd(kind: &str, extra: Value) -> Value {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut command = json!({"type": kind, "threadId": THREAD,
        "commandId": format!("cmd-{kind}-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        "tracker": "github", "host": "GitHub.com", "scope": "Acme/App", "key": "12"});
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

fn link_command(source: &str) -> Value {
    cmd(
        "thread.issue.link",
        json!({"projectId": "project-1", "url": "https://github.com/Acme/App/issues/12",
            "displayKey": "#12", "title": "Crash on start", "source": source}),
    )
}

#[test]
fn linking_appends_a_link_and_emits_the_whole_thread() {
    let mut h = Harness::with_thread();
    let plan = h.dispatch(link_command("agent")).unwrap();
    assert_eq!(event_types(&plan), ["thread.issue-synced"]);
    let EventBody::ThreadChanged(ThreadChange::IssueSynced, thread) = &plan.events[0].body else {
        panic!("expected the whole thread");
    };
    let links = thread.issues.as_ref().unwrap();
    assert_eq!(links.len(), 1);
    let link = &links[0];
    // The host is stored lower-cased, the scope as the command wrote it.
    assert_eq!(
        (link.host.as_str(), link.scope.as_str()),
        ("github.com", "Acme/App")
    );
    assert_eq!(link.source, IssueLinkSource::Agent);
    assert_eq!(
        (link.display_key.as_str(), link.title.as_str()),
        ("#12", "Crash on start")
    );
    assert_eq!(link.linked_at, h.now().to_string());
    assert_eq!(h.shell().issues.unwrap().len(), 1);
}

#[test]
fn linking_moves_updated_at_but_a_repeat_link_does_not() {
    let mut h = Harness::with_thread();
    let before = h.projection().thread.updated_at;
    h.dispatch(link_command("manual")).unwrap();
    let after_link = h.projection().thread.updated_at;
    assert!(after_link > before);
    let plan = h.dispatch(link_command("agent")).unwrap();
    assert_eq!(h.projection().thread.updated_at, after_link);
    // Still the first link: its source and time are kept.
    let links = h.projection().thread.issues.clone().unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].source, IssueLinkSource::Manual);
    assert_eq!(event_types(&plan), ["thread.issue-synced"]);
}

#[test]
fn the_same_issue_in_another_case_is_the_same_link() {
    let mut h = Harness::with_thread();
    h.dispatch(link_command("agent")).unwrap();
    h.dispatch(cmd(
        "thread.issue.link",
        json!({"host": "github.com", "scope": "acme/app", "projectId": "project-2",
            "url": "https://github.com/acme/app/issues/12", "displayKey": "#12",
            "title": "Crash on start", "source": "manual"}),
    ))
    .unwrap();
    assert_eq!(h.projection().thread.issues.as_ref().unwrap().len(), 1);
}

#[test]
fn links_keep_the_order_they_were_made_in() {
    let mut h = Harness::with_thread();
    h.dispatch(link_command("agent")).unwrap();
    h.dispatch(cmd(
        "thread.issue.link",
        json!({"key": "30", "projectId": "project-1", "url": "https://github.com/Acme/App/issues/30",
            "displayKey": "#30", "title": "Second", "source": "manual"}),
    ))
    .unwrap();
    let keys: Vec<String> = h
        .projection()
        .thread
        .issues
        .as_ref()
        .unwrap()
        .iter()
        .map(|l| l.key.clone())
        .collect();
    assert_eq!(keys, ["12", "30"]);
}

#[test]
fn unlinking_removes_the_link_and_an_absent_one_is_not_activity() {
    let mut h = Harness::with_thread();
    h.dispatch(link_command("agent")).unwrap();
    h.dispatch(cmd("thread.issue.unlink", json!({"scope": "acme/app"})))
        .unwrap();
    assert!(h.projection().thread.issues.as_ref().unwrap().is_empty());
    let settled_at = h.projection().thread.updated_at;
    let plan = h.dispatch(cmd("thread.issue.unlink", json!({}))).unwrap();
    assert_eq!(event_types(&plan), ["thread.issue-synced"]);
    assert_eq!(h.projection().thread.updated_at, settled_at);
}

#[test]
fn a_deleted_thread_rejects_them() {
    let mut h = Harness::with_thread();
    h.dispatch(cmd("thread.delete", json!({}))).unwrap();
    let rejected = h.dispatch(link_command("agent"));
    assert!(matches!(rejected, Err(Rejection::ThreadDeleted(_))));
}

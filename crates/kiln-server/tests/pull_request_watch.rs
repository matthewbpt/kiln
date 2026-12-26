//! Pull request watches wake the agent (`PullRequestWatchReactor.ts`), over the real server with
//! a scripted code host and chosen times: no `gh`, no network.

mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as Span, Utc};
use kiln_domain::pull_request_watch::{Check, CheckStatus, Remark, WatchRead};
use kiln_protocol::orchestration::{Mergeability, PullRequestState};
use kiln_providers::events::{ItemStatus, ProviderEvent, TurnItem, TurnItemKind, TurnStatus};
use kiln_server::pull_requests::{FakeSourceControl, PullRequestWatcher, SourceError, WatchDetail};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, Rpc, init_repo};

const PR7: &str = "github.com/acme/app#7";
const PR8: &str = "github.com/acme/app#8";

fn create_thread(thread: &str) -> Value {
    json!({
        "type": "thread.create", "createdBy": "user", "creationSource": "mobile",
        "commandId": format!("create-{thread}"), "threadId": thread, "projectId": "project-1",
        "title": thread,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null,
    })
}

fn watch(thread: &str, number: u64, watching: bool) -> Value {
    json!({
        "type": "thread.pull-request.watch",
        "commandId": format!("watch-{thread}-{number}-{watching}-{}", uuid::Uuid::new_v4()),
        "threadId": thread, "host": "github.com", "repository": "acme/app", "number": number,
        "watching": watching,
        "link": {"url": format!("https://github.com/acme/app/pull/{number}"), "source": "agent"},
    })
}

fn check(name: &str, status: CheckStatus) -> Check {
    Check {
        name: name.into(),
        status,
        url: Some(format!("https://ci.example/{name}")),
        required: None,
        placeholder: false,
    }
}

fn open(checks: Vec<Check>) -> WatchDetail {
    WatchDetail {
        state: PullRequestState::Open,
        base_branch: "main".into(),
        merge_commit_sha: None,
        merged_by: None,
        read: WatchRead {
            checks_always_report: true,
            head_sha: Some("aaaaaaaaaa".into()),
            checks,
            mergeability: Mergeability::Mergeable,
            viewer: Some("agent-user".into()),
            author: Some("agent-user".into()),
            rebase_required: None,
            merge_queue_removal: None,
        },
        remarks: Some(vec![]),
    }
}

fn merged() -> WatchDetail {
    WatchDetail {
        state: PullRequestState::Merged,
        merge_commit_sha: Some("0123456789".into()),
        merged_by: Some("octo".into()),
        ..open(vec![])
    }
}

fn at(base: DateTime<Utc>, minutes: i64) -> DateTime<Utc> {
    base + Span::minutes(minutes)
}

async fn thread_json(rpc: &mut Rpc, thread: &str) -> Value {
    rpc.ok(
        "orchestration.getThreadProjection",
        json!({"threadId": thread}),
    )
    .await
}

/// The wakes the thread received, oldest first.
async fn wakes(rpc: &mut Rpc, thread: &str) -> Vec<Value> {
    thread_json(rpc, thread).await["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["notification"]["source"]["kind"] == "monitor")
        .cloned()
        .collect()
}

async fn link_of(rpc: &mut Rpc, thread: &str, number: u64) -> Value {
    thread_json(rpc, thread).await["thread"]["pullRequests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["number"] == number)
        .cloned()
        .unwrap()
}

/// A server whose own reactor reads through a silent source, a thread `t`, and a watcher of
/// ours to sweep by hand.
async fn manual(
    provider: &FakeProvider,
) -> (
    Harness,
    Rpc,
    Arc<FakeSourceControl>,
    PullRequestWatcher,
    tempfile::TempDir,
) {
    let harness = Harness::start_fake(provider).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    rpc.ok("orchestration.dispatchCommand", create_thread("t"))
        .await;
    let fake = Arc::new(FakeSourceControl::new());
    let watcher = PullRequestWatcher::new(harness.server.orchestrator().clone(), fake.clone());
    (harness, rpc, fake, watcher, repo)
}

#[tokio::test]
async fn a_check_that_fails_after_the_first_read_wakes_the_agent_once() {
    let (harness, mut rpc, fake, watcher, _repo) = manual(&FakeProvider::new()).await;
    rpc.ok("orchestration.dispatchCommand", watch("t", 7, true))
        .await;
    let base = Utc::now();
    // What was already on the pull request when the watch started is its baseline.
    fake.set_watch_detail(
        PR7,
        Ok(open(vec![
            check("lint", CheckStatus::Failure),
            check("test", CheckStatus::Pending),
        ])),
    );
    let first = watcher.sweep(base).await;
    assert_eq!((first.read, first.woke), (1, 0));
    assert!(wakes(&mut rpc, "t").await.is_empty());
    let recorded = link_of(&mut rpc, "t", 7).await["watch"].clone();
    assert_eq!(recorded["failedChecks"], json!(["lint"]));
    assert_eq!(recorded["headSha"], "aaaaaaaaaa");

    fake.set_watch_detail(
        PR7,
        Ok(open(vec![
            check("lint", CheckStatus::Failure),
            check("test", CheckStatus::Failure),
        ])),
    );
    assert_eq!(watcher.sweep(at(base, 2)).await.woke, 1);
    let woken = wakes(&mut rpc, "t").await;
    assert_eq!(woken.len(), 1);
    assert_eq!(
        woken[0]["text"],
        "Update on pull request #7 (https://github.com/acme/app/pull/7), which T3 Code is watching for you:\n\
         - Checks failed on aaaaaaa:\n\
         \x20 - test https://ci.example/test\n\
         - Every check has finished on aaaaaaa: 0 passed, 2 still failing:\n\
         \x20 - lint https://ci.example/lint\n\
         \x20 - test https://ci.example/test\n\
         \n\
         Look into each item and act on it as your task requires. This PR stays linked and watched, so do not link, watch, or list it again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first so the thread returns to their inbox."
    );
    let notification = &woken[0]["notification"];
    assert_eq!(notification["outcome"], "failed");
    assert_eq!(
        notification["summary"],
        "#7: checks failed, checks finished"
    );
    assert_eq!(notification["source"]["pullRequest"]["number"], 7);
    assert_eq!(woken[0]["createdBy"], "agent");

    // The same answer again is not news; a quiet pull request is not even reread.
    assert_eq!(watcher.sweep(at(base, 4)).await.woke, 0);
    assert_eq!(wakes(&mut rpc, "t").await.len(), 1);
    harness.stop().await;
}

#[tokio::test]
async fn a_merge_ends_the_watch_with_a_wake_and_a_stopped_watch_is_never_read() {
    let (harness, mut rpc, fake, watcher, _repo) = manual(&FakeProvider::new()).await;
    rpc.ok("orchestration.dispatchCommand", watch("t", 7, true))
        .await;
    let base = Utc::now();
    fake.set_watch_detail(PR7, Ok(merged()));
    let pass = watcher.sweep(base).await;
    assert_eq!((pass.woke, pass.ended), (1, 1));
    let woken = wakes(&mut rpc, "t").await;
    assert_eq!(
        woken[0]["text"],
        "Pull request #7 (https://github.com/acme/app/pull/7) was merged into main by octo as 0123456, so T3 Code stopped watching it."
    );
    assert_eq!(woken[0]["notification"]["outcome"], "completed");
    assert_eq!(
        woken[0]["notification"]["source"]["pullRequest"]["watchEnded"],
        true
    );
    let link = link_of(&mut rpc, "t", 7).await;
    assert!(link.get("watch").is_none());
    assert!(link["endedWatch"].is_object());

    let calls = fake.watch_calls().len();
    watcher.sweep(at(base, 2)).await;
    assert_eq!(
        fake.watch_calls().len(),
        calls,
        "nothing is watched any more"
    );
    harness.stop().await;
}

#[tokio::test]
async fn several_pull_requests_with_news_share_one_wake() {
    let (harness, mut rpc, fake, watcher, _repo) = manual(&FakeProvider::new()).await;
    rpc.ok("orchestration.dispatchCommand", watch("t", 7, true))
        .await;
    rpc.ok("orchestration.dispatchCommand", watch("t", 8, true))
        .await;
    let base = Utc::now();
    let pending = || open(vec![check("test", CheckStatus::Pending)]);
    fake.set_watch_detail(PR7, Ok(pending()));
    fake.set_watch_detail(PR8, Ok(pending()));
    watcher.sweep(base).await;
    fake.set_watch_detail(PR7, Ok(open(vec![check("test", CheckStatus::Failure)])));
    fake.set_watch_detail(PR8, Ok(open(vec![check("test", CheckStatus::Success)])));
    assert_eq!(watcher.sweep(at(base, 2)).await.woke, 1);
    let woken = wakes(&mut rpc, "t").await;
    assert_eq!(woken.len(), 1);
    let summary = woken[0]["notification"]["summary"].as_str().unwrap();
    assert!(summary.contains("checks failed") && summary.contains("checks passed"));
    assert_eq!(woken[0]["notification"]["outcome"], "failed");
    let source = &woken[0]["notification"]["source"];
    assert_eq!(source["otherPullRequests"].as_array().unwrap().len(), 1);
    assert!(source["pullRequest"]["section"]["text"].is_string());
    assert!(woken[0]["text"].as_str().unwrap().ends_with(
        "call unwatch_pull_request for each first so the thread returns to their inbox."
    ));
    harness.stop().await;
}

#[tokio::test]
async fn comment_only_wakes_stop_at_the_limit() {
    let (harness, mut rpc, fake, watcher, _repo) = manual(&FakeProvider::new()).await;
    rpc.ok("orchestration.dispatchCommand", watch("t", 7, true))
        .await;
    let base = Utc::now();
    let mut remarks: Vec<Remark> = vec![];
    fake.set_watch_detail(PR7, Ok(open(vec![check("test", CheckStatus::Success)])));
    watcher.sweep(base).await;
    for round in 1..=10 {
        let minute = round * 11;
        remarks.push(Remark {
            id: format!("c{round}"),
            author: Some("bot[bot]".into()),
            body: format!("Reply {round}"),
            created_at: at(base, minute).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            edited_at: None,
            url: None,
            path: None,
            review_state: None,
        });
        let mut detail = open(vec![check("test", CheckStatus::Success)]);
        detail.remarks = Some(remarks.clone());
        fake.set_watch_detail(PR7, Ok(detail));
        // Quiet pull requests are reread every 10 minutes.
        let pass = watcher.sweep(at(base, minute + 1)).await;
        assert_eq!(pass.woke, 1, "round {round}");
    }
    let woken = wakes(&mut rpc, "t").await;
    assert_eq!(woken.len(), 10);
    assert!(
        woken[9]["text"]
            .as_str()
            .unwrap()
            .ends_with("T3 Code stopped watching after 10 comment-only updates in a row. Call watch_pull_request to watch it again.")
    );
    assert!(link_of(&mut rpc, "t", 7).await.get("watch").is_none());
    harness.stop().await;
}

#[tokio::test]
async fn eight_failed_reads_in_a_row_end_the_watch_and_say_why() {
    let (harness, mut rpc, fake, watcher, _repo) = manual(&FakeProvider::new()).await;
    rpc.ok("orchestration.dispatchCommand", watch("t", 7, true))
        .await;
    let base = Utc::now();
    // A transport failure never counts: the watch waits for the host to recover.
    fake.set_watch_detail(PR7, Err(SourceError::Failed("timed out".into())));
    for sweep in 0..10 {
        watcher.sweep(at(base, sweep * 2)).await;
    }
    assert!(wakes(&mut rpc, "t").await.is_empty());
    // A rate-limited host is left alone until it resets.
    fake.set_watch_detail(
        PR7,
        Err(SourceError::RateLimited {
            retry_at: Some(at(base, 60)),
        }),
    );
    watcher.sweep(at(base, 20)).await;
    let calls = fake.watch_calls().len();
    watcher.sweep(at(base, 22)).await;
    assert_eq!(fake.watch_calls().len(), calls, "paused");

    fake.set_watch_detail(
        PR7,
        Err(SourceError::NotSignedIn {
            host: "github.com".into(),
        }),
    );
    for sweep in 0..7 {
        watcher.sweep(at(base, 62 + sweep * 2)).await;
    }
    assert!(wakes(&mut rpc, "t").await.is_empty());
    watcher.sweep(at(base, 80)).await;
    let woken = wakes(&mut rpc, "t").await;
    assert_eq!(woken.len(), 1);
    assert_eq!(
        woken[0]["text"],
        "T3 Code stopped watching pull request #7 (https://github.com/acme/app/pull/7) because the T3 Code server cannot use the host: No GitHub credential for github.com: run `gh auth login --hostname github.com`. Fix that on the server, then call watch_pull_request only if it is still open."
    );
    assert!(link_of(&mut rpc, "t", 7).await.get("watch").is_none());
    harness.stop().await;
}

#[tokio::test]
async fn a_settled_threads_watch_ends_without_a_read() {
    let (harness, mut rpc, fake, watcher, _repo) = manual(&FakeProvider::new()).await;
    rpc.ok("orchestration.dispatchCommand", watch("t", 7, true))
        .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.settle", "commandId": "settle", "threadId": "t"}),
    )
    .await;
    let pass = watcher.sweep(Utc::now()).await;
    assert_eq!((pass.read, pass.ended), (0, 1));
    assert!(fake.watch_calls().is_empty());
    assert!(link_of(&mut rpc, "t", 7).await.get("watch").is_none());
    assert!(wakes(&mut rpc, "t").await.is_empty());
    harness.stop().await;
}

#[tokio::test]
async fn a_new_watch_is_read_at_once_and_an_agents_own_merge_stays_quiet() {
    let provider = FakeProvider::new();
    let (harness, mut rpc, fake, watcher, _repo) = manual(&provider).await;
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let _events = watcher.clone().watch_events(shutdown);
    fake.set_watch_detail(PR7, Ok(open(vec![check("test", CheckStatus::Pending)])));
    rpc.ok("orchestration.dispatchCommand", watch("t", 7, true))
        .await;
    // The event asked for a read; the requested pass reads only that.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if watcher.read_requested(Utc::now()).await.read == 1 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never read");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    provider.script(|ctx| {
        vec![
            turn_running(ctx),
            Step::Emit(ProviderEvent::TurnItemUpdated {
                turn_item: TurnItem {
                    id: "cmd1".into(),
                    provider_turn_id: ctx.provider_turn_id.clone(),
                    native_item_ref: Some("cmd1".into()),
                    parent_item_id: None,
                    status: ItemStatus::Completed,
                    title: None,
                    kind: TurnItemKind::CommandExecution {
                        input: "gh pr merge 7 --squash".into(),
                        output: Some("✓ Squashed and merged pull request #7\n".into()),
                        exit_code: Some(0),
                    },
                },
            }),
            terminal(ctx, TurnStatus::Completed),
        ]
    });
    fake.set_watch_detail(PR7, Ok(merged()));
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "message.dispatch", "commandId": "m1", "threadId": "t",
            "messageId": "msg-1", "text": "merge it", "attachments": [],
            "dispatchMode": {"type": "start_immediately"}, "createdBy": "user",
            "creationSource": "mobile"}),
    )
    .await;
    // The merge asks for the thread's watches to be read; it ends the watch without a wake.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        watcher.read_requested(Utc::now()).await;
        if link_of(&mut rpc, "t", 7).await.get("watch").is_none() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the watch never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(wakes(&mut rpc, "t").await.is_empty());
    harness.stop().await;
}

/// The agent merged the pull request while the host could not be read: the merge it made is
/// remembered until a read answers, and the refresh's merged snapshot then ends the watch quietly.
#[tokio::test]
async fn an_agents_own_merge_stays_quiet_through_failed_reads() {
    let provider = FakeProvider::new();
    let (harness, mut rpc, fake, watcher, _repo) = manual(&provider).await;
    let (_stop, shutdown) = tokio::sync::watch::channel(false);
    let _events = watcher.clone().watch_events(shutdown);
    fake.set_watch_detail(PR7, Ok(open(vec![check("test", CheckStatus::Pending)])));
    rpc.ok("orchestration.dispatchCommand", watch("t", 7, true))
        .await;
    watcher.sweep(Utc::now()).await;

    fake.set_watch_detail(
        PR7,
        Err(SourceError::NotSignedIn {
            host: "github.com".into(),
        }),
    );
    provider.script(|ctx| {
        vec![
            turn_running(ctx),
            Step::Emit(ProviderEvent::TurnItemUpdated {
                turn_item: TurnItem {
                    id: "cmd1".into(),
                    provider_turn_id: ctx.provider_turn_id.clone(),
                    native_item_ref: Some("cmd1".into()),
                    parent_item_id: None,
                    status: ItemStatus::Completed,
                    title: None,
                    kind: TurnItemKind::CommandExecution {
                        input: "gh pr merge 7 --squash".into(),
                        output: Some("✓ Squashed and merged pull request #7\n".into()),
                        exit_code: Some(0),
                    },
                },
            }),
            terminal(ctx, TurnStatus::Completed),
        ]
    });
    let calls = fake.watch_calls().len();
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "message.dispatch", "commandId": "m1", "threadId": "t",
            "messageId": "msg-1", "text": "merge it", "attachments": [],
            "dispatchMode": {"type": "start_immediately"}, "createdBy": "user",
            "creationSource": "mobile"}),
    )
    .await;
    // The merge asks for a read, which fails.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while fake.watch_calls().len() == calls {
        watcher.read_requested(Utc::now()).await;
        assert!(tokio::time::Instant::now() < deadline, "never read");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(link_of(&mut rpc, "t", 7).await.get("watch").is_some());

    // The pull request refresh reads it as merged; the next (failing) pass ends the watch.
    harness
        .server
        .orchestrator()
        .dispatch(
            serde_json::from_value(json!({
                "type": "thread.pull-request-link.sync", "commandId": "sync-1", "threadId": "t",
                "host": "github.com", "repository": "acme/app", "number": 7, "stack": null,
                "snapshot": {"state": "merged", "title": "Add things", "headBranch": "feature",
                    "baseBranch": "main", "isDraft": false, "updatedAt": null,
                    "syncedAt": "2026-11-29T11:31:00.000Z"},
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    watcher.sweep(Utc::now() + Span::minutes(3)).await;
    assert!(link_of(&mut rpc, "t", 7).await.get("watch").is_none());
    assert!(
        wakes(&mut rpc, "t").await.is_empty(),
        "no wake for its own merge"
    );
    harness.stop().await;
}

#[tokio::test]
async fn news_for_a_terminal_thread_is_settled_and_not_sent_again() {
    let (harness, mut rpc, fake, watcher, _repo) = manual(&FakeProvider::new()).await;
    support::make_terminal(&harness, "t");
    for number in [7, 8] {
        rpc.ok("orchestration.dispatchCommand", watch("t", number, true))
            .await;
    }
    let base = Utc::now();
    let detail = |status| open(vec![check("test", status)]);
    for pull_request in [PR7, PR8] {
        fake.set_watch_detail(pull_request, Ok(detail(CheckStatus::Pending)));
    }
    watcher.sweep(base).await;

    // News of both comes together, then nothing is left to say or to read again.
    for pull_request in [PR7, PR8] {
        fake.set_watch_detail(pull_request, Ok(detail(CheckStatus::Failure)));
    }
    watcher.sweep(at(base, 2)).await;
    for number in [7, 8] {
        let recorded = link_of(&mut rpc, "t", number).await["watch"].clone();
        assert_eq!(recorded["failedChecks"], json!(["test"]));
    }
    let calls = fake.watch_calls().len();
    let quiet = watcher.sweep(at(base, 4)).await;
    assert_eq!((quiet.read, quiet.woke), (0, 0));
    assert_eq!(fake.watch_calls().len(), calls);

    // A merge ends its watch.
    fake.set_watch_detail(PR7, Ok(merged()));
    watcher.sweep(at(base, 13)).await;
    assert!(link_of(&mut rpc, "t", 7).await.get("watch").is_none());
    let shown = thread_json(&mut rpc, "t").await;
    assert_eq!(
        (&shown["messages"], &shown["runs"]),
        (&json!([]), &json!([]))
    );
    harness.stop().await;
}

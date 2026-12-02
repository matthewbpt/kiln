//! Pull request tracking over the real server with a scripted code host (no `gh`, no network):
//! links get their snapshots and follow the host at T3's cadences, failures back off, a
//! rate-limited host is left alone, branches find their pull requests, a shell `gh pr create` is
//! linked, and the `pullRequests.*` RPCs answer.

mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as Span, Utc};
use kiln_protocol::orchestration::{Mergeability, PullRequestState};
use kiln_providers::events::{ItemStatus, ProviderEvent, TurnItem, TurnItemKind, TurnStatus};
use kiln_server::pull_requests::{
    FakeSourceControl, PullRequestSync, Scope, SourceError, fake_summary,
};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, Rpc, init_repo};

const PR7: &str = "github.com/acme/app#7";

fn create_thread(thread: &str, project: &str) -> Value {
    json!({
        "type": "thread.create", "createdBy": "user", "creationSource": "mobile",
        "commandId": format!("create-{thread}"), "threadId": thread, "projectId": project,
        "title": thread,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null,
    })
}

fn link(thread: &str, number: u64) -> Value {
    json!({
        "type": "thread.pull-request.link", "commandId": format!("link-{thread}-{number}"),
        "threadId": thread, "host": "github.com", "repository": "acme/app", "number": number,
        "url": format!("https://github.com/acme/app/pull/{number}"), "source": "agent",
    })
}

async fn project(rpc: &mut Rpc, root: &std::path::Path) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

async fn thread_json(rpc: &mut Rpc, thread: &str) -> Value {
    rpc.ok(
        "orchestration.getThreadProjection",
        json!({"threadId": thread}),
    )
    .await["thread"]
        .clone()
}

async fn snapshot_of(rpc: &mut Rpc, thread: &str, number: u64) -> Value {
    let thread = thread_json(rpc, thread).await;
    thread["pullRequests"]
        .as_array()
        .and_then(|links| links.iter().find(|l| l["number"] == number))
        .map_or(Value::Null, |link| link["snapshot"].clone())
}

/// Polls until the thread's link has a snapshot satisfying `done`.
async fn wait_for_snapshot(
    rpc: &mut Rpc,
    thread: &str,
    number: u64,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = snapshot_of(rpc, thread, number).await;
        if done(&snapshot) {
            return snapshot;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no snapshot: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A server whose own tracking is silent, plus a sync of ours to sweep by hand at chosen times.
async fn manual() -> (
    Harness,
    Rpc,
    Arc<FakeSourceControl>,
    PullRequestSync,
    tempfile::TempDir,
) {
    // The server's own tracking reads through a silent source: only ours answers.
    let harness = Harness::start_fake(&FakeProvider::new()).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    let fake = Arc::new(FakeSourceControl::new());
    let sync = PullRequestSync::new(harness.server.orchestrator().clone(), fake.clone());
    (harness, rpc, fake, sync, repo)
}

#[tokio::test]
async fn a_new_link_is_read_at_once_and_follows_the_host() {
    let fake = Arc::new(FakeSourceControl::new());
    fake.set_summary(PR7, Ok(fake_summary(7, PullRequestState::Open)));
    let harness = Harness::start_fake_with_source(&FakeProvider::new(), fake.clone()).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("t", "project-1"),
    )
    .await;
    let before = thread_json(&mut rpc, "t").await["updatedAt"].clone();
    rpc.ok("orchestration.dispatchCommand", link("t", 7)).await;

    let open = wait_for_snapshot(&mut rpc, "t", 7, |s| s.is_object()).await;
    assert_eq!(open["state"], "open");
    assert_eq!(open["title"], "PR 7");
    assert_eq!(open["headBranch"], "feature-7");
    assert_eq!(open["mergeability"], "mergeable");
    assert!(open["syncedAt"].as_str().unwrap().ends_with('Z'));
    let linked_at = thread_json(&mut rpc, "t").await["updatedAt"].clone();
    assert_ne!(linked_at, before, "linking is activity");

    // The host merges it; the client reports what it saw and the server reads it now.
    fake.set_summary(PR7, Ok(fake_summary(7, PullRequestState::Merged)));
    rpc.ok(
        "pullRequests.reportState",
        json!({"reference": {"projectId": "project-1", "host": "github.com",
                             "repository": "acme/app", "number": 7}, "state": "merged"}),
    )
    .await;
    let merged = wait_for_snapshot(&mut rpc, "t", 7, |s| s["state"] == "merged").await;
    assert_eq!(merged["mergedAt"], "2026-11-27T22:00:00Z");
    assert_eq!(
        thread_json(&mut rpc, "t").await["updatedAt"],
        linked_at,
        "reading a pull request is not activity"
    );

    // `invalidate` with no reference reads everything: same answer, nothing new to record.
    rpc.ok("pullRequests.invalidate", json!({})).await;
    harness.stop().await;
}

#[tokio::test]
async fn linked_threads_lists_the_threads_that_link_a_pull_request() {
    let (harness, mut rpc, _fake, _sync, _repo) = manual().await;
    for thread in ["a", "b", "c"] {
        rpc.ok(
            "orchestration.dispatchCommand",
            create_thread(thread, "project-1"),
        )
        .await;
    }
    rpc.ok("orchestration.dispatchCommand", link("a", 7)).await;
    rpc.ok("orchestration.dispatchCommand", link("b", 7)).await;
    rpc.ok("orchestration.dispatchCommand", link("c", 8)).await;
    let linked = rpc
        .ok(
            "pullRequests.linkedThreads",
            json!({"projectId": "project-1", "host": "GitHub.com", "repository": "acme/app", "number": 7}),
        )
        .await;
    let mut ids: Vec<&str> = linked["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    ids.sort();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(linked["threads"][0]["archivedAt"], Value::Null);
    harness.stop().await;
}

/// The typed error a call failed with.
async fn failure(rpc: &mut Rpc, tag: &str, payload: Value) -> Value {
    let exit = rpc.call(tag, payload).await.expect_err("the call fails");
    exit["cause"][0]["error"].clone()
}

fn at(base: DateTime<Utc>, seconds: i64) -> DateTime<Utc> {
    base + Span::seconds(seconds)
}

#[tokio::test]
async fn an_active_open_pull_request_is_read_every_sweep_a_quiet_one_every_five_minutes() {
    let (harness, mut rpc, fake, sync, _repo) = manual().await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("t", "project-1"),
    )
    .await;
    rpc.ok("orchestration.dispatchCommand", link("t", 7)).await;
    let base = Utc::now();
    let mut open = fake_summary(7, PullRequestState::Open);
    open.updated_at = base.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    fake.set_summary(PR7, Ok(open.clone()));

    // No snapshot yet: read at once. Recently updated: read on every sweep.
    assert_eq!(sync.sweep(Scope::All, base).await.read, 1);
    assert_eq!(sync.sweep(Scope::All, at(base, 60)).await.read, 1);
    assert_eq!(sync.sweep(Scope::All, at(base, 120)).await.read, 1);

    // Nobody touched it for 30 minutes: now only every 5.
    let quiet = at(base, 31 * 60);
    assert_eq!(
        sync.sweep(Scope::All, quiet).await.read,
        1,
        "the first quiet read"
    );
    assert_eq!(sync.sweep(Scope::All, at(quiet, 60)).await.read, 0);
    assert_eq!(sync.sweep(Scope::All, at(quiet, 4 * 60)).await.read, 0);
    assert_eq!(sync.sweep(Scope::All, at(quiet, 5 * 60 + 1)).await.read, 1);
    assert_eq!(fake.summary_calls().len(), 5);

    // The answer did not change after the first read, so nothing was recorded after it.
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": "t"}),
        )
        .await;
    assert_eq!(
        projection["thread"]["pullRequests"][0]["snapshot"]["state"],
        "open"
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_changed_answer_is_recorded_once_and_an_unchanged_one_not_at_all() {
    let (harness, mut rpc, fake, sync, _repo) = manual().await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("t", "project-1"),
    )
    .await;
    rpc.ok("orchestration.dispatchCommand", link("t", 7)).await;
    let base = Utc::now();
    let recently = |mut summary: kiln_server::pull_requests::PullRequestSummary| {
        summary.updated_at = base.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        summary
    };
    fake.set_summary(PR7, Ok(recently(fake_summary(7, PullRequestState::Open))));
    assert_eq!(sync.sweep(Scope::All, base).await.updated, 1);
    assert_eq!(
        sync.sweep(Scope::All, at(base, 60)).await.updated,
        0,
        "same answer"
    );
    let mut draft = recently(fake_summary(7, PullRequestState::Open));
    draft.is_draft = true;
    fake.set_summary(PR7, Ok(draft));
    assert_eq!(sync.sweep(Scope::All, at(base, 120)).await.updated, 1);
    assert_eq!(snapshot_of(&mut rpc, "t", 7).await["isDraft"], true);
    harness.stop().await;
}

#[tokio::test]
async fn github_briefly_not_knowing_mergeability_keeps_what_was_known() {
    let (harness, mut rpc, fake, sync, _repo) = manual().await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("t", "project-1"),
    )
    .await;
    rpc.ok("orchestration.dispatchCommand", link("t", 7)).await;
    let base = Utc::now();
    let stamp = base.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut known = fake_summary(7, PullRequestState::Open);
    known.updated_at = stamp.clone();
    fake.set_summary(PR7, Ok(known));
    sync.sweep(Scope::All, base).await;
    let mut unknown = fake_summary(7, PullRequestState::Open);
    unknown.updated_at = stamp;
    unknown.mergeability = Mergeability::Unknown;
    fake.set_summary(PR7, Ok(unknown));
    assert_eq!(sync.sweep(Scope::All, at(base, 60)).await.updated, 0);
    assert_eq!(
        snapshot_of(&mut rpc, "t", 7).await["mergeability"],
        "mergeable"
    );
    harness.stop().await;
}

#[tokio::test]
async fn merged_pull_requests_and_settled_threads_are_not_read_on_a_schedule() {
    let (harness, mut rpc, fake, sync, _repo) = manual().await;
    for thread in ["merged", "settled"] {
        rpc.ok(
            "orchestration.dispatchCommand",
            create_thread(thread, "project-1"),
        )
        .await;
    }
    rpc.ok("orchestration.dispatchCommand", link("merged", 7))
        .await;
    rpc.ok("orchestration.dispatchCommand", link("settled", 8))
        .await;
    fake.set_summary(PR7, Ok(fake_summary(7, PullRequestState::Merged)));
    fake.set_summary(
        "github.com/acme/app#8",
        Ok(fake_summary(8, PullRequestState::Open)),
    );
    let base = Utc::now();
    sync.sweep(Scope::All, base).await;
    assert_eq!(fake.summary_calls().len(), 2);
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.settle", "commandId": "settle", "threadId": "settled"}),
    )
    .await;
    let calls = fake.summary_calls().len();
    // The merged one has its merge time; the settled thread's link is nobody's concern.
    assert_eq!(sync.sweep(Scope::All, at(base, 3600)).await.read, 0);
    assert_eq!(fake.summary_calls().len(), calls);

    // Asked for, a pull request is read whatever its state.
    sync.request_sync(&"github.com/acme/app#7".parse_key());
    assert_eq!(sync.sweep(Scope::Requested, at(base, 3601)).await.read, 1);
    harness.stop().await;
}

trait ParseKey {
    fn parse_key(&self) -> kiln_protocol::orchestration::PullRequestKey;
}

impl ParseKey for &str {
    fn parse_key(&self) -> kiln_protocol::orchestration::PullRequestKey {
        let (path, number) = self.rsplit_once('#').unwrap();
        let (host, repository) = path.split_once('/').unwrap();
        kiln_protocol::orchestration::PullRequestKey {
            host: host.into(),
            repository: repository.into(),
            number: number.parse().unwrap(),
        }
    }
}

#[tokio::test]
async fn a_failing_read_backs_off_and_a_request_cuts_the_wait_short() {
    let (harness, mut rpc, fake, sync, _repo) = manual().await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("t", "project-1"),
    )
    .await;
    rpc.ok("orchestration.dispatchCommand", link("t", 7)).await;
    fake.set_summary(PR7, Err(SourceError::Failed("boom".into())));
    let base = Utc::now();
    let calls = || fake.summary_calls().len();

    sync.sweep(Scope::All, base).await;
    assert_eq!(calls(), 1);
    sync.sweep(Scope::All, at(base, 30)).await;
    assert_eq!(calls(), 1, "a minute's wait after the first failure");
    sync.sweep(Scope::All, at(base, 61)).await;
    assert_eq!(calls(), 2);
    sync.sweep(Scope::All, at(base, 61 + 90)).await;
    assert_eq!(calls(), 2, "then two minutes");
    sync.sweep(Scope::All, at(base, 61 + 121)).await;
    assert_eq!(calls(), 3);

    // Someone asks: it is read now, not at the end of the back-off.
    sync.request_sync(&"github.com/acme/app#7".parse_key());
    sync.sweep(Scope::Requested, at(base, 61 + 122)).await;
    assert_eq!(calls(), 4);

    // The host recovers.
    fake.set_summary(PR7, Ok(fake_summary(7, PullRequestState::Open)));
    sync.request_sync(&"github.com/acme/app#7".parse_key());
    assert_eq!(
        sync.sweep(Scope::Requested, at(base, 61 + 123))
            .await
            .updated,
        1
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_pull_request_the_host_cannot_find_is_read_slowly_and_a_missing_cli_does_not_fail() {
    let (harness, mut rpc, fake, sync, _repo) = manual().await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("t", "project-1"),
    )
    .await;
    rpc.ok("orchestration.dispatchCommand", link("t", 7)).await;
    // `gh` is not installed: the link just stays as it is.
    fake.set_summary(PR7, Err(SourceError::CliMissing));
    let base = Utc::now();
    sync.sweep(Scope::All, base).await;
    sync.sweep(Scope::All, at(base, 60)).await;
    sync.sweep(Scope::All, at(base, 14 * 60)).await;
    assert_eq!(fake.summary_calls().len(), 1);
    sync.sweep(Scope::All, at(base, 15 * 60 + 1)).await;
    assert_eq!(fake.summary_calls().len(), 2, "every 15 minutes");
    assert_eq!(
        thread_json(&mut rpc, "t").await["pullRequests"][0]["snapshot"],
        Value::Null,
        "nothing was lost, nothing was invented"
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_rate_limited_host_is_left_alone_until_its_pause_ends() {
    let (harness, mut rpc, fake, sync, _repo) = manual().await;
    rpc.ok(
        "orchestration.dispatchCommand",
        create_thread("t", "project-1"),
    )
    .await;
    rpc.ok("orchestration.dispatchCommand", link("t", 7)).await;
    rpc.ok("orchestration.dispatchCommand", link("t", 8)).await;
    let base = Utc::now();
    fake.set_summary(
        PR7,
        Err(SourceError::RateLimited {
            retry_at: Some(at(base, 600)),
        }),
    );
    fake.set_summary(
        "github.com/acme/app#8",
        Ok(fake_summary(8, PullRequestState::Open)),
    );
    sync.sweep(Scope::All, base).await;
    let first = fake.summary_calls().len();
    assert!(first >= 1);
    // Nothing on that project's GitHub host is read again until the reset.
    fake.set_summary(PR7, Ok(fake_summary(7, PullRequestState::Open)));
    sync.sweep(Scope::All, at(base, 300)).await;
    assert_eq!(fake.summary_calls().len(), first);
    assert!(sync.sweep(Scope::All, at(base, 601)).await.read >= 1);
    assert_eq!(snapshot_of(&mut rpc, "t", 7).await["state"], "open");
    harness.stop().await;
}

#[tokio::test]
async fn a_branchs_pull_request_is_found_and_only_when_it_is_the_projects_own() {
    use kiln_server::pull_requests::BranchPullRequest;
    let (harness, mut rpc, fake, sync, repo) = manual().await;
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["remote", "add", "origin", "https://github.com/acme/app.git"]);
    let mut thread = create_thread("t", "project-1");
    thread["branch"] = json!("feature");
    rpc.ok("orchestration.dispatchCommand", thread).await;

    let found = |number: u64, repository: &str| BranchPullRequest {
        number,
        url: format!("https://github.com/{repository}/pull/{number}"),
        state: PullRequestState::Open,
        updated_at: "2026-11-27T22:00:00Z".into(),
        closed_at: None,
        merged_at: None,
    };
    // Somebody else's repository (a fork's upstream): not this project's.
    fake.set_branch("feature", Ok(Some(found(5, "other/repo"))));
    let thread_id = "t".into();
    assert_eq!(sync.discover(Some(&thread_id)).await, 0);
    let none = |thread: &Value| thread.get("branchPullRequest").is_none_or(Value::is_null);
    assert!(none(&thread_json(&mut rpc, "t").await));

    fake.set_branch("feature", Ok(Some(found(5, "acme/app"))));
    assert_eq!(sync.discover(Some(&thread_id)).await, 1);
    let thread = thread_json(&mut rpc, "t").await;
    assert_eq!(
        thread["branchPullRequest"],
        json!({"projectId": "project-1", "repository": "acme/app", "number": 5,
               "url": "https://github.com/acme/app/pull/5"})
    );
    assert_eq!(thread["pullRequests"], json!([]), "discovery does not link");
    // Found again: nothing to record.
    assert_eq!(sync.discover(Some(&thread_id)).await, 0);

    // A pull request that ended before the thread began is not its own.
    let mut older = found(4, "acme/app");
    older.state = PullRequestState::Merged;
    older.merged_at = Some("2020-01-01T00:00:00Z".into());
    fake.set_branch("feature", Ok(Some(older)));
    let mut other = create_thread("u", "project-1");
    other["branch"] = json!("feature");
    rpc.ok("orchestration.dispatchCommand", other).await;
    assert_eq!(sync.discover(Some(&"u".into())).await, 0);
    assert!(none(&thread_json(&mut rpc, "u").await));
    harness.stop().await;
}

#[tokio::test]
async fn a_pull_request_an_agent_opens_from_a_shell_is_linked_to_its_thread() {
    let fake_host = Arc::new(FakeSourceControl::new());
    fake_host.set_summary(PR7, Ok(fake_summary(7, PullRequestState::Open)));
    let provider = FakeProvider::new();
    let home = tempfile::tempdir().unwrap();
    let mut options = support::options(home.path());
    options.source_control = Some(fake_host.clone());
    options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
        kiln_server::providers::ProviderInstanceSpec {
            instance_id: "claudeAgent".into(),
            driver: "claudeAgent".into(),
            display_name: "Fake".into(),
            instance: provider.instance("claudeAgent"),
            models: FakeProvider::models(),
            version: None,
        },
    ]);
    let app = kiln_server::App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let harness = Harness {
        base: format!("http://{}", server.local_addr()),
        home,
        server,
        http: reqwest::Client::new(),
    };
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;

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
                        input: "git push -u origin HEAD && gh pr create --fill".into(),
                        output: Some(
                            "Creating pull request for feature into main\n\nhttps://github.com/acme/app/pull/7\n"
                                .into(),
                        ),
                        exit_code: Some(0),
                    },
                },
            }),
            terminal(ctx, TurnStatus::Completed),
        ]
    });
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({
                "commandId": "launch", "projectId": "project-1", "title": "T", "generateTitle": false,
                "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "open a pr", "attachments": []},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let snapshot = wait_for_snapshot(&mut rpc, &thread, 7, |s| s.is_object()).await;
    assert_eq!(snapshot["state"], "open");
    let links = thread_json(&mut rpc, &thread).await["pullRequests"].clone();
    assert_eq!(links.as_array().unwrap().len(), 1);
    assert_eq!(links[0]["source"], "created");
    assert_eq!(links[0]["url"], "https://github.com/acme/app/pull/7");
    harness.stop().await;
}

#[tokio::test]
async fn preview_reads_one_pull_request_and_says_why_it_cannot() {
    let fake = Arc::new(FakeSourceControl::new());
    fake.set_summary(PR7, Ok(fake_summary(7, PullRequestState::Open)));
    let harness = Harness::start_fake_with_source(&FakeProvider::new(), fake.clone()).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    let reference = |number: u64| json!({"projectId": "project-1", "host": "github.com", "repository": "acme/app", "number": number});
    let preview = rpc.ok("pullRequests.preview", reference(7)).await;
    assert_eq!(preview["title"], "PR 7");
    assert_eq!(preview["state"], "open");
    assert_eq!(preview["isDraft"], false);
    assert_eq!(preview["createdAt"], "2026-11-27T20:00:00Z");

    fake.set_summary(PR7, Err(SourceError::CliMissing));
    let error = failure(&mut rpc, "pullRequests.preview", reference(7)).await;
    assert_eq!(error["_tag"], "PullRequestUnavailableError");
    assert_eq!(error["reason"], "cli-missing");
    let error = failure(&mut rpc, "pullRequests.preview", reference(9)).await;
    assert_eq!(error["_tag"], "PullRequestOperationError");
    assert_eq!(error["reason"], "not-found");
    harness.stop().await;
}

//! The pull request tools over a real `/mcp` session: an agent links, lists, watches and
//! unlinks pull requests for its own thread.

mod support;

use std::sync::Arc;
use std::time::Duration;

use kiln_protocol::orchestration::{ChecksState, PullRequestState};
use kiln_server::pull_requests::{FakeSourceControl, fake_summary};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::{Harness, init_repo};

async fn agent() -> (
    Harness,
    Mcp,
    String,
    support::Rpc,
    Arc<FakeSourceControl>,
    tempfile::TempDir,
) {
    let fake = FakeProvider::new();
    let host = Arc::new(FakeSourceControl::new());
    let harness = Harness::start_fake_with_source(&fake, host.clone()).await;
    let repo = init_repo();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    git(&["remote", "add", "origin", "https://github.com/acme/app.git"]);
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    fake.script(|ctx| reply(ctx, "ok"));
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Agent",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "go", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        if !fake.opened().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let config = fake.opened()[0]
        .mcp
        .clone()
        .expect("the T3 MCP server is injected");
    let mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    (harness, mcp, thread, rpc, host, repo)
}

#[tokio::test]
async fn an_agent_links_a_pull_request_by_url_or_by_name_and_only_once() {
    let (harness, mut mcp, thread, mut rpc, _host, _repo) = agent().await;
    let linked = mcp
        .tool(
            "link_pull_request",
            json!({"url": "https://github.com/acme/app/pull/7"}),
        )
        .await
        .expect("link");
    assert_eq!(
        linked,
        json!({"host": "github.com", "repository": "acme/app", "number": 7,
               "url": "https://github.com/acme/app/pull/7", "alreadyLinked": false})
    );
    let again = mcp
        .tool(
            "link_pull_request",
            json!({"url": "https://github.com/acme/app/pull/7"}),
        )
        .await
        .expect("link again");
    assert_eq!(again["alreadyLinked"], true);

    // By repository and number, the host comes from the project's remote.
    let by_name = mcp
        .tool(
            "link_pull_request",
            json!({"repository": "Acme/App", "number": 8}),
        )
        .await
        .expect("link by name");
    assert_eq!(by_name["url"], "https://github.com/acme/app/pull/8");

    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    let links = projection["thread"]["pullRequests"].as_array().unwrap();
    assert_eq!(links.len(), 2);
    assert_eq!(links[0]["source"], "agent");

    // Bad targets say what is wrong.
    let bad = mcp
        .tool(
            "link_pull_request",
            json!({"url": "https://github.com/acme/app/issues/1"}),
        )
        .await
        .unwrap_err();
    assert!(
        bad.to_string()
            .contains("not a recognised pull request URL"),
        "{bad}"
    );
    let incomplete = mcp.tool("link_pull_request", json!({})).await.unwrap_err();
    assert!(
        incomplete
            .to_string()
            .contains("Pass either url, or both repository and number.")
    );
    harness.stop().await;
}

#[tokio::test]
async fn several_links_unlinks_by_state_and_the_list() {
    let (harness, mut mcp, thread, mut rpc, _host, _repo) = agent().await;
    let linked = mcp
        .tool(
            "link_pull_requests",
            json!({"urls": [
                "https://github.com/acme/app/pull/1", "https://github.com/acme/app/pull/2",
                "https://github.com/acme/app/pull/1/files", "https://example.com/nope",
                "https://github.com/acme/other/pull/3",
            ]}),
        )
        .await
        .expect("link many");
    assert_eq!(
        linked["linked"],
        json!([{"host": "github.com", "repository": "acme/app", "numbers": [1, 2]},
               {"host": "github.com", "repository": "acme/other", "numbers": [3]}])
    );
    assert_eq!(linked["alreadyLinked"], json!([]));
    assert_eq!(linked["linkedCount"], 3);
    assert_eq!(linked["invalidUrls"], json!(["https://example.com/nope"]));
    let more = mcp
        .tool(
            "link_pull_requests",
            json!({"urls": ["https://github.com/acme/app/pull/1"]}),
        )
        .await
        .expect("again");
    assert_eq!(more["linked"], json!([]));
    assert_eq!(
        more["alreadyLinked"],
        json!([{"host": "github.com", "repository": "acme/app", "numbers": [1]}])
    );

    // The host reads one as merged (here, by hand).
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.pull-request-link.sync", "commandId": "sync-1", "threadId": thread,
               "host": "github.com", "repository": "acme/app", "number": 1, "stack": null,
               "snapshot": {"state": "merged", "title": "First", "headBranch": "a", "baseBranch": "main",
                            "isDraft": false, "updatedAt": "2026-11-27T22:00:00Z",
                            "syncedAt": "2026-11-27T22:00:00.000Z", "mergedAt": "2026-11-27T22:00:00Z"}}),
    )
    .await;
    let listed = mcp
        .tool("list_thread_pull_requests", json!({}))
        .await
        .expect("list");
    let numbers: Vec<u64> = listed["pullRequests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["number"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, [1, 2, 3]);
    assert_eq!(listed["pullRequests"][0]["state"], "merged");
    assert_eq!(listed["pullRequests"][0]["title"], "First");
    assert_eq!(listed["pullRequests"][1]["state"], Value::Null);
    assert_eq!(listed["nextCursor"], Value::Null);
    let open = mcp
        .tool("list_thread_pull_requests", json!({"states": ["open"]}))
        .await
        .expect("list open");
    assert_eq!(
        open["pullRequests"].as_array().unwrap().len(),
        2,
        "unread links count as open"
    );

    // The thread's own summary counts them.
    let read = mcp
        .tool("t3_thread_read", json!({"threadId": thread}))
        .await
        .expect("read");
    assert_eq!(read["thread"]["pullRequestCount"], 3);
    assert_eq!(read["thread"]["openPullRequestCount"], 2);
    assert_eq!(read["thread"]["pullRequests"].as_array().unwrap().len(), 2);

    // Only links with a known matching state go.
    let cleared = mcp
        .tool(
            "unlink_pull_requests",
            json!({"states": ["merged", "closed"]}),
        )
        .await
        .expect("unlink by state");
    assert_eq!(
        cleared,
        json!({"unlinked": [{"host": "github.com", "repository": "acme/app", "state": "merged", "numbers": [1]}],
               "unlinkedCount": 1, "remaining": 2})
    );
    let one = mcp
        .tool(
            "unlink_pull_request",
            json!({"url": "https://github.com/acme/app/pull/2"}),
        )
        .await
        .expect("unlink");
    assert_eq!(one["wasLinked"], true);
    let none = mcp
        .tool(
            "unlink_pull_request",
            json!({"url": "https://github.com/acme/app/pull/2"}),
        )
        .await
        .expect("unlink again");
    assert_eq!(none["wasLinked"], false);
    harness.stop().await;
}

#[tokio::test]
async fn watching_records_a_watch_and_reports_a_pull_request_that_already_ended() {
    let (harness, mut mcp, thread, mut rpc, host, _repo) = agent().await;
    let mut pending = fake_summary(7, PullRequestState::Open);
    pending.checks_state = Some(ChecksState::Pending);
    host.set_summary("github.com/acme/app#7", Ok(pending));
    let watched = mcp
        .tool(
            "watch_pull_request",
            json!({"url": "https://github.com/acme/app/pull/7", "until": "merged"}),
        )
        .await
        .expect("watch");
    assert_eq!(watched["watching"], true);
    assert_eq!(watched["wasWatching"], false);
    assert_eq!(watched["checksState"], "pending");
    assert!(watched.get("next").is_none());
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    let link = &projection["thread"]["pullRequests"][0];
    assert_eq!(link["source"], "agent", "watching linked it");
    assert_eq!(link["watch"]["until"], "merged");
    assert_eq!(link["watch"]["checksPending"], true);
    let listed = mcp
        .tool("list_thread_pull_requests", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["pullRequests"][0]["watching"], true);

    let stopped = mcp
        .tool(
            "unwatch_pull_request",
            json!({"url": "https://github.com/acme/app/pull/7"}),
        )
        .await
        .expect("unwatch");
    assert_eq!(stopped["watching"], false);
    assert_eq!(stopped["wasWatching"], true);

    // Merged already: nothing to watch, and the result says so.
    host.set_summary(
        "github.com/acme/app#8",
        Ok(fake_summary(8, PullRequestState::Merged)),
    );
    let ended = mcp
        .tool(
            "watch_pull_request",
            json!({"url": "https://github.com/acme/app/pull/8"}),
        )
        .await
        .expect("watch ended");
    assert_eq!(ended["watching"], false);
    assert_eq!(ended["state"], "merged");
    assert!(ended["next"].as_str().unwrap().contains("already merged"));

    // Checks that already pass are worth saying so.
    let mut passing = fake_summary(9, PullRequestState::Open);
    passing.checks_state = Some(ChecksState::Passing);
    host.set_summary("github.com/acme/app#9", Ok(passing));
    let ok = mcp
        .tool(
            "watch_pull_request",
            json!({"url": "https://github.com/acme/app/pull/9"}),
        )
        .await
        .unwrap();
    assert_eq!(ok["checksState"], "passing");
    assert!(ok["next"].as_str().unwrap().contains("Checks already pass"));
    harness.stop().await;
}

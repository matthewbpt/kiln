//! Issue tracking over a real server: an agent's `/mcp` tools and the `issues.*` RPCs, read and
//! written through a [`FakeSourceControl`] (no network, no `gh`, never a real GitHub issue).

mod support;

use std::sync::Arc;
use std::time::Duration;

use kiln_protocol::issue::IssueState;
use kiln_server::pull_requests::{FakeSourceControl, IssueWrite, SourceError, fake_issue_read};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::mcp::Mcp;
use support::{Harness, init_repo};

const OWN: &str = "github.com/acme/app";

struct Setup {
    harness: Harness,
    mcp: Mcp,
    thread: String,
    rpc: support::Rpc,
    source: Arc<FakeSourceControl>,
    _repo: tempfile::TempDir,
}

fn issue(
    scope: &str,
    key: u64,
    title: &str,
    state: IssueState,
) -> kiln_server::pull_requests::IssueRead {
    fake_issue_read("github.com", scope, &key.to_string(), title, state)
}

async fn agent() -> Setup {
    let fake = FakeProvider::new();
    let source = Arc::new(FakeSourceControl::new());
    source.set_issue(
        &format!("{OWN}#12"),
        Ok(issue("acme/app", 12, "Crash on start", IssueState::open())),
    );
    source.set_issue(
        &format!("{OWN}#13"),
        Ok(issue(
            "acme/app",
            13,
            "Slow search",
            IssueState::completed(),
        )),
    );
    source.set_issue(
        "github.com/other/lib#4",
        Ok(issue("other/lib", 4, "Elsewhere", IssueState::open())),
    );
    let harness = Harness::start_fake_with_source(&fake, source.clone()).await;
    let repo = init_repo();
    let out = std::process::Command::new("git")
        .args(["remote", "add", "origin", "https://github.com/acme/app.git"])
        .current_dir(repo.path())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success());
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
    Setup {
        harness,
        mcp,
        thread,
        rpc,
        source,
        _repo: repo,
    }
}

/// The tagged error inside an RPC `Exit` failure.
fn tagged(exit: &Value) -> &Value {
    &exit["cause"][0]["error"]
}

async fn thread_issues(rpc: &mut support::Rpc, thread: &str) -> Vec<Value> {
    let projection = rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    projection["thread"]["issues"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn reference(key: &str) -> Value {
    json!({"projectId": "project-1", "tracker": "github", "host": "github.com",
           "scope": "acme/app", "key": key})
}

#[tokio::test]
async fn an_agent_links_an_issue_by_url_or_key_and_only_once() {
    let mut s = agent().await;
    let linked = s
        .mcp
        .tool(
            "link_issue",
            json!({"url": "https://github.com/acme/app/issues/12"}),
        )
        .await
        .expect("link");
    assert_eq!(
        linked,
        json!({"projectId": "project-1", "tracker": "github", "host": "github.com",
               "scope": "acme/app", "key": "12",
               "url": "https://github.com/acme/app/issues/12", "alreadyLinked": false})
    );
    let again = s
        .mcp
        .tool(
            "link_issue",
            json!({"url": "https://github.com/acme/app/issues/12"}),
        )
        .await
        .unwrap();
    assert_eq!(again["alreadyLinked"], true);

    // By key: the project is the thread's, the URL is the issue's own.
    let by_key = s
        .mcp
        .tool("link_issue", json!({"key": "13"}))
        .await
        .unwrap();
    assert_eq!(by_key["url"], "https://github.com/acme/app/issues/13");
    assert_eq!(by_key["alreadyLinked"], false);

    let links = thread_issues(&mut s.rpc, &s.thread).await;
    assert_eq!(links.len(), 2);
    assert_eq!(links[0]["source"], "agent");
    assert_eq!(links[0]["displayKey"], "#12");
    assert_eq!(links[0]["title"], "Crash on start");
    assert_eq!(links[0]["projectId"], "project-1");
    s.harness.stop().await;
}

#[tokio::test]
async fn a_link_keeps_the_title_it_was_made_with() {
    let mut s = agent().await;
    s.mcp
        .tool("link_issue", json!({"key": "12"}))
        .await
        .unwrap();
    let reads = s.source.issue_reads().len();
    // The issue is renamed on the host; nothing refreshes the link.
    s.source.set_issue(
        &format!("{OWN}#12"),
        Ok(issue("acme/app", 12, "Renamed", IssueState::completed())),
    );
    s.harness
        .server
        .issues()
        .advance_clock(Duration::from_secs(3600));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        s.source.issue_reads().len(),
        reads,
        "nothing re-reads a link"
    );
    let links = thread_issues(&mut s.rpc, &s.thread).await;
    assert_eq!(links[0]["title"], "Crash on start");
    // Listing what the thread links says the same.
    let listed = s.mcp.tool("list_thread_issues", json!({})).await.unwrap();
    assert_eq!(listed["issues"][0]["title"], "Crash on start");
    assert_eq!(listed["issues"][0]["source"], "agent");
    s.harness.stop().await;
}

#[tokio::test]
async fn unlinking_removes_the_link_and_says_whether_there_was_one() {
    let mut s = agent().await;
    s.mcp
        .tool("link_issue", json!({"key": "12"}))
        .await
        .unwrap();
    let gone = s
        .mcp
        .tool(
            "unlink_issue",
            json!({"url": "https://github.com/acme/app/issues/12"}),
        )
        .await
        .unwrap();
    assert_eq!(gone["wasLinked"], true);
    assert_eq!(gone["url"], "https://github.com/acme/app/issues/12");
    assert!(thread_issues(&mut s.rpc, &s.thread).await.is_empty());
    let again = s
        .mcp
        .tool("unlink_issue", json!({"key": "12"}))
        .await
        .unwrap();
    assert_eq!(again["wasLinked"], false);
    assert!(again.get("url").is_none());
    s.harness.stop().await;
}

#[tokio::test]
async fn bad_targets_say_what_is_wrong() {
    let mut s = agent().await;
    let not_issue = s
        .mcp
        .tool(
            "link_issue",
            json!({"url": "https://github.com/acme/app/pull/12"}),
        )
        .await
        .unwrap_err();
    assert!(
        not_issue.to_string().contains("not a recognised issue URL"),
        "{not_issue}"
    );
    let incomplete = s.mcp.tool("link_issue", json!({})).await.unwrap_err();
    assert!(
        incomplete.to_string().contains(
            "Pass either url, or key (with projectId when not running inside a T3 thread)."
        )
    );
    let missing = s
        .mcp
        .tool("link_issue", json!({"key": "999"}))
        .await
        .unwrap_err();
    assert!(
        missing
            .to_string()
            .contains("Issue operation detail failed"),
        "{missing}"
    );
    // A flag is not an issue number.
    let flag = s
        .mcp
        .tool("read_issue", json!({"key": "--web"}))
        .await
        .unwrap_err();
    assert!(flag.to_string().contains("named by its number"), "{flag}");
    assert!(thread_issues(&mut s.rpc, &s.thread).await.is_empty());
    s.harness.stop().await;
}

#[tokio::test]
async fn read_issue_reports_the_issue_its_states_and_capabilities() {
    let mut s = agent().await;
    let read = s
        .mcp
        .tool(
            "read_issue",
            json!({"url": "https://github.com/acme/app/issues/13"}),
        )
        .await
        .unwrap();
    assert_eq!(read["displayKey"], "#13");
    assert_eq!(
        read["state"],
        json!({"category": "closed", "name": "Completed", "closeReason": "completed"})
    );
    assert_eq!(read["writable"], true);
    assert_eq!(read["capabilities"]["create"], true);
    let states: Vec<&str> = read["states"]
        .as_array()
        .unwrap()
        .iter()
        .map(|state| state["name"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["Open", "Completed", "Not planned", "Duplicate"]);
    assert_eq!(read["commentsTruncated"], false);
    assert_eq!(read["body"], "Body of Slow search");

    // Another repository on the same host is read, not written.
    let other = s
        .mcp
        .tool(
            "read_issue",
            json!({"url": "https://github.com/other/lib/issues/4"}),
        )
        .await
        .unwrap();
    assert_eq!(other["writable"], false);
    let refused = s
        .mcp
        .tool(
            "comment_on_issue",
            json!({"url": "https://github.com/other/lib/issues/4", "body": "hi"}),
        )
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("read-only"), "{refused}");
    assert!(s.source.issue_writes().is_empty());
    s.harness.stop().await;
}

#[tokio::test]
async fn list_issues_filters_by_state_and_text() {
    let mut s = agent().await;
    let open = s.mcp.tool("list_issues", json!({})).await.unwrap();
    let keys: Vec<&str> = open["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["12"]);
    assert_eq!(open["nextCursors"], json!({}));
    assert_eq!(open["issues"][0]["state"]["category"], "open");
    assert_eq!(open["issues"][0]["author"], Value::Null);
    let all = s
        .mcp
        .tool("list_issues", json!({"state": "all"}))
        .await
        .unwrap();
    assert_eq!(all["issues"].as_array().unwrap().len(), 2);
    let found = s
        .mcp
        .tool("list_issues", json!({"state": "all", "query": "search"}))
        .await
        .unwrap();
    assert_eq!(found["issues"][0]["key"], "13");
    s.harness.stop().await;
}

#[tokio::test]
async fn writes_go_through_the_fake_and_nowhere_else() {
    let mut s = agent().await;
    let created = s
        .mcp
        .tool(
            "create_issue",
            json!({"title": "New bug", "body": "details", "labels": ["bug"], "assignees": ["sam"]}),
        )
        .await
        .unwrap();
    assert_eq!(created["scope"], "acme/app");
    assert_eq!(created["displayKey"], "#1001");
    assert_eq!(created["url"], "https://github.com/acme/app/issues/1001");
    s.mcp
        .tool(
            "comment_on_issue",
            json!({"key": "12", "body": "Looking into it"}),
        )
        .await
        .unwrap();
    s.mcp
        .tool(
            "set_issue_state",
            json!({"key": "12", "state": "not planned"}),
        )
        .await
        .unwrap();
    let bad_state = s
        .mcp
        .tool("set_issue_state", json!({"key": "12", "state": "Blocked"}))
        .await
        .unwrap_err();
    assert!(
        bad_state
            .to_string()
            .contains("Use one of: Open, Completed"),
        "{bad_state}"
    );

    let writes = s.source.issue_writes();
    assert_eq!(writes.len(), 3);
    assert!(matches!(&writes[0], IssueWrite::Created { scope, issue }
        if scope == "acme/app" && issue.title == "New bug" && issue.labels == ["bug"]));
    assert_eq!(
        writes[1],
        IssueWrite::Commented {
            id: format!("{OWN}#12"),
            body: "Looking into it".into()
        }
    );
    assert_eq!(
        writes[2],
        IssueWrite::StateSet {
            id: format!("{OWN}#12"),
            state: IssueState::not_planned()
        }
    );
    // The next read sees the write.
    let read = s
        .mcp
        .tool("read_issue", json!({"key": "12"}))
        .await
        .unwrap();
    assert_eq!(read["state"]["name"], "Not planned");
    assert_eq!(read["comments"][0]["body"], "Looking into it");
    s.harness.stop().await;
}

#[tokio::test]
async fn detail_is_cached_for_30_seconds_and_a_refresh_asks_again() {
    let mut s = agent().await;
    let one = s.rpc.ok("issues.detail", reference("12")).await;
    assert_eq!(one["displayKey"], "#12");
    assert_eq!(one["projectTitle"], "Demo");
    assert_eq!(one["writable"], true);
    assert_eq!(one["capabilities"]["linkedPullRequests"], false);
    s.rpc.ok("issues.detail", reference("12")).await;
    assert_eq!(
        s.source.issue_reads().len(),
        1,
        "the second read is the cache's"
    );

    let mut refreshed = reference("12");
    refreshed["refresh"] = json!(true);
    s.rpc.ok("issues.detail", refreshed).await;
    assert_eq!(s.source.issue_reads().len(), 2);

    s.harness
        .server
        .issues()
        .advance_clock(Duration::from_secs(31));
    s.rpc.ok("issues.detail", reference("12")).await;
    assert_eq!(
        s.source.issue_reads().len(),
        3,
        "a stale read is made again"
    );
    s.harness.stop().await;
}

#[tokio::test]
async fn a_failing_issue_backs_off_and_a_rate_limited_host_pauses() {
    let mut s = agent().await;
    s.source.set_issue(
        &format!("{OWN}#20"),
        Err(SourceError::Failed("boom".into())),
    );
    let first = s
        .rpc
        .call("issues.detail", reference("20"))
        .await
        .unwrap_err();
    let first = tagged(&first).clone();
    assert_eq!(first["_tag"], "IssueOperationError");
    assert_eq!(first["operation"], "detail");
    for _ in 0..3 {
        s.rpc
            .call("issues.detail", reference("20"))
            .await
            .unwrap_err();
    }
    let reads = || {
        s.source
            .issue_reads()
            .iter()
            .filter(|id| id.ends_with("#20"))
            .count()
    };
    assert_eq!(reads(), 1, "asked once, then left alone");

    // After the back-off it is asked again, and a recovered answer is served.
    s.harness
        .server
        .issues()
        .advance_clock(Duration::from_secs(61));
    s.source.set_issue(
        &format!("{OWN}#20"),
        Ok(issue("acme/app", 20, "Recovered", IssueState::open())),
    );
    let back = s.rpc.ok("issues.detail", reference("20")).await;
    assert_eq!(back["title"], "Recovered");

    // A missing credential is not retried for a long while.
    s.source
        .set_issue(&format!("{OWN}#21"), Err(SourceError::CliMissing));
    let missing = s
        .rpc
        .call("issues.detail", reference("21"))
        .await
        .unwrap_err();
    assert_eq!(
        tagged(&missing),
        &json!({"_tag": "IssueUnavailableError", "reason": "tool-missing"})
    );
    s.harness
        .server
        .issues()
        .advance_clock(Duration::from_secs(120));
    s.rpc
        .call("issues.detail", reference("21"))
        .await
        .unwrap_err();
    assert_eq!(
        s.source
            .issue_reads()
            .iter()
            .filter(|id| id.ends_with("#21"))
            .count(),
        1
    );

    // A rate limit pauses every issue of the host until it ends.
    s.source.set_issue(
        &format!("{OWN}#22"),
        Err(SourceError::RateLimited { retry_at: None }),
    );
    let limited = s
        .rpc
        .call("issues.detail", reference("22"))
        .await
        .unwrap_err();
    assert_eq!(tagged(&limited)["reason"], "rate-limited");
    let before = s.source.issue_reads().len();
    let paused = s
        .rpc
        .call("issues.detail", reference("12"))
        .await
        .unwrap_err();
    assert_eq!(tagged(&paused)["reason"], "rate-limited");
    assert_eq!(
        s.source.issue_reads().len(),
        before,
        "paused: nothing is asked"
    );
    s.harness
        .server
        .issues()
        .advance_clock(Duration::from_secs(31));
    s.rpc.ok("issues.detail", reference("12")).await;
    s.harness.stop().await;
}

#[tokio::test]
async fn comments_page_back_from_the_newest() {
    let mut s = agent().await;
    let mut read = issue("acme/app", 30, "Chatty", IssueState::open());
    read.comments = (1..=45)
        .map(|n| kiln_protocol::issue::IssueComment {
            id: format!("c{n}"),
            author: None,
            body: format!("comment {n}"),
            created_at: "2026-11-27T22:00:00Z".into(),
            url: None,
            reactions: None,
        })
        .collect();
    s.source.set_issue(&format!("{OWN}#30"), Ok(read));
    let detail = s.rpc.ok("issues.detail", reference("30")).await;
    let comments = detail["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 30);
    assert_eq!(comments[0]["id"], "c16");
    assert_eq!(detail["commentsCursor"], "15");
    let mut page = reference("30");
    page["cursor"] = detail["commentsCursor"].clone();
    let older = s.rpc.ok("issues.comments", page).await;
    assert_eq!(older["comments"].as_array().unwrap().len(), 15);
    assert_eq!(older["comments"][0]["id"], "c1");
    assert_eq!(older["nextCursor"], Value::Null);
    s.harness.stop().await;
}

#[tokio::test]
async fn the_list_rpc_reads_each_repository_once_and_linked_threads_find_the_link() {
    let mut s = agent().await;
    let listed = s
        .rpc
        .ok("issues.list", json!({"state": "all", "limit": 10}))
        .await;
    assert_eq!(listed["entries"].as_array().unwrap().len(), 2);
    assert_eq!(listed["entries"][0]["projectTitle"], "Demo");
    assert_eq!(listed["trackers"][0]["host"], "github.com");
    assert_eq!(listed["trackers"][0]["configured"], true);
    assert_eq!(listed["scopes"][0]["scope"], "acme/app");
    assert_eq!(listed["nextCursors"], json!({}));

    s.mcp
        .tool("link_issue", json!({"key": "12"}))
        .await
        .unwrap();
    let linked = s
        .rpc
        .ok(
            "issues.linkedThreads",
            json!({"tracker": "github", "host": "GitHub.com", "scope": "Acme/App", "key": "12"}),
        )
        .await;
    assert_eq!(linked["threads"][0]["id"], s.thread.as_str());
    assert_eq!(linked["threads"][0]["settled"], false);
    let none = s
        .rpc
        .ok(
            "issues.linkedThreads",
            json!({"tracker": "github", "host": "github.com", "scope": "acme/app", "key": "13"}),
        )
        .await;
    assert_eq!(none["threads"], json!([]));
    s.harness.stop().await;
}

#[tokio::test]
async fn a_project_without_a_github_remote_has_no_issues() {
    let mut s = agent().await;
    let plain = init_repo();
    s.rpc
        .ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "p2", "projectId": "project-2",
                   "title": "Plain", "workspaceRoot": plain.path().display().to_string()}),
        )
        .await;
    let mut other = reference("12");
    other["projectId"] = json!("project-2");
    let failure = s.rpc.call("issues.detail", other).await.unwrap_err();
    assert_eq!(
        tagged(&failure),
        &json!({"_tag": "IssueUnavailableError", "reason": "tracker-unsupported"})
    );
    s.harness.stop().await;
}

#[tokio::test]
async fn the_case_of_a_scope_does_not_make_a_second_read() {
    let mut s = agent().await;
    s.rpc.ok("issues.detail", reference("12")).await;
    let mut upper = reference("12");
    upper["scope"] = json!("Acme/App");
    let detail = s.rpc.ok("issues.detail", upper).await;
    assert_eq!(detail["writable"], true);
    assert_eq!(s.source.issue_reads().len(), 1);
    s.harness.stop().await;
}

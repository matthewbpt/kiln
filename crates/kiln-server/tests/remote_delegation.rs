//! `delegate_task` to a linked environment: A's agent hands a task to B; B runs it as a thread of
//! its own, and A's task follows it and wakes the parent with the result, as a local child does.

mod support;

use kiln_protocol::peer::McpClientAccess;
use serde_json::json;
use support::fake_provider::*;
use support::peers::*;

/// The answer fits the tool's upstream `outputSchema`, as a linked T3 reading it requires.
fn fits(tool: &str, result: &serde_json::Value) {
    let definitions: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("../../kiln-mcp/src/definitions.json")).unwrap();
    let schema = definitions.iter().find(|d| d["name"] == tool).unwrap()["outputSchema"].clone();
    let errors: Vec<String> = jsonschema::validator_for(&schema)
        .unwrap()
        .iter_errors(result)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{tool}: {errors:?}\n{result}");
}

fn running(projection: &serde_json::Value) -> bool {
    projection["runs"][0]["status"] == "running"
}

#[tokio::test]
async fn a_task_delegated_to_a_linked_environment_runs_there_and_wakes_the_parent_with_its_result()
{
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let b_env = link(&mut a, &b, McpClientAccess::Auto).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;

    b.fake.script(|ctx| reply(ctx, "remote result"));
    let task = agent
        .tool(
            "delegate_task",
            json!({"task": "do the remote work", "title": "Remote work", "mode": "async",
                   "target": {"environmentId": b_env, "projectId": "project-b"}}),
        )
        .await
        .expect("delegate");
    fits("delegate_task", &task);
    assert_eq!(task["childThreadId"], json!(null));
    assert_eq!(task["remoteChild"]["environmentId"], b_env);
    let remote = task["remoteChild"]["threadId"].as_str().unwrap().to_owned();
    assert!(
        task["status"]
            .as_str()
            .is_some_and(|s| ["starting", "running"].contains(&s)),
        "{task}"
    );

    // B runs it as a thread of its own that names its remote parent, within the link.
    let thread = b.thread(&remote).await;
    assert_eq!(thread["delegatedFrom"]["threadId"], parent);
    assert_eq!(thread["delegatedFrom"]["title"], "Agent");
    assert_eq!(thread["linkOrigin"]["access"], "auto");
    assert_eq!(thread["title"], "Remote work");
    b.until(&remote, |p| p["runs"][0]["status"] == "completed")
        .await;
    assert_eq!(b.fake.turns()[0].text, "do the remote work");

    // The parent records the task, with no child thread here.
    let projection = a.projection(&parent).await;
    assert_eq!(
        projection["subagents"][0]["remoteChild"]["threadId"],
        remote
    );

    // The result lands on the task while the parent is still busy ...
    a.until(&parent, |p| p["subagents"][0]["result"] == "remote result")
        .await;
    // ... and wakes the parent when its own turn ends.
    a.fake.script(|ctx| reply(ctx, "noted"));
    a.fake.release("parent");
    a.until(&parent, |p| p["runs"][1]["status"] == "completed")
        .await;
    let wake = a.fake.turns().last().unwrap().text.clone();
    assert!(
        wake.contains("remote result") && wake.contains("Delegated task"),
        "{wake}"
    );

    // Reading the finished task reports it as a local child's would.
    let status = agent
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .unwrap();
    fits("task_status", &status);
    assert_eq!(status["status"], "completed");
    assert_eq!(status["summary"], "remote result");
    assert_eq!(status["remoteChild"]["threadId"], remote);
}

#[tokio::test]
async fn a_running_remote_task_reads_as_running_and_cancelling_stops_the_thread_there() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let b_env = link(&mut a, &b, McpClientAccess::Auto).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;

    b.fake.script(|ctx| hold_at(ctx, "remote", "remote done"));
    let task = agent
        .tool(
            "delegate_task",
            json!({"task": "long job", "target": {"environmentId": b_env, "projectId": "project-b"}}),
        )
        .await
        .unwrap();
    let task_id = task["taskId"].clone();
    let remote = task["remoteChild"]["threadId"].as_str().unwrap().to_owned();
    b.until(&remote, |p| p["runs"][0]["status"] == "running")
        .await;

    let status = agent
        .tool("task_status", json!({"taskId": task_id}))
        .await
        .unwrap();
    assert_eq!(status["status"], "running");
    assert_eq!(status["workState"], "working");
    assert!(status["next"].is_string());

    let cancelled = agent
        .tool(
            "task_cancel",
            json!({"taskId": task_id, "reason": "not needed"}),
        )
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancel_requested");
    // The thread there is stopped, as its Stop button does.
    b.until(&remote, |p| {
        p["runs"][0]["status"] == "interrupted" || p["runs"][0]["status"] == "cancelled"
    })
    .await;
    let after = agent
        .tool("task_status", json!({"taskId": task_id}))
        .await
        .unwrap();
    assert_eq!(after["status"], "cancelled");
    // A cancelled task never wakes its parent.
    a.fake.script(|ctx| reply(ctx, "should not run"));
    a.fake.release("parent");
    a.until(&parent, |p| p["runs"][0]["status"] == "completed")
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        a.projection(&parent).await["runs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_restarted_server_follows_its_open_remote_tasks_again() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let b_env = link(&mut a, &b, McpClientAccess::Auto).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;
    b.fake
        .script(|ctx| hold_at(ctx, "remote", "survived the restart"));
    let task = agent
        .tool(
            "delegate_task",
            json!({"task": "slow work", "target": {"environmentId": b_env, "projectId": "project-b"}}),
        )
        .await
        .unwrap();
    let remote = task["remoteChild"]["threadId"].as_str().unwrap().to_owned();
    b.until(&remote, |p| p["runs"][0]["status"] == "running")
        .await;
    // The parent's own turn ends; only the remote task is open.
    a.fake.release("parent");
    a.until(&parent, |p| p["runs"][0]["status"] == "completed")
        .await;

    let mut a = a.restart().await;
    a.fake.script(|ctx| reply(ctx, "noted"));
    b.fake.release("remote");

    // Its follower is back: the result lands and wakes the parent.
    let projection = a
        .until(&parent, |p| p["runs"][1]["status"] == "completed")
        .await;
    assert_eq!(projection["subagents"][0]["result"], "survived the restart");
    assert_eq!(projection["subagents"][0]["status"], "completed");
    let wake = a.fake.turns().last().unwrap().text.clone();
    assert!(wake.contains("survived the restart"), "{wake}");
}

#[tokio::test]
async fn a_task_that_a_linked_thread_delegates_stays_within_the_link() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let b_env = link(&mut a, &b, McpClientAccess::Auto).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;
    // The user's own thread on B, out of the link's reach.
    b.rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "thread.create", "createdBy": "user", "creationSource": "mobile",
                   "commandId": "own", "threadId": "own-thread", "projectId": "project-b", "title": "Mine",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                   "runtimeMode": "approval-required", "interactionMode": "default",
                   "branch": null, "worktreePath": null}),
        )
        .await;

    b.fake.script(|ctx| hold_at(ctx, "remote", "remote done"));
    let task = agent
        .tool(
            "delegate_task",
            json!({"task": "work there", "target": {"environmentId": b_env, "projectId": "project-b"}}),
        )
        .await
        .unwrap();
    let remote = task["remoteChild"]["threadId"].as_str().unwrap().to_owned();
    b.until(&remote, |p| p["runs"][0]["status"] == "running")
        .await;

    // The agent of the thread on B delegates in turn.
    let opened = b.fake.opened().len();
    let config = b.fake.opened()[opened - 1].mcp.clone().unwrap();
    let mut remote_agent = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    b.fake
        .script(|ctx| hold_at(ctx, "grandchild", "grandchild done"));
    let child_task = remote_agent
        .tool("delegate_task", json!({"task": "sub work"}))
        .await
        .unwrap();
    let child = child_task["childThreadId"].as_str().unwrap().to_owned();
    let child_thread = b.thread(&child).await;
    assert_eq!(
        child_thread["linkOrigin"],
        b.thread(&remote).await["linkOrigin"],
        "the child inherits the link its parent runs under"
    );
    assert_eq!(child_thread["linkOrigin"]["access"], "auto");

    // Its own agent is fenced to the link as well.
    b.until(&child, |p| p["runs"][0]["status"] == "running")
        .await;
    let opened = b.fake.opened().len();
    let config = b.fake.opened()[opened - 1].mcp.clone().unwrap();
    let mut child_agent = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    let fenced = child_agent
        .tool(
            "t3_thread_send",
            json!({"threadId": "own-thread", "message": "hi"}),
        )
        .await
        .unwrap_err();
    assert_eq!(fenced["code"], "capability_denied");
    b.fake.release("grandchild");
    b.fake.release("remote");
}

#[tokio::test]
async fn a_waiting_delegation_returns_the_remote_result_itself() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let b_env = link(&mut a, &b, McpClientAccess::Auto).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;
    b.fake.script(|ctx| reply(ctx, "waited result"));
    let done = agent
        .tool(
            "delegate_task",
            json!({"task": "quick job", "mode": "wait", "timeoutMs": 20000,
                   "target": {"environmentId": b_env, "projectId": "project-b"}}),
        )
        .await
        .unwrap();
    fits("delegate_task", &done);
    assert_eq!(done["status"], "completed");
    assert_eq!(done["summary"], "waited result");
    assert_eq!(done["waitTimedOut"], false);
    // The blocking call delivered it: no wake follows.
    a.fake.release("parent");
    a.until(&parent, |p| p["runs"][0]["status"] == "completed")
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(
        a.projection(&parent).await["runs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn delegating_to_an_environment_that_is_not_linked_or_with_a_worktree_is_refused() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    a.fake.script(|ctx| hold_at(ctx, "parent", "parent done"));
    let (mut agent, parent) = a.agent_thread("project-a", "full-access").await;
    a.until(&parent, running).await;
    let unknown = agent
        .tool(
            "delegate_task",
            json!({"task": "x", "target": {"environmentId": "nope"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown["code"], "invalid_request");
    assert_eq!(
        unknown["message"],
        "This environment is not linked to nope. t3_environment_links lists the linked ones."
    );
    let b_env = link(&mut a, &b, McpClientAccess::Auto).await["environmentId"]
        .as_str()
        .unwrap()
        .to_owned();
    let worktree = agent
        .tool(
            "delegate_task",
            json!({"task": "x", "isolation": "worktree", "target": {"environmentId": b_env}}),
        )
        .await
        .unwrap_err();
    assert_eq!(worktree["code"], "invalid_request");
    assert!(
        worktree["message"]
            .as_str()
            .unwrap()
            .contains("isolation \"worktree\" is not supported"),
        "{worktree}"
    );
    // Nothing was started there.
    assert!(b.fake.turns().is_empty());
}

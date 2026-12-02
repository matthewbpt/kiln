//! The self-orchestration tools over real HTTP with the fake `T3Api`: schemas, argument
//! validation, access, `async` vs `wait` delegation, and the error shapes.

mod support;

use std::time::Duration;

use kiln_mcp::fake::FakeThread;
use kiln_mcp::{Modes, ThreadCaller, TokenGrant};
use kiln_protocol::orchestration::{InteractionMode, RuntimeMode};
use serde_json::{Value, json};
use support::*;

async fn start() -> (Harness, String, String) {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    h.api.add_thread(FakeThread {
        id: "thr-1".into(),
        project_id: "proj-1".into(),
        title: "Parent".into(),
        modes: Modes::FULL,
    });
    (h, token, session)
}

fn structured(body: &Value) -> &Value {
    assert_eq!(body["result"]["isError"], false, "{body}");
    &body["result"]["structuredContent"]
}

fn failure(body: &Value) -> Value {
    assert_eq!(body["result"]["isError"], true, "{body}");
    serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn invalid_params(body: &Value) -> String {
    assert_eq!(body["error"]["code"], -32602, "{body}");
    body["error"]["message"].as_str().unwrap().to_owned()
}

// --- delegate_task ------------------------------------------------------------------------

#[tokio::test]
async fn delegating_asynchronously_returns_the_running_task_and_wakes_the_parent_later() {
    let (h, token, session) = start().await;
    let body = h
        .call(
            &token,
            &session,
            "delegate_task",
            json!({"task": "find the bug", "title": "Bug hunt", "role": "research"}),
        )
        .await;
    let result = structured(&body);
    assert_eq!(result["taskId"], "task-1");
    assert_eq!(result["status"], "running");
    assert_eq!(result["workState"], "working");
    assert_eq!(result["waitTimedOut"], false);
    assert!(
        result["next"]
            .as_str()
            .unwrap()
            .starts_with("Completion wakes this thread.")
    );

    let call = h.api.last_call();
    assert_eq!(call.tool, "delegate_task");
    assert_eq!(call.input["task"], "find the bug");
    assert_eq!(call.input["role"], "research");
    assert_eq!(call.input["isolation"], "shared");
    assert_eq!(call.input["completionWake"], "always");
    assert_eq!(
        call.caller.thread.as_ref().unwrap().thread_id.as_str(),
        "thr-1"
    );
    // No mode requested: the child runs at the caller's own.
    assert_eq!(call.modes.unwrap(), Modes::FULL);
}

#[tokio::test]
async fn a_child_cannot_run_above_the_callers_modes() {
    let h = Harness::start().await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;

    let denied = h
        .call(
            &token,
            &session,
            "delegate_task",
            json!({"task": "x", "runtimeMode": "full-access"}),
        )
        .await;
    let declared = failure(&denied);
    assert_eq!(declared["code"], "runtime_mode_escalation_denied");
    assert_eq!(
        declared["message"],
        "Child runtime mode full-access is broader than parent mode auto."
    );
    assert!(h.api.calls().is_empty());

    // `inherit` and narrower modes pass.
    h.call(
        &token,
        &session,
        "delegate_task",
        json!({"task": "x", "runtimeMode": "inherit", "interactionMode": "plan"}),
    )
    .await;
    assert_eq!(
        h.api.last_call().modes.unwrap(),
        Modes {
            runtime_mode: RuntimeMode::Auto,
            interaction_mode: InteractionMode::Plan
        }
    );
    h.call(
        &token,
        &session,
        "delegate_task",
        json!({"task": "x", "runtimeMode": "approval-required"}),
    )
    .await;
    assert_eq!(
        h.api.last_call().modes.unwrap().runtime_mode,
        RuntimeMode::ApprovalRequired
    );
}

#[tokio::test]
async fn the_target_may_arrive_as_json_text_and_must_stay_in_this_environment() {
    let (h, token, session) = start().await;
    h.call(
        &token,
        &session,
        "delegate_task",
        json!({"task": "x", "target": "{\"model\": \"claude-opus-5-5\", \"options\": {\"effort\": \"high\"}}"}),
    )
    .await;
    let input = h.api.last_call().input;
    assert_eq!(input["target"]["model"], "claude-opus-5-5");
    assert_eq!(input["target"]["options"], json!({"effort": "high"}));

    let body = h
        .call(
            &token,
            &session,
            "delegate_task",
            json!({"task": "x", "target": {"environmentId": "other-env"}}),
        )
        .await;
    assert_eq!(failure(&body)["code"], "capability_denied");
    // The call that was accepted is the last the fake saw.
    assert_eq!(h.api.calls().len(), 1);

    // The home environment may be named.
    let own = h
        .call(
            &token,
            &session,
            "delegate_task",
            json!({"task": "x", "target": {"environmentId": ENVIRONMENT_ID}}),
        )
        .await;
    assert_eq!(own["result"]["isError"], false);
}

#[tokio::test]
async fn delegate_task_arguments_are_validated_like_upstream() {
    let (h, token, session) = start().await;
    for (arguments, expect) in [
        (json!({}), "task"),
        (json!({"task": "x", "role": "boss"}), "role"),
        (json!({"task": "x", "mode": "later"}), "mode"),
        (json!({"task": "x", "isolation": "vm"}), "isolation"),
        (
            json!({"task": "x", "bogus": 1}),
            "Unknown argument \"bogus\"",
        ),
        (json!({"task": "x", "runtimeMode": "root"}), "runtimeMode"),
    ] {
        let message = invalid_params(
            &h.call(&token, &session, "delegate_task", arguments.clone())
                .await,
        );
        assert!(
            message.starts_with("Invalid parameters for tool 'delegate_task':")
                && message.contains(expect),
            "{arguments}: {message}"
        );
    }
    let message = invalid_params(
        &h.call(
            &token,
            &session,
            "delegate_task",
            json!({"task": "x".repeat(120_001)}),
        )
        .await,
    );
    assert!(message.contains("120000"), "{message}");
    assert!(h.api.calls().is_empty());
}

#[tokio::test]
async fn the_task_tools_act_as_the_calling_thread() {
    let h =
        Harness::start_with(|s| s.with_client_authenticator(std::sync::Arc::new(Outsider))).await;
    let session = h.initialize(OUTSIDE_TOKEN).await;
    for tool in [
        "delegate_task",
        "task_status",
        "task_cancel",
        "create_threads",
    ] {
        let body = h.call(OUTSIDE_TOKEN, &session, tool, json!({})).await;
        assert_eq!(
            body["error"],
            json!({"code": -32602, "message": format!("Tool '{tool}' not found")})
        );
    }
    // Access is also checked where visibility is not (defence in depth).
    let outside = kiln_mcp::CallerContext {
        environment_id: ENVIRONMENT_ID.into(),
        thread: None,
        client: None,
        link_origin: None,
        links_enabled: false,
        limits: Modes::FULL,
        capabilities: kiln_mcp::Capability::defaults(),
        request_namespace: "n".into(),
    };
    let refused =
        kiln_mcp::access::check(&outside, kiln_mcp::Access::ActsAsCaller, None).unwrap_err();
    assert_eq!(
        refused.code,
        kiln_mcp::FailureCode::ThreadCredentialRequired
    );
}

// --- wait mode --------------------------------------------------------------------------------

#[tokio::test]
async fn waiting_returns_the_result_when_the_child_finishes_in_time() {
    let (h, token, session) = start().await;
    let api = h.api.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        api.finish_task("task-1", "completed", "the answer");
    });
    let body = h
        .call(
            &token,
            &session,
            "delegate_task",
            json!({"task": "x", "mode": "wait", "timeoutMs": 5_000}),
        )
        .await;
    let result = structured(&body);
    assert_eq!(result["status"], "completed");
    assert_eq!(result["summary"], "the answer");
    assert_eq!(result["waitTimedOut"], false);
    assert!(result.get("next").is_none());

    // The blocking call delivers, so the task never wakes the parent on its own.
    assert_eq!(h.api.calls()[0].input["completionWake"], "settled_only");
    assert!(!h.api.calls().iter().any(|c| c.tool == "task_wake_always"));
    let task = h.api.task("task-1");
    assert!(task.delivered);
    assert_eq!(
        task.wake,
        kiln_protocol::orchestration::CompletionWake::SettledOnly
    );
}

#[tokio::test]
async fn a_wait_that_times_out_falls_back_to_the_queued_wake() {
    let (h, token, session) = start().await;
    let body = h
        .call(
            &token,
            &session,
            "delegate_task",
            json!({"task": "x", "mode": "wait", "timeoutMs": 40}),
        )
        .await;
    let result = structured(&body);
    assert_eq!(result["status"], "running");
    assert_eq!(result["waitTimedOut"], true);
    // A timeout does not cancel the child; its result will wake the parent instead.
    assert!(result["next"].as_str().is_some());
    let tools: Vec<_> = h.api.calls().iter().map(|c| c.tool).collect();
    assert_eq!(
        tools,
        [
            "delegate_task",
            "task_wait",
            "task_wake_always",
            "task_status"
        ]
    );
    let task = h.api.task("task-1");
    assert_eq!(
        task.wake,
        kiln_protocol::orchestration::CompletionWake::Always
    );
    assert_eq!(task.status, "running");
}

#[tokio::test]
async fn the_wait_is_defaulted_and_capped_at_45_seconds() {
    let (h, token, session) = start().await;
    for (arguments, expected_ms) in [
        (json!({"task": "x", "mode": "wait"}), 30_000u64),
        (
            json!({"task": "x", "mode": "wait", "timeoutMs": 600_000}),
            45_000,
        ),
        (json!({"task": "x", "mode": "wait", "timeoutMs": 0}), 1),
    ] {
        let api = h.api.clone();
        let before = api.calls().len();
        // Finish the child once the wait started, so the call returns at once.
        let finisher = tokio::spawn(async move {
            loop {
                if api
                    .calls()
                    .iter()
                    .skip(before)
                    .any(|c| c.tool == "task_wait")
                {
                    let id = format!(
                        "task-{}",
                        api.calls()
                            .iter()
                            .filter(|c| c.tool == "delegate_task")
                            .count()
                    );
                    api.finish_task(&id, "completed", "ok");
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        h.call(&token, &session, "delegate_task", arguments).await;
        let _ = finisher.await;
        let wait = h
            .api
            .calls()
            .into_iter()
            .rev()
            .find(|c| c.tool == "task_wait")
            .unwrap();
        let timeout = &wait.input["timeout"];
        let ms = timeout["secs"].as_u64().unwrap() * 1000
            + timeout["nanos"].as_u64().unwrap() / 1_000_000;
        assert_eq!(ms, expected_ms);
    }
}

// --- task_status / task_cancel -------------------------------------------------------------------

#[tokio::test]
async fn reading_a_finished_task_marks_it_delivered() {
    let (h, token, session) = start().await;
    h.call(&token, &session, "delegate_task", json!({"task": "x"}))
        .await;

    let running = h
        .call(&token, &session, "task_status", json!({"taskId": "task-1"}))
        .await;
    assert_eq!(structured(&running)["status"], "running");
    assert!(
        !h.api.task("task-1").delivered,
        "a running task is not delivered by a read"
    );

    h.api.finish_task("task-1", "completed", "done");
    let finished = h
        .call(&token, &session, "task_status", json!({"taskId": "task-1"}))
        .await;
    assert_eq!(structured(&finished)["summary"], "done");
    assert_eq!(structured(&finished)["workState"], "result_available");
    assert!(h.api.task("task-1").delivered);
}

#[tokio::test]
async fn an_unknown_task_is_a_declared_failure() {
    let (h, token, session) = start().await;
    let body = h
        .call(&token, &session, "task_status", json!({"taskId": "nope"}))
        .await;
    assert_eq!(
        failure(&body),
        json!({"_tag": "OrchestratorMcpFailure", "code": "task_not_found",
               "message": "Delegated task nope was not found."})
    );
    let body = h
        .call(&token, &session, "task_cancel", json!({"taskId": "nope"}))
        .await;
    assert_eq!(failure(&body)["code"], "task_not_found");
    let message = invalid_params(&h.call(&token, &session, "task_status", json!({})).await);
    assert!(message.starts_with("Invalid parameters for tool 'task_status':"));
}

#[tokio::test]
async fn cancelling_a_task_requests_the_stop_and_keeps_a_finished_result() {
    let (h, token, session) = start().await;
    h.call(&token, &session, "delegate_task", json!({"task": "a"}))
        .await;
    h.call(&token, &session, "delegate_task", json!({"task": "b"}))
        .await;
    h.api.finish_task("task-2", "completed", "kept");

    let running = h
        .call(
            &token,
            &session,
            "task_cancel",
            json!({"taskId": "task-1", "reason": "not needed", "clientRequestId": "r1"}),
        )
        .await;
    assert_eq!(
        structured(&running),
        &json!({"taskId": "task-1", "status": "cancel_requested"})
    );
    let call = h.api.last_call();
    assert_eq!(call.input["reason"], "not needed");
    assert_eq!(call.input["clientRequestId"], "r1");

    let finished = h
        .call(&token, &session, "task_cancel", json!({"taskId": "task-2"}))
        .await;
    assert_eq!(structured(&finished)["status"], "completed");

    let message = invalid_params(
        &h.call(
            &token,
            &session,
            "task_cancel",
            json!({"taskId": "task-1", "reason": "x".repeat(2001)}),
        )
        .await,
    );
    assert!(message.contains("task_cancel"), "{message}");
}

// --- create_threads ----------------------------------------------------------------------------

#[tokio::test]
async fn create_threads_resolves_each_threads_modes_against_the_caller() {
    let h = Harness::start().await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;

    let body = h
        .call(
            &token,
            &session,
            "create_threads",
            json!({"threads": [
                {"prompt": "do a", "title": "A"},
                {"title": "B", "runtimeMode": "approval-required", "interactionMode": "plan"},
            ], "clientRequestId": "batch-1"}),
        )
        .await;
    let threads = structured(&body)["threads"].as_array().unwrap().clone();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0]["status"], "starting");
    assert_eq!(threads[1]["status"], "idle");
    let input = h.api.last_call().input;
    assert_eq!(input["clientRequestId"], "batch-1");
    assert_eq!(input["threads"][0]["modes"]["runtimeMode"], "auto");
    assert_eq!(
        input["threads"][1]["modes"]["runtimeMode"],
        "approval-required"
    );
    assert_eq!(input["threads"][1]["modes"]["interactionMode"], "plan");

    let denied = h
        .call(
            &token,
            &session,
            "create_threads",
            json!({"threads": [{"runtimeMode": "full-access"}]}),
        )
        .await;
    assert_eq!(failure(&denied)["code"], "runtime_mode_escalation_denied");
    assert_eq!(h.api.calls().len(), 1, "nothing was created");
}

#[tokio::test]
async fn create_threads_takes_one_to_twenty_threads() {
    let (h, token, session) = start().await;
    for threads in [json!([]), json!(vec![json!({}); 21])] {
        let message = invalid_params(
            &h.call(
                &token,
                &session,
                "create_threads",
                json!({"threads": threads}),
            )
            .await,
        );
        assert!(
            message.starts_with("Invalid parameters for tool 'create_threads':"),
            "{message}"
        );
    }
    assert!(h.api.calls().is_empty());
}

// --- thread management and handoff -----------------------------------------------------------------

#[tokio::test]
async fn organize_and_update_default_to_the_calling_thread_and_check_their_arguments() {
    let (h, token, session) = start().await;
    let body = h
        .call(
            &token,
            &session,
            "t3_thread_organize",
            json!({"action": "pin"}),
        )
        .await;
    assert_eq!(body["result"]["isError"], false, "{body}");
    assert_eq!(h.api.last_call().input["threadId"], Value::Null);

    let body = h
        .call(
            &token,
            &session,
            "t3_thread_organize",
            json!({"action": "snooze"}),
        )
        .await;
    let declared = failure(&body);
    assert_eq!(declared["code"], "invalid_request");
    assert_eq!(declared["message"], "snooze requires snoozedUntil.");

    let body = h
        .call(
            &token,
            &session,
            "t3_thread_update",
            json!({"action": "rename", "title": "Better title"}),
        )
        .await;
    assert_eq!(structured(&body)["title"], "Better title");
    for arguments in [
        json!({"action": "rename"}),
        json!({"action": "regenerate_title", "title": "x"}),
    ] {
        let message = invalid_params(
            &h.call(&token, &session, "t3_thread_update", arguments)
                .await,
        );
        assert_eq!(
            message,
            "Invalid parameters for tool 't3_thread_update': rename requires title; regenerate_title does not accept one."
        );
    }
    let message = invalid_params(
        &h.call(
            &token,
            &session,
            "t3_thread_organize",
            json!({"action": "explode"}),
        )
        .await,
    );
    assert!(message.contains("action"), "{message}");
}

#[tokio::test]
async fn organizing_a_thread_above_the_callers_modes_is_refused() {
    let h = Harness::start().await;
    let token = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::Auto))
        .token;
    let session = h.initialize(&token).await;
    h.api.add_thread(FakeThread {
        id: "thr-9".into(),
        project_id: "proj-1".into(),
        title: "Big".into(),
        modes: Modes::FULL,
    });
    let body = h
        .call(
            &token,
            &session,
            "t3_thread_organize",
            json!({"threadId": "thr-9", "action": "archive"}),
        )
        .await;
    assert_eq!(failure(&body)["code"], "runtime_mode_escalation_denied");
}

#[tokio::test]
async fn worktree_handoff_passes_through_for_a_thread() {
    let (h, token, session) = start().await;
    let body = h
        .call(
            &token,
            &session,
            "t3_worktree_handoff",
            json!({"branch": "feat/x", "continuationPrompt": "carry on"}),
        )
        .await;
    let result = structured(&body);
    assert_eq!(result["branch"], "feat/x");
    assert_eq!(
        result["continuation"],
        json!({"status": "scheduled", "delivery": "queued"})
    );
    assert_eq!(h.api.last_call().input["continuationPrompt"], "carry on");
    let message = invalid_params(
        &h.call(&token, &session, "t3_worktree_handoff", json!({}))
            .await,
    );
    assert!(message.contains("branch"), "{message}");
}

// --- defaults for servers that implement none of it ------------------------------------------------

#[tokio::test]
async fn every_new_tool_result_matches_its_upstream_output_schema() {
    let (h, token, session) = start().await;
    let session_tools: Value = h
        .rpc(&token, &session, "tools/list", json!({}))
        .await
        .json()
        .await
        .unwrap();
    let tools = session_tools["result"]["tools"].as_array().unwrap().clone();
    let calls = [
        ("delegate_task", json!({"task": "x"})),
        ("task_status", json!({"taskId": "task-1"})),
        ("task_cancel", json!({"taskId": "task-1"})),
        (
            "create_threads",
            json!({"threads": [{"prompt": "p", "title": "t"}, {}]}),
        ),
        ("t3_worktree_handoff", json!({"branch": "b"})),
        (
            "t3_thread_update",
            json!({"action": "rename", "title": "t"}),
        ),
    ];
    for (name, arguments) in calls {
        let body = h.call(&token, &session, name, arguments).await;
        assert_eq!(body["result"]["isError"], false, "{name}: {body}");
        let schema = tools.iter().find(|t| t["name"] == name).unwrap()["outputSchema"].clone();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&body["result"]["structuredContent"])
            .map(|e| format!("{e} at {}", e.instance_path()))
            .collect();
        assert!(errors.is_empty(), "{name}: {errors:?}");
    }
}

#[tokio::test]
async fn a_server_without_delegation_reports_it_as_unsupported() {
    use async_trait::async_trait;
    use kiln_mcp::api::{T3Api, ToolResult};
    use kiln_mcp::input::*;
    use kiln_mcp::{CallerContext, McpServer, McpTokens};
    use std::sync::Arc;

    /// Implements only what a server must; the delegation tools keep their defaults.
    struct Bare(kiln_mcp::fake::FakeT3Api);
    #[async_trait]
    impl T3Api for Bare {
        async fn orchestrator_capabilities(
            &self,
            c: &CallerContext,
            i: CapabilitiesInput,
        ) -> ToolResult {
            self.0.orchestrator_capabilities(c, i).await
        }
        async fn environment_read(&self, c: &CallerContext) -> ToolResult {
            self.0.environment_read(c).await
        }
        async fn project_list(&self, c: &CallerContext, i: ProjectListInput) -> ToolResult {
            self.0.project_list(c, i).await
        }
        async fn project_read(&self, c: &CallerContext, i: ProjectReadInput) -> ToolResult {
            self.0.project_read(c, i).await
        }
        async fn thread_list(&self, c: &CallerContext, i: ThreadListInput) -> ToolResult {
            self.0.thread_list(c, i).await
        }
        async fn thread_read(&self, c: &CallerContext, i: ThreadReadInput) -> ToolResult {
            self.0.thread_read(c, i).await
        }
        async fn thread_launch(
            &self,
            c: &CallerContext,
            i: ThreadLaunchInput,
            m: Modes,
        ) -> ToolResult {
            self.0.thread_launch(c, i, m).await
        }
        async fn thread_send(&self, c: &CallerContext, i: ThreadSendInput) -> ToolResult {
            self.0.thread_send(c, i).await
        }
        async fn thread_wait(&self, c: &CallerContext, i: ThreadWaitInput) -> ToolResult {
            self.0.thread_wait(c, i).await
        }
        async fn worktree_list(&self, c: &CallerContext, i: WorktreeListInput) -> ToolResult {
            self.0.worktree_list(c, i).await
        }
        async fn worktree_status(&self, c: &CallerContext) -> ToolResult {
            self.0.worktree_status(c).await
        }
    }
    let tokens = McpTokens::new();
    let server = McpServer::new(
        Arc::new(Bare(kiln_mcp::fake::FakeT3Api::new(ENVIRONMENT_ID))),
        tokens.clone(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = server.router();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let h = Harness {
        base: format!("http://{addr}"),
        tokens: tokens.clone(),
        api: Arc::new(kiln_mcp::fake::FakeT3Api::new(ENVIRONMENT_ID)),
        clock: Arc::new(ManualClock::default()),
        http: reqwest::Client::new(),
    };
    let token = tokens
        .issue(TokenGrant::new(
            ENVIRONMENT_ID,
            ThreadCaller {
                thread_id: "thr-1".into(),
                project_id: "proj-1".into(),
                provider_session_id: "s".into(),
            },
            Modes::FULL,
        ))
        .token;
    let session = h.initialize(&token).await;
    let body = h
        .call(&token, &session, "delegate_task", json!({"task": "x"}))
        .await;
    let declared = failure(&body);
    assert_eq!(declared["code"], "orchestration_error");
    assert_eq!(
        declared["message"],
        "Delegating tasks is not supported by this server."
    );
}

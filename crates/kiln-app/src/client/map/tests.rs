//! Mapping tests on real payloads from `kiln-protocol/tests/fixtures`.

use kiln_protocol::orchestration as wire;
use serde_json::{Value, json};

use super::*;
use crate::model::*;

fn fixture(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/../kiln-protocol/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The two real thread projections (a Claude thread with commands, tools, a failed command).
fn projections() -> Vec<wire::ThreadProjection> {
    fixture("thread_snapshots.json")
        .into_iter()
        .map(|snapshot| serde_json::from_value(snapshot["projection"].clone()).unwrap())
        .collect()
}

/// The real shell snapshot: a codex thread and a delegated claude thread with a pending request.
fn shell() -> wire::ShellSnapshot {
    let item: wire::ShellStreamItem =
        serde_json::from_value(fixture("shell_stream.json").remove(0)).unwrap();
    match item {
        wire::ShellStreamItem::Snapshot { snapshot, .. } => *snapshot,
        other => panic!("{other:?}"),
    }
}

// ---- shell -------------------------------------------------------------------------------

#[test]
fn project_shell_maps_to_a_sidebar_project() {
    let shell = shell();
    let project = project(&EnvironmentId::new("env"), &shell.projects[0]);
    assert_eq!(project.id, ProjectId::new("project-a"));
    assert_eq!(project.environment_id, EnvironmentId::new("env"));
    assert_eq!(project.name, "A project");
    assert_eq!(project.workspace_root, "/workspace/a");
}

fn shell_with(extra: Value) -> wire::ProjectShell {
    let mut value = serde_json::to_value(&shell().projects[0]).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_projects_repository_name_and_root_come_from_the_same_identity_as_its_key() {
    let env = EnvironmentId::new("env");
    let plain = project(&env, &shell_with(json!({"repositoryIdentity": null})));
    assert_eq!(
        (plain.repository_name, plain.repository_at_root),
        (None, false)
    );

    let identity = json!({
        "canonicalKey": "github.com/acme/widgets",
        "locator": {"source": "git-remote", "remoteName": "origin", "remoteUrl": "u"},
        "displayName": "Acme/Widgets",
        "rootPath": "/workspace/a",
    });
    let found = project(&env, &shell_with(json!({"repositoryIdentity": identity})));
    assert_eq!(found.repository_name.as_deref(), Some("Acme/Widgets"));
    assert!(
        found.repository_at_root,
        "/workspace/a is the repository top level"
    );

    // A sub-folder of the repository is not its root.
    let nested = json!({
        "canonicalKey": "github.com/acme/widgets",
        "locator": {"source": "git-remote", "remoteName": "origin", "remoteUrl": "u"},
        "rootPath": "/workspace",
    });
    let nested = project(&env, &shell_with(json!({"repositoryIdentity": nested})));
    assert!(!nested.repository_at_root);

    // A fork is named for its own origin, like its key.
    let fork = json!({
        "canonicalKey": "github.com/acme/widgets",
        "locator": {"source": "git-remote", "remoteName": "upstream", "remoteUrl": "u"},
        "displayName": "Acme/Widgets",
        "origin": {"canonicalKey": "github.com/me/widgets", "displayName": "me/widgets"},
    });
    let forked = project(&env, &shell_with(json!({"repositoryIdentity": fork})));
    assert_eq!(forked.repository_name.as_deref(), Some("me/widgets"));
    assert_eq!(
        forked.repository_key.as_deref(),
        Some("github.com/me/widgets")
    );
}

#[test]
fn a_projects_default_thread_env_mode_becomes_its_default_workspace() {
    let env = EnvironmentId::new("env");
    let of = |value: Value| project(&env, &shell_with(json!({"defaultThreadEnvMode": value})));
    assert_eq!(
        of(json!("worktree")).default_workspace,
        Some(DefaultWorkspace::Worktree)
    );
    assert_eq!(
        of(json!("local")).default_workspace,
        Some(DefaultWorkspace::Local)
    );
    assert_eq!(of(Value::Null).default_workspace, None);
}

#[test]
fn thread_shells_map_status_model_mode_and_pending_requests() {
    let shell = shell();
    let running = thread_shell(&shell.threads[0], false);
    assert_eq!(running.session, Some(SessionStatus::Running));
    assert!(!running.has_pending_approval);
    assert_eq!(running.status(), ThreadStatus::Running);
    assert_eq!(running.model.provider, ProviderKind::Codex);
    assert_eq!(running.model.model, "gpt-5.4");
    assert_eq!(running.runtime_mode, RuntimeMode::FullAccess);

    let delegated = thread_shell(&shell.threads[1], false);
    assert!(delegated.has_pending_approval);
    assert_eq!(delegated.status(), ThreadStatus::Waiting);
    assert_eq!(delegated.title, "Implement P1");
    assert_eq!(delegated.model.provider, ProviderKind::ClaudeAgent);
    assert_eq!(delegated.model.model, "claude-opus-5-5");
    assert_eq!(delegated.runtime_mode, RuntimeMode::ApprovalRequired);
    assert_eq!(delegated.branch.as_deref(), Some("t3/9d101190"));
    assert!(delegated.worktree_path.is_some());
}

#[test]
fn archived_threads_are_flagged() {
    let shell = shell();
    assert!(thread_shell(&shell.threads[0], true).archived);
    assert!(!thread_shell(&shell.threads[0], false).archived);
}

#[test]
fn shell_status_maps_to_session_status() {
    use wire::ShellThreadStatus as S;
    let cases = [
        (S::Idle, None),
        (S::Preparing, Some(SessionStatus::Starting)),
        (S::Starting, Some(SessionStatus::Starting)),
        (S::Running, Some(SessionStatus::Running)),
        (S::Completed, Some(SessionStatus::Ready)),
        (S::Interrupted, Some(SessionStatus::Interrupted)),
        (S::Failed, Some(SessionStatus::Error)),
        (S::Cancelled, Some(SessionStatus::Stopped)),
    ];
    for (status, expected) in cases {
        assert_eq!(session_status(status), expected, "{status:?}");
    }
}

#[test]
fn supervisor_states_map_to_connection_states() {
    use kiln_client::supervisor::ConnectionState as S;
    use std::time::Duration;
    assert_eq!(connection(&S::Offline), ConnectionState::Disconnected);
    assert_eq!(
        connection(&S::Connecting { attempt: 2 }),
        ConnectionState::Connecting
    );
    assert_eq!(connection(&S::Ready), ConnectionState::Connected);
    assert_eq!(
        connection(&S::Backoff {
            attempt: 1,
            retry_in: Duration::from_secs(1),
            error: "x".into()
        }),
        ConnectionState::Backoff
    );
    assert_eq!(
        connection(&S::AuthFailed { error: "no".into() }),
        ConnectionState::AuthFailed
    );
}

// ---- transcript --------------------------------------------------------------------------

fn kinds(items: &[TranscriptItem]) -> Vec<&'static str> {
    items
        .iter()
        .map(|i| match &i.kind {
            ItemKind::UserMessage { .. } => "user",
            ItemKind::AssistantMessage { .. } => "assistant",
            ItemKind::Reasoning { .. } => "reasoning",
            ItemKind::ToolCall { .. } => "tool",
            ItemKind::Approval { .. } => "approval",
            ItemKind::Question { .. } => "question",
            ItemKind::Plan { .. } => "plan",
            ItemKind::Error { .. } => "error",
            ItemKind::TurnChanges(_) => "changes",
            ItemKind::Notice { .. } => "notice",
            ItemKind::SecretRequest(_) => "secret",
            ItemKind::LinkRequest(_) => "link request",
            ItemKind::McpSignIn(_) => "mcp sign-in",
            ItemKind::ProposedPlan { .. } => "proposed plan",
            ItemKind::Task(_) => "task",
            ItemKind::Interrupted => "interrupted",
            ItemKind::HtmlRender(_) => "html render",
            ItemKind::Handoff { .. } => "handoff",
            ItemKind::Fork { .. } => "fork",
        })
        .collect()
}

#[test]
fn a_real_timeline_maps_messages_tools_and_reasoning_to_the_transcript() {
    let projection = &projections()[0];
    let items = transcript(projection);
    let visible: Vec<_> = projection
        .visible_turn_items
        .iter()
        .filter_map(|r| r.item.known())
        .collect();
    let reasoning = visible
        .iter()
        .filter(|i| matches!(i.body, wire::TurnItemBody::Reasoning(_)))
        .count();
    assert!(reasoning > 0, "the fixture has reasoning rows");
    for item in visible {
        if let wire::TurnItemBody::Reasoning(body) = &item.body
            && (!body.text.trim().is_empty() || body.streaming)
        {
            let mapped = items
                .iter()
                .find(|entry| entry.id.as_str() == item.id.as_str());
            assert!(matches!(
                mapped.map(|entry| &entry.kind),
                Some(ItemKind::Reasoning { text, streaming })
                    if text == &body.text && *streaming == body.streaming
            ));
        }
    }
    let k = kinds(&items);
    assert_eq!(k[0], "user");
    assert!(k.contains(&"assistant") && k.contains(&"tool"));
    // Timeline order is the projection's position order.
    assert!(items.windows(2).all(|w| w[0].created_at <= w[1].created_at));
}

#[test]
fn messages_are_keyed_by_message_id_so_the_composers_optimistic_item_is_replaced() {
    let projection = &projections()[0];
    let items = transcript(projection);
    let wire::TurnItemBody::UserMessage(user) =
        &projection.visible_turn_items[0].item.known().unwrap().body
    else {
        panic!("first row is the user message");
    };
    assert_eq!(items[0].id, ItemId::new(user.message_id.as_str()));
    assert_ne!(
        items[0].id.as_str(),
        projection.visible_turn_items[0].source_item_id.as_str()
    );
}

#[test]
fn commands_become_bash_tool_calls_with_output_and_failures_show_as_failed() {
    let failed = transcript(&projections()[1])
        .into_iter()
        .filter_map(|i| match i.kind {
            ItemKind::ToolCall {
                name,
                status: ToolStatus::Failed,
                detail,
                ..
            } => Some((name, detail)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(failed.len(), 1, "the fixture has one failed command");
    assert_eq!(failed[0].0, "Bash");
    assert!(failed[0].1.starts_with("$ "));

    let tools = transcript(&projections()[0])
        .into_iter()
        .filter(|i| matches!(&i.kind, ItemKind::ToolCall { name, .. } if name == "ToolSearch"))
        .count();
    assert!(tools > 0, "dynamic tools keep their tool name");
}

/// The real fixture with its timeline replaced by one hand-written row: a command item's base
/// fields with `body` laid over them.
fn projection_with_row(body: Value) -> wire::ThreadProjection {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    let mut item = serde_json::to_value(
        projections()[0]
            .turn_items
            .iter()
            .find_map(|i| {
                i.known()
                    .filter(|k| matches!(k.body, wire::TurnItemBody::CommandExecution(_)))
            })
            .unwrap(),
    )
    .unwrap();
    let object = item.as_object_mut().unwrap();
    for key in ["input", "output", "exitCode"] {
        object.remove(key);
    }
    object.insert("id".into(), json!("turn-item:row-1"));
    object.extend(body.as_object().unwrap().clone());
    value["visibleTurnItems"] = json!([{
        "position": 0, "visibility": "local",
        "sourceThreadId": item["threadId"], "sourceItemId": item["id"], "item": item,
    }]);
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_compaction_is_a_notice_with_t3s_label() {
    let notice = |body: Value| match &transcript(&projection_with_row(body))[..] {
        [
            TranscriptItem {
                kind: ItemKind::Notice { text, .. },
                ..
            },
        ] => text.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        notice(
            json!({"type": "compaction", "driver": "claudeAgent", "status": "completed",
            "beforeTokenCount": 39_299, "afterTokenCount": 10_686})
        ),
        "Context compacted 39.3K → 10.7K tokens"
    );
    assert_eq!(
        notice(json!({"type": "compaction", "driver": "claudeAgent", "status": "running"})),
        "Compacting context"
    );
    assert_eq!(
        notice(json!({"type": "compaction", "driver": null, "status": "completed"})),
        "Context compacted"
    );
    assert_eq!(
        notice(json!({"type": "compaction", "driver": null, "status": "failed"})),
        "Context compaction failed"
    );
}

/// A usage-limit failure carries its reset, so the row can say when to retry (T3's
/// `TimelineWorkEntryRow`); any other failure is a plain error.
#[test]
fn a_usage_limit_failure_is_a_usage_limit_row_with_its_reset() {
    let error = |class: &str| match &transcript(&projection_with_row(json!({
        "type": "error", "status": "failed", "title": "Usage limit reached",
        "failure": {"class": class, "message": "Claude API rate limit reached. Try again later.",
            "code": "api_error_429", "retryable": true, "resetAt": "2026-11-29T05:20:00.000Z"}
    })))[..]
    {
        [
            TranscriptItem {
                kind: ItemKind::Error { usage_limit, .. },
                ..
            },
        ] => *usage_limit,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        error("usage_limit"),
        Some(UsageLimitHit {
            reset_at: Some("2026-11-29T05:20:00Z".parse().unwrap())
        })
    );
    assert_eq!(error("provider_error"), None);
}

#[test]
fn a_handoff_names_the_models_it_went_between() {
    let handoff = |extra: Value| {
        let mut body = json!({
            "type": "handoff", "status": "completed", "contextHandoffId": "h",
            "fromProviderThreadIds": [], "toProviderThreadId": "pt",
            "fromProviderInstanceIds": ["codex"], "toProviderInstanceId": "claudeAgent",
            "strategy": "full_thread_summary"
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        match &transcript(&projection_with_row(body))[..] {
            [
                TranscriptItem {
                    kind:
                        ItemKind::Handoff {
                            endpoints, failed, ..
                        },
                    ..
                },
            ] => (endpoints.clone(), *failed),
            other => panic!("{other:?}"),
        }
    };
    let end = |instance: &str, model: Option<&str>| HandoffEndpoint {
        instance_id: instance.into(),
        model: model.map(str::to_owned),
    };
    assert_eq!(
        handoff(json!({
            "fromModelSelections": [{"instanceId": "codex", "model": "gpt-5.4"}],
            "toModel": "claude-opus-5-5"
        })),
        (
            Handoff {
                from: vec![end("codex", Some("gpt-5.4"))],
                to: end("claudeAgent", Some("claude-opus-5-5")),
            },
            false
        )
    );
    // Without recorded models, one no run of this thread used stays unnamed.
    let (endpoints, failed) = handoff(json!({"status": "failed"}));
    assert_eq!(endpoints.from, [end("codex", None)]);
    assert!(failed);
}

#[test]
fn a_notification_is_a_notice_with_its_summary() {
    let items = transcript(&projection_with_row(json!({
        "type": "notification", "status": "completed",
        "source": {"kind": "command"}, "outcome": "completed",
        "summary": "Background command \"Sleep 8 seconds\" completed",
    })));
    let [
        TranscriptItem {
            kind: ItemKind::Notice { text, tone, .. },
            ..
        },
    ] = &items[..]
    else {
        panic!("{items:?}")
    };
    assert_eq!(text, "Background command \"Sleep 8 seconds\" completed");
    assert_eq!(*tone, NoticeTone::Info);

    let failed = transcript(&projection_with_row(json!({
        "type": "notification", "status": "completed",
        "source": {"kind": "delegated_task", "taskIds": ["t1"]}, "outcome": "failed",
        "summary": "Delegated task \"Build\" failed",
    })));
    assert!(matches!(
        &failed[0].kind,
        ItemKind::Notice {
            tone: NoticeTone::Error,
            ..
        }
    ));
}

#[test]
fn a_send_to_user_call_reads_as_the_agents_own_message() {
    for tool in [
        "mcp__t3-code__send_to_user",
        "t3-code.send_to_user",
        "send_to_user",
    ] {
        let items = transcript(&projection_with_row(json!({
            "type": "dynamic_tool", "status": "completed", "toolName": tool,
            "input": {"message": "## Draft\n\nRead this first."},
            "output": {"sentMessage": "## Draft", "message": "Shown to the user. Don't repeat it."},
        })));
        let [
            TranscriptItem {
                kind:
                    ItemKind::AssistantMessage {
                        markdown,
                        streaming: false,
                    },
                ..
            },
        ] = &items[..]
        else {
            panic!("{tool}: {items:?}")
        };
        assert_eq!(markdown, "## Draft\n\nRead this first.");
    }
    // Another server's tool of the same name is just a tool.
    let other = transcript(&projection_with_row(json!({
        "type": "dynamic_tool", "status": "completed", "toolName": "mcp__slack__send_to_user",
        "input": {"message": "hi"},
    })));
    assert!(matches!(other[0].kind, ItemKind::ToolCall { .. }));
}

/// A completed `html_render` call is a page card, read from the item's output however it came:
/// as T3's own tests shape it (`session-logic.test.ts`: `{structuredContent: {htmlRender}}`), as
/// a T3 server projects it (the compact `{htmlRender}`), and as Kiln stores what Claude returned
/// (the result's JSON text).
#[test]
fn an_html_render_call_is_a_page_card() {
    let html_render =
        json!({"attachmentId": "render-thread-chart.html", "title": "Chart", "height": 420});
    let text = json!({"htmlRender": html_render, "message": "Shown."}).to_string();
    let outputs = [
        json!({"structuredContent": {"htmlRender": html_render}, "content": []}),
        json!({"htmlRender": html_render}),
        json!(text),
        json!({"content": [{"type": "text", "text": text}], "structuredContent": {"htmlRender": html_render}}),
    ];
    for output in outputs {
        let items = transcript(&projection_with_row(json!({
            "type": "dynamic_tool", "status": "completed", "toolName": "mcp__t3-code__html_render",
            "input": {"title": "Chart", "height": 420}, "output": output,
        })));
        let [
            TranscriptItem {
                kind: ItemKind::HtmlRender(reference),
                ..
            },
        ] = &items[..]
        else {
            panic!("{output}: {items:?}")
        };
        assert_eq!(
            reference,
            &kiln_html::HtmlRenderReference {
                attachment_id: "render-thread-chart.html".into(),
                title: "Chart".into(),
                height: 420,
                heights: None,
            }
        );
    }
    // Still running, or failed: a tool row as any other.
    for (status, output) in [
        ("running", json!(null)),
        (
            "completed",
            json!({"structuredContent": {"htmlRender": html_render}, "isError": true}),
        ),
    ] {
        let items = transcript(&projection_with_row(json!({
            "type": "dynamic_tool", "status": status, "toolName": "mcp__t3-code__html_render",
            "input": {"title": "Chart", "height": 420}, "output": output,
        })));
        assert!(
            matches!(items[0].kind, ItemKind::ToolCall { .. }),
            "{status}"
        );
    }
}

#[test]
fn a_secret_request_is_a_card_that_holds_no_value() {
    let items = transcript(&projection_with_row(json!({
        "type": "secret_request", "status": "waiting",
        "label": "Login", "reason": "To sign in", "url": "https://example.com/token",
        "delivery": "file", "secretStatus": "pending",
        "fields": [{"name": "email", "label": "Email", "secret": false},
                   {"name": "password", "label": "Password", "placeholder": "••••"}],
    })));
    let [
        TranscriptItem {
            kind: ItemKind::SecretRequest(card),
            ..
        },
    ] = &items[..]
    else {
        panic!("{items:?}")
    };
    assert_eq!(
        *card,
        SecretCard {
            turn_item_id: "turn-item:row-1".into(),
            label: "Login".into(),
            reason: "To sign in".into(),
            url: Some("https://example.com/token".into()),
            to_file: true,
            fields: vec![
                SecretCardField {
                    name: Some("email".into()),
                    label: "Email".into(),
                    placeholder: None,
                    secret: false,
                },
                SecretCardField {
                    name: Some("password".into()),
                    label: "Password".into(),
                    placeholder: Some("••••".into()),
                    secret: true,
                },
            ],
            status: SecretCardStatus::Pending,
        }
    );
    // A card without fields asks for one secret value, labelled by the card.
    let single = transcript(&projection_with_row(json!({
        "type": "secret_request", "status": "completed",
        "label": "API key", "reason": "r", "placeholder": "sk-…", "secretStatus": "saved",
    })));
    let ItemKind::SecretRequest(card) = &single[0].kind else {
        panic!()
    };
    assert_eq!(card.status, SecretCardStatus::Saved);
    assert_eq!(
        card.fields,
        [SecretCardField {
            name: None,
            label: "API key".into(),
            placeholder: Some("sk-…".into()),
            secret: true
        }]
    );
}

#[test]
fn answering_a_secret_card_calls_secrets_answer_request() {
    let save = secret_answer_payload(
        "thread-1",
        "card-1",
        &SecretAnswer::Save(vec![(None, "tok".into())]),
    );
    assert_eq!(
        save,
        json!({"threadId": "thread-1", "turnItemId": "card-1",
               "answer": {"type": "save", "secret": "tok"}})
    );
    let fields = secret_answer_payload(
        "thread-1",
        "card-1",
        &SecretAnswer::Save(vec![
            (Some("email".into()), "a@b.c".into()),
            (Some("password".into()), "pw".into()),
        ]),
    );
    assert_eq!(
        fields["answer"],
        json!({"type": "save", "values": {"email": "a@b.c", "password": "pw"}})
    );
    assert_eq!(
        secret_answer_payload("t", "c", &SecretAnswer::Decline)["answer"],
        json!({"type": "decline"})
    );
}

/// A projection with one approval row, built from the real fixture plus a hand-written
/// `approval_request` item (the fixtures have none) and its runtime request.
fn approval_projection(request_status: &str, decision: Option<&str>) -> wire::ThreadProjection {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    value["visibleTurnItems"] = json!([]);
    let mut item = serde_json::to_value(
        projections()[0]
            .turn_items
            .iter()
            .find_map(|i| {
                i.known()
                    .filter(|k| matches!(k.body, wire::TurnItemBody::CommandExecution(_)))
            })
            .unwrap(),
    )
    .unwrap();
    let object = item.as_object_mut().unwrap();
    for key in ["input", "output", "exitCode"] {
        object.remove(key);
    }
    object.extend([
        ("id".to_owned(), json!("turn-item:runtime-request:req-1")),
        ("type".to_owned(), json!("approval_request")),
        ("status".to_owned(), json!("waiting")),
        ("requestId".to_owned(), json!("req-1")),
        ("requestKind".to_owned(), json!("command")),
        ("prompt".to_owned(), json!("Run `cargo test`?")),
        ("reason".to_owned(), json!("It touches the network")),
    ]);
    value["visibleTurnItems"] = json!([{
        "position": 0, "visibility": "local",
        "sourceThreadId": item["threadId"], "sourceItemId": item["id"], "item": item,
    }]);
    let mut request = serde_json::to_value(wire::RuntimeRequest {
        id: "req-1".into(),
        node_id: "node-1".into(),
        provider_turn_id: None,
        native_request_ref: None,
        kind: wire::RuntimeRequestKind::Command,
        status: wire::RuntimeRequestStatus::Pending,
        response_capability: wire::ResponseCapability::Message,
        created_at: "2026-11-28T20:37:23.185Z".parse().unwrap(),
        resolved_at: None,
        decision: None,
        feedback: None,
        answers: None,
    })
    .unwrap();
    request["status"] = json!(request_status);
    if let Some(decision) = decision {
        request["decision"] = json!(decision);
    }
    value["runtimeRequests"] = json!([request]);
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_pending_runtime_request_is_a_pending_approval() {
    let items = transcript(&approval_projection("pending", None));
    let [item] = items.as_slice() else {
        panic!("{items:?}")
    };
    let ItemKind::Approval {
        request_id,
        summary,
        detail,
        state,
        ..
    } = &item.kind
    else {
        panic!("{item:?}")
    };
    assert_eq!(request_id, &RequestId::new("req-1"));
    assert_eq!(summary, "Run `cargo test`?");
    assert_eq!(detail, "It touches the network");
    assert_eq!(*state, ApprovalState::Pending);
}

#[test]
fn an_mcp_approval_keeps_the_app_name_and_offered_choices() {
    let mut value = serde_json::to_value(approval_projection("pending", None)).unwrap();
    let item = &mut value["visibleTurnItems"][0]["item"];
    item["requestKind"] = json!("mcp-elicitation");
    item["appName"] = json!("Google Chrome");
    item["options"] = json!([
        {"decision": "cancel", "label": "Cancel"},
        {"decision": "decline", "label": "Decline"},
        {"decision": "acceptAlways", "label": "Always allow"},
        {"decision": "accept", "label": "Approve"}
    ]);
    value["runtimeRequests"][0]["kind"] = json!("mcp-elicitation");
    let projection = serde_json::from_value(value).unwrap();
    let transcript = transcript(&projection);
    let ItemKind::Approval {
        app_name, options, ..
    } = &transcript[0].kind
    else {
        panic!("no approval item: {transcript:?}");
    };
    assert_eq!(app_name.as_deref(), Some("Google Chrome"));
    assert_eq!(
        options
            .iter()
            .map(|option| option.label.as_str())
            .collect::<Vec<_>>(),
        ["Cancel", "Decline", "Always allow", "Approve"]
    );
    for (option, decision) in options
        .iter()
        .zip(["cancel", "decline", "acceptAlways", "accept"])
    {
        let response = dispatch_command(
            &Command::RespondToApproval {
                thread_id: ThreadId::new("thread"),
                request_id: RequestId::new("req-1"),
                decision: option.decision,
            },
            &ThreadFacts::default(),
        )
        .unwrap();
        assert_eq!(as_json(&response)["decision"], decision);
    }
}

#[test]
fn a_resolved_runtime_request_shows_its_decision() {
    let state = |status, decision| match &transcript(&approval_projection(status, decision))[0].kind
    {
        ItemKind::Approval { state, .. } => *state,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        state("resolved", Some("accept")),
        ApprovalState::Resolved(ApprovalDecision::Approve)
    );
    assert_eq!(
        state("resolved", Some("acceptForSession")),
        ApprovalState::Resolved(ApprovalDecision::Approve)
    );
    assert_eq!(
        state("resolved", Some("decline")),
        ApprovalState::Resolved(ApprovalDecision::Deny)
    );
    assert_eq!(
        state("cancelled", None),
        ApprovalState::Resolved(ApprovalDecision::Deny)
    );
    // Answered in a CLI, which does not say how.
    assert_eq!(state("resolved", None), ApprovalState::Answered);
}

#[test]
fn a_request_that_takes_no_answer_from_here_keeps_the_reason() {
    let mut value = serde_json::to_value(approval_projection("pending", None)).unwrap();
    value["runtimeRequests"][0]["responseCapability"] =
        json!({"type": "not_resumable", "reason": "Answer it there."});
    let items = transcript(&serde_json::from_value(value).unwrap());
    let ItemKind::Approval {
        unanswerable,
        state,
        ..
    } = &items[0].kind
    else {
        panic!("{items:?}")
    };
    assert_eq!(*state, ApprovalState::Pending);
    assert_eq!(unanswerable.as_deref(), Some("Answer it there."));
}

#[test]
fn a_request_tells_whether_a_subagent_asks() {
    let asked_under = |parent: &str| {
        let mut value = serde_json::to_value(approval_projection("pending", None)).unwrap();
        let thread = value["thread"]["id"].clone();
        value["nodes"] = json!([{
            "id": "node-1", "threadId": thread, "runId": null, "parentNodeId": parent,
            "rootNodeId": "root", "kind": "approval_request", "status": "waiting",
            "countsForRun": false, "providerThreadId": null, "providerTurnId": null,
            "nativeItemRef": null, "runtimeRequestId": "req-1", "checkpointScopeId": null,
            "startedAt": null, "completedAt": null,
        }]);
        value["subagents"] = json!([{
            "id": "helper", "threadId": thread, "runId": null, "parentNodeId": "root",
            "origin": "provider_native", "createdBy": "agent", "driver": "claudeAgent",
            "providerInstanceId": "claudeAgent", "providerThreadId": null, "childThreadId": null,
            "nativeTaskRef": null, "prompt": "", "title": null, "model": null,
            "status": "running", "result": null, "startedAt": null, "completedAt": null,
            "updatedAt": "2026-11-28T20:37:23.185Z",
        }]);
        let items = transcript(&serde_json::from_value(value).unwrap());
        match &items[0].kind {
            ItemKind::Approval { by_subagent, .. } => *by_subagent,
            other => panic!("{other:?}"),
        }
    };
    assert!(asked_under("helper"));
    assert!(!asked_under("root"));
}

// ---- commands ----------------------------------------------------------------------------

fn codex(model: &str) -> ModelSelection {
    ModelSelection::new(ProviderKind::Codex, model)
}

fn as_json(command: &wire::Command) -> Value {
    serde_json::to_value(command).unwrap()
}

#[test]
fn sending_a_message_dispatches_message_dispatch_with_the_composers_model() {
    let command = Command::SendMessage {
        thread_id: ThreadId::new("t1"),
        message_id: ItemId::new("m1"),
        text: "Fix the build".into(),
        model: codex("gpt-5.4"),
        runtime_mode: RuntimeMode::FullAccess,
        attachments: Vec::new(),
        mode: SendMode::Start,
        context: None,
    };
    let wire = dispatch_command(
        &command,
        &ThreadFacts {
            untitled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let json = as_json(&wire);
    assert_eq!(json["type"], "message.dispatch");
    assert_eq!(json["threadId"], "t1");
    assert_eq!(json["messageId"], "m1");
    assert_eq!(json["text"], "Fix the build");
    assert_eq!(json["createdBy"], "user");
    assert_eq!(json["titleSeed"], "Fix the build");
    assert_eq!(
        json["modelSelection"],
        json!({"instanceId": "codex", "model": "gpt-5.4"})
    );
    assert_eq!(json["dispatchMode"], json!({"type": "start_immediately"}));
    assert_eq!(json["deliveryIntent"], "auto");
    assert_eq!(json["attachments"], json!([]));
    // Same shape as a real message.dispatch from the fixtures: decodes back as one.
    let decoded: wire::Command = serde_json::from_value(json).unwrap();
    assert_eq!(decoded.command_type(), "message.dispatch");

    let titled = dispatch_command(&command, &ThreadFacts::default()).unwrap();
    assert!(as_json(&titled).get("titleSeed").is_none());
}

#[test]
fn an_unchanged_model_keeps_the_servers_selection_and_its_options() {
    let current: wire::ModelSelection = serde_json::from_value(json!({
        "instanceId": "claudeAgent", "model": "claude-opus-5-5",
        "options": [{"id": "fastMode", "value": false}]
    }))
    .unwrap();
    let same = ModelSelection {
        options: vec![("fastMode".into(), OptionValue::Flag(false))],
        ..ModelSelection::new(ProviderKind::ClaudeAgent, "claude-opus-5-5")
    };
    assert_eq!(wire_model_selection(&same, Some(&current)), current);
    let other = ModelSelection::new(ProviderKind::ClaudeAgent, "claude-haiku-5-5");
    let picked = wire_model_selection(&other, Some(&current));
    assert_eq!(picked.instance_id.as_str(), "claudeAgent");
    assert_eq!(picked.model, "claude-haiku-5-5");
    assert_eq!(picked.options, None);
}

#[test]
fn stop_interrupts_the_active_run_and_does_nothing_without_one() {
    let command = Command::Stop {
        thread_id: ThreadId::new("t1"),
    };
    assert!(dispatch_command(&command, &ThreadFacts::default()).is_none());
    let facts = ThreadFacts {
        active_run_id: Some("run-1".into()),
        ..Default::default()
    };
    let json = as_json(&dispatch_command(&command, &facts).unwrap());
    assert_eq!(json["type"], "run.interrupt");
    assert_eq!(json["threadId"], "t1");
    assert_eq!(json["runId"], "run-1");
}

#[test]
fn approval_responses_become_runtime_request_respond() {
    let respond = |decision| {
        as_json(
            &dispatch_command(
                &Command::RespondToApproval {
                    thread_id: ThreadId::new("t1"),
                    request_id: RequestId::new("req-1"),
                    decision,
                },
                &ThreadFacts::default(),
            )
            .unwrap(),
        )
    };
    let approve = respond(ApprovalDecision::Approve);
    assert_eq!(approve["type"], "runtime-request.respond");
    assert_eq!(approve["requestId"], "req-1");
    assert_eq!(approve["decision"], "accept");
    assert_eq!(respond(ApprovalDecision::Deny)["decision"], "decline");
}

fn launch(workspace: WorkspacePlan) -> Command {
    Command::LaunchThread {
        thread_id: ThreadId::new("t9"),
        message_id: ItemId::new("m9"),
        environment_id: EnvironmentId::new("e1"),
        target: LaunchTarget::Project(ProjectId::new("p1")),
        text: "fix the sidebar\nplease".into(),
        model: codex("gpt-5.4"),
        runtime_mode: RuntimeMode::ApprovalRequired,
        workspace,
        attachments: Vec::new(),
        surface: Surface::Chat,
    }
}

#[test]
fn a_drafts_first_send_becomes_launch_thread_input_like_the_web_clients() {
    let input = launch_input(
        &launch(WorkspacePlan::Root {
            branch: Some("main".into()),
        }),
        &ProjectId::new("p1"),
        &[],
    )
    .unwrap();
    assert_eq!(input["threadId"], "t9");
    assert_eq!(input["projectId"], "p1");
    assert_eq!(input["title"], "fix the sidebar");
    assert_eq!(input["generateTitle"], true);
    assert_eq!(input["runtimeMode"], "approval-required");
    assert_eq!(input["interactionMode"], "default");
    assert_eq!(input["creationSource"], "web");
    assert_eq!(input["modelSelection"]["model"], "gpt-5.4");
    assert_eq!(
        input["initialMessage"],
        json!({"messageId": "m9", "text": "fix the sidebar\nplease", "attachments": []})
    );
    assert_eq!(
        input["workspaceStrategy"],
        json!({"type": "root", "branch": "main"})
    );
    assert!(input["commandId"].as_str().is_some_and(|id| !id.is_empty()));
}

#[test]
fn the_workspace_choices_map_to_the_three_launch_strategies() {
    let strategy = |plan| {
        launch_input(&launch(plan), &ProjectId::new("p1"), &[]).unwrap()["workspaceStrategy"]
            .clone()
    };
    assert_eq!(
        strategy(WorkspacePlan::Root { branch: None }),
        json!({"type": "root"})
    );
    assert_eq!(
        strategy(WorkspacePlan::ExistingWorktree {
            worktree_path: "/wt/a".into(),
            branch: Some("t3/a".into())
        }),
        json!({"type": "existing_worktree", "worktreePath": "/wt/a", "branch": "t3/a"})
    );
    // `startFromOrigin` is sent only when it is on, as the web client does.
    assert_eq!(
        strategy(WorkspacePlan::Worktree {
            base_ref: "main".into(),
            branch: None,
            start_from_origin: true
        }),
        json!({"type": "worktree", "baseRef": "main", "startFromOrigin": true})
    );
    assert_eq!(
        strategy(WorkspacePlan::Worktree {
            base_ref: "main".into(),
            branch: Some("fix/NT1".into()),
            start_from_origin: false
        }),
        json!({"type": "worktree", "baseRef": "main", "branch": "fix/NT1"})
    );
}

#[test]
fn a_terminal_threads_first_send_becomes_kilns_own_launch_input() {
    let mut command = launch(WorkspacePlan::Worktree {
        base_ref: "main".into(),
        branch: None,
        start_from_origin: false,
    });
    let input = |command: &Command| {
        serde_json::to_value(terminal_launch_input(command, &ProjectId::new("p1")).unwrap())
            .unwrap()
    };
    let sent = input(&command);
    assert_eq!(sent["threadId"], "t9");
    assert_eq!(sent["title"], "fix the sidebar");
    assert_eq!(sent["initialMessage"], "fix the sidebar\nplease");
    assert_eq!(sent["runtimeMode"], "approval-required");
    assert_eq!(
        sent["workspaceStrategy"],
        json!({"type": "worktree", "baseRef": "main"})
    );

    // The first message is optional.
    if let Command::LaunchThread { text, .. } = &mut command {
        text.clear();
    }
    assert_eq!(input(&command).get("initialMessage"), None);
}

#[test]
fn a_servers_terminal_threads_are_read_from_its_capabilities() {
    let support = |capabilities: serde_json::Value| {
        terminal_threads(&serde_json::from_value(capabilities).unwrap())
    };
    let kiln = support(json!({"kilnTerminalThreads": {"drivers": ["claudeAgent"]}}));
    assert_eq!(kiln.unwrap().drivers, ["claudeAgent"]);
    // A real T3 server, and an older Kiln.
    assert_eq!(support(json!({"repositoryIdentity": true})), None);
    assert_eq!(support(json!({"kilnTerminalThreads": true})), None);
}

#[test]
fn a_launch_goes_into_the_project_the_server_named_when_there_is_no_project() {
    let mut command = launch(WorkspacePlan::Root { branch: None });
    if let Command::LaunchThread { target, .. } = &mut command {
        *target = LaunchTarget::NoProject;
    }
    let input = launch_input(&command, &ProjectId::new("scratch-1"), &[]).unwrap();
    assert_eq!(input["projectId"], "scratch-1");
}

#[test]
fn vcs_list_refs_results_become_the_pickers_refs() {
    let result = json!({
        "refs": [
            {"name": "main", "isRemote": false, "current": true, "isDefault": true, "worktreePath": null},
            {"name": "origin/main", "isRemote": true, "current": false, "isDefault": false, "remoteName": "origin"},
            {"isRemote": false}
        ],
        "isRepo": true, "hasPrimaryRemote": true, "nextCursor": null, "totalCount": 2
    });
    let list = ref_list(&result);
    assert!(list.is_repo && list.has_primary_remote);
    let names: Vec<_> = list
        .refs
        .iter()
        .map(|r| (r.name.as_str(), r.is_remote, r.current, r.is_default))
        .collect();
    assert_eq!(
        names,
        [
            ("main", false, true, true),
            ("origin/main", true, false, false)
        ]
    );
    // A folder that is not a repository.
    let list = ref_list(&json!({"refs": [], "isRepo": false, "hasPrimaryRemote": false}));
    assert!(!list.is_repo && list.refs.is_empty());
    assert_eq!(
        list_refs_input("/p", "", 0),
        json!({"cwd": "/p", "limit": 100})
    );
    assert_eq!(
        list_refs_input("/p", "feat", 100),
        json!({"cwd": "/p", "limit": 100, "query": "feat", "cursor": 100})
    );
    let paged = ref_list(&json!({
        "refs": [{"name": "a", "isRemote": false}], "isRepo": true, "hasPrimaryRemote": true,
        "nextCursor": 1, "totalCount": 250
    }));
    assert_eq!((paged.next_cursor, paged.total_count), (Some(1), 250));
}

#[test]
fn environment_management_needs_no_dispatch() {
    let remove = Command::RemoveEnvironment {
        environment_id: EnvironmentId::new("e"),
    };
    assert!(dispatch_command(&remove, &ThreadFacts::default()).is_none());
}

#[test]
fn a_changed_composer_mode_is_applied_before_the_message() {
    let send = Command::SendMessage {
        thread_id: ThreadId::new("t1"),
        message_id: ItemId::new("m1"),
        text: "go".into(),
        model: codex("gpt-5.4"),
        runtime_mode: RuntimeMode::ApprovalRequired,
        attachments: Vec::new(),
        mode: SendMode::Start,
        context: None,
    };
    let facts = |mode| ThreadFacts {
        runtime_mode: mode,
        ..Default::default()
    };
    assert!(
        runtime_mode_update(&send, &facts(Some(wire::RuntimeMode::ApprovalRequired))).is_none()
    );
    assert!(runtime_mode_update(&send, &facts(None)).is_none());
    let json =
        as_json(&runtime_mode_update(&send, &facts(Some(wire::RuntimeMode::FullAccess))).unwrap());
    assert_eq!(json["type"], "thread.runtime-mode.set");
    assert_eq!(json["runtimeMode"], "approval-required");
}

#[test]
fn chosen_options_go_out_as_selections_and_come_back_from_either_wire_shape() {
    let choice = ModelSelection {
        options: vec![
            ("effort".into(), OptionValue::Choice("high".into())),
            ("fastMode".into(), OptionValue::Flag(true)),
        ],
        ..codex("gpt-5.5")
    };
    let wire = wire_model_selection(&choice, None);
    assert_eq!(
        serde_json::to_value(&wire).unwrap(),
        json!({"instanceId": "codex", "model": "gpt-5.5", "options": [
            {"id": "effort", "value": "high"}, {"id": "fastMode", "value": true}]})
    );
    assert_eq!(model_selection(&wire), choice);
    // Legacy object form, as older servers store it.
    let legacy: wire::ModelSelection = serde_json::from_value(
        json!({"instanceId": "codex", "model": "gpt-5.5", "options": {"effort": "high", "fastMode": true}}),
    )
    .unwrap();
    assert_eq!(model_selection(&legacy), choice);
}

/// Like [`approval_projection`], for a `user_input_request` item with two questions.
fn question_projection(request_status: &str, answers: Option<Value>) -> wire::ThreadProjection {
    let mut value = serde_json::to_value(approval_projection("pending", None)).unwrap();
    let item = &mut value["visibleTurnItems"][0]["item"];
    item["type"] = json!("user_input_request");
    item["requestId"] = json!("req-1");
    let object = item.as_object_mut().unwrap();
    object.remove("requestKind");
    object.remove("prompt");
    object.remove("reason");
    object.insert(
        "questions".into(),
        json!([
            {"id": "db", "header": "Database", "question": "Which database?",
             "options": [{"label": "Postgres", "description": "Server", "value": "pg"},
                         {"label": "SQLite", "description": "Embedded"}]},
            {"id": "extras", "header": "Extras", "question": "Anything else?",
             "options": [{"label": "Tests", "description": ""}],
             "multiSelect": true, "allowCustomAnswer": false, "required": false}
        ]),
    );
    value["runtimeRequests"][0]["kind"] = json!("user_input");
    value["runtimeRequests"][0]["status"] = json!(request_status);
    if let Some(answers) = answers {
        value["runtimeRequests"][0]["answers"] = answers;
    }
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_pending_user_input_request_is_a_question_with_its_options() {
    let items = transcript(&question_projection("pending", None));
    let [item] = items.as_slice() else {
        panic!("{items:?}")
    };
    let ItemKind::Question {
        request_id,
        questions,
        state,
        answers,
        by_message,
        unanswerable: None,
        by_subagent: false,
    } = &item.kind
    else {
        panic!("{item:?}")
    };
    assert_eq!(request_id, &RequestId::new("req-1"));
    assert_eq!(*state, QuestionState::Pending);
    // The projection's request is answered by message.
    assert!(*by_message);
    assert!(answers.is_empty());
    assert_eq!(questions.len(), 2);
    assert_eq!(questions[0].options[0].value.as_deref(), Some("pg"));
    assert_eq!(questions[0].options[1].value, None);
    assert!(!questions[0].multi_select);
    assert!(questions[1].multi_select);
    assert_eq!(questions[1].allow_custom_answer, Some(false));
    assert_eq!(questions[1].required, Some(false));
    assert!(item.is_awaiting_user());
}

#[test]
fn a_resolved_question_shows_the_answers_by_header_and_a_cancelled_one_is_dismissed() {
    let answered = transcript(&question_projection(
        "resolved",
        Some(json!({"db": "pg", "extras": ["Tests"]})),
    ));
    let ItemKind::Question { state, answers, .. } = &answered[0].kind else {
        panic!()
    };
    assert_eq!(*state, QuestionState::Answered);
    assert_eq!(
        answers,
        &vec![
            ("Database".to_owned(), "pg".to_owned()),
            ("Extras".to_owned(), "Tests".to_owned())
        ]
    );
    assert!(!answered[0].is_awaiting_user());
    let ItemKind::Question { state, .. } =
        &transcript(&question_projection("cancelled", None))[0].kind
    else {
        panic!()
    };
    assert_eq!(*state, QuestionState::Dismissed);
}

#[test]
fn answering_dispatches_runtime_request_respond_with_the_answers_map_and_dismissing_the_dismiss_command()
 {
    use crate::model::question::Answer;
    let respond = Command::RespondToQuestion {
        thread_id: ThreadId::new("t1"),
        request_id: RequestId::new("req-1"),
        answers: vec![
            ("db".into(), Answer::Single("pg".into())),
            ("extras".into(), Answer::Multi(vec!["Tests".into()])),
        ],
    };
    let json = as_json(&dispatch_command(&respond, &ThreadFacts::default()).unwrap());
    assert_eq!(json["type"], "runtime-request.respond");
    assert_eq!(json["requestId"], "req-1");
    assert_eq!(json["answers"], json!({"db": "pg", "extras": ["Tests"]}));
    assert!(json.get("decision").is_none());
    let decoded: wire::Command = serde_json::from_value(json).unwrap();
    assert_eq!(decoded.command_type(), "runtime-request.respond");

    let dismiss = Command::DismissQuestion {
        thread_id: ThreadId::new("t1"),
        request_id: RequestId::new("req-1"),
    };
    let json = as_json(&dispatch_command(&dismiss, &ThreadFacts::default()).unwrap());
    assert_eq!(json["type"], "thread.user-input.dismiss");
    assert_eq!(json["requestId"], "req-1");
}

#[test]
fn diffs_are_fetched_with_the_servers_turn_count_ranges() {
    let t = ThreadId::new("t1");
    assert_eq!(
        diff_rpc(&t, DiffRequest::Full { to: 4 }),
        (
            "orchestration.getFullThreadDiff",
            json!({"threadId": "t1", "toTurnCount": 4})
        )
    );
    assert_eq!(
        diff_rpc(&t, DiffRequest::Turn { n: 3 }),
        (
            "orchestration.getTurnDiff",
            json!({"threadId": "t1", "fromTurnCount": 2, "toTurnCount": 3})
        )
    );
}

#[test]
fn the_diff_text_joins_the_thread_diff_and_prefixes_repository_paths() {
    let patch = "diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n";
    assert_eq!(diff_text(&json!({"diff": patch})), patch);
    let both = diff_text(&json!({
        "diff": patch,
        "repositories": [{"name": "api", "repositoryPath": "/w/api", "relativePath": "../api", "diff": patch}]
    }));
    let parsed = crate::model::diff::parse(&both);
    let paths: Vec<_> = parsed.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["x.rs", "../api/x.rs"]);
    // An empty thread diff with only repositories works too.
    let only = diff_text(
        &json!({"diff": "", "repositories": [{"name": "api", "repositoryPath": "/w/api", "relativePath": "api", "diff": patch}]}),
    );
    assert!(only.starts_with("diff --git a/api/x.rs b/api/x.rs"));
}

/// A real T3 server's projections of one worktree thread: two turns, a revert to turn 1 with its
/// files, then a third turn (`docs/reference/fixtures/ws/oracle/checkpoints.json`).
fn oracle(key: &str) -> wire::ThreadProjection {
    let path = format!(
        "{}/../../docs/reference/fixtures/ws/oracle/checkpoints.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let all: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    serde_json::from_value(all[key].clone()).unwrap()
}

#[test]
fn turns_are_the_ready_checkpoints_and_skip_what_a_rewind_made_stale() {
    assert_eq!(turns(&oracle("afterTurn2")), [1, 2]);
    // The rewound turn's checkpoint is stale: only turn 1 has a diff.
    assert_eq!(turns(&oracle("afterRollback")), [1]);
    // Turn counts are run ordinals, so the next turn is 3 and there is a gap.
    assert_eq!(turns(&oracle("afterTurn3")), [1, 3]);

    let mut value = serde_json::to_value(oracle("afterTurn2")).unwrap();
    for c in value["checkpoints"].as_array_mut().unwrap() {
        c["status"] = json!("missing");
    }
    assert!(turns(&serde_json::from_value(value).unwrap()).is_empty());
}

#[test]
fn each_user_message_rewinds_to_the_turn_before_it() {
    let projection = oracle("afterTurn2");
    let found = checkpoints(&projection);
    let mut points: Vec<_> = found.reverts.iter().collect();
    points.sort_by_key(|(_, point)| point.turn);
    let turns: Vec<_> = points
        .iter()
        .map(|(_, p)| (p.turn, p.files_restorable))
        .collect();
    // The first message goes back to the thread's start (the baseline), the second to turn 1.
    assert_eq!(turns, [(0, true), (1, true)]);
    let first_message = projection
        .visible_turn_items
        .iter()
        .filter_map(|row| row.item.known())
        .find_map(|item| match &item.body {
            wire::TurnItemBody::UserMessage(m) => Some(ItemId::new(m.message_id.as_str())),
            _ => None,
        })
        .unwrap();
    let point = &found.reverts[&first_message];
    assert!(
        point.checkpoint_id.ends_with(":name:0"),
        "{}",
        point.checkpoint_id
    );
    assert!(point.scope_id.starts_with("checkpoint-scope:thread:"));
}

#[test]
fn a_rewound_thread_offers_only_what_is_still_in_the_transcript() {
    // Turn 2 is rolled back: its message and diff are gone, the first turn's remain.
    let rewound = checkpoints(&oracle("afterRollback"));
    assert_eq!(rewound.reverts.len(), 1);
    assert_eq!(rewound.reverts.values().next().unwrap().turn, 0);
    // After a new turn (ordinal 3) its message rewinds to turn 1, the last kept one.
    let continued = checkpoints(&oracle("afterTurn3"));
    let mut rewinds: Vec<_> = continued.reverts.values().map(|p| p.turn).collect();
    rewinds.sort_unstable();
    assert_eq!(rewinds, [0, 1]);
}

#[test]
fn a_running_turns_message_has_no_rewind_point() {
    let mut value = serde_json::to_value(oracle("afterTurn2")).unwrap();
    value["runs"][1]["status"] = json!("running");
    let found = checkpoints(&serde_json::from_value(value).unwrap());
    assert_eq!(found.reverts.len(), 1, "only the finished first turn");
}

#[test]
fn a_turns_checkpoint_item_becomes_its_changed_files() {
    let items = transcript(&oracle("afterTurn2"));
    let changes: Vec<&TurnChanges> = items
        .iter()
        .filter_map(|i| match &i.kind {
            ItemKind::TurnChanges(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].turn, 1);
    assert_eq!(changes[0].files[0].path, "one.txt");
    assert_eq!(
        (
            changes[0].total_files,
            changes[0].additions,
            changes[0].deletions
        ),
        (1, 1, 0)
    );
    assert_eq!(changes[1].turn, 2);
    assert_eq!(changes[1].files[0].path, "two.txt");

    // Rolled-back runs leave the transcript with their changes.
    let after: Vec<_> = transcript(&oracle("afterRollback"))
        .into_iter()
        .filter_map(|i| match i.kind {
            ItemKind::TurnChanges(c) => Some(c.turn),
            _ => None,
        })
        .collect();
    assert_eq!(after, [1]);
    let continued: Vec<_> = transcript(&oracle("afterTurn3"))
        .into_iter()
        .filter_map(|i| match i.kind {
            ItemKind::TurnChanges(c) => Some(c.turn),
            _ => None,
        })
        .collect();
    assert_eq!(continued, [1, 3]);
}

#[test]
fn a_failed_rewind_is_reported_only_for_the_current_request() {
    let mut value = serde_json::to_value(oracle("afterTurn2")).unwrap();
    assert_eq!(
        rollback_failure(&serde_json::from_value(value.clone()).unwrap()),
        None
    );
    value["thread"]["rollbackRequestId"] = json!("rb-1");
    value["thread"]["rollbackFailure"] = json!({"requestId": "rb-1", "message": "No snapshot."});
    assert_eq!(
        rollback_failure(&serde_json::from_value(value.clone()).unwrap()).as_deref(),
        Some("No snapshot.")
    );
    // A failure of an older request is not this one's.
    value["thread"]["rollbackRequestId"] = json!("rb-2");
    assert_eq!(
        rollback_failure(&serde_json::from_value(value).unwrap()),
        None
    );
}

#[test]
fn only_completed_runs_have_a_turn_diff() {
    let mut value = serde_json::to_value(oracle("afterTurn2")).unwrap();
    value["runs"][1]["status"] = json!("interrupted");
    assert_eq!(turns(&serde_json::from_value(value).unwrap()), [1]);
}

#[test]
fn reverting_dispatches_checkpoint_rollback_with_the_files_choice() {
    let command = Command::RevertToTurn {
        thread_id: ThreadId::new("t1"),
        checkpoint_id: "checkpoint:x:name:1".into(),
        scope_id: "checkpoint-scope:x".into(),
        restore_files: true,
    };
    let json = as_json(&dispatch_command(&command, &ThreadFacts::default()).unwrap());
    assert_eq!(json["type"], "checkpoint.rollback");
    assert_eq!(json["threadId"], "t1");
    assert_eq!(json["checkpointId"], "checkpoint:x:name:1");
    assert_eq!(json["scopeId"], "checkpoint-scope:x");
    assert_eq!(json["restoreFiles"], true);
}

#[test]
fn a_server_without_the_diff_rpcs_gives_a_plain_message() {
    use kiln_client::environment::MutationError;
    assert_eq!(
        diff_error(&MutationError::Defect(json!("unknown method"))),
        "This server doesn't support diffs yet."
    );
    assert_eq!(
        diff_error(&MutationError::Rejected {
            message: "checkpoint missing".into(),
            error: json!({})
        }),
        "checkpoint missing"
    );
}

#[test]
fn a_link_url_or_a_host_and_code_become_the_peer_link_payload() {
    // The code rides in the link's fragment; the server gets its origin.
    assert_eq!(
        peer_link_request(
            "http://100.64.0.5:3774/pair#token=ABCD-EFGH",
            None,
            LinkAccess::Auto
        )
        .unwrap(),
        json!({"url": "http://100.64.0.5:3774", "pairingCode": "ABCD-EFGH", "access": "auto"})
    );
    assert_eq!(
        peer_link_request("100.64.0.5:3774", Some(" abcd-efgh "), LinkAccess::ReadOnly).unwrap(),
        json!({"url": "http://100.64.0.5:3774", "pairingCode": "abcd-efgh", "access": "read-only"})
    );
    // A bare host has no code to link with.
    assert!(peer_link_request("100.64.0.5:3774", None, LinkAccess::Auto).is_err());
}

#[test]
fn a_link_the_server_refuses_reads_as_its_own_message() {
    use kiln_client::environment::MutationError;
    assert_eq!(
        peer_link_error(&MutationError::Rejected {
            message: "The pairing code was refused.".into(),
            error: json!({})
        }),
        "The pairing code was refused."
    );
    assert_eq!(
        peer_link_error(&MutationError::Defect(json!("unknown method"))),
        "This server does not support linked environments."
    );
}

// ---- add project ----------------------------------------------------------------------------

#[test]
fn adding_a_project_becomes_the_project_create_mutation_t3s_web_client_sends() {
    use kiln_protocol::project::ProjectCreate;

    let mutation = create_project_mutation(&ProjectId::new("p-9"), "app", "/Users/me/code/app");
    let json = serde_json::to_value(&mutation).unwrap();
    assert_eq!(json["type"], "project.create");
    assert_eq!(json["projectId"], "p-9");
    assert_eq!(json["title"], "app");
    assert_eq!(json["workspaceRoot"], "/Users/me/code/app");
    assert_eq!(json["createWorkspaceRootIfMissing"], true);
    // Explicit null, like `defaultModelSelection: null` in T3's `buildProjectCreateCommand`.
    assert_eq!(json["defaultModelSelection"], Value::Null);
    assert!(json["commandId"].as_str().is_some_and(|id| !id.is_empty()));

    let decoded: ProjectCreate = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, mutation);
}

#[test]
fn browsing_sends_the_partial_path_and_reads_the_servers_folder_listing() {
    use kiln_protocol::project::FilesystemBrowseResult;

    let input = serde_json::to_value(browse_input("~/co")).unwrap();
    assert_eq!(input, json!({"partialPath": "~/co"}));

    // The shape of a real server's `filesystem.browse` answer.
    let result: FilesystemBrowseResult = serde_json::from_value(json!({
        "parentPath": "/Users/me",
        "entries": [
            {"name": "code", "fullPath": "/Users/me/code"},
            {"name": "Config", "fullPath": "/Users/me/Config"},
        ],
    }))
    .unwrap();
    assert_eq!(
        directory_listing(&result),
        DirectoryListing {
            parent_path: "/Users/me".into(),
            entries: vec![
                DirectoryEntry {
                    name: "code".into(),
                    full_path: "/Users/me/code".into()
                },
                DirectoryEntry {
                    name: "Config".into(),
                    full_path: "/Users/me/Config".into()
                },
            ],
        }
    );
}

#[test]
fn project_commands_need_no_thread_dispatch() {
    let create = Command::CreateProject {
        environment_id: EnvironmentId::new("e"),
        project_id: ProjectId::new("p"),
        title: "app".into(),
        workspace_root: "/app".into(),
    };
    assert!(dispatch_command(&create, &ThreadFacts::default()).is_none());
}

#[test]
fn project_commands_become_projects_mutate_payloads() {
    let strip = |mut v: Value| {
        v.as_object_mut().unwrap().remove("commandId").unwrap();
        v
    };
    let rename = Command::RenameProject {
        project_id: ProjectId::new("p"),
        title: "Shiny".into(),
    };
    assert_eq!(
        strip(project_mutation(&rename).unwrap()),
        json!({"type": "project.update", "projectId": "p", "title": "Shiny"})
    );
    let archive = Command::SetProjectArchived {
        project_id: ProjectId::new("p"),
        archived: true,
    };
    assert_eq!(
        strip(project_mutation(&archive).unwrap()),
        json!({"type": "project.update", "projectId": "p", "archived": true})
    );
    let delete = Command::DeleteProject {
        project_id: ProjectId::new("p"),
    };
    assert_eq!(
        strip(project_mutation(&delete).unwrap()),
        json!({"type": "project.delete", "projectId": "p", "force": true})
    );
    // These go to projects.mutate, not the thread dispatcher.
    for command in [&rename, &archive, &delete] {
        assert!(dispatch_command(command, &ThreadFacts::default()).is_none());
        assert!(action_failure_title(command).is_some());
    }
}

#[test]
fn thread_management_commands_dispatch_the_orchestration_commands() {
    let facts = ThreadFacts::default();
    let thread_id = ThreadId::new("t");
    let value = |c: &Command| serde_json::to_value(dispatch_command(c, &facts).unwrap()).unwrap();

    let rename = value(&Command::RenameThread {
        thread_id: thread_id.clone(),
        title: "Plan".into(),
    });
    assert_eq!(rename["type"], "thread.metadata.update");
    assert_eq!(rename["threadId"], "t");
    assert_eq!(rename["title"], "Plan");
    assert_eq!(
        value(&Command::UnarchiveThread {
            thread_id: thread_id.clone()
        })["type"],
        "thread.unarchive"
    );
    let delete = value(&Command::DeleteThread { thread_id });
    assert_eq!(delete["type"], "thread.delete");
    assert_eq!(delete["threadId"], "t");
}

// ---- the sidebar's view of a shell --------------------------------------------------------

#[test]
fn a_projects_repository_key_is_the_forks_origin_else_the_repositorys_own() {
    let mut shell = shell().projects[0].clone();
    let key =
        |shell: &wire::ProjectShell| project(&EnvironmentId::new("env"), shell).repository_key;
    assert_eq!(key(&shell), None, "the fixture has no repository");

    shell.repository_identity = Some(Some(json!({
        "canonicalKey": "github.com/acme/app",
        "locator": {"source": "git-remote", "remoteName": "origin", "remoteUrl": "git@github.com:acme/app.git"},
    })));
    assert_eq!(key(&shell).as_deref(), Some("github.com/acme/app"));

    shell.repository_identity = Some(Some(json!({
        "canonicalKey": "github.com/me/app",
        "locator": {"source": "git-remote", "remoteName": "me", "remoteUrl": "git@github.com:me/app.git"},
        "origin": {"canonicalKey": "github.com/acme/app"},
    })));
    assert_eq!(
        key(&shell).as_deref(),
        Some("github.com/acme/app"),
        "a fork groups with its origin"
    );

    shell.repository_identity = Some(None);
    assert_eq!(key(&shell), None);
}

#[test]
fn a_thread_shell_carries_what_places_it_in_the_sidebar() {
    let at = |s: &str| s.parse::<kiln_protocol::time::Timestamp>().unwrap();
    let mut shell = shell().threads[0].clone();
    shell.latest_run_requested_at = Some(Some(at("2026-01-01T10:00:00.000Z")));
    shell.latest_run_completed_at = Some(Some(at("2026-01-01T10:05:00.000Z")));
    shell.last_visited_at = Some(Some(at("2026-01-01T10:01:00.000Z")));
    shell.latest_user_message_at = Some(at("2026-01-01T09:59:00.000Z"));
    shell.settled_override = Some(wire::SettledOverride::Settled);
    shell.settled_at = Some(at("2026-01-02T00:00:00.000Z"));

    let mapped = thread_shell(&shell, false);
    let a = &mapped.activity;
    assert_eq!(
        a.run_requested_at,
        Some(at("2026-01-01T10:00:00.000Z").as_datetime())
    );
    assert_eq!(
        a.run_completed_at,
        Some(at("2026-01-01T10:05:00.000Z").as_datetime())
    );
    assert_eq!(
        a.last_visited_at,
        Some(at("2026-01-01T10:01:00.000Z").as_datetime())
    );
    assert_eq!(
        a.last_user_message_at,
        Some(at("2026-01-01T09:59:00.000Z").as_datetime())
    );
    assert!(a.settled);
    assert_eq!(
        a.settled_at,
        Some(at("2026-01-02T00:00:00.000Z").as_datetime())
    );

    // The server can say which user messages the user wrote; those win.
    shell.latest_user_authored_message_at = Some(None);
    assert_eq!(
        thread_shell(&shell, false).activity.last_user_message_at,
        None
    );

    // `"active"` is the user bringing a thread back: not settled.
    shell.settled_override = Some(wire::SettledOverride::Active);
    assert!(!thread_shell(&shell, false).activity.settled);
    // Servers that keep no visits leave the watermark unset.
    shell.last_visited_at = None;
    assert_eq!(thread_shell(&shell, false).activity.last_visited_at, None);
}

#[test]
fn visiting_dispatches_thread_visit_and_flags_only_a_real_open() {
    let visit = |opened| {
        as_json(
            &dispatch_command(
                &Command::VisitThread {
                    thread_id: ThreadId::new("t1"),
                    visited_at: "2026-01-01T10:05:00.123Z".parse().unwrap(),
                    opened,
                    search_query: opened.then(|| "fix sidebar".to_owned()),
                },
                &ThreadFacts::default(),
            )
            .unwrap(),
        )
    };
    let opened = visit(true);
    assert_eq!(opened["type"], "thread.visit");
    assert_eq!(opened["threadId"], "t1");
    assert_eq!(opened["visitedAt"], "2026-01-01T10:05:00.123Z");
    assert_eq!(opened["opened"], true);
    // An open from search carries its query, so the server can remember the pick.
    assert_eq!(opened["searchQuery"], "fix sidebar");
    assert!(visit(false).get("opened").is_none());
    assert!(visit(false).get("searchQuery").is_none());
}

#[test]
fn settling_dispatches_thread_settle_and_unsettling_thread_unsettle_for_the_user() {
    let settle = |settled| {
        as_json(
            &dispatch_command(
                &Command::SetThreadSettled {
                    thread_id: ThreadId::new("t1"),
                    settled,
                },
                &ThreadFacts::default(),
            )
            .unwrap(),
        )
    };
    let on = settle(true);
    assert_eq!(on["type"], "thread.settle");
    assert_eq!(on["threadId"], "t1");
    let off = settle(false);
    assert_eq!(off["type"], "thread.unsettle");
    assert_eq!(off["reason"], "user");
    assert_eq!(
        action_failure_title(&Command::SetThreadSettled {
            thread_id: ThreadId::new("t1"),
            settled: true
        }),
        Some("Failed to settle thread")
    );
}

// ---- organizing threads and projects -------------------------------------------------------

#[test]
fn organizing_commands_dispatch_the_orchestration_commands() {
    let facts = ThreadFacts::default();
    let thread_id = ThreadId::new("t");
    let value = |c: &Command| serde_json::to_value(dispatch_command(c, &facts).unwrap()).unwrap();

    let pin = value(&Command::SetThreadPinned {
        thread_id: thread_id.clone(),
        pinned: true,
    });
    assert_eq!(
        (pin["type"].as_str(), pin["threadId"].as_str()),
        (Some("thread.pin"), Some("t"))
    );
    assert!(pin.get("orderKey").is_none(), "the server keeps the order");
    assert_eq!(
        value(&Command::SetThreadPinned {
            thread_id: thread_id.clone(),
            pinned: false
        })["type"],
        "thread.unpin"
    );
    let snooze = value(&Command::SnoozeThread {
        thread_id: thread_id.clone(),
        until: "2026-12-03T09:00:00.000Z".parse().unwrap(),
    });
    assert_eq!(snooze["type"], "thread.snooze");
    assert_eq!(snooze["snoozedUntil"], "2026-12-03T09:00:00.000Z");
    let wake = value(&Command::WakeThread {
        thread_id: thread_id.clone(),
    });
    assert_eq!(wake["type"], "thread.unsnooze");
    assert_eq!(wake["reason"], "user");
    assert_eq!(
        value(&Command::MarkThreadUnread {
            thread_id: thread_id.clone()
        })["type"],
        "thread.mark-unread"
    );
    let auto = value(&Command::SetThreadAutoSettle {
        thread_id: thread_id.clone(),
        enabled: false,
    });
    assert_eq!(auto["type"], "thread.auto-settle.set");
    assert_eq!(auto["enabled"], false);
    let unlink = value(&Command::UnlinkPullRequest {
        thread_id: thread_id.clone(),
        url: "https://github.com/Acme/App/pull/7".into(),
    });
    assert_eq!(unlink["type"], "thread.pull-request.unlink");
    assert_eq!(
        (
            unlink["host"].as_str(),
            unlink["repository"].as_str(),
            unlink["number"].as_u64()
        ),
        (Some("github.com"), Some("acme/app"), Some(7)),
        "the key is the URL's, lower-cased"
    );
    // As T3's pull request panel toggles a watch: the link's key and `watching`, nothing more.
    let mut watch = value(&Command::SetPullRequestWatching {
        thread_id: thread_id.clone(),
        url: "https://github.com/Acme/App/pull/7".into(),
        watching: true,
    });
    watch.as_object_mut().unwrap().remove("commandId");
    assert_eq!(
        watch,
        serde_json::json!({
            "type": "thread.pull-request.watch",
            "threadId": thread_id.as_str(),
            "host": "github.com",
            "repository": "acme/app",
            "number": 7,
            "watching": true,
        })
    );
    let regenerate = value(&Command::RegenerateThreadTitle { thread_id });
    assert_eq!(regenerate["type"], "thread.metadata.update");
    assert_eq!(regenerate["regenerateTitle"], true);
    assert!(regenerate.get("title").is_none());
}

#[test]
fn project_pinning_and_settings_go_to_projects_mutate_as_project_update() {
    let strip = |mut v: Value| {
        v.as_object_mut().unwrap().remove("commandId");
        v
    };
    let pin = Command::SetProjectPinned {
        project_id: ProjectId::new("p"),
        pinned: true,
    };
    assert_eq!(
        strip(project_mutation(&pin).unwrap()),
        json!({"type": "project.update", "projectId": "p", "pinned": true})
    );
    let model = Command::UpdateProject {
        project_id: ProjectId::new("p"),
        change: ProjectChange::DefaultModel(Some(ModelSelection::new(
            ProviderKind::ClaudeAgent,
            "claude-opus-5-5",
        ))),
    };
    let sent = strip(project_mutation(&model).unwrap());
    assert_eq!(sent["defaultModelSelection"]["model"], "claude-opus-5-5");
    assert_eq!(sent["defaultModelSelection"]["instanceId"], "claudeAgent");
    let clear = Command::UpdateProject {
        project_id: ProjectId::new("p"),
        change: ProjectChange::DefaultModel(None),
    };
    assert_eq!(
        strip(project_mutation(&clear).unwrap()),
        json!({"type": "project.update", "projectId": "p", "defaultModelSelection": null}),
        "clearing sends an explicit null"
    );
    let mode = Command::UpdateProject {
        project_id: ProjectId::new("p"),
        change: ProjectChange::DefaultThreadEnvMode(Some(DefaultWorkspace::Worktree)),
    };
    assert_eq!(
        strip(project_mutation(&mode).unwrap())["defaultThreadEnvMode"],
        "worktree"
    );
    let pull = Command::UpdateProject {
        project_id: ProjectId::new("p"),
        change: ProjectChange::AutoPull(true),
    };
    assert_eq!(strip(project_mutation(&pull).unwrap())["autoPull"], true);
    for command in [&pin, &model, &clear, &mode, &pull] {
        assert!(dispatch_command(command, &ThreadFacts::default()).is_none());
        assert!(action_failure_title(command).is_some());
    }
}

#[test]
fn editing_scripts_keeps_the_keys_this_app_does_not_edit() {
    let mut shell = shell().projects[0].clone();
    shell.scripts = vec![
        serde_json::from_value(json!({
            "id": "test", "name": "Test", "command": "cargo test", "icon": "test",
            "runOnWorktreeCreate": false, "runOnSettle": true, "async": true,
            "previewUrl": "http://localhost:3000"
        }))
        .unwrap(),
    ];
    let mapped = project(&EnvironmentId::new("env"), &shell);
    let scripts = mapped.settings.scripts.clone();
    assert_eq!(scripts[0].name, "Test");
    assert_eq!(scripts[0].command, "cargo test");
    assert!(!scripts[0].run_on_worktree_create);

    // Renaming it sends the whole list back with everything else untouched.
    let mut edited = scripts.clone();
    edited[0].name = "Unit tests".into();
    edited[0].run_on_worktree_create = true;
    let command = Command::UpdateProject {
        project_id: ProjectId::new("project-a"),
        change: ProjectChange::Scripts(edited),
    };
    let sent = project_mutation(&command).unwrap();
    let script = &sent["scripts"][0];
    assert_eq!(script["name"], "Unit tests");
    assert_eq!(script["runOnWorktreeCreate"], true);
    assert_eq!(script["runOnSettle"], true);
    assert_eq!(script["async"], true);
    assert_eq!(script["previewUrl"], "http://localhost:3000");
    assert_eq!(script["icon"], "test");

    // A script with an icon T3 does not know is not sent at all.
    let mut bad = scripts;
    bad[0].icon = "rocket".into();
    assert!(
        project_mutation(&Command::UpdateProject {
            project_id: ProjectId::new("p"),
            change: ProjectChange::Scripts(bad),
        })
        .is_none()
    );
}

#[test]
fn a_project_shell_carries_its_pin_and_settings() {
    let mut shell = shell().projects[0].clone();
    assert!(!project(&EnvironmentId::new("env"), &shell).pinned);
    shell.pinned_at = Some(Some("2026-01-01T00:00:00.000Z".into()));
    shell.default_thread_env_mode = Some(Some(wire::ThreadEnvMode::Worktree));
    shell.auto_pull = Some(true);
    let mapped = project(&EnvironmentId::new("env"), &shell);
    assert!(mapped.pinned);
    assert_eq!(mapped.default_workspace, Some(DefaultWorkspace::Worktree));
    assert!(mapped.settings.auto_pull);
    assert_eq!(
        mapped
            .settings
            .default_model
            .as_ref()
            .map(|m| m.model.as_str()),
        shell
            .default_model_selection
            .as_ref()
            .map(|m| m.model.as_str())
    );
}

#[test]
fn a_thread_shell_carries_pin_snooze_and_what_it_waits_on() {
    let at = |s: &str| s.parse::<kiln_protocol::time::Timestamp>().unwrap();
    let mut shell = shell().threads[0].clone();
    shell.pinned_at = Some(Some(at("2026-01-01T10:00:00.000Z")));
    shell.pin_order_key = Some(Some("a0".into()));
    shell.snoozed_until = Some(Some(at("2026-01-03T09:00:00.000Z")));
    shell.snoozed_at = Some(Some(at("2026-01-01T11:00:00.000Z")));
    shell.auto_settle_disabled_at = Some(Some(at("2026-01-01T12:00:00.000Z")));
    shell.pending_guest_message_count = Some(2);
    shell.interaction_mode = wire::InteractionMode::Plan;
    shell.has_actionable_proposed_plan = true;
    shell.archived_at = Some(at("2026-01-02T00:00:00.000Z"));
    let a = thread_shell(&shell, false).activity;
    assert_eq!(
        a.pinned_at,
        Some(at("2026-01-01T10:00:00.000Z").as_datetime())
    );
    assert_eq!(a.pin_order_key.as_deref(), Some("a0"));
    assert_eq!(
        a.snoozed_until,
        Some(at("2026-01-03T09:00:00.000Z").as_datetime())
    );
    assert_eq!(
        a.snoozed_at,
        Some(at("2026-01-01T11:00:00.000Z").as_datetime())
    );
    assert!(a.auto_settle_disabled);
    assert_eq!(a.pending_guest_messages, 2);
    assert!(a.plan_ready);
    assert_eq!(
        a.archived_at,
        Some(at("2026-01-02T00:00:00.000Z").as_datetime())
    );
    // A question and an approval are told apart.
    let delegated = thread_shell(&self::shell().threads[1], false).activity;
    let request = delegated
        .pending_request
        .expect("the fixture has a pending request");
    assert!(!request.is_question, "the fixture's request is an approval");
}

#[test]
fn the_archived_snapshot_maps_projects_and_flags_threads_archived() {
    let shell = shell();
    let result = json!({
        "projects": shell.projects,
        "threads": shell.threads,
    });
    let snapshot = archived_snapshot(&EnvironmentId::new("env"), &result).unwrap();
    assert_eq!(snapshot.projects.len(), shell.projects.len());
    assert!(snapshot.threads.iter().all(|t| t.archived));
    assert!(archived_snapshot(&EnvironmentId::new("env"), &json!({})).is_err());
}

// ---- workspace files --------------------------------------------------------------------------

#[test]
fn a_folder_listing_is_asked_for_by_path_and_read_as_entries() {
    // The root is the empty path, as T3's web client asks for it.
    assert_eq!(
        list_entries_input("/w", ""),
        json!({"cwd": "/w", "directoryPath": ""})
    );
    let entries = file_entries(&json!({
        "entries": [
            {"path": "src", "kind": "directory"},
            {"path": "target", "kind": "directory", "ignored": true},
            {"path": "a.rs", "kind": "file"},
            {"path": "link", "kind": "symlink"},
        ],
        "truncated": false,
    }));
    assert_eq!(
        entries,
        vec![
            FileEntry {
                path: "src".into(),
                kind: EntryKind::Directory,
                ignored: false
            },
            FileEntry {
                path: "target".into(),
                kind: EntryKind::Directory,
                ignored: true
            },
            FileEntry {
                path: "a.rs".into(),
                kind: EntryKind::File,
                ignored: false
            },
        ]
    );
}

#[test]
fn a_file_read_is_text_with_its_size_and_whether_it_was_cut_off() {
    assert_eq!(
        read_file_input("/w", "src/a.rs"),
        json!({"cwd": "/w", "relativePath": "src/a.rs"})
    );
    assert_eq!(
        file_text(&json!({
            "relativePath": "src/a.rs", "contents": "hi", "byteLength": 5000, "truncated": true,
        })),
        Ok(FileBody::Text {
            contents: "hi".into(),
            byte_length: 5000,
            truncated: true
        })
    );
    assert!(file_text(&json!({"relativePath": "x"})).is_err());
}

#[test]
fn a_binary_refusal_is_told_apart_and_other_failures_give_their_reason() {
    use kiln_client::environment::MutationError;
    // The shapes of a real T3 server's refusals.
    let refusal = |failure: &str, cause: &str| MutationError::Rejected {
        message: "Failed to read workspace file 'x' in '/w'.".into(),
        error: json!({
            "_tag": "ProjectReadFileError", "failure": failure,
            "message": "Failed to read workspace file 'x' in '/w'.",
            "cause": {"name": "Error", "message": cause},
        }),
    };
    let binary = refusal("binary_file", "Binary file.");
    assert!(is_binary_failure(&binary));
    assert!(!is_binary_failure(&refusal("path_not_file", "Not a file.")));
    assert_eq!(
        file_error(&refusal("path_not_file", "Not a file.")),
        "Not a file."
    );
    assert_eq!(
        file_error(&MutationError::NotConnected),
        "Not connected to the server."
    );
}

#[test]
fn a_binary_files_size_comes_from_its_metadata() {
    assert_eq!(
        metadata_input("/w/", "assets/logo.png"),
        json!({"paths": ["/w/assets/logo.png"]})
    );
    assert_eq!(
        metadata_size(&json!({"entries": [{"kind": "file", "byteLength": 48213}]})),
        Some(48213)
    );
    assert_eq!(metadata_size(&json!({"entries": [null]})), None);
}

// ---- pull requests -----------------------------------------------------------------------

fn pull_request_link(number: u64, state: &str, head: &str, base: &str, draft: bool) -> Value {
    json!({
        "host": "github.com", "repository": "acme/app", "number": number,
        "url": format!("https://github.com/acme/app/pull/{number}"),
        "source": "agent", "linkedAt": format!("2026-01-01T00:00:0{number}.000Z"),
        "snapshot": {"state": state, "title": format!("PR {number}"), "headBranch": head,
            "baseBranch": base, "isDraft": draft, "updatedAt": format!("2026-01-01T00:00:0{number}Z"),
            "syncedAt": "2026-01-01T01:00:00.000Z"},
        "stack": null,
    })
}

fn shell_with_pull_requests(links: Vec<Value>, branch: Option<u64>) -> wire::ThreadShell {
    let mut value = serde_json::to_value(&shell().threads[0]).unwrap();
    value["pullRequests"] = Value::Array(links);
    value["linkedPullRequest"] = Value::Null;
    value["branchPullRequest"] = branch.map_or(Value::Null, |n| {
        json!({"projectId": "project-a", "repository": "acme/app", "number": n,
               "url": format!("https://github.com/acme/app/pull/{n}")})
    });
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_thread_without_pull_requests_has_no_badge() {
    let mapped = thread_shell(&shell_with_pull_requests(vec![], None), false);
    assert!(mapped.pull_requests.is_empty());
    assert_eq!(mapped.pull_requests.badge_text(), None);
}

#[test]
fn a_linked_pull_request_maps_to_a_badge_with_its_state() {
    let open = thread_shell(
        &shell_with_pull_requests(vec![pull_request_link(7, "open", "a", "main", false)], None),
        false,
    );
    assert_eq!(
        open.pull_requests.badge_state(),
        Some(PullRequestState::Open)
    );
    assert_eq!(open.pull_requests.badge_text().as_deref(), Some("7"));
    assert_eq!(open.pull_requests.links[0].title.as_deref(), Some("PR 7"));
    assert_eq!(
        open.pull_requests.badge_url(),
        Some("https://github.com/acme/app/pull/7")
    );
    let draft = thread_shell(
        &shell_with_pull_requests(vec![pull_request_link(7, "open", "a", "main", true)], None),
        false,
    );
    assert_eq!(
        draft.pull_requests.badge_state(),
        Some(PullRequestState::Draft)
    );
    let merged = thread_shell(
        &shell_with_pull_requests(
            vec![pull_request_link(7, "merged", "a", "main", false)],
            None,
        ),
        false,
    );
    assert_eq!(
        merged.pull_requests.badge_state(),
        Some(PullRequestState::Merged)
    );
    assert_eq!(merged.pull_requests.chip().unwrap().1, "PR #7 · Merged");
}

#[test]
fn several_pull_requests_collapse_into_one_badge_naming_the_current_one() {
    let mapped = thread_shell(
        &shell_with_pull_requests(
            vec![
                pull_request_link(7, "merged", "a", "main", false),
                pull_request_link(9, "open", "z", "main", false),
            ],
            None,
        ),
        false,
    );
    let prs = &mapped.pull_requests;
    assert_eq!(
        prs.badge_state(),
        Some(PullRequestState::Open),
        "one is still open"
    );
    assert_eq!(prs.badge_text().as_deref(), Some("+2"));
    assert_eq!(
        prs.current_link().unwrap().number,
        9,
        "the open one is current"
    );
    assert_eq!(prs.links.len(), 2);
}

#[test]
fn stacked_pull_requests_make_a_stack_badge() {
    let mapped = thread_shell(
        &shell_with_pull_requests(
            vec![
                pull_request_link(1, "open", "b1", "main", false),
                pull_request_link(2, "open", "b2", "b1", false),
                pull_request_link(3, "open", "b3", "b2", false),
            ],
            None,
        ),
        false,
    );
    let prs = &mapped.pull_requests;
    assert_eq!(prs.badge_text().as_deref(), Some("3"));
    assert_eq!(
        prs.badge_tooltip().as_deref(),
        Some("Stack of 3 pull requests, open")
    );
    assert_eq!(
        prs.current_link().unwrap().number,
        3,
        "the top of the stack"
    );
    let numbers: Vec<u64> = prs.links.iter().map(|l| l.number).collect();
    assert_eq!(numbers, [1, 2, 3], "bottom first");
}

#[test]
fn a_branchs_unlinked_pull_request_shows_as_a_plain_number() {
    let mapped = thread_shell(&shell_with_pull_requests(vec![], Some(5)), false);
    assert_eq!(mapped.pull_requests.badge_text().as_deref(), Some("5"));
    assert_eq!(
        mapped.pull_requests.badge_url(),
        Some("https://github.com/acme/app/pull/5")
    );
    assert!(mapped.pull_requests.links.is_empty());
    // Where to read it from comes from its URL: the wire gives no host.
    let branch = mapped.pull_requests.branch.unwrap();
    assert_eq!(
        (branch.key.host.as_str(), branch.key.repository.as_str()),
        ("github.com", "acme/app")
    );
}

// ---- tasks and subagents -----------------------------------------------------------------

#[test]
fn a_delegated_task_thread_is_marked_a_subagent_of_its_parent() {
    let shell = shell();
    let parent = thread_shell(&shell.threads[0], false);
    assert!(parent.lineage.is_listed());
    assert_eq!(parent.lineage.parent, None);

    let child = thread_shell(&shell.threads[1], false);
    assert!(child.id.as_str().starts_with("thread:delegated-task:"));
    assert!(child.lineage.subagent);
    assert!(!child.lineage.is_listed());
    assert_eq!(child.lineage.parent, Some(ThreadId::new("thread-a")));
}

#[test]
fn side_chats_workflow_steps_and_delegation_origin_are_read_from_the_shell() {
    let mut value = serde_json::to_value(&shell().threads[0]).unwrap();
    value["lineage"]["sideChat"] = json!(true);
    value["lineage"]["workflowStep"] = json!(true);
    value["delegatedFrom"] = json!({"environmentId": "env-a", "threadId": "t-p", "title": "Up"});
    let shell: wire::ThreadShell = serde_json::from_value(value).unwrap();
    let lineage = thread_shell(&shell, false).lineage;
    assert!(lineage.side_chat && lineage.workflow_step);
    assert_eq!(
        lineage.delegated_from,
        Some(DelegatedFrom {
            environment_id: EnvironmentId::new("env-a"),
            thread_id: ThreadId::new("t-p"),
            title: "Up".into(),
        })
    );
}

#[test]
fn the_projections_subagents_become_tasks() {
    let projection = projections()
        .into_iter()
        .find(|p| !p.subagents.is_empty())
        .expect("a projection with delegated tasks");
    let tasks = tasks(&projection);
    assert_eq!(tasks.len(), projection.subagents.len());
    let statuses: Vec<_> = tasks.iter().map(|t| t.status).collect();
    assert!(statuses.contains(&TaskStatus::Failed));
    assert!(statuses.contains(&TaskStatus::Done));
    let task = &tasks[0];
    assert!(
        task.child
            .as_ref()
            .unwrap()
            .as_str()
            .starts_with("thread:delegated-task:")
    );
    assert_eq!(task.provider, Some(ProviderKind::ClaudeAgent));
    assert_eq!(task.model.as_deref(), Some("claude-opus-5-5"));
    assert!(!task.native);
    assert!(task.started_at.is_some());
    assert!(!task.title.is_empty());
}

#[test]
fn the_projection_marks_subagents_owned_by_rolled_back_runs() {
    let mut projection = projections()
        .into_iter()
        .find(|p| !p.subagents.is_empty() && !p.runs.is_empty())
        .expect("a projection with delegated tasks and runs");
    let run = &mut projection.runs[0];
    run.status = wire::RunStatus::RolledBack;
    projection.subagents[0].run_id = Some(run.id.clone());
    let subagent = &projection.subagents[0];
    let row = tasks(&projection).remove(0);
    assert!(row.tree.rolled_back);
    assert_eq!(
        row.tree.parent_node.as_deref(),
        Some(subagent.parent_node_id.as_str())
    );
    assert_eq!(row.tree.updated_at, Some(at(subagent.updated_at)));
}

#[test]
fn a_native_subagent_and_a_remote_task_are_told_apart() {
    let mut projection = projections()
        .into_iter()
        .find(|p| !p.subagents.is_empty())
        .unwrap();
    let mut native = serde_json::to_value(&projection.subagents[0]).unwrap();
    native["origin"] = json!("provider_native");
    native["childThreadId"] = Value::Null;
    native["status"] = json!("running");
    native["modelSelection"] = Value::Null;
    native.as_object_mut().unwrap().remove("modelSelection");
    let mut remote = native.clone();
    remote["origin"] = json!("app_owned");
    remote["remoteChild"] = json!({"environmentId": "yoga", "threadId": "t-9", "label": "Yoga"});
    projection.subagents = vec![
        serde_json::from_value(native).unwrap(),
        serde_json::from_value(remote).unwrap(),
    ];
    let tasks = tasks(&projection);
    assert!(tasks[0].native);
    assert_eq!(tasks[0].status, TaskStatus::Working);
    assert_eq!(tasks[0].child, None);
    assert_eq!(tasks[0].model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(
        tasks[0].instance_id.as_deref(),
        Some(projection.subagents[0].provider_instance_id.as_str())
    );
    assert!(!tasks[1].native);
    assert_eq!(
        tasks[1].remote,
        Some(RemoteTask {
            environment_id: "yoga".into(),
            thread_id: "t-9".into(),
            label: Some("Yoga".into()),
        })
    );
}

#[test]
fn a_thread_shell_carries_what_desktop_notifications_key_on() {
    let at = |s: &str| s.parse::<kiln_protocol::time::Timestamp>().unwrap();
    let task = |kind: &str, task_id: &str, awaited: bool| -> wire::PendingBackgroundTask {
        serde_json::from_value(json!({
            "kind": kind, "taskId": task_id, "awaited": awaited.then_some(true)
        }))
        .unwrap()
    };

    // The delegated fixture thread has an approval pending: its id is carried.
    let delegated = thread_shell(&self::shell().threads[1], false).activity;
    assert!(delegated.pending_request_id.is_some());

    let mut shell = self::shell().threads[0].clone();
    shell.status = wire::ShellThreadStatus::Completed;
    shell.latest_run_id = Some(kiln_protocol::ids::RunId::new("run-9"));
    shell.latest_run_completed_at = Some(Some(at("2026-01-01T10:00:00.000Z")));
    shell.activity_run_status = None;
    shell.latest_run_stop_requested = Some(true);
    shell.latest_run_background_wake = Some(true);
    shell.pending_background_tasks = Some(vec![task("monitor", "mon-1", false)]);
    let a = thread_shell(&shell, false).activity;
    assert_eq!(a.latest_run_id.as_deref(), Some("run-9"));
    assert!(a.latest_run_ok, "completed");
    assert!(a.stop_requested && a.background_wake);
    assert!(
        a.monitor_holds_wake,
        "a monitor holds a wake run's completion"
    );
    assert!(
        !a.background_hold,
        "a plain monitor does not hold the thread"
    );
    assert!(!a.usage_limited);

    // A pull request watch is a monitor that never holds a wake completion.
    shell.pending_background_tasks = Some(vec![task("monitor", "pull-request-watch:1", false)]);
    assert!(!thread_shell(&shell, false).activity.monitor_holds_wake);

    // An awaited command, a subagent and a background task hold the thread open.
    for (kind, awaited) in [
        ("command", true),
        ("subagent", false),
        ("background_task", false),
    ] {
        shell.pending_background_tasks = Some(vec![task(kind, "t", awaited)]);
        assert!(
            thread_shell(&shell, false).activity.background_hold,
            "{kind}"
        );
    }
    shell.pending_background_tasks = Some(vec![task("command", "t", false)]);
    assert!(!thread_shell(&shell, false).activity.background_hold);

    // Only a completed run is completed: an idle thread reads as waiting in T3, and a failed or
    // rolled-back run is not one either.
    shell.status = wire::ShellThreadStatus::Idle;
    assert!(!thread_shell(&shell, false).activity.latest_run_ok);
    shell.status = wire::ShellThreadStatus::Failed;
    shell.last_error_class = Some(Some(wire::ProviderFailureClass::UsageLimit));
    let failed = thread_shell(&shell, false).activity;
    assert!(!failed.latest_run_ok && failed.usage_limited);
    shell.status = wire::ShellThreadStatus::RolledBack;
    assert!(!thread_shell(&shell, false).activity.latest_run_ok);
    // No run at all: nothing completed.
    shell.status = wire::ShellThreadStatus::Idle;
    shell.latest_run_id = None;
    assert!(!thread_shell(&shell, false).activity.latest_run_ok);
}

// ---- F6: linked issues ------------------------------------------------------------------------

fn shell_with_issues(links: Vec<Value>) -> wire::ThreadShell {
    let mut value = serde_json::to_value(&shell().threads[0]).unwrap();
    value["issues"] = Value::Array(links);
    serde_json::from_value(value).unwrap()
}

fn issue_link(number: u64) -> Value {
    json!({
        "tracker": "github", "host": "github.com", "scope": "Acme/App", "key": number.to_string(),
        "projectId": "project-a", "url": format!("https://github.com/Acme/App/issues/{number}"),
        "source": "agent", "linkedAt": "2026-01-01T00:00:00.000Z",
        "displayKey": format!("#{number}"), "title": format!("Issue {number}"),
    })
}

#[test]
fn a_thread_without_issues_has_no_issue_badge() {
    assert!(
        thread_shell(&shell_with_issues(vec![]), false)
            .issues
            .is_empty()
    );
}

#[test]
fn linked_issues_map_in_link_order_with_a_case_blind_identity() {
    let mapped = thread_shell(
        &shell_with_issues(vec![issue_link(7), issue_link(9)]),
        false,
    );
    let keys: Vec<&str> = mapped.issues.links.iter().map(|l| l.key.as_str()).collect();
    assert_eq!(keys, ["7", "9"]);
    assert_eq!(mapped.issues.badge_text().as_deref(), Some("2"));
    let first = &mapped.issues.links[0];
    assert_eq!(first.display_key, "#7");
    assert_eq!(first.url, "https://github.com/Acme/App/issues/7");
    assert_eq!(
        first.id,
        crate::model::issues::issue_id("github", "github.com", "acme/app", "7")
    );
}

#[test]
fn unlinking_an_issue_sends_the_key_it_was_linked_by() {
    let mapped = thread_shell(&shell_with_issues(vec![issue_link(7)]), false);
    let facts = ThreadFacts::default();
    let unlink = serde_json::to_value(
        dispatch_command(
            &Command::UnlinkIssue {
                thread_id: ThreadId::new("t"),
                link: mapped.issues.links[0].clone(),
            },
            &facts,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(unlink["type"], "thread.issue.unlink");
    assert_eq!(
        (
            unlink["tracker"].as_str(),
            unlink["host"].as_str(),
            unlink["scope"].as_str(),
            unlink["key"].as_str()
        ),
        (
            Some("github"),
            Some("github.com"),
            Some("Acme/App"),
            Some("7")
        )
    );
    assert!(unlink.get("url").is_none());
}

#[test]
fn an_issue_detail_maps_to_a_state_and_a_tone() {
    let detail = |state: Value| {
        let mut detail: Value = serde_json::from_str(include_str!(
            "../../../../kiln-protocol/tests/fixtures/issues.json"
        ))
        .map(|f: Value| f["detail"].clone())
        .unwrap();
        detail["state"] = state;
        issue_status(&detail).unwrap()
    };
    let open = detail(json!({"category": "open", "name": "In review"}));
    assert_eq!(
        (open.state.as_str(), open.tone),
        ("In review", IssueTone::Open)
    );
    assert_eq!(open.author.as_deref(), Some("juliusmarminge"));
    let done = detail(json!({"category": "closed", "name": "Done", "closeReason": "completed"}));
    assert_eq!(done.tone, IssueTone::Completed);
    let dropped =
        detail(json!({"category": "closed", "name": "Not planned", "closeReason": "not-planned"}));
    assert_eq!(dropped.tone, IssueTone::Stopped);
    // A tracker that says nothing of why it closed reads as finished work.
    assert_eq!(
        detail(json!({"category": "closed", "name": "Closed"})).tone,
        IssueTone::Completed
    );
    assert!(issue_status(&json!({"nope": 1})).is_err());
}

// ---- queueing and steering --------------------------------------------------------------------

/// Validates `value` against a definition of T3's generated `ws-rpc` schema, so a frame is held
/// to the real contract and not only to our own decoder.
fn assert_t3_schema(definition: &str, value: &Value) {
    let path = format!(
        "{}/../../docs/reference/schemas/ws-rpc.schema.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": doc["definitions"],
        "$ref": format!("#/$defs/{definition}"),
    });
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(value), "{definition}: {value}");
}

fn send(mode: SendMode) -> Command {
    Command::SendMessage {
        thread_id: ThreadId::new("t1"),
        message_id: ItemId::new("m1"),
        text: "next".into(),
        model: codex("gpt-5.4"),
        runtime_mode: RuntimeMode::FullAccess,
        attachments: Vec::new(),
        mode,
        context: None,
    }
}

#[test]
fn a_queued_message_waits_its_turn_and_a_steer_names_its_intent() {
    // As T3's `dispatchThreadMessage`: queue = `queue_after_active` with no intent; steer =
    // `start_immediately` with `deliveryIntent: "steer"`.
    let queue =
        as_json(&dispatch_command(&send(SendMode::Queue), &ThreadFacts::default()).unwrap());
    assert_eq!(queue["dispatchMode"], json!({"type": "queue_after_active"}));
    assert!(queue.get("deliveryIntent").is_none());
    let steer =
        as_json(&dispatch_command(&send(SendMode::Steer), &ThreadFacts::default()).unwrap());
    assert_eq!(steer["dispatchMode"], json!({"type": "start_immediately"}));
    assert_eq!(steer["deliveryIntent"], "steer");
    let start =
        as_json(&dispatch_command(&send(SendMode::Start), &ThreadFacts::default()).unwrap());
    assert_eq!(start["deliveryIntent"], "auto");
    for frame in [&queue, &steer, &start] {
        assert_t3_schema("OrchestrationV2Command", frame);
    }
}

#[test]
fn the_queue_commands_match_t3s_contract() {
    let facts = ThreadFacts {
        active_run_id: Some(wire_ids::RunId::new("run-active")),
        ..Default::default()
    };
    let thread_id = ThreadId::new("t1");
    let run_id = "run-2".to_owned();
    let edit = as_json(
        &dispatch_command(
            &Command::EditQueuedRun {
                thread_id: thread_id.clone(),
                run_id: run_id.clone(),
                text: "changed".into(),
                context: None,
            },
            &facts,
        )
        .unwrap(),
    );
    assert_eq!(edit["type"], "queued-run.edit");
    assert_eq!(edit["runId"], "run-2");
    assert_eq!(edit["text"], "changed");
    // Absent attachments keep the message's own.
    assert!(edit.get("attachments").is_none());
    let cancel = as_json(
        &dispatch_command(
            &Command::CancelQueuedRun {
                thread_id: thread_id.clone(),
                run_id: run_id.clone(),
            },
            &facts,
        )
        .unwrap(),
    );
    assert_eq!(cancel["type"], "queued-run.cancel");
    let start = as_json(
        &dispatch_command(
            &Command::StartQueuedRun {
                thread_id: thread_id.clone(),
                run_id: run_id.clone(),
            },
            &facts,
        )
        .unwrap(),
    );
    assert_eq!(start["type"], "queued-run.start");
    let steer_command = Command::SteerQueuedRun { thread_id, run_id };
    let steer = as_json(&dispatch_command(&steer_command, &facts).unwrap());
    assert_eq!(steer["type"], "queued-message.promote-to-steer");
    assert_eq!(steer["queuedRunId"], "run-2");
    assert_eq!(steer["targetRunId"], "run-active");
    // Nothing to steer into without a running run.
    assert!(dispatch_command(&steer_command, &ThreadFacts::default()).is_none());
    for frame in [&edit, &cancel, &start, &steer] {
        assert_t3_schema("OrchestrationV2Command", frame);
    }
}

#[test]
fn the_mention_search_matches_t3s_input() {
    let input = search_entries_input("/work/tree", "  src/ma ");
    assert_eq!(
        input,
        json!({"cwd": "/work/tree", "query": "src/ma", "limit": 80})
    );
    assert_t3_schema("ProjectSearchEntriesInput", &input);
    // A very long query is cut to 256 characters without splitting one.
    let long = "é".repeat(300);
    let cut = search_entries_input("/w", &long);
    assert_eq!(cut["query"].as_str().unwrap().chars().count(), 256);
}

/// The first real projection with its third run (a message the person typed; most of the
/// others are automatic wake-ups) queued behind a running seventh.
fn projection_with_a_queue() -> wire::ThreadProjection {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    let runs = value["runs"].as_array_mut().unwrap();
    runs[2]["status"] = json!("queued");
    runs[2]["queuePosition"] = json!(2);
    runs[6]["status"] = json!("running");
    runs[6]["activeAttemptId"] = json!(null);
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_queued_runs_message_is_left_out_of_the_conversation() {
    // The fixture's one user-message row belongs to its first run.
    let plain = projections().remove(0);
    let mut value = serde_json::to_value(&plain).unwrap();
    value["runs"][0]["status"] = json!("queued");
    let queued: wire::ThreadProjection = serde_json::from_value(value).unwrap();
    let message = queued.runs[0].user_message_id.as_str().to_owned();
    let has = |items: &[TranscriptItem]| items.iter().any(|i| i.id.as_str() == message);
    assert!(has(&transcript(&plain)), "the fixture shows the message");
    let items = transcript(&queued);
    assert!(!has(&items));
    assert_eq!(items.len(), transcript(&plain).len() - 1);
}

#[test]
fn a_message_removed_from_the_queue_does_not_join_the_conversation() {
    let plain = projections().remove(0);
    let run = |status: &str, started: bool| -> wire::ThreadProjection {
        let mut value = serde_json::to_value(&plain).unwrap();
        value["runs"][0]["status"] = json!(status);
        if !started {
            value["runs"][0]["startedAt"] = json!(null);
        }
        for list in ["turnItems", "visibleTurnItems"] {
            for row in value[list].as_array_mut().unwrap() {
                let item = if list == "turnItems" {
                    row
                } else {
                    &mut row["item"]
                };
                if item["type"] == "user_message" {
                    item["inputIntent"] = json!("queued_turn");
                }
            }
        }
        serde_json::from_value(value).unwrap()
    };
    let message = plain.runs[0].user_message_id.as_str().to_owned();
    let has = |projection: &wire::ThreadProjection| {
        transcript(projection)
            .iter()
            .any(|item| item.id.as_str() == message)
    };
    assert!(!has(&run("cancelled", false)));
    assert!(has(&run("cancelled", true)), "stopped once it had started");
    assert!(has(&run("completed", true)));

    // T3 hides only the thread's own (`activeVisibleTurnItems`): one that came with a fork stays.
    let mut inherited = run("cancelled", false);
    for row in std::sync::Arc::make_mut(&mut inherited.visible_turn_items) {
        row.visibility = wire::TurnItemVisibility::Inherited;
    }
    assert!(has(&inherited));
}

#[test]
fn the_queue_lists_waiting_messages_in_order_with_what_can_be_done() {
    let queue = queue(&projection_with_a_queue());
    assert_eq!(queue.messages.len(), 1);
    let message = &queue.messages[0];
    assert!(message.run_id.ends_with("ordinal:3"));
    assert_eq!(
        message.message_id.as_str(),
        "f265edfc-64d1-4526-9e05-b88342f374d4"
    );
    // Redacted in the fixture; whatever the message says is what is shown.
    assert_eq!(message.text, "redacted");
    assert!(!queue.held);
    assert!(!queue.can_send_now, "a run is going");
}

#[test]
fn a_stopped_thread_can_send_a_queued_message_now_and_a_failure_holds_the_queue() {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    let runs = value["runs"].as_array_mut().unwrap();
    runs[2]["status"] = json!("queued");
    runs[2]["queueHeld"] = json!(true);
    let projection: wire::ThreadProjection = serde_json::from_value(value).unwrap();
    let queue = queue(&projection);
    assert!(queue.held);
    assert!(queue.can_send_now);
    assert!(!queue.can_promote);
}

#[test]
fn queued_messages_sort_by_position_then_ordinal() {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    let runs = value["runs"].as_array_mut().unwrap();
    runs[0]["status"] = json!("queued");
    runs[0]["queuePosition"] = json!(9);
    runs[2]["status"] = json!("queued");
    runs[2]["queuePosition"] = json!(3);
    let projection: wire::ThreadProjection = serde_json::from_value(value).unwrap();
    let order: Vec<String> = queue(&projection)
        .messages
        .iter()
        .map(|m| m.run_id.rsplit(':').next().unwrap().to_owned())
        .collect();
    // Position 3 (run 3) comes before position 9 (run 1), though run 1 is older.
    assert_eq!(order, ["3", "1"]);
}

#[test]
fn automatic_wake_ups_are_not_the_persons_queue() {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    value["runs"][5]["status"] = json!("queued");
    let projection: wire::ThreadProjection = serde_json::from_value(value).unwrap();
    assert!(queue(&projection).messages.is_empty());
}

#[test]
fn a_wake_is_told_once_its_run_starts() {
    use kiln_domain::pull_request_watch as watch;
    let url = "https://github.com/o/r/pull/7";
    let lint = watch::Check {
        name: "lint".into(),
        status: watch::CheckStatus::Failure,
        url: None,
        required: None,
        placeholder: false,
    };
    let report = watch::Report {
        changes: vec![watch::Change::ChecksFailed(vec![lint.clone()])],
        next: serde_json::from_value(json!({
            "startedAt": "2026-12-01T09:00:00Z", "headSha": "abc", "failedChecks": [],
            "passed": false, "passedChecks": [], "remarksThrough": "2026-12-01T09:00:00Z",
            "remarkIds": [], "conflicting": false, "wakes": 0,
        }))
        .unwrap(),
        exhausted: false,
    };
    let text = watch::watch_message(7, url, "main", Some("abc"), &report).text;
    let plain = projections().remove(0);
    let own_run = plain.runs[0].id.clone();
    let other_run = plain.runs[1].id.clone();
    let told = |source: Value, run: &wire::Run, status: &str, started: bool, in_run: &str| {
        let mut value = serde_json::to_value(&plain).unwrap();
        value["runs"][0]["status"] = json!(status);
        if !started {
            value["runs"][0]["startedAt"] = json!(null);
        }
        let messages = value["messages"].as_array_mut().unwrap();
        let message = messages
            .iter_mut()
            .find(|message| message["id"] == json!(run.user_message_id))
            .unwrap();
        message["text"] = json!(text);
        message["runId"] = json!(in_run);
        message["notification"] = source;
        watch_told(&serde_json::from_value(value).unwrap()).of_check(7, url, Some("abc"), &lint)
    };
    let monitor = json!({
        "source": {"kind": "monitor", "pullRequest": {
            "host": "github.com", "repository": "o/r", "number": 7,
            "watchStartedAt": "2026-12-01T09:00:00Z", "headSha": null,
        }},
        "outcome": "failed", "summary": "#7: checks failed",
    });
    let (run, own) = (&plain.runs[0], own_run.as_str());
    let state = |status, started, in_run| told(monitor.clone(), run, status, started, in_run);
    assert!(state("running", true, own));
    assert!(state("completed", true, own));
    assert!(state("cancelled", true, own), "stopped once it had started");
    assert!(!state("queued", false, own), "still waiting");
    assert!(!state("cancelled", false, own), "removed from the queue");
    assert!(!state("rolled_back", true, own), "the thread was rewound");
    // Steered into another run, which leaves its own behind.
    assert!(state("cancelled", false, other_run.as_str()));

    // Someone quoting a wake, and a monitor that isn't a pull request's.
    assert!(!told(json!(null), run, "running", true, own));
    let other = json!({"source": {"kind": "monitor"}, "outcome": "failed", "summary": "x"});
    assert!(!told(other, run, "running", true, own));
}

#[test]
fn steering_is_refused_by_a_provider_that_cannot_take_it() {
    let mut value = serde_json::to_value(projection_with_a_queue()).unwrap();
    let turns = &mut value["providerSessions"][0]["capabilities"]["turns"];
    turns["supportsActiveSteering"] = json!(false);
    turns["supportsSteeringByInterruptRestart"] = json!(false);
    let projection: wire::ThreadProjection = serde_json::from_value(value).unwrap();
    assert!(!queue(&projection).can_steer);
    assert!(!queue(&projection).can_promote);
}

// ---- scheduled tasks, from what a real T3 server sent -----------------------------------------

#[test]
fn a_real_servers_task_list_maps_to_rows_of_every_kind() {
    let path = format!(
        "{}/../../docs/reference/fixtures/ws/oracle/scheduled-tasks.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let frames: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let list: kiln_protocol::scheduled_task::ListResult =
        serde_json::from_value(frames["subscribe-final"].clone()).expect("the list decodes");
    let mapped = scheduled_tasks(&{
        let mut state = kiln_client::scheduled::ScheduledTasksState::default();
        state.apply(list);
        state
    });
    assert!(mapped.loaded);
    assert_eq!(mapped.time_zone.as_deref(), Some("Europe/Berlin"));
    assert_eq!(mapped.tasks.len(), 8);
    let find = |id: &str| mapped.tasks.iter().find(|t| t.id == id).unwrap();
    assert_eq!(
        find("t-interval").schedule,
        TaskSchedule::Interval { every_ms: 900_000 }
    );
    assert_eq!(
        find("t-fixed").schedule,
        TaskSchedule::FixedTime {
            time_of_day: "9:05".into(),
            weekdays: vec![1, 3]
        }
    );
    assert!(matches!(find("t-once").schedule, TaskSchedule::Once { .. }));
    assert!(find("t-hook").is_webhook());
    assert_eq!(find("t-hook").next_run_at, None);
    assert_eq!(find("t-continue").thread_mode, ThreadMode::FreshSession);
    assert_eq!(find("t-interval").thread_mode, ThreadMode::NewThread);
    assert_eq!(find("t-interval").runtime_mode, "full-access");
    assert_eq!(find("t-interval").model.model, "haiku");
    assert_eq!(find("t-interval").last_run, LastRun::Never);
    assert!(find("t-interval").next_run_at.is_some());
}

#[test]
fn a_subagent_item_is_a_task_card_with_its_turn() {
    let items = transcript(&projection_with_row(json!({
        "type": "subagent", "status": "running", "runId": "run-7",
        "title": "Fix the flaky test",
        "subagentId": "task-1", "origin": "app_owned", "driver": "codex",
        "providerInstanceId": "codex", "childThreadId": "t-child",
        "prompt": "Fix it\nfor real", "progress": "Running cargo test", "result": null,
    })));
    let [item] = &items[..] else {
        panic!("{items:?}")
    };
    assert_eq!(item.turn.run_id.as_deref(), Some("run-7"));
    let ItemKind::Task(card) = &item.kind else {
        panic!("{item:?}")
    };
    assert_eq!(card.subagent_id, "task-1");
    assert_eq!(card.title, "Fix the flaky test");
    assert_eq!(card.status, crate::model::SubagentStatus::Running);
    assert_eq!(card.child, Some(ThreadId::new("t-child")));
    assert!(card.app_owned);
    assert_eq!(card.detail.as_deref(), Some("Running cargo test"));
}

#[test]
fn a_dynamic_tool_keeps_its_name_input_and_output_for_its_label() {
    let items = transcript(&projection_with_row(json!({
        "type": "dynamic_tool", "status": "completed",
        "toolName": "mcp__t3-code__delegate_task",
        "input": {"title": "Fix it"}, "output": {"taskId": "task-1"},
    })));
    assert!(matches!(
        &items[..],
        [TranscriptItem { kind: ItemKind::ToolCall { call: crate::model::ToolCallKind::Dynamic {
            tool_name, input, output: Some(output) }, .. }, .. }]
            if tool_name == "mcp__t3-code__delegate_task"
                && input["title"] == "Fix it" && output["taskId"] == "task-1"
    ));
}

/// ORC6: an armed auto-resume for the thread's current limit shows when it resumes (T3's
/// `limitRecoveryScheduleState`); a later snooze of the user's pushes that out.
#[test]
fn an_armed_auto_resume_says_when_the_thread_resumes() {
    let at = |s: &str| s.parse::<kiln_protocol::time::Timestamp>().unwrap();
    let mut shell = shell().threads[0].clone();
    let run = shell
        .latest_run_id
        .clone()
        .unwrap_or_else(|| "run-1".into());
    shell.latest_run_id = Some(run.clone());
    shell.status = wire::ShellThreadStatus::Failed;
    shell.last_error_class = Some(Some(wire::ProviderFailureClass::UsageLimit));
    shell.usage_limit_reset_at = Some(Some("2026-01-03T09:00:00.000Z".into()));
    let recovery = |auto_resume: bool, reset_at: &str| wire::LimitRecovery {
        run_id: run.clone(),
        reset_at: reset_at.into(),
        auto_resume,
        snooze: Some(false),
        request_id: None,
    };
    assert_eq!(thread_shell(&shell, false).activity.resumes_at, None);

    shell.limit_recovery = Some(Some(recovery(true, "2026-01-03T09:00:00.000Z")));
    let reset = at("2026-01-03T09:00:00.000Z").as_datetime();
    assert_eq!(thread_shell(&shell, false).activity.resumes_at, Some(reset));

    shell.snoozed_until = Some(Some(at("2026-01-03T11:00:00.000Z")));
    assert_eq!(
        thread_shell(&shell, false).activity.resumes_at,
        Some(at("2026-01-03T11:00:00.000Z").as_datetime())
    );

    // Cancelled, or armed for an older reset: no resume.
    shell.limit_recovery = Some(Some(recovery(false, "2026-01-03T09:00:00.000Z")));
    assert_eq!(thread_shell(&shell, false).activity.resumes_at, None);
    shell.limit_recovery = Some(Some(recovery(true, "2026-01-02T09:00:00.000Z")));
    assert_eq!(thread_shell(&shell, false).activity.resumes_at, None);
}

#[test]
fn a_link_request_is_a_card_with_what_the_agent_asked() {
    let items = transcript(&projection_with_row(json!({
        "type": "link_request", "status": "waiting", "reason": "Run the tests on Linux",
        "hint": "linux", "requestedAccess": "auto", "linkStatus": "pending",
    })));
    let ItemKind::LinkRequest(card) = &items[0].kind else {
        panic!("{items:?}")
    };
    assert_eq!(
        *card,
        LinkCard {
            turn_item_id: "turn-item:row-1".into(),
            url: None,
            reason: "Run the tests on Linux".into(),
            environment_id: None,
            hint: Some("linux".into()),
            requested_access: Some(LinkAccess::Auto),
            status: LinkCardStatus::Pending,
            linked_label: None,
            linked_access: None,
            failure: None,
        }
    );
    let linked = transcript(&projection_with_row(json!({
        "type": "link_request", "status": "completed", "reason": "", "linkStatus": "linked",
        "linkedEnvironmentId": "env-b", "linkedLabel": "linux", "linkedAccess": "read-only",
    })));
    let ItemKind::LinkRequest(card) = &linked[0].kind else {
        panic!()
    };
    assert_eq!(card.status, LinkCardStatus::Linked);
    assert_eq!(card.outcome_line(), "Linked linux · Read only");
}

#[test]
fn answering_a_link_card_calls_peer_links_answer_request() {
    let link = link_answer_payload(
        "thread-1",
        "card-1",
        &LinkAnswer::Link {
            urls: vec!["http://100.64.0.5:3774".into()],
            pairing_code: "ABCD".into(),
            access: LinkAccess::Auto,
            environment_id: None,
            label: None,
        },
    );
    assert_eq!(
        link,
        json!({"threadId": "thread-1", "turnItemId": "card-1",
               "answer": {"type": "link", "urls": ["http://100.64.0.5:3774"],
                          "access": "auto", "pairingCode": "ABCD"}})
    );
    assert_eq!(
        link_answer_payload(
            "t",
            "c",
            &LinkAnswer::UseExisting {
                environment_id: "env-b".into()
            }
        )["answer"],
        json!({"type": "use-existing", "environmentId": "env-b"})
    );
    assert_eq!(
        link_answer_payload("t", "c", &LinkAnswer::Decline)["answer"],
        json!({"type": "decline"})
    );
    // The code never shows in logs.
    let debug = format!(
        "{:?}",
        LinkAnswer::Link {
            urls: vec![],
            pairing_code: "SECRET-CODE".into(),
            access: LinkAccess::Auto,
            environment_id: None,
            label: None,
        }
    );
    assert!(!debug.contains("SECRET-CODE"), "{debug}");
}

// ---- background work (BG1) ----------------------------------------------------------------

/// A projection with `runs` (ordinal, status), `items` (JSON bodies merged over a command item
/// of the fixture) and the active provider thread's background roster.
fn background_projection(
    runs: &[(u64, &str)],
    items: Vec<Value>,
    roster: Value,
) -> wire::ThreadProjection {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    let run = value["runs"][0].clone();
    value["runs"] = runs
        .iter()
        .map(|(ordinal, status)| {
            let mut run = run.clone();
            run["id"] = json!(format!("run-{ordinal}"));
            run["ordinal"] = json!(ordinal);
            run["status"] = json!(status);
            run
        })
        .collect();
    let template = value["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "command_execution")
        .unwrap()
        .clone();
    value["turnItems"] = items
        .into_iter()
        .map(|body| {
            let mut item = template.clone();
            let object = item.as_object_mut().unwrap();
            for key in ["input", "output", "exitCode"] {
                object.remove(key);
            }
            object.extend(body.as_object().unwrap().clone());
            item
        })
        .collect();
    let mut provider_thread = value["providerThreads"][0].clone();
    provider_thread["pendingBackgroundTasks"] = roster;
    value["thread"]["activeProviderThreadId"] = provider_thread["id"].clone();
    value["providerThreads"] = json!([provider_thread]);
    serde_json::from_value(value).unwrap()
}

/// T3's fixture item: `run-{ordinal}`'s running item, named by its native id.
fn background_item(ordinal: u64, kind: &str, native_id: &str, input: &str) -> Value {
    json!({
        "id": format!("item-{native_id}"), "type": kind, "status": "running", "title": null,
        "runId": format!("run-{ordinal}"),
        "nativeItemRef": {"driver": "claudeAgent", "nativeId": native_id, "strength": "strong"},
        "input": input, "startedAt": "2026-12-05T10:00:00.000Z",
        // Subagent fields (ignored by other kinds).
        "subagentId": format!("node-{native_id}"), "origin": "provider_native",
        "driver": "claudeAgent", "providerInstanceId": "claudeAgent", "childThreadId": null,
        "prompt": "", "result": null, "toolName": null,
    })
}

fn background_ids(projection: &wire::ThreadProjection) -> Vec<(String, BackgroundKind)> {
    background_work(projection)
        .into_iter()
        .map(|task| (task.task_id, task.kind))
        .collect()
}

#[test]
fn an_earlier_runs_background_shell_stays_listed_while_a_follow_up_runs_a_foreground_command() {
    for follow_up in ["queued", "preparing", "running"] {
        let projection = background_projection(
            &[(1, "completed"), (2, follow_up)],
            vec![
                background_item(1, "command_execution", "shell-1", "sleep 600"),
                background_item(2, "command_execution", "shell-2", "sleep 15"),
            ],
            json!([]),
        );
        let tasks = background_work(&projection);
        assert_eq!(tasks.len(), 1, "{follow_up}");
        assert_eq!(tasks[0].task_id, "shell-1");
        assert_eq!(tasks[0].kind, BackgroundKind::Command);
        assert_eq!(tasks[0].description.as_deref(), Some("sleep 600"));
    }
}

#[test]
fn a_live_runs_child_on_the_provider_roster_is_not_background() {
    let mut child_1 = background_item(1, "subagent", "child-session-1", "");
    child_1["prompt"] = json!("child 1");
    let mut child_2 = background_item(2, "subagent", "child-session-2", "");
    child_2["prompt"] = json!("child 2");
    let projection = background_projection(
        &[(1, "completed"), (2, "running")],
        vec![child_1, child_2],
        json!([
            {"taskId": "child-session-1", "kind": "subagent"},
            {"taskId": "child-session-2", "kind": "subagent"},
        ]),
    );
    assert_eq!(
        background_ids(&projection),
        [("child-session-1".to_owned(), BackgroundKind::Subagent)]
    );
}

#[test]
fn an_earlier_runs_roster_only_monitor_stays_while_a_follow_up_runs() {
    let mut launch = background_item(1, "dynamic_tool", "toolu-monitor", "");
    launch["status"] = json!("completed");
    let projection = background_projection(
        &[(1, "completed"), (2, "running")],
        vec![
            launch,
            background_item(2, "command_execution", "shell-2", "sleep 15"),
        ],
        json!([{"taskId": "b1htjkjev", "kind": "monitor"}]),
    );
    assert_eq!(
        background_ids(&projection),
        [("b1htjkjev".to_owned(), BackgroundKind::Monitor)]
    );
}

#[test]
fn the_roster_stays_while_a_follow_up_only_waits_in_the_queue() {
    let projection = background_projection(
        &[(1, "waiting"), (2, "queued")],
        vec![],
        json!([{"taskId": "task-1", "kind": "background_task"}]),
    );
    assert_eq!(
        background_ids(&projection),
        [("task-1".to_owned(), BackgroundKind::BackgroundTask)]
    );
}

#[test]
fn nothing_is_background_before_any_run_settles() {
    let projection = background_projection(
        &[(1, "running")],
        vec![background_item(
            1,
            "command_execution",
            "shell-1",
            "sleep 600",
        )],
        json!([{"taskId": "bg-1", "kind": "command"}]),
    );
    assert!(background_work(&projection).is_empty());
}

/// A roster task finds the turn item that started it (by native id): its start for the elapsed
/// time, its command, and its output while it runs (`backgroundWorkNowItem`,
/// `BackgroundWorkDetails`).
#[test]
fn a_roster_task_reads_its_start_command_and_running_output_from_its_item() {
    let mut launch = background_item(1, "command_execution", "toolu-dev", "npm run dev");
    launch["output"] = json!("ready on :3000\n");
    let projection = background_projection(
        &[(1, "completed")],
        vec![launch.clone()],
        json!([{"taskId": "toolu-dev", "kind": "command", "description": " npm run dev ",
            "awaited": true}]),
    );
    let tasks = background_work(&projection);
    assert_eq!(
        tasks,
        [BackgroundTask {
            task_id: "toolu-dev".into(),
            kind: BackgroundKind::Command,
            description: Some("npm run dev".into()),
            awaited: true,
            command: Some("npm run dev".into()),
            started_at: Some("2026-12-05T10:00:00Z".parse().unwrap()),
            output: Some("ready on :3000\n".into()),
            activity: None,
        }]
    );

    // Once its item finished, T3 streams no output for it.
    launch["status"] = json!("completed");
    let projection = background_projection(
        &[(1, "completed")],
        vec![launch],
        json!([{"taskId": "bg-dev", "kind": "command", "nativeItemId": "toolu-dev"}]),
    );
    assert_eq!(background_work(&projection)[0].output, None);
}

#[test]
fn a_subagent_carries_its_progress() {
    let mut child = background_item(1, "subagent", "child-1", "");
    child["prompt"] = json!("Review the diff");
    child["progress"] = json!("Reading src/lib.rs");
    child["updatedAt"] = json!("2026-12-05T10:02:00.000Z");
    let projection = background_projection(&[(1, "completed")], vec![child], json!([]));
    let tasks = background_work(&projection);
    assert_eq!(tasks[0].description.as_deref(), Some("Review the diff"));
    assert_eq!(
        tasks[0].activity,
        Some((
            "Reading src/lib.rs".into(),
            "2026-12-05T10:02:00Z".parse().unwrap()
        ))
    );
}

// ---- forks ------------------------------------------------------------------------------------

/// A fork of `thr-src`: the source's prompt, the fork marker, then the fork's own prompt.
fn fork_projection() -> wire::ThreadProjection {
    let prompt = |id: &str, run: u64| {
        json!({"id": id, "runId": format!("run-{run}"), "ordinal": run * 10, "status": "completed",
            "type": "user_message", "messageId": format!("m-{id}"), "text": id,
            "inputIntent": "turn_start", "attachments": [], "createdBy": "user", "creationSource": "web"})
    };
    let mut value = serde_json::to_value(limit_projection(
        &[(1, "completed")],
        vec![
            prompt("theirs", 9),
            json!({"id": "marker", "runId": null, "ordinal": 0, "status": "completed",
                "type": "fork", "targetThreadId": "thr-fork",
                "source": {"type": "run", "threadId": "thr-src", "runId": "run-9"}}),
            prompt("mine", 1),
        ],
    ))
    .unwrap();
    value["visibleTurnItems"][0]["visibility"] = json!("inherited");
    value["visibleTurnItems"][1]["visibility"] = json!("synthetic");
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_fork_marker_maps_to_the_thread_it_came_from() {
    let rows = transcript(&fork_projection());
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[1].kind,
        ItemKind::Fork {
            source: ThreadId::new("thr-src")
        }
    );
}

#[test]
fn an_inherited_prompt_is_no_place_to_rewind_to() {
    let mut value = serde_json::to_value(fork_projection()).unwrap();
    let mut start = serde_json::to_value(&projections()[0]).unwrap()["checkpoints"][0].clone();
    start["ordinalWithinScope"] = json!(0);
    start["appRunOrdinal"] = Value::Null;
    start["runId"] = Value::Null;
    start["status"] = json!("ready");
    value["checkpoints"] = json!([start]);
    value["checkpointScopes"] =
        serde_json::to_value(&projections()[0]).unwrap()["checkpointScopes"].clone();
    let reverts = checkpoints(&serde_json::from_value(value).unwrap()).reverts;
    assert!(
        !reverts.contains_key(&ItemId::new("m-theirs")),
        "{reverts:?}"
    );
    assert_eq!(reverts.get(&ItemId::new("m-mine")).map(|r| r.turn), Some(0));
}

// ---- usage-limit rows (BG1) -------------------------------------------------------------------

/// A thread whose `runs` (ordinal, status) have root nodes `root-{n}`, and whose timeline is
/// `items` (bodies merged over a fixture item; `ordinal` orders them).
fn limit_projection(runs: &[(u64, &str)], items: Vec<Value>) -> wire::ThreadProjection {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    let run = value["runs"][0].clone();
    value["runs"] = runs
        .iter()
        .map(|(ordinal, status)| {
            let mut run = run.clone();
            run["id"] = json!(format!("run-{ordinal}"));
            run["ordinal"] = json!(ordinal);
            run["status"] = json!(status);
            run["rootNodeId"] = json!(format!("root-{ordinal}"));
            run
        })
        .collect();
    let template = value["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "command_execution")
        .unwrap()
        .clone();
    let items: Vec<Value> = items
        .into_iter()
        .map(|body| {
            let mut item = template.clone();
            let object = item.as_object_mut().unwrap();
            for key in ["input", "output", "exitCode"] {
                object.remove(key);
            }
            object.insert("parentItemId".into(), Value::Null);
            object.insert("nativeItemRef".into(), Value::Null);
            object.extend(body.as_object().unwrap().clone());
            item
        })
        .collect();
    value["visibleTurnItems"] = items
        .iter()
        .enumerate()
        .map(|(position, item)| {
            json!({"position": position, "visibility": "local",
                "sourceThreadId": item["threadId"], "sourceItemId": item["id"], "item": item})
        })
        .collect();
    value["turnItems"] = json!(items);
    serde_json::from_value(value).unwrap()
}

fn limit_rows(run: u64, turn: &str) -> Vec<Value> {
    let base = |id: &str, ordinal: u64| {
        json!({"id": id, "runId": format!("run-{run}"), "nodeId": format!("root-{run}"),
            "providerTurnId": turn, "ordinal": ordinal, "status": "completed", "title": null})
    };
    let merge = |mut a: Value, b: Value| {
        a.as_object_mut()
            .unwrap()
            .extend(b.as_object().unwrap().clone());
        a
    };
    let failure = json!({"class": "usage_limit", "code": "api_error_429", "retryable": true,
        "message": "Claude API rate limit reached. Try again later.",
        "resetAt": "2026-11-29T05:20:00.000Z"});
    vec![
        merge(
            base("progress", run * 10),
            json!({"type": "assistant_message", "messageId": "m-progress",
                "text": "Looking at the tests.", "streaming": false}),
        ),
        merge(
            base("notice", run * 10 + 1),
            json!({"type": "system_notice", "message": "Claude usage limit reached.",
                "nativeItemRef": {"driver": "claudeAgent",
                    "nativeId": format!("usage-limit:{turn}:five_hour:1795911600"), "strength": "weak"}}),
        ),
        merge(
            base("hit", run * 10 + 2),
            json!({"type": "assistant_message", "messageId": "m-hit",
                "text": "You've hit your 5-hour limit · resets 6:20am (Europe/Berlin)",
                "streaming": false}),
        ),
        // A Kiln thread from before BG1 holds the failure twice.
        merge(
            base("adapter-error", run * 10 + 3),
            json!({"type": "error", "failure": failure}),
        ),
        merge(
            base("run-error", run * 10 + 4),
            json!({"type": "error", "status": "failed", "title": "Usage limit reached",
                "failure": failure}),
        ),
    ]
}

fn ids(items: &[TranscriptItem]) -> Vec<&str> {
    items.iter().map(|item| item.id.as_str()).collect()
}

/// T3's `deriveUsageLimitNoticeRows`: while a run's usage limit holds the thread, the banner
/// above the composer says so, and the rows repeating it (the run's limit failures, Claude's pause
/// notices and its own limit message) are hidden. They return once another run executes.
#[test]
fn a_held_usage_limit_hides_the_rows_that_repeat_it() {
    let projection = limit_projection(&[(1, "failed")], limit_rows(1, "turn-1"));
    let items = transcript(&projection);
    // T3 hides `failed` rows; the `completed` copy only Kiln wrote before BG1 goes too.
    assert_eq!(ids(&items), ["m-progress"]);

    let mut later = limit_rows(1, "turn-1");
    later.push(
        json!({"id": "next", "type": "assistant_message", "runId": "run-2",
        "nodeId": "root-2", "providerTurnId": "turn-2", "ordinal": 30, "status": "completed",
        "title": null, "messageId": "m-next", "text": "Done.", "streaming": false}),
    );
    let projection = limit_projection(&[(1, "failed"), (2, "completed")], later);
    assert_eq!(
        ids(&transcript(&projection)),
        [
            "m-progress",
            "notice",
            "m-hit",
            "adapter-error",
            "run-error",
            "m-next"
        ]
    );
}

#[test]
fn a_notice_with_mcp_sign_in_is_a_sign_in_card_not_an_error() {
    // The shape MSI1 raises: no `level`, `mcpSignIn` names the server.
    let items = transcript(&projection_with_row(json!({
        "type": "system_notice", "status": "completed",
        "title": "MCP server linear needs a sign-in",
        "message": "The linear MCP server needs a sign-in before Claude can use it.",
        "mcpSignIn": {"server": "linear"},
    })));
    assert_eq!(items.len(), 1, "{items:?}");
    let ItemKind::McpSignIn(card) = &items[0].kind else {
        panic!("{items:?}")
    };
    assert_eq!(card.server, "linear");
    assert_eq!(card.title(), "Sign in to linear");
    assert_eq!(card.signed_in_line(), "Signed in to linear");
}

#[test]
fn mcp_sign_in_calls_the_provider_rpcs_and_shows_the_servers_detail() {
    use kiln_client::environment::MutationError;
    assert_eq!(
        mcp_sign_in_rpc("thread-1", "pt-1", "linear", None),
        (
            "provider.mcpSignIn.start",
            json!({"threadId": "thread-1", "providerThreadId": "pt-1", "server": "linear"})
        )
    );
    assert_eq!(
        mcp_sign_in_rpc("thread-1", "pt-1", "linear", Some("localhost:1/cb")),
        (
            "provider.mcpSignIn.complete",
            json!({"threadId": "thread-1", "providerThreadId": "pt-1", "server": "linear",
                   "callbackUrl": "localhost:1/cb"})
        )
    );
    assert_eq!(
        mcp_sign_in_authorization_url(
            &json!({"authorizationUrl": "https://x/auth", "signedInAt": null})
        ),
        Some("https://x/auth".into())
    );
    assert_eq!(
        mcp_sign_in_authorization_url(&json!({"authorizationUrl": null, "signedInAt": "t"})),
        None
    );
    // A typed failure (frame shape from the MSI1 oracle test).
    let rejected = MutationError::Rejected {
        message: "x".into(),
        error: json!({"_tag": "ProviderMcpSignInError", "server": "linear",
            "detail": "That isn't an address. Paste the whole address from your browser."}),
    };
    assert_eq!(
        mcp_sign_in_error("linear", &rejected),
        "That isn't an address. Paste the whole address from your browser."
    );
    assert_eq!(
        mcp_sign_in_error("linear", &MutationError::Defect(json!("boom"))),
        "Couldn't sign in to linear."
    );
}

// ---- provider-native subagents (SUB1) --------------------------------------------------------

/// A thread as the server makes one for a provider's own subagent, with `nodes` (each a
/// `root_turn` with the given run id and status).
fn native_subagent(nodes: &[(Option<&str>, &str)]) -> wire::ThreadProjection {
    let mut value = serde_json::to_value(&projections()[0]).unwrap();
    value["thread"]["lineage"]["relationshipToParent"] = json!("subagent");
    value["thread"]["creationSource"] = json!("provider");
    let template = value["nodes"][0].clone();
    value["nodes"] = nodes
        .iter()
        .enumerate()
        .map(|(i, (run, status))| {
            let mut node = template.clone();
            node["id"] = json!(format!("node:{i}"));
            node["kind"] = json!("root_turn");
            node["runId"] = json!(run);
            node["status"] = json!(status);
            node["startedAt"] = json!("2026-01-01T00:00:00.000Z");
            node["completedAt"] = json!(null);
            node
        })
        .collect();
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_provider_native_subagents_work_is_its_last_runless_root_turn() {
    use crate::model::subagent_bar::SubagentState;
    let state = |p: &wire::ThreadProjection| subagent_run(p).map(|run| run.state);
    assert_eq!(state(&native_subagent(&[])), None, "Starting");
    assert_eq!(
        state(&native_subagent(&[(None, "completed"), (None, "running")])),
        Some(SubagentState::Working)
    );
    assert_eq!(
        state(&native_subagent(&[
            (None, "pending"),
            (Some("run:1"), "running")
        ])),
        Some(SubagentState::Working),
        "a run's root is not the subagent's"
    );
    assert_eq!(
        state(&native_subagent(&[(None, "rolled_back")])),
        Some(SubagentState::Cancelled)
    );
    let run = subagent_run(&native_subagent(&[(None, "interrupted")])).unwrap();
    assert_eq!(run.state, SubagentState::Interrupted);
    assert!(run.started_at.is_some());

    // Any other thread has a composer, not the bar.
    assert_eq!(subagent_run(&projections()[0]), None);
}

#[test]
fn a_subagent_thread_its_provider_made_is_provider_native() {
    let mut shell = shell().threads[0].clone();
    shell.lineage.relationship_to_parent = Some(wire::ThreadRelationship::Subagent);
    assert!(!thread_shell(&shell, false).lineage.provider_native());
    shell.creation_source = wire::CreationSource::Provider;
    assert!(thread_shell(&shell, false).lineage.provider_native());
}

#[test]
fn a_merge_back_uses_the_title_from_its_handoff_item() {
    let projection = projection_with_row(json!({
        "type": "handoff", "status": "completed", "title": "Merge-back context",
        "contextHandoffId": "h", "fromProviderThreadIds": ["fork-provider-thread"],
        "toProviderThreadId": "pt", "fromProviderInstanceIds": ["codex"],
        "toProviderInstanceId": "codex", "strategy": "fork_delta_summary",
    }));
    assert!(matches!(
        transcript(&projection).as_slice(),
        [TranscriptItem { kind: ItemKind::Handoff { title: Some(title), .. }, .. }]
            if title == "Merge-back context"
    ));
}

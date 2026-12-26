//! Terminal threads (Kiln-only): a thread whose agent is Claude Code's own CLI, run by the server
//! in the thread's reserved terminal.

mod support;

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use support::claude_cli::{ClaudeCli, Launch, launch_input};
use support::fake_provider::{FakeProvider, hold_at};
use support::mcp::Mcp;
use support::{Harness, Rpc, notices};

const REFUSAL: &str = "This thread runs in the terminal. Open its terminal to reply.";

fn id(launched: &Value) -> String {
    launched["threadId"].as_str().unwrap().to_owned()
}

async fn surface(rpc: &mut Rpc, thread_id: &str) -> Value {
    rpc.ok(
        "kiln.terminalThreads.surface",
        json!({"threadId": thread_id}),
    )
    .await["surface"]
        .clone()
}

async fn projection(rpc: &mut Rpc, thread_id: &str) -> Value {
    rpc.ok(
        "orchestration.getThreadProjection",
        json!({"threadId": thread_id}),
    )
    .await
}

async fn dispatch(rpc: &mut Rpc, command: Value) -> Result<Value, Value> {
    rpc.call("orchestration.dispatchCommand", command).await
}

/// The snapshot of the thread's terminal once its CLI has ended.
async fn ended(cli: &ClaudeCli, rpc: &mut Rpc, thread_id: &str) -> Value {
    for _ in 0..500 {
        let (stream, snapshot) = cli.attach(rpc, thread_id).await;
        rpc.interrupt(stream).await;
        if snapshot["status"] != "running" {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the CLI never ended");
}

fn canonical(path: &Path) -> std::path::PathBuf {
    path.canonicalize().unwrap()
}

/// The prompt a launch gave the CLI: what follows `--`.
fn prompt(launch: &Launch) -> Option<&str> {
    let at = launch.args.iter().position(|argument| argument == "--")?;
    assert_eq!(launch.args.len(), at + 2, "{:?}", launch.args);
    Some(&launch.args[at + 1])
}

#[tokio::test]
async fn a_terminal_thread_runs_the_cli_with_its_first_message() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let launched = cli
        .create(
            &mut rpc,
            "c",
            json!({"initialMessage": "--fix the tests\nplease",
                   "modelSelection": {"instanceId": "claude-work", "model": "claude-opus-5-5",
                                      "options": [{"id": "effort", "value": "high"}]},
                   "runtimeMode": "auto-accept-edits"}),
        )
        .await;
    assert_eq!(launched["resumed"], false);
    assert_eq!(launched.get("startError"), None);
    let thread = id(&launched);

    let launch = cli.launch(1).await;
    assert_eq!(launch.cwd, canonical(cli.repo.path()));
    assert_eq!(launch.option("--model"), Some("claude-opus-5-5"));
    assert_eq!(launch.option("--effort"), Some("high"));
    assert_eq!(launch.option("--permission-mode"), Some("acceptEdits"));
    let session = launch.option("--session-id").unwrap();
    assert!(uuid::Uuid::parse_str(session).is_ok(), "{session}");
    assert!(launch.has("--chrome"), "the instance's own arguments");
    assert_eq!(launch.var("KILN_TEST_ACCOUNT"), Some("work"));
    assert_eq!(launch.var("T3CODE_THREAD_ID"), Some(thread.as_str()));
    // It is the user's CLI, not one an SDK drives.
    assert_eq!(launch.var("CLAUDE_CODE_ENTRYPOINT"), None);
    assert_eq!(prompt(&launch), Some("--fix the tests\nplease"));

    // Any client can use it, with nobody connected in between.
    drop(rpc);
    let mut rpc = cli.harness.rpc().await;
    let (stream, snapshot) = cli.attach(&mut rpc, &thread).await;
    assert_eq!(snapshot["pid"], launch.pid);
    assert_eq!(snapshot["label"], "Claude Code");
    launch.tell("read line; echo \"got:$line\"");
    rpc.ok(
        "terminal.write",
        json!({"threadId": thread, "terminalId": "agent", "data": "hello\n"}),
    )
    .await;
    rpc.next_matching(stream, |item| {
        item["data"]
            .as_str()
            .is_some_and(|data| data.contains("got:hello"))
    })
    .await;

    assert_eq!(surface(&mut rpc, &thread).await, "terminal");
    let shown = projection(&mut rpc, &thread).await;
    assert_eq!(shown["thread"]["createdBy"], "user");
    assert_eq!(shown["thread"]["title"], "In the terminal");
    assert!(
        std::fs::read_dir(cli.config.path())
            .unwrap()
            .next()
            .is_none(),
        "the user's configuration was written to"
    );
    // Still a Terminal thread after a restart.
    let cli = cli.restart().await;
    launch.gone().await;
    assert_eq!(
        surface(&mut cli.harness.rpc().await, &thread).await,
        "terminal"
    );
}

#[tokio::test]
async fn without_a_message_the_cli_opens_at_its_prompt() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    cli.create(&mut rpc, "none", json!({})).await;
    cli.create(&mut rpc, "blank", json!({"initialMessage": " \n "}))
        .await;
    let (second, first) = (cli.launch(2).await, cli.launch(1).await);
    assert_eq!((prompt(&first), prompt(&second)), (None, None));
    assert_ne!(
        first.option("--session-id"),
        second.option("--session-id"),
        "each thread has its own session"
    );
    assert_eq!(first.option("--permission-mode"), Some("default"));
    assert_eq!(first.var("KILN_TEST_ACCOUNT"), Some("first"));
}

#[tokio::test]
async fn settings_for_one_launch_are_in_a_file_only_the_user_can_read() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let launched = cli
        .create(
            &mut rpc,
            "c",
            json!({"modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5",
                                      "options": [{"id": "thinking", "value": false}]}}),
        )
        .await;
    let launch = cli.launch(1).await;
    let (settings, modes) = launch.private_file("--settings");
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(settings["alwaysThinkingEnabled"], false);
    assert_eq!(modes, ["drwx------", "-rw-------"]);

    let path = Path::new(launch.option("--settings").unwrap()).to_owned();
    assert!(path.exists());
    launch.tell("exit 0");
    ended(&cli, &mut rpc, &id(&launched)).await;
    for _ in 0..200 {
        if !path.parent().unwrap().exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the launch's files outlived it");
}

#[tokio::test]
async fn it_starts_in_a_new_worktree_once_that_is_set_up() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let script = |command: &str| {
        json!({"type": "project.update", "commandId": command, "projectId": "project-1",
               "scripts": [{"id": "setup", "name": "Setup", "command": command, "icon": "play",
                            "runOnWorktreeCreate": true}]})
    };
    let worktree = |branch: &str| json!({"workspaceStrategy": {"type": "worktree", "baseRef": "main", "branch": branch}});
    rpc.ok("projects.mutate", script("echo done > set-up"))
        .await;
    let thread = id(&cli.create(&mut rpc, "c", worktree("feature/one")).await);
    let launch = cli.launch(1).await;
    let shown = projection(&mut rpc, &thread).await;
    let path = Path::new(shown["thread"]["worktreePath"].as_str().unwrap());
    assert_eq!(launch.cwd, canonical(path));
    assert_ne!(launch.cwd, canonical(cli.repo.path()));
    assert!(path.join("set-up").exists());
    assert_eq!(shown["thread"]["branch"], "feature/one");

    // One that cannot be set up leaves nothing behind.
    rpc.ok("projects.mutate", script("echo broken; exit 3"))
        .await;
    let error = rpc
        .call(
            "kiln.terminalThreads.launch",
            launch_input("d", worktree("feature/two")),
        )
        .await
        .unwrap_err();
    let error = &error["cause"][0]["error"];
    assert_eq!(error["_tag"], "KilnTerminalThreadError");
    assert!(
        error["message"].as_str().unwrap().contains("broken"),
        "{error}"
    );
    assert_eq!(cli.launches().len(), 1);
    let left = std::process::Command::new("git")
        .args(["branch", "--list", "feature/two"])
        .current_dir(cli.repo.path())
        .output()
        .unwrap();
    assert!(left.stdout.is_empty(), "{left:?}");
}

#[tokio::test]
async fn messages_from_elsewhere_are_refused_and_never_queued() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    let launch = cli.launch(1).await;
    for (n, mode) in ["start_immediately", "queue_after_active"]
        .iter()
        .enumerate()
    {
        let error = dispatch(
            &mut rpc,
            json!({"type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
                   "commandId": format!("send-{n}"), "threadId": thread,
                   "messageId": format!("message-{n}"), "text": "hello", "attachments": [],
                   "dispatchMode": {"type": mode}}),
        )
        .await
        .unwrap_err();
        let error = &error["cause"][0]["error"];
        assert_eq!(error["_tag"], "OrchestrationV2DispatchCommandError");
        assert_eq!(error["message"], REFUSAL);
    }

    // Another thread's agent.
    let mut mcp = agent(&cli.harness, &thread).await;
    let error = mcp
        .tool(
            "t3_thread_send",
            json!({"threadId": thread, "message": "hi"}),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains(REFUSAL), "{error}");

    let shown = projection(&mut rpc, &thread).await;
    assert_eq!(shown["runs"], json!([]));
    assert_eq!(shown["messages"], json!([]));
    assert_eq!(cli.sessions(), 0);
    assert!(launch.alive());
}

#[tokio::test]
async fn rewinding_and_picking_a_model_are_refused_with_what_to_do_instead() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    let model = |instance: &str| json!({"instanceId": instance, "model": "claude-opus-5-5"});
    for (n, (kind, fields, says)) in [
        (
            "checkpoint.rollback",
            json!({"scopeId": "s", "checkpointId": "c"}),
            "rewind",
        ),
        (
            "thread.model-selection.set",
            json!({"modelSelection": model("claudeAgent")}),
            "change the model",
        ),
        (
            "provider.switch",
            json!({"modelSelection": model("codex")}),
            "provider can't be changed",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut command = json!({"type": kind, "commandId": format!("x-{n}"), "threadId": thread});
        command
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        let error = dispatch(&mut rpc, command).await.unwrap_err();
        let message = error["cause"][0]["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("This thread runs in the terminal.") && message.contains(says),
            "{kind}: {message}"
        );
    }

    let shown = projection(&mut rpc, &thread).await;
    assert_eq!(
        shown["thread"]["modelSelection"]["model"],
        "claude-haiku-5-5"
    );
}

/// An agent in a Chat thread beside `thread`, as its MCP client.
async fn agent(harness: &Harness, thread: &str) -> Mcp {
    let grant = kiln_mcp::TokenGrant::new(
        harness.server.orchestrator().environment_id(),
        kiln_mcp::ThreadCaller {
            thread_id: thread.into(),
            project_id: "project-1".into(),
            provider_session_id: "provider-session:test".into(),
        },
        kiln_mcp::Modes {
            runtime_mode: kiln_protocol::orchestration::RuntimeMode::FullAccess,
            interaction_mode: kiln_protocol::orchestration::InteractionMode::Default,
        },
    );
    let issued = harness.server.orchestrator().mcp_tokens().issue(grant);
    Mcp::connect(&harness.url("/mcp"), &issued.authorization_header).await
}

#[tokio::test]
async fn agents_only_ever_start_chat_threads() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    cli.launch(1).await;
    let mut mcp = agent(&cli.harness, &thread).await;
    let launched = mcp
        .tool("t3_thread_launch", json!({"title": "Child"}))
        .await
        .unwrap();
    let created = mcp
        .tool("create_threads", json!({"threads": [{"title": "Other"}]}))
        .await
        .unwrap();
    let mut threads = vec![id(&launched), id(&created["threads"][0])];
    // Asking for another surface is refused, or ignored where unknown fields are.
    let asked = mcp
        .tool(
            "t3_thread_launch",
            json!({"title": "Child", "surface": "terminal"}),
        )
        .await;
    assert_eq!(asked.unwrap_or_default(), Value::Null);
    let asked = mcp
        .tool(
            "create_threads",
            json!({"threads": [{"title": "Other", "surface": "terminal"}]}),
        )
        .await
        .unwrap();
    threads.push(id(&asked["threads"][0]));
    // Nor can T3's own launch ask for one.
    let mut chat = launch_input(
        "chat",
        json!({"surface": "terminal", "terminalSession": "x"}),
    );
    chat["title"] = json!("Chat");
    threads.push(id(&rpc.ok("orchestration.launchThread", chat).await));
    for thread in threads {
        assert_eq!(surface(&mut rpc, &thread).await, "chat");
    }
    let tools = mcp.tools().await.to_string();
    assert!(tools.contains("create_threads"));
    assert!(!tools.contains("\"surface\":"), "a tool offers a surface");
    cli.launch(1).await;
    assert_eq!(cli.launches().len(), 1);
}

#[tokio::test]
async fn when_the_cli_exits_the_thread_and_its_last_output_stay() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    let launch = cli.launch(1).await;
    launch.tell("echo last words; exit 3");
    let snapshot = ended(&cli, &mut rpc, &thread).await;
    assert_eq!(snapshot["status"], "exited");
    assert_eq!(snapshot["exitCode"], 3);
    let history = snapshot["history"].as_str().unwrap();
    assert!(history.ends_with("last words\r\n"), "{history:?}");
    let shown = projection(&mut rpc, &thread).await;
    assert_eq!(shown["thread"]["archivedAt"], Value::Null);
    assert_eq!(shown["thread"]["deletedAt"], Value::Null);
    assert_eq!(surface(&mut rpc, &thread).await, "terminal");
    assert_eq!(cli.launches().len(), 1);
}

#[tokio::test]
async fn archiving_or_deleting_the_thread_ends_the_cli_and_settling_does_not() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let archived = id(&cli.create(&mut rpc, "a", json!({})).await);
    let first = cli.launch(1).await;
    let deleted = id(&cli.create(&mut rpc, "d", json!({})).await);
    let second = cli.launch(2).await;
    let command = |kind: &str, thread: &str| json!({"type": kind, "commandId": format!("{kind}:{thread}"), "threadId": thread});
    let with = |mut command: Value, field: &str, value: Value| {
        command[field] = value;
        command
    };
    for thread in [&archived, &deleted] {
        for command in [
            with(
                command("thread.snooze", thread),
                "snoozedUntil",
                json!("2099-01-01T00:00:00.000Z"),
            ),
            with(command("thread.unsnooze", thread), "reason", json!("user")),
            command("thread.settle", thread),
            // T3's clients tidy away drafts nobody used; this thread's CLI is in use.
            with(
                command("thread.delete", thread),
                "onlyIfUnused",
                json!(true),
            ),
        ] {
            dispatch(&mut rpc, command).await.unwrap();
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(first.alive() && second.alive());

    dispatch(&mut rpc, command("thread.archive", &archived))
        .await
        .unwrap();
    first.gone().await;
    let snapshot = ended(&cli, &mut rpc, &archived).await;
    assert!(
        snapshot["history"]
            .as_str()
            .unwrap()
            .contains("stand-in claude"),
        "{snapshot}"
    );
    assert!(second.alive());

    let mut delete = command("thread.delete", &deleted);
    delete["commandId"] = json!("really");
    dispatch(&mut rpc, delete).await.unwrap();
    second.gone().await;
    let gone = rpc
        .subscribe(
            "terminal.attach",
            json!({"threadId": deleted, "terminalId": "agent"}),
        )
        .await;
    assert_eq!(
        rpc.exit(gone).await["cause"][0]["error"]["_tag"],
        "TerminalSessionLookupError"
    );
}

#[tokio::test]
async fn clients_can_tell_where_a_terminal_thread_is_possible() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(
        config["environment"]["capabilities"]["kilnTerminalThreads"],
        json!({"drivers": ["claudeAgent"]})
    );

    let codex = json!({"threadId": "wanted",
                       "modelSelection": {"instanceId": "codex", "model": "fake-model"}});
    let error = rpc
        .call("kiln.terminalThreads.launch", launch_input("c", codex))
        .await
        .unwrap_err();
    let error = &error["cause"][0]["error"];
    assert_eq!(error["_tag"], "KilnTerminalThreadError");
    assert_eq!(
        error["message"], "Terminal threads are not available for this provider.",
        "{error}"
    );
    for (method, input) in [
        (
            "orchestration.getThreadProjection",
            json!({"threadId": "wanted"}),
        ),
        (
            "kiln.terminalThreads.surface",
            json!({"threadId": "wanted"}),
        ),
    ] {
        assert!(rpc.call(method, input).await.is_err(), "{method}");
    }
}

#[tokio::test]
async fn a_repeated_launch_starts_one_cli_and_a_chat_thread_stays_one() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let first = cli.create(&mut rpc, "c", json!({})).await;
    cli.launch(1).await;
    let again = cli.create(&mut rpc, "c", json!({})).await;
    assert_eq!(again["threadId"], first["threadId"]);
    assert_eq!(again["resumed"], true);

    let chat = launch_input("chat", json!({"threadId": "chat-1"}));
    rpc.ok("orchestration.launchThread", chat).await;
    assert_eq!(surface(&mut rpc, "chat-1").await, "chat");
    // By its id, and by the command that made it.
    for command in ["other", "chat"] {
        let input = launch_input(command, json!({"threadId": "chat-1"}));
        assert!(
            rpc.call("kiln.terminalThreads.launch", input)
                .await
                .is_err()
        );
    }
    assert_eq!(surface(&mut rpc, "chat-1").await, "chat");
    assert_eq!(cli.launches().len(), 1);
}

#[tokio::test]
async fn a_cli_that_cannot_start_leaves_a_terminal_thread_that_says_why() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    std::fs::remove_dir_all(cli.repo.path()).unwrap();
    let launched = cli.create(&mut rpc, "c", json!({})).await;
    let why = launched["startError"].as_str().unwrap();
    assert!(
        why.contains(cli.repo.path().file_name().unwrap().to_str().unwrap()),
        "{why}"
    );
    assert_eq!(surface(&mut rpc, &id(&launched)).await, "terminal");
}

/// The MCP server a launch was given: its URL and `Authorization` header.
fn mcp_server(launch: &Launch) -> (String, String) {
    let (config, modes) = launch.private_file("--mcp-config");
    assert_eq!(modes, ["drwx------", "-rw-------"]);
    let config: Value = serde_json::from_str(&config).unwrap();
    let server = &config["mcpServers"]["t3-code"];
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    (
        text(&server["url"]),
        text(&server["headers"]["Authorization"]),
    )
}

/// The status `/mcp` answers a client with this header with.
async fn mcp_status(cli: &ClaudeCli, authorization: &str) -> u16 {
    cli.harness
        .http
        .post(cli.harness.url("/mcp"))
        .header("authorization", authorization)
        .header("accept", "application/json, text/event-stream")
        .json(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "agent", "version": "1"}}}),
        )
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn the_cli_is_given_kilns_tools_with_a_token_of_its_own() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "a", json!({})).await);
    cli.create(&mut rpc, "b", json!({})).await;
    let (second, first) = (cli.launch(2).await, cli.launch(1).await);
    let (url, token) = mcp_server(&first);
    let (_, other) = mcp_server(&second);
    assert_ne!(token, other);
    let secret = token.strip_prefix("Bearer ").unwrap();
    assert!(secret.len() > 20);
    for text in first.args.iter().chain(first.env.iter().map(|(_, v)| v)) {
        assert!(!text.contains(secret), "{text}");
    }
    assert_eq!(first.option("--allowedTools"), Some("mcp__t3-code__*"));

    let mut mcp = Mcp::connect(&url, &token).await;
    let tools: Vec<String> = mcp
        .tools()
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    let offered = |name: &str| tools.iter().any(|tool| tool == name);
    for name in ["delegate_task", "task_status", "t3_thread_wait"] {
        assert!(offered(name), "{name}");
    }
    // These need a session Kiln holds: to mark its work, move it or wake it.
    for name in [
        "t3_background_wait",
        "t3_worktree_handoff",
        "watch_pull_request",
    ] {
        assert!(!offered(name), "{name}");
    }

    // The token ends with the launch, and only that one.
    first.tell("exit 0");
    ended(&cli, &mut rpc, &thread).await;
    for _ in 0..200 {
        if mcp_status(&cli, &token).await == 401 {
            assert_eq!(mcp_status(&cli, &other).await, 200);
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the token outlived its launch");
}

#[tokio::test]
async fn an_agent_in_the_cli_collects_the_result_of_a_task_it_delegated() {
    let codex = FakeProvider::new();
    let cli = ClaudeCli::start_with(|options| {
        if let kiln_server::providers::ProviderSetup::Drivers(drivers) = &mut options.providers {
            drivers.pop();
            drivers.push(codex.driver_spec("codex"));
        }
    })
    .await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    let launch = cli.launch(1).await;
    let (prompt, _) = launch.private_file("--append-system-prompt-file");
    for tool in ["delegate_task", "t3_thread_wait", "task_status"] {
        assert!(prompt.contains(tool), "{prompt}");
    }

    codex.script(|ctx| hold_at(ctx, "child", "the bug is in parse()"));
    // Delegating needs a turn, which the prompt starts.
    let prompt = json!({"hook_event_name": "UserPromptSubmit", "session_id": "session-1",
                        "prompt_id": "p1", "prompt": "delegate it"});
    assert_eq!(launch.hook(&prompt).await, [204]);

    let (url, token) = mcp_server(&launch);
    let mut mcp = Mcp::connect(&url, &token).await;
    let task = mcp
        .tool(
            "delegate_task",
            json!({"task": "find the bug",
                   "target": {"providerInstanceId": "codex", "model": "fake-model"}}),
        )
        .await
        .unwrap();
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    let next = task["next"].as_str().unwrap();
    assert!(
        next.contains("Nothing wakes this thread") && next.contains(&child),
        "{next}"
    );
    let wait = json!({"threadId": child, "timeoutMs": 200});
    let waited = mcp.tool("t3_thread_wait", wait).await.unwrap();
    assert_eq!(waited["timedOut"], true);
    codex.release("child");
    let wait = json!({"threadId": child, "timeoutMs": 20_000});
    let waited = mcp.tool("t3_thread_wait", wait).await.unwrap();
    assert_eq!(waited["status"], "completed", "{waited}");

    // Settled by itself, before the agent reads it.
    let mut parent = Value::Null;
    for _ in 0..500 {
        parent = projection(&mut rpc, &thread).await;
        if parent["subagents"][0]["status"] == "completed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let recorded = &parent["subagents"][0];
    assert_eq!(recorded["result"], "the bug is in parse()");
    assert_eq!(recorded["completionDelivery"]["state"], "disposed");

    let read = mcp
        .tool("task_status", json!({"taskId": task["taskId"]}))
        .await
        .unwrap();
    assert_eq!(read["summary"], "the bug is in parse()");
    assert_eq!(read["workState"], "result_available");

    // Nothing was sent or queued, and a restart retries nothing.
    let cli = cli.restart().await;
    let mut rpc = cli.harness.rpc().await;
    let parent = projection(&mut rpc, &thread).await;
    assert_eq!(parent["runs"].as_array().unwrap().len(), 1);
    assert_eq!(parent["messages"].as_array().unwrap().len(), 1);
    assert_eq!(cli.sessions(), 0);
}

/// What the CLI reports once a prompt was typed, and once it was answered.
fn a_turn(session: &str, prompt_id: &str) -> [Value; 2] {
    let of = |event: &str, field: &str| {
        json!({"hook_event_name": event, "session_id": session, "prompt_id": prompt_id,
               field: "hello"})
    };
    [
        of("UserPromptSubmit", "prompt"),
        of("Stop", "last_assistant_message"),
    ]
}

fn session_starts(session: &str, source: &str) -> Value {
    json!({"hook_event_name": "SessionStart", "session_id": session, "source": source,
           "transcript_path": "/nowhere.jsonl"})
}

async fn resume(rpc: &mut Rpc, thread_id: &str) -> Result<Value, String> {
    rpc.call(
        "kiln.terminalThreads.resume",
        json!({"threadId": thread_id}),
    )
    .await
    .map_err(|error| {
        let error = &error["cause"][0]["error"];
        assert_eq!(error["_tag"], "KilnTerminalThreadError");
        error["message"].as_str().unwrap().to_owned()
    })
}

#[tokio::test]
async fn resuming_continues_the_conversation_and_replaces_the_launchs_tokens() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli
        .create(&mut rpc, "c", json!({"initialMessage": "hello"}))
        .await);
    let first = cli.launch(1).await;
    let session = first.option("--session-id").unwrap().to_owned();
    for hook in a_turn(&session, "p1") {
        assert_eq!(first.hook(&hook).await, [204]);
    }
    cli.save_session(&session);
    first.tell("echo last words; exit 0");
    let (stream, snapshot) = cli.attach(&mut rpc, &thread).await;
    if snapshot["status"] == "running" {
        rpc.next_matching(stream, |event| event["type"] == "exited")
            .await;
    }

    assert_eq!(
        resume(&mut rpc, &thread).await,
        Ok(json!({"alreadyRunning": false}))
    );
    let second = cli.launch(2).await;
    assert_eq!(second.option("--resume"), Some(session.as_str()));
    assert!(!second.has("--session-id"));
    assert_eq!(prompt(&second), None, "the first message is not sent again");
    assert_eq!(second.cwd, first.cwd);
    // Whoever was attached follows it.
    let restarted = rpc
        .next_matching(stream, |event| event["snapshot"]["status"] == "running")
        .await;
    assert_eq!(restarted["snapshot"]["pid"], second.pid);

    // Neither the hook token nor the MCP one of the first launch works any more.
    let hook = |launch: &Launch| launch.hooks("Stop")[0].clone();
    let token = |hook: &Value| {
        hook["headers"]["Authorization"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (old, new) = (hook(&first), hook(&second));
    assert_ne!(token(&old), token(&new));
    let [typed, stop] = a_turn(&session, "p2").map(|payload| payload.to_string());
    assert_eq!(second.post(&new, Some(&token(&old)), &typed).await, 401);
    assert_eq!(second.post(&new, Some(&token(&new)), &typed).await, 204);
    assert_eq!(second.post(&new, Some(&token(&new)), &stop).await, 204);
    let ((_, old), (_, new)) = (mcp_server(&first), mcp_server(&second));
    assert_eq!(mcp_status(&cli, &old).await, 401);
    assert_eq!(mcp_status(&cli, &new).await, 200);

    let shown = projection(&mut rpc, &thread).await;
    assert_eq!(shown["runs"].as_array().unwrap().len(), 2);
    assert_eq!(shown["providerThreads"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_cli_that_never_had_a_prompt_starts_again_with_the_same_session() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    let first = cli.launch(1).await;
    // "No, exit" at the trust question.
    first.tell("exit 1");
    ended(&cli, &mut rpc, &thread).await;
    resume(&mut rpc, &thread).await.unwrap();
    let second = cli.launch(2).await;
    assert_eq!(
        second.option("--session-id"),
        first.option("--session-id"),
        "Claude has nothing to resume yet"
    );
    assert!(!second.has("--resume"));
}

#[tokio::test]
async fn only_one_cli_runs_however_many_clients_resume_it() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let mut other = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    let first = cli.launch(1).await;
    let running = json!({"alreadyRunning": true});
    assert_eq!(resume(&mut rpc, &thread).await, Ok(running.clone()));
    first.tell("exit 0");
    ended(&cli, &mut rpc, &thread).await;
    let (one, two) = tokio::join!(resume(&mut rpc, &thread), resume(&mut other, &thread));
    let answers = [one.unwrap(), two.unwrap()];
    assert_eq!(
        answers.iter().filter(|answer| **answer == running).count(),
        1,
        "{answers:?}"
    );
    let second = cli.launch(2).await;
    assert_eq!(resume(&mut other, &thread).await, Ok(running));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(second.alive());
    assert_eq!(cli.launches().len(), 2);
}

#[tokio::test]
async fn a_cli_that_exits_straight_after_resuming_is_not_tried_again() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    cli.launch(1).await.tell("exit 0");
    ended(&cli, &mut rpc, &thread).await;
    resume(&mut rpc, &thread).await.unwrap();
    cli.launch(2).await.tell("echo please sign in; exit 1");
    let snapshot = ended(&cli, &mut rpc, &thread).await;
    let history = snapshot["history"].as_str().unwrap();
    assert!(history.contains("please sign in"), "{history:?}");
    assert_eq!(snapshot["exitCode"], 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(cli.launches().len(), 2);
    // The user may.
    resume(&mut rpc, &thread).await.unwrap();
    cli.launch(3).await;
}

#[tokio::test]
async fn what_cannot_be_resumed_says_why() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let chat = launch_input("chat", json!({"threadId": "chat-1"}));
    rpc.ok("orchestration.launchThread", chat).await;
    let refused = resume(&mut rpc, "chat-1").await.unwrap_err();
    assert!(refused.contains("is a Chat thread"), "{refused}");
    let refused = resume(&mut rpc, "nowhere").await.unwrap_err();
    assert!(refused.contains("was not found"), "{refused}");

    let thread = id(&cli.create(&mut rpc, "c", json!({})).await);
    let launch = cli.launch(1).await;
    let command = |kind: &str| json!({"type": kind, "commandId": kind, "threadId": thread});
    dispatch(&mut rpc, command("thread.archive")).await.unwrap();
    let refused = resume(&mut rpc, &thread).await.unwrap_err();
    assert!(refused.contains("archived"), "{refused}");
    launch.gone().await;
    dispatch(&mut rpc, command("thread.unarchive"))
        .await
        .unwrap();
    resume(&mut rpc, &thread).await.unwrap();
    cli.launch(2).await;

    // Its folder is gone.
    cli.launch(2).await.tell("exit 0");
    ended(&cli, &mut rpc, &thread).await;
    std::fs::remove_dir_all(cli.repo.path()).unwrap();
    let refused = resume(&mut rpc, &thread).await.unwrap_err();
    let folder = cli.repo.path().file_name().unwrap().to_str().unwrap();
    assert!(refused.contains(folder), "{refused}");
}

/// The user picks `to` with `/resume` in a CLI that is in `from`, and gives it a prompt.
async fn goes_to(launch: &Launch, from: &str, to: &str, prompt_id: &str) {
    let left = json!({"hook_event_name": "SessionEnd", "session_id": from, "reason": "resume"});
    assert_eq!(launch.hook(&left).await, [204]);
    for hook in a_turn(to, prompt_id) {
        assert_eq!(launch.hook(&hook).await, [204]);
    }
}

/// The thread's projection once it has `runs` runs, all over.
async fn after(rpc: &mut Rpc, thread_id: &str, runs: usize) -> Value {
    for _ in 0..500 {
        let shown = projection(rpc, thread_id).await;
        let all = shown["runs"].as_array().unwrap();
        if all.len() == runs && all.iter().all(|run| !run["completedAt"].is_null()) {
            return shown;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never {runs} finished runs");
}

#[tokio::test]
async fn a_conversation_of_another_terminal_thread_stays_that_threads() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let owner = id(&cli.create(&mut rpc, "a", json!({"title": "Owner"})).await);
    let first = cli.launch(1).await;
    let session = first.option("--session-id").unwrap().to_owned();
    for hook in a_turn(&session, "p1") {
        first.hook(&hook).await;
    }
    cli.save_session(&session);
    first.tell("exit 0");
    ended(&cli, &mut rpc, &owner).await;
    let visitor = id(&cli.create(&mut rpc, "b", json!({"title": "Visitor"})).await);
    let second = cli.launch(2).await;
    let own = second.option("--session-id").unwrap().to_owned();
    cli.save_session(&own);

    goes_to(&second, &own, &session, "p2").await;
    let shown = after(&mut rpc, &visitor, 1).await;
    let said = notices(&shown);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("belongs to") && said[0].contains("Owner"),
        "{said:?}"
    );
    // Two CLIs would write to it.
    let refused = resume(&mut rpc, &owner).await.unwrap_err();
    assert!(refused.contains("Visitor"), "{refused}");
    assert_eq!(cli.launches().len(), 2);

    // Once the CLI has left it, or ended, its owner goes on with it, and the other with its own.
    goes_to(&second, &session, &own, "p3").await;
    let said = notices(&after(&mut rpc, &visitor, 2).await).len();
    assert_eq!(said, 2, "that it is back is said too");
    resume(&mut rpc, &owner).await.unwrap();
    assert_eq!(cli.launch(3).await.option("--resume"), Some(&*session));
    // Where its owner is now at work, it is closed. It is still one to start again, in its own.
    let left = json!({"hook_event_name": "SessionEnd", "session_id": own, "reason": "resume"});
    second.hook(&left).await;
    let [prompt, _] = a_turn(&session, "p4");
    let answered = tokio::time::timeout(Duration::from_secs(3), second.hook(&prompt)).await;
    assert!(answered.is_err(), "the prompt went on: {answered:?}");
    second.gone().await;
    after(&mut rpc, &visitor, 3).await;
    let cli = cli.restart().await;
    // The last first: of two that start at once, either may be up before the other.
    let mut resumed = [cli.launch(5).await, cli.launch(4).await]
        .map(|launch| launch.option("--resume").map(str::to_owned));
    resumed.sort();
    let mut expected = [Some(session), Some(own)];
    expected.sort();
    assert_eq!(resumed, expected);
}

#[tokio::test]
async fn a_cli_that_enters_a_conversation_in_use_is_closed_before_its_prompt_goes_on() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let owner = id(&cli.create(&mut rpc, "a", json!({"title": "Owner"})).await);
    let first = cli.launch(1).await;
    let session = first.option("--session-id").unwrap().to_owned();
    for hook in a_turn(&session, "p1") {
        first.hook(&hook).await;
    }
    cli.save_session(&session);
    let visitor = id(&cli.create(&mut rpc, "b", json!({"title": "Visitor"})).await);
    let second = cli.launch(2).await;
    let own = second.option("--session-id").unwrap().to_owned();
    cli.save_session(&own);

    let left = json!({"hook_event_name": "SessionEnd", "session_id": own, "reason": "resume"});
    second.hook(&left).await;
    let [prompt, _] = a_turn(&session, "p2");
    // Claude would go on with the prompt once this is answered, so that never comes.
    let answered = tokio::time::timeout(Duration::from_secs(3), second.hook(&prompt)).await;
    assert!(answered.is_err(), "the prompt went on: {answered:?}");
    second.gone().await;
    assert!(first.alive());

    // What was typed is still there to be read.
    let shown = after(&mut rpc, &visitor, 1).await;
    assert_eq!(shown["runs"][0]["status"], "interrupted");
    let said = notices(&shown);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("Owner") && said[0].contains("closed"),
        "{said:?}"
    );
    let shown = after(&mut rpc, &owner, 1).await;
    assert_eq!(notices(&shown).len(), 0);
    resume(&mut rpc, &visitor).await.unwrap();
    assert_eq!(cli.launch(3).await.option("--resume"), Some(&*own));
}

#[tokio::test]
async fn a_cli_that_enters_the_conversation_of_a_chat_at_work_is_closed() {
    let codex = FakeProvider::new();
    codex.script(|ctx| hold_at(ctx, "work", "done"));
    let cli = ClaudeCli::start_with(|options| {
        if let kiln_server::providers::ProviderSetup::Drivers(drivers) = &mut options.providers {
            drivers.pop();
            drivers.push(codex.driver_spec("codex"));
        }
    })
    .await;
    let mut rpc = cli.harness.rpc().await;
    let chat = launch_input(
        "chat",
        json!({"threadId": "chat-1", "title": "Chat",
               "modelSelection": {"instanceId": "codex", "model": "fake-model"},
               "initialMessage": {"text": "work", "attachments": []}}),
    );
    rpc.ok("orchestration.launchThread", chat).await;
    let mut session = Value::Null;
    for _ in 0..500 {
        let shown = projection(&mut rpc, "chat-1").await;
        session = shown["providerThreads"][0]["nativeThreadRef"]["nativeId"].clone();
        if session.is_string() && shown["runs"][0]["status"] == "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let session = session.as_str().unwrap();
    cli.create(&mut rpc, "b", json!({"title": "Visitor"})).await;
    let launch = cli.launch(1).await;
    let own = launch.option("--session-id").unwrap().to_owned();
    let left = json!({"hook_event_name": "SessionEnd", "session_id": own, "reason": "resume"});
    launch.hook(&left).await;
    // It is told of the conversation as it opens, so nothing has to be typed there.
    launch.hook(&session_starts(session, "resume")).await;
    launch.gone().await;
    let shown = projection(&mut rpc, "chat-1").await;
    assert_eq!(shown["runs"][0]["status"], "running");
}

#[tokio::test]
async fn a_chat_thread_waits_while_a_cli_is_in_its_conversation() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let chat = launch_input(
        "chat",
        json!({"threadId": "chat-1", "title": "Chat",
               "modelSelection": {"instanceId": "codex", "model": "fake-model"},
               "initialMessage": {"text": "hello", "attachments": []}}),
    );
    rpc.ok("orchestration.launchThread", chat).await;
    let shown = after(&mut rpc, "chat-1", 1).await;
    let session = &shown["providerThreads"][0]["nativeThreadRef"]["nativeId"];
    let session = session.as_str().unwrap().to_owned();
    let visitor = id(&cli.create(&mut rpc, "b", json!({"title": "Visitor"})).await);
    let launch = cli.launch(1).await;
    let own = launch.option("--session-id").unwrap().to_owned();
    goes_to(&launch, &own, &session, "p1").await;
    let shown = after(&mut rpc, &visitor, 1).await;
    assert!(notices(&shown)[0].contains("Chat"), "{:?}", notices(&shown));

    let send = |n: usize| {
        json!({"type": "message.dispatch", "createdBy": "user", "creationSource": "web",
               "commandId": format!("send-{n}"), "threadId": "chat-1",
               "messageId": format!("message-{n}"), "text": "more", "attachments": [],
               "dispatchMode": {"type": "start_immediately"}})
    };
    dispatch(&mut rpc, send(1)).await.unwrap();
    let shown = after(&mut rpc, "chat-1", 2).await;
    assert_eq!(shown["runs"][1]["status"], "failed");
    let items = shown["turnItems"].to_string();
    assert!(
        items.contains("not sent") && items.contains("Visitor"),
        "{items}"
    );

    launch.tell("exit 0");
    ended(&cli, &mut rpc, &visitor).await;
    dispatch(&mut rpc, send(2)).await.unwrap();
    let shown = after(&mut rpc, "chat-1", 3).await;
    assert_eq!(shown["runs"][2]["status"], "completed");
}

#[tokio::test]
async fn a_client_that_leaves_during_a_launch_finds_it_done() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let gate = cli.config.path().join("gate");
    let script = format!("until [ -e '{}' ]; do sleep 0.05; done", gate.display());
    let update = json!({"type": "project.update", "commandId": "s", "projectId": "project-1",
        "scripts": [{"id": "setup", "name": "Setup", "command": script, "icon": "play",
                     "runOnWorktreeCreate": true}]});
    rpc.ok("projects.mutate", update).await;
    let input = json!({"initialMessage": "hello",
                       "workspaceStrategy": {"type": "worktree", "baseRef": "main"}});
    let worktrees = || {
        let list = std::process::Command::new("git")
            .args(["worktree", "list"])
            .current_dir(cli.repo.path())
            .output()
            .unwrap();
        String::from_utf8(list.stdout).unwrap().lines().count()
    };
    {
        let asked = cli.create(&mut rpc, "c", input.clone());
        let made = async {
            while worktrees() < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            _ = asked => panic!("answered before the worktree was set up"),
            () = made => {}
        }
    }
    drop(rpc);

    // Asked again while that still goes on.
    let mut rpc = cli.harness.rpc().await;
    let again = cli.create(&mut rpc, "c", input.clone());
    let open = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(&gate, "").unwrap();
    };
    let (again, ()) = tokio::join!(again, open);
    assert_eq!(again["resumed"], true);
    assert_eq!(again.get("startError"), None);
    let launch = cli.launch(1).await;
    assert_eq!(prompt(&launch), Some("hello"));
    // And once it is over.
    let later = cli.create(&mut rpc, "c", input).await;
    assert_eq!(later, again);
    assert_eq!((worktrees(), cli.launches().len()), (2, 1));
    for hook in a_turn(launch.option("--session-id").unwrap(), "p1") {
        assert_eq!(launch.hook(&hook).await, [204], "it is recorded");
    }
}

#[tokio::test]
async fn a_repeated_launch_says_again_why_the_cli_did_not_start() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let moved = cli.repo.path().with_extension("moved");
    std::fs::rename(cli.repo.path(), &moved).unwrap();
    let input = json!({"initialMessage": "hello"});
    let first = cli.create(&mut rpc, "c", input.clone()).await;
    assert!(first["startError"].is_string());
    let again = cli.create(&mut rpc, "c", input).await;
    assert_eq!(again["resumed"], true);
    assert_eq!(again["startError"], first["startError"]);

    // The message is kept for when it does.
    std::fs::rename(&moved, cli.repo.path()).unwrap();
    resume(&mut rpc, &id(&first)).await.unwrap();
    assert_eq!(prompt(&cli.launch(1).await), Some("hello"));
}

#[tokio::test]
async fn the_first_message_is_kept_until_the_cli_takes_it() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let input = json!({"initialMessage": "hello"});
    let thread = id(&cli.create(&mut rpc, "c", input).await);
    // "No, exit" at the trust question.
    cli.launch(1).await.tell("exit 1");
    ended(&cli, &mut rpc, &thread).await;
    resume(&mut rpc, &thread).await.unwrap();
    assert_eq!(prompt(&cli.launch(2).await), Some("hello"));

    // Nor is it lost if Kiln is restarted while that question waits.
    let cli = cli.restart().await;
    let mut rpc = cli.harness.rpc().await;
    let third = cli.launch(3).await;
    assert_eq!(prompt(&third), Some("hello"));
    let session = third.option("--session-id").unwrap().to_owned();
    let [taken, _] = a_turn(&session, "p1");
    assert_eq!(third.hook(&taken).await, [204]);
    third.tell("exit 0");
    ended(&cli, &mut rpc, &thread).await;
    resume(&mut rpc, &thread).await.unwrap();
    assert_eq!(prompt(&cli.launch(4).await), None, "it was sent twice");
}

#[tokio::test]
async fn a_first_message_claude_has_in_its_transcript_is_not_sent_again() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let input = json!({"initialMessage": "hello"});
    let thread = id(&cli.create(&mut rpc, "c", input).await);
    let first = cli.launch(1).await;
    // No hook tells of the prompt: they are turned off.
    cli.save_session(first.option("--session-id").unwrap());
    first.tell("exit 0");
    ended(&cli, &mut rpc, &thread).await;
    resume(&mut rpc, &thread).await.unwrap();
    let second = cli.launch(2).await;
    assert!(second.has("--resume"));
    assert_eq!(prompt(&second), None);
}

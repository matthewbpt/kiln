//! A real Claude Code turn end to end. Ignored by default: it needs the `claude` CLI, a login and
//! network. Run with `cargo test -p kiln-server --test live_claude -- --ignored --nocapture`.

mod support;

use std::sync::Arc;
use std::time::Duration;

use kiln_providers::provider::{InstanceConfig, ProviderDriver};
use kiln_server::providers::{ProviderInstanceSpec, ProviderSetup};
use kiln_server::{App, ServerOptions};
use serde_json::json;
use support::{Harness, init_repo};

#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_claude_turn_completes_with_an_assistant_message_and_a_checkpoint() {
    let instance = kiln_providers::claude::ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claudeAgent".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut options: ServerOptions = support::options(home.path());
    options.providers = ProviderSetup::Explicit(vec![ProviderInstanceSpec {
        instance_id: "claudeAgent".into(),
        driver: "claudeAgent".into(),
        display_name: "Claude".into(),
        instance: Arc::clone(&instance),
        models: Vec::new(),
        version: None,
    }]);
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let harness = Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Live", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Live", "generateTitle": true,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": "reply with the word ok", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();

    let mut last = json!(null);
    for _ in 0..240 {
        last = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        let run = &last["runs"][0];
        if run["status"] == "completed" && run["checkpointId"].is_string() {
            break;
        }
        assert!(
            !matches!(
                run["status"].as_str(),
                Some("failed" | "interrupted" | "cancelled")
            ),
            "the run ended badly: {last:#}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(last["runs"][0]["status"], "completed", "{last:#}");
    let reply = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("an assistant message");
    println!("assistant said: {}", reply["text"]);
    assert!(
        reply["text"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("ok")
    );
    assert_eq!(last["checkpoints"][0]["status"], "ready");
    harness.stop().await;
}

/// Reverting a real Claude thread: after the rewind the model no longer remembers the turn that
/// was rolled back (`--resume-session-at`), and the files are the kept turn's.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_claude_thread_forgets_a_reverted_turn() {
    let instance = kiln_providers::claude::ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claudeAgent".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut options: ServerOptions = support::options(home.path());
    options.providers = ProviderSetup::Explicit(vec![ProviderInstanceSpec {
        instance_id: "claudeAgent".into(),
        driver: "claudeAgent".into(),
        display_name: "Claude".into(),
        instance: Arc::clone(&instance),
        models: Vec::new(),
        version: None,
    }]);
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let harness = Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Live", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Live", "generateTitle": false,
                   "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "worktree", "baseRef": "main"},
                   "initialMessage": {"text": "Remember the secret word PINEAPPLE. Reply ok.", "attachments": []}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    async fn done(rpc: &mut support::Rpc, thread: &str, ordinal: u64) -> serde_json::Value {
        for _ in 0..240 {
            let p = rpc
                .ok(
                    "orchestration.getThreadProjection",
                    json!({"threadId": thread}),
                )
                .await;
            let finished = p["runs"].as_array().unwrap().iter().any(|r| {
                r["ordinal"] == ordinal
                    && r["status"] == "completed"
                    && r["checkpointId"].is_string()
            });
            if finished {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("run {ordinal} never finished");
    }
    let send = |id: &'static str, text: &'static str| {
        json!({"type": "message.dispatch", "commandId": id, "createdBy": "user",
               "creationSource": "web", "threadId": thread, "messageId": id,
               "text": text, "attachments": [], "dispatchMode": {"type": "start_immediately"}})
    };
    done(&mut rpc, &thread, 1).await;
    rpc.ok(
        "orchestration.dispatchCommand",
        send(
            "m2",
            "Also remember a second secret word, BANANA, and create a file banana.txt. Reply ok.",
        ),
    )
    .await;
    let both = done(&mut rpc, &thread, 2).await;
    let kept = both["checkpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["appRunOrdinal"] == 1)
        .unwrap()
        .clone();
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "checkpoint.rollback", "commandId": "rb", "threadId": thread,
               "scopeId": kept["scopeId"], "checkpointId": kept["id"], "restoreFiles": true}),
    )
    .await;
    for _ in 0..120 {
        let p = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if p["runs"][1]["status"] == "rolled_back" {
            break;
        }
        assert!(p["thread"]["rollbackFailure"].is_null(), "{p:#}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    rpc.ok(
        "orchestration.dispatchCommand",
        send("m3", "List every secret word I told you, nothing else."),
    )
    .await;
    let after = done(&mut rpc, &thread, 3).await;
    let answer = after["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|m| m["role"] == "assistant")
        .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_uppercase();
    println!("assistant said: {answer}");
    assert!(answer.contains("PINEAPPLE"), "{answer}");
    assert!(
        !answer.contains("BANANA"),
        "the reverted turn is remembered: {answer}"
    );
    let worktree = std::path::PathBuf::from(after["thread"]["worktreePath"].as_str().unwrap());
    assert!(!worktree.join("banana.txt").exists());
    harness.stop().await;
}

/// A server whose provider is the real Claude CLI, with a git repo project `project-1`.
async fn live_server() -> (Harness, support::rpc::Rpc, tempfile::TempDir) {
    live_server_with(&[]).await
}

async fn live_harness(home: tempfile::TempDir, launch_args: &[&str]) -> Harness {
    let instance = kiln_providers::claude::ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claudeAgent".into(),
            launch_args: launch_args.iter().map(|arg| (*arg).into()).collect(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut options: ServerOptions = support::options(home.path());
    options.providers = ProviderSetup::Explicit(vec![ProviderInstanceSpec {
        instance_id: "claudeAgent".into(),
        driver: "claudeAgent".into(),
        display_name: "Claude".into(),
        instance,
        models: Vec::new(),
        version: None,
    }]);
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    }
}

async fn live_server_with(launch_args: &[&str]) -> (Harness, support::rpc::Rpc, tempfile::TempDir) {
    let harness = live_harness(tempfile::tempdir().unwrap(), launch_args).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Live", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    (harness, rpc, repo)
}

async fn launch(rpc: &mut support::rpc::Rpc, prompt: &str) -> String {
    let launched = rpc
        .ok(
            "orchestration.launchThread",
            json!({"commandId": "l", "projectId": "project-1", "title": "Live",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
                   "runtimeMode": "full-access", "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"},
                   "initialMessage": {"text": prompt, "attachments": []}}),
        )
        .await;
    launched["threadId"].as_str().unwrap().to_owned()
}

/// The thread once `ready` holds (up to `secs`).
async fn wait_for(
    rpc: &mut support::rpc::Rpc,
    thread: &str,
    secs: u64,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let mut last = json!(null);
    for _ in 0..secs * 2 {
        last = rpc
            .ok(
                "orchestration.getThreadProjection",
                json!({"threadId": thread}),
            )
            .await;
        if ready(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("never ready: {last:#}");
}

fn assistant_texts(projection: &serde_json::Value, run: &serde_json::Value) -> String {
    projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["runId"] == run["id"] && i["type"] == "assistant_message")
        .filter_map(|i| i["text"].as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A background shell Claude starts finishes after its turn: Claude wakes on its own and the
/// thread gets a run for it, shown as a notification, without anyone sending a message.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_background_command_finishing_wakes_its_thread() {
    let (harness, mut rpc, _repo) = live_server().await;
    let thread = launch(
        &mut rpc,
        "Use the Bash tool with run_in_background set to true to run exactly: sleep 6; echo BG_DONE \
         . Then reply with exactly STARTED and end your turn. Do not wait for it or read its output. \
         When you are told it finished, reply with exactly WAKE_DONE.",
    )
    .await;
    let projection = wait_for(&mut rpc, &thread, 180, |p| {
        let runs = p["runs"].as_array().unwrap();
        runs.len() >= 2 && runs.iter().all(|r| r["status"] == "completed")
    })
    .await;
    let wake = &projection["runs"][1];
    let message = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == wake["userMessageId"])
        .unwrap();
    println!("wake message: {message:#}");
    assert_eq!(message["creationSource"], "provider");
    assert_eq!(message["notification"]["source"]["kind"], "command");
    let said = assistant_texts(&projection, wake);
    println!("the wake said: {said}");
    assert!(said.contains("WAKE_DONE"), "{said}");
    harness.stop().await;
}

/// A child `delegate_task` starts finishes after the parent's turn: the parent wakes with the
/// result (a delegated-completion message) and answers it.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_delegated_task_finishing_wakes_its_parent() {
    let (harness, mut rpc, _repo) = live_server().await;
    let thread = launch(
        &mut rpc,
        "Call the T3 MCP tool delegate_task (mcp__t3-code__delegate_task; load it with ToolSearch \
         first if it is deferred) with task \"Reply with exactly: CHILD_DONE\", mode \"async\" and \
         target {\"model\": \"haiku\"}. Then reply with exactly DELEGATED and end your turn. When \
         the delegated task's result arrives later, reply with exactly PARENT_WOKE.",
    )
    .await;
    let projection = wait_for(&mut rpc, &thread, 240, |p| {
        let runs = p["runs"].as_array().unwrap();
        runs.len() >= 2 && runs.iter().all(|r| r["status"] == "completed")
    })
    .await;
    let wake = &projection["runs"][1];
    let message = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == wake["userMessageId"])
        .unwrap();
    println!("wake message: {message:#}");
    assert!(message["delegatedCompletion"].is_object(), "{message:#}");
    let said = assistant_texts(&projection, wake);
    println!("the parent said: {said}");
    assert!(said.contains("PARENT_WOKE"), "{said}");
    harness.stop().await;
}

#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_claude_session_takes_a_new_model_between_turns() {
    use kiln_providers::events::{ProviderEvent, TurnItemKind, TurnStatus};
    use kiln_providers::models::ModelSelection;
    use kiln_providers::provider::{
        InteractionMode, NativeThread, OpenSessionInput, RuntimeMode, RuntimePolicy, TurnInput,
        TurnMessage,
    };

    let instance = kiln_providers::claude::ClaudeDriver
        .create(InstanceConfig {
            instance_id: "claudeAgent".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let (session, mut events) = instance
        .adapter()
        .open_session(OpenSessionInput {
            thread_id: "live-set-model".into(),
            cwd: cwd.path().to_path_buf(),
            model_selection: ModelSelection::new("haiku"),
            runtime_policy: RuntimePolicy {
                runtime_mode: RuntimeMode::ApprovalRequired,
                interaction_mode: InteractionMode::Default,
            },
            native_thread: NativeThread::start_new(),
            mcp: None,
            additional_directories: Vec::new(),
            append_system_prompt: None,
            title: None,
            resume_session_at: None,
        })
        .await
        .unwrap();
    for (turn, model) in [("live-1", "haiku"), ("live-2", "sonnet")] {
        if model != "haiku" {
            session
                .apply_model_selection(ModelSelection::new(model))
                .await
                .expect("the CLI takes set_model");
        }
        session
            .start_turn(TurnInput {
                provider_turn_id: turn.into(),
                message: TurnMessage {
                    message_id: turn.into(),
                    text: "Reply with only your exact model ID.".into(),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(120), async {
            let mut reply = String::new();
            while let Some(event) = events.recv().await {
                match event {
                    ProviderEvent::TurnItemUpdated { turn_item } => {
                        if let TurnItemKind::AssistantMessage {
                            text,
                            streaming: false,
                            ..
                        } = turn_item.kind
                        {
                            reply = text;
                        }
                    }
                    ProviderEvent::TurnTerminal(terminal) => {
                        assert_eq!(terminal.status, TurnStatus::Completed, "{terminal:?}");
                        return reply;
                    }
                    _ => {}
                }
            }
            panic!("the session ended");
        })
        .await
        .expect("turn finished in time");
        println!("{model}: {reply}");
        assert!(reply.contains(model), "{model}: {reply}");
    }
    session.close().await;
}

/// Someone resumes the thread's session outside Kiln while Kiln still has it open: the next turn
/// knows what was said there, and the thread says so once.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_claude_thread_keeps_turns_added_outside_kiln() {
    let (harness, mut rpc, repo) = live_server().await;
    let thread = launch(&mut rpc, "Remember the word APPLE. Reply only: ok").await;
    let done = |n: usize| move |p: &serde_json::Value| p["runs"][n]["checkpointId"].is_string();
    let first = wait_for(&mut rpc, &thread, 120, done(0)).await;
    let session = first["providerThreads"][0]["nativeThreadRef"]["nativeId"].clone();

    let outside = tokio::process::Command::new("claude")
        .args(["-p", "--model", "haiku", "--resume"])
        .arg(session.as_str().unwrap())
        .arg("Remember the word BANANA as well. Reply only: ok")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env_remove("CLAUDECODE")
        .current_dir(repo.path())
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(outside.status.success(), "{outside:?}");

    for (n, prompt) in ["Which words did I ask you to remember?", "And once more?"]
        .into_iter()
        .enumerate()
    {
        rpc.ok(
            "orchestration.dispatchCommand",
            json!({"type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
                   "commandId": format!("send-{n}"), "threadId": thread,
                   "messageId": format!("message-{n}"), "text": prompt, "attachments": [],
                   "dispatchMode": {"type": "start_immediately"}}),
        )
        .await;
        let after = wait_for(&mut rpc, &thread, 120, done(n + 1)).await;
        let said = assistant_texts(&after, &after["runs"][n + 1]);
        println!("{prompt} {said}");
        assert!(said.contains("APPLE") && said.contains("BANANA"), "{said}");
        let notices = after["turnItems"].as_array().unwrap().iter();
        let notices = notices.filter(|item| item["type"] == "system_notice");
        assert_eq!(notices.count(), 1);
    }
    harness.stop().await;
}

/// Starts a Terminal thread, whose CLI runs once its folder is trusted.
async fn launch_terminal(rpc: &mut support::rpc::Rpc, mode: &str) -> String {
    let launched = rpc
        .ok(
            "kiln.terminalThreads.launch",
            json!({"commandId": "l", "projectId": "project-1", "title": "Live",
                   "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
                   "runtimeMode": mode, "interactionMode": "default",
                   "workspaceStrategy": {"type": "root"}}),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_secs(4)).await;
    press(rpc, &thread, "\x1b[B").await;
    press(rpc, &thread, "\r").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    thread
}

/// Types in the thread's CLI, and gives it time to notice.
async fn press(rpc: &mut support::rpc::Rpc, thread: &str, keys: &str) {
    rpc.ok(
        "terminal.write",
        json!({"threadId": thread, "terminalId": kiln_protocol::terminal::AGENT_TERMINAL_ID,
               "data": keys}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
}

/// Esc ends a Terminal thread's run in each of the ways Claude shows it.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn esc_in_a_real_cli_interrupts_its_run() {
    let (harness, mut rpc, _repo) = live_server().await;
    let thread = launch_terminal(&mut rpc, "full-access").await;
    // While a tool runs, before Claude did anything, and once it has written some of its reply.
    for (n, (prompt, wait)) in [
        ("Run this in bash in the foreground: sleep 40", 5),
        ("Write a 900 word story about a river. No tools.", 1),
        ("Count from 1 to 3000, one number per line. No tools.", 4),
    ]
    .into_iter()
    .enumerate()
    {
        press(&mut rpc, &thread, prompt).await;
        press(&mut rpc, &thread, "\r").await;
        tokio::time::sleep(Duration::from_secs(wait)).await;
        let before = wait_for(&mut rpc, &thread, 1, |_| true).await;
        assert_eq!(before["runs"][n]["status"], "running", "{prompt}");
        let pressed = std::time::Instant::now();
        press(&mut rpc, &thread, "\x1b").await;
        let after = wait_for(&mut rpc, &thread, 10, |p| {
            !p["runs"][n]["completedAt"].is_null()
        })
        .await;
        println!(
            "{prompt} {} after {:?}",
            after["runs"][n]["status"],
            pressed.elapsed()
        );
        assert_eq!(after["runs"][n]["status"], "interrupted");
        // Clears a prompt that Claude put back in its input.
        press(&mut rpc, &thread, "\x15").await;
    }
    press(&mut rpc, &thread, "Reply with exactly: ok").await;
    press(&mut rpc, &thread, "\r").await;
    let after = wait_for(&mut rpc, &thread, 30, |p| {
        !p["runs"][3]["completedAt"].is_null()
    })
    .await;
    assert_eq!(after["runs"][3]["status"], "completed", "{after:#}");
    harness.stop().await;
}

/// What a real CLI asks shows as pending, and is over as soon as it is answered there.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_clis_requests_are_over_once_answered_there() {
    let (harness, mut rpc, _repo) = live_server().await;
    let thread = launch_terminal(&mut rpc, "approval-required").await;
    let long = "Run exactly this one shell command in the foreground: sleep 8 && touch a.txt";
    let refused = "Run exactly this one shell command: chmod 700 a.txt";
    let question = "Ask me with the AskUserQuestion tool: red or blue? Then reply with my answer.";
    for (n, (prompt, key, outcome, run)) in [
        (long, "\r", "resolved", "completed"),
        (refused, "\x1b", "cancelled", "interrupted"),
        (question, "\r", "resolved", "completed"),
    ]
    .into_iter()
    .enumerate()
    {
        press(&mut rpc, &thread, prompt).await;
        press(&mut rpc, &thread, "\r").await;
        let asked = wait_for(&mut rpc, &thread, 40, |p| {
            p["runtimeRequests"][n]["status"] == "pending"
        })
        .await;
        println!("asked: {}", asked["runtimeRequests"][n]);
        assert_eq!(
            asked["runtimeRequests"][n]["responseCapability"]["type"],
            "live"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        let answered = std::time::Instant::now();
        press(&mut rpc, &thread, key).await;
        let after = wait_for(&mut rpc, &thread, 5, |p| {
            p["runtimeRequests"][n]["status"] != "pending"
        })
        .await;
        println!("{outcome} after {:?}", answered.elapsed());
        assert_eq!(after["runtimeRequests"][n]["status"], outcome);
        let over = wait_for(&mut rpc, &thread, 40, |p| {
            !p["runs"][n]["completedAt"].is_null()
        })
        .await;
        assert_eq!(over["runs"][n]["status"], run);
        assert_eq!(over["runtimeRequests"].as_array().unwrap().len(), n + 1);
    }
    harness.stop().await;
}

/// Stop from elsewhere, whatever the CLI shows. What was typed there stays, and Enter then sends it.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn stop_from_elsewhere_ends_a_real_clis_turn() {
    let (harness, mut rpc, _repo) = live_server().await;
    let thread = launch_terminal(&mut rpc, "approval-required").await;
    // Asked for the same again, Claude looks into what became of it instead.
    let sleep = |n: u8| format!("Run exactly this one shell command in the foreground: sleep {n}");
    let (a, b, c, d) = (sleep(41), sleep(52), sleep(63), sleep(74));
    let asks = "Run exactly this in bash, nothing else: python3 -c \"print(1)\" > out.txt";
    let story = "Write a 900 word story about a river. No tools.";
    let typed = "Reply with exactly: ok";
    let mut run = 0;
    for (what, prompt, shown, keys, sends) in [
        ("a tool runs", a.as_str(), "command_execution", "", false),
        (
            "a tool runs, text typed",
            b.as_str(),
            "command_execution",
            typed,
            true,
        ),
        (
            "a menu is open",
            c.as_str(),
            "command_execution",
            "/he",
            false,
        ),
        (
            "a dialog is open",
            d.as_str(),
            "command_execution",
            "/help",
            false,
        ),
        (
            "a request waits, text typed",
            asks,
            "approval_request",
            typed,
            true,
        ),
        ("nothing was said yet", story, "", "", false),
    ] {
        press(&mut rpc, &thread, prompt).await;
        press(&mut rpc, &thread, "\r").await;
        let begun = |p: &serde_json::Value| p["runs"][run]["status"] == "running";
        let before = wait_for(&mut rpc, &thread, 10, begun).await;
        if !keys.is_empty() {
            press(&mut rpc, &thread, keys).await;
        }
        if what == "a dialog is open" {
            press(&mut rpc, &thread, "\r").await;
        }
        // Its call, or its request, or nothing yet.
        let shows = |p: &serde_json::Value| {
            let mut items = p["turnItems"].as_array().unwrap().iter();
            shown.is_empty()
                || items
                    .any(|item| item["runId"] == before["runs"][run]["id"] && item["type"] == shown)
        };
        wait_for(&mut rpc, &thread, 25, shows).await;
        let stopped = std::time::Instant::now();
        rpc.ok(
            "orchestration.dispatchCommand",
            json!({"type": "run.interrupt", "commandId": format!("stop-{run}"),
                   "threadId": thread, "runId": before["runs"][run]["id"]}),
        )
        .await;
        let over = |p: &serde_json::Value| !p["runs"][run]["completedAt"].is_null();
        let after = wait_for(&mut rpc, &thread, 12, over).await;
        let status = &after["runs"][run]["status"];
        println!("{what}: {status} after {:?}", stopped.elapsed());
        assert_eq!(status, "interrupted", "{what}");
        run += 1;
        if sends {
            press(&mut rpc, &thread, "\r").await;
            let over = |p: &serde_json::Value| !p["runs"][run]["completedAt"].is_null();
            let after = wait_for(&mut rpc, &thread, 30, over).await;
            assert_eq!(after["runs"][run]["status"], "completed", "{what}");
            let id = &after["runs"][run]["userMessageId"];
            let mut messages = after["messages"].as_array().unwrap().iter();
            assert_eq!(messages.find(|m| m["id"] == *id).unwrap()["text"], typed);
            run += 1;
        }
        if what == "a dialog is open" {
            // Claude may have queued the command, and opens the dialog only now.
            press(&mut rpc, &thread, "\x1b").await;
        }
        press(&mut rpc, &thread, "\x15").await;
    }
    harness.stop().await;
}

/// What the hook is answered with is what the CLI does, and its prompt goes away.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_clis_requests_are_answered_from_elsewhere() {
    let (harness, mut rpc, repo) = live_server().await;
    let thread = launch_terminal(&mut rpc, "approval-required").await;
    let shell = |command: &str| {
        format!("Run exactly this one shell command, once, then reply done: {command}")
    };
    let question = "Ask me with the AskUserQuestion tool: red or blue? Then reply with my answer.";
    let agent = "Use the Agent tool (general-purpose) to run exactly this shell command: \
                 mkdir sub. Then reply done.";
    let blue = |request: &serde_json::Value, thread: &serde_json::Value| {
        let mut items = thread["turnItems"].as_array().unwrap().iter();
        let asked = items
            .find(|item| item["requestId"] == request["id"])
            .unwrap();
        json!({"answers": {asked["questions"][0]["id"].as_str().unwrap(): "Blue"}})
    };
    for (n, (prompt, decision, run)) in [
        (shell("touch yes.txt"), Some("accept"), "completed"),
        (shell("touch no.txt"), Some("decline"), "completed"),
        (shell("touch never.txt"), Some("cancel"), "interrupted"),
        (question.to_owned(), None, "completed"),
        (agent.to_owned(), Some("accept"), "completed"),
    ]
    .into_iter()
    .enumerate()
    {
        press(&mut rpc, &thread, &prompt).await;
        press(&mut rpc, &thread, "\r").await;
        let asked = wait_for(&mut rpc, &thread, 40, |p| {
            p["runtimeRequests"][n]["status"] == "pending"
        })
        .await;
        let request = &asked["runtimeRequests"][n];
        assert_eq!(request["responseCapability"]["type"], "live");
        // The CLI's own prompt shows meanwhile.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut answer = json!({"type": "runtime-request.respond", "commandId": format!("r{n}"),
                                "threadId": thread, "requestId": request["id"]});
        let given = match decision {
            Some(decision) => json!({"decision": decision}),
            None => blue(request, &asked),
        };
        let given = given.as_object().unwrap().clone();
        answer.as_object_mut().unwrap().extend(given);
        let answered = std::time::Instant::now();
        rpc.ok("orchestration.dispatchCommand", answer).await;
        let over = wait_for(&mut rpc, &thread, 40, |p| {
            !p["runs"][n]["completedAt"].is_null()
        })
        .await;
        println!("{decision:?}: run over after {:?}", answered.elapsed());
        assert_eq!(over["runs"][n]["status"], run);
        assert_eq!(over["runtimeRequests"][n]["status"], "resolved");
        if decision.is_none() {
            let reply = assistant_texts(&over, &over["runs"][n]);
            assert!(reply.to_lowercase().contains("blue"), "{reply}");
        }
    }
    wait_for(&mut rpc, &thread, 40, |p| {
        p["subagents"][0]["status"] == "completed"
    })
    .await;
    assert!(repo.path().join("yes.txt").exists());
    assert!(repo.path().join("sub").exists());
    assert!(!repo.path().join("no.txt").exists());
    assert!(!repo.path().join("never.txt").exists());
    harness.stop().await;
}

/// A real background subagent's request waits on the parent, whose own turn is over.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_subagents_request_waits_on_the_parent() {
    let (harness, mut rpc, _repo) = live_server().await;
    let thread = launch_terminal(&mut rpc, "approval-required").await;
    let prompt = "Use the Agent tool (general-purpose) to run exactly this shell command: \
                  sleep 1; mkdir sub. Then reply done.";
    press(&mut rpc, &thread, prompt).await;
    press(&mut rpc, &thread, "\r").await;
    let asked = wait_for(&mut rpc, &thread, 40, |p| {
        p["runtimeRequests"][0]["status"] == "pending" && p["runs"][0]["status"] == "completed"
    })
    .await;
    let node = asked["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == asked["runtimeRequests"][0]["nodeId"])
        .unwrap();
    assert_eq!(node["parentNodeId"], asked["subagents"][0]["id"]);
    // Its prompt shows only once Kiln lets the hook go, which the first key has it do.
    // Not a letter: Claude has the user clear what they typed before they can answer.
    press(&mut rpc, &thread, "\u{1b}[B").await;
    wait_for(&mut rpc, &thread, 3, |p| {
        p["runtimeRequests"][0]["responseCapability"]["type"] == "not_resumable"
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    press(&mut rpc, &thread, "\r").await;
    let after = wait_for(&mut rpc, &thread, 5, |p| {
        p["runtimeRequests"][0]["status"] != "pending"
    })
    .await;
    assert_eq!(after["runtimeRequests"][0]["status"], "resolved");
    harness.stop().await;
}

#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_cli_with_its_hooks_off_gets_a_notice() {
    let settings = ["--settings", r#"{"disableAllHooks":true}"#];
    let (harness, mut rpc, _repo) = live_server_with(&settings).await;
    let thread = launch_terminal(&mut rpc, "full-access").await;
    let notice = |p: &serde_json::Value| {
        let mut items = p["turnItems"].as_array().unwrap().iter();
        items.any(|item| item["type"] == "system_notice")
    };
    press(&mut rpc, &thread, "Reply with exactly: ok").await;
    assert!(!notice(&wait_for(&mut rpc, &thread, 1, |_| true).await));
    press(&mut rpc, &thread, "\r").await;
    let told = wait_for(&mut rpc, &thread, 20, notice).await;
    assert_eq!(told["runs"], json!([]));
    harness.stop().await;
}

/// Exits the CLI with its own command, and has Kiln resume it.
async fn exit_and_resume(rpc: &mut support::rpc::Rpc, thread: &str) {
    press(rpc, thread, "/exit").await;
    press(rpc, thread, "\r").await;
    for _ in 0..100 {
        let input = json!({"threadId": thread});
        let answer = rpc.ok("kiln.terminalThreads.resume", input).await;
        if answer["alreadyRunning"] == false {
            // Until it takes what is typed.
            tokio::time::sleep(Duration::from_secs(5)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("it did not exit");
}

#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_cli_resumes_its_conversation_and_after_clear_the_new_one() {
    let (harness, mut rpc, _repo) = live_server().await;
    let thread = launch_terminal(&mut rpc, "full-access").await;
    // One that has had no prompt yet starts again.
    exit_and_resume(&mut rpc, &thread).await;
    let ask = async |rpc: &mut support::rpc::Rpc, n: usize, prompt: &str| {
        press(rpc, &thread, prompt).await;
        press(rpc, &thread, "\r").await;
        let shown = wait_for(rpc, &thread, 40, |p| !p["runs"][n]["completedAt"].is_null()).await;
        let messages = shown["messages"].as_array().unwrap().clone();
        let reply = messages.last().unwrap()["text"]
            .as_str()
            .unwrap()
            .to_owned();
        println!("{prompt} -> {reply}");
        (shown, reply.to_lowercase())
    };
    ask(
        &mut rpc,
        0,
        "The secret word is pelican. Reply with exactly: ok",
    )
    .await;
    exit_and_resume(&mut rpc, &thread).await;
    let question = "What is the secret word? One word, or none if I gave you none.";
    let (shown, reply) = ask(&mut rpc, 1, question).await;
    assert!(reply.contains("pelican"), "{reply}");
    let session = |p: &serde_json::Value| p["providerThreads"][0]["nativeThreadRef"].clone();
    let before = session(&shown);

    press(&mut rpc, &thread, "/clear").await;
    press(&mut rpc, &thread, "\r").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    exit_and_resume(&mut rpc, &thread).await;
    let (shown, reply) = ask(&mut rpc, 2, question).await;
    assert!(!reply.contains("pelican"), "{reply}");
    assert_ne!(session(&shown), before);
    let items = shown["turnItems"].as_array().unwrap();
    let notices: Vec<_> = items
        .iter()
        .filter(|item| item["type"] == "system_notice")
        .map(|item| &item["message"])
        .collect();
    println!("{notices:?}");
    assert_eq!(notices.len(), 1);
    harness.stop().await;
}

#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_clis_nested_subagents_get_threads_and_wake_it() {
    let (harness, mut rpc, _repo) = live_server().await;
    let thread = launch_terminal(&mut rpc, "full-access").await;
    let prompt = "Use the Agent tool (general-purpose, description Outer) with this prompt: \
                  Use the Agent tool (general-purpose, description Inner) with the prompt: run \
                  sleep 3 in bash, then reply INNER_DONE. Once it has reported, reply OUTER_DONE. \
                  After launching Outer reply LAUNCHED. When it reports back reply WOKE.";
    press(&mut rpc, &thread, prompt).await;
    press(&mut rpc, &thread, "\r").await;
    let after = wait_for(&mut rpc, &thread, 60, |p| {
        p["runs"][1]["checkpointId"].is_string()
    })
    .await;
    println!("{:#}", after["subagents"]);
    println!("{:#}", after["messages"]);
    let rows = after["subagents"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["status"] == "completed"));
    assert_eq!(rows[1]["parentNodeId"], rows[0]["id"]);
    assert_eq!(after["runs"].as_array().unwrap().len(), 2);
    let wake = &after["runs"][1]["userMessageId"];
    let mut messages = after["messages"].as_array().unwrap().iter();
    let wake = messages.find(|message| &message["id"] == wake).unwrap();
    assert_eq!(wake["notification"]["source"]["kind"], "subagent");
    harness.stop().await;
}

/// Kiln restarts while a command runs: Claude opens in the same conversation, says that the call
/// was interrupted, and waits.
#[tokio::test]
#[ignore = "needs the claude CLI, a login and network"]
async fn a_real_cli_cut_off_by_a_restart_opens_at_its_prompt() {
    let (harness, mut rpc, repo) = live_server().await;
    let thread = launch_terminal(&mut rpc, "full-access").await;
    let command = "Run exactly this in bash in the foreground: sleep 12; touch finished.txt";
    press(&mut rpc, &thread, command).await;
    press(&mut rpc, &thread, "\r").await;
    wait_for(&mut rpc, &thread, 25, |p| {
        let mut items = p["turnItems"].as_array().unwrap().iter();
        items.any(|item| item["type"] == "command_execution")
    })
    .await;
    let harness = live_harness(harness.stop().await, &[]).await;
    let mut rpc = harness.rpc().await;
    // Longer than the command would take.
    tokio::time::sleep(Duration::from_secs(16)).await;
    let shown = wait_for(&mut rpc, &thread, 1, |_| true).await;
    assert_eq!(shown["runs"].as_array().unwrap().len(), 1);
    assert_eq!(shown["runs"][0]["status"], "interrupted");
    let items = shown["turnItems"].as_array().unwrap();
    let notices = items.iter().filter(|item| item["type"] == "system_notice");
    assert_eq!(notices.count(), 1);
    assert!(!repo.path().join("finished.txt").exists());
    let terminal = json!({"threadId": thread, "terminalId": "agent"});
    let stream = rpc.subscribe("terminal.attach", terminal).await;
    let screen = rpc.next(stream).await["snapshot"].clone();
    assert_eq!(screen["status"], "running");
    assert!(screen["history"].as_str().unwrap().contains("Interrupted"));

    press(
        &mut rpc,
        &thread,
        "Which file was to be touched? Its name only.",
    )
    .await;
    press(&mut rpc, &thread, "\r").await;
    let after = wait_for(&mut rpc, &thread, 40, |p| {
        !p["runs"][1]["completedAt"].is_null()
    })
    .await;
    let reply = after["messages"].as_array().unwrap().last().unwrap()["text"].clone();
    println!("{reply}");
    assert!(reply.as_str().unwrap().contains("finished.txt"), "{reply}");
    harness.stop().await;
}

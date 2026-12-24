//! What the CLI of a Terminal thread does is recorded as ordinary runs. The stand-in CLI posts
//! hook payloads recorded from Claude Code 2.1.358 (`fixtures/claude-hooks`), as Claude does.

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::Rpc;
use support::claude_cli::{ClaudeCli, Launch};
use support::fake_telegram::{FakeTelegram, TOKEN, message};
use support::telegram::{OWNER, until};

/// A recorded session's payloads, in order.
fn recorded(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/tests/fixtures/claude-hooks/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// A payload of the running turn `prompt_id`.
fn payload(event: &str, prompt_id: &str, extra: Value) -> Value {
    let mut payload = json!({"hook_event_name": event, "session_id": "session-1",
                             "prompt_id": prompt_id, "cwd": "/work/repo"});
    let more = extra.as_object().unwrap().clone();
    payload.as_object_mut().unwrap().extend(more);
    payload
}

fn typed(prompt_id: &str, prompt: &str) -> Value {
    payload("UserPromptSubmit", prompt_id, json!({"prompt": prompt}))
}

fn stop(prompt_id: &str, reply: &str) -> Value {
    payload("Stop", prompt_id, json!({"last_assistant_message": reply}))
}

/// A Terminal thread whose CLI runs.
struct Scene {
    cli: ClaudeCli,
    rpc: Rpc,
    thread: String,
    launch: Launch,
}

impl Scene {
    async fn start() -> Self {
        Self::on(ClaudeCli::start().await).await
    }

    async fn on(cli: ClaudeCli) -> Self {
        let mut rpc = cli.harness.rpc().await;
        let launched = cli.create(&mut rpc, "c", json!({})).await;
        assert_eq!(launched.get("startError"), None);
        let launch = cli.launch(1).await;
        Scene {
            cli,
            rpc,
            thread: launched["threadId"].as_str().unwrap().into(),
            launch,
        }
    }

    /// Has the CLI post hooks that Kiln must take.
    async fn play(&self, payloads: &[Value]) {
        for payload in payloads {
            // The CLI was only asked to post some events.
            for status in self.launch.hook(payload).await {
                assert_eq!(status, 204, "{payload}");
            }
        }
    }

    async fn now(&mut self) -> Value {
        let input = json!({"threadId": self.thread});
        self.rpc
            .ok("orchestration.getThreadProjection", input)
            .await
    }

    /// The thread once `ready`.
    async fn when(&mut self, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            let thread = self.now().await;
            if ready(&thread) {
                return thread;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "never {what}: {:#}",
                thread["runs"]
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The thread once it has `count` runs, all over, with their checkpoints.
    async fn after(&mut self, count: usize) -> Value {
        self.when(&format!("{count} finished runs"), |thread| {
            let runs = thread["runs"].as_array().unwrap();
            runs.len() == count
                && runs.iter().all(|run| {
                    !run["completedAt"].is_null()
                        && (run["status"] == "failed" || !run["checkpointId"].is_null())
                })
        })
        .await
    }

    async fn shell(&mut self) -> Value {
        let id = kiln_protocol::ids::ThreadId::new(&self.thread);
        let shell = self
            .cli
            .harness
            .server
            .orchestrator()
            .store()
            .thread_shell(&id);
        serde_json::to_value(shell.unwrap().unwrap()).unwrap()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.cli.repo.path().join(name), text).unwrap();
    }
}

fn statuses(thread: &Value) -> Vec<&str> {
    let runs = thread["runs"].as_array().unwrap();
    runs.iter()
        .map(|run| run["status"].as_str().unwrap())
        .collect()
}

/// Role, text and run of each message.
fn messages(thread: &Value) -> Vec<(&str, &str, usize)> {
    let runs = thread["runs"].as_array().unwrap();
    let messages = thread["messages"].as_array().unwrap();
    messages
        .iter()
        .map(|message| {
            let run = runs
                .iter()
                .position(|run| run["id"] == message["runId"])
                .unwrap();
            (
                message["role"].as_str().unwrap(),
                message["text"].as_str().unwrap(),
                run + 1,
            )
        })
        .collect()
}

fn items<'a>(thread: &'a Value, kind: &str) -> Vec<&'a Value> {
    let items = thread["turnItems"].as_array().unwrap();
    items.iter().filter(|item| item["type"] == kind).collect()
}

/// The files the `n`th run changed.
fn changed(thread: &Value, n: usize) -> Vec<&str> {
    let id = &thread["runs"][n - 1]["checkpointId"];
    let checkpoints = thread["checkpoints"].as_array().unwrap();
    let checkpoint = checkpoints.iter().find(|c| &c["id"] == id).unwrap();
    assert_eq!(checkpoint["status"], "ready");
    let files = checkpoint["files"].as_array().unwrap();
    files
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_prompt_typed_in_the_cli_becomes_a_run_that_its_reply_finishes() {
    let mut scene = Scene::start().await;
    let plain = recorded("plain");
    scene.play(&plain[..1]).await;
    let thread = scene.now().await;
    assert_eq!(statuses(&thread), ["running"]);
    let asked = &thread["messages"][0];
    assert_eq!(asked["createdBy"], "user");
    assert_eq!(asked["creationSource"], "provider");
    assert_eq!(thread["providerSessions"][0]["status"], "running");
    let shell = scene.shell().await;
    assert_eq!(shell["status"], "running", "{shell:#}");

    scene.play(&plain[1..]).await;
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["completed"]);
    assert_eq!(
        messages(&thread),
        [
            ("user", "Reply with exactly: one", 1),
            ("assistant", "one", 1)
        ]
    );
    assert_eq!(scene.shell().await["status"], "completed");
    let thread = scene
        .when("ready", |thread| {
            thread["providerSessions"][0]["status"] == "ready"
        })
        .await;
    // The conversation is the CLI's own.
    assert_eq!(
        thread["providerThreads"][0]["nativeThreadRef"]["nativeId"],
        plain[0]["session_id"]
    );
    assert_eq!(
        scene.cli.sessions(),
        0,
        "nothing is sent to a session of Kiln's own"
    );
}

#[tokio::test]
async fn tool_calls_show_their_input_and_result() {
    let mut scene = Scene::start().await;
    let tools = recorded("tools");
    scene.play(&tools[..2]).await;
    let started = scene
        .when("a tool call", |thread| {
            !items(thread, "file_change").is_empty()
        })
        .await;
    assert_eq!(items(&started, "file_change")[0]["status"], "running");

    scene.play(&tools[2..]).await;
    let thread = scene.after(1).await;
    let written = &items(&thread, "file_change")[..];
    assert_eq!(written.len(), 1);
    assert_eq!(written[0]["fileName"], "/work/repo/a.txt");
    assert_eq!(written[0]["newStr"], "hi");
    assert_eq!(written[0]["status"], "completed");
    let commands = items(&thread, "command_execution");
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0]["input"], "cat a.txt; exit 3");
    assert_eq!(commands[0]["output"], "Exit code 3\nhi");
    assert_eq!(commands[0]["status"], "failed");
    assert_eq!(commands[1]["input"], "sleep 6");
    assert_eq!(commands[1]["status"], "completed");
    // What was typed while the turn ran, and read by it, belongs to it.
    let said = messages(&thread);
    assert_eq!(said.len(), 3);
    assert_eq!(said[1], ("user", "Also say banana at the end.", 1));
    assert!(said[2].1.starts_with("Done. I wrote `hi`"));
}

#[tokio::test]
async fn a_dynamic_tools_result_is_its_text_or_the_response_itself() {
    let mut scene = Scene::start().await;
    let call = |event: &str, id: &str, name: &str, response: Value| {
        payload(
            event,
            "p1",
            json!({"tool_use_id": id, "tool_name": name, "tool_input": {"q": 1},
                                    "tool_response": response}),
        )
    };
    scene
        .play(&[
            typed("p1", "look"),
            // A missed PreToolUse loses nothing.
            call(
                "PostToolUse",
                "t1",
                "mcp__x__find",
                json!([{"type": "text", "text": "found"}]),
            ),
            call("PostToolUse", "t2", "Glob", json!({"filenames": ["a"]})),
            stop("p1", "ok"),
        ])
        .await;
    let thread = scene.after(1).await;
    let calls = items(&thread, "dynamic_tool");
    assert_eq!(calls[0]["toolName"], "mcp__x__find");
    assert_eq!(calls[0]["input"], json!({"q": 1}));
    assert_eq!(calls[0]["output"], "found");
    assert_eq!(calls[1]["output"], json!({"filenames": ["a"]}));
}

#[tokio::test]
async fn each_turn_is_compared_with_the_folder_as_its_prompt_found_it() {
    let mut scene = Scene::start().await;
    scene.write("before.txt", "there already");
    scene.play(&[typed("p1", "one")]).await;
    // The hook was answered, so the baseline stands.
    let baseline = scene.now().await["checkpoints"][0].clone();
    assert_eq!(baseline["status"], "ready");
    assert_eq!(baseline["ordinalWithinScope"], 0);
    scene.write("first.txt", "1");
    // The next prompt comes at once: its turn must not count as the first one's.
    scene.play(&[stop("p1", "done"), typed("p2", "two")]).await;
    scene.write("second.txt", "2");
    scene.play(&[stop("p2", "done")]).await;
    let thread = scene.after(2).await;
    assert_eq!(changed(&thread, 1), ["first.txt"]);
    assert_eq!(changed(&thread, 2), ["second.txt"]);
}

#[tokio::test]
async fn messages_claude_took_up_after_the_turn_are_a_turn_of_their_own() {
    let mut scene = Scene::start().await;
    scene.play(&recorded("queued")).await;
    let thread = scene.after(2).await;
    let said = messages(&thread);
    assert_eq!(said.len(), 4);
    assert_eq!(
        said[2],
        ("user", "Reply with exactly: q1\nReply with exactly: q2", 2)
    );
    assert_eq!(said[3], ("assistant", "q1\nq2", 2));

    // One taken back from the queue never ran.
    scene
        .play(&[
            typed("p1", "long"),
            typed("p1", "taken back"),
            stop("p1", "done"),
            typed("p2", "edited"),
            stop("p2", "done too"),
        ])
        .await;
    let thread = scene.after(4).await;
    let said = messages(&thread);
    assert!(said.contains(&("user", "edited", 4)));
    assert!(!said.iter().any(|(_, text, _)| *text == "taken back"));
}

#[tokio::test]
async fn compacting_is_a_run_and_clearing_leaves_the_next_one_in_the_new_session() {
    let mut scene = Scene::start().await;
    scene.play(&recorded("compact")).await;
    let thread = scene.after(2).await;
    assert_eq!(statuses(&thread), ["completed", "completed"]);
    assert_eq!(messages(&thread)[0], ("user", "/compact", 1));
    let compaction = items(&thread, "compaction")[0];
    assert_eq!(compaction["status"], "completed");
    assert_eq!(compaction["runId"], thread["runs"][0]["id"]);

    let clear = recorded("clear");
    scene.play(&clear).await;
    let thread = scene.after(4).await;
    assert_eq!(
        messages(&thread).last(),
        Some(&("assistant", "Cleared.", 4))
    );
    assert_eq!(
        thread["providerThreads"][0]["nativeThreadRef"]["nativeId"],
        clear.last().unwrap()["session_id"]
    );
}

#[tokio::test]
async fn work_that_another_stop_hook_asked_for_is_shown_in_the_same_run() {
    let mut scene = Scene::start().await;
    scene.play(&recorded("stop-blocked")).await;
    let thread = scene
        .when("the second reply", |thread| {
            thread["messages"].as_array().unwrap().len() == 3
        })
        .await;
    assert_eq!(messages(&thread)[2], ("assistant", "really done", 1));
    assert_eq!(items(&thread, "command_execution")[0]["output"], "more");
}

#[tokio::test]
async fn a_turn_that_failed_says_why() {
    let mut scene = Scene::start().await;
    scene.play(&recorded("failed")).await;
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["failed"]);
    let failure = &items(&thread, "error")[0]["failure"];
    assert_eq!(failure["message"], "API Error: 400 bad thing");
}

#[tokio::test]
async fn a_new_prompt_closes_a_run_left_open() {
    let mut scene = Scene::start().await;
    scene
        .play(&[typed("p1", "one"), typed("p2", "two"), stop("p2", "2")])
        .await;
    let thread = scene.after(2).await;
    assert_eq!(statuses(&thread), ["interrupted", "completed"]);
}

#[tokio::test]
async fn when_the_cli_exits_its_open_run_ends_and_the_session_is_stopped() {
    for (exit, outcome) in [("exit 0", "interrupted"), ("kill -9 $$", "failed")] {
        let mut scene = Scene::start().await;
        scene.play(&[typed("p1", "one")]).await;
        scene.launch.tell(exit);
        let thread = scene
            .when("stopped", |thread| {
                thread["providerSessions"][0]["status"] == "stopped"
            })
            .await;
        assert_eq!(statuses(&thread), [outcome], "{exit}");
        if outcome == "failed" {
            let failure = &items(&thread, "error")[0]["failure"];
            assert_eq!(
                failure["message"],
                "Claude Code exited before the turn finished."
            );
        }
    }
}

#[tokio::test]
async fn a_run_open_at_shutdown_is_over_when_the_server_starts_again() {
    let mut scene = Scene::start().await;
    scene.play(&[typed("p1", "one")]).await;
    scene.cli = scene.cli.restart().await;
    scene.rpc = scene.cli.harness.rpc().await;
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["interrupted"]);
    assert_eq!(thread["providerSessions"][0]["status"], "stopped");
}

#[tokio::test]
async fn only_the_current_launchs_token_is_accepted() {
    let mut scene = Scene::start().await;
    let hook = scene.launch.hooks("UserPromptSubmit")[0].clone();
    let token = hook["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();
    let secret = token.strip_prefix("Bearer ").unwrap();
    assert!(secret.len() >= 32);
    let shown = format!("{:?}{:?}", scene.launch.args, scene.launch.env);
    assert!(!shown.contains(secret), "the token shows");
    assert_eq!(
        scene.launch.private_file("--settings").1,
        ["drwx------", "-rw-------"]
    );
    assert!(
        hook["url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );

    let body = typed("p1", "hello").to_string();
    for refused in [None, Some("Bearer wrong"), Some("Bearer "), Some(secret)] {
        assert_eq!(
            scene.launch.post(&hook, refused, &body).await,
            401,
            "{refused:?}"
        );
    }
    assert_eq!(scene.now().await["runs"], json!([]));

    // Another thread's CLI has its own, and this one's ends with it.
    scene.cli.create(&mut scene.rpc, "d", json!({})).await;
    let other = scene.cli.launch(2).await;
    assert_ne!(other.hooks("Stop")[0]["headers"], hook["headers"]);
    scene.launch.tell("exit 0");
    scene.launch.gone().await;
    let mut status = 0;
    for _ in 0..200 {
        // Read, and ignored, until the exit is noticed.
        status = other.post(&hook, Some(&token), "{}").await;
        if status == 401 {
            break;
        }
    }
    assert_eq!(status, 401, "an old token still works");
    assert_eq!(scene.now().await["runs"], json!([]));
}

#[tokio::test]
async fn unknown_fields_and_events_are_ignored() {
    let mut scene = Scene::start().await;
    let hook = scene.launch.hooks("Stop")[0].clone();
    let token = hook["headers"]["Authorization"].as_str();
    for odd in [
        json!({"hook_event_name": "SomethingNew", "prompt_id": "p1"}),
        json!({"hook_event_name": 7}),
        json!({"hook_event_name": "PreToolUse"}),
        json!({"hook_event_name": "UserPromptSubmit"}),
        json!([1, 2]),
    ] {
        assert_eq!(
            scene.launch.post(&hook, token, &odd.to_string()).await,
            204,
            "{odd}"
        );
    }
    assert_eq!(scene.launch.post(&hook, token, "not json").await, 400);
    // No prompt was reported: tools and replies make no run, nor do a subagent's.
    scene.play(&[stop("p1", "nobody asked")]).await;
    let mut helper = typed("p1", "a helper's");
    helper["agent_id"] = json!("a1");
    scene.play(&[helper]).await;
    assert_eq!(scene.now().await["runs"], json!([]));

    let mut prompt = typed("p2", "hello");
    prompt["brand_new"] = json!({"deep": [1]});
    scene.play(&[prompt, stop("p2", "hi")]).await;
    assert_eq!(statuses(&scene.after(1).await), ["completed"]);
}

/// A checkpoint takes far longer than the CLI waits.
#[tokio::test]
async fn a_slow_server_does_not_hold_up_the_cli() {
    let hold = Duration::from_millis(700);
    let cli = ClaudeCli::start_with(|options| options.terminal_hook_hold = hold).await;
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(cli.repo.path())
            .status();
        assert!(status.unwrap().success());
    };
    git(&["config", "filter.slow.clean", "sleep 4; cat"]);
    std::fs::write(
        cli.repo.path().join(".gitattributes"),
        "*.slow filter=slow\n",
    )
    .unwrap();
    std::fs::write(cli.repo.path().join("a.slow"), "x").unwrap();
    let mut scene = Scene::on(cli).await;
    // The first waits for its baseline, the second for the checkpoint of the turn before.
    for prompt_id in ["p1", "p2"] {
        let started = Instant::now();
        scene.play(&[typed(prompt_id, "go on")]).await;
        let waited = started.elapsed();
        assert!(
            waited < hold + Duration::from_secs(2),
            "{prompt_id} was held for {waited:?}"
        );
        scene.play(&[stop(prompt_id, "done")]).await;
    }
    let thread = scene
        .when("completed", |thread| {
            statuses(thread) == ["completed", "completed"]
        })
        .await;
    assert_eq!(messages(&thread).len(), 4);
}

#[tokio::test]
async fn the_turn_cannot_be_stopped_from_elsewhere_yet() {
    let mut scene = Scene::start().await;
    scene.play(&[typed("p1", "one")]).await;
    let run = scene.now().await["runs"][0]["id"].clone();
    for command in [
        json!({"type": "run.interrupt", "commandId": "i", "threadId": scene.thread, "runId": run}),
        json!({"type": "thread.stop", "commandId": "s", "threadId": scene.thread}),
    ] {
        let error = scene
            .rpc
            .call("orchestration.dispatchCommand", command)
            .await
            .unwrap_err();
        assert_eq!(
            error["cause"][0]["error"]["message"],
            "This thread runs in the terminal. Press Esc there to stop it."
        );
    }
    assert_eq!(statuses(&scene.now().await), ["running"]);
}

#[tokio::test]
async fn an_untitled_thread_is_named_after_its_first_prompt() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let untitled = json!({"title": "New thread", "generateTitle": true});
    let thread = cli.create(&mut rpc, "c", untitled).await["threadId"]
        .as_str()
        .unwrap()
        .to_owned();
    let launch = cli.launch(1).await;
    let mut scene = Scene {
        cli,
        rpc,
        thread,
        launch,
    };
    scene.play(&[typed("p1", "Fix the login page")]).await;
    let thread = scene
        .when("titled", |thread| {
            thread["thread"]["titleRegeneration"].is_null()
        })
        .await;
    assert_eq!(thread["thread"]["title"], "Fix the login page");
}

#[tokio::test]
async fn telegram_tells_of_a_finished_turn_as_in_a_chat_thread() {
    let bot = FakeTelegram::start().await;
    let base = bot.base.clone();
    let cli = ClaudeCli::start_with(|options| options.telegram.api_base = base).await;
    let mut scene = Scene::on(cli).await;
    scene
        .rpc
        .ok("kiln.telegram.connect", json!({"token": TOKEN}))
        .await;
    let pairing = json!({"action": "beginPairing"});
    let status = scene.rpc.ok("kiln.telegram.configure", pairing).await;
    bot.push(message(
        1,
        OWNER,
        "private",
        status["pairingCode"].as_str().unwrap(),
    ));
    let said = |part: &str| bot.sent().iter().any(|(_, text)| text.contains(part));
    until(|| said("Telegram is paired")).await;
    scene.play(&recorded("plain")).await;
    until(|| said("In the terminal\nCompleted\n\none")).await;
}

#[test]
fn the_fixtures_name_nobody() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-hooks");
    for file in std::fs::read_dir(folder).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!text.contains("/Users/") && !text.contains('@'), "{text}");
    }
}

//! What the CLI of a Terminal thread does is recorded as ordinary runs. The stand-in CLI posts
//! hook payloads recorded from Claude Code 2.1.358 (`fixtures/claude-hooks`), as Claude does.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kiln_server::ServerOptions;
use serde_json::{Value, json};
use support::claude_cli::{Asked, ClaudeCli, Launch};
use support::fake_telegram::{FakeTelegram, TOKEN, message, press};
use support::telegram::{OWNER, data, keyboard, labels, until};
use support::{Rpc, notices, statuses};

const ESC: &str = "\u{1b}";

/// A recorded session's payloads, in order.
fn recorded(name: &str) -> Vec<Value> {
    fixture("claude-hooks", name)
}

/// The rows Claude wrote to a recorded session's transcript, in order.
fn rows(name: &str) -> Vec<Value> {
    fixture("claude-transcripts", name)
}

fn fixture(folder: &str, name: &str) -> Vec<Value> {
    let path = format!(
        "{}/tests/fixtures/{folder}/{name}.ndjson",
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

/// A Claude transcript user row for the hook, with each submission getting its own UUID.
fn prompt_row(hook: &Value, origin: Option<&str>) -> Value {
    let mut row = json!({
        "type": "user",
        "isSidechain": false,
        "message": {"role": "user", "content": hook["prompt"]},
        "sessionId": hook["session_id"],
        "promptId": hook["prompt_id"],
        "uuid": uuid::Uuid::new_v4(),
        "timestamp": chrono::Utc::now(),
    });
    if let Some(kind) = origin {
        row["origin"] = json!({"kind": kind});
    }
    row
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

    /// [`Self::start`], where requests can be answered from elsewhere for this long.
    async fn answerable_for(hold: Duration) -> Self {
        let tweak = |options: &mut ServerOptions| options.terminal_waits.answer = hold;
        Self::on(ClaudeCli::start_with(tweak).await).await
    }

    /// Has the CLI post hooks that Kiln must take. It goes on while one waits for an answer.
    async fn play(&self, payloads: &[Value]) {
        for payload in payloads {
            if payload["hook_event_name"] == "PermissionRequest" {
                let before = self.asked();
                self.launch.ask(payload).await;
                let started = Instant::now();
                while self.asked() == before {
                    assert!(started.elapsed() < Duration::from_secs(15), "{payload}");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                continue;
            }
            // The CLI was only asked to post some events.
            for status in self.launch.hook(payload).await {
                assert_eq!(status, 204, "{payload}");
            }
        }
    }

    /// Replays Claude's own notifications and writes their rows after the hook is released.
    async fn play_with_reports(&self, hooks: &[Value]) {
        for hook in self.here(hooks) {
            self.play(std::slice::from_ref(&hook)).await;
            if hook["hook_event_name"] == "UserPromptSubmit"
                && hook["prompt"]
                    .as_str()
                    .is_some_and(|prompt| prompt.starts_with("<task-notification>"))
            {
                self.write_rows(&[prompt_row(&hook, Some("task-notification"))]);
            }
        }
    }

    /// How many requests the thread has had.
    fn asked(&self) -> usize {
        let store = self.cli.harness.server.orchestrator().store();
        let thread = store.thread_projection(&self.thread.as_str().into());
        thread.unwrap().unwrap().runtime_requests.len()
    }

    /// The transcript Claude keeps of this launch's session.
    fn transcript(&self) -> PathBuf {
        let session = self.launch.option("--session-id").unwrap();
        let folder = self.cli.config.path().join("projects/-work-repo");
        std::fs::create_dir_all(&folder).unwrap();
        folder.join(format!("{session}.jsonl"))
    }

    /// `payloads`, naming this launch's transcript.
    fn here(&self, payloads: &[Value]) -> Vec<Value> {
        let mut payloads = payloads.to_vec();
        for payload in &mut payloads {
            payload["transcript_path"] = json!(self.transcript());
        }
        payloads
    }

    /// Has Claude add rows to the transcript, as of now.
    fn write_rows(&self, rows: &[Value]) {
        let mut rows = rows.to_vec();
        for row in &mut rows {
            if row["timestamp"].is_string() {
                row["timestamp"] = json!(chrono::Utc::now());
            }
        }
        self.append_rows(&rows);
    }

    fn append_rows(&self, rows: &[Value]) {
        use std::io::Write as _;
        let lines: String = rows.iter().map(|row| format!("{row}\n")).collect();
        let mut file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(self.transcript())
            .unwrap();
        file.write_all(lines.as_bytes()).unwrap();
    }

    /// Presses Stop on the running turn, as T3's clients and Kiln's do.
    async fn stop(&mut self, command_id: &str) -> Result<Value, Value> {
        let run = self.now().await["runs"].as_array().unwrap().last().unwrap()["id"].clone();
        let command = json!({"type": "run.interrupt", "commandId": command_id,
                             "threadId": self.thread, "runId": run});
        self.rpc
            .call("orchestration.dispatchCommand", command)
            .await
    }

    /// Has the CLI set its terminal's title.
    async fn title(&self, title: &str) {
        let step = self
            .launch
            .tell(&format!("printf '\\033]0;%s\\007' '{title}'"));
        self.launch.finished(step).await;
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
    // The permission mode allowed them all.
    assert_eq!(requests(&thread), []);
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

/// Esc fires no hook: only the transcript tells.
#[tokio::test]
async fn esc_during_a_tool_call_or_a_reply_interrupts_the_run() {
    for name in ["esc-in-tool", "esc-in-reply"] {
        let mut scene = Scene::start().await;
        let written = rows(name);
        let interrupted = |row: &Value| row.to_string().contains("[Request interrupted by user");
        let esc = written.iter().position(interrupted).unwrap();
        scene.play(&scene.here(&recorded(name))).await;
        scene.write_rows(&written[..esc]);
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(statuses(&scene.now().await), ["running"], "{name}");

        scene.write_rows(&written[esc..]);
        let thread = scene.after(1).await;
        assert_eq!(statuses(&thread), ["interrupted"], "{name}");
        assert!(items(&thread, "error").is_empty());
        for call in items(&thread, "command_execution") {
            assert_ne!(call["status"], "running");
        }
        scene
            .when("ready", |thread| {
                thread["providerSessions"][0]["status"] == "ready"
            })
            .await;
        assert_eq!(scene.shell().await["status"], "interrupted");

        // The CLI goes on, and the row stays where it is.
        scene
            .play(&scene.here(&[typed("p2", "again"), stop("p2", "ok")]))
            .await;
        let thread = scene.after(2).await;
        assert_eq!(statuses(&thread), ["interrupted", "completed"], "{name}");
    }
}

/// Claude then puts the prompt back in its input, and tells nobody but the terminal's title.
#[tokio::test]
async fn esc_before_claude_did_anything_interrupts_the_run() {
    let mut scene = Scene::start().await;
    scene.title("✳ Claude Code").await;
    scene.title("◐ Claude Code").await;
    scene.play(&scene.here(&recorded("esc-before-reply"))).await;
    scene.write_rows(&rows("esc-before-reply"));
    scene.title("◑ River story").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(statuses(&scene.now().await), ["running"]);
    scene.title("✳ River story").await;
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["interrupted"]);
}

#[tokio::test]
async fn a_title_that_says_idle_ends_no_turn_that_waits_for_the_user_or_finishes_by_itself() {
    let mut scene = Scene::start().await;
    // Claude never looked at work: the title does not mean what it did.
    scene.title("✳ Claude Code").await;
    scene.play(&[typed("p1", "one")]).await;
    scene.title("✳ Other").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(statuses(&scene.now().await), ["running"]);

    // A permission prompt or a question looks idle.
    scene.title("◐ Other").await;
    let ask = json!({"tool_use_id": "t1", "tool_name": "AskUserQuestion", "tool_input": {}});
    scene.play(&[payload("PreToolUse", "p1", ask)]).await;
    scene.title("✳ Other").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(statuses(&scene.now().await), ["running"]);
    scene.play(&[stop("p1", "done")]).await;
    scene.after(1).await;

    // The hook may come after the title.
    scene.title("◐ Other").await;
    scene.play(&[typed("p2", "two")]).await;
    scene.title("✳ Other").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    scene.play(&[stop("p2", "done")]).await;
    assert_eq!(statuses(&scene.after(2).await), ["completed"; 2]);
}

#[tokio::test]
async fn unknown_and_broken_transcript_rows_are_ignored() {
    let mut scene = Scene::start().await;
    scene.play(&scene.here(&[typed("p1", "one")])).await;
    let mut said = rows("esc-in-tool")
        .into_iter()
        .rfind(|row| row.to_string().contains("[Request interrupted by user"))
        .unwrap();
    let with = |key: &str, value: Value| {
        let mut row = said.clone();
        row["promptId"] = json!("p1");
        row[key] = value;
        row
    };
    let ignored = [
        with("promptId", json!("p0")),
        with("promptId", Value::Null),
        with("isSidechain", json!(true)),
        // The user typed the same words.
        with("origin", json!({"kind": "human"})),
        with(
            "message",
            json!({"content": "[Request interrupted by user]"}),
        ),
        with("message", json!([7])),
        with("type", json!("brand-new")),
        json!([1, 2]),
        json!("text"),
    ];
    scene.write_rows(&ignored);
    let file = scene.transcript();
    let add = |text: &[u8]| {
        use std::io::Write as _;
        let mut file = std::fs::File::options().append(true).open(&file).unwrap();
        file.write_all(text).unwrap();
    };
    add(b"not json\n\xff\xfe\n\n");
    said["promptId"] = json!("p1");
    let line = said.to_string();
    let (start, end) = line.split_at(100);
    // Read while it is being written.
    add(start.as_bytes());
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(statuses(&scene.now().await), ["running"]);
    add(format!("{end}\n").as_bytes());
    assert_eq!(statuses(&scene.after(1).await), ["interrupted"]);
}

#[tokio::test]
async fn a_cli_that_is_used_but_reports_nothing_gets_one_notice() {
    used_but_silent(true).await;
}

/// Claude Code 2.1.358 has written typed prompts both with and without an `origin`.
#[tokio::test]
async fn a_silent_cli_gets_its_notice_also_if_claude_does_not_say_who_typed() {
    used_but_silent(false).await;
}

async fn used_but_silent(says_who_typed: bool) {
    let mut scene = Scene::start().await;
    let mut written = rows("hooks-off");
    let prompt = written
        .iter()
        .position(|row| !row["origin"].is_null())
        .unwrap();
    if !says_who_typed {
        written[prompt].as_object_mut().unwrap().remove("origin");
    }
    // Left by an earlier launch of the session.
    let mut old = written[prompt].clone();
    old["timestamp"] = json!("2026-01-01T00:00:00.000Z");
    std::fs::write(scene.transcript(), format!("{old}\n")).unwrap();
    // `!ls` and `/model` have no prompt hook: they prove nothing.
    scene.write_rows(&written[..prompt]);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(notices(&scene.now().await), [""; 0]);

    scene.write_rows(&written[prompt..]);
    let thread = scene
        .when("told", |thread| !notices(thread).is_empty())
        .await;
    assert!(notices(&thread)[0].starts_with("Kiln can't follow this thread"));
    let notice = items(&thread, "system_notice")[0];
    assert_eq!(notice["runId"], Value::Null);
    assert_eq!(notice["level"], "warning");
    assert_eq!(thread["runs"], json!([]));

    scene.write_rows(&written[prompt..]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(notices(&scene.now().await).len(), 1);
}

#[tokio::test]
async fn a_cli_that_is_unused_or_reports_gets_no_notice() {
    let mut scene = Scene::start().await;
    scene.title("✳ Claude Code").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(notices(&scene.now().await), [""; 0]);
    let session = scene.launch.option("--session-id").unwrap().to_owned();
    let plain: Vec<Value> = recorded("plain")
        .into_iter()
        .map(|payload| in_session(&session, payload))
        .collect();
    scene.play(&plain[..1]).await;
    scene.write_rows(&rows("hooks-off"));
    scene.play(&plain[1..]).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(notices(&scene.after(1).await), [""; 0]);
}

/// Why a request of the CLI can't be answered from elsewhere.
const ANSWER: &str = "This thread runs in the terminal. Open its terminal to answer.";

/// The thread's requests as `(kind, status)`, in the order they were raised.
fn requests(thread: &Value) -> Vec<(&str, &str)> {
    let requests = thread["runtimeRequests"].as_array().unwrap();
    requests
        .iter()
        .map(|request| {
            (
                request["kind"].as_str().unwrap(),
                request["status"].as_str().unwrap(),
            )
        })
        .collect()
}

impl Scene {
    /// Has the CLI post a permission request, and returns it once the thread shows it.
    async fn asks(&mut self, payload: &Value) -> (Asked, Value) {
        let before = self.now().await["runtimeRequests"]
            .as_array()
            .unwrap()
            .len();
        let asked = self.launch.ask(payload).await;
        let thread = self
            .when("asked", |thread| requests(thread).len() > before)
            .await;
        (asked, thread["runtimeRequests"][before].clone())
    }

    /// Writes to the thread's terminal, as a client does.
    async fn press(&mut self, input: Value) {
        let mut write = json!({"threadId": self.thread, "terminalId": "agent"});
        let input = input.as_object().unwrap().clone();
        write.as_object_mut().unwrap().extend(input);
        self.rpc.ok("terminal.write", write).await;
    }

    async fn respond(&mut self, id: &str, request: &Value, answer: Value) -> Result<Value, String> {
        let mut command = json!({"type": "runtime-request.respond", "commandId": id,
                                 "threadId": self.thread, "requestId": request["id"]});
        let answer = answer.as_object().unwrap().clone();
        command.as_object_mut().unwrap().extend(answer);
        self.rpc
            .call("orchestration.dispatchCommand", command)
            .await
            .map_err(|error| {
                let message = &error["cause"][0]["error"]["message"];
                message.as_str().unwrap().to_owned()
            })
    }
}

/// What Claude reads in the body of an answered hook.
fn decision(body: &Value) -> &Value {
    let answer = &body["hookSpecificOutput"];
    assert_eq!(answer["hookEventName"], "PermissionRequest", "{body}");
    &answer["decision"]
}

#[tokio::test]
async fn a_request_is_approved_or_declined_from_elsewhere() {
    let mut scene = Scene::start().await;
    let hooks = recorded("permission");
    scene.play(&hooks[..2]).await;
    let (asked, request) = scene.asks(&hooks[2]).await;
    assert_eq!(request["responseCapability"]["type"], "live");
    assert!(asked.waits());
    let accept = json!({"decision": "accept"});
    scene.respond("a", &request, accept).await.unwrap();
    let (status, body) = asked.answer().await;
    assert_eq!(status, 200);
    assert_eq!(decision(&body)["behavior"], "allow");
    assert_eq!(decision(&body)["updatedInput"], hooks[2]["tool_input"]);
    scene.play(&hooks[3..5]).await;
    let thread = scene.after(1).await;
    assert_eq!(requests(&thread), [("command", "resolved")]);
    assert_eq!(thread["runtimeRequests"][0]["decision"], "accept");

    scene.play(&hooks[5..7]).await;
    let (asked, request) = scene.asks(&hooks[7]).await;
    let decline = json!({"decision": "decline"});
    scene.respond("d", &request, decline).await.unwrap();
    let (_, body) = asked.answer().await;
    assert_eq!(
        *decision(&body),
        json!({"behavior": "deny", "message": "User declined tool execution."})
    );
    // Claude reads that and says something.
    scene
        .play(&[stop(hooks[7]["prompt_id"].as_str().unwrap(), "ok")])
        .await;
    let thread = scene.after(2).await;
    assert_eq!(statuses(&thread), ["completed", "completed"]);
    assert_eq!(thread["runtimeRequests"][1]["decision"], "decline");
}

/// Whether the last request can be answered in the terminal alone.
fn only_there(thread: &Value) -> bool {
    let requests = thread["runtimeRequests"].as_array().unwrap();
    let last = requests.last();
    last.is_some_and(|last| last["responseCapability"]["type"] == "not_resumable")
}

#[tokio::test]
async fn a_question_is_answered_from_elsewhere() {
    let mut scene = Scene::start().await;
    let hooks = recorded("question");
    scene.play(&hooks[..2]).await;
    let (asked, request) = scene.asks(&hooks[2]).await;
    let answers = json!({"answers": {"Red or blue?": "Blue"}});
    scene.respond("a", &request, answers).await.unwrap();
    let (_, body) = asked.answer().await;
    assert_eq!(
        *decision(&body),
        json!({"behavior": "allow", "updatedInput": {
            "questions": hooks[2]["tool_input"]["questions"],
            "answers": {"Red or blue?": "Blue"},
        }})
    );
    scene.play(&hooks[3..]).await;
    let thread = scene.after(1).await;
    assert_eq!(requests(&thread), [("user_input", "resolved")]);
}

/// T3's clients also offer to allow for the session, to cancel, and to say why not.
#[tokio::test]
async fn every_answer_offered_reaches_the_cli_as_it_was_meant() {
    let mut scene = Scene::start().await;
    scene.play(&[typed("p1", "go")]).await;
    let mut ask = recorded("permission")[2].clone();
    let accept = json!({"behavior": "allow", "updatedInput": ask["tool_input"]});
    let mut session = accept.clone();
    session["updatedPermissions"] = ask["permission_suggestions"].clone();
    session["updatedPermissions"][0]["destination"] = json!("session");
    let cancel = json!({"behavior": "deny", "message": "User cancelled tool execution.",
                        "interrupt": true});
    let answers = [
        ("accept", accept),
        ("acceptForSession", session),
        ("cancel", cancel),
    ];
    for (given, expected) in answers {
        let (asked, request) = scene.asks(&ask).await;
        let answer = json!({"decision": given});
        scene.respond(given, &request, answer).await.unwrap();
        assert_eq!(*decision(&asked.answer().await.1), expected, "{given}");
    }

    // A plan is approved once: there is no rule for the plans to come.
    ask["tool_name"] = json!("ExitPlanMode");
    ask["tool_input"] = json!({"plan": "# Plan"});
    ask.as_object_mut()
        .unwrap()
        .remove("permission_suggestions");
    let (asked, request) = scene.asks(&ask).await;
    let thread = scene.now().await;
    let items = items(&thread, "approval_request");
    let options = items.last().unwrap()["options"].as_array().unwrap().clone();
    let offered: Vec<_> = options.iter().map(|option| &option["decision"]).collect();
    assert_eq!(offered, ["cancel", "decline", "accept"]);
    let answer = json!({"decision": "accept"});
    scene.respond("plan", &request, answer).await.unwrap();
    assert_eq!(
        *decision(&asked.answer().await.1),
        json!({"behavior": "allow", "updatedInput": {"plan": "# Plan"}})
    );
}

#[tokio::test]
async fn an_answer_in_the_terminal_is_the_one_that_counts() {
    let mut scene = Scene::start().await;
    let hooks = recorded("permission");
    // Seen by the title while the command still runs, and by its result.
    for by_title in [true, false] {
        let prompt = format!("p-{by_title}");
        scene.play(&[typed(&prompt, "go")]).await;
        scene.title("◐ Working").await;
        let (asked, request) = scene.asks(&hooks[2]).await;
        scene.title("✳ Waiting").await;
        if by_title {
            scene.title("◐ Working").await;
        } else {
            scene.play(&hooks[3..4]).await;
        }
        // The hook is let go without a word.
        assert_eq!(asked.answer().await, (204, Value::Null));
        let answer = json!({"decision": "decline"});
        let refused = scene.respond(&prompt, &request, answer).await.unwrap_err();
        assert!(
            refused.ends_with("is no longer pending.") || refused.ends_with("is resolved."),
            "{refused}"
        );
        let thread = scene
            .when("answered", |thread| {
                requests(thread).last() == Some(&("command", "resolved"))
            })
            .await;
        let last = thread["runtimeRequests"].as_array().unwrap().last();
        assert!(last.unwrap().get("decision").is_none());
    }
}

#[tokio::test]
async fn of_two_answers_from_elsewhere_one_counts_and_the_other_is_told() {
    let mut scene = Scene::start().await;
    let hooks = recorded("permission");
    scene.play(&hooks[..2]).await;
    let (asked, request) = scene.asks(&hooks[2]).await;
    let mut other = scene.cli.harness.rpc().await;
    let command = |id: &str, decision: &str| {
        json!({"type": "runtime-request.respond", "commandId": id, "threadId": scene.thread,
               "requestId": request["id"], "decision": decision})
    };
    let (accept, decline) = (command("a", "accept"), command("d", "decline"));
    let answers = tokio::join!(
        scene.rpc.call("orchestration.dispatchCommand", accept),
        other.call("orchestration.dispatchCommand", decline),
    );
    let (behavior, late) = match answers {
        (Ok(_), Err(late)) => ("allow", late),
        (Err(late), Ok(_)) => ("deny", late),
        both => panic!("{both:?}"),
    };
    let late = late["cause"][0]["error"]["message"].as_str().unwrap();
    assert!(late.ends_with("is resolved."), "{late}");
    assert_eq!(decision(&asked.answer().await.1)["behavior"], behavior);
}

/// Claude Code hangs up when its prompt is left with Esc, and when its own limit is over.
#[tokio::test]
async fn a_request_whose_hook_is_gone_waits_for_the_terminal_alone() {
    let mut scene = Scene::start().await;
    let hooks = recorded("permission");
    scene.play(&hooks[..2]).await;
    let (asked, request) = scene.asks(&hooks[2]).await;
    asked.hang_up();
    let thread = scene.when("hung up", only_there).await;
    assert_eq!(requests(&thread), [("command", "pending")]);
    let answer = json!({"decision": "accept"});
    let refused = scene.respond("a", &request, answer).await.unwrap_err();
    assert_eq!(refused, ANSWER);
}

#[tokio::test]
async fn a_server_that_stops_leaves_the_cli_its_prompt() {
    let mut scene = Scene::start().await;
    let hooks = recorded("permission");
    scene.play(&hooks[..2]).await;
    let hook = scene.launch.hooks("PermissionRequest")[0].clone();
    // Not from the CLI, which ends with the server here.
    let post = reqwest::Client::new()
        .post(hook["url"].as_str().unwrap())
        .header(
            "Authorization",
            hook["headers"]["Authorization"].as_str().unwrap(),
        )
        .body(hooks[2].to_string());
    let waits = tokio::spawn(async move {
        match post.send().await {
            Ok(response) => response.text().await.unwrap_or_default(),
            Err(_) => String::new(),
        }
    });
    scene
        .when("asked", |thread| !requests(thread).is_empty())
        .await;
    assert!(!waits.is_finished());
    let stopped = Instant::now();
    scene.cli = scene.cli.restart().await;
    let answer = tokio::time::timeout(Duration::from_secs(1), waits).await;
    assert_eq!(answer.unwrap().unwrap(), "", "nothing was decided");
    println!("stopped and started in {:?}", stopped.elapsed());
    scene.rpc = scene.cli.harness.rpc().await;
    let thread = scene.after(1).await;
    assert_eq!(requests(&thread), [("command", "cancelled")]);
}

#[tokio::test]
async fn a_request_nobody_answered_in_time_waits_for_the_terminal_alone() {
    let mut scene = Scene::answerable_for(Duration::from_millis(500)).await;
    let hooks = scene.here(&recorded("permission"));
    scene.play(&hooks[..2]).await;
    let (hook, request) = scene.asks(&hooks[2]).await;
    assert_eq!(request["responseCapability"]["type"], "live");
    let thread = scene.when("out of time", only_there).await;
    assert_eq!(requests(&thread), [("command", "pending")]);
    let request = &thread["runtimeRequests"][0];
    assert_eq!(
        request["responseCapability"],
        json!({"type": "not_resumable", "reason": ANSWER})
    );
    // Claude's own prompt is left as it is.
    assert_eq!(hook.answer().await, (204, Value::Null));
    let asked = items(&thread, "approval_request")[0];
    assert_eq!(asked["prompt"], "touch a.txt && echo hi > b.txt");
    // T3's clients show it beside the buttons they turn off.
    assert_eq!(asked["reason"], ANSWER);
    assert_eq!(asked["status"], "waiting");
    let shell = scene.shell().await;
    assert_eq!(shell["pendingRuntimeRequest"]["id"], request["id"]);

    // Nobody can answer it from here.
    for decision in ["accept", "decline"] {
        let error = scene
            .rpc
            .call(
                "orchestration.dispatchCommand",
                json!({"type": "runtime-request.respond", "commandId": decision,
                       "threadId": scene.thread, "requestId": request["id"],
                       "decision": decision}),
            )
            .await
            .unwrap_err();
        assert_eq!(error["cause"][0]["error"]["message"], ANSWER);
    }
    assert_eq!(requests(&scene.now().await), [("command", "pending")]);

    // Approved there: the command ran.
    scene.play(&hooks[3..5]).await;
    let thread = scene.after(1).await;
    assert_eq!(requests(&thread), [("command", "resolved")]);
    assert_eq!(items(&thread, "approval_request")[0]["status"], "completed");
    assert_eq!(statuses(&thread), ["completed"]);
    assert!(scene.shell().await["pendingRuntimeRequest"].is_null());

    // Refused there with Esc, which stops the turn.
    scene.play(&hooks[5..]).await;
    scene
        .when("asked again", |thread| requests(thread).len() == 2)
        .await;
    let mut refusal = rows("esc-in-tool")
        .into_iter()
        .rfind(|row| row.to_string().contains("[Request interrupted by user"))
        .unwrap();
    refusal["promptId"] = hooks[5]["prompt_id"].clone();
    scene.write_rows(&[refusal]);
    let thread = scene.after(2).await;
    assert_eq!(statuses(&thread), ["completed", "interrupted"]);
    assert_eq!(requests(&thread)[1], ("command", "cancelled"));
    assert!(scene.shell().await["pendingRuntimeRequest"].is_null());
}

/// Allowing a long command, or refusing one and saying what to do instead: no hook tells of
/// either, but Claude's title stops saying that it waits.
#[tokio::test]
async fn a_request_is_answered_once_claude_is_seen_working_again() {
    let mut scene = Scene::start().await;
    let hooks = scene.here(&recorded("permission"));
    scene.title("◐ Working").await;
    scene.play(&hooks[..3]).await;
    // Still the spinner of before the request.
    scene.title("◑ Working").await;
    scene
        .when("asked", |thread| !requests(thread).is_empty())
        .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(requests(&scene.now().await), [("command", "pending")]);

    scene.title("✳ Waiting").await;
    scene.title("◐ Working").await;
    let thread = scene
        .when("answered", |thread| {
            requests(thread) == [("command", "resolved")]
        })
        .await;
    assert_eq!(statuses(&thread), ["running"]);
    // The command may still run, and how the request was answered is not known.
    assert_eq!(items(&thread, "command_execution")[0]["status"], "running");
    assert!(thread["runtimeRequests"][0].get("decision").is_none());
}

#[tokio::test]
async fn claudes_questions_wait_for_the_terminal_too() {
    let mut scene = Scene::answerable_for(Duration::ZERO).await;
    let hooks = recorded("question");
    scene.play(&hooks[..3]).await;
    let thread = scene.when("out of time", only_there).await;
    assert_eq!(requests(&thread), [("user_input", "pending")]);
    let question = &items(&thread, "user_input_request")[0]["questions"][0];
    assert_eq!(question["question"], "Red or blue?");
    assert_eq!(question["options"][1]["label"], "Blue");
    let request = thread["runtimeRequests"][0]["id"].clone();
    let shell = scene.shell().await;
    assert_eq!(shell["pendingRuntimeRequest"]["kind"], "user_input");
    let error = scene
        .rpc
        .call(
            "orchestration.dispatchCommand",
            json!({"type": "runtime-request.respond", "commandId": "answer",
                   "threadId": scene.thread, "requestId": request,
                   "answers": {"Red or blue?": "Blue"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(error["cause"][0]["error"]["message"], ANSWER);

    scene.play(&hooks[3..]).await;
    let thread = scene.after(1).await;
    assert_eq!(requests(&thread), [("user_input", "resolved")]);
}

/// Claude's web-fetch subagents fire no `SubagentStart` or `SubagentStop`.
#[tokio::test]
async fn an_unreported_subagents_requests_show_in_the_turn() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent-permission");
    let answers = hooks
        .iter()
        .position(|hook| hook["hook_event_name"] == "PostToolUse")
        .unwrap();
    scene.play(&hooks[..answers]).await;
    let thread = scene
        .when("asked twice", |thread| requests(thread).len() == 2)
        .await;
    assert_eq!(requests(&thread), [("command", "pending"); 2]);
    let asked = items(&thread, "approval_request");
    assert_eq!(asked[0]["prompt"], "WebFetch https://example.com");
    assert_eq!(asked[1]["prompt"], "WebFetch https://example.org");
    // Each is over with its own call.
    scene.play(&hooks[answers..=answers]).await;
    scene
        .when("one answered", |thread| {
            requests(thread) == [("command", "resolved"), ("command", "pending")]
        })
        .await;
    // A refused one has no result, but the subagent goes on and stops.
    let mut stopped = payload("SubagentStop", "p", json!({}));
    stopped["agent_id"] = hooks[answers - 1]["agent_id"].clone();
    scene.play(&[stopped]).await;
    let thread = scene
        .when("both answered", |thread| {
            requests(thread) == [("command", "resolved"); 2]
        })
        .await;
    assert_eq!(statuses(&thread), ["running"]);
}

#[tokio::test]
async fn a_request_says_what_it_would_allow() {
    let mut scene = Scene::start().await;
    scene.play(&[typed("p1", "go")]).await;
    let asks = [
        ("Write", json!({"file_path": "/work/a", "content": "x"})),
        ("Read", json!({"file_path": "/etc/hosts"})),
        ("mcp__x__find", json!({"q": 1})),
        ("ExitPlanMode", json!({"plan": "# Plan"})),
    ];
    for (tool, input) in &asks {
        // Without its PreToolUse, which may be missed.
        let call = json!({"tool_name": tool, "tool_input": input});
        let ask = payload("PermissionRequest", "p1", call.clone());
        let mut done = payload("PostToolUse", "p1", call);
        done["tool_use_id"] = json!(format!("t-{tool}"));
        done["tool_response"] = json!("ok");
        scene.play(&[ask, done]).await;
    }
    scene.play(&[stop("p1", "ok")]).await;
    let thread = scene.after(1).await;
    let asked: Vec<_> = items(&thread, "approval_request")
        .iter()
        .map(|item| (item["requestKind"].clone(), item["prompt"].clone()))
        .collect();
    let expected = [
        ("file-change", "/work/a"),
        ("file-read", "/etc/hosts"),
        ("command", "mcp__x__find {\"q\":1}"),
        ("permission", "Start work on the plan"),
    ];
    assert_eq!(
        asked,
        expected.map(|(kind, prompt)| (json!(kind), json!(prompt)))
    );
    let resolved = |(_, status): &(&str, &str)| *status == "resolved";
    assert!(requests(&thread).iter().all(resolved));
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
    let cli = ClaudeCli::start_with(|options| options.terminal_waits.start = hold).await;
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
async fn stop_types_esc_and_the_run_ends_once_claude_says_so() {
    let mut scene = Scene::start().await;
    let written = rows("esc-in-tool");
    let interrupted = |row: &Value| row.to_string().contains("[Request interrupted by user");
    let esc = written.iter().find(|row| interrupted(row)).unwrap();
    let prompt = esc["promptId"].as_str().unwrap();
    scene.title("◐ Work").await;
    scene.play(&scene.here(&[typed(prompt, "one")])).await;

    scene.stop("s1").await.unwrap();
    assert_eq!(scene.launch.typed(50).await, ESC);
    // Claude has not stopped yet, so the thread does not say it has.
    let thread = scene.now().await;
    assert_eq!(statuses(&thread), ["running"]);
    assert_eq!(items(&thread, "run_interrupt_request").len(), 1);

    scene.title("✳ Work").await;
    scene.write_rows(std::slice::from_ref(esc));
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["interrupted"]);
    assert_eq!(items(&thread, "run_interrupt_result").len(), 1);
    assert!(scene.launch.alive());
    assert_eq!(scene.launch.typed(25).await, "", "one key was enough");
}

/// An open menu, a list of suggestions or vim's insert mode takes the first Esc.
#[tokio::test]
async fn esc_is_pressed_again_only_while_claude_works_on_the_turn() {
    let mut scene = Scene::start().await;
    scene.title("◐ Work").await;
    scene.play(&scene.here(&[typed("p1", "one")])).await;
    scene.stop("s1").await.unwrap();
    // Pressing Stop again meanwhile adds no key of its own.
    scene.stop("s2").await.unwrap();
    assert_eq!(scene.launch.typed(50).await, ESC);
    assert_eq!(scene.launch.typed(8).await, "");
    assert_eq!(scene.launch.typed(30).await, ESC);
    // It worked, and Claude at once took up a message that was queued: that turn is not stopped.
    let mut esc = rows("esc-in-tool")
        .into_iter()
        .rfind(|row| row.to_string().contains("[Request interrupted by user"))
        .unwrap();
    esc["promptId"] = json!("p1");
    scene.write_rows(&[esc]);
    scene.play(&scene.here(&[typed("p2", "queued")])).await;
    assert_eq!(scene.launch.typed(30).await, "");
    scene.play(&[stop("p2", "done")]).await;
    let thread = scene.after(2).await;
    assert_eq!(statuses(&thread), ["interrupted", "completed"]);
}

/// The title shows Claude idle then, as it does at the end of a turn.
#[tokio::test]
async fn stop_refuses_what_claude_waits_for_at_once() {
    let mut scene = Scene::start().await;
    scene.title("◐ Work").await;
    scene.play(&recorded("permission")[..3]).await;
    scene.title("✳ Work").await;
    scene.stop("s1").await.unwrap();
    assert_eq!(scene.launch.typed(10).await, ESC);
    assert_eq!(scene.launch.typed(25).await, "", "the prompt is closed");
    assert_eq!(statuses(&scene.now().await), ["running"]);
}

/// At its prompt, Esc is a shortcut: two of them clear what is typed there, or rewind.
#[tokio::test]
async fn stop_types_nothing_when_no_turn_runs() {
    let mut scene = Scene::start().await;
    let all = |id: &str, thread: &str| json!({"type": "thread.stop", "commandId": id, "threadId": thread});
    let thread = scene.thread.clone();
    let dispatch = "orchestration.dispatchCommand";
    scene.rpc.ok(dispatch, all("s1", &thread)).await;
    scene.title("◐ Work").await;
    scene.play(&[typed("p1", "one"), stop("p1", "done")]).await;
    scene.title("✳ Work").await;
    scene.after(1).await;
    scene.rpc.ok(dispatch, all("s2", &thread)).await;
    scene.stop("s3").await.unwrap_err();
    assert_eq!(scene.launch.typed(20).await, "");

    // The title shows the turn's end before its hook does.
    scene.title("◐ Work").await;
    scene.play(&[typed("p2", "two")]).await;
    scene.title("✳ Work").await;
    scene.stop("s4").await.unwrap();
    scene.play(&[stop("p2", "done")]).await;
    assert_eq!(scene.launch.typed(25).await, "");
    assert_eq!(statuses(&scene.after(2).await), ["completed"; 2]);
}

#[tokio::test]
async fn a_cli_that_goes_on_after_a_stop_is_not_shown_as_stopped() {
    let limit = Duration::from_secs(2);
    let cli = ClaudeCli::start_with(|options| options.terminal_waits.stop = limit).await;
    let mut scene = Scene::on(cli).await;
    let session = scene.launch.option("--session-id").unwrap().to_owned();
    scene.title("◐ Work").await;
    scene
        .play(&[in_session(&session, typed("p1", "one"))])
        .await;
    scene.stop("s1").await.unwrap();
    let thread = scene
        .when("told", |thread| !items(thread, "system_notice").is_empty())
        .await;
    assert_eq!(
        items(&thread, "system_notice")[0]["message"],
        "Claude Code did not stop within 2 seconds, and the turn goes on. Open this thread's \
         terminal to stop it there with Esc."
    );
    // T3's clients show it by this.
    let request = |thread: &Value| items(thread, "run_interrupt_request")[0].clone();
    assert!(request(&thread)["unresponsiveAt"].is_string());
    assert_eq!(statuses(&thread), ["running"]);
    // What was pressed so far, and then nothing.
    assert!(scene.launch.typed(10).await.starts_with(ESC));
    assert_eq!(scene.launch.typed(20).await, "");

    // It can be tried again.
    scene.stop("s2").await.unwrap();
    assert_eq!(scene.launch.typed(30).await, ESC);
    assert!(request(&scene.now().await)["unresponsiveAt"].is_null());
    scene
        .play(&[in_session(&session, stop("p1", "done"))])
        .await;
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["completed"]);
    assert_eq!(items(&thread, "system_notice").len(), 1);
}

#[tokio::test]
async fn telegram_stops_a_turn_and_tells_when_the_cli_goes_on() {
    let bot = FakeTelegram::start().await;
    let mut scene = with_telegram(&bot).await;
    scene.play(&recorded("plain")).await;
    let said = |part: &str| {
        let sent = bot.sent().into_iter();
        sent.filter(|(_, text)| text.contains(part)).count()
    };
    until(|| said("Completed") == 1).await;
    let topic = bot.topics()[0].1;

    for n in 1..=2 {
        scene.title("◐ Work").await;
        if n == 1 {
            scene.play(&[typed("p1", "one")]).await;
        }
        bot.push(support::telegram::typed(1 + n, topic, "/stop"));
        assert!(scene.launch.typed(100).await.starts_with(ESC));
        until(|| said("Stopping the current run") == n as usize).await;
        until(|| said("Did not stop") == n as usize).await;
    }
    assert_eq!(statuses(&scene.now().await).last(), Some(&"running"));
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

/// A thread whose server has a bot, paired to [`OWNER`].
async fn with_telegram(bot: &FakeTelegram) -> Scene {
    let base = bot.base.clone();
    with_telegram_on(bot, |options| {
        options.telegram.api_base = base;
        options.terminal_waits.stop = Duration::from_secs(2);
    })
    .await
}

async fn with_telegram_on(bot: &FakeTelegram, tweak: impl FnOnce(&mut ServerOptions)) -> Scene {
    let mut scene = Scene::on(ClaudeCli::start_with(tweak).await).await;
    pair(&mut scene, bot).await;
    scene
}

async fn pair(scene: &mut Scene, bot: &FakeTelegram) {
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
    until(|| said(bot, "Telegram is paired")).await;
}

fn said(bot: &FakeTelegram, part: &str) -> bool {
    bot.sent().iter().any(|(_, text)| text.contains(part))
}

#[tokio::test]
async fn telegram_tells_of_a_finished_turn_as_in_a_chat_thread() {
    let bot = FakeTelegram::start().await;
    let scene = with_telegram(&bot).await;
    scene.play(&recorded("plain")).await;
    until(|| said(&bot, "In the terminal\nCompleted\n\none")).await;
}

/// Allows approvals from Telegram, which is off at first.
async fn allow_approvals(scene: &mut Scene) {
    let allow = json!({"action": "setRemoteApprovals", "enabled": true});
    scene.rpc.ok("kiln.telegram.configure", allow).await;
}

/// The buttons of the message sent with `part` in it.
async fn buttons(bot: &FakeTelegram, part: &str) -> Vec<(String, String)> {
    let with_part = |sent: &Value| {
        sent["text"]
            .as_str()
            .is_some_and(|text| text.contains(part))
    };
    keyboard(&bot.wait_for("sendMessage", with_part).await)
}

/// Taps a button and returns what Telegram shows the user.
async fn tap(bot: &FakeTelegram, update: i64, button: &str) -> String {
    bot.push(press(update, OWNER, button));
    let id = update.to_string();
    let of_tap = |answer: &Value| answer["callback_query_id"] == id;
    let answer = bot.wait_for("answerCallbackQuery", of_tap).await;
    answer["text"].as_str().unwrap().to_owned()
}

/// What a message was changed to, once it ends with `end`.
async fn rewritten(bot: &FakeTelegram, end: &str) -> Value {
    let ends = |edit: &Value| {
        edit["text"]
            .as_str()
            .is_some_and(|text| text.ends_with(end))
    };
    bot.wait_for("editMessageText", ends).await
}

#[tokio::test]
async fn telegram_approves_declines_and_answers_questions() {
    let bot = FakeTelegram::start().await;
    let mut scene = with_telegram(&bot).await;
    allow_approvals(&mut scene).await;
    let hooks = recorded("permission");
    scene.play(&hooks[..2]).await;
    let (hook, _) = scene.asks(&hooks[2]).await;
    let offered = buttons(&bot, "touch a.txt").await;
    assert_eq!(labels(&offered), ["Approve", "Decline"]);
    assert_eq!(tap(&bot, 2, data(&offered, "Approve")).await, "Approved.");
    assert_eq!(decision(&hook.answer().await.1)["behavior"], "allow");
    rewritten(&bot, "Answered.").await;
    let late = tap(&bot, 3, data(&offered, "Decline")).await;
    assert_eq!(late, "This request is no longer pending.");
    scene.play(&hooks[3..7]).await;

    let (hook, _) = scene.asks(&hooks[7]).await;
    let offered = buttons(&bot, "rm a.txt").await;
    assert_eq!(tap(&bot, 4, data(&offered, "Decline")).await, "Declined.");
    assert_eq!(decision(&hook.answer().await.1)["behavior"], "deny");

    // A question needs no permission for approvals.
    let question = recorded("question");
    scene.play(&question[..2]).await;
    let (hook, _) = scene.asks(&question[2]).await;
    let offered = buttons(&bot, "Red or blue?").await;
    assert_eq!(tap(&bot, 5, data(&offered, "Blue")).await, "Answered.");
    let body = hook.answer().await.1;
    let answers = &decision(&body)["updatedInput"]["answers"];
    assert_eq!(*answers, json!({"Red or blue?": "Blue"}));
}

#[tokio::test]
async fn telegram_offers_no_approval_while_its_setting_is_off() {
    let bot = FakeTelegram::start().await;
    let mut scene = with_telegram(&bot).await;
    let hooks = recorded("permission");
    scene.play(&hooks[..3]).await;
    assert!(buttons(&bot, "touch a.txt").await.is_empty());
    scene.play(&hooks[3..5]).await;

    // Turned off after the buttons were sent.
    allow_approvals(&mut scene).await;
    scene.play(&hooks[5..7]).await;
    let (hook, _) = scene.asks(&hooks[7]).await;
    let offered = buttons(&bot, "rm a.txt").await;
    let off = json!({"action": "setRemoteApprovals", "enabled": false});
    scene.rpc.ok("kiln.telegram.configure", off).await;
    let told = tap(&bot, 2, data(&offered, "Approve")).await;
    assert_eq!(told, "That button no longer works.");
    assert!(hook.waits());
}

#[tokio::test]
async fn telegram_takes_its_buttons_back_when_the_time_to_answer_runs_out() {
    let bot = FakeTelegram::start().await;
    let base = bot.base.clone();
    let mut scene = with_telegram_on(&bot, |options| {
        options.telegram.api_base = base;
        options.terminal_waits.answer = Duration::from_secs(2);
    })
    .await;
    allow_approvals(&mut scene).await;
    let hooks = recorded("permission");
    scene.play(&hooks[..3]).await;
    let offered = buttons(&bot, "touch a.txt").await;
    let edited = rewritten(&bot, ANSWER).await;
    assert!(keyboard(&edited).is_empty(), "{edited}");
    let late = tap(&bot, 2, data(&offered, "Approve")).await;
    assert_ne!(late, "Approved.");
    assert_eq!(requests(&scene.now().await), [("command", "pending")]);
    scene.play(&hooks[3..5]).await;
    until(|| said(&bot, "Completed")).await;

    let question = recorded("question");
    scene.play(&question[..3]).await;
    let offered = buttons(&bot, "Red or blue?").await;
    assert_eq!(labels(&offered), ["Red", "Blue"]);
    let edited = |edit: &Value| {
        let text = edit["text"].as_str().unwrap_or_default();
        text.contains("Red or blue?") && text.ends_with(ANSWER)
    };
    let edited = bot.wait_for("editMessageText", edited).await;
    assert!(keyboard(&edited).is_empty(), "{edited}");
}

/// The chat is paired only once the time to answer is over.
#[tokio::test]
async fn telegram_tells_of_a_request_but_offers_no_answer() {
    let bot = FakeTelegram::start().await;
    let base = bot.base.clone();
    let cli = ClaudeCli::start_with(|options| {
        options.telegram.api_base = base;
        options.terminal_waits.answer = Duration::ZERO;
    });
    let mut scene = Scene::on(cli.await).await;
    let last = || bot.sent().pop().unwrap().1;

    let hooks = recorded("permission");
    scene.play(&hooks[..3]).await;
    scene.when("out of time", only_there).await;
    pair(&mut scene, &bot).await;
    allow_approvals(&mut scene).await;
    until(|| said(&bot, "Needs approval")).await;
    assert_eq!(
        last(),
        format!(
            "In the terminal\nNeeds approval\n\nRun this command:\n\n\
             <pre>touch a.txt &amp;&amp; echo hi &gt; b.txt</pre>\n\n{ANSWER}"
        )
    );
    for call in bot.calls("sendMessage") {
        assert!(call.payload["reply_markup"].is_null(), "{call:?}");
    }
}

#[tokio::test]
async fn telegram_tells_once_when_a_background_subagent_and_its_turn_are_done() {
    let bot = FakeTelegram::start().await;
    let scene = with_telegram(&bot).await;
    let hooks = recorded("subagent");
    let stop = at(&hooks, "Stop", None, 0);
    // The report takes a moment to follow the subagent's stop.
    scene.play(&hooks[..=stop]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let report = at(&hooks, "UserPromptSubmit", None, 1);
    scene.play(&hooks[stop + 1..report]).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    scene.play_with_reports(&hooks[report..]).await;
    until(|| said(&bot, "In the terminal\nCompleted\n\nWOKE")).await;
    assert!(!said(&bot, "LAUNCHED"), "{:?}", bot.sent());
}

/// Where a payload of the recording is: the `n`th (from 0) of `event`, from `agent` if given.
fn at(payloads: &[Value], event: &str, agent: Option<&Value>, n: usize) -> usize {
    let mut found = payloads.iter().enumerate().filter(|(_, payload)| {
        payload["hook_event_name"] == event && agent.is_none_or(|id| &payload["agent_id"] == id)
    });
    found.nth(n).unwrap().0
}

/// Title and status of each subagent in the list. The cards must say the same.
fn subagents(thread: &Value) -> Vec<(&str, &str)> {
    let rows = thread["subagents"].as_array().unwrap();
    let cards = items(thread, "subagent");
    assert_eq!(cards.len(), rows.len());
    rows.iter()
        .map(|row| {
            let card = cards.iter().find(|card| card["subagentId"] == row["id"]);
            let card = card.unwrap();
            assert_eq!(card["status"], row["status"]);
            assert_eq!(card["title"], row["title"]);
            assert_eq!(card["childThreadId"], row["childThreadId"]);
            (
                row["title"].as_str().unwrap(),
                row["status"].as_str().unwrap(),
            )
        })
        .collect()
}

/// The kind and description of the background work the thread's shell lists.
fn background(shell: &Value) -> Vec<(&str, &str)> {
    let tasks = shell["pendingBackgroundTasks"].as_array().unwrap();
    tasks
        .iter()
        .map(|task| {
            (
                task["kind"].as_str().unwrap(),
                task["description"].as_str().unwrap(),
            )
        })
        .collect()
}

impl Scene {
    /// The thread of the `n`th subagent.
    async fn child(&mut self, n: usize) -> Value {
        let id = self.now().await["subagents"][n]["childThreadId"].clone();
        let input = json!({"threadId": id});
        self.rpc
            .ok("orchestration.getThreadProjection", input)
            .await
    }

    /// The thread's shell, once it lists this background work.
    async fn background_is(&mut self, expected: &[(&str, &str)]) -> Value {
        let started = Instant::now();
        loop {
            let shell = self.shell().await;
            if background(&shell) == expected {
                return shell;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "{shell:#}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The `n`th subagent's thread, once `ready`.
    async fn child_when(&mut self, n: usize, ready: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            let child = self.child(n).await;
            if ready(&child) {
                return child;
            }
            assert!(started.elapsed() < Duration::from_secs(15), "{child:#}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// The types and texts of a subagent's conversation.
fn conversation(child: &Value) -> Vec<(&str, &str)> {
    let items = child["turnItems"].as_array().unwrap();
    items
        .iter()
        .map(|item| {
            let said = item["text"].as_str().or(item["input"].as_str());
            (item["type"].as_str().unwrap(), said.unwrap_or_default())
        })
        .collect()
}

const PROMPT: &str = "Run ls in bash, then sleep 6 in bash, then reply with exactly SUB_DONE.";

#[tokio::test]
async fn a_background_subagent_has_a_thread_of_its_own_and_keeps_the_parent_working() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent");
    let agent = &hooks[at(&hooks, "SubagentStart", None, 0)]["agent_id"];
    let first_call = at(&hooks, "PreToolUse", Some(agent), 0);
    scene.play(&hooks[..=first_call]).await;
    let child = scene
        .child_when(0, |child| {
            child["turnItems"].as_array().is_some_and(|i| i.len() == 2)
        })
        .await;
    assert_eq!(conversation(&child)[0], ("user_message", PROMPT));
    let call = &child["turnItems"][1];
    assert_eq!(call["type"], "command_execution");
    assert_eq!(call["status"], "running");
    assert_eq!(child["thread"]["creationSource"], "provider");
    assert_eq!(child["thread"]["lineage"]["parentThreadId"], scene.thread);

    // The parent's own turn is over, and yet the thread is not done.
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["completed"]);
    assert_eq!(
        subagents(&thread),
        [("List files (general-purpose)", "running")]
    );
    assert!(items(&thread, "dynamic_tool").is_empty());
    assert!(items(&thread, "command_execution").is_empty());
    let shell = scene.shell().await;
    assert_eq!(
        background(&shell),
        [("subagent", "List files (general-purpose)")]
    );
    assert_eq!(shell["runningSubagentCount"], 1);

    // Its stop still lists it as running.
    let stop = at(&hooks, "SubagentStop", Some(agent), 0);
    scene.play(&hooks[first_call + 1..=stop]).await;
    let thread = scene
        .when("done", |thread| {
            thread["subagents"][0]["status"] == "completed"
        })
        .await;
    assert_eq!(thread["subagents"][0]["result"], "SUB_DONE");
    let child = scene.child(0).await;
    let said = conversation(&child);
    assert_eq!(said.len(), 4);
    assert_eq!(said[3], ("assistant_message", "SUB_DONE"));
    assert!(child["turnItems"][1]["output"].is_string());
    // Should the turn Claude begins for it never come, the thread is done all the same.
    let shell = scene.background_is(&[]).await;
    assert_eq!(shell["runningSubagentCount"], Value::Null);

    // Claude goes on by itself.
    scene.play_with_reports(&hooks[stop + 1..]).await;
    let thread = scene.after(2).await;
    assert_eq!(statuses(&thread), ["completed", "completed"]);
    let wake = thread["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["id"] == thread["runs"][1]["userMessageId"])
        .unwrap();
    assert_eq!(wake["createdBy"], "agent");
    assert_eq!(wake["creationSource"], "provider");
    assert_eq!(wake["text"], "Agent \"List files\" finished");
    assert_eq!(
        wake["notification"],
        json!({"source": {"kind": "subagent"}, "outcome": "completed",
               "summary": "Subagent \"List files (general-purpose)\" finished"})
    );
    assert_eq!(messages(&thread).last(), Some(&("assistant", "WOKE", 2)));
    // The stops of hidden helpers, in this recording too, showed nothing.
    assert_eq!(subagents(&thread).len(), 1);
}

/// The `PermissionRequest` Claude sends right after `call`, which it does not name.
fn asks_for(call: &Value) -> Value {
    let mut asks = call.clone();
    asks["hook_event_name"] = json!("PermissionRequest");
    asks.as_object_mut().unwrap().remove("tool_use_id");
    asks
}

#[tokio::test]
async fn background_subagents_requests_wait_on_the_parent_after_its_turn() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagents-two");
    let agent = |n| hooks[at(&hooks, "SubagentStart", None, n)]["agent_id"].clone();
    let (first, second) = (agent(0), agent(1));
    let calls = [&first, &second].map(|agent| at(&hooks, "PreToolUse", Some(agent), 0));
    let stop = at(&hooks, "Stop", None, 0);
    // One asks during the turn, the other after it.
    scene.play(&hooks[..=calls[0]]).await;
    scene.play(&[asks_for(&hooks[calls[0]])]).await;
    scene.play(&hooks[calls[0] + 1..=stop]).await;
    scene.after(1).await;
    scene.play(&[asks_for(&hooks[calls[1]])]).await;
    let thread = scene
        .when("asked twice", |thread| requests(thread).len() == 2)
        .await;
    assert_eq!(statuses(&thread), ["completed"]);
    assert_eq!(requests(&thread), [("command", "pending"); 2]);
    for (n, call) in calls.into_iter().enumerate() {
        let request = &thread["runtimeRequests"][n];
        assert_eq!(request["responseCapability"]["type"], "live");
        let node = thread["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == request["nodeId"])
            .unwrap();
        assert_eq!(node["parentNodeId"], thread["subagents"][n]["id"]);
        assert_eq!(
            items(&thread, "approval_request")[n]["prompt"],
            hooks[call]["tool_input"]["command"]
        );
        // As in a Chat thread, it is the parent that asks.
        let child = scene.child(n).await;
        assert_eq!(child["runtimeRequests"], json!([]));
    }
    assert!(scene.shell().await["pendingRuntimeRequest"].is_object());

    // Allowed: its call has a result. Refused: it goes on without, and stops.
    scene
        .play(&[hooks[at(&hooks, "PostToolUse", Some(&first), 0)].clone()])
        .await;
    scene
        .when("one answered", |thread| {
            requests(thread) == [("command", "resolved"), ("command", "pending")]
        })
        .await;
    scene
        .play(&[hooks[at(&hooks, "SubagentStop", Some(&second), 0)].clone()])
        .await;
    scene
        .when("both answered", |thread| {
            requests(thread) == [("command", "resolved"); 2]
        })
        .await;
    assert!(scene.shell().await["pendingRuntimeRequest"].is_null());
}

#[tokio::test]
async fn background_subagents_requests_are_answered_from_elsewhere() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagents-two");
    let agent = |n| hooks[at(&hooks, "SubagentStart", None, n)]["agent_id"].clone();
    let calls = [agent(0), agent(1)].map(|agent| at(&hooks, "PreToolUse", Some(&agent), 0));
    scene
        .play(&hooks[..=at(&hooks, "Stop", None, 0).max(calls[1])])
        .await;
    let (first, asked_first) = scene.asks(&asks_for(&hooks[calls[0]])).await;
    let (second, asked_second) = scene.asks(&asks_for(&hooks[calls[1]])).await;
    // The later one first: each answer goes to its own hook.
    let answer = json!({"decision": "decline"});
    let answered = scene.respond("d", &asked_second, answer).await;
    answered.unwrap();
    assert_eq!(decision(&second.answer().await.1)["behavior"], "deny");
    assert!(first.waits());
    let answer = json!({"decision": "accept"});
    let answered = scene.respond("a", &asked_first, answer).await;
    answered.unwrap();
    let body = first.answer().await.1;
    assert_eq!(decision(&body)["behavior"], "allow");
    assert_eq!(
        decision(&body)["updatedInput"],
        hooks[calls[0]]["tool_input"]
    );
    let thread = scene.now().await;
    assert_eq!(requests(&thread), [("command", "resolved"); 2]);
}

/// Claude shows a subagent's prompt only once the hook is over, so someone at the terminal could
/// not answer while Kiln keeps it. The thread's own shows at once.
#[tokio::test]
async fn typing_in_the_terminal_has_a_subagents_prompt_shown_there() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagents-two");
    let agent = |n| hooks[at(&hooks, "SubagentStart", None, n)]["agent_id"].clone();
    let calls = [agent(0), agent(1)].map(|agent| at(&hooks, "PreToolUse", Some(&agent), 0));
    scene
        .play(&hooks[..=at(&hooks, "Stop", None, 0).max(calls[1])])
        .await;
    let (first, asked_first) = scene.asks(&asks_for(&hooks[calls[0]])).await;
    let (second, _) = scene.asks(&asks_for(&hooks[calls[1]])).await;
    scene.play(&[typed("p2", "meanwhile")]).await;
    let mut call = payload("PreToolUse", "p2", json!({"tool_name": "Bash"}));
    call["tool_use_id"] = json!("own");
    call["tool_input"] = json!({"command": "touch own"});
    scene.play(std::slice::from_ref(&call)).await;
    let (own, _) = scene.asks(&asks_for(&call)).await;

    // The terminal itself says these, whoever looks at it.
    scene
        .press(json!({"data": "\u{1b}[1;1R", "reply": true}))
        .await;
    for report in ["\u{1b}[I", "\u{1b}[O", "\u{1b}[<35;10;5M"] {
        scene.press(json!({"data": report})).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(first.waits() && second.waits());

    scene.press(json!({"data": "x"})).await;
    assert_eq!(first.answer().await.0, 204);
    assert_eq!(second.answer().await.0, 204);
    assert!(own.waits());
    let thread = scene.now().await;
    assert_eq!(requests(&thread), [("command", "pending"); 3]);
    let capability = |n: usize| thread["runtimeRequests"][n]["responseCapability"]["type"].clone();
    assert_eq!(
        [0, 1, 2].map(capability),
        ["not_resumable", "not_resumable", "live"]
    );
    let late = scene.respond("late", &asked_first, json!({"decision": "accept"}));
    assert_eq!(late.await.unwrap_err(), ANSWER);
}

/// The title tells of the prompts that show, which a subagent's does not while Kiln keeps it.
#[tokio::test]
async fn another_prompts_answer_is_not_taken_for_a_subagents() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent");
    let agent = &hooks[at(&hooks, "SubagentStart", None, 0)]["agent_id"];
    let call = at(&hooks, "PreToolUse", Some(agent), 0);
    scene.play(&hooks[..=call]).await;
    let (hook, _) = scene.asks(&asks_for(&hooks[call])).await;
    for title in ["◐ Working", "✳ Waiting", "◐ Working"] {
        scene.title(title).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(hook.waits());
    assert_eq!(requests(&scene.now().await), [("command", "pending")]);
}

#[tokio::test]
async fn a_subagents_request_ends_with_the_cli() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent");
    let agent = &hooks[at(&hooks, "SubagentStart", None, 0)]["agent_id"];
    let call = at(&hooks, "PreToolUse", Some(agent), 0);
    scene.play(&hooks[..=call]).await;
    scene.play(&[asks_for(&hooks[call])]).await;
    scene
        .when("asked", |thread| {
            requests(thread) == [("command", "pending")]
        })
        .await;
    scene.launch.tell("exit 0");
    let thread = scene
        .when("withdrawn", |thread| {
            requests(thread) == [("command", "cancelled")]
        })
        .await;
    assert_eq!(statuses(&thread), ["completed"]);
}

/// Claude's title says idle while a subagent waits, also when the thread's own turn works.
#[tokio::test]
async fn a_subagents_request_does_not_look_like_esc_in_the_turn() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent");
    let agent = &hooks[at(&hooks, "SubagentStart", None, 0)]["agent_id"];
    let call = at(&hooks, "PreToolUse", Some(agent), 0);
    scene.play(&hooks[..=call]).await;
    scene.title("◐ Working").await;
    scene.play(&[typed("p2", "meanwhile")]).await;
    let (hook, _) = scene.asks(&asks_for(&hooks[call])).await;
    scene.press(json!({"data": "x"})).await;
    assert_eq!(hook.answer().await.0, 204);
    scene.title("✳ Waiting").await;
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let thread = scene.now().await;
    assert_eq!(statuses(&thread), ["completed", "running"]);
    assert_eq!(requests(&thread), [("command", "pending")]);
    // Answered there: the title tells, though the request is of the turn before.
    scene.title("◐ Working").await;
    scene
        .when("answered", |thread| {
            requests(thread) == [("command", "resolved")]
        })
        .await;
}

#[tokio::test]
async fn a_hidden_helper_that_never_started_is_ignored() {
    let mut scene = Scene::start().await;
    let hooks = recorded("compact");
    let helper = &hooks[at(&hooks, "SubagentStop", None, 0)];
    assert_eq!(helper["agent_type"], "");
    scene.play(&hooks).await;
    let mut call = payload("PreToolUse", "p1", json!({"tool_name": "Bash"}));
    call["agent_id"] = helper["agent_id"].clone();
    call["tool_use_id"] = json!("t1");
    scene.play(&[call]).await;
    let thread = scene.after(2).await;
    assert_eq!(thread["subagents"], json!([]));
    assert!(!thread.to_string().contains("A helper's own words."));
    assert_eq!(background(&scene.shell().await), []);
}

#[tokio::test]
async fn a_nested_subagent_is_linked_to_the_one_that_started_it() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent-nested");
    let outer = &hooks[at(&hooks, "SubagentStart", None, 0)]["agent_id"];
    let inner = &hooks[at(&hooks, "SubagentStart", None, 1)]["agent_id"];
    // The outer one stops while it waits, and is started again.
    let waits = at(&hooks, "SubagentStop", Some(outer), 0);
    scene.play(&hooks[..=waits]).await;
    scene
        .child_when(0, |child| conversation(child).len() == 2)
        .await;
    let thread = scene.now().await;
    let names = ["Outer (general-purpose)", "Inner (general-purpose)"];
    assert_eq!(
        subagents(&thread),
        [(names[0], "running"), (names[1], "running")]
    );
    let rows = &thread["subagents"];
    assert_eq!(rows[1]["parentNodeId"], rows[0]["id"]);

    // A stop of the thread's own turn then names only the inner one.
    let done = at(&hooks, "SubagentStop", Some(inner), 0);
    let mut aside = stop("p9", "aside");
    aside["background_tasks"] = json!([{"id": inner, "type": "subagent", "status": "running"}]);
    scene.play(&[typed("p9", "aside"), aside]).await;
    scene.play(&hooks[waits + 1..=done]).await;
    let thread = scene
        .when("done", |thread| {
            thread["subagents"][1]["status"] == "completed"
        })
        .await;
    assert_eq!(subagents(&thread)[0], (names[0], "running"));

    scene.play_with_reports(&hooks[done + 1..]).await;
    let thread = scene.after(3).await;
    assert_eq!(
        subagents(&thread),
        [(names[0], "completed"), (names[1], "completed")]
    );
    assert_eq!(thread["subagents"][0]["result"], "OUTER_DONE");
    let child = scene.child(0).await;
    let said = conversation(&child);
    assert_eq!(said.last(), Some(&("assistant_message", "OUTER_DONE")));
    assert!(said.contains(&("command_execution", "echo outer")));
    assert!(!said.contains(&("command_execution", "sleep 4")));
}

#[tokio::test]
async fn work_that_ends_together_is_told_apart_and_each_report_is_a_turn() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagents-two");
    scene.play(&hooks[..=at(&hooks, "Stop", None, 0)]).await;
    scene.after(1).await;
    let shell = scene.shell().await;
    assert_eq!(
        background(&shell),
        [
            ("subagent", "One (general-purpose)"),
            ("subagent", "Two (general-purpose)"),
            ("command", "Nap")
        ]
    );
    scene
        .play_with_reports(&hooks[at(&hooks, "Stop", None, 0) + 1..])
        .await;
    let thread = scene.after(4).await;
    let results: Vec<_> = thread["subagents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row["title"].as_str(), row["result"].as_str()))
        .collect();
    assert_eq!(
        results,
        [
            (Some("One (general-purpose)"), Some("ONE")),
            (Some("Two (general-purpose)"), Some("TWO"))
        ]
    );
    let told: Vec<_> = thread["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["notification"]["summary"].as_str())
        .collect();
    assert_eq!(
        told,
        [
            "Subagent \"Two (general-purpose)\" finished",
            "Subagent \"One (general-purpose)\" finished",
            "Command \"Nap\" finished (exit 0)"
        ]
    );
    assert_eq!(background(&scene.shell().await), []);
}

#[tokio::test]
async fn pasted_task_notification_leaves_a_real_task_running() {
    for (origin, multiple_blocks) in [(Some("human"), false), (None, false), (None, true)] {
        let mut scene = Scene::start().await;
        let hooks = recorded("subagent-stopped");
        let first = at(&hooks, "Stop", None, 0);
        scene.play(&hooks[..=first]).await;
        scene.after(1).await;

        let mut report = hooks[at(&hooks, "UserPromptSubmit", None, 2)].clone();
        if multiple_blocks {
            report["prompt"] = json!(format!(
                "{}\n\n{}",
                report["prompt"].as_str().unwrap(),
                "<task-notification>\n<task-id>another</task-id>\n<summary>Second</summary>\n</task-notification>"
            ));
        }
        let prompt = report["prompt"].as_str().unwrap();
        let report_here = scene.here(std::slice::from_ref(&report));
        assert!(!scene.transcript().exists());
        scene.play(&report_here).await;
        assert!(!scene.transcript().exists());
        scene.write_rows(&[prompt_row(&report, origin)]);

        let mut end = hooks[at(&hooks, "Stop", None, 2)].clone();
        end["background_tasks"] = hooks[first]["background_tasks"].clone();
        scene.play(&scene.here(&[end])).await;
        let thread = scene.after(2).await;
        assert_eq!(messages(&thread)[2], ("user", prompt, 2));
        assert_eq!(thread["messages"][2]["createdBy"], "user");
        assert!(thread["messages"][2]["notification"].is_null());
        assert_eq!(subagents(&thread), [("Long (general-purpose)", "running")]);
        assert!(thread["subagents"][0]["result"].is_null());
    }
}

#[tokio::test]
async fn a_notification_shaped_first_prompt_keeps_its_pre_hook_baseline() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent-stopped");
    let report = &hooks[at(&hooks, "UserPromptSubmit", None, 2)];
    scene.write("before.txt", "already here");
    scene.play(&scene.here(std::slice::from_ref(report))).await;
    assert!(!scene.transcript().exists());
    scene.write("first-edit.txt", "Claude started working");
    scene.write_rows(&[prompt_row(report, Some("human"))]);
    let end = &hooks[at(&hooks, "Stop", None, 2)];
    scene.play(&scene.here(std::slice::from_ref(end))).await;
    let thread = scene.after(1).await;
    assert_eq!(changed(&thread, 1), ["first-edit.txt"]);
}

#[tokio::test]
async fn a_pasted_notification_joins_the_running_turn_like_other_queued_input() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent-reports-mid-turn");
    let report = at(&hooks, "UserPromptSubmit", None, 1);
    let hooks = scene.here(&hooks);
    scene.play(&hooks[..=report]).await;
    let prompt = hooks[report]["prompt"].as_str().unwrap();
    scene.write_rows(&[prompt_row(&hooks[report], None)]);
    scene.play(&hooks[report + 1..]).await;
    let thread = scene.after(1).await;
    assert_eq!(messages(&thread)[1], ("user", prompt, 1));
    assert_eq!(thread["messages"][1]["createdBy"], "user");
    assert_eq!(messages(&thread)[2], ("assistant", "DONE", 1));
}

#[tokio::test]
async fn stale_unrelated_and_late_transcript_rows_cannot_claim_a_prompt() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent-stopped");
    let at_report = at(&hooks, "UserPromptSubmit", None, 2);
    let report = &hooks[at_report];
    let end = &hooks[at(&hooks, "Stop", None, 2)];
    let prompt = report["prompt"].as_str().unwrap();
    let mut wrong_session = prompt_row(report, Some("task-notification"));
    wrong_session["sessionId"] = json!("elsewhere");
    let mut wrong_prompt = prompt_row(report, Some("task-notification"));
    wrong_prompt["promptId"] = json!("different submission");

    // A row already on disk, even within the clock's timestamp resolution, is older.
    scene.write_rows(&[prompt_row(report, Some("task-notification"))]);
    scene.play(&scene.here(std::slice::from_ref(report))).await;
    scene.write_rows(&[wrong_session, wrong_prompt]);
    // With no matching evidence and no Stop hook yet, the wait still ends on its own.
    scene
        .when("the exact input is recorded", |thread| {
            thread["messages"][0]["text"] == prompt
        })
        .await;
    scene.play(&scene.here(std::slice::from_ref(end))).await;
    scene.after(1).await;

    // Two rows arrived during the second submission. Kiln cannot tell which was
    // delayed from the first, so neither the human nor the automatic row can settle it.
    scene.play(&scene.here(std::slice::from_ref(report))).await;
    scene.write_rows(&[
        prompt_row(report, Some("human")),
        prompt_row(report, Some("task-notification")),
    ]);
    scene.play(&scene.here(std::slice::from_ref(end))).await;
    let thread = scene.after(2).await;
    let said = messages(&thread);
    assert_eq!(said.len(), 4);
    assert_eq!(said[0], ("user", prompt, 1));
    assert_eq!(said[2], ("user", prompt, 2));
    assert_eq!(thread["messages"][0]["createdBy"], "user");
    assert_eq!(thread["messages"][2]["createdBy"], "user");

    // Both earlier rows have now been seen. The next fresh report is attributable.
    scene.play(&scene.here(std::slice::from_ref(report))).await;
    scene.write_rows(&[prompt_row(report, Some("task-notification"))]);
    scene.play(&scene.here(std::slice::from_ref(end))).await;
    let thread = scene.after(3).await;
    assert_eq!(thread["messages"][4]["createdBy"], "agent");
    assert_eq!(
        thread["messages"][4]["text"],
        "Agent \"Long\" was stopped by Claude"
    );
}

#[tokio::test]
async fn early_escape_ends_a_pending_prompt_even_without_a_transcript() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent-stopped");
    let report = &hooks[at(&hooks, "UserPromptSubmit", None, 2)];
    scene.play(&scene.here(std::slice::from_ref(report))).await;
    scene.title("◐ Working").await;
    scene.title("✳ Idle").await;
    let thread = scene.after(1).await;
    assert_eq!(
        messages(&thread),
        [("user", report["prompt"].as_str().unwrap(), 1)]
    );
    assert_eq!(statuses(&thread), ["interrupted"]);
}

#[tokio::test]
async fn a_late_row_seen_between_submissions_does_not_hide_the_next_report() {
    let mut scene = Scene::start().await;
    let hooks = scene.here(&recorded("subagent-stopped"));
    let first = at(&hooks, "Stop", None, 0);
    let at_report = at(&hooks, "UserPromptSubmit", None, 2);
    let report = &hooks[at_report];
    let end = &hooks[at(&hooks, "Stop", None, 2)];
    scene.play(&hooks[..=first]).await;
    scene.after(1).await;
    scene.play(std::slice::from_ref(report)).await;
    let mut still_running = end.clone();
    still_running["background_tasks"] = hooks[first]["background_tasks"].clone();
    scene.play(&[still_running]).await;
    let thread = scene.after(2).await;
    assert_eq!(thread["messages"][2]["createdBy"], "user");
    assert_eq!(subagents(&thread), [("Long (general-purpose)", "running")]);

    scene.write_rows(&[prompt_row(report, Some("task-notification"))]);
    scene.play(std::slice::from_ref(report)).await;
    scene.write_rows(&[prompt_row(report, Some("task-notification"))]);
    scene.play(std::slice::from_ref(end)).await;
    let thread = scene.after(3).await;
    assert_eq!(thread["messages"][4]["createdBy"], "agent");
    assert_eq!(
        thread["messages"][4]["notification"]["outcome"],
        "cancelled"
    );
    assert_eq!(
        subagents(&thread),
        [("Long (general-purpose)", "cancelled")]
    );
}

#[tokio::test]
async fn a_report_the_running_turn_reads_is_no_message() {
    let mut scene = Scene::start().await;
    let hooks = scene.here(&recorded("subagent-reports-mid-turn"));
    let report = at(&hooks, "UserPromptSubmit", None, 1);
    // Leave the subagent running so only the absorbed notification can settle it.
    let first_stop = at(&hooks, "SubagentStop", None, 0);
    scene.play(&hooks[..first_stop]).await;
    // Claude has already started another tool by the time the row reaches the transcript.
    scene.play(&hooks[first_stop + 1..=report + 1]).await;
    // Claude 2.1.358 can persist an absorbed notification via a queued-command
    // attachment. Replay that captured shape with the subagent report from these hooks.
    let mut transcript = rows("task-notification-mid-turn");
    for row in &mut transcript {
        row["sessionId"] = hooks[report]["session_id"].clone();
    }
    transcript[0]["promptId"] = hooks[report]["prompt_id"].clone();
    transcript[2]["attachment"]["prompt"] = hooks[report]["prompt"].clone();
    let now = chrono::Utc::now();
    transcript[0]["timestamp"] = json!(now);
    transcript[1]["timestamp"] = json!(now);
    transcript[2]["timestamp"] = json!(now - chrono::TimeDelta::seconds(5));
    scene.append_rows(&transcript);
    scene.play(&hooks[report + 2..]).await;
    let thread = scene.after(1).await;
    let said = messages(&thread);
    assert_eq!(said.len(), 2);
    assert_eq!(said[1], ("assistant", "DONE", 1));
    assert_eq!(
        subagents(&thread),
        [("Quick (general-purpose)", "completed")]
    );
    assert_eq!(thread["subagents"][0]["result"], "QUICK_DONE");
}

/// Nothing but the next list, and Claude's own note, tells of one that was stopped.
#[tokio::test]
async fn a_subagent_claude_stopped_is_cancelled() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent-stopped");
    let after = at(&hooks, "Stop", None, 1);
    scene.play(&hooks[..=after]).await;
    let thread = scene.after(2).await;
    assert_eq!(
        subagents(&thread),
        [("Long (general-purpose)", "cancelled")]
    );
    let child = scene.child(0).await;
    assert_eq!(child["turnItems"][1]["status"], "interrupted");
    scene.play_with_reports(&hooks[after + 1..]).await;
    let thread = scene.after(3).await;
    let wake = &thread["messages"].as_array().unwrap()[4];
    assert_eq!(wake["notification"]["outcome"], "cancelled");

    // The user can stop it while the thread is idle: then only the note tells.
    let first = at(&hooks, "Stop", None, 0);
    let mut scene = Scene::start().await;
    scene.play(&hooks[..=first]).await;
    scene.play_with_reports(&hooks[after + 1..]).await;
    let thread = scene.after(2).await;
    assert_eq!(
        subagents(&thread),
        [("Long (general-purpose)", "cancelled")]
    );
}

#[tokio::test]
async fn a_finished_subagent_that_gets_another_message_works_again() {
    let mut scene = Scene::start().await;
    let hooks = recorded("subagent");
    scene.play_with_reports(&hooks).await;
    scene.after(2).await;
    let of = |event: &str, extra: Value| {
        let mut payload = payload(event, "p3", extra);
        payload["agent_id"] = hooks[at(&hooks, "SubagentStart", None, 0)]["agent_id"].clone();
        payload["agent_type"] = json!("general-purpose");
        payload
    };
    let id = of("SubagentStart", json!({}));
    let listed = json!([{"id": id["agent_id"], "type": "subagent", "status": "running"}]);
    let mut over = stop("p3", "asked it");
    over["background_tasks"] = listed;
    scene.play(&[typed("p3", "again"), id, over]).await;
    let thread = scene.after(3).await;
    assert_eq!(subagents(&thread)[0].1, "running");
    assert_eq!(background(&scene.shell().await).len(), 1);
    scene
        .play(&[of(
            "SubagentStop",
            json!({"last_assistant_message": "MORE"}),
        )])
        .await;
    let thread = scene
        .when("done", |thread| {
            thread["subagents"][0]["status"] == "completed"
        })
        .await;
    assert_eq!(thread["subagents"][0]["result"], "MORE");
    let child = scene.child(0).await;
    let said = conversation(&child);
    assert_eq!(said[said.len() - 2], ("assistant_message", "SUB_DONE"));
    assert_eq!(said[said.len() - 1], ("assistant_message", "MORE"));
}

#[tokio::test]
async fn subagents_still_running_end_with_the_cli() {
    for (exit, outcome) in [("exit 0", "interrupted"), ("kill -9 $$", "failed")] {
        let mut scene = Scene::start().await;
        let hooks = recorded("subagent");
        // With a tool call still open.
        let agent = &hooks[at(&hooks, "SubagentStart", None, 0)]["agent_id"];
        scene
            .play(&hooks[..=at(&hooks, "PreToolUse", Some(agent), 0)])
            .await;
        scene.after(1).await;
        // `/clear` leaves them running.
        scene
            .play(&[payload("SessionEnd", "p2", json!({"reason": "clear"}))])
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(subagents(&scene.now().await)[0].1, "running");
        scene.launch.tell(exit);
        let thread = scene
            .when("stopped", |thread| {
                thread["providerSessions"][0]["status"] == "stopped"
            })
            .await;
        assert_eq!(subagents(&thread)[0].1, outcome, "{exit}");
        assert_eq!(statuses(&thread), ["completed"]);
        assert_eq!(background(&scene.shell().await), []);
        let child = scene.child(0).await;
        assert_eq!(child["turnItems"][1]["status"], outcome);
    }
}

#[tokio::test]
async fn esc_ends_only_the_subagents_the_turn_waited_for() {
    let mut scene = Scene::start().await;
    let start = |tool: &str, agent: &str| {
        let input = json!({"description": agent, "prompt": "look", "subagent_type": "Explore"});
        let call = json!({"tool_name": "Agent", "tool_use_id": tool, "tool_input": input});
        [
            payload("PreToolUse", "p1", call),
            payload(
                "SubagentStart",
                "p1",
                json!({"agent_id": agent, "agent_type": "Explore"}),
            ),
        ]
    };
    let mut answered = start("t1", "a1")[0].clone();
    answered["hook_event_name"] = json!("PostToolUse");
    answered["tool_response"] = json!({"isAsync": true, "agentId": "a1"});
    scene.play(&scene.here(&[typed("p1", "go")])).await;
    scene.play(&start("t1", "a1")).await;
    scene.play(&[answered]).await;
    scene.play(&start("t2", "a2")).await;
    let mut esc = rows("esc-in-tool")
        .into_iter()
        .rfind(|row| row.to_string().contains("[Request interrupted by user"))
        .unwrap();
    esc["promptId"] = json!("p1");
    scene.write_rows(&[esc]);
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["interrupted"]);
    assert_eq!(
        subagents(&thread),
        [("a1 (Explore)", "running"), ("a2 (Explore)", "interrupted")]
    );
}

#[test]
fn the_fixtures_name_nobody() {
    for folder in ["claude-hooks", "claude-transcripts"] {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(folder);
        for file in std::fs::read_dir(folder).unwrap() {
            let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
            assert!(!text.contains("/Users/") && !text.contains('@'), "{text}");
        }
    }
}

/// A payload of the session `session`.
fn in_session(session: &str, mut payload: Value) -> Value {
    payload["session_id"] = json!(session);
    payload
}

fn session_ends(session: &str, reason: &str) -> Value {
    in_session(
        session,
        payload("SessionEnd", "p0", json!({"reason": reason})),
    )
}

impl Scene {
    /// Has the CLI exit, and resumes it. Returns the arguments that say which session.
    async fn resumed(&mut self) -> (Option<String>, Option<String>) {
        let launches = self.cli.launches().len();
        self.launch.tell("exit 0");
        self.launch.gone().await;
        let answer = loop {
            // Until Kiln has seen it go too, it says that the CLI runs.
            let input = json!({"threadId": self.thread});
            let answer = self.rpc.ok("kiln.terminalThreads.resume", input).await;
            if answer["alreadyRunning"] == false {
                break answer;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(answer, json!({"alreadyRunning": false}));
        self.launch = self.cli.launch(launches + 1).await;
        let option = |flag: &str| self.launch.option(flag).map(str::to_owned);
        (option("--resume"), option("--session-id"))
    }
}

#[tokio::test]
async fn after_clear_the_thread_follows_the_new_conversation_and_says_so() {
    let mut scene = Scene::start().await;
    let first = scene.launch.option("--session-id").unwrap().to_owned();
    for hook in [typed("p1", "one"), stop("p1", "1")] {
        scene.play(&[in_session(&first, hook)]).await;
    }
    scene.cli.save_session(&first);
    assert_eq!(notices(&scene.after(1).await), [""; 0]);
    let cleared = "00000000-0000-4000-8000-000000000002";
    scene.cli.save_session(cleared);
    scene
        .play(&[
            session_ends(&first, "clear"),
            in_session(cleared, typed("p2", "two")),
            in_session(cleared, stop("p2", "2")),
        ])
        .await;
    let thread = scene.after(2).await;
    let said = notices(&thread);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("/clear"), "{said:?}");
    // It stands between the turns it separates.
    let at = |text: &str| {
        let items = thread["turnItems"].as_array().unwrap();
        let item = items.iter().find(|item| {
            item["text"] == text || item["message"].as_str().is_some_and(|m| m.contains(text))
        });
        item.unwrap()["ordinal"].as_i64().unwrap()
    };
    assert!(at("1") < at("/clear") && at("/clear") < at("two"));

    assert_eq!(scene.resumed().await, (Some(cleared.to_owned()), None));
    // Also after a restart, and nothing more is said of it.
    let session = scene.launch.option("--resume").unwrap().to_owned();
    scene
        .play(&[in_session(&session, typed("p3", "three"))])
        .await;
    assert_eq!(notices(&scene.now().await).len(), 1);
}

#[tokio::test]
async fn an_unused_new_conversation_is_the_one_reopened_after_kiln_ends() {
    let mut scene = Scene::start().await;
    let first = scene.launch.option("--session-id").unwrap().to_owned();
    let starts = |session: &str, source: &str| {
        in_session(
            session,
            payload("SessionStart", "p0", json!({"source": source})),
        )
    };
    scene.play(&[starts(&first, "startup")]).await;
    for hook in [typed("p1", "one"), stop("p1", "1")] {
        scene.play(&[in_session(&first, hook)]).await;
    }
    scene.cli.save_session(&first);
    let cleared = "00000000-0000-4000-8000-000000000004";
    scene.cli.save_session(cleared);
    scene
        .play(&[session_ends(&first, "clear"), starts(cleared, "clear")])
        .await;
    let thread = scene
        .when("told", |thread| !notices(thread).is_empty())
        .await;
    assert!(notices(&thread)[0].contains("/clear"));

    // The CLI ends without a word, as when both are killed.
    let cli = scene.cli.restart().await;
    let launch = cli.launch(2).await;
    assert_eq!(launch.option("--resume"), Some(cleared));
    // Its next prompt says nothing new.
    let mut rpc = cli.harness.rpc().await;
    launch.hook(&starts(cleared, "resume")).await;
    launch.hook(&in_session(cleared, typed("p2", "two"))).await;
    let input = json!({"threadId": scene.thread});
    let thread = rpc.ok("orchestration.getThreadProjection", input).await;
    assert_eq!(notices(&thread).len(), 1, "{:?}", notices(&thread));
}

#[tokio::test]
async fn a_conversation_picked_with_resume_is_followed_without_a_prompt_in_it() {
    let mut scene = Scene::start().await;
    let first = scene.launch.option("--session-id").unwrap().to_owned();
    let picked = "00000000-0000-4000-8000-000000000003";
    scene.cli.save_session(picked);
    // The last hook, as it exits, is the only one to name the conversation it was in.
    scene
        .play(&[
            session_ends(&first, "resume"),
            session_ends(picked, "prompt_input_exit"),
        ])
        .await;
    assert_eq!(scene.resumed().await, (Some(picked.to_owned()), None));
    let thread = scene.now().await;
    let said = notices(&thread);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("/resume"), "{said:?}");
    assert_eq!(thread["runs"], json!([]));
}

#[tokio::test]
async fn a_turn_takes_the_model_its_transcript_names() {
    let mut scene = Scene::start().await;
    let hooks = scene.here(&[typed("p1", "go"), stop("p1", "done")]);
    scene.play(&hooks[..1]).await;
    assert_eq!(scene.now().await["providerTurns"][0]["model"], Value::Null);
    let reply = |uuid: &str, model: &str, sidechain: bool| {
        json!({"uuid": uuid, "parentUuid": null, "isSidechain": sidechain, "type": "assistant",
               "timestamp": "now", "message": {"id": uuid, "role": "assistant", "model": model,
                                              "content": []}})
    };
    scene.write_rows(&[
        reply("a1", "claude-opus-4-5-20251101", false),
        reply("a2", "claude-haiku-5-5", true),
        reply("a3", "<synthetic>", false),
    ]);
    // Stop follows at once, before the watch need have looked.
    scene.play(&hooks[1..]).await;
    let thread = scene.after(1).await;
    assert_eq!(thread["providerTurns"][0]["model"], "claude-opus-4-5");

    // An earlier turn's rows say nothing of the next one.
    let hooks = scene.here(&[typed("p2", "again"), stop("p2", "done")]);
    scene.play(&hooks).await;
    let thread = scene.after(2).await;
    assert_eq!(thread["providerTurns"][1]["model"], Value::Null);
}

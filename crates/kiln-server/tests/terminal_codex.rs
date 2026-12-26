//! Terminal threads of Codex: its CLI attaches to the app-server Kiln runs, so what is typed there
//! is recorded from the conversation itself. A real server, with `support/stand-in-codex`.

#[path = "../../kiln-providers/tests/support/codex_stand_in.rs"]
#[allow(dead_code)]
mod stand_in;
mod support;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::codex_cli::CodexCli;
use support::{Rpc, notices, statuses};

/// Not a test: what `stand-in-codex` runs.
#[tokio::test]
#[ignore = "run by the other tests as their codex"]
async fn stand_in_codex() {
    let Some(run) = std::env::var_os("KILN_STAND_IN_RUN").map(PathBuf::from) else {
        return;
    };
    let args = std::fs::read_to_string(run.join("args")).unwrap();
    let args: Vec<_> = args.split_terminator('\0').map(str::to_owned).collect();
    let home = std::env::var_os("CODEX_HOME").expect("a home of its own");
    let old = std::env::var_os("KILN_STAND_IN_OLD").is_some();
    std::process::exit(stand_in::main(&args, home.as_ref(), old).await);
}

const DEADLINE: Duration = Duration::from_secs(20);
/// For a real model.
const PATIENCE: Duration = Duration::from_secs(150);
const REFUSAL: &str = "This thread runs in the terminal. Open its terminal to reply.";

struct Scene {
    cli: CodexCli,
    rpc: Rpc,
    thread: String,
}

impl Scene {
    async fn start() -> Self {
        Self::with(json!({})).await
    }

    async fn with(extra: Value) -> Self {
        let cli = CodexCli::start().await;
        let mut rpc = cli.harness.rpc().await;
        let thread = cli.create(&mut rpc, "c", extra).await;
        let mut scene = Scene { cli, rpc, thread };
        scene.shows("resumed ").await;
        scene
    }

    /// Restarts the server, with the CLI running or not.
    async fn restart(self) -> Self {
        let cli = self.cli.restart().await;
        let rpc = cli.harness.rpc().await;
        Scene {
            cli,
            rpc,
            thread: self.thread,
        }
    }

    /// Types a line in the thread's terminal, as a client does.
    async fn types(&mut self, line: &str) {
        let write = json!({"threadId": self.thread, "terminalId": "agent",
                           "data": format!("{line}\r")});
        self.rpc.ok("terminal.write", write).await;
    }

    /// The text and then Enter, not at once, so that it can't be taken for something pasted.
    async fn types_like_a_person(&mut self, line: &str) {
        for data in [line, "\r"] {
            let write = json!({"threadId": self.thread, "terminalId": "agent", "data": data});
            self.rpc.ok("terminal.write", write).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn terminal(&mut self) -> Value {
        let attach = json!({"threadId": self.thread, "terminalId": "agent", "cwd": "/",
                            "restartIfNotRunning": false});
        let stream = self.rpc.subscribe("terminal.attach", attach).await;
        self.rpc.next(stream).await["snapshot"].clone()
    }

    /// Waits for the CLI to show this.
    async fn shows(&mut self, text: &str) {
        let started = Instant::now();
        loop {
            let terminal = self.terminal().await;
            if terminal["history"].as_str().unwrap().contains(text) {
                return;
            }
            assert!(
                started.elapsed() < DEADLINE,
                "never showed {text}: {terminal:#}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn exited(&mut self) -> Value {
        let started = Instant::now();
        loop {
            let terminal = self.terminal().await;
            if terminal["status"] != "running" {
                return terminal;
            }
            assert!(started.elapsed() < DEADLINE, "never exited");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn now(&mut self) -> Value {
        let input = json!({"threadId": self.thread});
        self.rpc
            .ok("orchestration.getThreadProjection", input)
            .await
    }

    async fn when(&mut self, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            let thread = self.now().await;
            if ready(&thread) {
                return thread;
            }
            assert!(started.elapsed() < DEADLINE, "never {what}: {thread:#}");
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

    async fn dispatch(&mut self, command: Value) -> Result<Value, String> {
        let done = self.rpc.call("orchestration.dispatchCommand", command);
        done.await.map_err(|error| {
            let message = &error["cause"][0]["error"]["message"];
            message.as_str().unwrap().to_owned()
        })
    }

    async fn asked(&mut self, n: usize) -> Value {
        let thread = self
            .when("asked", |thread| {
                let requests = thread["runtimeRequests"].as_array().unwrap();
                requests.len() == n && requests[n - 1]["status"] == "pending"
            })
            .await;
        thread["runtimeRequests"][n - 1].clone()
    }

    async fn respond(&mut self, id: &str, request: &Value) -> Result<Value, String> {
        let thread = self.thread.clone();
        self.dispatch(json!({"type": "runtime-request.respond", "commandId": id,
                             "threadId": thread, "requestId": request["id"],
                             "decision": "accept"}))
            .await
    }

    fn write(&self, name: &str) {
        std::fs::write(self.cli.machine.repo.path().join(name), "text\n").unwrap();
    }

    async fn resume(&mut self) {
        let input = json!({"threadId": self.thread});
        self.rpc.ok("kiln.terminalThreads.resume", input).await;
    }
}

fn messages(thread: &Value) -> Vec<(&str, &str)> {
    let messages = thread["messages"].as_array().unwrap().iter();
    messages
        .map(|m| (m["role"].as_str().unwrap(), m["text"].as_str().unwrap()))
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
    let files = checkpoint["files"].as_array().unwrap().iter();
    files.map(|file| file["path"].as_str().unwrap()).collect()
}

fn native(thread: &Value) -> Vec<&str> {
    let threads = thread["providerThreads"].as_array().unwrap().iter();
    threads
        .map(|t| t["nativeThreadRef"]["nativeId"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_terminal_is_offered_for_an_instance_whose_app_server_runs_over_the_socket() {
    let cli = CodexCli::start_with(true, |_| {}).await;
    let mut rpc = cli.harness.rpc().await;
    let input = json!({});
    let stream = rpc.subscribe("subscribeServerConfig", input).await;
    // A client that was there first hears of it.
    rpc.next_matching(stream, |event| {
        event["type"] == "snapshot"
            && event["config"]["environment"]["capabilities"]["kilnTerminalThreads"]
                == json!({"drivers": ["claudeAgent", "codex"], "except": ["codex-old"]})
    })
    .await;
    let well_known = cli.harness.url("/.well-known/t3/environment");
    let descriptor = cli.harness.http.get(well_known).send().await.unwrap();
    let descriptor: Value = descriptor.json().await.unwrap();
    assert_eq!(
        descriptor["capabilities"]["kilnTerminalThreads"]["drivers"],
        json!(["claudeAgent", "codex"])
    );

    let refused = support::claude_cli::launch_input(
        "old",
        json!({"modelSelection": {"instanceId": "codex-old", "model": "gpt-6-luna"}}),
    );
    let error = rpc.call("kiln.terminalThreads.launch", refused).await;
    assert_eq!(
        error.unwrap_err()["cause"][0]["error"]["message"],
        "Terminal threads are not available for this provider."
    );
}

#[tokio::test]
async fn a_turn_typed_in_the_cli_is_a_run_with_its_text_and_changes() {
    let mut scene = Scene::start().await;
    let label = scene.terminal().await["label"].clone();
    assert_eq!(label, "Codex");
    scene.write("before.txt");
    scene.types("write first.txt one;hello there").await;
    let thread = scene.after(1).await;

    assert_eq!(statuses(&thread), ["completed"]);
    assert_eq!(
        messages(&thread),
        [
            ("user", "write first.txt one;hello there"),
            ("assistant", "hello there")
        ]
    );
    assert_eq!(items(&thread, "file_change").len(), 1);
    // The baseline is the folder as the first prompt found it.
    assert_eq!(changed(&thread, 1), ["first.txt"]);
    assert_eq!(thread["providerSessions"][0]["driver"], "codex");

    // The next turn's is where the last one ended: what changed in between is in its diff.
    scene.write("between.txt");
    scene.types("write second.txt two").await;
    let thread = scene.after(2).await;
    assert_eq!(changed(&thread, 2), ["between.txt", "second.txt"]);
    assert_eq!(native(&thread).len(), 1);
}

#[tokio::test]
async fn the_first_message_goes_to_the_cli_and_kilns_tools_answer_it() {
    let mut scene = Scene::with(json!({"initialMessage": "mcp"})).await;
    let thread = scene.after(1).await;
    assert_eq!(
        messages(&thread),
        [
            ("user", "mcp"),
            ("assistant", "MCP 200, t3_thread_wait: true")
        ]
    );
    let launch = scene.cli.launch(1).await;
    assert_eq!(
        launch.args[4..],
        ["-c", "check_for_update_on_startup=false", "--", "mcp"]
    );
}

#[tokio::test]
async fn a_first_message_codex_never_got_goes_with_the_next_launch() {
    let moved = |scene: &CodexCli| scene.machine.repo.path().with_extension("moved");
    let cli = CodexCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    cli.offered(&mut rpc).await;
    std::fs::rename(cli.machine.repo.path(), moved(&cli)).unwrap();
    let input = support::claude_cli::launch_input(
        "c",
        json!({"modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
               "initialMessage": "say hello"}),
    );
    let launched = rpc.ok("kiln.terminalThreads.launch", input).await;
    assert!(launched["startError"].is_string(), "{launched}");
    std::fs::rename(moved(&cli), cli.machine.repo.path()).unwrap();
    let thread = launched["threadId"].as_str().unwrap().into();
    let mut scene = Scene { cli, rpc, thread };

    scene.resume().await;
    let thread = scene.after(1).await;
    assert_eq!(messages(&thread)[0], ("user", "say hello"));
    scene.types("/quit").await;
    scene.exited().await;
    scene.resume().await;
    let launch = scene.cli.launch(2).await;
    assert!(
        !launch.args.iter().any(|arg| arg == "--"),
        "{:?}",
        launch.args
    );
}

#[tokio::test]
async fn an_approval_is_answered_on_either_side_and_clears_on_the_other() {
    let mut scene = Scene::start().await;
    scene.types("ask touch one").await;
    let request = scene.asked(1).await;
    assert_eq!(request["responseCapability"]["type"], "live");
    scene.shows("asks \"touch one\"").await;
    scene.respond("a", &request).await.unwrap();
    scene.shows("prompt gone").await;
    let thread = scene.after(1).await;
    assert_eq!(thread["runtimeRequests"][0]["status"], "resolved");
    assert_eq!(changed(&thread, 1), ["one"]);

    scene.types("ask touch two").await;
    let request = scene.asked(2).await;
    scene.shows("asks \"touch two\"").await;
    scene.types("yes").await;
    let thread = scene.after(2).await;
    assert_ne!(thread["runtimeRequests"][1]["status"], "pending");
    assert!(thread["runtimeRequests"][1]["decision"].is_null());
    assert_eq!(changed(&thread, 2), ["two"]);
    scene.respond("late", &request).await.unwrap_err();
}

#[tokio::test]
async fn stop_from_elsewhere_interrupts_the_turn_and_leaves_the_cli() {
    let mut scene = Scene::start().await;
    scene.types("wait").await;
    let thread = scene.when("running", |t| statuses(t) == ["running"]).await;
    let command = json!({"type": "run.interrupt", "commandId": "s", "threadId": scene.thread,
                         "runId": thread["runs"][0]["id"]});
    scene.dispatch(command).await.unwrap();
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["interrupted"]);
    scene.shows("turn \"interrupted\"").await;
    assert_eq!(notices(&thread), [""; 0]);

    scene.types("still here").await;
    let thread = scene.after(2).await;
    assert_eq!(statuses(&thread), ["interrupted", "completed"]);
}

#[tokio::test]
async fn subagents_are_in_the_list_with_a_thread_of_their_own() {
    let mut scene = Scene::start().await;
    scene.types("spawn ask echo hi").await;
    let request = scene.asked(1).await;
    assert_eq!(request["responseCapability"]["type"], "live");
    scene.respond("a", &request).await.unwrap();
    scene.after(1).await;
    let thread = scene
        .when("the subagent is done", |thread| {
            thread["subagents"][0]["status"] == "completed"
        })
        .await;
    assert_eq!(items(&thread, "subagent").len(), 1);
    let child = json!({"threadId": thread["subagents"][0]["childThreadId"]});
    let method = "orchestration.getThreadProjection";
    let child = scene.rpc.ok(method, child).await;
    assert_eq!(items(&child, "command_execution").len(), 1, "{child:#}");
}

#[tokio::test]
async fn messages_from_elsewhere_are_refused() {
    let mut scene = Scene::start().await;
    let message = json!({"type": "message.dispatch", "createdBy": "user",
                         "creationSource": "mobile", "commandId": "m", "threadId": scene.thread,
                         "messageId": "m", "text": "hello", "attachments": [],
                         "dispatchMode": {"type": "start_immediately"}});
    assert_eq!(scene.dispatch(message).await.unwrap_err(), REFUSAL);
    assert_eq!(scene.now().await["runs"], json!([]));
}

#[tokio::test]
async fn after_exiting_resume_goes_on_in_the_same_conversation() {
    let mut scene = Scene::start().await;
    scene.types("one").await;
    let before = scene.after(1).await;
    let first = scene.cli.launch(1).await;
    scene.types("/quit").await;
    assert_eq!(scene.exited().await["exitCode"], 0);
    scene
        .when("stopped", |t| {
            t["providerSessions"][0]["status"] == "stopped"
        })
        .await;

    scene.resume().await;
    let second = scene.cli.launch(2).await;
    assert_eq!(second.args[1], first.args[1]);
    assert_eq!(second.args[1], native(&before)[0]);
    assert!(
        !second.args.contains(&"--".into()),
        "nothing is asked of it"
    );
    scene.shows("resumed ").await;
    // Kiln's tools, with this launch's token.
    scene.types("mcp").await;
    let thread = scene.after(2).await;
    assert_eq!(messages(&thread)[3].1, "MCP 200, t3_thread_wait: true");
    assert_eq!(native(&thread).len(), 1);
}

#[tokio::test]
async fn a_cli_comes_back_after_a_restart_and_a_turn_cut_short_says_so() {
    let mut scene = Scene::start().await;
    let first = scene.cli.launch(1).await;
    // Unused, then in the middle of a turn, then between turns.
    let mut scene = {
        scene = scene.restart().await;
        assert_eq!(scene.cli.launch(2).await.args[1], first.args[1]);
        scene.shows("resumed ").await;
        assert_eq!(notices(&scene.now().await), [""; 0]);
        scene
    };
    scene.types("wait").await;
    scene.when("running", |t| statuses(t) == ["running"]).await;
    let mut scene = scene.restart().await;
    assert_eq!(scene.cli.launch(3).await.args[1], first.args[1]);
    scene.shows("resumed ").await;
    let thread = scene.after(1).await;
    assert_eq!(statuses(&thread), ["interrupted"]);
    let cut_short = "Kiln stopped while Codex was working, which interrupted this turn. It isn't \
                     continued by itself. To go on with it, say so in the terminal.";
    assert_eq!(notices(&thread), [cut_short]);

    scene.types("mcp").await;
    let thread = scene.after(2).await;
    assert_eq!(messages(&thread)[2].1, "MCP 200, t3_thread_wait: true");

    scene.types("/quit").await;
    scene.exited().await;
    let scene = scene.restart().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(scene.cli.launches().len(), 3, "it was exited");
}

#[tokio::test]
async fn the_thread_follows_the_cli_to_a_new_conversation_and_back_there_later() {
    let mut scene = Scene::start().await;
    scene.types("one").await;
    scene.after(1).await;
    scene.types("/new").await;
    let thread = scene.when("told", |t| !notices(t).is_empty()).await;
    assert_eq!(notices(&thread).len(), 1);
    assert!(notices(&thread)[0].contains("(/new)"));
    scene.shows("opened ").await;
    scene.types("write in.txt x").await;
    let thread = scene.after(2).await;
    let new = native(&thread).pop().unwrap().to_owned();
    assert_ne!(new, scene.cli.launch(1).await.args[1]);
    // It works in the thread's folder, which the CLI didn't name.
    assert_eq!(changed(&thread, 2), ["in.txt"]);

    scene.types("/quit").await;
    scene.exited().await;
    scene.resume().await;
    assert_eq!(scene.cli.launch(2).await.args[1], new);
}

#[tokio::test]
async fn the_cli_cannot_go_on_in_another_threads_conversation() {
    let mut scene = Scene::start().await;
    let theirs = scene.cli.create(&mut scene.rpc, "d", json!({})).await;
    let other = scene.cli.launch(2).await.args[1].clone();

    // It has had no turn, so only its terminal says whose it is.
    scene.types(&format!("/resume {other}")).await;
    scene.shows("belongs to another Kiln thread").await;
    scene.types("mine").await;
    let thread = scene.after(1).await;
    assert_eq!(messages(&thread), [("user", "mine"), ("assistant", "mine")]);
    assert_eq!(
        native(&thread),
        [scene.cli.launch(1).await.args[1].as_str()]
    );
    scene.thread = theirs;
    assert_eq!(scene.now().await["runs"], json!([]));
}

#[tokio::test]
async fn when_the_app_server_dies_the_cli_is_closed_and_can_be_resumed() {
    let mut scene = Scene::start().await;
    scene.types("one").await;
    scene.after(1).await;
    scene.types("crash").await;
    let thread = scene.after(2).await;
    assert_eq!(statuses(&thread), ["completed", "failed"]);
    scene.exited().await;
    let thread = scene.when("told", |t| !notices(t).is_empty()).await;
    assert!(notices(&thread)[0].contains("app-server stopped"));

    scene.resume().await;
    scene.cli.launch(2).await;
    scene.shows("resumed ").await;
    scene.types("back").await;
    let thread = scene.after(3).await;
    assert_eq!(statuses(&thread)[2], "completed");
}

#[tokio::test]
async fn a_cli_that_cannot_start_leaves_its_thread_usable_though_the_conversation_is_lost() {
    let mut scene = Scene::start().await;
    scene.types("one").await;
    scene.after(1).await;
    scene.types("/quit").await;
    scene.exited().await;
    let machine = &scene.cli.machine;
    std::fs::remove_file(machine.rollout(&scene.cli.launch(1).await.args[1])).unwrap();
    machine.uninstall();

    let input = json!({"threadId": scene.thread});
    let refused = scene.rpc.call("kiln.terminalThreads.resume", input).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("no such program"), "{refused}");
    let archive = json!({"type": "thread.archive", "commandId": "a", "threadId": scene.thread});
    scene.dispatch(archive).await.unwrap();
}

#[tokio::test]
async fn of_two_answers_at_the_same_time_the_one_recorded_is_the_one_codex_got() {
    let mut scene = Scene::start().await;
    let mut other = scene.cli.harness.rpc().await;
    let (mut here, mut there) = (0, 0);
    for n in 1..=24 {
        scene.types(&format!("ask touch f{n}")).await;
        let request = scene.asked(n).await;
        scene.shows(&format!("asks \"touch f{n}\"")).await;
        let write = json!({"threadId": scene.thread, "terminalId": "agent", "data": "no\r"});
        let accept = json!({"type": "runtime-request.respond", "commandId": format!("r{n}"),
            "threadId": scene.thread, "requestId": request["id"], "decision": "accept"});
        // Either may come first.
        let wait = |ms: usize| tokio::time::sleep(Duration::from_millis(ms as u64));
        let (_, told) = tokio::join!(
            async {
                wait(n % 6).await;
                scene.rpc.ok("terminal.write", write).await
            },
            async {
                wait(n / 6).await;
                other.call("orchestration.dispatchCommand", accept).await
            }
        );
        let thread = scene.after(n).await;
        let ran = scene.cli.machine.repo.path().join(format!("f{n}")).exists();
        let decision = &thread["runtimeRequests"][n - 1]["decision"];
        assert_eq!(told.is_ok(), ran, "round {n}: {told:?}");
        assert_eq!(*decision == "accept", ran, "round {n}: {decision}");
        *(if ran { &mut there } else { &mut here }) += 1;
    }
    println!("{here} answers of the terminal counted, and {there} from elsewhere");
}

#[tokio::test]
async fn two_clis_that_open_the_same_unowned_conversation_do_not_both_get_it() {
    let mut scene = Scene::start().await;
    let second = scene.cli.create(&mut scene.rpc, "d", json!({})).await;
    scene.cli.launch(2).await;
    let threads = [scene.thread.clone(), second];
    for thread in &threads {
        scene.thread.clone_from(thread);
        scene.shows("resumed ").await;
    }
    let mut other = scene.cli.harness.rpc().await;
    let mut refusals = 0;
    for _ in 0..8 {
        let nobodys = uuid::Uuid::new_v4().to_string();
        std::fs::write(scene.cli.machine.rollout(&nobodys), "").unwrap();
        let [one, two] = [0, 1].map(|n| {
            json!({"threadId": threads[n], "terminalId": "agent",
                   "data": format!("/resume {nobodys}\r")})
        });
        tokio::join!(
            scene.rpc.ok("terminal.write", one),
            other.ok("terminal.write", two)
        );
        let started = Instant::now();
        let (opened, refused) = loop {
            let (mut opened, mut refused) = (0, 0);
            for thread in &threads {
                scene.thread.clone_from(thread);
                let shown = scene.terminal().await["history"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                opened += shown.matches(&format!("opened {nobodys}")).count();
                refused += shown.matches("belongs to another Kiln thread").count();
            }
            if opened + refused == refusals + 2 {
                break (opened, refused);
            }
            assert!(
                started.elapsed() < DEADLINE,
                "{opened} opened, {refused} refused"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!((opened, refused), (1, refusals + 1));
        refusals = refused;
    }
}

/// Answers whatever Codex asks until the thread has `count` finished runs. Returns it with how
/// many answers were given.
async fn accepting(scene: &mut Scene, count: usize) -> (Value, usize) {
    let started = Instant::now();
    let mut answered = Vec::new();
    loop {
        let thread = scene.now().await;
        for request in thread["runtimeRequests"].as_array().unwrap() {
            if request["status"] == "pending" && !answered.contains(&request["id"]) {
                eprintln!("asked: {request}");
                answered.push(request["id"].clone());
                let command = format!("live-{count}-{}", answered.len());
                scene.respond(&command, request).await.unwrap();
            }
        }
        let runs = thread["runs"].as_array().unwrap();
        if runs.len() == count && runs.iter().all(|run| !run["checkpointId"].is_null()) {
            return (thread, answered.len());
        }
        if started.elapsed() > PATIENCE {
            let terminal = scene.terminal().await;
            panic!("not done: {thread:#}\n{}", terminal["history"]);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `KILN_LIVE_CODEX_HOME=<a throwaway, signed-in CODEX_HOME> cargo test -p kiln-server --test
/// terminal_codex live -- --ignored --nocapture`. Takes two short turns of a cheap model.
#[tokio::test]
#[ignore = "needs the real codex CLI, a throwaway CODEX_HOME that is signed in, and two turns"]
async fn live_codex_is_recorded_reaches_kilns_tools_and_comes_back() {
    let home = std::env::var("KILN_LIVE_CODEX_HOME").expect("KILN_LIVE_CODEX_HOME");
    let cli = CodexCli::real(&home).await;
    let mut rpc = cli.harness.rpc().await;
    let selection = json!({"instanceId": "codex", "model": "gpt-6-luna",
                           "options": [{"id": "reasoningEffort", "value": "low"}]});
    let extra = json!({"modelSelection": selection, "initialMessage":
        "Call the MCP tool t3_thread_list once. Then run the shell command `echo hi > made.txt` \
         once. Then reply with only the title of the thread it listed."});
    let thread = cli.create(&mut rpc, "live", extra).await;
    let mut scene = Scene { cli, rpc, thread };

    let (thread, answers) = accepting(&mut scene, 1).await;
    eprintln!("{:#?}\nanswers: {answers}", messages(&thread));
    for item in thread["turnItems"].as_array().unwrap() {
        eprintln!("item: {} {}", item["type"], item["status"]);
    }
    assert_eq!(statuses(&thread), ["completed"]);
    assert_eq!(changed(&thread, 1), ["made.txt"]);
    let title = thread["thread"]["title"].as_str().unwrap();
    assert!(messages(&thread).last().unwrap().1.contains(title));

    // With the CLI still open when the server stops.
    let mut scene = scene.restart().await;
    // Until the CLI is back there is no terminal to attach to.
    tokio::time::sleep(Duration::from_secs(5)).await;
    scene.shows("made.txt").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    scene
        .types_like_a_person("Reply with only the word again.")
        .await;
    let (thread, _) = accepting(&mut scene, 2).await;
    eprintln!("{:#?}", messages(&thread));
    assert_eq!(statuses(&thread), ["completed", "completed"]);
    assert_eq!(native(&thread).len(), 1);
    scene.types_like_a_person("/quit").await;
    assert_eq!(scene.exited().await["exitCode"], 0);
}

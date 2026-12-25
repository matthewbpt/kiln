//! After a restart of the server, the CLIs of Terminal threads that were running come back by
//! themselves, in the same conversation. No client is connected until a test looks at a thread.

mod support;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::Rpc;
use support::claude_cli::{ClaudeCli, Launch, Machine};

/// Long enough for a CLI that should not have come back to have done so.
const QUIET: Duration = Duration::from_millis(700);

async fn create(cli: &ClaudeCli, name: &str) -> String {
    let mut rpc = cli.harness.rpc().await;
    let launched = cli.create(&mut rpc, name, json!({})).await;
    assert_eq!(launched.get("startError"), None);
    launched["threadId"].as_str().unwrap().to_owned()
}

fn hook(event: &str, launch: &Launch, extra: Value) -> Value {
    let session = launch
        .option("--session-id")
        .or(launch.option("--resume"))
        .unwrap();
    let mut payload = json!({"hook_event_name": event, "session_id": session, "prompt_id": "p1"});
    let fields = payload.as_object_mut().unwrap();
    fields.extend(extra.as_object().unwrap().clone());
    payload
}

/// Has the user type a prompt, which Claude keeps a transcript from.
async fn begin_turn(machine: &Machine, launch: &Launch, prompt: &str) {
    let typed = hook("UserPromptSubmit", launch, json!({"prompt": prompt}));
    assert_eq!(launch.hook(&typed).await, [204]);
    machine.save_session(typed["session_id"].as_str().unwrap());
}

async fn end_turn(launch: &Launch) {
    let stop = hook("Stop", launch, json!({"last_assistant_message": "done"}));
    assert_eq!(launch.hook(&stop).await, [204]);
}

async fn projection(rpc: &mut Rpc, thread: &str) -> Value {
    let input = json!({"threadId": thread});
    rpc.ok("orchestration.getThreadProjection", input).await
}

async fn when(cli: &ClaudeCli, thread: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let mut rpc = cli.harness.rpc().await;
    let started = Instant::now();
    loop {
        let shown = projection(&mut rpc, thread).await;
        if ready(&shown) {
            return shown;
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "never: {shown:#}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn notices(thread: &Value) -> Vec<&str> {
    let items = thread["turnItems"].as_array().unwrap().iter();
    items
        .filter(|item| item["type"] == "system_notice")
        .map(|item| item["message"].as_str().unwrap())
        .collect()
}

fn statuses(thread: &Value) -> Vec<&str> {
    let runs = thread["runs"].as_array().unwrap().iter();
    runs.map(|run| run["status"].as_str().unwrap()).collect()
}

/// Waits until the thread's CLI has ended, and returns its terminal.
async fn ended(cli: &ClaudeCli, thread: &str) -> Value {
    let mut rpc = cli.harness.rpc().await;
    let (stream, snapshot) = cli.attach(&mut rpc, thread).await;
    if snapshot["status"] == "running" {
        rpc.next_matching(stream, |event| event["type"] == "exited")
            .await;
        return cli.attach(&mut rpc, thread).await.1;
    }
    snapshot
}

async fn command(cli: &ClaudeCli, kind: &str, thread: &str) {
    let mut rpc = cli.harness.rpc().await;
    let command =
        json!({"type": kind, "commandId": format!("{kind}:{thread}"), "threadId": thread});
    rpc.ok("orchestration.dispatchCommand", command).await;
}

#[tokio::test]
async fn running_clis_come_back_in_their_conversation_without_a_client() {
    let cli = ClaudeCli::start().await;
    let used = create(&cli, "used").await;
    let first = cli.launch(1).await;
    begin_turn(&cli, &first, "hello").await;
    end_turn(&first).await;
    let unused = create(&cli, "unused").await;
    let second = cli.launch(2).await;
    let sessions = [&first, &second].map(|l| l.option("--session-id").unwrap().to_owned());

    let mut cli = cli;
    for restart in 1..=2 {
        cli = cli.restart().await;
        cli.launch(2 * restart + 2).await;
        let launches = cli.launches();
        let again = &launches[2 * restart..];
        let resumed = again.iter().find(|l| l.has("--resume")).unwrap();
        assert_eq!(resumed.option("--resume"), Some(sessions[0].as_str()));
        // Claude keeps nothing of a conversation without a prompt.
        let started = again.iter().find(|l| !l.has("--resume")).unwrap();
        assert_eq!(started.option("--session-id"), Some(sessions[1].as_str()));
        for launch in again {
            assert!(launch.alive());
            assert!(!launch.has("--"), "nothing is asked of it");
        }
    }
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 6);
    for thread in [&used, &unused] {
        let shown = when(&cli, thread, |_| true).await;
        assert_eq!(notices(&shown), [""; 0], "nothing was interrupted");
    }
}

#[tokio::test]
async fn a_cli_that_was_exited_archived_or_deleted_stays_closed() {
    let cli = ClaudeCli::start().await;
    let exited = create(&cli, "exited").await;
    cli.launch(1).await.tell("exit 0");
    ended(&cli, &exited).await;
    let archived = create(&cli, "archived").await;
    cli.launch(2).await;
    command(&cli, "thread.archive", &archived).await;
    let back = create(&cli, "back").await;
    cli.launch(3).await;
    command(&cli, "thread.archive", &back).await;
    command(&cli, "thread.unarchive", &back).await;
    let deleted = create(&cli, "deleted").await;
    cli.launch(4).await;
    command(&cli, "thread.delete", &deleted).await;
    // The user may put a thread aside while its CLI goes on.
    let settled = create(&cli, "settled").await;
    command(&cli, "thread.settle", &settled).await;
    let running = cli.launch(5).await;

    let cli = cli.restart().await;
    let only = cli.launch(6).await;
    assert_eq!(only.option("--session-id"), running.option("--session-id"));
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 6);
}

const CUT_SHORT: &str = "Kiln stopped while Claude Code was working, which interrupted this turn. \
It isn't continued by itself. To go on with it, say so in the terminal.";

#[tokio::test]
async fn an_interrupted_turn_is_left_to_the_user_with_a_notice() {
    let cli = ClaudeCli::start().await;
    let thread = create(&cli, "c").await;
    begin_turn(&cli, &cli.launch(1).await, "work").await;

    let cli = cli.restart().await;
    let second = cli.launch(2).await;
    assert!(second.has("--resume") && !second.has("--"));
    let shown = when(&cli, &thread, |t| !t["runs"][0]["completedAt"].is_null()).await;
    assert_eq!(statuses(&shown), ["interrupted"]);
    assert_eq!(notices(&shown), [CUT_SHORT]);

    // A restart between turns has nothing to say.
    let cli = cli.restart().await;
    cli.launch(3).await;
    let shown = when(&cli, &thread, |_| true).await;
    assert_eq!(statuses(&shown), ["interrupted"]);
    assert_eq!(notices(&shown), [CUT_SHORT]);
}

#[tokio::test]
async fn only_a_few_start_at_the_same_time() {
    let cli = ClaudeCli::start().await;
    for n in 0..5 {
        create(&cli, &format!("c{n}")).await;
    }
    cli.launch(5).await;
    let forever = Duration::from_secs(3600);
    let (home, machine) = cli.stop().await;
    let cli = ClaudeCli::again(home, machine, |options| {
        options.terminal_reopen_pause = forever;
    })
    .await;
    let sixth = cli.launch(6).await;
    cli.launch(8).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 8);
    // One that has ended no longer counts.
    sixth.tell("exit 0");
    cli.launch(9).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 9);
    // Those not yet started are still meant to run, and nothing holds up the shutdown.
    let cli = cli.restart().await;
    cli.launch(13).await;
}

#[tokio::test]
async fn a_cli_that_exits_straight_away_is_not_tried_again() {
    let cli = ClaudeCli::start().await;
    let thread = create(&cli, "c").await;
    cli.launch(1).await;
    let cli = cli.restart().await;
    cli.launch(2).await.tell("echo please sign in; exit 1");
    let terminal = ended(&cli, &thread).await;
    let shown = terminal["history"].as_str().unwrap();
    assert!(shown.contains("please sign in"), "{shown:?}");
    tokio::time::sleep(QUIET).await;
    let cli = cli.restart().await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 2);
    let mut rpc = cli.harness.rpc().await;
    let input = json!({"threadId": thread});
    rpc.ok("kiln.terminalThreads.resume", input).await;
    cli.launch(3).await;
}

#[tokio::test]
async fn a_cli_that_cannot_start_again_says_why_once() {
    let cli = ClaudeCli::start().await;
    let thread = create(&cli, "c").await;
    cli.launch(1).await;
    let repo = cli.repo.path().to_owned();
    let (home, machine) = cli.stop().await;
    std::fs::remove_dir_all(&repo).unwrap();
    let cli = ClaudeCli::again(home, machine, |_| {}).await;
    let shown = when(&cli, &thread, |t| !notices(t).is_empty()).await;
    let folder = repo.file_name().unwrap().to_str().unwrap();
    let [notice] = notices(&shown)[..] else {
        panic!("{shown:#}")
    };
    let says = "Claude Code did not start again after Kiln restarted: ";
    assert!(
        notice.starts_with(says) && notice.contains(folder),
        "{notice}"
    );
    std::fs::create_dir_all(&repo).unwrap();
    let cli = cli.restart().await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 1);
}

/// `systemctl stop` and a logout signal the CLI as well as Kiln. Claude then exits with 143.
#[tokio::test]
async fn a_cli_that_is_ended_together_with_kiln_comes_back() {
    let cli = ClaudeCli::start().await;
    let thread = create(&cli, "c").await;
    cli.launch(1).await.tell("exit 143");
    ended(&cli, &thread).await;
    let cli = cli.restart().await;
    // Kiln goes on: somebody ended just the CLI.
    cli.launch(2).await.tell("exit 143");
    ended(&cli, &thread).await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    let cli = cli.restart().await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 2);
}

/// `kiln-server serve`, which can crash. Ended with the test.
struct Process {
    child: Child,
    _user: tempfile::TempDir,
}

impl Process {
    /// Serves a home that [`ClaudeCli`] made, with its stand-in and no other provider.
    fn serve(home: &Path) -> Process {
        let user = tempfile::tempdir().unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_kiln-server"))
            .env("KILN_HOME", home)
            .env("HOME", user.path())
            .env("SHELL", "/bin/sh")
            .args(["serve", "--host", "127.0.0.1", "--port", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Process { child, _user: user }
    }

    fn signal(&self, signal: i32) {
        // SAFETY: signals the server this test started and has not reaped.
        unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Has the binary find the stand-in, and no real CLI.
fn for_the_binary(home: &Path) {
    let path = home.join("settings.json");
    let mut settings: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let stand_in = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/stand-in-claude");
    for instance in ["claudeAgent", "claude-work"] {
        settings["providerInstances"][instance]["config"]["binaryPath"] = json!(stand_in);
    }
    let off = json!({"enabled": false});
    settings["providers"] = json!({"codex": off, "antigravity": off, "vibe": off});
    std::fs::write(path, settings.to_string()).unwrap();
}

#[tokio::test]
async fn after_a_crash_a_cli_comes_back_once_the_one_left_behind_is_gone() {
    let cli = ClaudeCli::start().await;
    let thread = create(&cli, "c").await;
    cli.launch(1).await;
    let (home, machine) = cli.stop().await;
    for_the_binary(home.path());
    let server = Process::serve(home.path());
    let second = machine.launch(2).await;
    // It would go on without its terminal.
    second.finished(second.tell("trap '' TERM HUP")).await;
    begin_turn(&machine, &second, "work").await;
    // `kill -9`.
    drop(server);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(second.alive());

    let cli = ClaudeCli::again(home, machine, |_| {}).await;
    let third = cli.launch(3).await;
    assert!(!second.alive(), "two CLIs in one conversation");
    assert!(third.has("--resume") && !third.has("--"));
    let shown = when(&cli, &thread, |t| !notices(t).is_empty()).await;
    assert_eq!(statuses(&shown), ["interrupted"]);
    assert_eq!(notices(&shown), [CUT_SHORT]);
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 3);
}

/// The app opened again while the one before is still closing: that has given up its port.
#[tokio::test]
async fn a_cli_waits_for_a_server_that_still_runs_it() {
    let cli = ClaudeCli::start().await;
    create(&cli, "c").await;
    cli.launch(1).await;
    let (home, machine) = cli.stop().await;
    for_the_binary(home.path());
    let server = Process::serve(home.path());
    let second = machine.launch(2).await;
    let cli = ClaudeCli::again(home, machine, |_| {}).await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(cli.launches().len(), 2);
    assert!(second.alive());

    server.signal(libc::SIGTERM);
    cli.launch(3).await;
    assert!(!second.alive(), "two CLIs in one conversation");
}

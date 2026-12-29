//! What the control socket says a stop would cut off.

mod support;

use std::time::Duration;

use kiln_providers::background::{BackgroundKind, BackgroundTask};
use kiln_providers::events::{ItemStatus, NativeSubagent, ProviderEvent, TurnStatus};
use kiln_server::control::{self, Reply, Request, Work};
use serde_json::json;
use support::claude_cli::ClaudeCli;
use support::fake_provider::*;
use support::{Harness, Rpc, init_repo, launch, project};

async fn work(harness: &Harness) -> Work {
    match control::request(harness.home.path(), &Request::Work).await {
        Ok(Reply::Work(work)) => work,
        other => panic!("{other:?}"),
    }
}

/// Asks until the answer is `expected`.
async fn becomes(harness: &Harness, expected: Work) {
    let mut last = None;
    for _ in 0..200 {
        let now = work(harness).await;
        if now == expected {
            return;
        }
        last = Some(now);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{last:?}, not {expected:?}");
}

#[tokio::test]
async fn a_running_turn_and_one_that_waits_for_an_answer_are_work_until_they_end() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    assert!(work(&harness).await.is_empty());

    fake.script(|ctx| hold_at(ctx, "go", "done"));
    rpc.ok("orchestration.launchThread", launch("c-1", "one"))
        .await;
    let turn = Work {
        turns: 1,
        ..Work::default()
    };
    becomes(&harness, turn.clone()).await;

    fake.script(|ctx| approval_then_reply(ctx, "request-1", "done"));
    rpc.ok("orchestration.launchThread", launch("c-2", "two"))
        .await;
    becomes(&harness, Work { waiting: 1, ..turn }).await;

    fake.release("go");
    becomes(
        &harness,
        Work {
            waiting: 1,
            ..Work::default()
        },
    )
    .await;
}

#[tokio::test]
async fn a_subagent_that_goes_on_after_its_parents_turn_is_work() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        let subagent = |status| {
            Step::Emit(ProviderEvent::SubagentUpdated {
                subagent: NativeSubagent {
                    task_id: "task-1".into(),
                    provider_turn_id: ctx.provider_turn_id.clone(),
                    owner_task_id: None,
                    title: Some("Long look".into()),
                    prompt: "Look for a long time".into(),
                    model: None,
                    status,
                    progress: None,
                    result: None,
                    ordinal: 1,
                },
            })
        };
        vec![
            turn_running(ctx),
            subagent(ItemStatus::Running),
            terminal(ctx, TurnStatus::Completed),
            Step::Gate("subagent".into()),
            subagent(ItemStatus::Completed),
        ]
    });
    let launched = rpc
        .ok("orchestration.launchThread", launch("c-1", "go"))
        .await;
    let thread = json!({"threadId": launched["threadId"]});
    let ended = async {
        loop {
            let shown = rpc
                .ok("orchestration.getThreadProjection", thread.clone())
                .await;
            if shown["runs"][0]["status"] == "completed" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), ended)
        .await
        .expect("the parent's turn ends");

    let going_on = Work {
        turns: 1,
        ..Work::default()
    };
    assert_eq!(work(&harness).await, going_on);

    fake.release("subagent");
    becomes(&harness, Work::default()).await;
}

fn background_task(kind: BackgroundKind, id: &str) -> BackgroundTask {
    BackgroundTask {
        task_id: id.into(),
        kind,
        description: None,
        tool_use_id: None,
        awaited: false,
    }
}

/// A turn that ends while its session goes on with `tasks`, until the gate "tasks" is released.
fn leaves_running(ctx: &TurnCtx, tasks: &[BackgroundTask]) -> Vec<Step> {
    let roster =
        |tasks: Vec<BackgroundTask>| Step::Emit(ProviderEvent::BackgroundTasksUpdated { tasks });
    vec![
        turn_running(ctx),
        roster(tasks.to_vec()),
        terminal(ctx, TurnStatus::Completed),
        Step::Gate("tasks".into()),
        roster(Vec::new()),
    ]
}

/// A build and a monitor, say: they end with the server, and nobody wakes the agent then.
#[tokio::test]
async fn what_an_agent_left_running_in_the_background_is_work_until_it_ends() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        let command = background_task(BackgroundKind::Command, "shell-1");
        let monitor = background_task(BackgroundKind::Monitor, "monitor-1");
        leaves_running(ctx, &[command, monitor])
    });
    rpc.ok("orchestration.launchThread", launch("c-1", "go"))
        .await;

    let left_running = Work {
        background_tasks: 2,
        ..Work::default()
    };
    becomes(&harness, left_running).await;

    fake.release("tasks");
    becomes(&harness, Work::default()).await;
}

/// It is saved, and goes on with the next server.
#[tokio::test]
async fn a_watched_pull_request_is_no_work() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        let command = background_task(BackgroundKind::Command, "shell-1");
        leaves_running(ctx, &[command])
    });
    let launched = rpc
        .ok("orchestration.launchThread", launch("c-1", "go"))
        .await;
    let thread = launched["threadId"].as_str().unwrap();
    let left_running = Work {
        background_tasks: 1,
        ..Work::default()
    };
    becomes(&harness, left_running.clone()).await;

    let watch = json!({
        "type": "thread.pull-request.watch", "commandId": "watch", "threadId": thread,
        "host": "github.com", "repository": "acme/app", "number": 7, "watching": true,
        "link": {"url": "https://github.com/acme/app/pull/7", "source": "agent"},
    });
    rpc.ok("orchestration.dispatchCommand", watch).await;
    let shells = harness.server.orchestrator().store().shell_snapshot();
    let shells = shells.unwrap().threads;
    let shell = shells.iter().find(|shell| shell.id.as_str() == thread);
    let listed = shell.unwrap().pending_background_tasks.clone();
    assert_eq!(listed.map(|tasks| tasks.len()), Some(2));
    assert_eq!(work(&harness).await, left_running);
}

fn running_subagent(ctx: &TurnCtx) -> Step {
    let subagent = NativeSubagent {
        task_id: "agent-1".into(),
        provider_turn_id: ctx.provider_turn_id.clone(),
        owner_task_id: None,
        title: Some("Long look".into()),
        prompt: "Look for a long time".into(),
        model: None,
        status: ItemStatus::Running,
        progress: None,
        result: None,
        ordinal: 1,
    };
    Step::Emit(ProviderEvent::SubagentUpdated { subagent })
}

/// The store still lists it then.
#[tokio::test]
async fn background_work_of_a_session_that_is_gone_is_no_work() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        let command = background_task(BackgroundKind::Command, "shell-1");
        let agent = background_task(BackgroundKind::Subagent, "agent-1");
        let mut steps = leaves_running(ctx, &[command, agent]);
        steps.insert(1, running_subagent(ctx));
        steps
    });
    rpc.ok("orchestration.launchThread", launch("c-1", "go"))
        .await;
    let left_running = Work {
        turns: 1,
        background_tasks: 1,
        ..Work::default()
    };
    becomes(&harness, left_running).await;

    fake.end_session(0);
    becomes(&harness, Work::default()).await;
}

/// Sends the thread its next message, and waits for that turn to end.
async fn next_turn(rpc: &mut Rpc, thread: &str) {
    let shown = json!({"threadId": thread});
    let projection = rpc
        .ok("orchestration.getThreadProjection", shown.clone())
        .await;
    let runs = projection["runs"].as_array().unwrap().len();
    let id = format!("next-{runs}");
    let message = json!({
        "type": "message.dispatch", "commandId": id, "messageId": id, "threadId": thread,
        "createdBy": "user", "creationSource": "web", "text": "And now?", "attachments": [],
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "dispatchMode": {"type": "start_immediately"},
    });
    rpc.ok("orchestration.dispatchCommand", message).await;
    let ended = async {
        loop {
            let now = rpc
                .ok("orchestration.getThreadProjection", shown.clone())
                .await;
            if now["runs"][runs]["status"] == "completed" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), ended)
        .await
        .expect("the next turn ends");
}

/// The background work the thread's clients are shown.
fn listed(harness: &Harness, thread: &str) -> Vec<String> {
    let shells = harness.server.orchestrator().store().shell_snapshot();
    let shells = shells.unwrap().threads;
    let shell = shells.into_iter().find(|shell| shell.id.as_str() == thread);
    let tasks = shell.unwrap().pending_background_tasks.unwrap();
    tasks.into_iter().map(|task| task.task_id).collect()
}

/// The session that the next message opens says nothing of it, only of what it runs itself.
#[tokio::test]
async fn background_work_of_a_session_that_is_gone_is_no_work_once_another_opens() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        let command = background_task(BackgroundKind::Command, "shell-1");
        let agent = background_task(BackgroundKind::Subagent, "agent-1");
        leaves_running(ctx, &[command, agent])
    });
    let launched = rpc
        .ok("orchestration.launchThread", launch("c-1", "go"))
        .await;
    let thread = launched["threadId"].as_str().unwrap();
    let left_running = Work {
        turns: 1,
        background_tasks: 1,
        ..Work::default()
    };
    becomes(&harness, left_running).await;
    fake.end_session(0);
    becomes(&harness, Work::default()).await;

    next_turn(&mut rpc, thread).await;
    becomes(&harness, Work::default()).await;
    assert_eq!(listed(&harness, thread), [""; 0]);

    fake.script(|ctx| {
        let monitor = background_task(BackgroundKind::Monitor, "monitor-1");
        leaves_running(ctx, &[monitor])
    });
    next_turn(&mut rpc, thread).await;
    let its_own = Work {
        background_tasks: 1,
        ..Work::default()
    };
    becomes(&harness, its_own).await;
    fake.release("tasks");
    becomes(&harness, Work::default()).await;
}

/// It had no time to say so: it was closed for the thread's new folder.
#[tokio::test]
async fn a_subagent_of_a_session_that_was_replaced_is_no_work() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        let agent = background_task(BackgroundKind::Subagent, "agent-1");
        let mut steps = leaves_running(ctx, &[agent]);
        steps.insert(1, running_subagent(ctx));
        steps
    });
    let launched = rpc
        .ok("orchestration.launchThread", launch("c-1", "go"))
        .await;
    let thread = launched["threadId"].as_str().unwrap();
    let left_running = Work {
        turns: 1,
        ..Work::default()
    };
    becomes(&harness, left_running).await;

    let folder = tempfile::tempdir().unwrap();
    let elsewhere = json!({"type": "thread.metadata.update", "commandId": "move",
        "threadId": thread, "worktreePath": folder.path()});
    rpc.ok("orchestration.dispatchCommand", elsewhere).await;
    next_turn(&mut rpc, thread).await;

    assert_eq!(fake.opened().len(), 2);
    becomes(&harness, Work::default()).await;
}

/// A watched pull request outlives the server, unlike what its agents ran.
#[tokio::test]
async fn background_work_from_before_a_restart_is_no_work_once_its_thread_goes_on() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        let command = background_task(BackgroundKind::Command, "shell-1");
        leaves_running(ctx, &[command])
    });
    let launched = rpc
        .ok("orchestration.launchThread", launch("c-1", "go"))
        .await;
    let thread = launched["threadId"].as_str().unwrap();
    let left_running = Work {
        background_tasks: 1,
        ..Work::default()
    };
    becomes(&harness, left_running).await;
    let watch = json!({
        "type": "thread.pull-request.watch", "commandId": "watch", "threadId": thread,
        "host": "github.com", "repository": "acme/app", "number": 7, "watching": true,
        "link": {"url": "https://github.com/acme/app/pull/7", "source": "agent"},
    });
    rpc.ok("orchestration.dispatchCommand", watch).await;
    let home = harness.stop().await;
    let harness = Harness::start_fake_in(home, &fake).await;
    let mut rpc = harness.rpc().await;
    assert_eq!(work(&harness).await, Work::default());

    next_turn(&mut rpc, thread).await;

    becomes(&harness, Work::default()).await;
    let watched = listed(&harness, thread);
    assert_eq!(watched.len(), 1, "{watched:?}");
    assert!(watched[0].starts_with("pull-request-watch:"), "{watched:?}");
}

fn commands(names: &[&str]) -> Work {
    Work {
        commands: names.iter().map(|name| (*name).to_owned()).collect(),
        ..Work::default()
    }
}

/// The only terminal of a server.
struct Shell {
    harness: Harness,
    rpc: Rpc,
    folder: tempfile::TempDir,
}

impl Shell {
    async fn open() -> Shell {
        let harness = Harness::start().await;
        let mut rpc = harness.rpc().await;
        let folder = tempfile::tempdir().unwrap();
        let open = json!({"threadId": "thread-1", "terminalId": "term-1", "cwd": folder.path()});
        rpc.ok("terminal.open", open).await;
        // Its startup files may run commands.
        becomes(&harness, Work::default()).await;
        Shell {
            harness,
            rpc,
            folder,
        }
    }

    async fn enter(&mut self, data: &str) {
        let write = json!({"threadId": "thread-1", "terminalId": "term-1", "data": data});
        self.rpc.ok("terminal.write", write).await;
    }
}

#[tokio::test]
async fn a_command_in_a_terminal_is_work_and_an_idle_shell_is_not() {
    let mut shell = Shell::open().await;
    shell.enter("sleep 60\n").await;
    becomes(&shell.harness, commands(&["sleep"])).await;
}

#[tokio::test]
async fn a_background_job_of_a_shell_is_work_until_it_ends() {
    let mut shell = Shell::open().await;
    shell.enter("sleep 60 &\n").await;
    becomes(&shell.harness, commands(&["sleep"])).await;
    shell.enter("kill %1\n").await;
    becomes(&shell.harness, Work::default()).await;
}

/// Linux keeps the first 15 bytes of a program's name, here with half a letter at the end.
#[tokio::test]
async fn a_background_job_with_a_long_name_that_is_not_ascii_is_work() {
    let mut shell = Shell::open().await;
    // A link: a program written here can be busy, held open by what another test is starting. To
    // bash: Ubuntu's coreutils (from 25.10) are one program that goes by the name it is run with.
    let name = "überprüfungeé";
    std::os::unix::fs::symlink("/bin/bash", shell.folder.path().join(name)).unwrap();
    shell
        .enter("mkfifo pipe; ./über* -c 'read < pipe' &\n")
        .await;
    becomes(&shell.harness, commands(&[name])).await;
    shell.enter("kill %1\n").await;
    becomes(&shell.harness, Work::default()).await;
}

/// An editor put aside with Ctrl-Z, say.
#[tokio::test]
async fn a_stopped_job_of_a_shell_is_work() {
    let mut shell = Shell::open().await;
    shell.enter("sleep 60\n").await;
    becomes(&shell.harness, commands(&["sleep"])).await;
    shell.enter("\u{1a}").await;
    // The shell has the terminal again.
    let prompt = shell.folder.path().join("prompt");
    shell.enter("touch prompt\n").await;
    while !prompt.exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    becomes(&shell.harness, commands(&["sleep"])).await;
    shell.enter("kill -9 %1\n").await;
    becomes(&shell.harness, Work::default()).await;
}

/// As prompts start theirs, such as powerlevel10k's gitstatusd: in the shell's session, but let go
/// of by the process that started it.
#[tokio::test]
async fn a_helper_that_the_shell_does_not_have_as_a_job_is_no_work() {
    let mut shell = Shell::open().await;
    shell
        .enter("(sleep 60 & echo $! > new; mv new helper)\n")
        .await;
    let helper = shell.folder.path().join("helper");
    while !helper.exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let helper: i32 = std::fs::read_to_string(helper)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    becomes(&shell.harness, Work::default()).await;
    // SAFETY: a plain syscall, on a process this test started. Zero: it still ran.
    assert_eq!(unsafe { libc::kill(helper, libc::SIGKILL) }, 0);
}

/// Before the thread exists, its worktree is set up.
#[tokio::test]
async fn a_launch_whose_worktree_is_being_set_up_is_work() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    let gate = cli.config.path().join("gate");
    let reached = cli.config.path().join("reached");
    let script = format!(
        "touch '{}'; until [ -e '{}' ]; do sleep 0.05; done",
        reached.display(),
        gate.display()
    );
    let update = json!({"type": "project.update", "commandId": "s", "projectId": "project-1",
        "scripts": [{"id": "setup", "name": "Setup", "command": script, "icon": "play",
                     "runOnWorktreeCreate": true}]});
    rpc.ok("projects.mutate", update).await;
    let worktree = json!({"workspaceStrategy": {"type": "worktree", "baseRef": "main"}});

    let during = async {
        while !reached.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let during = work(&cli.harness).await;
        std::fs::write(&gate, "").unwrap();
        during
    };
    let (_, during) = tokio::join!(cli.create(&mut rpc, "c", worktree), during);
    let starting = Work {
        starting: true,
        ..Work::default()
    };
    assert_eq!(during, starting);

    becomes(
        &cli.harness,
        Work {
            agents: 1,
            ..Work::default()
        },
    )
    .await;
}

/// A script that says when it runs, and ends when it is let go on.
struct Held {
    dir: tempfile::TempDir,
}

impl Held {
    fn new() -> Held {
        Held {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn command(&self) -> String {
        format!(
            "touch '{0}/reached'; until [ -e '{0}/go' ]; do sleep 0.02; done",
            self.dir.path().display()
        )
    }

    async fn reached(&self) {
        let reached = async {
            while !self.dir.path().join("reached").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), reached)
            .await
            .expect("the script runs");
    }

    fn go(&self) {
        std::fs::write(self.dir.path().join("go"), "").unwrap();
    }
}

async fn project_with_setup(rpc: &mut Rpc, repo: &std::path::Path, script: &Held, beside: bool) {
    project(rpc, repo).await;
    let update = json!({"type": "project.update", "commandId": "s", "projectId": "project-1",
        "scripts": [{"id": "setup", "name": "Setup", "command": script.command(), "icon": "play",
                     "runOnWorktreeCreate": true, "async": beside}]});
    rpc.ok("projects.mutate", update).await;
}

fn launch_in_a_worktree() -> serde_json::Value {
    let mut input = launch("c-1", "go");
    input["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    input
}

/// Interrupting the turn doesn't end the setup: Git and the project's script go on.
#[tokio::test]
async fn an_interrupted_threads_worktree_setup_is_work_until_it_is_over() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let script = Held::new();
    project_with_setup(&mut rpc, repo.path(), &script, false).await;
    let launched = rpc
        .ok("orchestration.launchThread", launch_in_a_worktree())
        .await;
    script.reached().await;

    let interrupt = json!({"type": "run.interrupt", "commandId": "stop",
        "threadId": launched["threadId"], "runId": launched["projection"]["runs"][0]["id"]});
    rpc.ok("orchestration.dispatchCommand", interrupt).await;

    let setup = Work {
        starting: true,
        ..Work::default()
    };
    assert_eq!(work(&harness).await, setup);
    script.go();
    becomes(&harness, Work::default()).await;
}

#[tokio::test]
async fn a_setup_script_that_runs_beside_the_agent_is_work_until_it_ends() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    let script = Held::new();
    project_with_setup(&mut rpc, repo.path(), &script, true).await;
    rpc.ok("orchestration.launchThread", launch_in_a_worktree())
        .await;
    script.reached().await;

    let beside = Work {
        scripts: 1,
        ..Work::default()
    };
    becomes(&harness, beside).await;
    script.go();
    becomes(&harness, Work::default()).await;
}

/// Even at its prompt: text that was not sent would be lost.
#[tokio::test]
async fn an_open_cli_of_a_terminal_thread_is_work() {
    let cli = ClaudeCli::start().await;
    let mut rpc = cli.harness.rpc().await;
    cli.create(&mut rpc, "c", json!({})).await;
    let launch = cli.launch(1).await;

    becomes(
        &cli.harness,
        Work {
            agents: 1,
            ..Work::default()
        },
    )
    .await;

    launch.tell("exit 0");
    becomes(&cli.harness, Work::default()).await;
}

/// A server for the agent to try things on, say. It keeps the script's output open.
#[tokio::test]
async fn a_setup_script_that_has_ended_is_no_work_while_what_it_started_goes_on() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    let folder = tempfile::tempdir().unwrap();
    let running = folder.path().join("running");
    // It ends with the folder.
    let command = format!(
        "(touch '{0}'; while [ -e '{0}' ]; do sleep 0.02; done) &",
        running.display()
    );
    let update = json!({"type": "project.update", "commandId": "s", "projectId": "project-1",
        "scripts": [{"id": "setup", "name": "Setup", "command": command, "icon": "play",
                     "runOnWorktreeCreate": true, "async": true}]});
    rpc.ok("projects.mutate", update).await;
    rpc.ok("orchestration.launchThread", launch_in_a_worktree())
        .await;
    let started = async {
        while !running.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), started)
        .await
        .expect("the script runs");

    becomes(&harness, Work::default()).await;
}

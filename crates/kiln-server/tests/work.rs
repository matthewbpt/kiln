//! What the control socket says a stop would cut off.

mod support;

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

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
    let script = shell.folder.path().join("überprüfungeé");
    std::fs::write(&script, "#!/bin/sh\nsleep 60\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    shell.enter("./über* &\n").await;
    becomes(&shell.harness, commands(&["sh"])).await;
    shell.enter("kill %1\n").await;
    becomes(&shell.harness, Work::default()).await;
}

/// An editor put aside with Ctrl-Z, say.
#[tokio::test]
async fn a_stopped_job_of_a_shell_is_work() {
    let mut shell = Shell::open().await;
    let started = shell.folder.path().join("started");
    shell.enter("sh -c 'touch started; exec sleep 60'\n").await;
    while !started.exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

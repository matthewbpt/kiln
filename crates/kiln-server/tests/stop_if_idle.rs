//! The control socket's `StopIfIdle`: a server that an app started stops only if that cuts
//! nothing off, also when work starts at that very moment.

mod support;

use std::time::Duration;

use kiln_server::control::{self, Reply, Request, Work};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, Rpc, init_repo};

async fn server(fake: &FakeProvider, started_by_app: bool) -> Harness {
    let home = tempfile::tempdir().unwrap();
    Harness::start_fake_in_with(home, fake, |options| {
        options.started_by_app = started_by_app;
    })
    .await
}

async fn ask(harness: &Harness) -> Reply {
    control::request(harness.home.path(), &Request::StopIfIdle)
        .await
        .unwrap()
}

async fn is_stopping(harness: &Harness) -> bool {
    let mut asked = harness.server.stop_requests();
    let asked = asked.requested();
    tokio::time::timeout(Duration::from_millis(200), asked)
        .await
        .is_ok()
}

fn stopping() -> Reply {
    let pid = std::process::id();
    Reply::Stopping { pid }
}

async fn project(rpc: &mut Rpc, root: &std::path::Path) {
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root.display().to_string()}),
    )
    .await;
}

fn launch() -> Value {
    json!({
        "commandId": "c-1", "projectId": "project-1", "title": "New thread",
        "generateTitle": false,
        "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "root"},
        "initialMessage": {"text": "go", "attachments": []},
    })
}

fn terminal(more: Value) -> Value {
    let mut input = json!({"threadId": "thread-1", "terminalId": "term-1"});
    let more = more.as_object().unwrap().clone();
    input.as_object_mut().unwrap().extend(more);
    input
}

#[tokio::test]
async fn an_idle_server_stops_and_starts_no_more_work() {
    let fake = FakeProvider::new();
    let harness = server(&fake, true).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    assert!(!is_stopping(&harness).await);

    assert_eq!(ask(&harness).await, stopping());

    assert!(is_stopping(&harness).await);
    let refused = rpc.call("orchestration.launchThread", launch()).await;
    let refused = format!("{:?}", refused.unwrap_err());
    assert!(refused.contains("restarting"), "{refused}");
    let open = terminal(json!({"cwd": repo.path()}));
    assert!(rpc.call("terminal.open", open).await.is_err());
    // A second app that asks the same waits for the same end.
    assert_eq!(ask(&harness).await, stopping());
}

#[tokio::test]
async fn a_server_with_a_running_turn_says_so_and_goes_on() {
    let fake = FakeProvider::new();
    let harness = server(&fake, true).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| hold_at(ctx, "go", "done"));
    rpc.ok("orchestration.launchThread", launch()).await;

    let turn = Work {
        turns: 1,
        ..Work::default()
    };
    assert_eq!(ask(&harness).await, Reply::Busy { work: turn });
    assert!(!is_stopping(&harness).await);

    fake.release("go");
    let ended = async {
        while ask(&harness).await != stopping() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), ended)
        .await
        .expect("it stops once the turn is over");
}

/// The shell has the line, but has not started the command yet.
#[tokio::test]
async fn a_command_that_was_only_just_entered_prevents_the_stop() {
    let harness = server(&FakeProvider::new(), true).await;
    let mut rpc = harness.rpc().await;
    let folder = tempfile::tempdir().unwrap();
    let open = terminal(json!({"cwd": folder.path()}));
    rpc.ok("terminal.open", open).await;
    let write = terminal(json!({"data": "sleep 60\n"}));
    rpc.ok("terminal.write", write).await;

    let shown = async {
        loop {
            match ask(&harness).await {
                Reply::Busy { work } if work.commands.len() == 1 => return,
                Reply::Busy { work } => assert!(work.is_empty(), "{work:?}"),
                other => panic!("{other:?}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), shown)
        .await
        .expect("the command");
}

#[tokio::test]
async fn an_idle_shell_does_not_keep_the_server() {
    let harness = server(&FakeProvider::new(), true).await;
    let mut rpc = harness.rpc().await;
    let folder = tempfile::tempdir().unwrap();
    let open = terminal(json!({"cwd": folder.path()}));
    rpc.ok("terminal.open", open).await;

    let idle = async {
        while ask(&harness).await != stopping() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), idle)
        .await
        .expect("it stops");
    let write = terminal(json!({"data": "sleep 60\n"}));
    assert!(rpc.call("terminal.write", write).await.is_err());
}

#[tokio::test]
async fn a_server_that_the_user_started_refuses() {
    let harness = server(&FakeProvider::new(), false).await;
    let reply = ask(&harness).await;
    assert!(matches!(reply, Reply::Refused { .. }), "{reply:?}");
    assert!(!is_stopping(&harness).await);
}

/// Either the turn is there and the server goes on, or the server stops and the turn never was.
#[tokio::test]
async fn a_turn_that_starts_at_the_same_moment_is_never_cut_off() {
    let repo = init_repo();
    for round in 0..16 {
        let fake = FakeProvider::new();
        fake.script(|ctx| hold_at(ctx, "go", "done"));
        let harness = server(&fake, true).await;
        let mut rpc = harness.rpc().await;
        project(&mut rpc, repo.path()).await;

        let later = Duration::from_millis(round);
        let (launched, reply) =
            tokio::join!(rpc.call("orchestration.launchThread", launch()), async {
                tokio::time::sleep(later).await;
                ask(&harness).await
            });

        match reply {
            Reply::Busy { .. } => {
                launched.unwrap();
                let still = ask(&harness).await;
                assert!(matches!(still, Reply::Busy { .. }), "{still:?}");
            }
            Reply::Stopping { .. } => assert!(launched.is_err(), "cut off: {launched:?}"),
            other => panic!("{other:?}"),
        }
        fake.release("go");
        harness.stop().await;
    }
}

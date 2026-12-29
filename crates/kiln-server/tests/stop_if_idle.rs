//! The control socket's `StopIfIdle`: a server that an app started stops only if that cuts
//! nothing off, also when work starts at that very moment.

mod support;

use std::time::Duration;

use kiln_providers::background::{BackgroundKind, BackgroundTask};
use kiln_providers::events::{ProviderEvent, TurnStatus};
use kiln_server::control::{self, Reply, Request, Work};
use serde_json::{Value, json};
use support::fake_provider::*;
use support::{Harness, init_repo, launch, project};

async fn server(fake: &FakeProvider, started_by_app: bool) -> Harness {
    let home = tempfile::tempdir().unwrap();
    Harness::start_fake_in_with(home, fake, |options| {
        options.started_by_app = started_by_app;
    })
    .await
}

async fn ask(harness: &Harness) -> Reply {
    let pid = std::process::id();
    control::request(harness.home.path(), &Request::StopIfIdle { pid })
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
    let refused = rpc
        .call("orchestration.launchThread", launch("c-1", "go"))
        .await;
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
    rpc.ok("orchestration.launchThread", launch("c-1", "go"))
        .await;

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

/// Claude says that its background work has ended, and then starts a turn for it.
#[tokio::test]
async fn an_agent_whose_background_work_has_just_ended_has_time_to_wake() {
    let fake = FakeProvider::new();
    let harness = server(&fake, true).await;
    let repo = init_repo();
    let mut rpc = harness.rpc().await;
    project(&mut rpc, repo.path()).await;
    fake.script(|ctx| {
        let roster = |tasks| Step::Emit(ProviderEvent::BackgroundTasksUpdated { tasks });
        let command = BackgroundTask {
            task_id: "shell-1".into(),
            kind: BackgroundKind::Command,
            description: None,
            tool_use_id: None,
            awaited: false,
        };
        vec![
            turn_running(ctx),
            roster(vec![command]),
            support::fake_provider::terminal(ctx, TurnStatus::Completed),
            Step::Gate("command".into()),
            roster(Vec::new()),
        ]
    });
    rpc.ok("orchestration.launchThread", launch("c-1", "go"))
        .await;
    let ended = async {
        while !matches!(ask(&harness).await, Reply::Busy { work } if work.background_tasks == 1 && work.turns == 0)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), ended)
        .await
        .expect("the turn ends");

    let since = std::time::Instant::now();
    fake.release("command");
    let stops = async {
        while ask(&harness).await != stopping() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), stops)
        .await
        .expect("it stops, as no turn came");
    assert!(since.elapsed() > Duration::from_secs(1), "{since:?}");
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

/// As when a newer app has replaced the server since an older app looked at it.
#[tokio::test]
async fn a_server_that_was_not_the_one_checked_goes_on() {
    let harness = server(&FakeProvider::new(), true).await;
    let checked = std::process::id() + 1;
    for request in [
        Request::StopIfIdle { pid: checked },
        Request::Stop { pid: Some(checked) },
    ] {
        let reply = control::request(harness.home.path(), &request).await;
        assert_eq!(reply.unwrap(), Reply::AnotherServer, "{request:?}");
        assert!(!is_stopping(&harness).await, "{request:?}");
    }
    // It still takes work.
    let mut rpc = harness.rpc().await;
    let folder = tempfile::tempdir().unwrap();
    let open = terminal(json!({"cwd": folder.path()}));
    rpc.ok("terminal.open", open).await;
}

#[tokio::test]
async fn an_app_stops_the_server_it_checked_but_never_the_users_own() {
    let pid = Some(std::process::id());
    for started_by_app in [true, false] {
        let harness = server(&FakeProvider::new(), started_by_app).await;
        let request = Request::Stop { pid };
        let reply = control::request(harness.home.path(), &request).await;
        let reply = reply.unwrap();
        match started_by_app {
            true => assert_eq!(reply, stopping()),
            false => assert!(matches!(reply, Reply::Refused { .. }), "{reply:?}"),
        }
        assert_eq!(is_stopping(&harness).await, started_by_app);
    }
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
        let (launched, reply) = tokio::join!(
            rpc.call("orchestration.launchThread", launch("c-1", "go")),
            async {
                tokio::time::sleep(later).await;
                ask(&harness).await
            }
        );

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

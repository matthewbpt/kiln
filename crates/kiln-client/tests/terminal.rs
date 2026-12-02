//! The terminal helpers against our own server, in process.

mod support;

use std::time::Duration;

use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::supervisor::ConnectionState;
use kiln_client::terminal::{
    LaunchOptions, TerminalClient, TerminalClientError, TerminalEvents, TerminalRef,
};
use kiln_protocol::terminal::{
    TerminalAttachStreamEvent as Event, TerminalError, TerminalMetadataStreamEvent as Meta,
    TerminalSessionStatus,
};
use support::{TestServer, registry, wait_for};

async fn client(server: &TestServer) -> TerminalClient {
    let registry = registry();
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let env = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    wait_for(env.connection_state(), |s| *s == ConnectionState::Ready).await;
    // Keep the registry (and so the connection) alive for the test's lifetime.
    std::mem::forget(registry);
    env.terminals().expect("a ready session")
}

fn sh(dir: &str) -> LaunchOptions {
    let mut options = LaunchOptions::in_dir(dir).size(80, 24);
    options
        .env
        .insert("T3CODE_TERMINAL_SHELL".into(), "/bin/sh".into());
    options.env.insert("PS1".into(), "$ ".into());
    options
}

async fn output_until(events: &mut TerminalEvents, needle: &str) -> Vec<Event> {
    let mut seen = String::new();
    let mut all = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.next())
            .await
            .unwrap_or_else(|_| panic!("no {needle:?} in {seen:?}"))
            .expect("stream open")
            .expect("decodes");
        match &event {
            Event::Output { data, .. } => seen += data,
            Event::Snapshot { snapshot } => seen += &snapshot.history,
            _ => {}
        }
        all.push(event);
        if seen.contains(needle) {
            return all;
        }
    }
}

#[tokio::test]
async fn open_attach_write_resize_close_through_the_helpers() {
    let server = TestServer::start().await;
    let terminals = client(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap().display().to_string();
    let term = TerminalRef::new("thread-1", "term-1");

    let snapshot = terminals.open(&term, &sh(&dir)).await.unwrap();
    assert_eq!(snapshot.status, TerminalSessionStatus::Running);
    assert_eq!(snapshot.label, "Terminal 1");

    let mut events = terminals.attach(&term, &LaunchOptions::default());
    assert!(matches!(
        events.next().await.unwrap().unwrap(),
        Event::Snapshot { .. }
    ));
    terminals
        .write(&term, "printf 'mark-%s\\n' er\n")
        .await
        .unwrap();
    output_until(&mut events, "mark-er\r\n").await;

    terminals.resize(&term, 120, 40).await.unwrap();
    loop {
        if let Event::Activity { cols, rows, .. } = events.next().await.unwrap().unwrap() {
            assert_eq!((cols, rows), (Some(120), Some(40)));
            break;
        }
    }
    terminals.clear(&term).await.unwrap();

    // Metadata sees the terminal and then its removal.
    let mut metadata = terminals.metadata();
    match metadata.next().await.unwrap().unwrap() {
        Meta::Snapshot { terminals, .. } => assert_eq!(terminals.len(), 1),
        other => panic!("{other:?}"),
    }
    terminals.close(&term).await.unwrap();
    loop {
        if let Meta::Remove { terminal_id, .. } = metadata.next().await.unwrap().unwrap() {
            assert_eq!(terminal_id, "term-1");
            break;
        }
    }
}

#[tokio::test]
async fn terminal_errors_decode_into_their_types() {
    let server = TestServer::start().await;
    let terminals = client(&server).await;
    let missing = TerminalRef::new("thread-1", "nope");

    let error = terminals.write(&missing, "x").await.unwrap_err();
    assert_eq!(
        error,
        TerminalClientError::Terminal(TerminalError::TerminalSessionLookupError {
            thread_id: "thread-1".into(),
            terminal_id: "nope".into(),
        })
    );
    let error = terminals
        .open(&missing, &LaunchOptions::in_dir("/definitely/not/here"))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        TerminalClientError::Terminal(TerminalError::TerminalCwdNotFoundError { .. })
    ));
    // A stream that fails ends with the same typed error.
    let mut events = terminals.observe(&missing);
    assert!(matches!(
        events.next().await.unwrap().unwrap_err(),
        TerminalClientError::Terminal(TerminalError::TerminalSessionLookupError { .. })
    ));
}

#[tokio::test]
async fn reattaching_replays_history() {
    let server = TestServer::start().await;
    let terminals = client(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap().display().to_string();
    let term = TerminalRef::new("thread-1", "term-1");
    terminals.open(&term, &sh(&dir)).await.unwrap();
    let mut first = terminals.attach(&term, &LaunchOptions::default());
    first.next().await;
    terminals
        .write(&term, "printf 'mark-%s\\n' er\n")
        .await
        .unwrap();
    output_until(&mut first, "mark-er\r\n").await;
    drop(first);

    let options = LaunchOptions {
        max_history_bytes: Some(512 * 1024),
        ..Default::default()
    };
    let mut second = terminals.attach(&term, &options);
    match second.next().await.unwrap().unwrap() {
        Event::Snapshot { snapshot } => assert!(snapshot.history.contains("mark-er\r\n")),
        other => panic!("{other:?}"),
    }
}

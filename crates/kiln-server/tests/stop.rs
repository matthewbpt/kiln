//! `kiln-server stop`, against real `kiln-server serve` processes.

mod support;

use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use kiln_server::control::CONTROL_SOCKET;
use serde_json::json;
use support::process::{serve, serve_with_umask};
use support::{Harness, mcp::Mcp};

fn stop(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kiln-server"))
        .env("KILN_HOME", home)
        .env("HOME", home)
        .env("SHELL", "/bin/sh")
        .arg("stop")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn stop_ends_the_server_and_says_so() {
    let home = tempfile::tempdir().unwrap();
    let mut server = serve(home.path());
    let pid = server.listening(home.path()).pid;

    let output = stop(home.path(), &[]);

    assert!(output.status.success(), "{output:?}");
    let said = stdout(&output);
    assert!(said.contains("Stopped"), "{said}");
    assert!(said.contains(&pid.to_string()), "{said}");
    assert!(server.exit_status().success());
}

#[test]
fn stop_says_when_no_server_runs() {
    let dir = tempfile::tempdir().unwrap();
    let never_used = dir.path().join("kiln");

    let output = stop(&never_used, &[]);

    assert!(output.status.success(), "{output:?}");
    let said = stdout(&output);
    assert!(said.contains("No server is running"), "{said}");
    assert!(!never_used.exists(), "stopping made the home");
}

#[test]
fn stop_says_when_the_server_did_not_stop_in_time() {
    let home = tempfile::tempdir().unwrap();
    let mut server = serve(home.path());
    let pid = server.listening(home.path()).pid;
    // SAFETY: signals the server this test started, which then does nothing until it is killed.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };

    let output = stop(home.path(), &["--timeout", "1"]);

    assert!(!output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("did not stop within 1 second"), "{said}");
    assert!(said.contains(&pid.to_string()), "{said}");
}

#[test]
fn a_stop_right_after_the_start_stops_it_too() {
    let home = tempfile::tempdir().unwrap();
    let mut server = serve(home.path());
    while kiln_server::home_lock::in_use(home.path())
        .unwrap()
        .is_none()
    {
        assert!(server.runs());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let output = stop(home.path(), &[]);

    assert!(stdout(&output).contains("Stopped"), "{output:?}");
    assert!(server.exit_status().success());
}

#[test]
fn stops_at_the_same_time_all_wait_for_the_server() {
    let home = tempfile::tempdir().unwrap();
    let mut server = serve(home.path());
    server.listening(home.path());

    let outputs: Vec<Output> = std::thread::scope(|scope| {
        let stops: Vec<_> = (0..3)
            .map(|_| scope.spawn(|| stop(home.path(), &[])))
            .collect();
        stops.into_iter().map(|stop| stop.join().unwrap()).collect()
    });

    assert!(outputs.iter().all(|output| output.status.success()));
    assert!(
        outputs
            .iter()
            .any(|output| stdout(output).contains("Stopped")),
        "{outputs:?}"
    );
    assert!(server.exit_status().success());
}

#[test]
fn a_killed_servers_socket_is_replaced_by_the_next_and_gone_after_a_stop() {
    let home = tempfile::tempdir().unwrap();
    let socket = home.path().join(CONTROL_SOCKET);
    let mut first = serve(home.path());
    first.listening(home.path());
    // `kill -9`.
    drop(first);
    assert!(socket.exists(), "a crash leaves it");
    let output = stop(home.path(), &[]);
    assert!(
        stdout(&output).contains("No server is running"),
        "{output:?}"
    );

    let mut next = serve(home.path());
    next.listening(home.path());
    let output = stop(home.path(), &[]);

    assert!(stdout(&output).contains("Stopped"), "{output:?}");
    assert!(next.exit_status().success());
    assert!(!socket.exists());
}

/// A socket's own address holds about 100 bytes.
#[test]
fn a_home_with_a_long_path_works() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("long-".repeat(30)).join("kiln home");
    let mut server = serve(&home);
    server.listening(&home);

    let output = stop(&home, &[]);

    assert!(stdout(&output).contains("Stopped"), "{output:?}");
    assert!(server.exit_status().success());
}

/// Whatever the umask and the home's own permissions are.
#[test]
fn only_the_users_own_account_can_open_the_socket() {
    let home = tempfile::tempdir().unwrap();
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let mut server = serve_with_umask(home.path(), "000");
    server.listening(home.path());
    let socket = home.path().join(CONTROL_SOCKET);

    let found = std::fs::symlink_metadata(&socket).unwrap();

    assert!(found.file_type().is_socket());
    assert_eq!(found.permissions().mode() & 0o777, 0o600);
}

/// The most that a paired device and an agent can have doesn't let them stop the server.
#[tokio::test]
async fn no_rpc_method_http_route_or_mcp_tool_stops_the_server() {
    let harness = Harness::start().await;
    let mut stop_requests = harness.server.stop_requests();
    let names = ["stop", "shutdown", "restart", "control"];

    let mut rpc = harness.rpc().await;
    for name in names {
        for method in [format!("server.{name}"), format!("kiln.{name}")] {
            let refused = rpc.call(&method, json!({"type": "stop"})).await;
            assert!(refused.is_err(), "{method}");
        }
    }
    let token = harness.exchange(&harness.pair(None)).await;
    for name in names {
        for path in [
            format!("/{name}"),
            format!("/api/{name}"),
            format!("/api/server/{name}"),
        ] {
            let response = harness
                .http
                .post(harness.url(&path))
                .bearer_auth(&token)
                .json(&json!({"type": "stop"}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 404, "{path}");
        }
    }
    let tools = Mcp::outside(&harness).await.tools().await;
    let tools = tools.as_array().unwrap();
    assert!(!tools.is_empty());
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(
            !(name.contains("server") && names.iter().any(|word| name.contains(word))),
            "{name}"
        );
    }

    let asked = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        stop_requests.requested(),
    );
    assert!(asked.await.is_err(), "something asked the server to stop");
    harness.rpc().await.ok("server.getConfig", json!({})).await;
}

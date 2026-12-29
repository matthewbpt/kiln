//! The app's server in tests: a real `kiln-server`, the one built beside `kiln`.

#![allow(dead_code)]

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use kiln_app::host::{HostStatus, SeparateServer, ServerControl};
use kiln_server::control;

/// `wait`, failing the test with `what` it waited for if it takes over a minute.
pub async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// Waits until the server's status is one that `accept` takes.
pub async fn status_where(
    host: &ServerControl,
    what: &str,
    accept: impl FnMut(&HostStatus) -> bool,
) -> HostStatus {
    let mut changes = host.watch();
    within(what, changes.wait_for(accept))
        .await
        .unwrap()
        .clone()
}

/// The server of `home` runs no provider, for a test that is about the server alone.
pub fn without_providers(home: &Path) {
    let off = serde_json::json!({"enabled": false});
    let settings = serde_json::json!({"providers": {
        "claudeAgent": off, "codex": off, "antigravity": off, "vibe": off,
    }});
    std::fs::write(home.join("settings.json"), settings.to_string()).unwrap();
}

/// How the app starts it, with this process's environment but a plain login shell. With
/// `stop_on_quit` it ends with the app, and with the test. `cargo test --workspace` builds the program; `cargo test -p kiln-app`
/// uses what is there.
pub fn server(stop_on_quit: bool) -> SeparateServer {
    let program = Path::new(env!("CARGO_BIN_EXE_kiln")).with_file_name("kiln-server");
    assert!(program.exists(), "run `cargo build -p kiln-server` first");
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    env.retain(|(name, _)| name != "SHELL");
    env.push(("SHELL".into(), "/bin/sh".into()));
    SeparateServer {
        program,
        build: kiln_build::Build::this().clone(),
        env: Some(env),
        stop_on_quit,
    }
}

/// Pauses the process with SIGSTOP, and returns once it has stopped: until then it can still
/// answer.
pub fn pause(pid: i32) {
    // SAFETY: a plain syscall, on a process the test started.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let stopped = || {
        let ps = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        ps.stdout.trim_ascii().starts_with(b"T")
    };
    let since = std::time::Instant::now();
    while !stopped() {
        assert!(since.elapsed() < Duration::from_secs(60), "it didn't stop");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Stops whatever server a home still has at the end of a test, passed or failed.
pub struct StopsServer<'a>(pub &'a Path);

impl Drop for StopsServer<'_> {
    fn drop(&mut self) {
        let home = self.0.to_path_buf();
        // Its own thread: the test's runtime is busy with this one.
        let stop = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let _ = control::request(&home, &control::Request::Stop { pid: None }).await;
                for _ in 0..400 {
                    if matches!(kiln_server::home_lock::in_use(&home), Ok(None)) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            });
        });
        let _ = stop.join();
    }
}

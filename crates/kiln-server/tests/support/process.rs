//! Real `kiln-server serve` processes.

use std::io::Read as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kiln_server::runtime_state::{self, RuntimeState};

pub const DEADLINE: Duration = Duration::from_secs(20);

/// Killed with the test, should it still run.
pub struct Server(pub Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn serve(home: &Path) -> Server {
    serve_with_umask(home, "022")
}

/// No provider: for what is about the server alone.
pub fn without_providers(home: &Path) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join("settings.json"),
        r#"{"providers": {"claudeAgent": {"enabled": false}, "codex": {"enabled": false},
            "antigravity": {"enabled": false}, "vibe": {"enabled": false}}}"#,
    )
    .unwrap();
}

pub fn serve_with_umask(home: &Path, umask: &str) -> Server {
    without_providers(home);
    Server(
        Command::new("/bin/sh")
            .args(["-c", r#"umask "$0" && exec "$@""#, umask])
            .arg(env!("CARGO_BIN_EXE_kiln-server"))
            .env("KILN_HOME", home)
            .env("HOME", home)
            .env("SHELL", "/bin/sh")
            .args(["serve", "--host", "127.0.0.1", "--port", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

impl Server {
    pub fn runs(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    /// Waits until this process says where it listens.
    pub fn listening(&mut self, home: &Path) -> RuntimeState {
        let started = Instant::now();
        loop {
            if let Some(state) = runtime_state::read(home)
                && state.pid == self.0.id()
                && state.port != 0
            {
                return state;
            }
            assert!(self.runs(), "it stopped");
            assert!(started.elapsed() < DEADLINE, "never listened");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the process to end.
    pub fn exit_status(&mut self) -> std::process::ExitStatus {
        let started = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(started.elapsed() < DEADLINE, "it did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for a refused start to end, and returns what it said.
    pub fn refusal(&mut self) -> String {
        assert!(!self.exit_status().success());
        let mut said = String::new();
        let mut stderr = self.0.stderr.take().unwrap();
        stderr.read_to_string(&mut said).unwrap();
        said
    }
}

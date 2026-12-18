//! A real T3 server (the installed `t3` CLI) in an isolated temp base dir, for capturing the wire
//! behaviour our server must match. Only the child this spawns is ever killed.

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;

use serde_json::Value;

use super::{Rpc, Ws};

pub fn t3_cli() -> Option<PathBuf> {
    let path = std::env::var_os("T3_CLI")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".t3/bin/t3")))?;
    path.exists().then_some(path)
}

pub struct Oracle {
    child: Child,
    base_dir: tempfile::TempDir,
    cli: PathBuf,
    pub port: u16,
    http: reqwest::Client,
}

impl Oracle {
    /// The `--base-dir`; the install's files are under `userdata/`.
    pub fn base_dir(&self) -> &std::path::Path {
        self.base_dir.path()
    }

    pub async fn start(cli: PathBuf) -> Self {
        Self::start_with_env(cli, &[], &[]).await
    }

    /// Like [`Self::start`], with variables set and removed for the server alone.
    pub async fn start_with_env(cli: PathBuf, set: &[(&str, &Path)], unset: &[&str]) -> Self {
        let base_dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut command = std::process::Command::new(&cli);
        command.envs(set.iter().copied());
        for variable in unset {
            command.env_remove(variable);
        }
        let child = command
            .args(["serve", "--base-dir"])
            .arg(base_dir.path())
            .args(["--port", &port.to_string(), "--no-browser"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning the reference t3 server");
        let oracle = Oracle {
            child,
            base_dir,
            cli,
            port,
            http: reqwest::Client::new(),
        };
        let url = format!("http://127.0.0.1:{port}/.well-known/t3/environment");
        for _ in 0..120 {
            if oracle
                .http
                .get(&url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return oracle;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("the reference server did not come up on port {port}");
    }

    fn pairing_code(&self) -> String {
        let output = std::process::Command::new(&self.cli)
            .args([
                "auth",
                "pairing",
                "create",
                "--json",
                "--label",
                "oracle",
                "--base-dir",
            ])
            .arg(self.base_dir.path())
            .output()
            .expect("minting a pairing code with the t3 CLI");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let body: Value = serde_json::from_slice(&output.stdout).expect("--json output");
        body["credential"].as_str().expect("credential").to_owned()
    }

    /// Pairs and opens the RPC socket the way mobile does.
    pub async fn rpc(&self) -> Rpc {
        let base = format!("http://127.0.0.1:{}", self.port);
        let form = serde_urlencoded::to_string([
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", self.pairing_code().as_str()),
            (
                "subject_token_type",
                "urn:t3:params:oauth:token-type:environment-bootstrap",
            ),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("client_label", "iPhone"),
            ("client_device_type", "mobile"),
            ("client_os", "iOS"),
        ])
        .unwrap();
        let response = self
            .http
            .post(format!("{base}/oauth/token"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let token = response.json::<Value>().await.unwrap()["access_token"]
            .as_str()
            .unwrap()
            .to_owned();
        let ticket = self
            .http
            .post(format!("{base}/api/auth/websocket-ticket/rpc"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["ticket"]
            .as_str()
            .unwrap()
            .to_owned();
        let url = format!(
            "ws://127.0.0.1:{}/ws?wsTicket={ticket}&clientSurface=mobile&clientDeviceType=phone&clientOs=iOS&orchestrationProtocol=2&clientCapabilities=settingsSecretReferences,httpUsageLimitSources",
            self.port
        );
        let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        Rpc::new(Ws {
            socket,
            timeout: super::TIMEOUT,
        })
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

//! Discovery (Kiln-only): Tailscale peers and SSH hosts, probed at the environment descriptor.
//! Fakes stand in for the `tailscale` CLI and the home folder; a real Kiln server and a fake T3
//! descriptor server answer on loopback.

mod support;

use std::sync::Arc;
use std::time::Duration;

use kiln_client::discovery::{DiscoveryOptions, Found, discover};
use support::TestServer;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Answers the descriptor as a T3 environment would, and 404 for everything else.
async fn fake_t3() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let (status, body) = if request.starts_with("GET /.well-known/t3/environment ") {
                    ("200 OK", r#"{"environmentId":"env-t3","label":"T3 box"}"#)
                } else {
                    ("404 Not Found", "{}")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

fn options(ports: Vec<u16>) -> DiscoveryOptions {
    DiscoveryOptions {
        ports,
        timeout: Duration::from_millis(800),
        tailscale: Arc::new(|| None),
        ssh_home: None,
        own_environment_id: None,
    }
}

#[tokio::test]
async fn tailscale_and_ssh_hosts_that_answer_are_listed_as_kiln_or_t3() {
    let kiln = TestServer::start().await;
    let t3 = fake_t3().await;
    let ports = vec![kiln.addr.port(), t3];

    // Tailscale names the loopback peer; both servers answer there.
    let mut tailnet = options(ports.clone());
    tailnet.tailscale = Arc::new(|| {
        Some(
            r#"{"Peer": {"k": {"HostName": "linux-box", "TailscaleIPs": ["127.0.0.1"], "Online": true},
                         "o": {"HostName": "gone", "TailscaleIPs": ["127.0.0.9"], "Online": false}}}"#
                .into(),
        )
    });
    let found = discover(&tailnet).await;
    let kiln_env: serde_json::Value =
        reqwest::get(format!("{}.well-known/t3/environment", kiln.base_url()))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
    let kiln_id = kiln_env["environmentId"].as_str().unwrap();
    let mut seen: Vec<_> = found
        .iter()
        .map(|m| (m.environment_id.as_str(), m.kiln, m.accepts_access_requests))
        .collect();
    seen.sort();
    let mut expected = vec![(kiln_id, true, false), ("env-t3", false, false)];
    expected.sort();
    assert_eq!(seen, expected);
    assert!(found.iter().all(|m| m.found
        == Found::Tailscale {
            node: "linux-box".into()
        }));
    let t3_row = found.iter().find(|m| m.environment_id == "env-t3").unwrap();
    assert_eq!(t3_row.label, "T3 box");
    assert_eq!(t3_row.url, format!("http://127.0.0.1:{t3}"));

    // An SSH alias finds the same machines; this one is left out.
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".ssh")).unwrap();
    std::fs::write(
        home.path().join(".ssh/config"),
        "Host devbox\n  HostName 127.0.0.1\n",
    )
    .unwrap();
    let mut ssh = options(ports);
    ssh.ssh_home = Some(home.path().to_path_buf());
    ssh.own_environment_id = Some(kiln_id.to_owned());
    let found = discover(&ssh).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].environment_id, "env-t3");
    assert_eq!(
        found[0].found,
        Found::SshConfig {
            alias: "devbox".into()
        }
    );
}

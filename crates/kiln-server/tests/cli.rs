//! `kiln-server auth pairing create` prints T3's pairing formats, and the code works against a
//! server on the same home.

mod support;

use std::process::Command;

use serde_json::Value;

fn pairing_create(home: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_kiln-server"))
        .env("KILN_HOME", home)
        .args(["auth", "pairing", "create"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn line<'a>(output: &'a str, prefix: &str) -> &'a str {
    output
        .lines()
        .find_map(|l| l.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} line in:\n{output}"))
}

#[test]
fn prints_pairing_url_app_link_and_token_for_an_explicit_base_url() {
    let home = tempfile::tempdir().unwrap();
    let out = pairing_create(home.path(), &["--base-url", "http://192.168.1.5:3774"]);
    let token = line(&out, "Token: ");
    assert_eq!(token.len(), 12);
    assert_eq!(
        line(&out, "Pairing URL: "),
        format!("http://192.168.1.5:3774/pair#token={token}")
    );
    assert_eq!(
        line(&out, "App link: "),
        format!(
            "t3code://pair?pairingUrl=http%3A%2F%2F192.168.1.5%3A3774%2Fpair%23token%3D{token}"
        )
    );
    assert!(line(&out, "Expires: ").ends_with('Z'));
    assert!(out.starts_with("Pairing with "));
    // A terminal QR code of the pairing URL.
    assert!(out.contains('█'));
}

#[test]
fn version_names_the_build() {
    let output = Command::new(env!("CARGO_BIN_EXE_kiln-server"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("kiln-server {}\n", kiln_build::Build::this())
    );
}

/// Which can take seconds; an app that starts asks its own server's version before it replaces an
/// older one.
#[test]
fn the_version_is_told_without_starting_the_users_shell() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let (shell, ran) = (home.path().join("sh"), home.path().join("ran"));
    let script = format!(
        "#!/bin/sh\ntouch '{}'\nexec /bin/sh \"$@\"\n",
        ran.display()
    );
    std::fs::write(&shell, script).unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let kiln = |arg| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kiln-server"));
        command.env("SHELL", &shell).env("KILN_HOME", home.path());
        command.arg(arg).output().unwrap();
        ran.exists()
    };
    assert!(!kiln("--version"));
    assert!(
        kiln("status"),
        "the shell of this test is the one that is used"
    );
}

#[tokio::test]
async fn a_cli_minted_code_pairs_with_the_running_server_it_finds() {
    let home = tempfile::tempdir().unwrap();
    let server = support::serve(home.path(), |_| {}).await;
    let port = server.local_addr().port();

    let home_path = home.path().to_path_buf();
    let out = tokio::task::spawn_blocking(move || pairing_create(&home_path, &[]))
        .await
        .unwrap();
    // The harness binds loopback, so the link points there.
    let url = line(&out, "Pairing URL: ");
    assert!(
        url.starts_with(&format!("http://127.0.0.1:{port}/pair#token=")),
        "{url}"
    );
    let token = line(&out, "Token: ").to_owned();

    let form = serde_urlencoded::to_string([
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:token-exchange",
        ),
        ("subject_token", token.as_str()),
        (
            "subject_token_type",
            "urn:t3:params:oauth:token-type:environment-bootstrap",
        ),
        (
            "requested_token_type",
            "urn:ietf:params:oauth:token-type:access_token",
        ),
    ])
    .unwrap();
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/oauth/token"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["token_type"], "Bearer");
}

fn kiln(home: &std::path::Path, args: &[&str]) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_kiln-server"))
        .env("KILN_HOME", home)
        .args(args)
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[tokio::test]
async fn environment_link_code_and_link_connect_two_homes() {
    let b_home = tempfile::tempdir().unwrap();
    let a_home = tempfile::tempdir().unwrap();
    let b = support::serve(b_home.path(), |_| {}).await;
    let url = format!("http://127.0.0.1:{}", b.local_addr().port());

    let b_path = b_home.path().to_path_buf();
    let (ok, out, err) = tokio::task::spawn_blocking(move || {
        kiln(
            &b_path,
            &[
                "environment",
                "link-code",
                "--access",
                "auto",
                "--base-url",
                "http://127.0.0.1:1",
            ],
        )
    })
    .await
    .unwrap();
    assert!(ok, "{err}");
    let code = out
        .lines()
        .next()
        .unwrap()
        .rsplit(": ")
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(code.len(), 12, "{out}");
    assert!(out.contains("at auto access"));

    let a_path = a_home.path().to_path_buf();
    let (url2, code2) = (url.clone(), code.clone());
    let (ok, out, err) = tokio::task::spawn_blocking(move || {
        kiln(
            &a_path,
            &[
                "environment",
                "link",
                &url2,
                "--pairing-code",
                &code2,
                "--access",
                "auto",
            ],
        )
    })
    .await
    .unwrap();
    assert!(ok, "{err}");
    assert!(out.starts_with("Linked to "), "{out}");
    assert!(out.contains("with auto access."));

    let a_path = a_home.path().to_path_buf();
    let (ok, out, _) = tokio::task::spawn_blocking(move || kiln(&a_path, &["environment", "list"]))
        .await
        .unwrap();
    assert!(ok);
    assert!(out.contains("Reachable") && out.contains(" auto "), "{out}");

    // The code was spent; linking with it again says why.
    let a_path = a_home.path().to_path_buf();
    let (ok, _, err) = tokio::task::spawn_blocking(move || {
        kiln(
            &a_path,
            &[
                "environment",
                "link",
                &url,
                "--pairing-code",
                &code,
                "--access",
                "auto",
            ],
        )
    })
    .await
    .unwrap();
    assert!(!ok);
    assert!(
        err.contains("That pairing code is unknown, expired, or already used."),
        "{err}"
    );
}

fn write_runtime(home: &std::path::Path, tailscale: Option<kiln_tailnet::Status>) {
    kiln_server::runtime_state::write(
        home,
        &kiln_server::runtime_state::RuntimeState {
            host: "127.0.0.1".into(),
            port: 3774,
            pid: std::process::id(),
            started_by_app: false,
            server_version: None,
            build: None,
            started_at: None,
            tailscale,
        },
    )
    .unwrap();
}

#[test]
fn pairing_links_use_the_tailnet_device_when_it_serves() {
    let home = tempfile::tempdir().unwrap();
    write_runtime(
        home.path(),
        Some(kiln_tailnet::Status::Running {
            dns_name: "kiln.tail1234.ts.net".into(),
            ips: vec!["100.100.100.100".parse().unwrap()],
        }),
    );
    let out = pairing_create(home.path(), &[]);
    let token = line(&out, "Token: ");
    assert_eq!(
        line(&out, "Pairing URL: "),
        format!("https://kiln.tail1234.ts.net/pair#token={token}")
    );
    assert!(!out.contains("points at loopback"), "{out}");

    // A device whose server has gone is no address to pair with.
    let mut state = kiln_server::runtime_state::read(home.path()).unwrap();
    state.pid = dead_pid();
    kiln_server::runtime_state::write(home.path(), &state).unwrap();
    let out = pairing_create(home.path(), &[]);
    assert!(line(&out, "Pairing URL: ").starts_with("http://"), "{out}");
}

/// The pid of a process that has exited.
fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

#[test]
fn status_shows_the_address_and_the_tailnet_device_or_its_sign_in_link() {
    let home = tempfile::tempdir().unwrap();
    let (ok, out, _) = kiln(home.path(), &["status"]);
    assert!(!ok);
    assert!(out.contains("not running"), "{out}");

    write_runtime(
        home.path(),
        Some(kiln_tailnet::Status::NeedsLogin {
            url: Some("https://login.tailscale.com/a/abc".into()),
        }),
    );
    let (ok, out, _) = kiln(home.path(), &["status"]);
    assert!(ok, "{out}");
    assert!(out.contains("Listening: 127.0.0.1:3774"), "{out}");
    assert!(
        out.contains("Tailscale: sign in at https://login.tailscale.com/a/abc"),
        "{out}"
    );

    write_runtime(
        home.path(),
        Some(kiln_tailnet::Status::Running {
            dns_name: "kiln.tail1234.ts.net".into(),
            ips: vec!["100.100.100.100".parse().unwrap()],
        }),
    );
    let (_, out, _) = kiln(home.path(), &["status"]);
    assert!(
        out.contains("Tailscale: https://kiln.tail1234.ts.net"),
        "{out}"
    );
}

#[test]
fn tailscale_in_a_build_without_it_is_refused_up_front() {
    if kiln_tailnet::AVAILABLE {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let (ok, _, err) = kiln(
        home.path(),
        &["serve", "--port", "0", "--host", "127.0.0.1", "--tailscale"],
    );
    assert!(!ok);
    assert!(
        err.contains("built without the `tailscale` feature"),
        "{err}"
    );
}

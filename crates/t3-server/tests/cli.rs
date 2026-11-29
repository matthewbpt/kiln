//! `t3r-server auth pairing create` prints T3's pairing formats, and the code works against a
//! server on the same home.

mod support;

use std::process::Command;

use serde_json::Value;

fn pairing_create(home: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_t3r-server"))
        .env("T3R_HOME", home)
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

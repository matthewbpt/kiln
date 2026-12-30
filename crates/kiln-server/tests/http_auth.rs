//! HTTP routes and auth: protocol gate, token exchange, tickets, sessions, persistence.

mod support;

use serde_json::{Value, json};
use support::{Harness, fixture};

async fn ws_upgrade_status(harness: &Harness, query: &str, bearer: Option<&str>) -> (u16, Value) {
    // A raw upgrade request: we want the HTTP answer, not a socket.
    let mut request = harness
        .http
        .get(harness.url(&format!("/ws{query}")))
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn ws_without_orchestration_protocol_2_is_426() {
    let harness = Harness::start().await;
    let expected = fixture("http/get-ws.426.orchestration-protocol-incompatible.json");
    for query in ["", "?orchestrationProtocol=1"] {
        let (status, body) = ws_upgrade_status(&harness, query, None).await;
        assert_eq!(status, 426);
        assert_eq!(body, expected);
    }
}

#[tokio::test]
async fn ws_rejects_missing_and_invalid_credentials() {
    let harness = Harness::start().await;
    let (status, body) = ws_upgrade_status(&harness, "?orchestrationProtocol=2", None).await;
    assert_eq!(status, 401);
    assert_eq!(body["_tag"], "EnvironmentAuthInvalidError");
    assert_eq!(body["reason"], "missing_credential");

    let (status, body) = ws_upgrade_status(
        &harness,
        "?orchestrationProtocol=2&wsTicket=nope.nope",
        None,
    )
    .await;
    assert_eq!(status, 401);
    assert_eq!(body["reason"], "invalid_credential");
    assert_eq!(body["code"], "auth_invalid");
    assert_eq!(body["traceId"].as_str().unwrap().len(), 32);
}

#[tokio::test]
async fn ws_accepts_a_bearer_header_but_not_a_media_ticket() {
    let harness = Harness::start().await;
    let token = harness.exchange(&harness.pair(None)).await;
    let (status, _) = ws_upgrade_status(&harness, "?orchestrationProtocol=2", Some(&token)).await;
    assert_eq!(status, 101);

    let media: Value = harness
        .http
        .post(harness.url("/api/auth/websocket-ticket/media"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let query = format!(
        "?orchestrationProtocol=2&wsTicket={}",
        media["ticket"].as_str().unwrap()
    );
    let (status, _) = ws_upgrade_status(&harness, &query, None).await;
    assert_eq!(status, 401);

    // Legacy tickets (bare path) are valid for any use.
    let legacy: Value = harness
        .http
        .post(harness.url("/api/auth/websocket-ticket"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let query = format!(
        "?orchestrationProtocol=2&wsTicket={}",
        legacy["ticket"].as_str().unwrap()
    );
    assert_eq!(ws_upgrade_status(&harness, &query, None).await.0, 101);
}

#[tokio::test]
async fn token_exchange_issues_a_30_day_bearer_token_once() {
    let harness = Harness::start().await;
    let code = harness.pair(None);
    let response = harness.exchange_raw(&code).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["pragma"], "no-cache");
    let body: Value = response.json().await.unwrap();
    let expected = fixture("http/post-oauth-token.200.bearer.json");
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["issued_token_type"], expected["issued_token_type"]);
    assert_eq!(body["scope"], expected["scope"]);
    let expires_in = body["expires_in"].as_u64().unwrap();
    assert!(
        (2_591_990..=2_592_000).contains(&expires_in),
        "{expires_in}"
    );

    // One-time: the second exchange fails.
    let again = harness.exchange_raw(&code).await;
    assert_eq!(again.status(), 401);
    let error: Value = again.json().await.unwrap();
    assert_eq!(error["reason"], "invalid_credential");
}

#[tokio::test]
async fn pairing_codes_are_case_and_grouping_insensitive() {
    let harness = Harness::start().await;
    let code = harness.pair(None);
    let typed = format!(
        "{}-{}-{}",
        code[..4].to_lowercase(),
        &code[4..8],
        &code[8..]
    );
    assert_eq!(harness.exchange_raw(&typed).await.status(), 200);
}

#[tokio::test]
async fn requested_scopes_narrow_the_grant_and_bad_ones_do_not_spend_the_code() {
    let harness = Harness::start().await;
    let code = harness.pair(None);
    let exchange = |scope: &'static str| {
        let form = serde_urlencoded::to_string([
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", code.as_str()),
            (
                "subject_token_type",
                "urn:t3:params:oauth:token-type:environment-bootstrap",
            ),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("scope", scope),
        ])
        .unwrap();
        harness
            .http
            .post(harness.url("/oauth/token"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
    };
    let rejected = exchange("bogus:scope").await.unwrap();
    assert_eq!(rejected.status(), 400);
    let error: Value = rejected.json().await.unwrap();
    assert_eq!(error["_tag"], "EnvironmentRequestInvalidError");
    assert_eq!(error["reason"], "invalid_scope");

    let granted: Value = exchange("orchestration:read bogus:scope")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(granted["scope"], "orchestration:read");
}

#[tokio::test]
async fn malformed_token_requests_are_400() {
    let harness = Harness::start().await;
    let response = harness
        .http
        .post(harness.url("/oauth/token"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("grant_type=password")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["_tag"], "EnvironmentHttpBadRequestError");
}

#[tokio::test]
async fn auth_session_reports_the_callers_grant() {
    let harness = Harness::start().await;
    let anonymous: Value = harness
        .http
        .get(harness.url("/api/auth/session"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(anonymous["authenticated"], false);
    assert_eq!(
        anonymous["auth"]["bootstrapMethods"],
        json!(["one-time-token"])
    );
    assert_eq!(
        anonymous["auth"]["sessionMethods"],
        json!(["bearer-access-token"])
    );
    assert_eq!(anonymous["auth"]["policy"], "loopback-browser");

    let token = harness.exchange(&harness.pair(None)).await;
    let authenticated: Value = harness
        .http
        .get(harness.url("/api/auth/session"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let expected = fixture("http/get-api-auth-session.200.authenticated.json");
    assert_eq!(authenticated["authenticated"], true);
    assert_eq!(authenticated["scopes"], expected["scopes"]);
    assert_eq!(authenticated["permissions"], expected["permissions"]);
    assert_eq!(authenticated["sessionMethod"], "bearer-access-token");
    assert!(authenticated["sessionId"].is_string());
    assert!(authenticated["expiresAt"].as_str().unwrap().ends_with('Z'));
}

#[tokio::test]
async fn a_session_with_access_write_can_mint_pairing_codes() {
    let harness = Harness::start().await;
    let token = harness.exchange(&harness.pair(None)).await;
    let minted: Value = harness
        .http
        .post(harness.url("/api/auth/pairing-token"))
        .bearer_auth(&token)
        .json(&json!({"label": "iPad", "scopes": ["orchestration:read"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(minted["label"], "iPad");
    let code = minted["credential"].as_str().unwrap();
    assert_eq!(code.len(), 12);
    let body: Value = harness.exchange_raw(code).await.json().await.unwrap();
    assert_eq!(body["scope"], "orchestration:read");

    // That narrower session cannot mint, and says which permission it lacks.
    let narrow = body["access_token"].as_str().unwrap();
    let denied = harness
        .http
        .post(harness.url("/api/auth/pairing-token"))
        .bearer_auth(narrow)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let error: Value = denied.json().await.unwrap();
    assert_eq!(error["_tag"], "EnvironmentScopeRequiredError");
    assert_eq!(error["requiredPermission"], "access:write");
}

#[tokio::test]
async fn tokens_and_environment_id_survive_a_restart() {
    let harness = Harness::start().await;
    let token = harness.exchange(&harness.pair(None)).await;
    let before: Value = harness
        .http
        .get(harness.url("/.well-known/t3/environment"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let http = harness.http.clone();
    let home = harness.stop().await;
    let restarted = support::serve(home.path(), |_| {}).await;
    let base = format!("http://{}", restarted.local_addr());
    let after: Value = http
        .get(format!("{base}/.well-known/t3/environment"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after["environmentId"], before["environmentId"]);
    let ticket = http
        .post(format!("{base}/api/auth/websocket-ticket/rpc"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(ticket.status(), 200);
}

#[tokio::test]
async fn browser_preflights_get_upstreams_wildcard_cors() {
    let harness = Harness::start().await;
    let response = harness
        .http
        .request(reqwest::Method::OPTIONS, harness.url("/oauth/token"))
        .header("origin", "https://app.example")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "dpop,content-type")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let headers = response.headers();
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert_eq!(headers["access-control-max-age"], "600");
    let allowed = headers["access-control-allow-headers"].to_str().unwrap();
    assert!(allowed.contains("dpop") && allowed.contains("x-t3-orchestration-protocol"));
}

/// T3's clients parse it, and compare it with their own.
#[tokio::test]
async fn t3_clients_see_a_plain_version() {
    let harness = Harness::start().await;
    let url = harness.url("/.well-known/t3/environment");
    let descriptor = harness.http.get(url).send().await.unwrap();
    let descriptor: Value = descriptor.json().await.unwrap();
    let version = descriptor["serverVersion"].as_str().unwrap();
    let parsed = semver::Version::parse(version).unwrap();
    assert!(
        parsed.pre.is_empty() && parsed.build.is_empty(),
        "{version}"
    );
}

#[tokio::test]
async fn the_environment_descriptor_advertises_pull_request_watches_and_checks() {
    let harness = Harness::start().await;
    let descriptor: Value = harness
        .http
        .get(harness.url("/.well-known/t3/environment"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        descriptor["capabilities"]["threadPullRequestWatch"], true,
        "T3 clients offer Watch / Stop watching only with this capability"
    );
    assert_eq!(descriptor["capabilities"]["pullRequestChecks"], true);
    assert!(
        descriptor["capabilities"].get("pullRequests").is_none(),
        "T3 mobile offers its pull request browser with this capability"
    );
}

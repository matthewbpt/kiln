//! MCP OAuth over real HTTP. Literal expectations were captured from `t3 serve` 0.1.13
//! (`/oauth/mcp/*` and `/.well-known/*`), so the wire matches what Claude Code, Codex and a
//! linking T3 environment send and parse.

mod support;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use kiln_protocol::peer::{McpClientAccess, PairingPurpose};
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::Harness;

const REDIRECT: &str = "http://127.0.0.1/t3code-peer-link";
const CHALLENGE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Oauth {
    h: Harness,
}

impl Oauth {
    async fn start() -> Oauth {
        Oauth {
            h: Harness::start().await,
        }
    }

    fn origin(&self) -> String {
        self.h.base.clone()
    }

    async fn register(&self, body: Value) -> reqwest::Response {
        self.h
            .http
            .post(self.h.url("/oauth/mcp/register"))
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn client_id(&self, peer: bool) -> String {
        let mut body = json!({"client_name": "T3 Code · probe", "redirect_uris": [REDIRECT]});
        if peer {
            body["software_id"] = json!("t3code-peer-link");
        }
        let registered: Value = self.register(body).await.json().await.unwrap();
        registered["client_id"].as_str().unwrap().to_owned()
    }

    fn authorization(&self, client_id: &str, challenge: &str) -> Value {
        json!({
            "response_type": "code", "client_id": client_id, "redirect_uri": REDIRECT,
            "code_challenge": challenge, "code_challenge_method": "S256", "state": "st4te",
            "resource": format!("{}/mcp", self.origin()),
        })
    }

    async fn decide(&self, authorization: Value, decision: Value) -> reqwest::Response {
        self.h
            .http
            .post(self.h.url("/oauth/mcp/decision"))
            .json(&json!({"authorization": authorization, "decision": decision}))
            .send()
            .await
            .unwrap()
    }

    async fn token(&self, form: &[(&str, &str)]) -> reqwest::Response {
        self.h
            .http
            .post(self.h.url("/oauth/mcp/token"))
            .form(form)
            .send()
            .await
            .unwrap()
    }

    /// The whole flow: register, approve with a pairing code, exchange. Returns the access token.
    async fn sign_in(&self, peer: bool, access: &str, code: &str) -> String {
        let client_id = self.client_id(peer).await;
        let verifier = "v".repeat(43);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let decided: Value = self
            .decide(
                self.authorization(&client_id, &challenge),
                json!({"_tag": "pairing-code", "access": access, "code": code}),
            )
            .await
            .json()
            .await
            .unwrap();
        let redirect = url::Url::parse(decided["redirectTo"].as_str().unwrap()).unwrap();
        let param = |name: &str| {
            redirect
                .query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        assert_eq!(param("state").as_deref(), Some("st4te"));
        let resource = format!("{}/mcp", self.origin());
        let token: Value = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("code", &param("code").unwrap()),
                ("redirect_uri", REDIRECT),
                ("client_id", &client_id),
                ("code_verifier", &verifier),
                ("resource", &resource),
            ])
            .await
            .json()
            .await
            .unwrap();
        token["access_token"].as_str().unwrap().to_owned()
    }
}

async fn text(response: reqwest::Response) -> (u16, String) {
    (response.status().as_u16(), response.text().await.unwrap())
}

#[tokio::test]
async fn discovery_metadata_names_this_origin() {
    let o = Oauth::start().await;
    let origin = o.origin();
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let (status, body) = text(o.h.http.get(o.h.url(path)).send().await.unwrap()).await;
        assert_eq!(status, 200);
        assert_eq!(
            body,
            format!(
                r#"{{"resource":"{origin}/mcp","authorization_servers":["{origin}"],"scopes_supported":["orchestration:read","orchestration:operate"],"bearer_methods_supported":["header"],"resource_name":"T3 Code"}}"#
            )
        );
    }
    let (_, body) = text(
        o.h.http
            .get(o.h.url("/.well-known/oauth-authorization-server"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        body,
        format!(
            r#"{{"issuer":"{origin}","authorization_endpoint":"{origin}/oauth/mcp/authorize","token_endpoint":"{origin}/oauth/mcp/token","registration_endpoint":"{origin}/oauth/mcp/register","revocation_endpoint":"{origin}/oauth/mcp/revoke","response_types_supported":["code"],"grant_types_supported":["authorization_code"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["none"],"scopes_supported":["orchestration:read","orchestration:operate"],"authorization_response_iss_parameter_supported":true}}"#
        )
    );
}

#[tokio::test]
async fn registration_is_stateless_and_signed() {
    let o = Oauth::start().await;
    let response = o
        .register(
            json!({"client_name": "T3 Code · probe", "redirect_uris": [REDIRECT],
                         "software_id": "t3code-peer-link"}),
        )
        .await;
    assert_eq!(response.status(), 201);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body: Value = response.json().await.unwrap();
    // The payload of a peer link's client id, as upstream encodes it.
    let client_id = body["client_id"].as_str().unwrap();
    let (payload, signature) = client_id.split_once('.').unwrap();
    assert_eq!(
        payload,
        "eyJ2IjoxLCJuIjoiVDMgQ29kZSDCtyBwcm9iZSIsInIiOlsiaHR0cDovLzEyNy4wLjAuMS90M2NvZGUtcGVlci1saW5rIl0sInAiOjF9"
    );
    assert_eq!(signature.len(), 43);
    assert_eq!(body["client_name"], "T3 Code · probe");
    assert_eq!(body["redirect_uris"], json!([REDIRECT]));
    assert_eq!(body["grant_types"], json!(["authorization_code"]));
    assert_eq!(body["response_types"], json!(["code"]));
    assert_eq!(body["token_endpoint_auth_method"], "none");

    // An ordinary client gets the default name and no `p` marker.
    let plain: Value = o
        .register(json!({"redirect_uris": ["http://localhost:8123/cb"]}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        plain["client_id"]
            .as_str()
            .unwrap()
            .split('.')
            .next()
            .unwrap(),
        "eyJ2IjoxLCJuIjoiTUNQIGNsaWVudCIsInIiOlsiaHR0cDovL2xvY2FsaG9zdDo4MTIzL2NiIl19"
    );
    assert_eq!(plain["client_name"], "MCP client");
}

#[tokio::test]
async fn registration_errors_match_the_real_server() {
    let o = Oauth::start().await;
    let post = |body: &'static str| {
        let (h, url) = (o.h.http.clone(), o.h.url("/oauth/mcp/register"));
        async move {
            text(
                h.post(url)
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .unwrap(),
            )
            .await
        }
    };
    assert_eq!(
        post(r#"{"client_name":"x"}"#).await,
        (400, r#"{"error":"invalid_redirect_uri","error_description":"Register between 1 and 10 redirect URIs."}"#.into())
    );
    assert_eq!(
        post(r#"{"redirect_uris":["ftp://x"]}"#).await,
        (400, r#"{"error":"invalid_redirect_uri","error_description":"Redirect URIs must be https, or http on localhost, 127.0.0.1 or [::1]."}"#.into())
    );
    assert_eq!(
        post(r#"{"redirect_uris":"x"}"#).await,
        (400, r#"{"error":"invalid_client_metadata","error_description":"Invalid client metadata: Expected array\n  at [\"redirect_uris\"]"}"#.into())
    );
    assert_eq!(
        post("").await,
        (400, r#"{"error":"invalid_client_metadata","error_description":"Invalid client metadata: Expected a valid JSON string"}"#.into())
    );
}

#[tokio::test]
async fn a_peer_link_cannot_register_while_linked_environments_is_off() {
    let home = tempfile::tempdir().unwrap();
    let mut options = support::options(home.path());
    options.linked_environments = false;
    let app = kiln_server::App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let url = format!("http://{}/oauth/mcp/register", server.local_addr());
    let http = reqwest::Client::new();
    let (status, body) = text(
        http.post(&url)
            .json(&json!({"redirect_uris": [REDIRECT], "software_id": "t3code-peer-link"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 400);
    assert!(body.contains(r#""error":"invalid_client_metadata""#));
    assert!(
        body.contains("Linked environments is off on that machine."),
        "{body}"
    );
    // An ordinary client is unaffected.
    assert_eq!(
        http.post(&url)
            .json(&json!({"redirect_uris": [REDIRECT]}))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
}

#[tokio::test]
async fn decisions_report_problems_as_upstream_does() {
    let o = Oauth::start().await;
    let client = o.client_id(true).await;
    let auth = o.authorization(&client, CHALLENGE);
    let origin = o.origin();

    let (status, body) = text(
        o.decide(
            auth.clone(),
            json!({"_tag": "pairing-code", "access": "auto", "code": "NOPE"}),
        )
        .await,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        body,
        r#"{"_tag":"AuthMcpApprovalError","message":"That pairing code is unknown, expired, or already used."}"#
    );

    let (status, body) = text(
        o.decide(
            json!({"client_id": "bogus", "redirect_uri": REDIRECT}),
            json!({"_tag": "deny"}),
        )
        .await,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        body,
        r#"{"_tag":"AuthMcpApprovalError","message":"This sign-in link names an unknown app. Start the sign-in again from it."}"#
    );

    let (_, body) = text(
        o.decide(
            json!({"client_id": client, "redirect_uri": "http://evil/x"}),
            json!({"_tag": "deny"}),
        )
        .await,
    )
    .await;
    assert_eq!(
        body,
        r#"{"_tag":"AuthMcpApprovalError","message":"This sign-in link sends you to an address the app did not register."}"#
    );

    // Problems with a verified redirect go back through it.
    let (status, body) = text(
        o.decide(
            json!({"response_type": "code", "client_id": client, "redirect_uri": REDIRECT, "state": "s"}),
            json!({"_tag": "deny"}),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        format!(
            r#"{{"redirectTo":"{REDIRECT}?error=invalid_request&error_description=PKCE+with+code_challenge_method%3DS256+is+required.&state=s&iss=http%3A%2F%2F{}"}}"#,
            origin.trim_start_matches("http://").replace(':', "%3A")
        )
    );
    let mut wrong_resource = auth.clone();
    wrong_resource["resource"] = json!("http://other/mcp");
    let (_, body) = text(o.decide(wrong_resource, json!({"_tag": "deny"})).await).await;
    assert!(
        body.contains("error=invalid_target&error_description=This+server+only+issues+tokens+for+"),
        "{body}"
    );

    let (status, body) = text(o.decide(auth, json!({"_tag": "deny"})).await).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("?error=access_denied&state=st4te&iss="),
        "{body}"
    );

    let malformed =
        o.h.http
            .post(o.h.url("/oauth/mcp/decision"))
            .json(&json!({"x": 1}))
            .send()
            .await
            .unwrap();
    assert_eq!(malformed.status(), 400);
    assert_eq!(malformed.text().await.unwrap(), "");
}

#[tokio::test]
async fn token_errors_match_the_real_server() {
    let o = Oauth::start().await;
    let client = o.client_id(false).await;
    let error = |error: &str, description: &str| {
        (
            400,
            format!(r#"{{"error":"{error}","error_description":"{description}"}}"#),
        )
    };
    assert_eq!(
        text(o.token(&[("grant_type", "password")]).await).await,
        error(
            "unsupported_grant_type",
            "Only authorization_code is supported."
        )
    );
    assert_eq!(
        text(o.token(&[("grant_type", "authorization_code")]).await).await,
        error(
            "invalid_request",
            "code, redirect_uri, client_id and code_verifier are required."
        )
    );
    assert_eq!(
        text(
            o.token(&[
                ("grant_type", "authorization_code"),
                ("code", "x"),
                ("redirect_uri", REDIRECT),
                ("client_id", "bogus"),
                ("code_verifier", "y"),
            ])
            .await
        )
        .await,
        error("invalid_client", "The client is unknown.")
    );
    let verifier = "y".repeat(44);
    let response = o
        .token(&[
            ("grant_type", "authorization_code"),
            ("code", "x"),
            ("redirect_uri", REDIRECT),
            ("client_id", &client),
            ("code_verifier", &verifier),
        ])
        .await;
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["pragma"], "no-cache");
    assert_eq!(
        text(response).await,
        error(
            "invalid_grant",
            "The authorization code is invalid or expired."
        )
    );
    // Only form bodies.
    let json_body =
        o.h.http
            .post(o.h.url("/oauth/mcp/token"))
            .json(&json!({"grant_type": "authorization_code"}))
            .send()
            .await
            .unwrap();
    assert_eq!(
        text(json_body).await,
        (415, "Unsupported content-type: application/json".into())
    );
}

#[tokio::test]
async fn a_pairing_code_signs_in_a_session_that_works_on_mcp_only_and_can_be_revoked() {
    let o = Oauth::start().await;
    let code = o.h.pair(None);
    let access_token = o.sign_in(true, "auto", &code).await;

    // `/mcp` accepts it, and says when the link's session now ends.
    let mcp = |token: &str, body: Value, session: Option<&str>| {
        let mut request =
            o.h.http
                .post(o.h.url("/mcp"))
                .bearer_auth(token)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .json(&body);
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        request.send()
    };
    let init = mcp(
        &access_token,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
        None,
    )
    .await
    .unwrap();
    assert_eq!(init.status(), 200);
    let expires = init.headers()["t3-link-expires-at"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(expires.ends_with('Z') && expires.len() == 24, "{expires}");

    // It is not an environment session.
    let session =
        o.h.http
            .get(o.h.url("/api/auth/session"))
            .bearer_auth(&access_token)
            .send()
            .await
            .unwrap();
    let state: Value = session.json().await.unwrap();
    assert_eq!(state["authenticated"], false);

    // Revoking ends it, and revoking again is still a 200.
    for _ in 0..2 {
        let revoked =
            o.h.http
                .post(o.h.url("/oauth/mcp/revoke"))
                .form(&[("token", access_token.as_str())])
                .send()
                .await
                .unwrap();
        assert_eq!(revoked.status(), 200);
    }
    let after = mcp(
        &access_token,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        None,
    )
    .await
    .unwrap();
    assert_eq!(after.status(), 401);
    assert!(
        after.headers()["www-authenticate"]
            .to_str()
            .unwrap()
            .contains("error=\"invalid_token\"")
    );
}

#[tokio::test]
async fn an_authorization_code_is_single_use_and_needs_its_verifier() {
    let o = Oauth::start().await;
    let client = o.client_id(false).await;
    let verifier = "v".repeat(43);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let resource = format!("{}/mcp", o.origin());
    let mut codes = Vec::new();
    for _ in 0..2 {
        let decided: Value = o
            .decide(
                o.authorization(&client, &challenge),
                json!({"_tag": "pairing-code", "access": "read-only", "code": o.h.pair(None)}),
            )
            .await
            .json()
            .await
            .unwrap();
        let url = url::Url::parse(decided["redirectTo"].as_str().unwrap()).unwrap();
        codes.push(
            url.query_pairs()
                .find(|(k, _)| k == "code")
                .unwrap()
                .1
                .into_owned(),
        );
    }
    let exchange = |code: &str, verifier: &str| {
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT),
            ("client_id", client.as_str()),
            ("code_verifier", verifier),
            ("resource", resource.as_str()),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        let (h, url) = (o.h.http.clone(), o.h.url("/oauth/mcp/token"));
        async move { h.post(url).form(&form).send().await.unwrap() }
    };
    // A wrong verifier spends the code.
    assert_eq!(exchange(&codes[0], &"w".repeat(43)).await.status(), 400);
    assert_eq!(exchange(&codes[0], &verifier).await.status(), 400);
    // The right one works once.
    let good = exchange(&codes[1], &verifier).await;
    assert_eq!(good.status(), 200);
    let body: Value = good.json().await.unwrap();
    assert_eq!(body["token_type"], "Bearer");
    assert_eq!(body["scope"], "orchestration:read");
    assert_eq!(body["expires_in"].as_u64().unwrap() / 86_400, 29);
    assert_eq!(exchange(&codes[1], &verifier).await.status(), 400);
}

#[tokio::test]
async fn linking_takes_a_plain_or_link_code_but_never_an_app_approval_code() {
    let o = Oauth::start().await;
    let client = o.client_id(true).await;
    let auth = o.authorization(&client, CHALLENGE);
    let approval = issue_pairing_credential(
        o.h.home.path(),
        PairingOptions {
            access: Some(McpClientAccess::Auto),
            ..PairingOptions::default()
        },
    )
    .unwrap()
    .credential;
    assert!(approval.starts_with("AUTO-"));
    let (status, body) = text(
        o.decide(
            auth.clone(),
            json!({"_tag": "pairing-code", "access": "auto", "code": approval}),
        )
        .await,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        body,
        r#"{"_tag":"AuthMcpApprovalError","message":"Linking needs a plain pairing code, not an app approval code."}"#
    );

    // A code minted for linking at `auto` links at `auto` only.
    let link_code = issue_pairing_credential(
        o.h.home.path(),
        PairingOptions {
            access: Some(McpClientAccess::Auto),
            purpose: Some(PairingPurpose::PeerLink),
            ..PairingOptions::default()
        },
    )
    .unwrap()
    .credential;
    let (status, _) = text(
        o.decide(
            auth.clone(),
            json!({"_tag": "pairing-code", "access": "full-access", "code": link_code}),
        )
        .await,
    )
    .await;
    assert_eq!(
        status, 400,
        "another level is refused, and the code is kept"
    );
    let (status, body) = text(
        o.decide(
            auth,
            json!({"_tag": "pairing-code", "access": "auto", "code": link_code}),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test]
async fn the_authorize_endpoint_hands_over_to_the_approval_page() {
    let o = Oauth::start().await;
    let client = o.client_id(false).await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let query = format!(
        "response_type=code&client_id={client}&redirect_uri={REDIRECT}&code_challenge={CHALLENGE}&code_challenge_method=S256&state=s&resource={}/mcp",
        o.origin()
    );
    let response = http
        .get(o.h.url(&format!("/oauth/mcp/authorize?{query}")))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 302);
    assert_eq!(
        response.headers()["location"],
        format!("/connect-agent?{query}")
    );
    let page = http.get(o.h.url("/connect-agent")).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.text().await.unwrap().contains("Connect an agent"));
    // An unknown app is reported on a page; a problem with a verified redirect goes back to it.
    let unknown = http
        .get(o.h.url("/oauth/mcp/authorize?client_id=bogus"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 400);
    assert_eq!(
        unknown.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    let pkce = http
        .get(o.h.url(&format!(
            "/oauth/mcp/authorize?response_type=code&client_id={client}&redirect_uri={REDIRECT}&state=s"
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(pkce.status(), 302);
    assert!(
        pkce.headers()["location"]
            .to_str()
            .unwrap()
            .starts_with(&format!(
                "{REDIRECT}?error=invalid_request&error_description=PKCE+with"
            ))
    );
}

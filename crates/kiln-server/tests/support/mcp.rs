//! A minimal MCP client over HTTP, as an agent's provider session would use it.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Harness;

pub struct Mcp {
    http: reqwest::Client,
    endpoint: String,
    authorization: String,
    session: String,
    next: u64,
}

impl Mcp {
    /// Signs an outside MCP client in over OAuth, as Claude Code does.
    pub async fn outside(harness: &Harness) -> Mcp {
        const REDIRECT: &str = "http://127.0.0.1/callback";
        let post = |path: &str| harness.http.post(harness.url(path));
        let registered: Value = post("/oauth/mcp/register")
            .json(&json!({"client_name": "outsider", "redirect_uris": [REDIRECT]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let verifier = "v".repeat(43);
        let resource = format!("{}/mcp", harness.base);
        let decided: Value = post("/oauth/mcp/decision")
            .json(&json!({
                "authorization": {
                    "response_type": "code", "client_id": registered["client_id"],
                    "redirect_uri": REDIRECT, "state": "s", "resource": resource,
                    "code_challenge": URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
                    "code_challenge_method": "S256",
                },
                "decision": {"_tag": "pairing-code", "access": "full-access",
                             "code": harness.pair(None)},
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let redirect = url::Url::parse(decided["redirectTo"].as_str().unwrap()).unwrap();
        let (_, code) = redirect.query_pairs().find(|(k, _)| k == "code").unwrap();
        let token: Value = post("/oauth/mcp/token")
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code.as_ref()),
                ("redirect_uri", REDIRECT),
                ("client_id", registered["client_id"].as_str().unwrap()),
                ("code_verifier", verifier.as_str()),
                ("resource", resource.as_str()),
            ])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let bearer = format!("Bearer {}", token["access_token"].as_str().unwrap());
        Mcp::connect(&resource, &bearer).await
    }

    pub async fn connect(endpoint: &str, authorization: &str) -> Mcp {
        let http = reqwest::Client::new();
        let response = http
            .post(endpoint)
            .header("authorization", authorization)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(
                &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "agent", "version": "1"}}}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let session = response.headers()["mcp-session-id"]
            .to_str()
            .unwrap()
            .to_owned();
        Mcp {
            http,
            endpoint: endpoint.to_owned(),
            authorization: authorization.to_owned(),
            session,
            next: 2,
        }
    }

    /// A tool call: the structured result, or the failure text.
    pub async fn tool(&mut self, name: &str, arguments: Value) -> Result<Value, Value> {
        self.next += 1;
        let response: Value = self
            .http
            .post(&self.endpoint)
            .header("authorization", &self.authorization)
            .header("mcp-session-id", &self.session)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(
                &json!({"jsonrpc": "2.0", "id": self.next, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let result = &response["result"];
        if result["isError"] == true {
            Err(serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap())
        } else {
            Ok(result["structuredContent"].clone())
        }
    }

    /// Every tool the agent is offered (`tools/list`).
    pub async fn tools(&mut self) -> Value {
        self.next += 1;
        let response: Value = self
            .http
            .post(&self.endpoint)
            .header("authorization", &self.authorization)
            .header("mcp-session-id", &self.session)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": self.next, "method": "tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        response["result"]["tools"].clone()
    }
}

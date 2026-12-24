//! A minimal MCP client over HTTP, as an agent's provider session would use it.

use serde_json::{Value, json};

pub struct Mcp {
    http: reqwest::Client,
    endpoint: String,
    authorization: String,
    session: String,
    next: u64,
}

impl Mcp {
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

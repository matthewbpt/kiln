//! A local Bot API. Script replies by method, inject update batches, and observe requests.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, extract::{Path, State}, routing::post};
use serde_json::{Value, json};

pub const TOKEN: &str = "123456:fake-kiln-token";

#[derive(Clone, Debug)]
pub struct Call {
    pub method: String,
    pub payload: Value,
}

#[derive(Default)]
struct Script {
    calls: Vec<Call>,
    replies: HashMap<String, VecDeque<Value>>,
    topics: bool,
}

pub struct FakeTelegram {
    pub base: String,
    script: Arc<Mutex<Script>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeTelegram {
    pub async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let script = Arc::new(Mutex::new(Script::default()));
        let router = Router::new()
            .route("/{bot}/{method}", post(request))
            .with_state(script.clone());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { base, script, task }
    }

    pub fn reply(&self, method: &str, envelope: Value) {
        self.script.lock().unwrap().replies.entry(method.into()).or_default().push_back(envelope);
    }

    pub fn updates(&self, updates: Vec<Value>) {
        self.reply("getUpdates", json!({"ok": true, "result": updates}));
    }

    pub fn calls(&self, method: &str) -> Vec<Call> {
        self.script.lock().unwrap().calls.iter().filter(|call| call.method == method).cloned().collect()
    }

    pub async fn wait_for(&self, method: &str, predicate: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(super::TIMEOUT, async {
            loop {
                if let Some(call) = self.calls(method).into_iter().find(|call| predicate(&call.payload)) {
                    return call.payload;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap_or_else(|_| panic!("No matching {method} call"))
    }
}

impl Drop for FakeTelegram {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn request(
    Path((bot, method)): Path<(String, String)>,
    State(script): State<Arc<Mutex<Script>>>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    if method == "getUpdates" {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let mut script = script.lock().unwrap();
    script.calls.push(Call { method: method.clone(), payload: payload.clone() });
    if let Some(reply) = script.replies.get_mut(&method).and_then(VecDeque::pop_front) {
        return Json(reply);
    }
    if bot != format!("bot{TOKEN}") {
        // Deliberately echo the request path to exercise redaction.
        return Json(json!({"ok": false, "error_code": 401, "description": bot}));
    }
    let result = match method.as_str() {
        "getMe" => json!({
            "id": 123456, "first_name": "Kiln Test", "username": "kiln_test_bot",
            "is_bot": true, "has_topics_enabled": script.topics,
        }),
        "setMySettings" => {
            script.topics = payload["has_topics_enabled"] == true;
            json!(true)
        }
        "getUpdates" => json!([]),
        "sendMessage" => json!({"message_id": 1, "message_thread_id": payload["message_thread_id"]}),
        _ => return Json(json!({"ok": false, "error_code": 404})),
    };
    Json(json!({"ok": true, "result": result}))
}

pub fn message(update: i64, user: i64, chat_type: &str, text: &str) -> Value {
    json!({
        "update_id": update,
        "message": {
            "message_id": update, "from": {"id": user, "is_bot": false},
            "chat": {"id": user, "type": chat_type}, "text": text,
        }
    })
}

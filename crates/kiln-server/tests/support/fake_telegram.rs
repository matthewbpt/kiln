//! A local Bot API for Telegram tests.
//!
//! It behaves like Telegram where tests depend on it: updates pushed with [`FakeTelegram::push`]
//! are served until `getUpdates` confirms them with a higher offset. Every request is recorded.
//! Any method, including ones this file does not know, can be answered with [`FakeTelegram::reply`]
//! (once) or [`FakeTelegram::fail`] (until [`FakeTelegram::recover`]).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use serde_json::{Value, json};

/// The first bot: id 123456, `@kiln_test_bot`. Scripted updates go to it.
pub const TOKEN: &str = "123456:fake-kiln-token";
/// A second bot, for changing the token to another bot's.
pub const OTHER_TOKEN: &str = "654321:other-kiln-token";

/// The id of the first topic the fake makes; the others follow.
pub const FIRST_TOPIC: i64 = 500;

#[derive(Clone, Debug)]
pub struct Call {
    pub token: String,
    pub method: String,
    pub payload: Value,
}

#[derive(Default)]
struct Script {
    calls: Vec<Call>,
    once: HashMap<String, VecDeque<Value>>,
    failing: HashMap<String, Value>,
    stalled: HashMap<String, tokio::sync::watch::Receiver<()>>,
    updates: Vec<Value>,
    topics: bool,
    topics_locked: bool,
    /// Whether the chat's user can make topics of their own.
    user_topics: bool,
    next_message: i64,
    next_topic: i64,
    deleted_topics: HashSet<i64>,
    /// Sends to a deleted topic land here instead of failing.
    misroute: bool,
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

    fn script(&self) -> std::sync::MutexGuard<'_, Script> {
        self.script.lock().unwrap()
    }

    /// Answers the next call of `method` with this envelope.
    pub fn reply(&self, method: &str, envelope: Value) {
        self.script()
            .once
            .entry(method.into())
            .or_default()
            .push_back(envelope);
    }

    /// Answers every call of `method` with this envelope until [`Self::recover`].
    pub fn fail(&self, method: &str, envelope: Value) {
        self.script().failing.insert(method.into(), envelope);
    }

    pub fn recover(&self, method: &str) {
        self.script().failing.remove(method);
    }

    /// Leaves calls of `method` unanswered until the returned guard is dropped.
    pub fn stall(&self, method: &str) -> tokio::sync::watch::Sender<()> {
        let (release, stalled) = tokio::sync::watch::channel(());
        self.script().stalled.insert(method.into(), stalled);
        release
    }

    /// Queues an update as Telegram would.
    pub fn push(&self, update: Value) {
        self.script().updates.push(update);
    }

    /// Delivers these updates in the next batch whatever the offset: a redelivery.
    pub fn redeliver(&self, updates: Vec<Value>) {
        self.reply("getUpdates", json!({"ok": true, "result": updates}));
    }

    /// The user deletes a topic. Telegram says nothing until something is sent to it.
    pub fn delete_topic(&self, topic: i64) {
        self.script().deleted_topics.insert(topic);
    }

    /// A send to a deleted topic succeeds outside it instead of failing.
    pub fn misroute_deleted_topics(&self) {
        self.script().misroute = true;
    }

    /// The `(name, message_thread_id)` of every topic made, in order.
    pub fn topics(&self) -> Vec<(String, i64)> {
        self.calls("createForumTopic")
            .into_iter()
            .enumerate()
            .map(|(index, call)| {
                let name = call.payload["name"].as_str().unwrap().to_owned();
                (name, FIRST_TOPIC + index as i64)
            })
            .collect()
    }

    /// The `(topic, text)` of every `sendMessage` to a topic.
    pub fn in_topics(&self) -> Vec<(i64, String)> {
        self.calls("sendMessage")
            .into_iter()
            .filter_map(|call| {
                Some((
                    call.payload["message_thread_id"].as_i64()?,
                    call.payload["text"].as_str().unwrap().to_owned(),
                ))
            })
            .collect()
    }

    /// Topic mode is off and `setMySettings` cannot turn it on.
    pub fn lock_topics_off(&self) {
        let mut script = self.script();
        script.topics = false;
        script.topics_locked = true;
    }

    /// The owner lets users make their own topics in @BotFather.
    pub fn allow_user_topics(&self) {
        self.script().user_topics = true;
    }

    pub fn users_can_create_topics(&self) -> bool {
        self.script().user_topics
    }

    /// The owner turns topic mode on in @BotFather.
    pub fn enable_topics(&self) {
        self.script().topics = true;
    }

    pub fn calls(&self, method: &str) -> Vec<Call> {
        self.script()
            .calls
            .iter()
            .filter(|call| call.method == method)
            .cloned()
            .collect()
    }

    /// The `(chat_id, text)` of every `sendMessage`.
    pub fn sent(&self) -> Vec<(i64, String)> {
        self.calls("sendMessage")
            .into_iter()
            .map(|call| {
                (
                    call.payload["chat_id"].as_i64().unwrap(),
                    call.payload["text"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    pub async fn wait_for(&self, method: &str, predicate: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(super::TIMEOUT, async {
            loop {
                if let Some(call) = self
                    .calls(method)
                    .into_iter()
                    .find(|call| predicate(&call.payload))
                {
                    return call.payload;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("No matching {method} call: {:?}", self.calls(method)))
    }

    /// Waits until the server has confirmed `update_id`, so it has been handled.
    pub async fn handled(&self, update_id: i64) {
        self.wait_for("getUpdates", |p| {
            p["offset"]
                .as_i64()
                .is_some_and(|offset| offset > update_id)
        })
        .await;
    }

    /// The first message to `chat_id` whose text contains `part`.
    pub async fn wait_sent(&self, chat_id: i64, part: &str) {
        self.wait_for("sendMessage", |p| {
            p["chat_id"] == chat_id && p["text"].as_str().is_some_and(|text| text.contains(part))
        })
        .await;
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
    let token = bot.strip_prefix("bot").unwrap_or(&bot).to_owned();
    {
        let mut script = script.lock().unwrap();
        if method == "getUpdates" && token == TOKEN {
            let offset = payload["offset"].as_i64().unwrap_or(i64::MIN);
            script
                .updates
                .retain(|update| update["update_id"].as_i64().unwrap() >= offset);
        }
        script.calls.push(Call {
            token: token.clone(),
            method: method.clone(),
            payload: payload.clone(),
        });
    }
    if method == "getUpdates" {
        // A short long poll: tests see many of them.
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let stalled = script.lock().unwrap().stalled.get(&method).cloned();
    if let Some(mut stalled) = stalled {
        while stalled.changed().await.is_ok() {}
    }
    let mut script = script.lock().unwrap();
    if let Some(reply) = script.once.get_mut(&method).and_then(VecDeque::pop_front) {
        return Json(reply);
    }
    if let Some(reply) = script.failing.get(&method) {
        return Json(reply.clone());
    }
    let (id, username, name) = match token.as_str() {
        TOKEN => (123456, "kiln_test_bot", "Kiln Test"),
        OTHER_TOKEN => (654321, "other_test_bot", "Other Test"),
        // Echo the request path, as a hostile or careless server might.
        _ => return Json(json!({"ok": false, "error_code": 401, "description": bot})),
    };
    let result = match method.as_str() {
        "getMe" => json!({
            "id": id, "first_name": name, "username": username,
            "is_bot": true, "has_topics_enabled": script.topics,
            "allows_users_to_create_topics": script.user_topics,
        }),
        "setMySettings" => {
            if script.topics_locked {
                return Json(json!({"ok": false, "error_code": 400}));
            }
            script.topics = payload["has_topics_enabled"] == true;
            script.user_topics = payload["allows_users_to_create_topics"] == true;
            json!(true)
        }
        "getUpdates" if token == TOKEN => json!(script.updates),
        "getUpdates" => json!([]),
        "sendMessage" => {
            let topic = payload["message_thread_id"].as_i64();
            let gone = topic.is_some_and(|topic| script.deleted_topics.contains(&topic));
            if gone && !script.misroute {
                return Json(json!({"ok": false, "error_code": 400,
                    "description": "Bad Request: message thread not found"}));
            }
            script.next_message += 1;
            json!({
                "message_id": script.next_message,
                "message_thread_id": topic.filter(|_| !gone),
            })
        }
        "createForumTopic" => {
            let id = FIRST_TOPIC + script.next_topic;
            script.next_topic += 1;
            json!({"message_thread_id": id, "name": payload["name"]})
        }
        "editForumTopic" => {
            let topic = payload["message_thread_id"].as_i64().unwrap();
            if script.deleted_topics.contains(&topic) {
                return Json(json!({"ok": false, "error_code": 400,
                    "description": "Bad Request: TOPIC_ID_INVALID"}));
            }
            json!(true)
        }
        "editMessageText" | "deleteMessage" | "answerCallbackQuery" | "setMyCommands" => {
            json!(true)
        }
        _ => return Json(json!({"ok": false, "error_code": 404})),
    };
    Json(json!({"ok": true, "result": result}))
}

/// A text message from `user` in a chat of this type. A private chat's id is the user's; any
/// other chat gets a negative id, as Telegram's do.
pub fn message(update: i64, user: i64, chat_type: &str, text: &str) -> Value {
    let chat = if chat_type == "private" { user } else { -user };
    json!({
        "update_id": update,
        "message": {
            "message_id": update, "from": {"id": user, "is_bot": false},
            "chat": {"id": chat, "type": chat_type}, "text": text,
        }
    })
}

/// A tap on an inline button, on a message in `user`'s private chat.
pub fn press(update: i64, user: i64, data: &str) -> Value {
    json!({
        "update_id": update,
        "callback_query": {
            "id": update.to_string(), "from": {"id": user, "is_bot": false}, "data": data,
            "message": {"message_id": 1, "date": 1, "chat": {"id": user, "type": "private"}},
        }
    })
}

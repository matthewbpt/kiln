//! A server with a bot paired to [`OWNER`], shared by the Telegram tests.

#![allow(dead_code)]

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use kiln_server::telegram::pauses::Pauses;
use kiln_store::ManualClock;
use serde_json::{Value, json};

use super::{
    Harness,
    fake_provider::FakeProvider,
    fake_telegram::{FIRST_TOPIC, FakeTelegram, TOKEN, message, press},
    init_repo,
    rpc::Rpc,
};

pub const OWNER: i64 = 4242;

pub struct Scene {
    pub bot: FakeTelegram,
    pub fake: FakeProvider,
    pub clock: Arc<ManualClock>,
    pub pauses: Pauses,
    pub harness: Harness,
    pub rpc: Rpc,
    pub repos: Vec<tempfile::TempDir>,
}

pub async fn start(
    bot: &FakeTelegram,
    fake: &FakeProvider,
    clock: &Arc<ManualClock>,
    pauses: &Pauses,
    home: tempfile::TempDir,
) -> Harness {
    Harness::start_fake_in_with(home, fake, |options| {
        options.telegram.api_base = bot.base.clone();
        options.telegram.clock = clock.clone();
        options.telegram.pauses = pauses.clone();
        options.telegram.retry = Duration::from_millis(20);
        options.telegram.conflict_retry = Duration::from_millis(100);
    })
    .await
}

/// What the owner types in a topic.
pub fn typed(update: i64, topic: i64, text: &str) -> Value {
    let mut update = message(update, OWNER, "private", text);
    update["message"]["message_thread_id"] = json!(topic);
    update
}

/// The `(label, data)` of the buttons of a sent or rewritten message.
pub fn keyboard(payload: &Value) -> Vec<(String, String)> {
    payload["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|row| row.as_array().unwrap())
        .map(|button| {
            let text = |key: &str| button[key].as_str().unwrap().to_owned();
            (text("text"), text("callback_data"))
        })
        .collect()
}

pub fn labels(buttons: &[(String, String)]) -> Vec<&str> {
    buttons.iter().map(|(label, _)| label.as_str()).collect()
}

/// The data of the button whose label starts with `label`.
pub fn data<'a>(buttons: &'a [(String, String)], label: &str) -> &'a str {
    &buttons
        .iter()
        .find(|(found, _)| found.starts_with(label))
        .unwrap_or_else(|| panic!("no {label} button in {buttons:?}"))
        .1
}

pub async fn until(mut ready: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out");
}

impl Scene {
    /// A server with no project, and a bot paired with [`OWNER`].
    pub async fn bare() -> Self {
        let bot = FakeTelegram::start().await;
        let fake = FakeProvider::new();
        let clock = Arc::new(ManualClock::new(Utc::now()));
        let pauses = Pauses::default();
        let home = tempfile::tempdir().unwrap();
        let harness = start(&bot, &fake, &clock, &pauses, home).await;
        let rpc = harness.rpc().await;
        let mut scene = Self {
            bot,
            fake,
            clock,
            pauses,
            harness,
            rpc,
            repos: Vec::new(),
        };
        scene
            .rpc
            .ok("kiln.telegram.connect", json!({"token": TOKEN}))
            .await;
        scene.pair(1).await;
        scene
    }

    /// A server with one project, and a bot paired with [`OWNER`].
    pub async fn paired() -> Self {
        let mut scene = Self::bare().await;
        let repo = init_repo();
        scene
            .rpc
            .ok(
                "projects.mutate",
                json!({"type": "project.create", "commandId": "p", "projectId": "p",
                       "title": "Demo", "workspaceRoot": repo.path()}),
            )
            .await;
        scene.repos.push(repo);
        scene
    }

    /// A paired server with remote approvals on.
    pub async fn approving() -> Self {
        let mut scene = Self::paired().await;
        scene
            .configure(json!({"action": "setRemoteApprovals", "enabled": true}))
            .await;
        scene
    }

    /// Pairs [`OWNER`] by the update numbered `update`.
    pub async fn pair(&mut self, update: i64) {
        let status = self
            .rpc
            .ok("kiln.telegram.configure", json!({"action": "beginPairing"}))
            .await;
        let paired = self.said("Telegram is paired");
        self.bot.push(message(
            update,
            OWNER,
            "private",
            status["pairingCode"].as_str().unwrap(),
        ));
        until(|| self.said("Telegram is paired") > paired).await;
    }

    /// How many messages containing `part` have been sent.
    pub fn said(&self, part: &str) -> usize {
        self.bot
            .sent()
            .iter()
            .filter(|(_, text)| text.contains(part))
            .count()
    }

    pub async fn restart(mut self) -> Self {
        let home = self.harness.stop().await;
        self.harness = start(&self.bot, &self.fake, &self.clock, &self.pauses, home).await;
        self.rpc = self.harness.rpc().await;
        self
    }

    pub async fn configure(&mut self, action: Value) {
        self.rpc.ok("kiln.telegram.configure", action).await;
    }

    pub async fn dispatch(&mut self, command: Value) {
        self.rpc.ok("orchestration.dispatchCommand", command).await;
    }

    pub async fn launch(&mut self, title: &str) -> String {
        let launched = self
            .rpc
            .ok(
                "orchestration.launchThread",
                json!({"commandId": format!("launch-{title}"), "projectId": "p", "title": title,
                       "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                       "runtimeMode": "full-access", "interactionMode": "default",
                       "workspaceStrategy": {"type": "root"},
                       "initialMessage": {"text": "go", "attachments": []}}),
            )
            .await;
        launched["threadId"].as_str().unwrap().to_owned()
    }

    /// Waits for exactly this message in a topic.
    pub async fn answered(&self, text: &str) {
        self.bot
            .wait_for("sendMessage", |p| {
                p["message_thread_id"].is_i64() && p["text"] == text
            })
            .await;
    }

    /// A thread with one finished run, and the topic its completion opened.
    pub async fn thread(&mut self) -> (String, i64) {
        let thread = self.launch("Chat").await;
        self.answered("Chat\nCompleted\n\nok").await;
        (thread, FIRST_TOPIC)
    }

    /// The first message in a topic that contains `part`, as `(topic, text)`.
    pub async fn alert(&self, part: &str) -> (i64, String) {
        let sent = self
            .bot
            .wait_for("sendMessage", |p| {
                p["message_thread_id"].is_i64()
                    && p["text"].as_str().is_some_and(|text| text.contains(part))
            })
            .await;
        (
            sent["message_thread_id"].as_i64().unwrap(),
            sent["text"].as_str().unwrap().to_owned(),
        )
    }

    /// The topic of the thread named `title`, once it has one.
    pub async fn opened(&self, title: &str) -> (i64, String) {
        until(|| self.bot.topics().iter().any(|(name, _)| name == title)).await;
        let topics = self.bot.topics();
        let (name, topic) = topics.iter().find(|(name, _)| name == title).unwrap();
        (*topic, name.clone())
    }

    pub fn type_in_topic(&self, update: i64, topic: i64, text: &str) {
        self.bot.push(typed(update, topic, text));
    }

    /// The buttons of the first message containing `part`.
    pub async fn buttons_of(&self, part: &str) -> Vec<(String, String)> {
        let sent = self
            .bot
            .wait_for("sendMessage", |p| {
                p["text"].as_str().is_some_and(|text| text.contains(part))
            })
            .await;
        keyboard(&sent)
    }

    pub async fn buttons(&self, part: &str) -> Vec<(String, String)> {
        self.buttons_of(part).await
    }

    /// Taps a button and returns what Telegram shows the user.
    pub async fn tap(&self, update: i64, data: &str) -> String {
        self.bot.push(press(update, OWNER, data));
        let answer = self
            .bot
            .wait_for("answerCallbackQuery", |p| {
                p["callback_query_id"].as_str() == Some(&update.to_string())
            })
            .await;
        answer["text"].as_str().unwrap().to_owned()
    }

    /// Texts sent to topics so far, once nothing has been sent for a while.
    pub async fn settled(&self) -> Vec<String> {
        loop {
            let before = self.bot.in_topics().len();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let sent = self.bot.in_topics();
            if sent.len() == before {
                return sent.into_iter().map(|(_, text)| text).collect();
            }
        }
    }

    /// The user messages of a thread, as clients see them.
    pub async fn messages(&self, thread: &str) -> Vec<Value> {
        let projection = self
            .harness
            .server
            .orchestrator()
            .store()
            .thread_projection(&thread.into())
            .unwrap()
            .unwrap();
        projection
            .messages
            .iter()
            .map(|message| serde_json::to_value(message).unwrap())
            .filter(|message| message["role"] == "user")
            .collect()
    }

    pub fn threads(&self) -> Vec<Value> {
        let snapshot = self
            .harness
            .server
            .orchestrator()
            .store()
            .shell_snapshot()
            .unwrap();
        snapshot
            .threads
            .iter()
            .map(|thread| serde_json::to_value(thread).unwrap())
            .collect()
    }

    /// Types this and waits for the bot to say something containing `reply` back.
    pub async fn refused(&self, update: Value, reply: &str) {
        self.bot.push(update);
        self.bot.wait_sent(OWNER, reply).await;
    }
}

/// The offset as it was before the server stopped with `update` handled and not yet saved.
pub fn forget_handling(scene: &Scene, update: i64) {
    let offset = kiln_store::TelegramOffset {
        update_id: update - 1,
        handled_at: Utc::now().timestamp(),
    };
    scene
        .harness
        .server
        .orchestrator()
        .store()
        .save_telegram(None, Some((123456, offset)))
        .unwrap();
}

/// Has Telegram deliver an update again, and waits for it to be handled.
pub async fn replay(scene: &Scene, update: Value) {
    let id = update["update_id"].as_i64().unwrap();
    forget_handling(scene, id);
    let store = scene.harness.server.orchestrator().store().clone();
    for _ in 0..100 {
        scene.bot.redeliver(vec![update.clone()]);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if store.telegram_offset(123456).unwrap().unwrap().update_id >= id {
            return;
        }
    }
    panic!("the update was not handled again");
}

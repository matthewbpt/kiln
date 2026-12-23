//! Chatting with a thread from its Telegram topic, end to end.

mod support;

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use kiln_store::ManualClock;
use serde_json::{Value, json};
use support::{
    Harness,
    fake_provider::*,
    fake_telegram::{FIRST_TOPIC, FakeTelegram, TOKEN, message},
    init_repo,
    rpc::Rpc,
};

const OWNER: i64 = 4242;

struct Scene {
    bot: FakeTelegram,
    fake: FakeProvider,
    clock: Arc<ManualClock>,
    harness: Harness,
    rpc: Rpc,
    _repo: tempfile::TempDir,
}

async fn start(
    bot: &FakeTelegram,
    fake: &FakeProvider,
    clock: &Arc<ManualClock>,
    home: tempfile::TempDir,
) -> Harness {
    Harness::start_fake_in_with(home, fake, |options| {
        options.telegram.api_base = bot.base.clone();
        options.telegram.clock = clock.clone();
        options.telegram.retry = Duration::from_millis(20);
    })
    .await
}

/// What the owner types in a topic.
fn typed(update: i64, topic: i64, text: &str) -> Value {
    let mut update = message(update, OWNER, "private", text);
    update["message"]["message_thread_id"] = json!(topic);
    update
}

impl Scene {
    /// A server with one project, and a bot paired with [`OWNER`].
    async fn paired() -> Self {
        let bot = FakeTelegram::start().await;
        let fake = FakeProvider::new();
        let clock = Arc::new(ManualClock::new(Utc::now()));
        let harness = start(&bot, &fake, &clock, tempfile::tempdir().unwrap()).await;
        let mut rpc = harness.rpc().await;
        let repo = init_repo();
        rpc.ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "p", "projectId": "p",
                   "title": "Demo", "workspaceRoot": repo.path()}),
        )
        .await;
        rpc.ok("kiln.telegram.connect", json!({"token": TOKEN}))
            .await;
        let status = rpc
            .ok("kiln.telegram.configure", json!({"action": "beginPairing"}))
            .await;
        bot.push(message(
            1,
            OWNER,
            "private",
            status["pairingCode"].as_str().unwrap(),
        ));
        bot.wait_sent(OWNER, "paired").await;
        Self {
            bot,
            fake,
            clock,
            harness,
            rpc,
            _repo: repo,
        }
    }

    async fn restart(mut self) -> Self {
        let home = self.harness.stop().await;
        self.harness = start(&self.bot, &self.fake, &self.clock, home).await;
        self.rpc = self.harness.rpc().await;
        self
    }

    async fn configure(&mut self, action: Value) {
        self.rpc.ok("kiln.telegram.configure", action).await;
    }

    /// A thread with one finished run, and the topic its completion opened.
    async fn thread(&mut self) -> (String, i64) {
        let launched = self
            .rpc
            .ok(
                "orchestration.launchThread",
                json!({"commandId": "launch", "projectId": "p", "title": "Chat",
                       "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                       "runtimeMode": "full-access", "interactionMode": "default",
                       "workspaceStrategy": {"type": "root"},
                       "initialMessage": {"text": "go", "attachments": []}}),
            )
            .await;
        self.answered("Chat\nCompleted\n\nok").await;
        (
            launched["threadId"].as_str().unwrap().to_owned(),
            FIRST_TOPIC,
        )
    }

    /// Waits for exactly this message in a topic.
    async fn answered(&self, text: &str) {
        self.bot
            .wait_for("sendMessage", |p| {
                p["message_thread_id"].is_i64() && p["text"] == text
            })
            .await;
    }

    /// The user messages of a thread, as clients see them.
    async fn messages(&self, thread: &str) -> Vec<Value> {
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

    /// Texts sent to topics so far, once nothing has been sent for a while.
    async fn settled(&self) -> Vec<String> {
        loop {
            let before = self.bot.in_topics().len();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let sent = self.bot.in_topics();
            if sent.len() == before {
                return sent.into_iter().map(|(_, text)| text).collect();
            }
        }
    }

    /// Types this and waits for the bot to say something containing `reply` back.
    async fn refused(&self, update: Value, reply: &str) {
        self.bot.push(update);
        self.bot.wait_sent(OWNER, reply).await;
    }
}

#[tokio::test]
async fn text_in_a_topic_reaches_its_thread_and_only_the_final_answer_comes_back() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene.fake.script(|ctx| {
        vec![
            turn_running(ctx),
            assistant(ctx, "note", "Looking first.", false),
            assistant(ctx, "final", "All green.", false),
            terminal(ctx, kiln_providers::events::TurnStatus::Completed),
        ]
    });
    scene.bot.push(typed(2, topic, "run the tests"));

    scene.answered("All green.").await;
    let messages = scene.messages(&thread).await;
    assert_eq!(messages[1]["text"], "run the tests");
    assert_eq!(messages[1]["createdBy"], "user");
    assert_eq!(messages[1]["creationSource"], "mobile");
    assert_eq!(
        scene.settled().await,
        ["Chat\nCompleted\n\nok", "All green."]
    );
}

#[tokio::test]
async fn messages_sent_during_a_run_queue_and_each_is_answered_with_completions_off() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene
        .configure(json!({"action": "setCompletionAlerts", "enabled": false}))
        .await;
    scene.fake.script(|ctx| {
        let mut steps = vec![turn_running(ctx), Step::Gate("first".into())];
        steps.extend(reply(ctx, "One."));
        steps
    });
    scene.fake.script(|ctx| reply(ctx, "Two."));
    scene.bot.push(typed(2, topic, "one"));
    scene.bot.push(typed(3, topic, "two"));
    scene.bot.handled(3).await;
    assert_eq!(scene.messages(&thread).await.len(), 3);
    for _ in 0..500 {
        if scene.fake.turns().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(scene.fake.turns().len(), 2, "the second waits its turn");

    scene.fake.release("first");
    scene.answered("Two.").await;
    assert_eq!(
        scene.settled().await,
        ["Chat\nCompleted\n\nok", "One.", "Two."]
    );
    assert!(scene.fake.steers().is_empty());
}

#[tokio::test]
async fn a_replayed_update_sends_no_second_message() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    let update = typed(2, topic, "once");
    scene.bot.push(update.clone());
    scene.bot.handled(2).await;
    // The server stopped after dispatching and before saving the offset.
    scene
        .harness
        .server
        .orchestrator()
        .store()
        .save_telegram(
            None,
            Some((
                123456,
                kiln_store::TelegramOffset {
                    update_id: 1,
                    handled_at: Utc::now().timestamp(),
                },
            )),
        )
        .unwrap();
    let scene = scene.restart().await;
    scene.bot.push(update);
    scene.bot.push(typed(3, topic, "after"));
    scene.bot.handled(3).await;
    let texts: Vec<_> = scene
        .messages(&thread)
        .await
        .into_iter()
        .map(|message| message["text"].clone())
        .collect();
    assert_eq!(texts, ["go", "once", "after"]);
}

#[tokio::test]
async fn an_answer_that_could_not_be_sent_arrives_after_a_restart() {
    let mut scene = Scene::paired().await;
    let (_, topic) = scene.thread().await;
    scene
        .configure(json!({"action": "setCompletionAlerts", "enabled": false}))
        .await;
    scene
        .bot
        .fail("sendMessage", json!({"ok": false, "error_code": 502}));
    scene.fake.script(|ctx| reply(ctx, "Held back."));
    scene.bot.push(typed(2, topic, "go on"));
    scene.answered("Held back.").await;
    let attempts = scene.bot.in_topics().len();
    let home = scene.harness.stop().await;
    scene.bot.recover("sendMessage");
    scene.harness = start(&scene.bot, &scene.fake, &scene.clock, home).await;

    let sent = scene.settled().await;
    assert_eq!(sent[attempts..], ["Held back."]);
}

#[tokio::test]
async fn an_unsent_answer_is_dropped_on_switching_to_alerts_only() {
    let mut scene = Scene::paired().await;
    let (_, topic) = scene.thread().await;
    scene
        .configure(json!({"action": "setCompletionAlerts", "enabled": false}))
        .await;
    scene
        .bot
        .fail("sendMessage", json!({"ok": false, "error_code": 502}));
    scene.fake.script(|ctx| reply(ctx, "Private."));
    scene.bot.push(typed(2, topic, "go on"));
    scene.answered("Private.").await;

    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    // Long enough for a retry to find that it no longer applies.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let attempts = scene.bot.in_topics().len();
    scene.bot.recover("sendMessage");
    scene
        .configure(json!({"action": "setMode", "mode": "fullContent"}))
        .await;
    scene.bot.push(typed(3, topic, "again"));
    scene.answered("ok").await;
    assert_eq!(scene.settled().await[attempts..], ["ok"]);
}

#[tokio::test]
async fn what_cannot_reach_a_thread_is_explained_and_reaches_no_agent() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;

    scene
        .refused(
            message(2, OWNER, "private", "hello"),
            "This isn't a thread's topic",
        )
        .await;
    scene
        .refused(typed(3, 999, "hello"), "This topic has no thread")
        .await;
    scene
        .refused(typed(4, topic, "/compact"), "Kiln has no /compact command")
        .await;
    scene
        .refused(
            typed(5, topic, "/next@kiln_test_bot now"),
            "Kiln has no /next command",
        )
        .await;
    let mut photo = typed(6, topic, "");
    let body = photo["message"].as_object_mut().unwrap();
    body.remove("text");
    body.insert("voice".into(), json!({"file_id": "v"}));
    scene.refused(photo, "aren't supported").await;

    scene
        .rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "thread.archive", "commandId": "archive", "threadId": thread}),
        )
        .await;
    scene
        .refused(typed(7, topic, "hello"), "That thread is archived")
        .await;
    scene
        .rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "thread.delete", "commandId": "delete", "threadId": thread}),
        )
        .await;
    scene
        .refused(typed(8, topic, "hello"), "That thread was deleted")
        .await;

    assert_eq!(scene.fake.turns().len(), 1);
    for (_, text) in scene.bot.sent() {
        assert!(
            !text.contains("/threads") && !text.contains("/help"),
            "{text}"
        );
    }
}

#[tokio::test]
async fn a_path_is_a_message_not_a_command() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene.bot.push(typed(2, topic, "/usr/bin is full"));
    scene.bot.handled(2).await;
    assert_eq!(scene.messages(&thread).await[1]["text"], "/usr/bin is full");
}

#[tokio::test]
async fn alerts_only_mode_takes_no_message() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    scene
        .refused(typed(2, topic, "hello"), "alerts-only mode")
        .await;
    assert_eq!(scene.messages(&thread).await.len(), 1);
    assert_eq!(scene.fake.turns().len(), 1);

    // A run started in a client says that it finished, and nothing of what it said.
    scene.fake.script(|ctx| reply(ctx, "Private."));
    scene
        .rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "message.dispatch", "createdBy": "user", "creationSource": "web",
                   "commandId": "typed", "threadId": thread, "messageId": "typed",
                   "text": "go on", "attachments": [],
                   "dispatchMode": {"type": "queue_after_active"}}),
        )
        .await;
    let sent = scene.settled().await;
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(sent[2], "Chat\nCompleted");
}

#[tokio::test]
async fn the_command_menu_of_the_paired_chat_is_kept_to_what_works() {
    let scene = Scene::paired().await;
    let menu = scene.bot.wait_for("setMyCommands", |_| true).await;
    assert_eq!(
        menu,
        json!({"scope": {"type": "chat", "chat_id": OWNER},
               "commands": [{"command": "new", "description": "Start a new thread"}]})
    );
}

//! Chatting with a thread from its Telegram topic, end to end.

mod support;

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use kiln_store::{Clock, ManualClock};
use serde_json::{Value, json};
use support::{
    Harness,
    fake_provider::*,
    fake_telegram::{FIRST_TOPIC, FakeTelegram, TOKEN, message, press},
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

fn keyboard(payload: &Value) -> Vec<&Value> {
    payload["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|row| row.as_array().unwrap())
        .collect()
}

fn button_data<'a>(buttons: &[&'a Value], label: &str) -> &'a str {
    buttons
        .iter()
        .find(|button| button["text"].as_str().unwrap().starts_with(label))
        .unwrap_or_else(|| panic!("Missing {label} in {buttons:?}"))["callback_data"]
        .as_str()
        .unwrap()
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

    async fn create_thread(&mut self, thread: &str) {
        self.rpc
            .ok(
                "orchestration.dispatchCommand",
                json!({
                    "type": "thread.create", "createdBy": "user", "creationSource": "web",
                    "commandId": format!("create-{thread}"), "threadId": thread, "projectId": "p",
                    "title": thread,
                    "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                    "runtimeMode": "full-access", "interactionMode": "default",
                    "branch": null, "worktreePath": null,
                }),
            )
            .await;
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
            "Use /threads to open a thread",
        )
        .await;
    scene
        .refused(typed(3, 999, "hello"), "This topic has no thread")
        .await;
    scene
        .refused(typed(4, topic, "/compact"), "Kiln has no /compact command")
        .await;
    scene
        .refused(typed(5, topic, "/unknown@kiln_test_bot now"), "See /help")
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
async fn stop_only_targets_the_current_topics_run() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene
        .refused(message(2, OWNER, "private", "/stop"), "Use /stop in")
        .await;
    scene
        .refused(typed(3, topic, "/stop"), "Nothing is running")
        .await;

    scene
        .fake
        .script(|ctx| vec![turn_running(ctx), Step::Gate("keep running".into())]);
    let shell = scene
        .rpc
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    scene.bot.push(typed(4, topic, "start working"));
    scene
        .rpc
        .next_matching(shell, |item| {
            item["thread"]["id"] == thread && item["thread"]["status"] == "running"
        })
        .await;
    scene
        .refused(typed(5, topic, "/stop"), "Stopping the current run")
        .await;
    scene
        .rpc
        .next_matching(shell, |item| {
            item["thread"]["id"] == thread && item["thread"]["status"] == "interrupted"
        })
        .await;
    assert_eq!(scene.fake.interrupts().len(), 1);
}

#[tokio::test]
async fn threads_puts_requests_first_and_opens_a_thread_from_the_next_page() {
    let mut scene = Scene::paired().await;
    scene.create_thread("Needs review").await;
    scene.fake.script(|ctx| ask_question(ctx, "question"));
    scene
        .rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({
                "type": "message.dispatch", "createdBy": "user", "creationSource": "web",
                "commandId": "review", "threadId": "Needs review", "messageId": "review",
                "text": "review this", "attachments": [],
                "dispatchMode": {"type": "queue_after_active"},
            }),
        )
        .await;
    scene.bot.wait_sent(OWNER, "Post it?").await;
    for index in 0..12 {
        scene.create_thread(&format!("Idle {index:02}")).await;
    }
    for (name, action) in [("Archived", "archive"), ("Deleted", "delete")] {
        scene.create_thread(name).await;
        scene
            .rpc
            .ok(
                "orchestration.dispatchCommand",
                json!({
                    "type": format!("thread.{action}"), "commandId": action, "threadId": name,
                }),
            )
            .await;
    }
    scene.bot.push(message(2, OWNER, "private", "/threads"));
    let first = scene
        .bot
        .wait_for("sendMessage", |p| {
            p["text"].as_str().unwrap().starts_with("Active threads")
        })
        .await;
    let first = keyboard(&first);
    assert_eq!(first[0]["text"], "Needs review — Needs an answer");
    let next = button_data(&first, "Next");
    scene.bot.push(press(3, OWNER, next));
    let second = scene
        .bot
        .wait_for("sendMessage", |p| {
            keyboard(p).iter().any(|b| b["text"] == "Idle 00 — Idle")
        })
        .await;
    let second = keyboard(&second);
    let labels: Vec<_> = first
        .iter()
        .chain(&second)
        .map(|button| button["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels
            .iter()
            .filter(|label| label.starts_with("Idle "))
            .count(),
        12
    );
    assert!(
        labels
            .iter()
            .all(|label| !label.starts_with("Archived") && !label.starts_with("Deleted"))
    );
    let open = button_data(&second, "Idle 00");
    let mut scene = scene.restart().await;
    scene.bot.push(press(4, OWNER + 1, open));
    scene.bot.handled(4).await;
    assert_eq!(scene.bot.topics().len(), 1);
    scene.bot.push(press(5, OWNER, open));
    let topic = FIRST_TOPIC + 1;
    let link = format!("https://t.me/kiln_test_bot/{topic}");
    scene.bot.wait_sent(OWNER, &link).await;
    scene.bot.push(typed(6, topic, "hello there"));
    scene.answered("ok").await;
    let projection = scene
        .rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": "Idle 00"}),
        )
        .await;
    assert!(
        projection["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["text"] == "hello there")
    );

    scene.bot.delete_topic(topic);
    scene.bot.push(press(7, OWNER, open));
    scene
        .bot
        .wait_sent(OWNER, &format!("https://t.me/kiln_test_bot/{}", topic + 1))
        .await;
    assert_eq!(
        scene
            .bot
            .topics()
            .iter()
            .filter(|(title, _)| title == "Idle 00")
            .count(),
        2
    );
}

#[tokio::test]
async fn snoozing_a_topic_updates_the_thread_for_other_clients() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene
        .refused(typed(2, 999, "/snooze"), "Use /snooze in")
        .await;

    let mut other = scene.harness.rpc().await;
    let stream = other
        .subscribe("orchestration.subscribeShell", json!({}))
        .await;
    assert_eq!(other.next(stream).await["kind"], "snapshot");
    scene.bot.push(typed(3, topic, "/snooze"));
    let offer = scene
        .bot
        .wait_for("sendMessage", |p| {
            p["message_thread_id"] == topic && !keyboard(p).is_empty()
        })
        .await;
    let choices = keyboard(&offer);
    assert!(choices.len() >= 3);
    let one_hour = button_data(&choices, "1 hour");
    scene.bot.push(press(4, OWNER, one_hour));
    scene
        .bot
        .wait_for("answerCallbackQuery", |p| {
            p["text"] == "Snoozed for 1 hour."
        })
        .await;
    let update = other
        .next_matching(stream, |p| {
            p["thread"]["id"] == thread && p["thread"]["snoozedUntil"].is_string()
        })
        .await;
    let until: chrono::DateTime<Utc> = update["thread"]["snoozedUntil"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (until - scene.clock.now() - chrono::Duration::hours(1)).abs()
            < chrono::Duration::seconds(1)
    );

    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    scene.bot.push(press(5, OWNER, one_hour));
    scene
        .bot
        .wait_for("answerCallbackQuery", |p| {
            p["callback_query_id"] == "5" && p["text"] == "That button no longer works."
        })
        .await;
    scene
        .configure(json!({"action": "setMode", "mode": "fullContent"}))
        .await;
    scene.bot.push(press(6, OWNER, one_hour));
    scene
        .bot
        .wait_for("answerCallbackQuery", |p| {
            p["callback_query_id"] == "6" && p["text"] == "That button no longer works."
        })
        .await;
    assert_eq!(scene.fake.turns().len(), 1);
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
async fn alerts_only_clears_the_menu_and_refuses_commands() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene
        .bot
        .wait_for("setMyCommands", |p| {
            p["commands"].as_array().is_some_and(|c| !c.is_empty())
        })
        .await;
    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    scene
        .bot
        .wait_for("setMyCommands", |p| p["commands"] == json!([]))
        .await;
    let before = scene.bot.calls("sendMessage").len();
    for (update, text) in [(2, "/threads"), (3, "/stop"), (4, "/snooze")] {
        scene.bot.push(typed(update, topic, text));
    }
    // The General chat reply follows the three topic replies in the outbox.
    scene.bot.push(message(5, OWNER, "private", "/help"));
    scene
        .bot
        .wait_for("sendMessage", |p| {
            p["message_thread_id"] == topic
                && p["text"].as_str().unwrap().contains("alerts-only mode")
        })
        .await;
    scene
        .bot
        .wait_for("sendMessage", |p| {
            p["message_thread_id"].is_null()
                && p["text"].as_str().unwrap().contains("alerts-only mode")
        })
        .await;
    let replies = scene.bot.calls("sendMessage");
    assert_eq!(replies.len() - before, 4);
    assert!(replies[before..].iter().all(|call| {
        call.payload["text"]
            .as_str()
            .unwrap()
            .contains("alerts-only mode")
            && keyboard(&call.payload).is_empty()
    }));
    assert_eq!(scene.messages(&thread).await.len(), 1);
}

#[tokio::test]
async fn help_lists_the_same_commands_as_the_paired_chat_menu() {
    let scene = Scene::paired().await;
    let menu = scene.bot.wait_for("setMyCommands", |_| true).await;
    assert_eq!(menu["scope"], json!({"type": "chat", "chat_id": OWNER}));
    let entries = menu["commands"].as_array().unwrap();
    for command in ["new", "threads", "stop", "snooze", "help"] {
        assert!(
            entries.iter().any(|entry| entry["command"] == command),
            "{menu}"
        );
    }
    scene.bot.push(message(2, OWNER, "private", "/help"));
    let help = scene
        .bot
        .wait_for("sendMessage", |p| {
            p["text"].as_str().is_some_and(|text| text.starts_with("/"))
        })
        .await;
    let expected = entries
        .iter()
        .map(|entry| {
            format!(
                "/{} — {}",
                entry["command"].as_str().unwrap(),
                entry["description"].as_str().unwrap()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(help["text"], expected);
}

//! Connecting and pairing a Telegram bot, over real RPC against a fake Bot API.

mod support;

use std::{sync::Arc, time::Duration};

use chrono::{TimeDelta, Utc};
use kiln_protocol::auth::AuthScope;
use kiln_store::ManualClock;
use serde_json::{Value, json};
use support::{
    Harness,
    fake_provider::FakeProvider,
    fake_telegram::{FakeTelegram, OTHER_TOKEN, TOKEN, message},
    rpc::Rpc,
    telegram::{OWNER, start},
};

const STRANGER: i64 = 6666;

struct Scene {
    bot: FakeTelegram,
    clock: Arc<ManualClock>,
    harness: Harness,
    rpc: Rpc,
}

impl Scene {
    async fn new() -> Self {
        let bot = FakeTelegram::start().await;
        let clock = Arc::new(ManualClock::new(Utc::now()));
        let harness = start(
            &bot,
            &FakeProvider::default(),
            &clock,
            &Default::default(),
            tempfile::tempdir().unwrap(),
        )
        .await;
        let rpc = harness.rpc().await;
        Self {
            bot,
            clock,
            harness,
            rpc,
        }
    }

    async fn connected() -> Self {
        let mut scene = Self::new().await;
        scene.connect(TOKEN).await;
        scene
    }

    async fn paired() -> Self {
        let mut scene = Self::connected().await;
        let code = scene.code().await;
        scene.bot.push(message(1, OWNER, "private", &code));
        scene.bot.wait_sent(OWNER, "paired").await;
        scene
    }

    async fn restart(mut self) -> Self {
        let home = self.harness.stop().await;
        self.harness = start(
            &self.bot,
            &FakeProvider::default(),
            &self.clock,
            &Default::default(),
            home,
        )
        .await;
        self.rpc = self.harness.rpc().await;
        self
    }

    async fn connect(&mut self, token: &str) -> Value {
        self.rpc
            .ok("kiln.telegram.connect", json!({"token": token}))
            .await
    }

    async fn configure(&mut self, action: Value) -> Value {
        self.rpc.ok("kiln.telegram.configure", action).await
    }

    async fn code(&mut self) -> String {
        self.configure(json!({"action": "beginPairing"})).await["pairingCode"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn status(&mut self) -> Value {
        self.rpc.ok("kiln.telegram.status", json!({})).await
    }

    async fn status_until(&mut self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        for _ in 0..500 {
            last = self.status().await;
            if done(&last) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("status never showed {what}: {last}");
    }

    async fn problem(&mut self, part: &str) {
        self.status_until(part, |s| {
            s["problem"].as_str().is_some_and(|p| p.contains(part))
        })
        .await;
    }

    async fn healthy(&mut self) {
        self.status_until("no problem", |s| s["problem"].is_null())
            .await;
    }

    /// Delivers an update and waits until the server has confirmed it.
    async fn deliver(&self, update: Value) {
        let id = update["update_id"].as_i64().unwrap();
        self.bot.push(update);
        self.bot.handled(id).await;
    }
}

#[tokio::test]
async fn connects_a_bot_and_rejects_bad_tokens_without_echoing_them() {
    let mut scene = Scene::new().await;

    for invalid in ["999999:private-invalid-token", "1:a/b?c#d"] {
        let error = scene
            .rpc
            .call("kiln.telegram.connect", json!({"token": invalid}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("Telegram rejected the bot token"), "{error}");
        assert!(!error.contains(invalid));
    }
    assert_eq!(scene.status().await["botName"], Value::Null);

    let status = scene.connect(TOKEN).await;
    assert_eq!(status["botName"], "Kiln Test");
    assert_eq!(status["chatUrl"], "https://t.me/kiln_test_bot");
    assert_eq!(status["topicsEnabled"], true);
    assert_eq!(status["mode"], "fullContent");
    assert!(!status.to_string().contains(TOKEN));
    scene
        .bot
        .wait_for("setMySettings", |p| p["has_topics_enabled"] == true)
        .await;
    let poll = scene.bot.wait_for("getUpdates", |_| true).await;
    assert!(poll["timeout"].as_u64().unwrap() > 0);
    assert_eq!(
        poll["allowed_updates"],
        json!(["message", "callback_query", "my_chat_member"])
    );
}

#[tokio::test]
async fn the_token_stays_in_an_owner_only_secret() {
    let mut scene = Scene::paired().await;
    let config = scene.rpc.ok("server.getConfig", json!({})).await;
    for seen in [config, scene.status().await] {
        assert!(!seen.to_string().contains(TOKEN));
    }

    let home = scene.harness.stop().await;
    let mut holding = Vec::new();
    let mut directories = vec![home.path().to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap().map(Result::unwrap) {
            if entry.file_type().unwrap().is_dir() {
                directories.push(entry.path());
            } else if let Ok(bytes) = std::fs::read(entry.path())
                && bytes.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes())
            {
                holding.push(entry.path());
            }
        }
    }
    assert_eq!(holding.len(), 1, "{holding:?}");
    assert_eq!(holding[0].parent().unwrap(), home.path().join("secrets"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &std::path::Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&home.path().join("secrets")), 0o700);
        assert_eq!(mode(&holding[0]), 0o600);
    }
}

#[tokio::test]
async fn pairs_one_private_user_and_ignores_everyone_else() {
    let mut scene = Scene::connected().await;
    let code = scene.code().await;
    assert_eq!(code.len(), 16);

    // The code does nothing outside a private chat.
    for (id, chat) in [(1, "group"), (2, "supergroup"), (3, "channel")] {
        scene.deliver(message(id, STRANGER, chat, &code)).await;
    }
    assert_eq!(scene.status().await["pairedUserId"], Value::Null);
    assert!(scene.bot.sent().is_empty());

    scene
        .deliver(message(4, OWNER, "private", &format!("/start {code}")))
        .await;
    scene.bot.wait_sent(OWNER, "paired").await;
    let status = scene.status().await;
    assert_eq!(status["pairedUserId"], OWNER);
    assert_eq!(status["pairingCode"], Value::Null);

    // The code is spent, and nobody else gets an answer.
    scene.deliver(message(5, STRANGER, "private", &code)).await;
    scene.deliver(message(6, OWNER, "group", "hello")).await;
    let mut service = message(7, OWNER, "private", "x");
    service["message"].as_object_mut().unwrap().remove("text");
    service["message"]["forum_topic_created"] = json!({"name": "A"});
    scene.deliver(service).await;
    scene
        .deliver(json!({"update_id": 8, "message": {"unexpected": true}}))
        .await;
    scene
        .deliver(json!({"update_id": 9, "callback_query": {"id": "1", "from": {"id": STRANGER}}}))
        .await;
    assert_eq!(scene.status().await["pairedUserId"], OWNER);
    assert_eq!(scene.bot.sent().len(), 1);

    // The owner is answered, whatever they send.
    scene.deliver(message(10, OWNER, "private", "hello")).await;
    scene
        .bot
        .wait_sent(OWNER, "This isn't a thread's topic")
        .await;
    let mut photo = message(11, OWNER, "private", "x");
    photo["message"].as_object_mut().unwrap().remove("text");
    photo["message"]["photo"] = json!([]);
    scene.deliver(photo).await;
    scene.bot.wait_sent(OWNER, "aren't supported").await;

    let error = scene
        .rpc
        .call("kiln.telegram.configure", json!({"action": "beginPairing"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Unpair"), "{error}");
}

#[tokio::test]
async fn a_code_expires_after_ten_minutes() {
    let mut scene = Scene::connected().await;
    let code = scene.code().await;
    scene.clock.advance(TimeDelta::minutes(10));
    scene.deliver(message(1, OWNER, "private", &code)).await;
    let status = scene.status().await;
    assert_eq!(status["pairedUserId"], Value::Null);
    assert_eq!(status["pairingCode"], Value::Null);

    let fresh = scene.code().await;
    assert_ne!(fresh, code);
    scene.clock.advance(TimeDelta::minutes(9));
    scene.deliver(message(2, OWNER, "private", &fresh)).await;
    assert_eq!(scene.status().await["pairedUserId"], OWNER);
}

#[tokio::test]
async fn wrong_guesses_use_up_the_code() {
    let mut scene = Scene::connected().await;
    let code = scene.code().await;
    // Chatter and a bare /start are not guesses.
    scene.deliver(message(1, OWNER, "private", "hello")).await;
    scene.deliver(message(2, OWNER, "private", "/start")).await;
    for id in 3..11 {
        let guess = if id % 2 == 0 {
            "/start nope"
        } else {
            "AAAAAAAAAAAAAAAA"
        };
        scene.deliver(message(id, STRANGER, "private", guess)).await;
    }
    scene.deliver(message(11, OWNER, "private", &code)).await;
    let status = scene.status().await;
    assert_eq!(status["pairedUserId"], Value::Null);
    assert_eq!(status["pairingCode"], Value::Null);
    assert!(scene.bot.sent().is_empty());
}

#[tokio::test]
async fn topic_mode_that_cannot_be_turned_on_is_explained() {
    let mut scene = Scene::new().await;
    scene.bot.lock_topics_off();
    let status = scene.connect(TOKEN).await;
    assert_eq!(status["topicsEnabled"], false);
    assert!(status["problem"].as_str().unwrap().contains("@BotFather"));

    let error = scene
        .rpc
        .call("kiln.telegram.configure", json!({"action": "beginPairing"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("@BotFather"), "{error}");
    assert_eq!(scene.status().await["pairingCode"], Value::Null);

    scene.bot.enable_topics();
    assert_eq!(scene.code().await.len(), 16);
    assert_eq!(scene.status().await["problem"], Value::Null);
}

#[tokio::test]
async fn revoking_takes_effect_at_once() {
    let mut scene = Scene::paired().await;
    let status = scene.configure(json!({"action": "unpair"})).await;
    assert_eq!(status["pairedUserId"], Value::Null);
    scene.deliver(message(2, OWNER, "private", "hello")).await;
    assert_eq!(scene.bot.sent().len(), 1);
    scene
        .rpc
        .call("kiln.telegram.configure", json!({"action": "test"}))
        .await
        .unwrap_err();

    // Another token, another bot: the pairing does not carry over, nor does a pending code.
    let code = scene.code().await;
    scene.bot.push(message(3, OWNER, "private", &code));
    scene
        .status_until("paired", |s| s["pairedUserId"] == OWNER)
        .await;
    let status = scene.connect(OTHER_TOKEN).await;
    assert_eq!(status["botName"], "Other Test");
    assert_eq!(status["pairedUserId"], Value::Null);

    scene.connect(TOKEN).await;
    scene.code().await;
    let status = scene.configure(json!({"action": "remove"})).await;
    assert_eq!(status["botName"], Value::Null);
    assert_eq!(status["pairingCode"], Value::Null);
    let secrets = std::fs::read_dir(scene.harness.home.path().join("secrets"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default())
        .filter(|secret| secret.contains("kiln-token"))
        .count();
    assert_eq!(secrets, 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let polls = scene.bot.calls("getUpdates").len();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(scene.bot.calls("getUpdates").len(), polls);
}

#[tokio::test]
async fn sends_a_test_message_and_changes_mode() {
    let mut scene = Scene::paired().await;
    scene.configure(json!({"action": "test"})).await;
    scene.bot.wait_sent(OWNER, "Test message").await;

    let status = scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    assert_eq!(status["mode"], "alertsOnly");
    assert_eq!(status["pairedUserId"], OWNER);
    scene.deliver(message(2, OWNER, "private", "/new")).await;
    scene
        .bot
        .wait_sent(OWNER, "takes no messages or commands")
        .await;
}

#[tokio::test]
async fn pairing_and_the_offset_survive_a_restart() {
    let scene = Scene::paired().await;
    let hello = message(2, OWNER, "private", "hello");
    scene.deliver(hello.clone()).await;
    scene
        .bot
        .wait_sent(OWNER, "This isn't a thread's topic")
        .await;

    let before = scene.bot.calls("getUpdates").len();
    let mut scene = scene.restart().await;
    assert_eq!(scene.status().await["pairedUserId"], OWNER);
    scene.bot.redeliver(vec![hello]);
    scene.deliver(message(3, OWNER, "private", "again")).await;
    assert_eq!(scene.bot.calls("getUpdates")[before].payload["offset"], 3);
    scene
        .status_until("healthy", |s| s["problem"].is_null())
        .await;
    for _ in 0..300 {
        if scene.bot.sent().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(scene.bot.sent().len(), 3, "{:?}", scene.bot.sent());
}

#[tokio::test]
async fn a_week_old_offset_does_not_swallow_new_updates() {
    let scene = Scene::paired().await;
    scene.deliver(message(900, OWNER, "private", "hello")).await;
    let mut scene = {
        let home = scene.harness.stop().await;
        scene.clock.advance(TimeDelta::days(8));
        let harness = start(
            &scene.bot,
            &FakeProvider::default(),
            &scene.clock,
            &Default::default(),
            home,
        )
        .await;
        let rpc = harness.rpc().await;
        Scene {
            harness,
            rpc,
            bot: scene.bot,
            clock: scene.clock,
        }
    };
    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    scene.bot.push(message(5, OWNER, "private", "hello"));
    scene.bot.wait_sent(OWNER, "alerts-only").await;
}

#[tokio::test]
async fn failures_show_in_the_status_and_recover() {
    let mut scene = Scene::connected().await;

    scene
        .bot
        .fail("getUpdates", json!({"ok": false, "error_code": 409}));
    scene.problem("Another process").await;
    scene.bot.recover("getUpdates");
    scene.healthy().await;

    scene
        .bot
        .fail("getUpdates", json!({"ok": false, "error_code": 502}));
    scene.problem("Could not reach").await;
    // The rest of the server carries on.
    scene.rpc.ok("server.getConfig", json!({})).await;
    scene.bot.recover("getUpdates");
    scene.healthy().await;

    scene.bot.reply(
        "getUpdates",
        json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 1}}),
    );
    scene.problem("limiting").await;
    scene.healthy().await;

    scene
        .bot
        .fail("getUpdates", json!({"ok": false, "error_code": 401}));
    scene.problem("rejected the bot token").await;
}

#[tokio::test]
async fn a_send_waits_out_a_rate_limit() {
    let mut scene = Scene::paired().await;
    scene.bot.reply(
        "sendMessage",
        json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 1}}),
    );
    let started = std::time::Instant::now();
    scene.configure(json!({"action": "test"})).await;
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(scene.bot.calls("sendMessage").len(), 3);
}

#[tokio::test]
async fn an_unreachable_api_does_not_stop_the_server_starting() {
    let scene = Scene::paired().await;
    let home = scene.harness.stop().await;
    let harness = Harness::start_fake_in_with(home, &FakeProvider::default(), |options| {
        options.telegram.api_base = "http://127.0.0.1:1".into();
    })
    .await;
    let mut rpc = harness.rpc().await;
    let mut status = Value::Null;
    for _ in 0..300 {
        status = rpc.ok("kiln.telegram.status", json!({})).await;
        if !status["problem"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        status["problem"]
            .as_str()
            .unwrap()
            .contains("Could not reach"),
        "{status}"
    );
    assert!(!status.to_string().contains(TOKEN));
    tokio::time::timeout(Duration::from_secs(3), harness.stop())
        .await
        .expect("shutdown does not wait for Telegram");
}

#[tokio::test]
async fn a_client_without_access_write_gets_nothing() {
    let scene = Scene::connected().await;
    let scopes: Vec<_> = AuthScope::STANDARD
        .iter()
        .copied()
        .filter(|scope| *scope != AuthScope::AccessWrite)
        .collect();
    let mut limited = scene.harness.rpc_with(Some(scopes)).await;
    for (method, payload) in [
        ("kiln.telegram.status", json!({})),
        ("kiln.telegram.connect", json!({"token": OTHER_TOKEN})),
        ("kiln.telegram.configure", json!({"action": "beginPairing"})),
        ("kiln.telegram.configure", json!({"action": "remove"})),
    ] {
        let error = limited.call(method, payload).await.unwrap_err();
        assert!(
            error.to_string().contains("access:write"),
            "{method}: {error}"
        );
    }
}

#[tokio::test]
async fn users_are_not_left_able_to_create_topics() {
    let mut scene = Scene::new().await;
    scene.bot.enable_topics();
    scene.bot.allow_user_topics();
    scene.connect(TOKEN).await;
    assert!(!scene.bot.users_can_create_topics(), "on connecting");

    scene.bot.allow_user_topics();
    let code = scene.code().await;
    assert!(!scene.bot.users_can_create_topics(), "on pairing");
    scene.bot.push(message(1, OWNER, "private", &code));
    scene.bot.wait_sent(OWNER, "paired").await;

    scene.bot.allow_user_topics();
    let scene = scene.restart().await;
    support::telegram::until(|| !scene.bot.users_can_create_topics()).await;
}

#[tokio::test]
async fn a_bot_that_cannot_stop_users_creating_topics_still_works() {
    let mut scene = Scene::new().await;
    scene.bot.enable_topics();
    scene.bot.allow_user_topics();
    scene
        .bot
        .fail("setMySettings", json!({"ok": false, "error_code": 502}));
    let status = scene.connect(TOKEN).await;
    assert_eq!(status["problem"], Value::Null);
    assert_eq!(scene.code().await.len(), 16);
    let mut scene = scene.restart().await;
    let before = scene.bot.calls("setMySettings").len();
    support::telegram::until(|| scene.bot.calls("setMySettings").len() >= before).await;
    assert_eq!(scene.status().await["problem"], Value::Null);
}

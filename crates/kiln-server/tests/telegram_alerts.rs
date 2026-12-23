//! Thread alerts in Telegram topics, end to end: the scripted provider on one side and the
//! fake Bot API on the other.

mod support;

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use kiln_providers::events::{ProviderEvent, TurnItemKind};
use kiln_store::ManualClock;
use serde_json::{Value, json};
use support::{
    Harness,
    fake_provider::*,
    fake_telegram::{FIRST_TOPIC, FakeTelegram, TOKEN, message, press},
    init_repo,
    mcp::Mcp,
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
        options.telegram.conflict_retry = Duration::from_millis(100);
    })
    .await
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

    async fn configure(&mut self, action: Value) {
        self.rpc.ok("kiln.telegram.configure", action).await;
    }

    async fn status_problem(&mut self) -> Value {
        self.rpc.ok("kiln.telegram.status", json!({})).await["problem"].clone()
    }

    async fn restart(mut self) -> Self {
        let home = self.harness.stop().await;
        self.harness = start(&self.bot, &self.fake, &self.clock, home).await;
        self.rpc = self.harness.rpc().await;
        self
    }

    async fn dispatch(&mut self, command: Value) {
        self.rpc.ok("orchestration.dispatchCommand", command).await;
    }

    async fn rename(&mut self, thread: &str, title: &str) {
        self.dispatch(
            json!({"type": "thread.metadata.update", "commandId": format!("name-{title}"),
                             "threadId": thread, "title": title}),
        )
        .await;
    }

    async fn answer(&mut self, thread: &str, request: &str) {
        self.dispatch(json!({"type": "runtime-request.respond",
                             "commandId": format!("answer-{request}"), "threadId": thread,
                             "requestId": request, "decision": "accept"}))
            .await;
    }

    /// Waits until the thread's shell satisfies `done`.
    async fn shell(
        &self,
        thread: &str,
        done: impl Fn(&kiln_protocol::orchestration::ThreadShell) -> bool,
    ) {
        let id = kiln_protocol::ids::ThreadId::new(thread);
        let store = self.harness.server.orchestrator().store();
        until(|| {
            store
                .thread_shell(&id)
                .unwrap()
                .is_some_and(|shell| done(&shell))
        })
        .await;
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

    async fn launch(&mut self, title: &str) -> String {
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

    /// The first message in a topic that contains `part`, as `(topic, text)`.
    async fn alert(&self, part: &str) -> (i64, String) {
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
}

async fn until(mut ready: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out");
}

/// A turn that asks one question of the given text and waits.
fn asks(ctx: &TurnCtx, request: &str, text: &str) -> Vec<Step> {
    let mut steps = vec![turn_running(ctx)];
    let mut asked = ask_question(ctx, request);
    let Step::Emit(ProviderEvent::TurnItemUpdated { turn_item }) = &mut asked[1] else {
        panic!("the question item");
    };
    let TurnItemKind::UserInputRequest { questions, .. } = &mut turn_item.kind else {
        panic!("a question");
    };
    questions[0].question = text.into();
    steps.extend(asked);
    steps
}

fn down() -> Value {
    json!({"ok": false, "error_code": 502})
}

#[tokio::test]
async fn an_approval_gets_a_topic_named_after_the_thread() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| approval_then_reply(ctx, "req-1", "done"));
    scene.launch("Clean the build").await;

    let (topic, text) = scene.alert("Needs approval").await;
    assert_eq!(topic, FIRST_TOPIC);
    assert!(
        text.starts_with("Clean the build\nNeeds approval"),
        "{text}"
    );
    assert!(text.contains("<pre>rm -rf build</pre>"), "{text}");
    assert_eq!(
        scene.bot.topics(),
        [("Clean the build".into(), FIRST_TOPIC)]
    );
}

#[tokio::test]
async fn a_question_shows_what_is_asked_and_alerts_only_shows_the_reason() {
    let mut scene = Scene::paired().await;
    scene.fake.script(|ctx| asks(ctx, "q1", "Ship <it>?"));
    scene.launch("Full").await;
    let (_, text) = scene.alert("Has a question").await;
    assert_eq!(
        text,
        "Full\nHas a question\n\nReview: Ship &lt;it&gt;?\n\n• Post: Publish the draft\n\n\
         <pre>Full proposed text</pre>"
    );

    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    scene
        .fake
        .script(|ctx| asks(ctx, "q2", "A private question"));
    scene.launch("Quiet").await;
    let (_, text) = scene.alert("Quiet").await;
    assert_eq!(text, "Quiet\nHas a question");
}

#[tokio::test]
async fn switching_to_alerts_only_drops_content_that_was_not_sent() {
    let mut scene = Scene::paired().await;
    scene.bot.fail("sendMessage", down());
    scene
        .fake
        .script(|ctx| asks(ctx, "q1", "A private question"));
    scene.launch("Held").await;
    scene.alert("A private question").await;

    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    let attempts = scene.bot.in_topics().len();
    scene.bot.recover("sendMessage");
    let sent = scene.settled().await;
    assert_eq!(sent[attempts..], ["Held\nHas a question"]);
}

#[tokio::test]
async fn completions_failures_and_usage_limits_alert_and_completions_can_be_off() {
    let mut scene = Scene::paired().await;
    scene.launch("Done").await;
    let (_, text) = scene.alert("Completed").await;
    assert_eq!(text, "Done\nCompleted\n\nok");

    scene.fake.script(|ctx| {
        let mut steps = usage_limited(ctx, "2099-01-01T00:00:00.000Z");
        steps.truncate(1);
        steps.push(terminal(ctx, kiln_providers::events::TurnStatus::Failed));
        steps
    });
    scene.launch("Broken").await;
    let (_, text) = scene.alert("Broken\nFailed").await;
    assert!(text.starts_with("Broken\nFailed"), "{text}");

    scene
        .fake
        .script(|ctx| usage_limited(ctx, "2099-01-01T00:00:00.000Z"));
    scene.launch("Limited").await;
    let (_, text) = scene.alert("Hit a usage limit").await;
    assert!(text.contains("rate limit reached"), "{text}");
    assert!(text.contains("Resets at 2099-01-01"), "{text}");

    let status = scene
        .rpc
        .ok(
            "kiln.telegram.configure",
            json!({"action": "setCompletionAlerts", "enabled": false}),
        )
        .await;
    assert_eq!(status["completionAlerts"], false);
    let thread = scene.launch("Unheard").await;
    scene
        .shell(&thread, |shell| {
            shell.latest_run_completed_at.flatten().is_some()
        })
        .await;
    let sent = scene.settled().await;
    assert_eq!(sent.len(), 3, "{sent:?}");
}

#[tokio::test]
async fn a_secret_request_says_to_open_kiln_and_nothing_of_itself() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| vec![turn_running(ctx), Step::Gate("never".into())]);
    scene.launch("Deploy").await;
    until(|| !scene.fake.turns().is_empty()).await;
    let asked = request_secret(&scene.fake);
    let (_, text) = scene.alert("Needs a secret").await;
    assert_eq!(
        text,
        "Deploy\nNeeds a secret\n\nOpen Kiln to see and answer this."
    );
    asked.abort();
}

#[tokio::test]
async fn a_guest_message_alerts() {
    let mut scene = Scene::paired().await;
    let thread = scene.launch("Shared").await;
    scene.alert("Completed").await;
    // Kiln's server makes none itself; a T3 server's thread can carry them.
    share_with_a_guest_message(&scene, &thread);
    scene.rename(&thread, "Shared with a guest").await;
    let (_, text) = scene.alert("Has a guest message").await;
    assert_eq!(
        text,
        "Shared with a guest\nHas a guest message\n\nCould you look?"
    );
}

#[tokio::test]
async fn a_topic_follows_the_threads_name_and_is_made_again_when_deleted() {
    let mut scene = Scene::paired().await;
    let thread = scene.launch("First name").await;
    let (topic, _) = scene.alert("Completed").await;

    scene.rename(&thread, "Second name").await;
    let renamed = scene
        .bot
        .wait_for("editForumTopic", |p| p["name"] == "Second name")
        .await;
    assert_eq!(renamed["message_thread_id"], topic);

    // Deleted by the user: the next alert finds out and makes another.
    scene.bot.delete_topic(topic);
    scene.fake.script(|ctx| asks(ctx, "q1", "Again?"));
    scene
        .dispatch(
            json!({"type": "message.dispatch", "commandId": "more", "threadId": thread,
                         "messageId": "more", "text": "more", "attachments": [],
                         "dispatchMode": {"type": "start_immediately"},
                         "createdBy": "user", "creationSource": "web"}),
        )
        .await;
    scene
        .bot
        .wait_for("sendMessage", |p| {
            p["message_thread_id"] == FIRST_TOPIC + 1
                && p["text"].as_str().unwrap().contains("Again?")
        })
        .await;
    assert_eq!(scene.bot.topics()[1].0, "Second name");
}

#[tokio::test]
async fn a_message_that_lands_outside_its_deleted_topic_is_removed_and_resent() {
    let mut scene = Scene::paired().await;
    scene.bot.misroute_deleted_topics();
    scene.bot.delete_topic(FIRST_TOPIC);
    scene.launch("Astray").await;
    scene
        .bot
        .wait_for("sendMessage", |p| p["message_thread_id"] == FIRST_TOPIC + 1)
        .await;
    scene.bot.wait_for("deleteMessage", |_| true).await;
}

#[tokio::test]
async fn a_long_question_is_split_and_rejected_formatting_is_sent_plain() {
    let mut scene = Scene::paired().await;
    let code = format!("```sh\n{}```", "echo <line>\n".repeat(250));
    let question = format!("{}\n\n{code}", "word ".repeat(400));
    scene.bot.reply(
        "sendMessage",
        json!({"ok": false, "error_code": 400, "description": "Bad Request: can't parse entities"}),
    );
    scene.fake.script(move |ctx| asks(ctx, "q1", &question));
    scene.launch("Long").await;
    scene.alert("Full proposed text").await;

    let calls: Vec<_> = scene
        .bot
        .calls("sendMessage")
        .into_iter()
        .filter(|call| call.payload["message_thread_id"].is_i64())
        .map(|call| call.payload)
        .collect();
    let [refused, plain, rest] = &calls[..] else {
        panic!("{calls:#?}");
    };
    assert_eq!(refused["parse_mode"], "HTML");
    assert_eq!(plain["parse_mode"], Value::Null);
    assert!(
        plain["text"]
            .as_str()
            .unwrap()
            .starts_with("Long\nHas a question")
    );
    let rest = rest["text"].as_str().unwrap();
    assert!(
        rest.starts_with("<pre><code class=\"language-sh\">echo &lt;line&gt;"),
        "{rest}"
    );
    assert!(rest.contains("echo &lt;line&gt;</code></pre>"), "{rest}");
}

#[tokio::test]
async fn a_rate_limited_alert_waits_as_long_as_telegram_says() {
    let mut scene = Scene::paired().await;
    scene.bot.reply(
        "sendMessage",
        json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 2}}),
    );
    let started = std::time::Instant::now();
    scene.launch("Patient").await;
    until(|| scene.bot.in_topics().len() == 1).await;
    let refused = std::time::Instant::now();
    until(|| scene.bot.in_topics().len() == 2).await;
    assert!(
        refused.elapsed() >= Duration::from_millis(1900),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(scene.settled().await.len(), 2);
}

#[tokio::test]
async fn after_an_outage_only_what_still_applies_is_sent() {
    let mut scene = Scene::paired().await;
    scene.bot.fail("createForumTopic", down());
    scene
        .fake
        .script(|ctx| approval_then_reply(ctx, "req-1", "done"));
    let answered = scene.launch("Answered meanwhile").await;
    scene.bot.wait_for("createForumTopic", |_| true).await;
    scene.fake.script(|ctx| asks(ctx, "q1", "Still here?"));
    scene.launch("Still waiting").await;
    scene.answer(&answered, "req-1").await;
    scene
        .shell(&answered, |shell| shell.pending_runtime_request.is_none())
        .await;
    scene.bot.recover("createForumTopic");

    scene.alert("Still here?").await;
    let sent = scene.settled().await;
    assert!(
        sent.iter().any(|text| text.contains("Still here?")),
        "{sent:?}"
    );
    assert!(
        !sent.iter().any(|text| text.contains("Needs approval")),
        "{sent:?}"
    );
    assert_eq!(scene.status_problem().await, Value::Null);
}

#[tokio::test]
async fn a_request_is_announced_once_and_completions_from_before_startup_stay_silent() {
    let mut scene = Scene::paired().await;
    scene.launch("Old news").await;
    scene.alert("Completed").await;
    scene.configure(json!({"action": "unpair"})).await;
    scene.launch("Finished while unpaired").await;
    until(|| scene.fake.turns().len() == 2).await;
    scene.fake.script(|ctx| {
        let mut steps = asks(ctx, "q1", "Once?");
        steps.push(Step::Gate("never".into()));
        steps
    });
    scene.launch("Asked while unpaired").await;

    // Pairing again sends what is still waiting, and nothing that finished.
    let status = scene
        .rpc
        .ok("kiln.telegram.configure", json!({"action": "beginPairing"}))
        .await;
    scene.bot.push(message(
        2,
        OWNER,
        "private",
        status["pairingCode"].as_str().unwrap(),
    ));
    scene.alert("Once?").await;
    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    let thread_count = scene.settled().await.len();
    assert_eq!(thread_count, 2);

    let scene = scene.restart().await;
    assert_eq!(scene.settled().await.len(), 2);
}

/// A restart interrupts live runs and cancels what they asked, so no request made through a
/// provider outlives one. The state is seeded instead: written past the server's event bus,
/// so only the sweep at startup can find it.
#[tokio::test]
async fn a_pending_request_that_was_never_sent_is_sent_at_startup() {
    let mut scene = Scene::paired().await;
    let thread = scene.launch("Deploy").await;
    scene.alert("Completed").await;
    seed_pending_approval(&scene, &thread);
    assert_eq!(scene.settled().await.len(), 1);

    let scene = scene.restart().await;
    let (_, text) = scene.alert("Needs approval").await;
    assert_eq!(
        text,
        "Deploy\nNeeds approval\n\nOpen Kiln to see and answer this."
    );
    assert_eq!(scene.settled().await.len(), 2);
}

#[tokio::test]
async fn a_subagents_request_is_reported_in_its_parents_topic() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| vec![turn_running(ctx), Step::Gate("never".into())]);
    scene.launch("Parent").await;
    until(|| !scene.fake.turns().is_empty()).await;
    scene
        .fake
        .script(|ctx| asks(ctx, "child-q", "From the child?"));
    let config = scene.fake.opened()[0].mcp.clone().unwrap();
    let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
    mcp.tool(
        "delegate_task",
        json!({"task": "look into it", "title": "Child", "clientRequestId": "d1"}),
    )
    .await
    .unwrap();
    let (_, text) = scene.alert("From the child?").await;
    assert!(text.starts_with("Parent\nHas a question"), "{text}");
    assert_eq!(scene.bot.topics(), [("Parent".into(), FIRST_TOPIC)]);
}

#[tokio::test]
async fn only_the_owners_button_presses_are_answered() {
    let scene = Scene::paired().await;
    scene.bot.push(press(2, 6666, "x"));
    scene.bot.push(press(3, OWNER, "x"));
    scene.bot.handled(3).await;
    let answered = scene.bot.calls("answerCallbackQuery");
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0].payload["callback_query_id"], "3");
}

/// The running agent asks for a secret, over MCP as a real one does.
fn request_secret(fake: &FakeProvider) -> tokio::task::JoinHandle<()> {
    let config = fake.opened()[0].mcp.clone().unwrap();
    tokio::spawn(async move {
        let mut mcp = Mcp::connect(&config.endpoint, &config.authorization_header).await;
        let _ = mcp
            .tool(
                "request_secret",
                json!({"label": "Deploy key", "reason": "A private reason"}),
            )
            .await;
    })
}

fn share_with_a_guest_message(scene: &Scene, thread: &str) {
    use kiln_protocol::{ids::ThreadId, orchestration::*};
    let id = ThreadId::new(thread);
    let store = scene.harness.server.orchestrator().store();
    let mut app = store.thread_projection(&id).unwrap().unwrap().thread;
    app.guest_share = Some(Some(json!({"messages": [
        {"id": "guest-1", "status": "pending", "text": "Could you look?"}
    ]})));
    let event: DomainEvent = serde_json::from_value(json!({
        "id": "guest-event", "threadId": thread, "occurredAt": app.updated_at,
        "type": "thread.guest-share-updated", "payload": app,
    }))
    .unwrap();
    commit(store, event);
}

fn seed_pending_approval(scene: &Scene, thread: &str) {
    use kiln_protocol::{ids::ThreadId, orchestration::DomainEvent};
    let id = ThreadId::new(thread);
    let store = scene.harness.server.orchestrator().store();
    let projection = store.thread_projection(&id).unwrap().unwrap();
    let at = projection.updated_at;
    let event: DomainEvent = serde_json::from_value(json!({
        "id": "seeded-request", "threadId": thread, "occurredAt": at,
        "type": "runtime-request.updated", "payload": {
            "id": "left-over", "nodeId": projection.nodes[0].id, "providerTurnId": null,
            "nativeRequestRef": null, "kind": "command", "status": "pending",
            "responseCapability": {"type": "message"}, "createdAt": at, "resolvedAt": null,
        },
    }))
    .unwrap();
    commit(store, event);
}

fn commit(store: &kiln_store::Store, event: kiln_protocol::orchestration::DomainEvent) {
    store
        .commit(kiln_store::Commit {
            command_receipt: None,
            events: vec![kiln_store::NewEvent::Thread(event)],
            effects: Vec::new(),
            cancel_effects: Vec::new(),
        })
        .unwrap();
}

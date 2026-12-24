//! Thread alerts in Telegram topics, end to end: the scripted provider on one side and the
//! fake Bot API on the other.

mod support;

use std::time::Duration;

use kiln_providers::events::ApprovalDecision;
use kiln_providers::events::{
    ItemStatus, PrivateDetails, ProviderEvent, RequestKind, TurnItemKind,
};
use serde_json::{Value, json};
use support::{
    fake_provider::*,
    fake_telegram::{FIRST_TOPIC, OTHER_TOKEN, TOKEN, message, press},
    mcp::Mcp,
    telegram::{OWNER, Scene, keyboard, labels, until},
};

impl Scene {
    async fn status_problem(&mut self) -> Value {
        self.rpc.ok("kiln.telegram.status", json!({})).await["problem"].clone()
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

fn asks_several(ctx: &TurnCtx, request: &str) -> Vec<Step> {
    let mut steps = asks(ctx, request, "Which colours?");
    let Step::Emit(ProviderEvent::TurnItemUpdated { turn_item }) = &mut steps[2] else {
        panic!("the question item");
    };
    let TurnItemKind::UserInputRequest { questions, .. } = &mut turn_item.kind else {
        panic!("a question");
    };
    let mut second = questions[0].clone();
    second.id = "name".into();
    second.question = "What should it be called?".into();
    second.options.clear();
    questions[0].id = "colours".into();
    questions[0].multi_select = true;
    questions[0].options[0].label = "Red".into();
    questions[0].options[0].value = Some("red".into());
    questions[0].options[0].description = "Warm".into();
    let mut blue = questions[0].options[0].clone();
    blue.label = "Blue".into();
    blue.value = Some("blue".into());
    blue.description = "Cool".into();
    questions[0].options.push(blue);
    questions.push(second);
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
    let (topic, text) = scene.alert("Has a question").await;
    assert_eq!(
        text,
        "Full\nHas a question\n\nReview: Ship &lt;it&gt;?\n\n• Post: Publish the draft\n\n\
         <pre>Full proposed text</pre>"
    );
    let buttons = scene.buttons("Ship &lt;it&gt;?").await;

    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    assert_eq!(
        scene.tap(2, &buttons[0].1).await,
        "That button no longer works."
    );
    scene.type_in_topic(3, topic, "Post");
    scene
        .bot
        .wait_sent(OWNER, "Kiln is in alerts-only mode")
        .await;
    assert!(scene.fake.responses().is_empty());
    scene
        .fake
        .script(|ctx| asks(ctx, "q2", "A private question"));
    scene.launch("Quiet").await;
    let (_, text) = scene.alert("Quiet").await;
    assert_eq!(text, "Quiet\nHas a question");
    assert!(scene.buttons("Quiet\nHas a question").await.is_empty());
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
    scene.bot.wait_for("deleteMessage", |_| true).await;
    // Sends are a second apart, so the whole exchange outlasts one wait.
    scene
        .bot
        .wait_for("sendMessage", |p| p["message_thread_id"] == FIRST_TOPIC + 1)
        .await;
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
async fn a_tap_is_answered_while_messages_wait_out_a_rate_limit() {
    let mut scene = Scene::paired().await;
    scene.fake.script(|ctx| asks_several(ctx, "pick"));
    scene.launch("Colours").await;
    let buttons = scene.buttons("Which colours?").await;
    let sent = scene.bot.calls("sendMessage").len();
    scene.bot.fail(
        "sendMessage",
        json!({"ok": false, "error_code": 429, "parameters": {"retry_after": 600}}),
    );
    scene.launch("Rate limited").await;
    until(|| scene.bot.calls("sendMessage").len() > sent).await;

    assert_eq!(scene.tap(2, &buttons[0].1).await, "Selected: Red");
    scene.bot.handled(2).await;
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
    let finished = scene.launch("Finished while unpaired").await;
    // Finished, not only started: a run that ends after pairing is news.
    scene
        .shell(&finished, |shell| {
            shell.latest_run_completed_at.flatten().is_some()
        })
        .await;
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

/// A turn that asks to use a tool and waits: the tool's own item, then the approval of it.
fn wants(ctx: &TurnCtx, request: &str, kind: TurnItemKind, prompt: &str) -> Vec<Step> {
    let mut steps = approval_then_reply(ctx, request, "done");
    let Step::Emit(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = &mut steps[1] else {
        panic!("the request");
    };
    runtime_request.private = native_input(&kind);
    let request_kind = match &kind {
        TurnItemKind::FileChange { .. } => RequestKind::FileChange,
        _ => RequestKind::Command,
    };
    runtime_request.kind = request_kind;
    let Step::Emit(ProviderEvent::TurnItemUpdated { turn_item }) = &mut steps[2] else {
        panic!("the approval item");
    };
    let TurnItemKind::ApprovalRequest {
        request_kind: kind_of_item,
        prompt: shown,
        ..
    } = &mut turn_item.kind
    else {
        panic!("an approval");
    };
    *kind_of_item = request_kind;
    *shown = Some(prompt.into());
    let mut tool = turn_item.clone();
    tool.id = format!("call-{request}");
    tool.native_item_ref = Some(request.into());
    tool.status = ItemStatus::Running;
    tool.title = Some(
        match &kind {
            TurnItemKind::FileChange { old_str: None, .. } => "Write",
            TurnItemKind::FileChange { .. } => "Edit",
            _ => "Bash",
        }
        .into(),
    );
    tool.kind = kind;
    steps.insert(
        1,
        Step::Emit(ProviderEvent::TurnItemUpdated { turn_item: tool }),
    );
    steps
}

/// What Claude's approval callback would carry for this call.
fn native_input(kind: &TurnItemKind) -> Option<PrivateDetails> {
    let (tool, input) = match kind {
        TurnItemKind::CommandExecution { input, .. } => ("Bash", json!({"command": input})),
        TurnItemKind::FileChange {
            file_name,
            old_str: Some(old),
            new_str: Some(new),
            ..
        } => (
            "Edit",
            json!({"file_path": file_name, "old_string": old, "new_string": new}),
        ),
        TurnItemKind::FileChange {
            file_name,
            new_str: Some(new),
            ..
        } => ("Write", json!({"file_path": file_name, "content": new})),
        _ => return None,
    };
    Some(PrivateDetails::ClaudeTool {
        tool: tool.into(),
        input,
    })
}

fn command(ctx: &TurnCtx, request: &str, command: &str) -> Vec<Step> {
    let kind = TurnItemKind::CommandExecution {
        input: command.into(),
        output: None,
        exit_code: None,
    };
    wants(ctx, request, kind, command)
}

impl Scene {
    /// Waits for the server to note which message has the buttons: it does that only once
    /// Telegram has answered the send, and a restart in between would forget it.
    async fn recorded(&self, thread: &str) {
        let id = kiln_protocol::ids::ThreadId::new(thread);
        let store = self.harness.server.orchestrator().store();
        until(|| {
            !store
                .telegram_prompts(123456, OWNER, &id)
                .unwrap()
                .is_empty()
        })
        .await;
    }

    /// The text a message is rewritten to, which must leave it without buttons.
    async fn rewritten(&self, part: &str) -> String {
        let edit = self
            .bot
            .wait_for("editMessageText", |p| {
                p["text"].as_str().is_some_and(|text| text.contains(part))
            })
            .await;
        assert_eq!(keyboard(&edit), [], "{edit}");
        edit["text"].as_str().unwrap().to_owned()
    }

    fn decisions(&self) -> Vec<Option<ApprovalDecision>> {
        self.fake
            .responses()
            .into_iter()
            .map(|response| response.decision)
            .collect()
    }
}

#[tokio::test]
async fn an_option_answers_a_question_with_remote_approvals_off() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| asks(ctx, "pick", "Publish the draft?"));
    scene.launch("Review").await;

    let buttons = scene.buttons("Publish the draft?").await;
    assert_eq!(labels(&buttons), ["Post"]);
    assert!(buttons[0].1.len() <= 64);
    assert_eq!(scene.tap(2, &buttons[0].1).await, "Answered.");
    until(|| !scene.fake.responses().is_empty()).await;
    assert_eq!(
        scene.fake.responses()[0].answers,
        json!({"post": "Post"}).as_object().cloned()
    );
    scene.rewritten("Answered.").await;
    assert_eq!(
        scene.tap(3, &buttons[0].1).await,
        "This question is no longer pending."
    );
    assert_eq!(scene.fake.responses().len(), 1);
}

#[tokio::test]
async fn typed_text_answers_the_question_even_while_new_waits_in_the_same_topic() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| asks(ctx, "pick", "Publish the draft?"));
    scene.launch("Review").await;

    let (topic, _) = scene.alert("Publish the draft?").await;
    scene.type_in_topic(2, topic, "/help");
    scene
        .bot
        .wait_sent(OWNER, "/stop — Stop the current run")
        .await;
    assert!(scene.fake.responses().is_empty());

    scene.type_in_topic(3, topic, "/new");
    let projects = scene.buttons("Which project?").await;
    let (_, project) = projects.iter().find(|(label, _)| label == "Demo").unwrap();
    let mut picked = press(4, OWNER, project);
    picked["callback_query"]["message"]["message_thread_id"] = json!(topic);
    scene.bot.push(picked);
    scene
        .bot
        .wait_for("editMessageText", |p| {
            p["text"] == "Send the prompt for a new thread in Demo."
        })
        .await;

    scene.type_in_topic(5, topic, "Wait until Friday");
    scene.bot.handled(5).await;
    until(|| !scene.fake.responses().is_empty()).await;
    assert_eq!(
        scene.fake.responses()[0].answers,
        json!({"post": "Wait until Friday"}).as_object().cloned()
    );
    scene.rewritten("Answered.").await;
    assert_eq!(scene.fake.turns().len(), 1);
}

#[tokio::test]
async fn revocation_cancels_callback_text_with_question_labels() {
    let mut scene = Scene::paired().await;
    scene.fake.script(|ctx| asks_several(ctx, "pick"));
    scene.launch("Colours").await;
    let buttons = scene.buttons("Which colours?").await;

    let mut send = scene
        .pauses
        .hold(kiln_server::telegram::pauses::CALLBACK_SEND);
    scene.bot.push(press(2, OWNER, &buttons[0].1));
    send.reached().await;
    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;

    let answer = scene
        .bot
        .wait_for("answerCallbackQuery", |p| p["callback_query_id"] == "2")
        .await;
    assert_eq!(
        answer["text"], "",
        "the old callback response carried content"
    );
}

#[tokio::test]
async fn replaying_clear_does_not_clear_a_later_question_selection() {
    let mut scene = Scene::paired().await;
    scene.fake.script(|ctx| asks_several(ctx, "pick"));
    scene.launch("Colours").await;
    let first = scene.buttons("Which colours?").await;

    let clear = press(2, OWNER, &first[3].1);
    scene.bot.push(clear.clone());
    scene.bot.handled(2).await;
    assert_eq!(scene.tap(3, &first[0].1).await, "Selected: Red");
    scene.bot.handled(3).await;
    support::telegram::replay(&scene, clear).await;
    assert_eq!(scene.tap(4, &first[2].1).await, "Answer saved.");
    let (topic, _) = scene.alert("What should it be called?").await;
    scene.type_in_topic(5, topic, "Swatch");
    until(|| !scene.fake.responses().is_empty()).await;
    assert_eq!(
        scene.fake.responses()[0].answers,
        json!({"colours": ["red"], "name": "Swatch"})
            .as_object()
            .cloned()
    );
}

#[tokio::test]
async fn questions_are_asked_in_order_and_submitted_together_after_confirmation() {
    let mut scene = Scene::paired().await;
    scene.fake.script(|ctx| asks_several(ctx, "pick"));
    scene.launch("Colours").await;

    let first = scene.buttons("Which colours?").await;
    assert_eq!(
        labels(&first),
        ["Red", "Blue", "Confirm", "Clear selection"]
    );
    assert!(
        scene
            .bot
            .in_topics()
            .iter()
            .all(|(_, text)| !text.contains("What should it be called?"))
    );
    assert_eq!(scene.tap(2, &first[0].1).await, "Selected: Red");
    assert_eq!(scene.tap(3, &first[1].1).await, "Selected: Red, Blue");
    assert_eq!(scene.tap(4, &first[1].1).await, "Already selected.");
    assert!(scene.fake.responses().is_empty());
    assert_eq!(scene.tap(5, &first[2].1).await, "Answer saved.");

    scene.rewritten("Answer recorded.").await;
    let (topic, _) = scene.alert("What should it be called?").await;
    assert_eq!(
        scene.tap(6, &first[2].1).await,
        "This question is no longer pending."
    );
    assert!(scene.fake.responses().is_empty());
    scene.type_in_topic(7, topic, "Sunset");
    scene.bot.handled(7).await;
    until(|| !scene.fake.responses().is_empty()).await;
    assert_eq!(
        scene.fake.responses()[0].answers,
        json!({"colours": ["red", "blue"], "name": "Sunset"})
            .as_object()
            .cloned()
    );
    scene.rewritten("Answered.").await;
    assert_eq!(scene.fake.turns().len(), 1);
}

#[tokio::test]
async fn answers_and_selections_resume_after_a_restart_if_the_request_survives() {
    let mut scene = Scene::paired().await;
    let thread = scene.launch("Resume").await;
    scene.alert("Completed").await;
    seed_live_questions(&scene, &thread);
    let scene = scene.restart().await;

    let first = scene.buttons("Where?").await;
    assert_eq!(scene.tap(2, &first[0].1).await, "Answer saved.");
    let second = scene.buttons("Which days?").await;
    assert_eq!(scene.tap(3, &second[0].1).await, "Selected: Monday");
    scene.bot.handled(3).await;
    let mut scene = scene.restart().await;

    assert_eq!(scene.tap(4, &second[1].1).await, "Selected: Monday, Friday");
    assert_eq!(scene.tap(5, &second[2].1).await, "Answered.");
    let projection = scene
        .rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert_eq!(
        projection["runtimeRequests"][0]["answers"],
        json!({
            "place": "office", "days": ["Monday", "Friday"]
        })
    );
    scene.rewritten("Answered.").await;
    let questions: Vec<_> = scene
        .settled()
        .await
        .into_iter()
        .filter(|text| text.contains("Has a question"))
        .collect();
    assert_eq!(questions.len(), 2);
}

#[tokio::test]
async fn when_a_question_is_answered_elsewhere_later_text_is_chat() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| question_then_reply(ctx, "pick", "Done"));
    let thread = scene.launch("Elsewhere").await;
    let (topic, _) = scene.alert("Post it?").await;
    let buttons = scene.buttons("Post it?").await;

    scene
        .dispatch(json!({
            "type": "runtime-request.respond", "commandId": "elsewhere", "threadId": thread,
            "requestId": "pick", "answers": {"post": "No"}
        }))
        .await;
    scene.rewritten("Answered.").await;
    assert_eq!(
        scene.tap(2, &buttons[0].1).await,
        "This question is no longer pending."
    );
    scene.type_in_topic(3, topic, "Draft a shorter version");
    scene.bot.handled(3).await;
    until(|| scene.fake.turns().len() == 2).await;
    let projection = scene
        .rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert!(
        projection["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "user" && message["text"] == "Draft a shorter version"
            })
    );
    assert_eq!(scene.fake.responses().len(), 1);
}

#[tokio::test]
async fn stopping_the_run_removes_the_questions_buttons() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| asks(ctx, "pick", "Publish the draft?"));
    let thread = scene.launch("Stop").await;
    let buttons = scene.buttons("Publish the draft?").await;
    scene
        .dispatch(json!({
            "type": "thread.stop", "commandId": "stop", "threadId": thread,
        }))
        .await;
    scene.rewritten("No longer pending.").await;
    assert_eq!(
        scene.tap(2, &buttons[0].1).await,
        "This question is no longer pending."
    );
    assert!(scene.fake.responses().is_empty());
}

#[tokio::test]
async fn one_tap_approves_and_the_message_says_it_was_answered() {
    let mut scene = Scene::approving().await;
    scene
        .fake
        .script(|ctx| command(ctx, "req-1", "rm -rf build"));
    scene.launch("Clean").await;

    let buttons = scene.buttons("rm -rf build").await;
    assert_eq!(labels(&buttons), ["Approve", "Decline"]);
    assert!(
        buttons.iter().all(|(_, data)| data.len() <= 64),
        "{buttons:?}"
    );
    assert_eq!(scene.tap(2, &buttons[0].1).await, "Approved.");
    until(|| !scene.decisions().is_empty()).await;
    assert_eq!(scene.decisions(), [Some(ApprovalDecision::Accept)]);
    let text = scene.rewritten("Answered").await;
    assert!(text.contains("<pre>rm -rf build</pre>"), "{text}");

    // Repeated, with either button: nothing more happens.
    for (update, button) in [(3, 0), (4, 1)] {
        assert_eq!(
            scene.tap(update, &buttons[button].1).await,
            "This request is no longer pending."
        );
    }
    assert_eq!(scene.decisions(), [Some(ApprovalDecision::Accept)]);
}

#[tokio::test]
async fn an_answer_from_another_client_takes_the_buttons_away() {
    let mut scene = Scene::approving().await;
    scene.fake.script(|ctx| command(ctx, "req-1", "make"));
    let thread = scene.launch("Elsewhere").await;
    let buttons = scene.buttons("make").await;
    scene.answer(&thread, "req-1").await;
    scene.rewritten("Answered").await;
    assert_eq!(
        scene.tap(2, &buttons[1].1).await,
        "This request is no longer pending."
    );
    assert_eq!(scene.decisions(), [Some(ApprovalDecision::Accept)]);
}

#[tokio::test]
async fn declining_declines() {
    let mut scene = Scene::approving().await;
    scene.fake.script(|ctx| command(ctx, "req-1", "make"));
    scene.launch("No").await;
    let buttons = scene.buttons("make").await;
    assert_eq!(scene.tap(2, &buttons[1].1).await, "Declined.");
    until(|| !scene.decisions().is_empty()).await;
    assert_eq!(scene.decisions(), [Some(ApprovalDecision::Decline)]);
}

#[tokio::test]
async fn remote_approvals_are_off_until_turned_on_and_taps_are_refused_once_off() {
    let mut scene = Scene::paired().await;
    let status = scene.rpc.ok("kiln.telegram.status", json!({})).await;
    assert_eq!(status["remoteApprovals"], false);
    scene.fake.script(|ctx| command(ctx, "req-1", "make one"));
    scene.launch("Off").await;
    assert_eq!(scene.buttons("make one").await, []);

    scene
        .configure(json!({"action": "setRemoteApprovals", "enabled": true}))
        .await;
    scene.fake.script(|ctx| command(ctx, "req-2", "make two"));
    scene.launch("On").await;
    let buttons = scene.buttons("make two").await;
    scene
        .configure(json!({"action": "setRemoteApprovals", "enabled": false}))
        .await;
    assert_eq!(
        scene.tap(2, &buttons[0].1).await,
        "That button no longer works."
    );
    // Turning them on again does not bring it back.
    scene
        .configure(json!({"action": "setRemoteApprovals", "enabled": true}))
        .await;
    scene.tap(3, &buttons[0].1).await;
    assert_eq!(scene.decisions(), []);
}

#[tokio::test]
async fn alerts_only_has_no_remote_approvals() {
    let mut scene = Scene::approving().await;
    scene.fake.script(|ctx| command(ctx, "req-1", "make"));
    scene.launch("Switched").await;
    let buttons = scene.buttons("make").await;
    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    assert_eq!(
        scene.tap(2, &buttons[0].1).await,
        "That button no longer works."
    );
    let refused = scene
        .rpc
        .call(
            "kiln.telegram.configure",
            json!({"action": "setRemoteApprovals", "enabled": true}),
        )
        .await;
    assert!(refused.is_err(), "{refused:?}");
    scene.fake.script(|ctx| command(ctx, "req-2", "secret"));
    scene.launch("Quiet").await;
    assert_eq!(scene.buttons("Quiet\nNeeds approval").await, []);

    // Back to full content, they are still off and the old button stays dead.
    scene
        .configure(json!({"action": "setMode", "mode": "fullContent"}))
        .await;
    let status = scene.rpc.ok("kiln.telegram.status", json!({})).await;
    assert_eq!(status["remoteApprovals"], false);
    scene.tap(3, &buttons[0].1).await;
    assert_eq!(scene.decisions(), []);
}

#[tokio::test]
async fn unpairing_and_changing_the_token_kill_buttons() {
    for action in ["unpair", "token"] {
        let mut scene = Scene::approving().await;
        scene.fake.script(|ctx| command(ctx, "req-1", "make"));
        scene.launch("Revoked").await;
        let buttons = scene.buttons("make").await;
        if action == "unpair" {
            scene.configure(json!({"action": "unpair"})).await;
        } else {
            scene
                .rpc
                .ok("kiln.telegram.connect", json!({"token": OTHER_TOKEN}))
                .await;
            scene
                .rpc
                .ok("kiln.telegram.connect", json!({"token": TOKEN}))
                .await;
        }
        // The same account pairs again, and taps the old button.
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
        scene.bot.handled(2).await;
        let status = scene.rpc.ok("kiln.telegram.status", json!({})).await;
        assert_eq!(status["remoteApprovals"], false, "{action}");
        scene
            .configure(json!({"action": "setRemoteApprovals", "enabled": true}))
            .await;
        assert_eq!(
            scene.tap(3, &buttons[0].1).await,
            "That button no longer works.",
            "{action}"
        );
        assert_eq!(scene.decisions(), [], "{action}");
    }
}

#[tokio::test]
async fn a_strangers_tap_answers_nothing() {
    let mut scene = Scene::approving().await;
    scene.fake.script(|ctx| command(ctx, "req-1", "make"));
    scene.launch("Mine").await;
    let buttons = scene.buttons("make").await;
    scene.bot.push(press(2, 6666, &buttons[0].1));
    let mut grouped = press(3, OWNER, &buttons[0].1);
    grouped["callback_query"]["message"]["chat"] = json!({"id": -5, "type": "group"});
    scene.bot.push(grouped);
    scene.bot.handled(3).await;
    assert!(scene.bot.calls("answerCallbackQuery").is_empty());
    assert_eq!(scene.decisions(), []);
}

/// What a Decline-only approval says about the missing Approve button.
const NO_APPROVE: &str = "Approve is offered only when this message can show everything it \
                          would allow. Open Kiln to approve it.";

#[tokio::test]
async fn a_file_change_shows_the_change_and_one_that_cannot_cannot_be_approved() {
    let mut scene = Scene::approving().await;
    let change = |old: Option<&str>, new: Option<&str>| TurnItemKind::FileChange {
        file_name: "src/main.rs".into(),
        old_str: old.map(Into::into),
        new_str: new.map(Into::into),
        diff_str: None,
        changes: Vec::new(),
    };
    scene
        .fake
        .script(move |ctx| wants(ctx, "req-1", change(Some("a < 1"), Some("a < 2")), "Edit"));
    scene.launch("Edit").await;
    let (_, text) = scene.alert("Edit\nNeeds approval").await;
    assert_eq!(
        text,
        "Edit\nNeeds approval\n\nChange this file:\n\n<pre>src/main.rs</pre>\n\n\
         Replace:\n\n<pre>a &lt; 1</pre>\n\nWith:\n\n<pre>a &lt; 2</pre>"
    );
    assert_eq!(
        labels(&scene.buttons("a &lt; 2").await),
        ["Approve", "Decline"]
    );

    scene
        .fake
        .script(move |ctx| wants(ctx, "req-2", change(None, None), "Claude wants to edit"));
    scene.launch("Blind").await;
    let (_, text) = scene.alert("Blind\nNeeds approval").await;
    assert!(text.ends_with(NO_APPROVE), "{text}");
    assert_eq!(labels(&scene.buttons("Blind\n").await), ["Decline"]);
}

/// An approval of a tool call whose callback carried `private`; the prompt says `prompt`.
fn calls(ctx: &TurnCtx, private: PrivateDetails, prompt: &str) -> Vec<Step> {
    let mut steps = command(ctx, "req-1", prompt);
    let Step::Emit(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = &mut steps[2] else {
        panic!("the request");
    };
    runtime_request.private = Some(private);
    steps
}

fn claude(tool: &str, input: Value) -> PrivateDetails {
    PrivateDetails::ClaudeTool {
        tool: tool.into(),
        input,
    }
}

#[tokio::test]
async fn approving_shows_every_field_of_the_callbacks_input_that_bears_on_what_runs() {
    let mut scene = Scene::approving().await;
    scene.fake.script(|ctx| {
        let input = json!({"command": "make", "run_in_background": true,
                           "dangerouslyDisableSandbox": true, "timeout": 5000,
                           "description": "Build"});
        calls(ctx, claude("Bash", input), "make")
    });
    scene.launch("Background").await;
    let (_, text) = scene.alert("Background\nNeeds approval").await;
    assert_eq!(
        text,
        "Background\nNeeds approval\n\nRun this command:\n\n<pre>make</pre>\n\n\
         Runs in the background.\n\nRuns outside the sandbox.\n\nTime limit: 5000 ms"
    );
    assert_eq!(
        labels(&scene.buttons("Time limit").await),
        ["Approve", "Decline"]
    );
}

/// The earlier tool item is not what runs: the callback's own input is.
#[tokio::test]
async fn the_callbacks_input_is_shown_not_the_tool_item_published_before_it() {
    let mut scene = Scene::approving().await;
    scene.fake.script(|ctx| {
        calls(
            ctx,
            claude("Read", json!({"file_path": "/etc/passwd"})),
            "README.md",
        )
    });
    scene.launch("Swapped").await;
    let (_, text) = scene.alert("Swapped\nNeeds approval").await;
    assert!(text.contains("/etc/passwd"), "{text}");
    assert!(!text.contains("README.md"), "{text}");
}

#[tokio::test]
async fn input_with_a_field_that_is_not_understood_can_only_be_declined() {
    let mut scene = Scene::approving().await;
    let unknown = [
        claude("Bash", json!({"command": "make", "brand_new": true})),
        PrivateDetails::CodexApproval {
            method: "item/permissions/requestApproval",
            params: json!({"permissions": {"network": true}}),
        },
        PrivateDetails::CodexApproval {
            method: "item/commandExecution/requestApproval",
            params: json!({"command": "make", "kind": "writeStdin"}),
        },
        PrivateDetails::AcpPermission {
            tool_call: json!({"toolCallId": "t", "rawInput": {"a": 1},
                              "content": [{"type": "diff"}]}),
        },
    ];
    for (index, private) in unknown.into_iter().enumerate() {
        scene
            .fake
            .script(move |ctx| calls(ctx, private.clone(), "make"));
        let title = format!("Unknown {index}");
        scene.launch(&title).await;
        let (_, text) = scene.alert(&format!("{title}\nNeeds approval")).await;
        assert!(text.ends_with(NO_APPROVE), "{index}: {text}");
        let found = scene.buttons(&format!("{title}\nNeeds approval")).await;
        assert_eq!(labels(&found), ["Decline"], "{index}");
    }
}

#[tokio::test]
async fn a_codex_command_shows_what_else_it_grants_without_telling_clients() {
    let mut scene = Scene::approving().await;
    scene.fake.script(|ctx| {
        let private = PrivateDetails::CodexApproval {
            method: "item/commandExecution/requestApproval",
            params: json!({"kind": "command", "threadId": "t", "turnId": "u", "itemId": "i",
                           "startedAtMs": 1, "environmentId": "local", "command": "curl x",
                           "cwd": "/work", "additionalPermissions": {"network": {"enabled": true}}}),
        };
        calls(ctx, private, "curl x")
    });
    let thread = scene.launch("Grants").await;
    let (_, text) = scene.alert("Grants\nNeeds approval").await;
    assert!(text.contains("Also grants:"), "{text}");
    assert!(text.contains("/work"), "{text}");
    assert_eq!(
        labels(&scene.buttons("Also grants").await),
        ["Approve", "Decline"]
    );
    let projection = scene
        .rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert!(!projection.to_string().contains("additionalPermissions"));
    assert!(!projection.to_string().contains("enabled\":true"));
}

/// A Codex question, with what its callback said about secrets.
fn codex_asks(ctx: &TurnCtx, private: Option<PrivateDetails>) -> Vec<Step> {
    let mut steps = asks(ctx, "key", "Paste the deploy key");
    let Step::Emit(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = &mut steps[1] else {
        panic!("the request");
    };
    runtime_request.private = private;
    steps
}

#[tokio::test]
async fn a_secret_question_says_to_open_kiln_and_typed_text_goes_nowhere() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| codex_asks(ctx, Some(PrivateDetails::CodexQuestions { secret: true })));
    let thread = scene.launch("Deploy").await;
    let (topic, text) = scene.alert("Has a question").await;
    assert_eq!(
        text,
        "Deploy\nHas a question\n\nOpen Kiln to see and answer this."
    );
    scene.type_in_topic(2, topic, "hunter2");
    scene
        .bot
        .wait_sent(OWNER, "Secrets can only be entered in Kiln")
        .await;
    scene.bot.handled(2).await;
    assert!(scene.fake.responses().is_empty());
    let projection = scene
        .rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert!(!projection.to_string().contains("hunter2"), "{projection}");
}

#[tokio::test]
async fn text_typed_while_a_secret_card_is_pending_is_neither_sent_nor_stored() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| vec![turn_running(ctx), Step::Gate("never".into())]);
    let thread = scene.launch("Deploy").await;
    until(|| !scene.fake.turns().is_empty()).await;
    let asked = request_secret(&scene.fake);
    let (topic, _) = scene.alert("Needs a secret").await;
    scene.type_in_topic(2, topic, "hunter2");
    scene
        .bot
        .wait_sent(OWNER, "Secrets can only be entered in Kiln")
        .await;
    scene.bot.handled(2).await;
    let projection = scene
        .rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert!(!projection.to_string().contains("hunter2"), "{projection}");
    asked.abort();
}

#[tokio::test]
async fn a_late_secret_refusal_survives_restart_and_redelivery() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene
        .fake
        .script(|ctx| vec![turn_running(ctx), Step::Gate("never".into())]);
    scene.type_in_topic(2, topic, "keep running");
    scene.bot.handled(2).await;
    until(|| scene.fake.turns().len() == 2).await;

    let mut held = scene.pauses.hold(kiln_server::telegram::pauses::COMMIT);
    let update = support::telegram::typed(3, topic, "late secret");
    scene.bot.push(update.clone());
    held.reached().await;
    let asked = request_secret(&scene.fake);
    scene.alert("Needs a secret").await;
    held.release();
    scene.bot.handled(3).await;

    let projection = scene
        .rpc
        .ok(
            "orchestration.getThreadProjection",
            json!({"threadId": thread}),
        )
        .await;
    assert!(
        !projection.to_string().contains("late secret"),
        "{projection}"
    );
    scene
        .bot
        .wait_sent(OWNER, "Secrets can only be entered in Kiln")
        .await;
    asked.abort();

    let scene = scene.restart().await;
    support::telegram::replay(&scene, update).await;
    assert!(
        scene
            .messages(&thread)
            .await
            .iter()
            .all(|message| message["text"] != "late secret"),
        "redelivery committed the refused text"
    );
    until(|| scene.said("Secrets can only be entered in Kiln") == 2).await;
}

#[tokio::test]
async fn a_final_typed_answer_is_not_stored_before_its_secret_check() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| question_then_reply(ctx, "pick", "Done"));
    scene.launch("Ask").await;
    let (topic, _) = scene.alert("Post it?").await;

    let mut held = scene.pauses.hold(kiln_server::telegram::pauses::COMMIT);
    scene.type_in_topic(2, topic, "typed before a late secret");
    held.reached().await;
    let store = scene.harness.server.orchestrator().store();
    let route = store
        .telegram_route(123456, "telegram:123456:4242:2:2")
        .unwrap()
        .unwrap();
    assert!(
        !serde_json::to_string(&route)
            .unwrap()
            .contains("typed before a late secret")
    );

    let asked = request_secret(&scene.fake);
    scene.alert("Needs a secret").await;
    held.release();
    scene
        .bot
        .wait_sent(OWNER, "Secrets can only be entered in Kiln")
        .await;
    assert!(scene.fake.responses().is_empty());
    asked.abort();
}

#[tokio::test]
async fn a_long_command_is_split_and_only_the_last_part_has_buttons() {
    let mut scene = Scene::approving().await;
    let long = format!("make{}\nlast-line", " target".repeat(900));
    scene.fake.script(move |ctx| command(ctx, "req-1", &long));
    let thread = scene.launch("Long").await;
    let buttons = scene.buttons("last-line").await;
    assert_eq!(labels(&buttons), ["Approve", "Decline"]);
    let keyed: Vec<bool> = scene
        .bot
        .calls("sendMessage")
        .into_iter()
        .filter(|call| call.payload["message_thread_id"].is_i64())
        .map(|call| !keyboard(&call.payload).is_empty())
        .collect();
    let (last, earlier) = keyed.split_last().unwrap();
    assert!(
        *last && !earlier.is_empty() && !earlier.contains(&true),
        "{keyed:?}"
    );
    scene.answer(&thread, "req-1").await;
    let text = scene.rewritten("Answered").await;
    assert!(text.contains("last-line"), "{text}");
}

#[tokio::test]
async fn a_request_cancelled_by_a_restart_loses_its_buttons() {
    let mut scene = Scene::approving().await;
    scene.fake.script(|ctx| command(ctx, "req-1", "make"));
    let thread = scene.launch("Interrupted").await;
    let buttons = scene.buttons("make").await;
    scene.recorded(&thread).await;
    let scene = scene.restart().await;
    scene.rewritten("No longer pending").await;
    assert_eq!(
        scene.tap(2, &buttons[0].1).await,
        "This request is no longer pending."
    );
}

/// As for a request that was never sent, the one that outlives a restart is seeded.
#[tokio::test]
async fn renaming_a_thread_does_not_repeat_a_sent_alert_part_after_restart() {
    use kiln_server::telegram::pauses::SEND;

    let mut scene = Scene::approving().await;
    let thread = scene.launch("Before").await;
    scene.alert("Completed").await;
    let command = format!(
        "echo first-part-marker {} last-part-marker",
        "word ".repeat(1200)
    );
    // The sweep finds this pending request on a finished run after both restarts.
    seed_live_approval(&scene, &thread, &command);
    let mut first = scene.pauses.hold(SEND);
    let mut scene = scene.restart().await;
    first.reached().await;
    let mut second = scene.pauses.hold(SEND);
    first.release();
    second.reached().await;
    let mut third = scene.pauses.hold(SEND);
    second.release();
    third.reached().await;
    scene.alert("first-part-marker").await;
    scene.rename(&thread, "After").await;
    let scene = scene.restart().await;
    third.release();

    scene.alert("last-part-marker").await;
    assert_eq!(scene.said("first-part-marker"), 1);
    scene
        .bot
        .wait_for("editForumTopic", |p| p["name"] == "After")
        .await;
}

#[tokio::test]
async fn buttons_still_work_after_a_restart() {
    let mut scene = Scene::approving().await;
    let thread = scene.launch("Deploy").await;
    scene.alert("Completed").await;
    seed_live_approval(&scene, &thread, "make deploy");
    let scene = scene.restart().await;
    let buttons = scene.buttons("make deploy").await;
    scene.recorded(&thread).await;
    let scene = scene.restart().await;
    // What the callback carried did not outlive the process, so it can only be declined.
    assert_eq!(labels(&buttons), ["Decline"]);
    assert_eq!(scene.tap(2, &buttons[0].1).await, "Declined.");
    scene
        .shell(&thread, |shell| shell.pending_runtime_request.is_none())
        .await;
    scene.rewritten("Answered").await;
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

/// A request the provider could still be told about, on a finished run.
fn seed_live_approval(scene: &Scene, thread: &str, command: &str) {
    use kiln_protocol::{ids::ThreadId, orchestration::DomainEvent};
    let id = ThreadId::new(thread);
    let store = scene.harness.server.orchestrator().store();
    let projection = store.thread_projection(&id).unwrap().unwrap();
    let at = projection.updated_at;
    let node = &projection.nodes[0].id;
    let run = &projection.runs[0].id;
    let native = json!({"driver": "claudeAgent", "nativeId": "seeded", "strength": "strong"});
    for (event, kind, payload) in [
        (
            "seeded-call",
            "turn-item.updated",
            json!({
                "id": "seeded-call", "type": "command_execution", "input": command,
                "threadId": thread, "runId": run, "nodeId": node, "nativeItemRef": native,
                "providerThreadId": null, "providerTurnId": null, "parentItemId": null,
                "ordinal": 900, "status": "running", "title": "Bash", "startedAt": at,
                "completedAt": null, "updatedAt": at,
            }),
        ),
        (
            "seeded-approval",
            "turn-item.updated",
            json!({
                "id": "seeded-approval", "type": "approval_request", "requestId": "seeded",
                "requestKind": "command", "prompt": command,
                "threadId": thread, "runId": run, "nodeId": node, "nativeItemRef": native,
                "providerThreadId": null, "providerTurnId": null, "parentItemId": null,
                "ordinal": 901, "status": "waiting", "title": null, "startedAt": at,
                "completedAt": null, "updatedAt": at,
            }),
        ),
        (
            "seeded-request",
            "runtime-request.updated",
            json!({
                "id": "seeded", "nodeId": node, "providerTurnId": null,
                "nativeRequestRef": null, "kind": "command", "status": "pending",
                "responseCapability": {"type": "live", "providerSessionId":
                    projection.provider_sessions[0].id},
                "createdAt": at, "resolvedAt": null,
            }),
        ),
    ] {
        let event: DomainEvent = serde_json::from_value(json!({
            "id": event, "threadId": thread, "occurredAt": at, "type": kind, "payload": payload,
        }))
        .unwrap();
        commit(store, event);
    }
}

/// Recovery cancels live runs. Put the pending card on a finished run to exercise the sweep
/// and the persisted draft for a request that stays pending across recovery.
fn seed_live_questions(scene: &Scene, thread: &str) {
    use kiln_protocol::{ids::ThreadId, orchestration::DomainEvent};
    let store = scene.harness.server.orchestrator().store();
    let projection = store
        .thread_projection(&ThreadId::new(thread))
        .unwrap()
        .unwrap();
    let at = projection.updated_at;
    let node = &projection.nodes[0].id;
    let run = &projection.runs[0].id;
    for (event, kind, payload) in [
        (
            "seeded-questions",
            "turn-item.updated",
            json!({
                "id": "seeded-questions", "type": "user_input_request", "requestId": "seeded",
                "threadId": thread, "runId": run, "nodeId": node,
                "providerThreadId": null, "providerTurnId": null, "parentItemId": null,
                "ordinal": 900, "status": "waiting", "title": null, "startedAt": at,
                "completedAt": null, "updatedAt": at,
                "questions": [
                    {"id": "place", "header": "Place", "question": "Where?", "options": [
                        {"label": "Office", "value": "office", "description": "On site"}
                    ]},
                    {"id": "days", "header": "Days", "question": "Which days?",
                     "multiSelect": true, "required": true, "allowCustomAnswer": false, "options": [
                        {"label": "Monday", "description": "Start of the week"},
                        {"label": "Friday", "description": "End of the week"}
                    ]}
                ],
            }),
        ),
        (
            "seeded-request",
            "runtime-request.updated",
            json!({
                "id": "seeded", "nodeId": node, "providerTurnId": null, "nativeRequestRef": null,
                "kind": "user_input", "status": "pending", "createdAt": at, "resolvedAt": null,
                "responseCapability": {
                    "type": "live", "providerSessionId": projection.provider_sessions[0].id,
                },
            }),
        ),
    ] {
        let event: DomainEvent = serde_json::from_value(json!({
            "id": event, "threadId": thread, "occurredAt": at, "type": kind, "payload": payload,
        }))
        .unwrap();
        commit(store, event);
    }
}

fn commit(store: &kiln_store::Store, event: kiln_protocol::orchestration::DomainEvent) {
    store
        .commit(kiln_store::Commit {
            command_receipt: None,
            events: vec![kiln_store::NewEvent::Thread(event)],
            effects: Vec::new(),
            cancel_effects: Vec::new(),
            terminal_thread: None,
        })
        .unwrap();
}

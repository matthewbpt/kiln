//! What the bot keeps about questions, updates, `/new`, alerts and its menu: across replays,
//! restarts, mode changes and outages.

mod support;

use chrono::Utc;
use kiln_providers::events::{PrivateDetails, ProviderEvent, TurnItemKind};
use kiln_server::telegram::pauses::SEND;
use serde_json::{Value, json};
use support::{
    fake_provider::*,
    fake_telegram::{message, press},
    telegram::{OWNER, Scene, data, forget_handling, keyboard, replay, typed, until},
};

/// A turn that asks "Post it?", with these further questions after it, and waits.
fn question(ctx: &TurnCtx, more: &[&str]) -> Vec<Step> {
    let mut steps = vec![turn_running(ctx)];
    let mut asked = ask_question(ctx, "q1");
    let Step::Emit(ProviderEvent::TurnItemUpdated { turn_item }) = &mut asked[1] else {
        panic!("the question item");
    };
    let TurnItemKind::UserInputRequest { questions, .. } = &mut turn_item.kind else {
        panic!("a question");
    };
    for text in more {
        let mut next = questions[0].clone();
        next.id = (*text).into();
        next.question = (*text).into();
        next.options.clear();
        questions.push(next);
    }
    steps.extend(asked);
    steps
}

/// An approval for a command too long for one message.
fn long_approval(ctx: &TurnCtx) -> Vec<Step> {
    let mut steps = approval_then_reply(ctx, "req-1", "done");
    let Step::Emit(ProviderEvent::RuntimeRequestUpdated { runtime_request }) = &mut steps[1] else {
        panic!("the request");
    };
    runtime_request.private = Some(PrivateDetails::ClaudeTool {
        tool: "Bash".into(),
        input: json!({"command": format!("echo {}", "long ".repeat(1500))}),
    });
    steps
}

#[tokio::test]
async fn a_revoked_launch_cannot_run_on_update_redelivery() {
    let mut scene = Scene::paired().await;
    scene.bot.push(message(2, OWNER, "private", "/new"));
    let buttons = scene.buttons_of("Which project?").await;
    scene.tap(3, data(&buttons, "Demo")).await;

    let mut commit = scene.pauses.hold(kiln_server::telegram::pauses::COMMIT);
    let prompt = message(4, OWNER, "private", "start work");
    scene.bot.push(prompt.clone());
    commit.reached().await;
    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
    scene
        .configure(json!({"action": "setMode", "mode": "fullContent"}))
        .await;
    commit.release();
    scene.bot.handled(4).await;
    assert!(scene.threads().is_empty());

    replay(&scene, prompt).await;
    assert!(scene.threads().is_empty());
}

fn texts(messages: &[Value]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message["text"].as_str().unwrap())
        .collect()
}

fn answers(scene: &Scene) -> Vec<Value> {
    scene
        .fake
        .responses()
        .iter()
        .map(|response| json!(response.answers))
        .collect()
}

async fn set_mode(scene: &mut Scene, mode: &str) {
    scene
        .configure(json!({"action": "setMode", "mode": mode}))
        .await;
}

#[tokio::test]
async fn text_typed_before_its_question_arrives_is_neither_an_answer_nor_chat() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene.fake.script(|ctx| question(ctx, &[]));
    let mut held = scene.pauses.hold(SEND);
    scene.type_in_topic(2, topic, "ask me");
    held.reached().await;

    scene.type_in_topic(3, topic, "Because");
    scene.bot.handled(3).await;
    assert_eq!(texts(&scene.messages(&thread).await), ["go", "ask me"]);
    assert!(scene.fake.responses().is_empty());

    held.release();
    scene.alert("Post it?").await;
    scene.bot.wait_sent(OWNER, "still on its way").await;
    scene.type_in_topic(4, topic, "Because");
    until(|| !scene.fake.responses().is_empty()).await;
    assert_eq!(answers(&scene), [json!({"post": "Because"})]);
    assert_eq!(texts(&scene.messages(&thread).await), ["go", "ask me"]);
}

#[tokio::test]
async fn stale_question_receipts_cannot_seal_a_fresh_question() {
    for old_mode in ["alertsOnly", "fullContent"] {
        let mut scene = Scene::paired().await;
        set_mode(&mut scene, old_mode).await;
        scene.fake.script(|ctx| question(ctx, &[]));
        let text = if old_mode == "alertsOnly" {
            "Has a question"
        } else {
            "Post it?"
        };
        let mut receipt = scene
            .pauses
            .hold(kiln_server::telegram::pauses::RECORD_PART);
        scene.launch("Ask").await;
        receipt.reached().await;
        let (topic, _) = scene.alert(text).await;

        set_mode(&mut scene, "alertsOnly").await;
        set_mode(&mut scene, "fullContent").await;
        receipt.release();
        scene
            .bot
            .wait_for("sendMessage", |p| {
                p["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Post it?"))
                    && !keyboard(p).is_empty()
                    && scene.said("Post it?") == if old_mode == "alertsOnly" { 1 } else { 2 }
            })
            .await;
        if old_mode == "fullContent" {
            scene
                .bot
                .wait_for("editMessageText", |p| {
                    p["reply_markup"]["inline_keyboard"] == json!([])
                })
                .await;
        }
        scene.type_in_topic(2, topic, "Because");
        until(|| !scene.fake.responses().is_empty()).await;
        assert_eq!(answers(&scene), [json!({"post": "Because"})]);
    }
}

#[tokio::test]
async fn a_pending_question_is_asked_again_after_returning_to_full_content_or_pairing() {
    let mut scene = Scene::paired().await;
    let (_, topic) = scene.thread().await;
    scene.fake.script(|ctx| question(ctx, &[]));
    scene.type_in_topic(2, topic, "ask me");
    scene.alert("Post it?").await;
    let asked = |scene: &Scene| {
        scene
            .bot
            .calls("sendMessage")
            .into_iter()
            .map(|call| call.payload)
            .filter(|p| p["text"].as_str().unwrap().contains("Post it?"))
            .filter(|p| !keyboard(p).is_empty())
            .collect::<Vec<_>>()
    };

    set_mode(&mut scene, "alertsOnly").await;
    set_mode(&mut scene, "fullContent").await;
    until(|| asked(&scene).len() == 2).await;

    scene.configure(json!({"action": "unpair"})).await;
    scene.pair(10).await;
    until(|| asked(&scene).len() == 3).await;

    let newest = keyboard(&asked(&scene)[2]);
    assert_eq!(scene.tap(11, data(&newest, "Post")).await, "Answered.");
    until(|| !scene.fake.responses().is_empty()).await;
    assert_eq!(answers(&scene), [json!({"post": "Post"})]);
}

#[tokio::test]
async fn a_replayed_message_does_not_become_the_answer_to_a_later_question() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene.fake.script(|ctx| question(ctx, &[]));
    let update = typed(2, topic, "ask me");
    scene.bot.push(update.clone());
    scene.alert("Post it?").await;
    scene.bot.handled(2).await;

    replay(&scene, update).await;
    assert!(scene.fake.responses().is_empty());
    assert_eq!(texts(&scene.messages(&thread).await), ["go", "ask me"]);
}

#[tokio::test]
async fn a_refused_message_stays_refused_when_replayed() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    set_mode(&mut scene, "alertsOnly").await;
    let update = typed(2, topic, "not now");
    scene.bot.push(update.clone());
    scene.bot.handled(2).await;
    set_mode(&mut scene, "fullContent").await;

    replay(&scene, update).await;
    assert_eq!(texts(&scene.messages(&thread).await), ["go"]);
}

#[tokio::test]
async fn a_replayed_answer_does_not_answer_the_next_question_too() {
    let mut scene = Scene::paired().await;
    let (_, topic) = scene.thread().await;
    scene.fake.script(|ctx| question(ctx, &["And why?"]));
    scene.type_in_topic(2, topic, "ask me");
    scene.alert("Post it?").await;
    let update = typed(3, topic, "first");
    scene.bot.push(update.clone());
    scene.alert("And why?").await;
    scene.bot.handled(3).await;

    replay(&scene, update).await;
    assert!(scene.fake.responses().is_empty());
    scene.type_in_topic(4, topic, "second");
    until(|| !scene.fake.responses().is_empty()).await;
    assert_eq!(
        answers(&scene),
        [json!({"post": "first", "And why?": "second"})]
    );
}

#[tokio::test]
async fn a_press_is_not_taken_for_an_earlier_one_when_update_ids_start_over() {
    let mut scene = Scene::approving().await;
    scene
        .fake
        .script(|ctx| approval_then_reply(ctx, "req-1", "done"));
    scene.launch("First").await;
    let first = scene.buttons("rm -rf build").await;
    assert_eq!(scene.tap(2, data(&first, "Approve")).await, "Approved.");
    scene.alert("First\nCompleted").await;

    scene
        .fake
        .script(|ctx| approval_then_reply(ctx, "req-2", "done"));
    scene.launch("Second").await;
    scene.alert("Second\nNeeds approval").await;
    let second = scene
        .bot
        .wait_for("sendMessage", |p| {
            let text = p["text"].as_str().unwrap();
            text.starts_with("Second\nNeeds approval")
        })
        .await;
    forget_handling(&scene, 2);
    let mut again = press(2, OWNER, data(&keyboard(&second), "Approve"));
    again["callback_query"]["id"] = json!("another press");
    scene.bot.redeliver(vec![again.clone()]);
    scene.bot.push(again);
    until(|| scene.fake.responses().len() == 2).await;
}

#[tokio::test]
async fn replaying_new_and_its_project_press_keeps_the_original_menu() {
    let scene = Scene::paired().await;
    let new = message(2, OWNER, "private", "/new");
    scene.bot.push(new.clone());
    let list = scene.buttons_of("Which project?").await;
    scene.bot.handled(2).await;

    replay(&scene, new).await;
    let select = press(3, OWNER, data(&list, "Demo"));
    scene.bot.push(select.clone());
    scene.bot.handled(3).await;
    scene
        .bot
        .wait_for("editMessageText", |p| {
            p["text"] == "Send the prompt for a new thread in Demo."
        })
        .await;

    replay(&scene, select).await;
    scene.bot.push(message(4, OWNER, "private", "go"));
    scene.bot.handled(4).await;
    assert_eq!(scene.threads().len(), 1);
    assert_eq!(scene.said("Which project?"), 1);
    assert_eq!(
        scene
            .bot
            .calls("editMessageText")
            .iter()
            .filter(|call| call.payload["text"] == "Send the prompt for a new thread in Demo.")
            .count(),
        1
    );
}

#[tokio::test]
async fn an_old_new_button_does_nothing_to_a_later_new() {
    let scene = Scene::paired().await;
    scene.bot.push(message(2, OWNER, "private", "/new"));
    let list = scene.buttons_of("Which project?").await;
    let demo = data(&list, "Demo").to_owned();
    scene.tap(3, &demo).await;
    let asked = scene
        .bot
        .wait_for("editMessageText", |p| {
            p["text"].as_str().unwrap().starts_with("Send the prompt")
        })
        .await;
    let cancel = data(&keyboard(&asked), "Cancel").to_owned();

    scene.bot.push(message(4, OWNER, "private", "/new"));
    scene.bot.handled(4).await;
    until(|| scene.said("Which project?") == 2).await;
    let newer = scene
        .bot
        .calls("sendMessage")
        .into_iter()
        .rfind(|call| call.payload["text"] == "Which project?")
        .unwrap();
    scene.tap(5, data(&keyboard(&newer.payload), "Demo")).await;

    assert_eq!(scene.tap(6, &cancel).await, "That button no longer works.");
    assert_eq!(scene.tap(7, &demo).await, "That button no longer works.");
    scene.bot.push(message(8, OWNER, "private", "still wanted"));
    scene.bot.wait_sent(OWNER, "Thread started:").await;
}

#[tokio::test]
async fn text_from_a_topic_with_no_thread_is_not_the_prompt_of_new() {
    let scene = Scene::paired().await;
    scene.bot.push(message(2, OWNER, "private", "/new"));
    let list = scene.buttons_of("Which project?").await;
    scene.tap(3, data(&list, "Demo")).await;

    scene
        .refused(typed(4, 999, "unrelated"), "This topic has no thread")
        .await;
    assert!(scene.threads().is_empty());
    scene.bot.push(message(5, OWNER, "private", "the prompt"));
    scene.bot.wait_sent(OWNER, "Thread started:").await;
    let thread = scene.threads()[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(texts(&scene.messages(&thread).await), ["the prompt"]);
}

fn down() -> Value {
    json!({"ok": false, "error_code": 502})
}

#[tokio::test]
async fn a_long_answer_resumes_after_a_restart_without_repeating_what_was_sent() {
    let mut scene = Scene::paired().await;
    let (_, topic) = scene.thread().await;
    let answer = format!("{}\n\n{}", "first ".repeat(500), "second ".repeat(500));
    scene.fake.script(move |ctx| reply(ctx, &answer));
    let mut first = scene.pauses.hold(SEND);
    scene.type_in_topic(2, topic, "go long");
    first.reached().await;
    let mut second = scene.pauses.hold(SEND);
    first.release();
    second.reached().await;
    scene.bot.fail("sendMessage", down());
    second.release();
    until(|| scene.said("second second") > 0).await;

    let failed = scene.said("second second");
    let scene = scene.restart().await;
    scene.bot.recover("sendMessage");
    until(|| scene.said("second second") > failed).await;
    scene.settled().await;
    assert_eq!(scene.said("first first"), 1);
}

#[tokio::test]
async fn a_partly_sent_approval_is_settled_after_a_restart() {
    let mut scene = Scene::approving().await;
    scene.fake.script(long_approval);
    let mut first = scene.pauses.hold(SEND);
    scene.launch("Long").await;
    first.reached().await;
    let mut second = scene.pauses.hold(SEND);
    first.release();
    second.reached().await;
    scene.bot.fail("sendMessage", down());
    second.release();
    until(|| scene.bot.calls("sendMessage").len() > 1).await;

    let scene = scene.restart().await;
    scene.bot.recover("sendMessage");
    let edit = scene
        .bot
        .wait_for("editMessageText", |p| {
            let text = p["text"].as_str().unwrap();
            text.ends_with("No longer pending.")
        })
        .await;
    assert!(keyboard(&edit).is_empty());
}

async fn snooze(scene: &mut Scene, thread: &str) {
    let until = Utc::now() + chrono::Duration::hours(1);
    scene
        .dispatch(
            json!({"type": "thread.snooze", "commandId": "snooze", "threadId": thread,
                         "snoozedUntil": until.to_rfc3339()}),
        )
        .await;
}

#[tokio::test]
async fn a_question_delayed_by_an_outage_is_not_sent_once_its_thread_is_snoozed() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene.fake.script(|ctx| question(ctx, &[]));
    scene.bot.fail("sendMessage", down());
    scene.type_in_topic(2, topic, "ask me");
    until(|| scene.said("Post it?") > 0).await;
    snooze(&mut scene, &thread).await;
    scene.bot.recover("sendMessage");
    let before = scene.said("Post it?");
    scene.settled().await;
    assert_eq!(scene.said("Post it?"), before);

    scene
        .dispatch(
            json!({"type": "thread.unsnooze", "commandId": "wake", "threadId": thread,
                         "reason": "user"}),
        )
        .await;
    until(|| scene.said("Post it?") > before).await;
}

#[tokio::test]
async fn a_revoked_final_answer_is_not_rediscovered_after_restart() {
    let mut scene = Scene::paired().await;
    let (_, topic) = scene.thread().await;
    scene.fake.script(|ctx| reply(ctx, "A private answer."));
    let mut send = scene.pauses.hold(SEND);
    scene.type_in_topic(2, topic, "tell me");
    send.reached().await;
    set_mode(&mut scene, "alertsOnly").await;
    set_mode(&mut scene, "fullContent").await;
    let mut scene = scene.restart().await;
    send.release();

    scene.fake.script(|ctx| reply(ctx, "A fresh answer."));
    scene.launch("Back online").await;
    scene.alert("A fresh answer.").await;
    scene.settled().await;
    assert_eq!(scene.said("A private answer."), 0);
}

#[tokio::test]
async fn a_failed_progress_write_recovers_without_resending_the_accepted_part() {
    let mut scene = Scene::paired().await;
    let db = rusqlite::Connection::open(scene.harness.home.path().join("state.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_progress BEFORE INSERT ON telegram_progress
         BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
    )
    .unwrap();
    let answer = format!("{}\n\n{}", "first ".repeat(500), "second ".repeat(500));
    scene.fake.script(move |ctx| reply(ctx, &answer));
    scene.launch("Long").await;
    scene.alert("first first").await;

    tokio::time::timeout(support::TIMEOUT, async {
        loop {
            let status = scene.rpc.ok("kiln.telegram.status", json!({})).await;
            if status["problem"].is_string() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first write failed");
    db.execute_batch("DROP TRIGGER reject_progress").unwrap();

    scene.alert("second second").await;
    assert_eq!(scene.said("first first"), 1);
}

#[tokio::test]
async fn a_follow_up_question_respects_a_new_snooze() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene.fake.script(|ctx| question(ctx, &["And why?"]));
    scene.type_in_topic(2, topic, "ask me");
    let keys = scene.buttons("Post it?").await;
    let mut send = scene.pauses.hold(SEND);
    assert_eq!(scene.tap(3, data(&keys, "Post")).await, "Answer saved.");
    send.reached().await;
    snooze(&mut scene, &thread).await;
    send.release();
    scene.settled().await;
    assert_eq!(scene.said("And why?"), 0);

    scene
        .dispatch(
            json!({"type": "thread.unsnooze", "commandId": "wake", "threadId": thread,
                         "reason": "user"}),
        )
        .await;
    scene.alert("And why?").await;
}

#[tokio::test]
async fn a_question_raised_after_a_snooze_still_alerts() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    snooze(&mut scene, &thread).await;
    scene.fake.script(|ctx| question(ctx, &[]));
    // Sent from Kiln: a message from the chat would do as well, but this leaves no doubt.
    scene
        .dispatch(json!({"type": "message.dispatch", "createdBy": "user",
                         "creationSource": "web", "commandId": "ask", "messageId": "ask",
                         "threadId": thread, "text": "ask me", "attachments": [],
                         "dispatchMode": {"type": "queue_after_active"}}))
        .await;
    assert_eq!(scene.alert("Post it?").await.0, topic);
}

#[tokio::test]
async fn unpair_clears_a_command_menu_even_if_installation_lost_its_response() {
    let mut scene = Scene::paired().await;
    until(|| !scene.bot.calls("setMyCommands").is_empty()).await;
    scene.configure(json!({"action": "unpair"})).await;
    let cleared = || {
        scene
            .bot
            .calls("setMyCommands")
            .iter()
            .filter(|call| call.payload["commands"] == json!([]))
            .count()
    };
    until(|| cleared() == 1).await;

    let old_count = scene.bot.calls("setMyCommands").len();
    let release = scene.bot.stall("setMyCommands");
    scene.pair(10).await;
    until(|| scene.bot.calls("setMyCommands").len() > old_count).await;
    scene.bot.reply("setMyCommands", down());
    scene.configure(json!({"action": "unpair"})).await;
    drop(release);

    until(|| {
        scene
            .bot
            .calls("setMyCommands")
            .iter()
            .filter(|call| call.payload["commands"] == json!([]))
            .count()
            == 2
    })
    .await;
}

#[tokio::test]
async fn a_command_menu_update_that_fails_is_retried() {
    let mut scene = Scene::paired().await;
    until(|| !scene.bot.calls("setMyCommands").is_empty()).await;
    scene.bot.fail("setMyCommands", down());
    let before = scene.bot.calls("setMyCommands").len();
    set_mode(&mut scene, "alertsOnly").await;
    // Tried again with no further change to prompt it.
    until(|| scene.bot.calls("setMyCommands").len() >= before + 3).await;
    scene.bot.recover("setMyCommands");
    let tries = scene.bot.calls("setMyCommands").len();
    until(|| scene.bot.calls("setMyCommands").len() > tries).await;
    let last = scene.bot.calls("setMyCommands").pop().unwrap();
    assert_eq!(last.payload["commands"], json!([]));
}

#[tokio::test]
async fn alerts_delayed_by_an_outage_are_sent_in_full_after_leaving_alerts_only() {
    let mut scene = Scene::paired().await;
    set_mode(&mut scene, "alertsOnly").await;
    scene.bot.fail("sendMessage", down());
    // The second waits its turn behind the first, and is composed only once that has gone.
    scene.launch("One").await;
    scene.launch("Two").await;
    until(|| scene.said("Completed") > 0).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    set_mode(&mut scene, "fullContent").await;
    scene.bot.recover("sendMessage");
    scene.answered("One\nCompleted\n\nok").await;
    scene.answered("Two\nCompleted\n\nok").await;
}

#[tokio::test]
async fn a_split_alert_that_changes_part_way_is_sent_again_whole() {
    let mut scene = Scene::paired().await;
    let answer = format!("{}\n\n{}", "first ".repeat(500), "second ".repeat(500));
    scene.fake.script(move |ctx| reply(ctx, &answer));
    let mut first = scene.pauses.hold(SEND);
    let thread = scene.launch("Long").await;
    first.reached().await;
    let mut second = scene.pauses.hold(SEND);
    first.release();
    second.reached().await;
    scene
        .dispatch(
            json!({"type": "thread.metadata.update", "commandId": "rename",
                         "threadId": thread, "title": "Renamed"}),
        )
        .await;
    second.release();
    // The whole of it again, under the new name.
    until(|| {
        let sent = scene.bot.in_topics();
        sent.iter()
            .position(|(_, text)| text.starts_with("Renamed\nCompleted"))
            .is_some_and(|at| sent[at..].iter().any(|(_, t)| t.contains("second second")))
    })
    .await;
}

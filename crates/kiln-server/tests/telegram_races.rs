//! What a settings change does to work already under way. Each test holds a step open, changes
//! the setting, then lets the step go on.

mod support;

use kiln_server::telegram::pauses::{COMMIT, ROUTE, SEND, WORKSPACE};
use serde_json::json;
use support::{
    fake_provider::*,
    fake_telegram::{OTHER_TOKEN, message, press},
    telegram::{OWNER, Scene, replay, typed, until},
};

async fn alerts_only(scene: &mut Scene) {
    scene
        .configure(json!({"action": "setMode", "mode": "alertsOnly"}))
        .await;
}

async fn full_content(scene: &mut Scene) {
    scene
        .configure(json!({"action": "setMode", "mode": "fullContent"}))
        .await;
}

#[tokio::test]
async fn an_approval_decided_before_approvals_are_turned_off_is_not_made_after() {
    for change in [
        json!({"action": "setRemoteApprovals", "enabled": false}),
        json!({"action": "setMode", "mode": "alertsOnly"}),
        json!({"action": "unpair"}),
    ] {
        let mut scene = Scene::approving().await;
        scene
            .fake
            .script(|ctx| approval_then_reply(ctx, "req-1", "done"));
        scene.launch("Clean").await;
        let buttons = scene.buttons("rm -rf build").await;
        let mut held = scene.pauses.hold(COMMIT);
        scene.bot.push(press(2, OWNER, &buttons[0].1));
        held.reached().await;
        scene.configure(change.clone()).await;
        held.release();
        scene.bot.handled(2).await;
        assert!(scene.fake.responses().is_empty(), "{change}");
    }
}

#[tokio::test]
async fn a_message_under_way_is_not_sent_to_the_thread_after_alerts_only() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    let mut held = scene.pauses.hold(COMMIT);
    scene.type_in_topic(2, topic, "too late");
    held.reached().await;
    alerts_only(&mut scene).await;
    held.release();
    scene.bot.handled(2).await;
    assert_eq!(scene.messages(&thread).await.len(), 1);
}

#[tokio::test]
async fn a_stop_under_way_does_not_stop_the_run_after_unpairing() {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    scene.fake.script(|ctx| hold_at(ctx, "run", "done"));
    scene.type_in_topic(2, topic, "keep going");
    until(|| {
        scene
            .threads()
            .iter()
            .any(|shell| shell["id"] == thread.as_str() && shell["status"] == "running")
    })
    .await;
    let mut held = scene.pauses.hold(COMMIT);
    scene.type_in_topic(20, topic, "/stop");
    held.reached().await;
    scene.configure(json!({"action": "unpair"})).await;
    held.release();
    scene.bot.handled(20).await;
    assert!(scene.fake.interrupts().is_empty());
}

#[tokio::test]
async fn a_new_thread_being_prepared_is_not_launched_after_alerts_only() {
    let mut scene = Scene::paired().await;
    scene.bot.push(message(2, OWNER, "private", "/new"));
    let list = scene.buttons_of("Which project?").await;
    let (_, project) = list.iter().find(|(label, _)| label == "Demo").unwrap();
    scene.bot.push(press(3, OWNER, project));
    scene
        .bot
        .wait_for("editMessageText", |p| {
            p["text"] == "Send the prompt for a new thread in Demo."
        })
        .await;
    let mut held = scene.pauses.hold(COMMIT);
    scene.bot.push(message(4, OWNER, "private", "go"));
    held.reached().await;
    alerts_only(&mut scene).await;
    held.release();
    scene.bot.handled(4).await;
    assert!(scene.threads().is_empty());
}

#[tokio::test]
async fn revocation_does_not_wait_for_launch_workspace_preparation() {
    let mut scene = Scene::paired().await;
    scene.bot.push(message(2, OWNER, "private", "/new"));
    let list = scene.buttons_of("Which project?").await;
    let (_, project) = list.iter().find(|(label, _)| label == "Demo").unwrap();
    scene.bot.push(press(3, OWNER, project));
    scene.bot.handled(3).await;
    let mut held = scene.pauses.hold(WORKSPACE);
    scene.bot.push(message(4, OWNER, "private", "go"));
    held.reached().await;
    tokio::time::timeout(std::time::Duration::from_secs(3), alerts_only(&mut scene))
        .await
        .expect("settings must not wait for workspace preparation");
    held.release();
    scene.bot.handled(4).await;
    assert!(scene.threads().is_empty());
}

#[tokio::test]
async fn a_final_answer_is_not_submitted_after_unpairing() {
    let mut scene = Scene::paired().await;
    scene
        .fake
        .script(|ctx| question_then_reply(ctx, "pick", "Done"));
    scene.launch("Ask").await;
    let buttons = scene.buttons("Post it?").await;
    let mut held = scene.pauses.hold(COMMIT);
    scene.bot.push(press(2, OWNER, &buttons[0].1));
    held.reached().await;
    scene.configure(json!({"action": "unpair"})).await;
    held.release();
    scene.bot.handled(2).await;
    assert!(scene.fake.responses().is_empty());
}

#[tokio::test]
async fn a_project_picked_as_the_chat_closes_leaves_no_new_waiting() {
    let mut scene = Scene::paired().await;
    scene.bot.push(message(2, OWNER, "private", "/new"));
    let list = scene.buttons_of("Which project?").await;
    let (_, project) = list.iter().find(|(label, _)| label == "Demo").unwrap();
    let mut held = scene.pauses.hold(COMMIT);
    scene.bot.push(press(3, OWNER, project));
    held.reached().await;
    alerts_only(&mut scene).await;
    held.release();
    scene.bot.handled(3).await;
    full_content(&mut scene).await;
    scene
        .refused(message(4, OWNER, "private", "go"), "send /new")
        .await;
    assert!(scene.threads().is_empty());
}

/// Everything sent that carries the run's answer.
fn carrying(scene: &Scene, text: &str) -> usize {
    scene
        .bot
        .sent()
        .iter()
        .filter(|(_, sent)| sent.contains(text))
        .count()
}

#[tokio::test]
async fn content_composed_before_a_switch_to_alerts_only_is_not_sent_after_it() {
    for and_back in [false, true] {
        let mut scene = Scene::paired().await;
        let (_, topic) = scene.thread().await;
        scene.fake.script(|ctx| reply(ctx, "The private answer."));
        let mut held = scene.pauses.hold(SEND);
        scene.type_in_topic(2, topic, "tell me");
        held.reached().await;
        alerts_only(&mut scene).await;
        if and_back {
            full_content(&mut scene).await;
        }
        held.release();
        scene.settled().await;
        assert_eq!(
            carrying(&scene, "The private answer."),
            0,
            "and back: {and_back}"
        );
    }
}

#[tokio::test]
async fn a_settings_change_does_not_wait_for_telegram_to_answer_a_send() {
    let mut scene = Scene::paired().await;
    let release = scene.bot.stall("sendMessage");
    scene.fake.script(|ctx| reply(ctx, "Held."));
    scene.launch("Stalled").await;
    scene
        .bot
        .wait_for("sendMessage", |p| {
            p["text"].as_str().is_some_and(|t| t.contains("Held."))
        })
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(3), alerts_only(&mut scene))
        .await
        .expect("the change waits for no send");
    drop(release);
}

#[tokio::test]
async fn settings_cancel_an_in_flight_test_send() {
    for replace_token in [false, true] {
        let mut scene = Scene::paired().await;
        let release = scene.bot.stall("sendMessage");
        let mut sender = scene.harness.rpc().await;
        let sending = tokio::spawn(async move {
            sender
                .call("kiln.telegram.configure", json!({"action": "test"}))
                .await
        });
        scene.bot.wait_sent(OWNER, "Test message from Kiln.").await;

        // The Test RPC independently owns its send. Poller or observer shutdown cannot
        // cancel it on behalf of the settings RPC.
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            if replace_token {
                scene
                    .rpc
                    .ok("kiln.telegram.connect", json!({"token": OTHER_TOKEN}))
                    .await;
            } else {
                alerts_only(&mut scene).await;
            }
        })
        .await
        .expect("settings returned while Telegram was stalled");
        let answer = tokio::time::timeout(std::time::Duration::from_secs(3), sending)
            .await
            .unwrap_or_else(|_| panic!("the send is still in flight after settings changed (replace token: {replace_token})"))
            .unwrap().unwrap_err();
        assert!(
            answer.to_string().contains("Telegram settings changed"),
            "{answer}"
        );
        drop(release);
    }
}

#[tokio::test]
async fn chat_revoked_before_its_route_is_saved_stays_revoked_on_replay() {
    revoke_before_saving_route(false).await;
}

#[tokio::test]
async fn an_answer_revoked_before_its_route_is_saved_stays_revoked_on_replay() {
    revoke_before_saving_route(true).await;
}

async fn revoke_before_saving_route(answering: bool) {
    let mut scene = Scene::paired().await;
    let (thread, topic) = scene.thread().await;
    if answering {
        scene
            .fake
            .script(|ctx| question_then_reply(ctx, "pick", "Done"));
        scene.type_in_topic(2, topic, "ask me");
        scene.alert("Post it?").await;
    }
    let mut route = scene.pauses.hold(ROUTE);
    let update = typed(3, topic, "routed under the old grant");
    scene.bot.push(update.clone());
    route.reached().await;
    alerts_only(&mut scene).await;
    full_content(&mut scene).await;
    route.release();
    scene.bot.handled(3).await;

    let scene = scene.restart().await;
    replay(&scene, update).await;
    assert!(
        scene
            .messages(&thread)
            .await
            .iter()
            .all(|message| message["text"] != "routed under the old grant")
    );
}

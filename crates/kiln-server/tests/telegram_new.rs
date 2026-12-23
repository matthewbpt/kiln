//! Starting a thread from Telegram with `/new`, end to end.

mod support;

use std::{path::Path, sync::Arc, time::Duration};

use chrono::Utc;
use kiln_store::{ManualClock, TelegramOffset};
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
    repos: Vec<tempfile::TempDir>,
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

/// The `(label, data)` of the buttons of a sent or rewritten message.
fn buttons(payload: &Value) -> Vec<(String, String)> {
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

fn labels(payload: &Value) -> Vec<String> {
    buttons(payload)
        .into_iter()
        .map(|(label, _)| label)
        .collect()
}

fn data(payload: &Value, label: &str) -> String {
    buttons(payload)
        .into_iter()
        .find(|(found, _)| found == label)
        .unwrap_or_else(|| panic!("no {label} button: {payload}"))
        .1
}

impl Scene {
    /// A server with no project, and a bot paired with [`OWNER`].
    async fn paired() -> Self {
        let bot = FakeTelegram::start().await;
        let fake = FakeProvider::new();
        let clock = Arc::new(ManualClock::new(Utc::now()));
        let harness = start(&bot, &fake, &clock, tempfile::tempdir().unwrap()).await;
        let mut rpc = harness.rpc().await;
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
            repos: Vec::new(),
        }
    }

    async fn restart(mut self) -> Self {
        let home = self.harness.stop().await;
        self.harness = start(&self.bot, &self.fake, &self.clock, home).await;
        self.rpc = self.harness.rpc().await;
        self
    }

    /// A project in its own git repository on `main`, with these fields changed.
    async fn project(&mut self, id: &str, title: &str, changes: Value) -> &Path {
        let repo = init_repo();
        self.rpc
            .ok(
                "projects.mutate",
                json!({"type": "project.create", "commandId": format!("create-{id}"),
                       "projectId": id, "title": title, "workspaceRoot": repo.path()}),
            )
            .await;
        if let Value::Object(changes) = changes {
            let mut update = json!({"type": "project.update",
                                    "commandId": format!("update-{id}"), "projectId": id});
            update.as_object_mut().unwrap().extend(changes);
            self.rpc.ok("projects.mutate", update).await;
        }
        self.repos.push(repo);
        self.repos.last().unwrap().path()
    }

    /// Sends `/new` and returns the message listing the projects.
    async fn list(&self, update: i64) -> Value {
        let lists = self.lists().len();
        self.bot.push(message(update, OWNER, "private", "/new"));
        self.bot.handled(update).await;
        for _ in 0..500 {
            if let Some(list) = self.lists().get(lists) {
                return list.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no list of projects");
    }

    fn lists(&self) -> Vec<Value> {
        self.bot
            .calls("sendMessage")
            .into_iter()
            .map(|call| call.payload)
            .filter(|p| p["text"].as_str().unwrap().starts_with("Which project?"))
            .collect()
    }

    /// Taps a button and returns how the message it is on was rewritten.
    async fn tap(&self, update: i64, on: &Value, label: &str) -> Value {
        let edits = self.bot.calls("editMessageText").len();
        self.bot.push(press(update, OWNER, &data(on, label)));
        self.bot.handled(update).await;
        for _ in 0..500 {
            if let Some(edit) = self.bot.calls("editMessageText").get(edits) {
                return edit.payload.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the message was not rewritten");
    }

    /// `/new` and a project, ready for the prompt.
    async fn picked(&self, first_update: i64, project: &str) -> Value {
        let list = self.list(first_update).await;
        self.tap(first_update + 1, &list, project).await
    }

    fn threads(&self) -> Vec<Value> {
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

    fn projection(&self, thread: &Value) -> Value {
        let projection = self
            .harness
            .server
            .orchestrator()
            .store()
            .thread_projection(&thread["id"].as_str().unwrap().into())
            .unwrap()
            .unwrap();
        serde_json::to_value(projection).unwrap()
    }

    /// Types this and waits for the bot to say something containing `reply` back.
    async fn refused(&self, update: Value, reply: &str) {
        self.bot.push(update);
        self.bot.wait_sent(OWNER, reply).await;
    }

    /// The answer to a tap that changes nothing.
    async fn toast(&self, update: i64, data: &str) -> String {
        self.bot.push(press(update, OWNER, data));
        let id = update.to_string();
        let answer = self
            .bot
            .wait_for("answerCallbackQuery", |p| {
                p["callback_query_id"] == id.as_str()
            })
            .await;
        answer["text"].as_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn the_message_after_picking_a_project_starts_a_thread_in_its_own_topic() {
    let mut scene = Scene::paired().await;
    scene.project("b", "Beta", json!(null)).await;
    scene.project("a", "alpha", json!(null)).await;

    let list = scene.list(2).await;
    assert_eq!(labels(&list), ["alpha", "Beta", "Cancel"]);
    let asked = scene.tap(3, &list, "Beta").await;
    assert_eq!(asked["text"], "Send the prompt for a new thread in Beta.");
    assert_eq!(labels(&asked), ["Cancel"]);
    assert!(scene.threads().is_empty());

    scene.fake.script(|ctx| reply(ctx, "Done."));
    scene
        .bot
        .push(message(4, OWNER, "private", "fix the flaky test"));

    scene
        .bot
        .wait_sent(OWNER, &format!("https://t.me/kiln_test_bot/{FIRST_TOPIC}"))
        .await;
    scene
        .bot
        .wait_for("sendMessage", |p| {
            p["message_thread_id"] == FIRST_TOPIC && p["text"] == "Done."
        })
        .await;
    assert_eq!(scene.bot.topics().len(), 1);
    let threads = scene.threads();
    assert_eq!(threads.len(), 1);
    let thread = scene.projection(&threads[0]);
    assert_eq!(thread["thread"]["projectId"], "b");
    assert_eq!(thread["thread"]["runtimeMode"], "full-access");
    assert_eq!(thread["thread"]["interactionMode"], "default");
    assert_eq!(thread["thread"]["branch"], "main");
    assert_eq!(thread["thread"]["worktreePath"], Value::Null);
    assert_eq!(thread["messages"][0]["text"], "fix the flaky test");
    assert_eq!(thread["messages"][0]["createdBy"], "user");
    assert_eq!(thread["messages"][0]["creationSource"], "mobile");

    // The wait is over: the next message is not another prompt.
    scene
        .refused(message(5, OWNER, "private", "and this"), "send /new")
        .await;
    assert_eq!(scene.threads().len(), 1);
}

#[tokio::test]
async fn the_thread_gets_the_projects_defaults_then_the_servers() {
    let mut scene = Scene::paired().await;
    scene
        .rpc
        .ok(
            "server.updateSettings",
            json!({"patch": {
                "defaultRuntimeMode": "approval-required",
                "defaultModelSelection": {"instanceId": "claudeAgent", "model": "server-model"},
            }}),
        )
        .await;
    scene.project("plain", "Plain", json!(null)).await;
    let repo = scene
        .project(
            "own",
            "Own",
            json!({"defaultThreadEnvMode": "worktree",
                   "defaultModelSelection":
                       {"instanceId": "claudeAgent", "model": "project-model"}}),
        )
        .await
        .to_owned();

    scene.picked(2, "Own").await;
    scene.bot.push(message(4, OWNER, "private", "one"));
    scene.bot.wait_sent(OWNER, "Thread started").await;
    scene.picked(5, "Plain").await;
    scene.bot.push(message(7, OWNER, "private", "two"));
    scene.bot.handled(7).await;

    let threads: Vec<Value> = scene
        .threads()
        .iter()
        .map(|thread| scene.projection(thread)["thread"].clone())
        .collect();
    let of = |project: &str| threads.iter().find(|t| t["projectId"] == project).unwrap();
    assert_eq!(of("own")["modelSelection"]["model"], "project-model");
    assert_eq!(of("own")["runtimeMode"], "approval-required");
    let branch = of("own")["branch"].as_str().unwrap();
    assert!(branch.starts_with("kiln/"), "{branch}");
    assert_eq!(of("plain")["modelSelection"]["model"], "server-model");
    assert_eq!(of("plain")["branch"], "main");

    // The worktree is made in the background.
    for _ in 0..500 {
        if worktrees(&repo) == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(worktrees(&repo), 2);
}

fn worktrees(repo: &Path) -> usize {
    let listed = std::process::Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(repo)
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count()
}

#[tokio::test]
async fn a_replayed_prompt_makes_no_second_thread_or_worktree() {
    let mut scene = Scene::paired().await;
    let repo = scene
        .project("p", "Demo", json!({"defaultThreadEnvMode": "worktree"}))
        .await
        .to_owned();
    scene.picked(2, "Demo").await;
    let prompt = message(4, OWNER, "private", "once");
    scene.bot.push(prompt.clone());
    scene.bot.wait_sent(OWNER, "Thread started:").await;
    scene.bot.handled(4).await;
    // The server stopped after launching and before saving the offset.
    scene
        .harness
        .server
        .orchestrator()
        .store()
        .save_telegram(
            None,
            Some((
                123456,
                TelegramOffset {
                    update_id: 3,
                    handled_at: Utc::now().timestamp(),
                },
            )),
        )
        .unwrap();
    let scene = scene.restart().await;
    scene.bot.push(prompt);
    // Handled in order, so the replay is done once this is answered.
    scene
        .refused(message(5, OWNER, "private", "/nothing"), "no /nothing")
        .await;

    let threads = scene.threads();
    assert_eq!(threads.len(), 1);
    let messages = scene.projection(&threads[0])["messages"].clone();
    let users = messages.as_array().unwrap().iter();
    assert_eq!(users.filter(|m| m["role"] == "user").count(), 1);
    assert_eq!(scene.bot.topics().len(), 1);
    assert_eq!(worktrees(&repo), 2);
}

#[tokio::test]
async fn projects_that_do_not_fit_in_one_message_are_paged() {
    let mut scene = Scene::paired().await;
    for index in 0..10 {
        let id = format!("p{index}");
        scene
            .project(&id, &format!("Project {index}"), json!(null))
            .await;
    }
    let first = scene.list(2).await;
    assert_eq!(first["text"], "Which project? (page 1 of 2)");
    assert_eq!(labels(&first).len(), 10);
    assert_eq!(labels(&first)[8..], ["Next ›", "Cancel"]);
    let second = scene.tap(3, &first, "Next ›").await;
    assert_eq!(
        labels(&second),
        ["Project 8", "Project 9", "‹ Previous", "Cancel"]
    );
    let asked = scene.tap(4, &second, "Project 9").await;
    assert_eq!(
        asked["text"],
        "Send the prompt for a new thread in Project 9."
    );
}

#[tokio::test]
async fn a_cancelled_or_abandoned_new_takes_no_later_message_as_a_prompt() {
    let mut scene = Scene::paired().await;
    scene.project("p", "Demo", json!(null)).await;

    let asked = scene.picked(2, "Demo").await;
    let cancelled = scene.tap(4, &asked, "Cancel").await;
    assert_eq!(cancelled["text"], "Cancelled. No thread was started.");
    assert!(labels(&cancelled).is_empty());
    scene
        .refused(message(5, OWNER, "private", "after cancel"), "send /new")
        .await;

    // Another command ends the wait.
    scene.picked(6, "Demo").await;
    scene
        .refused(message(8, OWNER, "private", "/nothing"), "no /nothing")
        .await;
    scene
        .refused(message(9, OWNER, "private", "after command"), "send /new")
        .await;

    // Too late, going by when it was sent.
    scene.picked(10, "Demo").await;
    let mut late = message(12, OWNER, "private", "too late");
    late["message"]["date"] = json!(Utc::now().timestamp() + 11 * 60);
    scene.refused(late, "expired").await;
    assert!(scene.threads().is_empty());

    // Sent in time, and only handled long after: it still counts.
    scene.picked(13, "Demo").await;
    let mut queued = message(15, OWNER, "private", "in time");
    queued["message"]["date"] = json!(Utc::now().timestamp());
    scene.clock.advance(chrono::Duration::hours(1));
    scene.bot.push(queued);
    scene.bot.wait_sent(OWNER, "Thread started:").await;
    assert_eq!(scene.threads().len(), 1);
}

#[tokio::test]
async fn an_old_list_of_projects_no_longer_works() {
    let mut scene = Scene::paired().await;
    scene.project("p", "Demo", json!(null)).await;
    let list = scene.list(2).await;
    scene.clock.advance(chrono::Duration::minutes(11));
    let answer = scene.toast(3, &data(&list, "Demo")).await;
    assert_eq!(answer, "That list has expired. Send /new again.");
}

#[tokio::test]
async fn a_message_to_another_threads_topic_goes_there_and_ends_the_wait() {
    let mut scene = Scene::paired().await;
    scene.project("p", "Demo", json!(null)).await;
    scene.picked(2, "Demo").await;
    scene.bot.push(message(4, OWNER, "private", "first"));
    scene.bot.wait_sent(OWNER, "Thread started:").await;

    scene.picked(5, "Demo").await;
    let mut typed = message(7, OWNER, "private", "more");
    typed["message"]["message_thread_id"] = json!(FIRST_TOPIC);
    scene.bot.push(typed);
    scene.bot.handled(7).await;
    scene
        .refused(message(8, OWNER, "private", "later"), "send /new")
        .await;
    let threads = scene.threads();
    assert_eq!(threads.len(), 1);
    let messages = scene.projection(&threads[0])["messages"].clone();
    let texts: Vec<_> = messages
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["text"].clone())
        .collect();
    assert_eq!(texts, ["first", "more"]);
}

#[tokio::test]
async fn the_user_is_told_why_a_thread_could_not_be_started() {
    let mut scene = Scene::paired().await;
    scene
        .project(
            "p",
            "Demo",
            json!({"defaultModelSelection": {"instanceId": "gone", "model": "m"}}),
        )
        .await;
    scene.picked(2, "Demo").await;
    scene
        .refused(
            message(4, OWNER, "private", "go"),
            "Could not start the thread: provider gone is not available.",
        )
        .await;
    assert!(scene.threads().is_empty());
    assert!(scene.bot.topics().is_empty());
}

#[tokio::test]
async fn alerts_only_mode_refuses_new_and_its_old_buttons() {
    let mut scene = Scene::paired().await;
    scene.project("p", "Demo", json!(null)).await;
    let list = scene.list(2).await;
    scene.picked(3, "Demo").await;
    scene
        .rpc
        .ok(
            "kiln.telegram.configure",
            json!({"action": "setMode", "mode": "alertsOnly"}),
        )
        .await;

    let lists = scene.lists().len();
    scene
        .refused(message(5, OWNER, "private", "/new"), "alerts-only mode")
        .await;
    assert_eq!(scene.lists().len(), lists);
    let answer = scene.toast(6, &data(&list, "Demo")).await;
    assert_eq!(answer, "That button no longer works.");

    // Back to full content, neither the button nor the wait has come back.
    scene
        .rpc
        .ok(
            "kiln.telegram.configure",
            json!({"action": "setMode", "mode": "fullContent"}),
        )
        .await;
    let answer = scene.toast(7, &data(&list, "Demo")).await;
    assert_eq!(answer, "That button no longer works.");
    scene
        .refused(message(8, OWNER, "private", "go"), "send /new")
        .await;
    assert!(scene.threads().is_empty());
}

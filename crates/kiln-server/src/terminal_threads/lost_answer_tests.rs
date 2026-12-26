//! An answer given from elsewhere that Kiln accepts, but that the CLI never gets. Here the effect
//! that carries it there runs when the test says, so what comes between is certain.

use kiln_protocol::orchestration::{ThreadProjection, TurnItem, TurnItemBody};
use kiln_providers::provider::HookEndpoint;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::TerminalWaits;
use super::recording::{Recording, begin, serve};
use crate::effects::EffectHandler as _;
use crate::session_harness::SessionHarness;

const T: &str = "t-1";

/// A Terminal thread whose CLI posts its hooks, which the test does for it.
struct Scene {
    harness: SessionHarness,
    recording: Recording,
    endpoint: HookEndpoint,
    _stop: watch::Sender<bool>,
}

impl Scene {
    async fn start() -> Self {
        let harness = SessionHarness::new().await;
        harness.create_thread(T).await;
        let commit = kiln_store::Commit {
            terminal_thread: Some(kiln_store::TerminalThread {
                thread_id: T.into(),
                native_session_id: Some("session-1".into()),
                first_message: None,
            }),
            ..Default::default()
        };
        harness.orchestrator.store().commit(commit).unwrap();
        let (stop, stopping) = watch::channel(false);
        serve(&harness.orchestrator, TerminalWaits::default(), stopping)
            .await
            .unwrap();
        let thread = harness.projection(T).await.thread;
        let (recording, endpoint) = begin(
            &harness.orchestrator,
            &thread,
            "claudeAgent",
            harness.fake.instance("claudeAgent"),
            harness.workspace().into(),
            "session-1",
        )
        .unwrap();
        Scene {
            harness,
            recording,
            endpoint,
            _stop: stop,
        }
    }

    fn hook(&self, event: &str, extra: Value) -> reqwest::RequestBuilder {
        let mut payload = json!({"hook_event_name": event, "session_id": "session-1",
                                 "prompt_id": "p1", "cwd": "/work"});
        let extra = extra.as_object().unwrap().clone();
        payload.as_object_mut().unwrap().extend(extra);
        reqwest::Client::new()
            .post(&self.endpoint.url)
            .header("Authorization", &self.endpoint.authorization_header)
            .body(payload.to_string())
    }

    async fn when(&self, ready: impl Fn(&ThreadProjection) -> bool) -> ThreadProjection {
        self.harness.wait_for(T, ready).await
    }

    /// Runs the effect that takes the answer to the CLI, and no other.
    async fn deliver(&self) {
        while let Some(record) = self.harness.claim() {
            let answer = record.effect_type == "runtime-request.respond";
            if answer {
                self.harness.effects.run(&record).await.unwrap();
            }
            self.harness
                .orchestrator
                .store()
                .succeed_effect(&record)
                .unwrap();
            if answer {
                return;
            }
        }
        panic!("no answer to deliver");
    }
}

fn notices(thread: &ThreadProjection) -> Vec<&str> {
    let items = thread.turn_items.iter().filter_map(TurnItem::known);
    let said = items.filter_map(|item| match &item.body {
        TurnItemBody::SystemNotice(notice) => Some(notice.message.as_str()),
        _ => None,
    });
    said.collect()
}

#[tokio::test]
async fn an_answer_the_cli_no_longer_waits_for_is_not_recorded_as_the_one_that_counted() {
    let scene = Scene::start().await;
    let typed = scene.hook("UserPromptSubmit", json!({"prompt": "go"}));
    typed.send().await.unwrap();
    let asks = json!({"tool_name": "Bash", "tool_input": {"command": "touch f"}});
    let asked = tokio::spawn(scene.hook("PermissionRequest", asks).send());
    let thread = scene
        .when(|thread| !thread.runtime_requests.is_empty())
        .await;
    let request = thread.runtime_requests[0].id.clone();
    scene
        .harness
        .dispatch(
            json!({"type": "runtime-request.respond", "commandId": "accept",
                         "threadId": T, "requestId": request, "decision": "accept"}),
        )
        .await;

    // Claude's own prompt was answered first, and its turn is over.
    let over = scene.hook("Stop", json!({"last_assistant_message": "done"}));
    over.send().await.unwrap();
    asked.await.unwrap().unwrap();
    scene.deliver().await;

    let thread = scene.when(|thread| !notices(thread).is_empty()).await;
    assert_eq!(thread.runtime_requests[0].decision, None);
    assert!(notices(&thread)[0].contains("too late"));
    drop(scene.recording);
}

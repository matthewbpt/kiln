use serde_json::json;

use super::*;
use crate::model::{Environment, EnvironmentKind, OptionValue, ProviderKind, Snapshot, Update};

fn draft() -> TaskDraft {
    let mut draft = TaskDraft::new(EnvironmentId::new("box"), Utc::now());
    draft.title = "Triage".into();
    draft.prompt = "Sort.".into();
    draft
}

fn state(providers: Value) -> AppState {
    let id = EnvironmentId::new("box");
    let mut state = AppState::default();
    state.apply(Update::Snapshot(Snapshot {
        environments: vec![Environment {
            id: id.clone(),
            label: "Box".into(),
            kind: EnvironmentKind::Remote,
            connection: ConnectionState::Connected,
            scratch_root: None,
            pull_request_watch: false,
            pull_request_checks: false,
            telegram: false,
            terminal_threads: None,
            scheduled_tasks: TaskSupport::default(),
        }],
        catalogs: vec![(id, Catalog::from_wire(providers.as_array().unwrap()))],
        ..Snapshot::default()
    }));
    state
}

fn default_of(state: &AppState) -> Option<(String, String)> {
    state.task_model(&draft()).map(|m| (m.instance_id, m.model))
}

fn named(instance: &str, model: &str) -> Option<(String, String)> {
    Some((instance.into(), model.into()))
}

#[test]
fn the_default_model_skips_what_the_environment_cannot_run() {
    let mut state = state(json!([
        {"instanceId": "broken", "driver": "codex", "status": "error",
         "models": [{"slug": "gpt", "name": "GPT", "isDefault": true}]},
        {"instanceId": "signedOut", "driver": "codex", "status": "warning",
         "auth": {"status": "unauthenticated"},
         "models": [{"slug": "gpt", "name": "GPT", "isDefault": true}]},
        {"instanceId": "claudeAgent", "driver": "claudeAgent", "status": "ready",
         "models": [{"slug": "old", "name": "Old", "isDefault": true, "isLegacy": true},
                    {"slug": "haiku", "name": "Haiku"},
                    {"slug": "opus", "name": "Opus", "isDefault": true}]},
    ]));
    // The app's default is a model this environment does not have, or cannot run.
    for (instance, model) in [
        ("claudeAgent", "gone"),
        ("broken", "gpt"),
        ("nowhere", "gpt"),
    ] {
        let mut wanted = ModelSelection::new(ProviderKind::Codex, model);
        wanted.instance_id = instance.into();
        state.set_default_model(Some(wanted));
        assert_eq!(
            default_of(&state),
            named("claudeAgent", "opus"),
            "{instance}"
        );
    }
    state.set_default_model(Some(ModelSelection::new(
        ProviderKind::ClaudeAgent,
        "haiku",
    )));
    assert_eq!(default_of(&state), named("claudeAgent", "haiku"));
}

#[test]
fn an_environment_without_models_has_no_default() {
    assert_eq!(default_of(&state(json!([]))), None);
}

#[test]
fn the_apps_default_keeps_only_the_options_the_environment_offers() {
    let mut state = state(json!([
        {"instanceId": "codex", "driver": "codex", "status": "ready",
         "models": [{"slug": "gpt", "name": "GPT", "capabilities": {"optionDescriptors": [
            {"id": "effort", "label": "Effort", "type": "select",
             "options": [{"id": "low", "label": "Low"}]},
            {"id": "fast", "label": "Fast", "type": "boolean"}]}}]},
    ]));
    let mut wanted = ModelSelection::new(ProviderKind::Codex, "gpt");
    wanted.options = vec![
        ("effort".into(), OptionValue::Choice("max".into())),
        ("fast".into(), OptionValue::Flag(true)),
        ("unknown".into(), OptionValue::Flag(true)),
    ];
    state.set_default_model(Some(wanted));
    assert_eq!(
        state.task_model(&draft()).unwrap().options,
        [("fast".to_owned(), OptionValue::Flag(true))]
    );
}

#[test]
fn a_picked_model_stays_while_its_provider_is_switched_on() {
    let providers = |codex: Value| {
        let mut codex = codex;
        codex["instanceId"] = json!("codex");
        codex["models"] = json!([{"slug": "gpt", "name": "GPT"}]);
        state(
            json!([codex, {"instanceId": "claudeAgent", "status": "ready",
            "models": [{"slug": "opus", "name": "Opus"}]}]),
        )
    };
    let mut draft = draft();
    draft.model = Some(ModelSelection::new(ProviderKind::Codex, "gpt"));
    let model = |state: AppState| state.task_model(&draft).unwrap().model;
    assert_eq!(model(providers(json!({"status": "error"}))), "gpt");
    assert_eq!(model(providers(json!({"enabled": false}))), "opus");
}

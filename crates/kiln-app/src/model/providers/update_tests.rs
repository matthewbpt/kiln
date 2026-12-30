//! The provider-update workflow through `AppState`: apply updates, call an intent, then check the
//! command it returned and the status it reports.

use serde_json::{Value, json};

use super::{ProviderSettings, ProviderUpdateRequestState, ProviderUpdateTarget};
use crate::model::{
    AppState, Command, ConnectionState, Environment, EnvironmentAccess, EnvironmentId,
    EnvironmentKind, Snapshot, Update,
};

const MANAGE: &[&str] = &["providers:manage"];

fn environment(id: &str) -> Environment {
    Environment {
        id: EnvironmentId::new(id),
        label: id.into(),
        kind: EnvironmentKind::Remote,
        connection: ConnectionState::Connected,
        scratch_root: None,
        pull_request_watch: false,
        pull_request_checks: false,
        telegram: false,
        terminal_threads: None,
        scheduled_tasks: Default::default(),
    }
}

/// An installed provider with a newer version its server can install, changed by `extra`.
fn provider(id: &str, extra: Value) -> Value {
    let mut provider = json!({
        "instanceId": id, "driver": "claudeAgent", "enabled": true, "installed": true,
        "versionAdvisory": {
            "status": "behind_latest", "latestVersion": "2.1.333", "canUpdate": true,
        },
    });
    for (key, value) in extra.as_object().unwrap() {
        provider[key] = value.clone();
    }
    provider
}

fn target(environment: &str, instance: &str) -> ProviderUpdateTarget {
    ProviderUpdateTarget {
        environment_id: EnvironmentId::new(environment),
        driver: "claudeAgent".into(),
        instance_id: instance.into(),
    }
}

fn publish(state: &mut AppState, environment: &str, providers: &[Value]) {
    state.apply(Update::ProviderSettings {
        environment_id: EnvironmentId::new(environment),
        settings: ProviderSettings::from_config(&Value::Null, providers),
    });
}

fn grant(state: &mut AppState, environment: &str, scopes: Option<&[&str]>) {
    state.apply(Update::MachineAccess {
        environment_id: EnvironmentId::new(environment),
        access: EnvironmentAccess {
            scopes: scopes.map(|scopes| scopes.iter().map(|s| (*s).to_owned()).collect()),
            ..Default::default()
        },
    });
}

/// Connected environments this app may manage, each with its providers.
fn state(environments: &[(&str, &[Value])]) -> AppState {
    let mut state = AppState::default();
    for (id, providers) in environments {
        state.apply(Update::EnvironmentUpserted(environment(id)));
        grant(&mut state, id, Some(MANAGE));
        publish(&mut state, id, providers);
    }
    state
}

#[test]
fn an_individual_request_is_sent_once() {
    let mut state = state(&[("a", &[provider("claude", json!({}))])]);
    let claude = target("a", "claude");
    let status = state.provider_update_status(&claude);
    assert_eq!(status.available.as_deref(), Some("v2.1.333"));
    assert_eq!(status.request, ProviderUpdateRequestState::None);

    assert_eq!(
        state.request_provider_update(claude.clone()),
        Some(Command::UpdateProvider(claude.clone()))
    );
    assert_eq!(
        state.provider_update_status(&claude).request,
        ProviderUpdateRequestState::Requesting
    );
    assert_eq!(state.request_provider_update(claude), None, "duplicate");
}

#[test]
fn a_request_needs_a_provider_its_environment_reported() {
    let mut state = state(&[("a", &[provider("claude", json!({}))])]);
    let other_driver = ProviderUpdateTarget {
        driver: "codex".into(),
        ..target("a", "claude")
    };
    for unknown in [target("b", "claude"), target("a", "work"), other_driver] {
        assert_eq!(state.request_provider_update(unknown.clone()), None);
        assert_eq!(
            state.provider_update_status(&unknown).request,
            ProviderUpdateRequestState::None
        );
    }
}

fn finish(state: &mut AppState, target: &ProviderUpdateTarget, error: Option<&str>) {
    state.apply(Update::ProviderUpdateFinished {
        target: target.clone(),
        error: error.map(str::to_owned),
    });
}

fn failed(message: &str) -> ProviderUpdateRequestState {
    ProviderUpdateRequestState::Failed(message.into())
}

#[test]
fn finishing_without_an_error_clears_the_request() {
    let mut state = state(&[("a", &[provider("claude", json!({}))])]);
    let claude = target("a", "claude");
    state.request_provider_update(claude.clone()).unwrap();
    finish(&mut state, &claude, None);
    assert_eq!(
        state.provider_update_status(&claude).request,
        ProviderUpdateRequestState::None
    );
    assert!(state.request_provider_update(claude).is_some(), "again");
}

#[test]
fn a_request_error_is_shown_until_the_retry() {
    let mut state = state(&[("a", &[provider("claude", json!({}))])]);
    let claude = target("a", "claude");
    state.request_provider_update(claude.clone()).unwrap();
    finish(&mut state, &claude, Some("Connection lost"));
    let status = state.provider_update_status(&claude);
    assert_eq!(status.request, failed("Connection lost"));
    assert_eq!(status.blocker, None);

    assert!(state.request_provider_update(claude.clone()).is_some());
    assert_eq!(
        state.provider_update_status(&claude).request,
        ProviderUpdateRequestState::Requesting
    );
}

#[test]
fn an_error_for_an_unknown_request_changes_nothing() {
    let mut state = state(&[("a", &[provider("claude", json!({}))])]);
    let claude = target("a", "claude");
    let before = state.provider_update_status(&claude);
    finish(&mut state, &claude, Some("Connection lost"));
    assert_eq!(state.provider_update_status(&claude), before);
}

#[test]
fn newer_server_state_overtakes_a_request_error() {
    let old = json!({"status": "failed", "message": "Installer failed"});
    let shown = failed("Connection lost");
    let cases = [
        (
            "newer",
            json!({"status": "succeeded"}),
            ProviderUpdateRequestState::None,
        ),
        ("unchanged", old.clone(), shown.clone()),
        ("cleared", Value::Null, shown.clone()),
        ("unrecognised", json!({"status": "paused"}), shown.clone()),
    ];
    for (name, new, expected) in cases {
        let mut state = state(&[("a", &[provider("claude", json!({"updateState": old}))])]);
        let claude = target("a", "claude");
        state.request_provider_update(claude.clone()).unwrap();
        finish(&mut state, &claude, Some("Connection lost"));
        publish(
            &mut state,
            "a",
            &[provider("claude", json!({"updateState": new}))],
        );
        assert_eq!(
            state.provider_update_status(&claude).request,
            expected,
            "{name}"
        );
    }

    let mut state = state(&[("a", &[provider("claude", json!({}))])]);
    let claude = target("a", "claude");
    state.request_provider_update(claude.clone()).unwrap();
    finish(&mut state, &claude, Some("Connection lost"));
    publish(&mut state, "a", &[]);
    assert_eq!(
        state.provider_update_status(&claude).request,
        shown,
        "the provider is missing"
    );
}

#[test]
fn a_pending_request_is_never_overtaken() {
    let mut state = state(&[("a", &[provider("claude", json!({}))])]);
    let claude = target("a", "claude");
    state.request_provider_update(claude.clone()).unwrap();
    publish(
        &mut state,
        "a",
        &[provider(
            "claude",
            json!({"updateState": {"status": "running", "message": "Installing"}}),
        )],
    );
    let status = state.provider_update_status(&claude);
    assert_eq!(status.request, ProviderUpdateRequestState::Requesting);
    assert_eq!(status.outcome.as_deref(), Some("Updating · Installing"));
    assert!(status.active);
}

#[test]
fn requests_outlive_snapshots_and_their_environment() {
    let claude_provider = [provider("claude", json!({}))];
    let mut state = state(&[("a", &claude_provider)]);
    let claude = target("a", "claude");
    state.request_provider_update(claude.clone()).unwrap();
    let requesting = |state: &AppState| {
        assert_eq!(
            state.provider_update_status(&claude).request,
            ProviderUpdateRequestState::Requesting
        );
    };

    state.apply(Update::Snapshot(Snapshot {
        environments: vec![environment("a")],
        ..Default::default()
    }));
    requesting(&state);
    state.apply(Update::EnvironmentUpserted(Environment {
        connection: ConnectionState::Disconnected,
        ..environment("a")
    }));
    requesting(&state);
    state.apply(Update::EnvironmentRemoved(EnvironmentId::new("a")));
    requesting(&state);
    finish(&mut state, &claude, Some("Connection lost"));
    assert_eq!(
        state.provider_update_status(&claude).request,
        failed("Connection lost")
    );
}

/// Each case: the connection, the session's scopes, what differs from an updatable provider, why
/// an individual update is blocked, and whether Update all takes it.
#[test]
fn only_an_updatable_provider_can_be_requested() {
    use ConnectionState::{Backoff, Connected, Disconnected};
    let advisory = |status: &str, can_update: bool| {
        json!({"versionAdvisory": {
            "status": status, "latestVersion": "2.1.333", "canUpdate": can_update,
        }})
    };
    let mut retry = advisory("unknown", true);
    retry["updateState"] = json!({"status": "failed"});
    let mut manual_retry = advisory("unknown", false);
    manual_retry["updateState"] = json!({"status": "failed"});
    let manage = Some(MANAGE);
    #[rustfmt::skip]
    let cases = [
        (Connected, manage, json!({}), None, true),
        (Disconnected, manage, json!({}), Some("Offline"), false),
        (Backoff, manage, json!({}), Some("Reconnecting…"), false),
        (Connected, manage, json!({"enabled": false}), Some("Provider disabled"), false),
        (Connected, manage, json!({"installed": false}), Some("CLI not installed"), false),
        (Connected, manage, json!({"updateState": {"status": "queued"}}), Some("Update in progress"), false),
        (Connected, manage, json!({"updateState": {"status": "running"}}), Some("Update in progress"), false),
        (Connected, Some(&["orchestration:read"][..]), json!({}), Some("Requires providers:manage"), false),
        (Connected, None, json!({}), Some("Provider update access unverified"), false),
        (Connected, manage, advisory("current", true), Some("Up to date"), false),
        (Connected, manage, json!({"compatibilityAdvisory": {"latestVersionStatus": "broken"}}), Some("Latest version is incompatible"), false),
        (Connected, manage, json!({"compatibilityAdvisory": {"latestVersionStatus": "unsupported"}}), Some("Latest version is incompatible"), false),
        (Connected, manage, advisory("behind_latest", false), Some("Manual update required"), false),
        (Connected, manage, advisory("unknown", false), Some("Manual update required"), false),
        (Connected, manage, manual_retry, Some("Manual update required"), false),
        (Connected, manage, advisory("unknown", true), Some("Update availability unknown"), false),
        (Connected, manage, json!({"updateState": {"status": "failed"}}), None, true),
        // A failed update can be retried on its own even when the newest version is not known.
        (Connected, manage, retry, None, false),
    ];
    for (connection, scopes, extra, blocker, in_update_all) in cases {
        let case = format!("{connection:?} {scopes:?} {extra}");
        let mut state = state(&[("a", &[provider("claude", extra)])]);
        state.apply(Update::EnvironmentUpserted(Environment {
            connection,
            ..environment("a")
        }));
        grant(&mut state, "a", scopes);
        let claude = target("a", "claude");
        assert_eq!(state.can_update_all_providers(), in_update_all, "{case}");
        assert_eq!(
            state.provider_update_status(&claude).blocker,
            blocker,
            "{case}"
        );
        assert_eq!(
            state.request_provider_update(claude).is_some(),
            blocker.is_none(),
            "{case}"
        );
    }
}

fn update_all(state: &mut AppState) -> Vec<ProviderUpdateTarget> {
    match state.request_all_provider_updates() {
        Some(Command::UpdateAllProviders(targets)) => targets,
        other => panic!("expected a batch, got {other:?}"),
    }
}

#[test]
fn update_all_asks_for_every_eligible_provider_in_order() {
    let current = json!({"versionAdvisory": {"status": "current"}});
    let mut state = state(&[
        (
            "b",
            &[
                provider("work", json!({})),
                provider("current", current),
                provider("claude", json!({})),
            ],
        ),
        ("a", &[provider("claude", json!({}))]),
    ]);
    let expected = [
        target("b", "work"),
        target("b", "claude"),
        target("a", "claude"),
    ];
    assert_eq!(update_all(&mut state), expected);
    for target in &expected {
        assert_eq!(
            state.provider_update_status(target).request,
            ProviderUpdateRequestState::Requesting
        );
    }
    assert!(!state.can_update_all_providers());
    assert_eq!(state.request_all_provider_updates(), None);
}

#[test]
fn update_all_skips_an_environment_with_a_pending_request() {
    let providers = [provider("claude", json!({})), provider("work", json!({}))];
    let mut state = state(&[("a", &providers), ("b", &providers)]);
    state
        .request_provider_update(target("a", "claude"))
        .unwrap();
    assert_eq!(
        update_all(&mut state),
        [target("b", "claude"), target("b", "work")]
    );
    // On its own, the other provider there is not held back.
    assert!(state.request_provider_update(target("a", "work")).is_some());
}

#[test]
fn update_all_retries_a_failed_request() {
    let providers = [provider("claude", json!({})), provider("work", json!({}))];
    let mut state = state(&[("a", &providers)]);
    let claude = target("a", "claude");
    state.request_provider_update(claude.clone()).unwrap();
    finish(&mut state, &claude, Some("Connection lost"));
    assert_eq!(
        update_all(&mut state),
        [claude.clone(), target("a", "work")]
    );
    assert_eq!(
        state.provider_update_status(&claude).request,
        ProviderUpdateRequestState::Requesting
    );
}

#[test]
fn update_all_without_an_eligible_provider_asks_for_nothing() {
    let current = json!({"versionAdvisory": {"status": "current"}});
    let mut state = state(&[("a", &[provider("claude", current)])]);
    assert!(!state.can_update_all_providers());
    assert_eq!(state.request_all_provider_updates(), None);
}

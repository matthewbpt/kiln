//! The server advertises its real providers and models in the config snapshot, which is what the
//! mobile composer's model picker reads.

mod support;

use serde_json::json;
use support::fake_provider::*;
use support::{Harness, ws_schema_validator};

#[tokio::test]
async fn the_config_snapshot_lists_the_providers_and_their_models() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let stream = rpc
        .subscribe(
            "subscribeServerConfig",
            json!({"providerCatalogsOnDemand": true, "providerStatusDeltas": true}),
        )
        .await;
    let snapshot = rpc.next(stream).await;
    let providers = snapshot["config"]["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 1);
    let provider = &providers[0];
    assert_eq!(provider["instanceId"], "claudeAgent");
    assert_eq!(provider["driver"], "claudeAgent");
    assert_eq!(provider["models"][0]["slug"], "fake-model");
    assert!(
        ws_schema_validator("ServerProvider").is_valid(provider),
        "{provider}"
    );
    assert!(ws_schema_validator("ServerConfigStreamEvent").is_valid(&snapshot));

    // The unary forms agree with the stream.
    let config = rpc.ok("server.getConfig", json!({})).await;
    // (`checkedAt` is the time of the call.)
    let strip = |mut providers: serde_json::Value| {
        providers[0].as_object_mut().unwrap().remove("checkedAt");
        providers
    };
    assert_eq!(
        strip(config["providers"].clone()),
        strip(snapshot["config"]["providers"].clone())
    );
    let refreshed = rpc.ok("server.refreshProviders", json!({})).await;
    assert_eq!(refreshed["providers"][0]["instanceId"], "claudeAgent");
    assert_eq!(
        rpc.ok(
            "server.getProviderRuntimeModeLimits",
            json!({"instanceId": "claudeAgent", "cwd": "/"})
        )
        .await,
        json!({"limits": []})
    );
}

#[tokio::test]
async fn the_config_snapshot_lists_the_slash_commands_and_skills_the_provider_found() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    // The startup probe runs in the background; a refresh waits for it.
    let refreshed = rpc.ok("server.refreshProviders", json!({})).await;
    let provider = &refreshed["providers"][0];
    assert_eq!(
        provider["slashCommands"],
        json!([
            {"name": "compact", "description": "Summarize the conversation",
             "input": {"hint": "<instructions>"}},
            {"name": "cost"}
        ])
    );
    assert_eq!(
        provider["skills"],
        json!([{"name": "review", "description": "Review the changes",
                "path": "/skills/review/SKILL.md", "scope": "user", "enabled": true,
                "userInvocationOnly": true}])
    );
    assert!(
        ws_schema_validator("ServerProvider").is_valid(provider),
        "{provider}"
    );
    // And the same through the unary config.
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(config["providers"][0]["skills"][0]["name"], "review");
}

#[tokio::test]
async fn a_limits_only_refresh_naming_an_instance_reads_only_that_instance() {
    use kiln_providers::events::{UsageWindow, UsageWindowKind};
    use kiln_providers::models::UsageProbe;
    let session = |used| UsageProbe::Windows {
        windows: vec![UsageWindow {
            id: "five_hour".into(),
            kind: UsageWindowKind::Session,
            label: "Session".into(),
            used_percent: used,
            resets_at_epoch_secs: Some(1_796_212_800),
            window_duration_mins: Some(300),
        }],
        zero_spend_cap: false,
    };
    let fake = FakeProvider::new();
    fake.set_usage(session(10.0));
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let used = |answer: &serde_json::Value| {
        answer["providers"][0]["usageLimits"]["windows"][0]["usedPercent"].clone()
    };
    let first = rpc
        .ok("server.refreshProviders", json!({"limitsOnly": true}))
        .await;
    assert_eq!(used(&first), json!(10.0));

    fake.set_usage(session(40.0));
    let other = rpc
        .ok(
            "server.refreshProviders",
            json!({"limitsOnly": true, "instanceId": "codex"}),
        )
        .await;
    assert_eq!(used(&other), json!(10.0), "another instance's refresh");
    let this = rpc
        .ok(
            "server.refreshProviders",
            json!({"limitsOnly": true, "instanceId": "claudeAgent", "fresh": true}),
        )
        .await;
    assert_eq!(used(&this), json!(40.0));
}

#[tokio::test]
async fn the_account_allowance_a_probe_reads_is_served_as_usage_limits() {
    use kiln_providers::events::{UsageWindow, UsageWindowKind};
    use kiln_providers::models::UsageProbe;
    let window = |id: &str, kind, label: &str, used, reset| UsageWindow {
        id: id.into(),
        kind,
        label: label.into(),
        used_percent: used,
        resets_at_epoch_secs: Some(reset),
        window_duration_mins: Some(if id == "five_hour" { 300 } else { 10_080 }),
    };
    let fake = FakeProvider::new();
    fake.set_usage(UsageProbe::Windows {
        windows: vec![
            window(
                "seven_day",
                UsageWindowKind::Weekly,
                "Weekly",
                10.0,
                1_796_799_600,
            ),
            window(
                "five_hour",
                UsageWindowKind::Session,
                "Session",
                71.0,
                1_796_212_800,
            ),
        ],
        zero_spend_cap: false,
    });
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    // The startup probe runs in the background; a refresh waits for the same read.
    let refreshed = rpc
        .ok("server.refreshProviders", json!({"limitsOnly": true}))
        .await;
    let provider = &refreshed["providers"][0];
    let limits = &provider["usageLimits"];
    assert_eq!(
        limits["windows"],
        json!([
            {"id": "five_hour", "kind": "session", "label": "Session", "usedPercent": 71.0,
             "resetsAt": "2026-12-02T12:00:00.000Z", "windowDurationMins": 300},
            {"id": "seven_day", "kind": "weekly", "label": "Weekly", "usedPercent": 10.0,
             "resetsAt": "2026-12-09T07:00:00.000Z", "windowDurationMins": 10080}
        ])
    );
    assert!(limits["checkedAt"].is_string());
    assert!(
        ws_schema_validator("ServerProvider").is_valid(provider),
        "{provider}"
    );
    // Without the opt-in no `/usage-limits` appears; with it the provider offers the command.
    let names = |providers: &serde_json::Value| -> Vec<String> {
        providers[0]["slashCommands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(!names(&refreshed["providers"]).contains(&"usage-limits".to_owned()));
    let stream = rpc
        .subscribe("subscribeServerConfig", json!({"usageLimitsCommand": true}))
        .await;
    let snapshot = rpc.next(stream).await;
    let providers = &snapshot["config"]["providers"];
    assert_eq!(names(providers).last().unwrap(), "usage-limits");
    assert_eq!(
        providers[0]["slashCommands"]
            .as_array()
            .unwrap()
            .last()
            .unwrap(),
        &json!({"name": "usage-limits", "description": "Show this provider's usage limits"})
    );
    assert!(ws_schema_validator("ServerConfigStreamEvent").is_valid(&snapshot));
}

#[tokio::test]
async fn probed_models_push_provider_statuses_to_subscribers() {
    use async_trait::async_trait;
    use kiln_providers::models::ProviderModel;
    use kiln_providers::provider::{ProviderAdapter, ProviderInstance};
    use kiln_server::{App, ServerOptions};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::sync::Notify;

    struct DelayedProbeInstance {
        fake: Arc<dyn ProviderInstance>,
        gate: Arc<Notify>,
    }

    #[async_trait]
    impl ProviderInstance for DelayedProbeInstance {
        fn id(&self) -> &str {
            self.fake.id()
        }
        fn adapter(&self) -> Arc<dyn ProviderAdapter> {
            self.fake.adapter()
        }
        async fn list_models(&self, _cwd: PathBuf) -> kiln_providers::Result<Vec<ProviderModel>> {
            self.gate.notified().await;
            Ok(FakeProvider::models())
        }
    }

    let fake = FakeProvider::new();
    let gate = Arc::new(Notify::new());
    let home = tempfile::tempdir().unwrap();
    let mut opts: ServerOptions = support::options(home.path());
    opts.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
        kiln_server::providers::ProviderInstanceSpec {
            instance_id: "antigravity".into(),
            driver: "antigravity".into(),
            display_name: "Antigravity".into(),
            instance: Arc::new(DelayedProbeInstance {
                fake: fake.instance("antigravity"),
                gate: gate.clone(),
            }),
            models: Vec::new(),
            version: None,
        },
    ]);
    let app = App::open(opts).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let base = format!("http://{}", server.local_addr());
    let harness = Harness {
        home,
        server,
        base,
        http: reqwest::Client::new(),
    };

    let mut rpc = harness.rpc().await;
    let stream = rpc.subscribe("subscribeServerConfig", json!({})).await;
    let snapshot = rpc.next(stream).await;
    assert_eq!(
        snapshot["config"]["providers"][0]["models"],
        json!([]),
        "initial snapshot starts empty before probe completes"
    );

    gate.notify_one();

    let update = rpc.next(stream).await;
    assert_eq!(update["type"], "providerStatuses");
    assert_eq!(
        update["payload"]["providers"][0]["models"][0]["slug"],
        "fake-model"
    );
    assert!(ws_schema_validator("ServerConfigStreamEvent").is_valid(&update));
}

#[tokio::test]
async fn the_server_rereads_the_allowance_every_provider_health_refresh_interval() {
    use kiln_providers::events::{UsageWindow, UsageWindowKind};
    use kiln_providers::models::UsageProbe;
    let session = |used| UsageProbe::Windows {
        windows: vec![UsageWindow {
            id: "five_hour".into(),
            kind: UsageWindowKind::Session,
            label: "Session".into(),
            used_percent: used,
            resets_at_epoch_secs: Some(1_796_212_800),
            window_duration_mins: Some(300),
        }],
        zero_spend_cap: false,
    };
    let fake = FakeProvider::new();
    fake.set_usage(session(10.0));
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("settings.json"),
        json!({"providerHealthRefreshInterval": 50}).to_string(),
    )
    .unwrap();
    let harness = Harness::start_fake_in(home, &fake).await;
    let mut rpc = harness.rpc().await;
    let stream = rpc.subscribe("subscribeServerConfig", json!({})).await;
    let _snapshot = rpc.next(stream).await;

    // Nobody asks for a refresh: the next interval reads the account again and pushes it.
    fake.set_usage(session(40.0));
    let used = |item: &serde_json::Value| {
        item["payload"]["providers"][0]["usageLimits"]["windows"][0]["usedPercent"].clone()
    };
    let statuses = rpc
        .next_matching(stream, |item| {
            item["type"] == "providerStatuses" && used(item) == json!(40.0)
        })
        .await;
    assert!(statuses["payload"]["providers"][0]["usageLimits"]["checkedAt"].is_string());
}

#[tokio::test]
async fn nobody_watching_the_providers_means_no_periodic_reread() {
    use kiln_providers::events::{UsageWindow, UsageWindowKind};
    use kiln_providers::models::UsageProbe;
    let session = |used| UsageProbe::Windows {
        windows: vec![UsageWindow {
            id: "five_hour".into(),
            kind: UsageWindowKind::Session,
            label: "Session".into(),
            used_percent: used,
            resets_at_epoch_secs: Some(1_796_212_800),
            window_duration_mins: Some(300),
        }],
        zero_spend_cap: false,
    };
    let fake = FakeProvider::new();
    fake.set_usage(session(10.0));
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("settings.json"),
        json!({"providerHealthRefreshInterval": 20}).to_string(),
    )
    .unwrap();
    let harness = Harness::start_fake_in(home, &fake).await;
    let mut rpc = harness.rpc().await;
    // Wait out the startup probe through the unary config, which holds no subscription.
    let used = |providers: &serde_json::Value| {
        providers[0]["usageLimits"]["windows"][0]["usedPercent"].clone()
    };
    for _ in 0..100 {
        let config = rpc.ok("server.getConfig", json!({})).await;
        if used(&config["providers"]) == json!(10.0) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    fake.set_usage(session(40.0));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(
        used(&config["providers"]),
        json!(10.0),
        "ten intervals, no watcher"
    );
}

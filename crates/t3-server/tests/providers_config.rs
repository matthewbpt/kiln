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
async fn probed_models_push_provider_statuses_to_subscribers() {
    use async_trait::async_trait;
    use std::path::PathBuf;
    use std::sync::Arc;
    use t3_providers::models::ProviderModel;
    use t3_providers::provider::{ProviderAdapter, ProviderInstance};
    use t3_server::{App, ServerOptions};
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
        async fn list_models(&self, _cwd: PathBuf) -> t3_providers::Result<Vec<ProviderModel>> {
            self.gate.notified().await;
            Ok(FakeProvider::models())
        }
    }

    let fake = FakeProvider::new();
    let gate = Arc::new(Notify::new());
    let home = tempfile::tempdir().unwrap();
    let mut opts: ServerOptions = support::options(home.path());
    opts.providers = t3_server::providers::ProviderSetup::Explicit(vec![
        t3_server::providers::ProviderInstanceSpec {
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

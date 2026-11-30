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

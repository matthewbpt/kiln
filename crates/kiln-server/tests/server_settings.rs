//! `server.updateSettings`: what T3's Settings → Labs switches call. The change reaches every
//! connected client's server config live (`settingsUpdated` on `subscribeServerConfig`), so a T3
//! client deciding whether this machine offers Linked environments
//! (`config.settings.linkedEnvironmentsEnabled`) sees it without a restart.

mod support;

use serde_json::json;
use support::{Harness, ws_schema_validator};

#[tokio::test]
async fn the_config_reports_whether_linked_environments_is_on() {
    // On by default here (`ServerOptions::linked_environments`), and the config says so: T3
    // clients read it to offer linking.
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(config["settings"]["linkedEnvironmentsEnabled"], true);
    assert_eq!(config["environment"]["capabilities"]["peerLinks"], true);
}

/// T3 clients offer *Once* and the one-thread destinations only where these are true.
#[tokio::test]
async fn the_config_advertises_one_time_schedules_and_thread_modes() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    let capabilities = &config["environment"]["capabilities"];
    assert_eq!(capabilities["oneTimeSchedules"], true);
    assert_eq!(capabilities["scheduledTaskThreadModes"], true);
}

#[tokio::test]
async fn updating_a_setting_reaches_subscribers_live_and_is_kept() {
    let harness = Harness::start().await;
    let mut watcher = harness.rpc().await;
    let stream = watcher.subscribe("subscribeServerConfig", json!({})).await;
    let snapshot = watcher.next(stream).await;
    assert_eq!(snapshot["type"], "snapshot");

    let mut rpc = harness.rpc().await;
    let off = rpc
        .ok(
            "server.updateSettings",
            json!({"patch": {"linkedEnvironmentsEnabled": false}}),
        )
        .await;
    // The answer is the whole settings, as T3's.
    assert_eq!(off["linkedEnvironmentsEnabled"], false);
    assert!(
        ws_schema_validator("ServerSettings").is_valid(&off),
        "{off}"
    );
    let event = watcher
        .next_matching(stream, |item| item["type"] == "settingsUpdated")
        .await;
    assert_eq!(
        event["payload"]["settings"]["linkedEnvironmentsEnabled"],
        false
    );
    assert!(
        ws_schema_validator("ServerConfigStreamEvent").is_valid(&event),
        "{event}"
    );

    rpc.ok(
        "server.updateSettings",
        json!({"patch": {"linkedEnvironmentsEnabled": true}}),
    )
    .await;
    let event = watcher
        .next_matching(stream, |item| item["type"] == "settingsUpdated")
        .await;
    assert_eq!(
        event["payload"]["settings"]["linkedEnvironmentsEnabled"],
        true
    );
    // A fresh read agrees, and so does a new subscriber's snapshot.
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(config["settings"]["linkedEnvironmentsEnabled"], true);

    // Turned off, it stays off across a restart (`<home>/settings.json`, as T3's userdata).
    rpc.ok(
        "server.updateSettings",
        json!({"patch": {"linkedEnvironmentsEnabled": false}}),
    )
    .await;
    let home = harness.stop().await;
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.path().join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(saved["linkedEnvironmentsEnabled"], false);
    let restarted = Harness::start_in(home).await;
    let mut rpc = restarted.rpc().await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(config["settings"]["linkedEnvironmentsEnabled"], false);
}

#[tokio::test]
async fn a_patch_keeps_the_other_settings_in_the_file() {
    let harness = Harness::start().await;
    std::fs::write(
        harness.home.path().join("settings.json"),
        r#"{"sidebarAutoSettleAfterDays": 3}"#,
    )
    .unwrap();
    let mut rpc = harness.rpc().await;
    let settings = rpc
        .ok(
            "server.updateSettings",
            json!({"patch": {"linkedEnvironmentsEnabled": false}}),
        )
        .await;
    assert_eq!(settings["sidebarAutoSettleAfterDays"], 3);
    let saved: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(harness.home.path().join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved,
        json!({"sidebarAutoSettleAfterDays": 3, "linkedEnvironmentsEnabled": false})
    );
}

#[tokio::test]
async fn a_patch_that_is_not_settings_fails_as_t3s_does() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let error = rpc
        .call(
            "server.updateSettings",
            json!({"patch": {"linkedEnvironmentsEnabled": "yes"}}),
        )
        .await
        .unwrap_err();
    let error = &error["cause"][0]["error"];
    assert_eq!(error["_tag"], "ServerSettingsError", "{error}");
    assert_eq!(error["operation"], "normalize");
}

/// A `settings.json` written by a Kiln that had a setting this one has not (DISK1's
/// `sharedBuildFolderEnabled`, withdrawn in DISK1R) still loads: unknown keys are ignored, as
/// T3 does, and the known ones beside them still apply.
#[tokio::test]
async fn a_settings_file_with_an_unknown_key_still_loads() {
    let harness = Harness::start().await;
    std::fs::write(
        harness.home.path().join("settings.json"),
        r#"{"sharedBuildFolderEnabled": false, "fastWorktreeCheckout": true}"#,
    )
    .unwrap();
    let mut rpc = harness.rpc().await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    let settings = &config["settings"];
    assert_eq!(settings["fastWorktreeCheckout"], true);
    assert!(
        settings.get("sharedBuildFolderEnabled").is_none(),
        "{settings}"
    );
    assert!(
        ws_schema_validator("ServerSettings").is_valid(settings),
        "{settings}"
    );
    let updated = rpc
        .ok(
            "server.updateSettings",
            json!({"patch": {"fastWorktreeCheckout": false}}),
        )
        .await;
    assert_eq!(updated["fastWorktreeCheckout"], false);
}

/// WT1: Kiln's `worktreeManager` is a server setting Settings can switch: `"git"` by default,
/// `"worktrunk"` to make worktrees with `wt`. Nothing else is accepted. T3's schema allows the
/// extra key.
#[tokio::test]
async fn the_worktree_manager_is_a_setting_settings_can_switch() {
    use kiln_git::worktree::{WorktreeManager, Worktrunk};
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(config["settings"]["worktreeManager"], "git");
    assert!(
        ws_schema_validator("ServerSettings").is_valid(&config["settings"]),
        "{}",
        config["settings"]
    );

    let settings = rpc
        .ok(
            "server.updateSettings",
            json!({"patch": {"worktreeManager": "worktrunk"}}),
        )
        .await;
    assert_eq!(settings["worktreeManager"], "worktrunk");
    assert_eq!(
        kiln_server::server_settings::worktree_manager(harness.home.path()),
        WorktreeManager::Worktrunk(Worktrunk::default())
    );

    let error = rpc
        .call(
            "server.updateSettings",
            json!({"patch": {"worktreeManager": "jj"}}),
        )
        .await
        .unwrap_err();
    let error = &error["cause"][0]["error"];
    assert_eq!(error["operation"], "normalize", "{error}");
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(config["settings"]["worktreeManager"], "worktrunk");
}

#[tokio::test]
async fn title_model_patches_merge_options_only_when_the_model_is_omitted() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let update = |selection| json!({"patch": {"textGenerationModelSelection": selection}});
    let merged = rpc
        .ok(
            "server.updateSettings",
            update(json!({
                "options": [{"id": "style", "value": "short"}]
            })),
        )
        .await;
    assert_eq!(
        merged["textGenerationModelSelection"]["instanceId"],
        "codex"
    );
    assert_eq!(
        merged["textGenerationModelSelection"]["options"],
        json!([
            {"id": "reasoningEffort", "value": "low"}, {"id": "style", "value": "short"}
        ])
    );
    let replaced = rpc
        .ok(
            "server.updateSettings",
            update(json!({
                "instanceId": "claudeAgent", "model": "claude-haiku-5-5"
            })),
        )
        .await;
    assert_eq!(
        replaced["textGenerationModelSelection"],
        json!({
            "instanceId": "claudeAgent", "model": "claude-haiku-5-5"
        })
    );
    rpc.ok(
        "server.updateSettings",
        update(json!({
            "options": [{"id": "effort", "value": "low"}]
        })),
    )
    .await;
    let cleared = rpc
        .ok("server.updateSettings", update(json!({"options": []})))
        .await;
    assert!(
        cleared["textGenerationModelSelection"]
            .get("options")
            .is_none()
    );
}

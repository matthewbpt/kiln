//! Settings → Providers: `server.updateSettings` with T3's `providerInstanceMutation` configures
//! the provider instances (enable, binary, environment, launch arguments, extra instances). New
//! sessions run with the change at once; a session already open keeps what it was opened with.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::fake_provider::*;
use support::rpc::Rpc;
use support::{Harness, init_repo, ws_schema_validator};

async fn until(mut ready: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out");
}

async fn project(rpc: &mut Rpc) -> tempfile::TempDir {
    let repo = init_repo();
    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
    )
    .await;
    repo
}

fn launch(command: &str, instance: &str) -> Value {
    json!({"commandId": command, "projectId": "project-1", "title": command,
           "modelSelection": {"instanceId": instance, "model": "fake-model"},
           "runtimeMode": "full-access", "interactionMode": "default",
           "workspaceStrategy": {"type": "root"},
           "initialMessage": {"text": "hello", "attachments": []}})
}

fn mutation(operation: &str, id: &str, instance: Value) -> Value {
    let mutation = json!({"operation": operation, "instanceId": id, "instance": instance});
    assert!(
        ws_schema_validator("ProviderInstanceMutation").is_valid(&mutation),
        "{mutation}"
    );
    json!({"patch": {}, "providerInstanceMutation": mutation})
}

fn provider<'a>(providers: &'a Value, id: &str) -> &'a Value {
    providers
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["instanceId"] == id)
        .unwrap_or_else(|| panic!("no {id} in {providers}"))
}

#[tokio::test]
async fn an_instance_is_saved_reported_live_and_its_secrets_kept_out_of_sight() {
    let fake = FakeProvider::new();
    let home = tempfile::tempdir().unwrap();
    let home_path = home.path().to_path_buf();
    let harness = Harness::start_fake_drivers_in(home, &fake, &["claudeAgent"]).await;
    let mut watcher = harness.rpc().await;
    let stream = watcher.subscribe("subscribeServerConfig", json!({})).await;
    let snapshot = watcher.next(stream).await;
    assert_eq!(
        snapshot["config"]["providers"][0]["instanceId"],
        "claudeAgent"
    );

    let mut rpc = harness.rpc().await;
    let settings = rpc
        .ok(
            "server.updateSettings",
            mutation(
                "create",
                "claudeAgent_work",
                json!({"driver": "claudeAgent", "displayName": "Claude (work)",
                       "environment": [
                           {"name": "ANTHROPIC_API_KEY", "value": "sk-secret", "sensitive": true},
                           {"name": "PLAIN", "value": "shown", "sensitive": false}],
                       "config": {"homePath": "/tmp/claude-work"}}),
            ),
        )
        .await;
    assert!(
        ws_schema_validator("ServerSettings").is_valid(&settings),
        "{settings}"
    );
    let saved = &settings["providerInstances"]["claudeAgent_work"];
    assert_eq!(
        saved["environment"],
        json!([
            {"name": "ANTHROPIC_API_KEY", "value": "", "sensitive": true, "valueRedacted": true},
            {"name": "PLAIN", "value": "shown", "sensitive": false}
        ])
    );
    let file = std::fs::read_to_string(home_path.join("settings.json")).unwrap();
    assert!(!file.contains("sk-secret"), "{file}");
    assert!(file.contains("claudeAgent_work"));

    let statuses = watcher
        .next_matching(stream, |item| item["type"] == "providerStatuses")
        .await;
    let work = provider(&statuses["payload"]["providers"], "claudeAgent_work");
    assert_eq!(work["displayName"], "Claude (work)");
    assert_eq!(work["enabled"], true);
    assert!(
        ws_schema_validator("ServerProvider").is_valid(work),
        "{work}"
    );
    let updated = watcher
        .next_matching(stream, |item| item["type"] == "settingsUpdated")
        .await;
    assert_eq!(
        updated["payload"]["settings"]["providerInstances"]["claudeAgent_work"]["environment"][0]["value"],
        ""
    );

    // Sent back as the client holds it (still redacted), the secret stays.
    let mut instance = saved.clone();
    instance["displayName"] = json!("Work");
    rpc.ok(
        "server.updateSettings",
        mutation("upsert", "claudeAgent_work", instance),
    )
    .await;
    let home = harness.stop().await;
    let harness = Harness::start_fake_drivers_in(home, &fake, &["claudeAgent"]).await;
    let mut rpc = harness.rpc().await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(
        provider(&config["providers"], "claudeAgent_work")["displayName"],
        "Work"
    );
    let _repo = project(&mut rpc).await;
    rpc.ok(
        "orchestration.launchThread",
        launch("work", "claudeAgent_work"),
    )
    .await;
    until(|| !fake.opened_with().is_empty()).await;
    let env = fake.opened_with()[0].clone().unwrap().env;
    assert!(
        env.contains(&("ANTHROPIC_API_KEY".into(), "sk-secret".into())),
        "{env:?}"
    );
    assert!(env.contains(&("CLAUDE_CONFIG_DIR".into(), "/tmp/claude-work".into())));

    // Removing the instance removes its stored secret.
    rpc.ok(
        "server.updateSettings",
        json!({"patch": {}, "providerInstanceMutation":
               {"operation": "remove", "instanceId": "claudeAgent_work"}}),
    )
    .await;
    let secrets: Vec<_> = std::fs::read_dir(harness.home.path().join("secrets"))
        .map(|dir| dir.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(
        !secrets
            .iter()
            .any(|name| name.to_string_lossy().starts_with("provider-env-")),
        "{secrets:?}"
    );
}

#[tokio::test]
async fn bad_mutations_are_refused_with_t3s_error() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_drivers(&fake, &["claudeAgent"]).await;
    let mut rpc = harness.rpc().await;
    let instance = json!({"driver": "claudeAgent"});
    rpc.ok(
        "server.updateSettings",
        mutation("create", "claudeAgent", instance.clone()),
    )
    .await;
    let error = rpc
        .call(
            "server.updateSettings",
            mutation("create", "claudeAgent", instance),
        )
        .await
        .unwrap_err();
    let error = &error["cause"][0]["error"];
    assert_eq!(error["_tag"], "ServerSettingsError", "{error}");
    assert_eq!(error["operation"], "create-provider-instance");
    assert_eq!(error["providerInstanceId"], "claudeAgent");

    for bad in [
        json!({"operation": "upsert", "instanceId": "has space", "instance": {"driver": "codex"}}),
        json!({"operation": "upsert", "instanceId": "codex",
               "instance": {"driver": "codex", "environment": [{"name": "A-B", "value": ""}]}}),
    ] {
        let error = rpc
            .call(
                "server.updateSettings",
                json!({"patch": {}, "providerInstanceMutation": bad}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error["cause"][0]["error"]["operation"], "normalize",
            "{error}"
        );
    }
    let error = rpc
        .call(
            "server.updateSettings",
            json!({"patch": {"providerInstances": {"x": {"driver": 1}}}}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error["cause"][0]["error"]["operation"], "normalize",
        "{error}"
    );
}

#[tokio::test]
async fn new_sessions_run_the_new_settings_and_a_running_session_keeps_its_own() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_drivers(&fake, &["claudeAgent"]).await;
    let mut rpc = harness.rpc().await;
    let _repo = project(&mut rpc).await;
    let first = rpc
        .ok("orchestration.launchThread", launch("a", "claudeAgent"))
        .await;
    let first = first["threadId"].as_str().unwrap().to_owned();
    until(|| fake.turns().len() == 1).await;
    let before = fake.opened_with()[0].clone().unwrap();
    assert_eq!(
        before.binary_path.as_deref(),
        Some(std::path::Path::new("fake-cli"))
    );
    assert!(before.launch_args.is_empty());

    rpc.ok(
        "server.updateSettings",
        mutation(
            "upsert",
            "claudeAgent",
            json!({"driver": "claudeAgent",
                   "environment": [{"name": "EXTRA", "value": "1", "sensitive": false}],
                   "config": {"binaryPath": "/opt/claude-next/claude",
                              "launchArgs": "--chrome --append-system-prompt \"be brief\""}}),
        ),
    )
    .await;

    // The running thread's next turn reuses its open session, made with the old settings.
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "message.dispatch", "createdBy": "user", "creationSource": "mobile",
               "commandId": "again", "threadId": first, "messageId": "message-again",
               "text": "again", "attachments": [],
               "dispatchMode": {"type": "start_immediately"}}),
    )
    .await;
    until(|| fake.turns().len() == 2).await;
    assert_eq!(fake.opened_with().len(), 1, "no new session for it");

    // A new thread runs the new binary, environment and arguments.
    rpc.ok("orchestration.launchThread", launch("b", "claudeAgent"))
        .await;
    until(|| fake.opened_with().len() == 2).await;
    let after = fake.opened_with()[1].clone().unwrap();
    assert_eq!(
        after.binary_path.as_deref(),
        Some(std::path::Path::new("/opt/claude-next/claude"))
    );
    assert_eq!(
        after.launch_args,
        ["--chrome", "--append-system-prompt", "be brief"]
    );
    assert_eq!(after.env, [("EXTRA".to_owned(), "1".to_owned())]);
}

#[tokio::test]
async fn a_disabled_provider_is_refused_for_new_threads() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_drivers(&fake, &["claudeAgent"]).await;
    let mut rpc = harness.rpc().await;
    let _repo = project(&mut rpc).await;
    rpc.ok(
        "server.updateSettings",
        mutation(
            "upsert",
            "claudeAgent",
            json!({"driver": "claudeAgent", "enabled": false}),
        ),
    )
    .await;
    let config = rpc.ok("server.getConfig", json!({})).await;
    let claude = provider(&config["providers"], "claudeAgent");
    assert_eq!(claude["enabled"], false);
    assert_eq!(claude["status"], "disabled");
    assert_eq!(claude["installed"], false);
    assert!(ws_schema_validator("ServerProvider").is_valid(claude));

    let refused = rpc
        .call("orchestration.launchThread", launch("a", "claudeAgent"))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("is disabled"), "{refused}");
    assert!(fake.opened().is_empty());

    // Switched back on, it runs again.
    rpc.ok(
        "server.updateSettings",
        mutation(
            "upsert",
            "claudeAgent",
            json!({"driver": "claudeAgent", "enabled": true}),
        ),
    )
    .await;
    rpc.ok("orchestration.launchThread", launch("b", "claudeAgent"))
        .await;
    until(|| fake.opened().len() == 1).await;
}

#[tokio::test]
async fn an_extra_instance_shows_up_and_is_selectable() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_drivers(&fake, &["claudeAgent", "codex"]).await;
    let mut rpc = harness.rpc().await;
    let _repo = project(&mut rpc).await;
    rpc.ok(
        "server.updateSettings",
        mutation(
            "create",
            "claudeAgent_personal",
            json!({"driver": "claudeAgent", "displayName": "Claude (personal)",
                   "accentColor": "#f97316",
                   "config": {"homePath": "/tmp/claude-personal",
                              "customModels": ["claude-next", {"slug": "x-1", "name": "X One"}]}}),
        ),
    )
    .await;
    let refreshed = rpc.ok("server.refreshProviders", json!({})).await;
    let ids: Vec<&str> = refreshed["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["instanceId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["claudeAgent", "claudeAgent_personal", "codex"]);
    let personal = provider(&refreshed["providers"], "claudeAgent_personal");
    assert_eq!(personal["displayName"], "Claude (personal)");
    assert_eq!(personal["accentColor"], "#f97316");
    let custom: Vec<(&Value, &Value)> = personal["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["isCustom"] == true)
        .map(|m| (&m["slug"], &m["name"]))
        .collect();
    assert_eq!(
        custom,
        [
            (&json!("claude-next"), &json!("claude-next")),
            (&json!("x-1"), &json!("X One"))
        ]
    );
    assert!(ws_schema_validator("ServerProvider").is_valid(personal));

    rpc.ok(
        "orchestration.launchThread",
        launch("personal", "claudeAgent_personal"),
    )
    .await;
    until(|| !fake.opened_with().is_empty()).await;
    let config = fake.opened_with()[0].clone().unwrap();
    assert_eq!(config.instance_id, "claudeAgent_personal");
    assert_eq!(
        config.env,
        [(
            "CLAUDE_CONFIG_DIR".to_owned(),
            "/tmp/claude-personal".to_owned()
        )]
    );
}

#[tokio::test]
async fn the_sign_in_a_probe_reads_is_reported() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_drivers(&fake, &["claudeAgent"]).await;
    let mut rpc = harness.rpc().await;
    fake.set_auth(json!({"status": "unauthenticated"}));
    let refreshed = rpc.ok("server.refreshProviders", json!({})).await;
    let claude = provider(&refreshed["providers"], "claudeAgent");
    assert_eq!(claude["auth"], json!({"status": "unauthenticated"}));
    assert_eq!(claude["status"], "error");
    assert_eq!(
        claude["message"],
        "Claude Code is not authenticated. Run `claude auth login` and try again."
    );
    fake.set_auth(
        json!({"status": "authenticated", "email": "dev@example.com",
                         "type": "pro", "label": "Claude Pro Subscription"}),
    );
    let refreshed = rpc.ok("server.refreshProviders", json!({})).await;
    let claude = provider(&refreshed["providers"], "claudeAgent");
    assert_eq!(claude["status"], "ready");
    assert_eq!(claude["auth"]["label"], "Claude Pro Subscription");
    assert!(claude.get("message").is_none());
    assert!(ws_schema_validator("ServerProvider").is_valid(claude));
}

/// The names of the skills the instance offers in `cwd` (`workspaceSnapshots`), if it was asked.
fn skills_in(provider: &Value, cwd: &str) -> Option<Vec<String>> {
    let snapshots = provider["workspaceSnapshots"].as_array()?;
    let snapshot = snapshots.iter().find(|s| s["cwd"] == cwd)?;
    let skills = snapshot["skills"].as_array().unwrap().iter();
    Some(
        skills
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect(),
    )
}

#[tokio::test]
async fn a_refresh_naming_a_folder_reads_that_folders_skills() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_drivers(&fake, &["claudeAgent", "codex"]).await;
    let mut watcher = harness.rpc().await;
    let mut rpc = harness.rpc().await;
    rpc.ok("server.refreshProviders", json!({})).await;
    fake.set_workspace_skills(&[("/a", None, "deploy"), ("/b", None, "lint")]);
    let stream = watcher.subscribe("subscribeServerConfig", json!({})).await;
    watcher.next(stream).await;
    let refresh = |cwd: &str| json!({"instanceId": "codex", "cwd": cwd});

    let answer = rpc.ok("server.refreshProviders", refresh("/a")).await;
    let codex = provider(&answer["providers"], "codex");
    assert!(
        ws_schema_validator("ServerProvider").is_valid(codex),
        "{codex}"
    );
    assert_eq!(skills_in(codex, "/a").unwrap(), ["deploy"]);
    assert_eq!(
        codex["workspaceSnapshots"][0]["slashCommands"],
        codex["slashCommands"]
    );
    // What the provider offers outside that folder stays as it was.
    assert_eq!(codex["skills"][0]["name"], "review");
    let other = provider(&answer["providers"], "claudeAgent");
    assert_eq!(skills_in(other, "/a"), None);
    // Everyone who watches the config hears of it.
    let event = watcher.next(stream).await;
    let watched = provider(&event["payload"]["providers"], "codex");
    assert_eq!(skills_in(watched, "/a").unwrap(), ["deploy"]);

    // Another folder has its own, beside the first's.
    let answer = rpc.ok("server.refreshProviders", refresh("/b")).await;
    let codex = provider(&answer["providers"], "codex");
    assert_eq!(skills_in(codex, "/a").unwrap(), ["deploy"]);
    assert_eq!(skills_in(codex, "/b").unwrap(), ["lint"]);

    // A folder read a moment ago is not read again, unless the client insists.
    fake.set_workspace_skills(&[("/a", None, "release")]);
    let answer = rpc.ok("server.refreshProviders", refresh("/a")).await;
    let codex = provider(&answer["providers"], "codex");
    assert_eq!(skills_in(codex, "/a").unwrap(), ["deploy"]);
    assert_eq!(fake.skill_scans(), ["/a", "/b"]);
    let mut fresh = refresh("/a");
    fresh["fresh"] = json!(true);
    let answer = rpc.ok("server.refreshProviders", fresh).await;
    let codex = provider(&answer["providers"], "codex");
    assert_eq!(skills_in(codex, "/a").unwrap(), ["release"]);

    // Insisting for another instance drops this one's answer for that folder only.
    let other = json!({"instanceId": "claudeAgent", "cwd": "/a", "fresh": true});
    let answer = rpc.ok("server.refreshProviders", other).await;
    let codex = provider(&answer["providers"], "codex");
    assert_eq!(skills_in(codex, "/a"), None);
    assert_eq!(skills_in(codex, "/b").unwrap(), ["lint"]);
}

#[tokio::test]
async fn a_changed_codex_home_does_not_keep_the_other_homes_skills() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_drivers(&fake, &["codex"]).await;
    let mut rpc = harness.rpc().await;
    fake.set_workspace_skills(&[("/a", None, "mine"), ("/a", Some("/work-home"), "theirs")]);
    let refresh = json!({"instanceId": "codex", "cwd": "/a"});
    let answer = rpc.ok("server.refreshProviders", refresh.clone()).await;
    let codex = provider(&answer["providers"], "codex");
    assert_eq!(skills_in(codex, "/a").unwrap(), ["mine"]);

    let config = json!({"driver": "codex", "config": {"homePath": "/work-home"}});
    rpc.ok("server.updateSettings", mutation("upsert", "codex", config))
        .await;
    let shown = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(
        skills_in(provider(&shown["providers"], "codex"), "/a"),
        None
    );
    let answer = rpc.ok("server.refreshProviders", refresh).await;
    let codex = provider(&answer["providers"], "codex");
    assert_eq!(skills_in(codex, "/a").unwrap(), ["theirs"]);
}

#[tokio::test]
async fn a_folder_whose_skills_cannot_be_read_leaves_the_provider_as_it_was() {
    let fake = FakeProvider::new();
    let harness = Harness::start_fake_drivers(&fake, &["codex"]).await;
    let mut rpc = harness.rpc().await;
    rpc.ok("server.refreshProviders", json!({})).await;
    fake.set_workspace_skills(&[("/a", None, "deploy")]);
    fake.fail_skill_scans(true);
    let refresh = json!({"instanceId": "codex", "cwd": "/a"});
    let answer = rpc.ok("server.refreshProviders", refresh.clone()).await;
    let codex = provider(&answer["providers"], "codex");
    assert_eq!(codex["status"], "ready");
    assert_eq!(codex["models"][0]["slug"], "fake-model");
    assert_eq!(skills_in(codex, "/a"), None);

    // The next ask tries again.
    fake.fail_skill_scans(false);
    let answer = rpc.ok("server.refreshProviders", refresh).await;
    let codex = provider(&answer["providers"], "codex");
    assert_eq!(skills_in(codex, "/a").unwrap(), ["deploy"]);
}

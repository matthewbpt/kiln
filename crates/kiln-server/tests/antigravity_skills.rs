//! The skills Antigravity offers, as `server.refreshProviders` and the config report them: the
//! real driver, in homes, profiles and workspaces of its own, with no `agy` to run.

#![cfg(unix)]

mod support;

use std::path::Path;
use std::sync::Arc;

use kiln_server::providers::DriverSpec;
use serde_json::{Value, json};
use support::rpc::Rpc;
use support::{Harness, ws_schema_validator};

fn skill(root: &Path, name: &str) {
    let folder = root.join(name);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: From {name}.\n---\n"),
    )
    .unwrap();
}

fn plugin_skill(profile: &Path, plugin: &str, name: &str) {
    let folder = profile.join("config/plugins").join(plugin);
    skill(&folder.join("skills"), name);
    std::fs::write(folder.join("plugin.json"), "{}").unwrap();
}

async fn start() -> (Harness, Rpc) {
    let driver = DriverSpec {
        driver: Arc::new(kiln_providers::antigravity::AntigravityDriver),
        display_name: "Antigravity".into(),
        default_binary: "/nonexistent/agy".into(),
        models: Vec::new(),
        locate: false,
    };
    let home = tempfile::tempdir().unwrap();
    let harness = Harness::start_drivers(home, vec![driver]).await;
    let rpc = harness.rpc().await;
    (harness, rpc)
}

/// Runs the instance with this `HOME` and `GEMINI_HOME`.
async fn configure(rpc: &mut Rpc, home: &Path, profile: &Path) {
    let variable =
        |name: &str, value: &Path| json!({"name": name, "value": value, "sensitive": false});
    let instance = json!({"driver": "antigravity", "enabled": true,
        "environment": [variable("HOME", home), variable("GEMINI_HOME", profile)]});
    let mutation =
        json!({"operation": "upsert", "instanceId": "antigravity", "instance": instance});
    rpc.ok(
        "server.updateSettings",
        json!({"patch": {}, "providerInstanceMutation": mutation}),
    )
    .await;
}

fn antigravity(answer: &Value) -> &Value {
    let providers = answer["providers"].as_array().unwrap();
    let found = providers.iter().find(|p| p["instanceId"] == "antigravity");
    let provider = found.unwrap();
    assert!(
        ws_schema_validator("ServerProvider").is_valid(provider),
        "{provider}"
    );
    provider
}

fn names(skills: &Value) -> Vec<&str> {
    let skills = skills.as_array().unwrap().iter();
    skills.map(|s| s["name"].as_str().unwrap()).collect()
}

fn in_folder<'a>(provider: &'a Value, cwd: &Path) -> &'a Value {
    let snapshots = provider["workspaceSnapshots"].as_array().unwrap();
    let found = snapshots.iter().find(|s| s["cwd"] == cwd.to_str().unwrap());
    &found.unwrap()["skills"]
}

#[tokio::test]
async fn each_workspace_and_profile_has_its_own_skills() {
    let root = tempfile::tempdir().unwrap();
    let dir = |name: &str| root.path().join(name);
    let (home, first, second) = (dir("home"), dir("first"), dir("second"));
    let (work, personal) = (dir("work-profile"), dir("personal-profile"));
    skill(&home.join(".gemini/config/skills"), "mine");
    skill(&first.join(".agents/skills"), "deploy");
    skill(&second.join(".gemini/skills"), "lint");
    plugin_skill(&work, "team", "review");
    plugin_skill(&personal, "own", "journal");

    let (_harness, mut rpc) = start().await;
    configure(&mut rpc, &home, &work).await;

    // Outside any asked folder: what every workspace has.
    let answer = rpc.ok("server.refreshProviders", json!({})).await;
    let provider = antigravity(&answer);
    assert_eq!(names(&provider["skills"]), ["mine", "review"]);
    assert_eq!(provider["skills"][1]["displayName"], "team:review");
    assert_eq!(provider["status"], "ready");

    let refresh = |cwd: &Path| json!({"instanceId": "antigravity", "cwd": cwd});
    let answer = rpc.ok("server.refreshProviders", refresh(&first)).await;
    assert_eq!(
        names(in_folder(antigravity(&answer), &first)),
        ["deploy", "mine", "review"]
    );
    let answer = rpc.ok("server.refreshProviders", refresh(&second)).await;
    let provider = antigravity(&answer);
    assert_eq!(
        names(in_folder(provider, &second)),
        ["lint", "mine", "review"]
    );
    assert_eq!(
        names(in_folder(provider, &first)),
        ["deploy", "mine", "review"]
    );
    let config = rpc.ok("server.getConfig", json!({})).await;
    assert_eq!(
        antigravity(&config)["workspaceSnapshots"],
        provider["workspaceSnapshots"]
    );

    // Another profile: none of the first's plugins remain.
    configure(&mut rpc, &home, &personal).await;
    let answer = rpc.ok("server.refreshProviders", refresh(&first)).await;
    let provider = antigravity(&answer);
    assert_eq!(
        names(in_folder(provider, &first)),
        ["deploy", "journal", "mine"]
    );
    assert_eq!(provider["workspaceSnapshots"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_machine_with_no_skills_is_ready_and_a_failed_scan_offers_no_other_folders() {
    let root = tempfile::tempdir().unwrap();
    let (home, profile) = (root.path().join("home"), root.path().join("profile"));
    let (empty, broken) = (root.path().join("empty"), root.path().join("broken"));
    std::fs::create_dir_all(&broken).unwrap();
    // A file where a folder belongs cannot be scanned.
    std::fs::write(broken.join(".agents"), "").unwrap();

    let (_harness, mut rpc) = start().await;
    configure(&mut rpc, &home, &profile).await;
    let answer = rpc.ok("server.refreshProviders", json!({})).await;
    assert_eq!(antigravity(&answer)["status"], "ready");
    assert_eq!(names(&antigravity(&answer)["skills"]), Vec::<&str>::new());

    let refresh = |cwd: &Path| json!({"instanceId": "antigravity", "cwd": cwd});
    let answer = rpc.ok("server.refreshProviders", refresh(&empty)).await;
    assert_eq!(
        names(in_folder(antigravity(&answer), &empty)),
        Vec::<&str>::new()
    );
    skill(&home.join(".gemini/config/skills"), "mine");
    let answer = rpc.ok("server.refreshProviders", refresh(&broken)).await;
    let provider = antigravity(&answer);
    let snapshots = provider["workspaceSnapshots"].as_array().unwrap();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(provider["status"], "ready");
}

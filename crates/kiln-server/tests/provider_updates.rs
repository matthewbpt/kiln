mod support;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use kiln_protocol::auth::AuthScope;
use kiln_server::App;
use kiln_server::control::{self, Reply, Request, Work};
use kiln_server::providers::ProviderSetup;
use serde_json::{Value, json};
use support::{Harness, options, rpc::Rpc, ws_schema_validator};

fn executable(path: &Path, script: &str) {
    fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

async fn host() -> Harness {
    let home = tempfile::tempdir().unwrap();
    let prefix = home.path().join("global");
    let bin = prefix.join("bin");
    let package = prefix.join("lib/node_modules/@openai/codex");
    let npm = prefix.join("lib/node_modules/npm");
    for dir in [&bin, &package, &npm.join("bin")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        package.join("package.json"),
        r#"{"name":"@openai/codex","bin":{"codex":"cli"}}"#,
    )
    .unwrap();
    fs::write(
        npm.join("package.json"),
        r#"{"name":"npm","bin":{"npm":"bin/npm-cli.js"}}"#,
    )
    .unwrap();
    fs::write(prefix.join("version"), "1.0.0").unwrap();
    executable(
        &package.join("cli"),
        r#"if [ "$1" = --version ]; then cat "$(dirname "$0")/../version"; fi"#,
    );
    executable(&bin.join("node"), r#"exec "$@""#);
    symlink(package.join("cli"), bin.join("codex")).unwrap();
    symlink(npm.join("bin/npm-cli.js"), bin.join("npm")).unwrap();
    executable(
        &npm.join("bin/npm-cli.js"),
        r#"
[ "$2" = -g ] && [ "$3" = --prefix ] || exit 2
prefix=$4
case "$1" in
  outdated)
    if [ "$(cat "$prefix/version")" = 1.0.0 ]; then
      echo '{"@openai/codex":{"current":"1.0.0","wanted":"2.0.0","latest":"2.0.0"}}'
      exit 1
    fi
    echo '{}'
    ;;
  install)
    [ "$5" = --allow-scripts=@openai/codex ] && [ "$6" = @openai/codex@latest ] || exit 3
    echo started >> "$prefix/runs"
    while [ ! -f "$prefix/proceed" ]; do sleep 0.05; done
    echo 2.0.0 > "$prefix/version"
    ;;
  *) exit 2 ;;
esac
"#,
    );
    let manual = home.path().join("manual");
    executable(&manual, "echo 1.0.0");
    fs::write(
        home.path().join("settings.json"),
        json!({"providerInstances": {
            "codex": {"driver": "codex", "config": {"binaryPath": bin.join("codex")}},
            "codex_work": {"driver": "codex", "config": {"binaryPath": bin.join("codex")}},
            "codex_manual": {"driver": "codex", "config": {"binaryPath": manual}}
        }})
        .to_string(),
    )
    .unwrap();
    let mut options = options(home.path());
    options.started_by_app = true;
    let fake = support::fake_provider::FakeProvider::new();
    let mut driver = fake.driver_spec("codex");
    driver.locate = true;
    options.providers = ProviderSetup::Drivers(vec![driver]);
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    }
}

fn provider<'a>(payload: &'a Value, id: &str) -> &'a Value {
    payload["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["instanceId"] == id)
        .unwrap()
}

#[tokio::test]
async fn a_scoped_update_finishes_on_its_own_host_after_disconnect() {
    let local = host().await;
    let linked = host().await;
    let mut local_rpc = local.rpc().await;
    let mut request = linked.rpc().await;
    let mut watcher = linked.rpc().await;
    let stream = watcher.subscribe("subscribeServerConfig", json!({})).await;
    watcher.next(stream).await;
    let initial = request.ok("server.refreshProviders", json!({})).await;
    let codex = provider(&initial, "codex");
    assert_eq!(codex["version"], "1.0.0");
    assert_eq!(codex["versionAdvisory"]["status"], "behind_latest");
    assert_eq!(codex["versionAdvisory"]["latestVersion"], "2.0.0");
    assert_eq!(codex["versionAdvisory"]["canUpdate"], true);
    let command = codex["versionAdvisory"]["updateCommand"].as_str().unwrap();
    assert!(
        command.contains(&format!(
            "'--prefix' '{}'",
            linked
                .home
                .path()
                .join("global")
                .canonicalize()
                .unwrap()
                .display()
        )),
        "{command}"
    );
    assert!(codex["installationId"].is_string());
    assert_eq!(
        codex["installationId"],
        provider(&initial, "codex_work")["installationId"]
    );
    assert_eq!(
        provider(&initial, "codex_manual")["versionAdvisory"]["canUpdate"],
        false
    );

    let input = json!({"provider": "codex", "instanceId": "codex_work"});
    let token = linked
        .exchange(&linked.pair(Some(vec![AuthScope::OrchestrationRead])))
        .await;
    let ticket = linked.ticket(&token).await;
    let mut denied = Rpc::new(linked.connect(&ticket, "").await);
    let error = denied
        .call("server.updateProvider", input.clone())
        .await
        .unwrap_err();
    let denial = &error["cause"][0]["error"];
    assert_eq!(denial["_tag"], "EnvironmentAuthorizationError");
    assert_eq!(denial["requiredScope"], "orchestration:operate");
    assert_eq!(denial["requiredPermission"], "providers:manage");
    let manual = request
        .call(
            "server.updateProvider",
            json!({
                "provider": "codex", "instanceId": "codex_manual"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        manual["cause"][0]["error"],
        json!({
            "_tag": "ServerProviderUpdateError",
            "provider": "codex",
            "reason": "This provider does not support one-click updates."
        })
    );

    for invalid in [
        json!({"provider": "codex!", "instanceId": "codex_work"}),
        json!({"provider": "codex", "instanceId": null}),
        json!({"provider": "codex", "targetVersion": null}),
        json!({"provider": "codex", "targetVersion": "  "}),
    ] {
        let error = request
            .call("server.updateProvider", invalid)
            .await
            .unwrap_err();
        assert!(
            !error.to_string().contains("ServerProviderUpdateError"),
            "{error}"
        );
    }

    request
        .start(
            "server.updateProvider",
            json!({"provider": " codex ", "instanceId": " codex_work "}),
        )
        .await;
    let running = watcher
        .next_matching(stream, |item| {
            item["type"] == "providerStatuses"
                && provider(&item["payload"], "codex")["updateState"]["status"] == "running"
        })
        .await;
    assert_eq!(
        provider(&running["payload"], "codex")["updateState"],
        provider(&running["payload"], "codex_work")["updateState"]
    );
    drop(request);
    let prefix = linked.home.path().join("global");
    fs::write(prefix.join("proceed"), "").unwrap();
    let finished = watcher
        .next_matching(stream, |item| {
            item["type"] == "providerStatuses"
                && provider(&item["payload"], "codex")["updateState"]["status"] == "succeeded"
        })
        .await;
    assert_eq!(
        provider(&finished["payload"], "codex_work")["version"],
        "2.0.0"
    );
    assert_eq!(
        fs::read_to_string(prefix.join("runs")).unwrap(),
        "started\n"
    );
    let mut reconnected = linked.rpc().await;
    let stream = reconnected
        .subscribe("subscribeServerConfig", json!({}))
        .await;
    let snapshot = reconnected.next(stream).await;
    let after = provider(&snapshot["config"], "codex");
    assert_eq!(after["version"], "2.0.0");
    assert_eq!(after["versionAdvisory"]["status"], "current");
    assert_eq!(after["updateState"]["status"], "succeeded");
    assert_eq!(after["installationId"], codex["installationId"]);
    assert!(
        ws_schema_validator("ServerProvider").is_valid(after),
        "{after}"
    );
    let untouched = local_rpc.ok("server.refreshProviders", json!({})).await;
    assert_eq!(provider(&untouched, "codex")["version"], "1.0.0");
    assert!(!local.home.path().join("global/runs").exists());

    fs::write(local.home.path().join("global/proceed"), "").unwrap();
    let updated = local_rpc
        .ok("server.updateProvider", json!({"provider": "codex"}))
        .await;
    assert_eq!(provider(&updated, "codex")["version"], "2.0.0");
}

async fn ask(host: &Harness, request: Request) -> Reply {
    control::request(host.home.path(), &request).await.unwrap()
}

/// Cut off in the middle, npm leaves a CLI that doesn't start.
#[tokio::test]
async fn an_update_keeps_the_server_until_it_is_over_also_without_its_client() {
    let host = host().await;
    let prefix = host.home.path().join("global");
    let mut request = host.rpc().await;
    let mut watcher = host.rpc().await;
    let stream = watcher.subscribe("subscribeServerConfig", json!({})).await;
    request.ok("server.refreshProviders", json!({})).await;
    let input = json!({"provider": "codex"});
    request.start("server.updateProvider", input.clone()).await;
    while !prefix.join("runs").exists() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    drop(request);

    let pid = std::process::id();
    let updating = Work {
        provider_updates: 1,
        ..Work::default()
    };
    // Long enough for the server to see that the client is gone.
    for _ in 0..5 {
        let work = updating.clone();
        assert_eq!(ask(&host, Request::Work).await, Reply::Work(work.clone()));
        let reply = ask(&host, Request::StopIfIdle { pid }).await;
        assert_eq!(reply, Reply::Busy { work });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    fs::write(prefix.join("proceed"), "").unwrap();
    watcher
        .next_matching(stream, |item| {
            item["type"] == "providerStatuses"
                && provider(&item["payload"], "codex")["updateState"]["status"] == "succeeded"
        })
        .await;
    while ask(&host, Request::StopIfIdle { pid }).await != (Reply::Stopping { pid }) {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let refused = watcher.call("server.updateProvider", input).await;
    let refused = refused.unwrap_err();
    let error = &refused["cause"][0]["error"];
    assert_eq!(error["_tag"], "ServerProviderUpdateError", "{refused}");
    let reason = error["reason"].as_str().unwrap();
    assert!(reason.contains("restarting"), "{reason}");
}

/// What the vendors' release channels answer, on loopback.
async fn release_server() -> (String, tokio::task::JoinHandle<()>) {
    use axum::routing::get;
    let app = axum::Router::new()
        .route("/codex", get(|| async { r#"{"tag_name":"rust-v2.0.0"}"# }))
        .route("/claude/latest", get(|| async { "2.0.0\n" }))
        .route("/claude/stable", get(|| async { "1.5.0\n" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, task)
}

/// A server whose instances are `instances`, with `driver`'s CLI looked up for real.
async fn serve(home: tempfile::TempDir, instances: Value, releases: &str) -> Harness {
    fs::write(
        home.path().join("settings.json"),
        json!({ "providerInstances": instances }).to_string(),
    )
    .unwrap();
    let mut options = options(home.path());
    options.provider_releases.codex_url = format!("{releases}/codex");
    options.provider_releases.claude_url = format!("{releases}/claude");
    options.provider_releases.claude_config_dir = home.path().join("claude-config");
    options.provider_releases.claude_managed_dir = home.path().join("claude-managed");
    let fake = support::fake_provider::FakeProvider::new();
    let drivers = ["codex", "claudeAgent"].map(|kind| {
        let mut driver = fake.driver_spec(kind);
        driver.locate = true;
        driver.default_binary = home.path().join("no-such-cli").display().to_string();
        driver
    });
    options.providers = ProviderSetup::Drivers(drivers.to_vec());
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    }
}

fn instance(driver: &str, binary: &Path) -> Value {
    json!({"driver": driver, "config": {"binaryPath": binary}})
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    executable(path, body);
}

fn link(target: &Path, path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(target, path).unwrap();
}

async fn advisory_of(rpc: &mut Rpc, id: &str) -> Value {
    let payload = rpc.ok("server.refreshProviders", json!({})).await;
    provider(&payload, id)["versionAdvisory"].clone()
}

/// Updates `id` as the app does and returns the provider afterwards.
async fn update(rpc: &mut Rpc, driver: &str, id: &str) -> Value {
    let input = json!({"provider": driver, "instanceId": id});
    let payload = rpc.ok("server.updateProvider", input).await;
    provider(&payload, id).clone()
}

#[tokio::test]
async fn a_standalone_codex_updates_itself_in_its_own_codex_home() {
    let (releases, _server) = release_server().await;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let standalone = root.join("codex-home/packages/standalone");
    script(
        &standalone.join("releases/1/bin/codex"),
        &format!(
            r#"case "$1" in
--version) echo 1.0.0 ;;
update)
  echo "$CODEX_HOME" > '{root}/codex-home-seen'
  mkdir -p '{standalone}/releases/2/bin'
  printf '#!/bin/sh\necho 2.0.0\n' > '{standalone}/releases/2/bin/codex'
  chmod 755 '{standalone}/releases/2/bin/codex'
  rm '{standalone}/current'
  ln -s releases/2 '{standalone}/current' ;;
esac"#,
            root = root.display(),
            standalone = standalone.display(),
        ),
    );
    symlink("releases/1", standalone.join("current")).unwrap();
    let launcher = root.join("bin/codex");
    link(&standalone.join("current/bin/codex"), &launcher);
    let host = serve(
        home,
        json!({"codex": instance("codex", &launcher)}),
        &releases,
    )
    .await;
    let mut rpc = host.rpc().await;

    let advisory = advisory_of(&mut rpc, "codex").await;
    assert_eq!(advisory["status"], "behind_latest", "{advisory}");
    assert_eq!(advisory["latestVersion"], "2.0.0");
    assert_eq!(advisory["canUpdate"], true);
    assert_eq!(
        advisory["updateCommand"],
        format!("{} update", launcher.display())
    );
    let after = update(&mut rpc, "codex", "codex").await;
    assert_eq!(after["updateState"]["status"], "succeeded", "{after}");
    assert_eq!(after["version"], "2.0.0");
    assert_eq!(
        fs::read_to_string(root.join("codex-home-seen")).unwrap(),
        format!("{}\n", root.join("codex-home").display())
    );
}

#[tokio::test]
async fn a_native_claude_updates_itself_along_its_release_channel() {
    let (releases, _server) = release_server().await;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let versions = root.join(".local/share/claude/versions");
    let launcher = root.join(".local/bin/claude");
    script(
        &versions.join("1.0.0"),
        &format!(
            r#"case "$1" in
--version) echo '1.0.0 (Claude Code)' ;;
update)
  printf '#!/bin/sh\necho 1.5.0\n' > '{versions}/1.5.0'
  chmod 755 '{versions}/1.5.0'
  rm '{launcher}'
  ln -s '{versions}/1.5.0' '{launcher}' ;;
esac"#,
            versions = versions.display(),
            launcher = launcher.display(),
        ),
    );
    link(&versions.join("1.0.0"), &launcher);
    fs::create_dir_all(root.join("claude-config")).unwrap();
    fs::write(
        root.join("claude-config/settings.json"),
        r#"{"autoUpdatesChannel":"latest"}"#,
    )
    .unwrap();
    // Managed settings win over the user's, and may be written leniently.
    fs::create_dir_all(root.join("claude-managed/managed-settings.d")).unwrap();
    fs::write(
        root.join("claude-managed/managed-settings.d/10-channel.json"),
        "{\n  // pinned by IT\n  \"autoUpdatesChannel\": \"stable\",\n}",
    )
    .unwrap();
    let instances = json!({"claudeAgent": instance("claudeAgent", &launcher)});
    let host = serve(home, instances, &releases).await;
    let mut rpc = host.rpc().await;

    let advisory = advisory_of(&mut rpc, "claudeAgent").await;
    assert_eq!(advisory["latestVersion"], "1.5.0", "{advisory}");
    assert_eq!(
        advisory["updateCommand"],
        format!("{} update", launcher.display())
    );
    let after = update(&mut rpc, "claudeAgent", "claudeAgent").await;
    assert_eq!(after["updateState"]["status"], "succeeded", "{after}");
    assert_eq!(after["version"], "1.5.0");
}

/// A Homebrew prefix with `name` installed as a formula or cask, whose `brew` records what it
/// was told to upgrade.
fn homebrew(prefix: &Path, kind: &str, name: &str, reported_prefix: &Path) -> std::path::PathBuf {
    let keg = prefix.join(kind).join(name);
    script(&keg.join("1.0.0/tool"), "echo 1.0.0");
    let launcher = prefix.join("bin").join(name);
    link(&keg.join("1.0.0/tool"), &launcher);
    script(
        &prefix.join("bin/brew"),
        &format!(
            r#"case "$1" in
--prefix) echo '{reported}' ;;
info) echo '{{"formulae":[{{"versions":{{"stable":"2.0.0"}}}}],"casks":[{{"version":"3.0.0,build"}}]}}' ;;
upgrade)
  shift
  echo "$*" > '{prefix}/upgraded'
  new=2.0.0
  [ "$1" = --cask ] && new=3.0.0
  mkdir -p '{keg}'/$new
  printf '#!/bin/sh\necho %s\n' $new > '{keg}'/$new/tool
  chmod 755 '{keg}'/$new/tool
  rm '{launcher}'
  ln -s '{keg}'/$new/tool '{launcher}' ;;
esac"#,
            reported = reported_prefix.display(),
            prefix = prefix.display(),
            keg = keg.display(),
            launcher = launcher.display(),
        ),
    );
    launcher
}

#[tokio::test]
async fn homebrew_formulae_and_casks_are_upgraded_by_their_own_brew() {
    let (releases, _server) = release_server().await;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let formula_prefix = root.join("formula");
    let formula = homebrew(&formula_prefix, "Cellar", "codex", &formula_prefix);
    let cask_prefix = root.join("cask");
    let cask = homebrew(&cask_prefix, "Caskroom", "claude-code", &cask_prefix);
    let instances = json!({
        "codex": instance("codex", &formula),
        "claudeAgent": instance("claudeAgent", &cask),
    });
    let host = serve(home, instances, &releases).await;
    let mut rpc = host.rpc().await;

    let advisory = advisory_of(&mut rpc, "codex").await;
    assert_eq!(advisory["latestVersion"], "2.0.0", "{advisory}");
    assert_eq!(advisory["updateCommand"], "brew upgrade codex");
    let advisory = advisory_of(&mut rpc, "claudeAgent").await;
    assert_eq!(advisory["latestVersion"], "3.0.0", "{advisory}");
    assert_eq!(advisory["updateCommand"], "brew upgrade --cask claude-code");

    for (driver, version, prefix, upgraded) in [
        ("codex", "2.0.0", formula_prefix, "codex\n"),
        ("claudeAgent", "3.0.0", cask_prefix, "--cask claude-code\n"),
    ] {
        let after = update(&mut rpc, driver, driver).await;
        assert_eq!(after["updateState"]["status"], "succeeded", "{after}");
        assert_eq!(after["version"], version);
        assert_eq!(
            fs::read_to_string(prefix.join("upgraded")).unwrap(),
            upgraded
        );
    }
}

/// A mise data folder holding `claude` 1.0.0 as configured by `configured`, and the `mise` that
/// runs it, also as a shim.
struct Mise {
    bin: std::path::PathBuf,
    latest: std::path::PathBuf,
    versioned: std::path::PathBuf,
    shim: std::path::PathBuf,
}

fn mise(root: &Path, configured: &str, requested: &str, active: bool) -> Mise {
    let tool = root.join("data/mise/installs/claude");
    script(&tool.join("1.0.0/claude"), "echo 1.0.0");
    symlink("1.0.0", tool.join("latest")).unwrap();
    let bin = root.join("tools");
    let listed = format!(
        r#"[{{"install_path":"{tool}/'"$version"'","requested_version":"{requested}","active":{active}}}]"#,
        tool = tool.display(),
    );
    script(
        &bin.join("mise"),
        &format!(
            r#"tool='{tool}'
version=1.0.0
[ -d "$tool/2.0.0" ] && version=2.0.0
[ "${{0##*/}}" = claude ] && exec "$tool/$version/claude" "$@"
case "$*" in
"which claude") echo "$tool/$version/claude" ;;
"ls --json --installed claude") echo '{listed}' ;;
"ls --json --installed") echo '{{"{configured}":{listed}}}' ;;
"latest claude") echo 2.0.0 ;;
"upgrade {configured}")
  mkdir -p "$tool/2.0.0"
  printf '#!/bin/sh\necho 2.0.0\n' > "$tool/2.0.0/claude"
  chmod 755 "$tool/2.0.0/claude"
  rm "$tool/latest"
  ln -s 2.0.0 "$tool/latest" ;;
*) exit 1 ;;
esac"#,
            tool = tool.display(),
        ),
    );
    let shim = root.join("data/mise/shims/claude");
    link(&bin.join("mise"), &shim);
    Mise {
        bin,
        latest: tool.join("latest/claude"),
        versioned: tool.join("1.0.0/claude"),
        shim,
    }
}

fn with_path(mut instance: Value, dir: &Path) -> Value {
    let path = format!("{}:/usr/bin:/bin", dir.display());
    instance["environment"] = json!([{"name": "PATH", "value": path}]);
    instance
}

#[tokio::test]
async fn mise_upgrades_its_tool_run_through_the_latest_link_or_a_shim() {
    let (releases, _server) = release_server().await;
    for (configured, shim) in [("claude", false), ("npm:@anthropic-ai/claude-code", true)] {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let mise = mise(&root, configured, "latest", true);
        let binary = if shim { &mise.shim } else { &mise.latest };
        let instance = with_path(instance("claudeAgent", binary), &mise.bin);
        let host = serve(home, json!({ "claudeAgent": instance }), &releases).await;
        let mut rpc = host.rpc().await;

        let advisory = advisory_of(&mut rpc, "claudeAgent").await;
        assert_eq!(advisory["latestVersion"], "2.0.0", "{advisory}");
        assert_eq!(
            advisory["updateCommand"],
            format!("mise upgrade {configured}")
        );
        let after = update(&mut rpc, "claudeAgent", "claudeAgent").await;
        assert_eq!(after["updateState"]["status"], "succeeded", "{after}");
        assert_eq!(after["version"], "2.0.0");
    }
}

#[tokio::test]
async fn an_installation_without_proven_safe_ownership_is_updated_by_hand() {
    let (releases, _server) = release_server().await;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let mut instances = serde_json::Map::new();
    let mut add = |id: &str, driver: &str, binary: &Path, path: Option<&Path>| {
        let mut entry = instance(driver, binary);
        if let Some(path) = path {
            entry = with_path(entry, path);
        }
        instances.insert(id.into(), entry);
    };

    let pinned = mise(&root.join("pinned"), "claude", "1.0.0", true);
    add("pinned", "claudeAgent", &pinned.latest, Some(&pinned.bin));
    let inactive = mise(&root.join("inactive"), "claude", "latest", false);
    add(
        "inactive",
        "claudeAgent",
        &inactive.latest,
        Some(&inactive.bin),
    );
    // A fixed version's path would keep running what `mise upgrade` replaced.
    let fixed = mise(&root.join("fixed"), "claude", "latest", true);
    add("fixed", "claudeAgent", &fixed.versioned, Some(&fixed.bin));
    // mise wins over the native layout inside it, also when mise itself cannot be found.
    let lost = root.join("mise/installs/claude/latest/.local/share/claude/claude");
    script(&lost, "echo 1.0.0");
    add("lost", "claudeAgent", &lost, None);
    // A plain file where the native launcher's link would be is somebody's wrapper.
    let wrapper = root.join("wrapper/.local/bin/claude");
    script(&wrapper, "echo 1.0.0");
    add("wrapper", "claudeAgent", &wrapper, None);
    let plain = root.join("plain/codex");
    script(&plain, "echo 1.0.0");
    add("plain", "codex", &plain, None);
    let other = root.join("other");
    let foreign = homebrew(&other, "Cellar", "codex", &root);
    add("foreign_keg", "codex", &foreign, None);
    // Bun is asked before Homebrew, and Kiln does not drive it.
    let kegs = root.join("kegs");
    homebrew(&kegs, "Cellar", "codex", &kegs);
    let bun = root.join(".bun/bin/codex");
    link(&kegs.join("Cellar/codex/1.0.0/tool"), &bun);
    add("bun", "codex", &bun, None);
    // MacPorts is asked before the native updater.
    let ports = root.join("ports");
    let ported = ports.join("share/claude/versions/1.0.0");
    script(&ported, "echo 1.0.0");
    script(
        &ports.join("bin/port"),
        "echo \"$2 is provided by: claude-code\"",
    );
    add("macports", "claudeAgent", &ported, None);

    let ids: Vec<String> = instances.keys().cloned().collect();
    let drivers: Vec<Value> = ids
        .iter()
        .map(|id| instances[id]["driver"].clone())
        .collect();
    let host = serve(home, Value::Object(instances), &releases).await;
    let mut rpc = host.rpc().await;
    let payload = rpc.ok("server.refreshProviders", json!({})).await;
    for (id, driver) in ids.iter().zip(drivers) {
        let found = provider(&payload, id);
        let advisory = &found["versionAdvisory"];
        assert_eq!(advisory["canUpdate"], false, "{id}: {advisory}");
        assert_eq!(advisory["updateCommand"], Value::Null, "{id}");
        assert_eq!(found.get("installationId"), None, "{id}");
        let input = json!({"provider": driver, "instanceId": id});
        let refused = rpc.call("server.updateProvider", input).await.unwrap_err();
        assert_eq!(
            refused["cause"][0]["error"]["reason"],
            "This provider does not support one-click updates.",
            "{id}"
        );
    }
    assert!(!other.join("upgraded").exists() && !kegs.join("upgraded").exists());
}

/// npm's proof outranks the native layout and the Homebrew keg the install lies in.
#[tokio::test]
async fn an_npm_global_stays_npms_inside_a_keg_or_a_native_looking_folder() {
    let (releases, _server) = release_server().await;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let mut instances = serde_json::Map::new();
    for (id, prefix) in [
        ("keg", "brew/Cellar/node/24.0.0"),
        ("native_looking", ".local/share/claude"),
    ] {
        let prefix = root.join(prefix);
        let package = prefix.join("lib/node_modules/@anthropic-ai/claude-code");
        let npm = prefix.join("lib/node_modules/npm");
        script(&package.join("cli"), "echo 1.0.0");
        fs::write(
            package.join("package.json"),
            r#"{"name":"@anthropic-ai/claude-code","bin":{"claude":"cli"}}"#,
        )
        .unwrap();
        script(&npm.join("bin/cli"), "");
        fs::write(
            npm.join("package.json"),
            r#"{"name":"npm","bin":{"npm":"bin/cli"}}"#,
        )
        .unwrap();
        script(
            &prefix.join("bin/node"),
            r#"echo '{"@anthropic-ai/claude-code":{"latest":"2.0.0"}}'; exit 1"#,
        );
        link(&npm.join("bin/cli"), &prefix.join("bin/npm"));
        link(&package.join("cli"), &prefix.join("bin/claude"));
        instances.insert(
            id.into(),
            instance("claudeAgent", &prefix.join("bin/claude")),
        );
    }
    let host = serve(home, Value::Object(instances), &releases).await;
    let mut rpc = host.rpc().await;
    for id in ["keg", "native_looking"] {
        let advisory = advisory_of(&mut rpc, id).await;
        let command = advisory["updateCommand"].as_str().unwrap_or_default();
        assert!(
            command.contains("'install' '-g' '--prefix'"),
            "{id}: {advisory}"
        );
        assert_eq!(advisory["latestVersion"], "2.0.0");
    }
}

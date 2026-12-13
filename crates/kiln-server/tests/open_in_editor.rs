#![cfg(unix)]
mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use kiln_protocol::auth::AuthScope;
use kiln_server::editor::{EditorHost, EditorPlatform};
use serde_json::json;
use support::Harness;

fn script(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!("#!/bin/sh\n[ \"${{KILN_EDITOR_FIXTURE_CHECK:-}}\" != 1 ] || exit 0\n{body}\n"),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // macOS may spend seconds assessing a newly created executable under build load.
    // Assess the fixture before measuring an editor probe's timeout or recording a launch.
    if cfg!(target_os = "macos") {
        assert!(
            std::process::Command::new(path)
                .env_clear()
                .env("KILN_EDITOR_FIXTURE_CHECK", "1")
                .status()
                .unwrap()
                .success(),
            "fixture should be executable: {}",
            path.display()
        );
    }
}

async fn start(home: tempfile::TempDir, host: EditorHost) -> Harness {
    start_with(home, host, |_| {}).await
}

async fn start_with(
    home: tempfile::TempDir,
    host: EditorHost,
    configure: impl FnOnce(&mut kiln_server::ServerOptions),
) -> Harness {
    let mut options = support::options(home.path());
    options.editor_host = Some(host);
    configure(&mut options);
    let app = kiln_server::App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    Harness {
        home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    }
}

#[tokio::test]
async fn opens_a_folder_in_a_new_window_and_requires_operate_scope() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let bin = root.join("bin");
    let log = root.join("editor.log");
    script(
        &bin.join("code"),
        "printf '%s\\n' \"$@\" \"set=${ELECTRON_RUN_AS_NODE+x}\" > \"$LOG\"",
    );
    let folder = root.join("folder #1");
    std::fs::create_dir(&folder).unwrap();
    let host = EditorHost::new(
        EditorPlatform::Linux,
        [
            ("PATH", bin.as_os_str()),
            ("LOG", log.as_os_str()),
            ("ELECTRON_RUN_AS_NODE", "1".as_ref()),
        ],
        root.to_owned(),
        Vec::new(),
    );
    let harness = start(home, host).await;
    let payload = json!({"cwd": folder, "editor": "vscode"});
    let code = harness.pair(Some(vec![AuthScope::OrchestrationRead]));
    let ticket = harness.ticket(&harness.exchange(&code).await).await;
    let mut read_only = support::Rpc::new(harness.connect(&ticket, "").await);
    let failure = read_only
        .call("shell.openInEditor", payload.clone())
        .await
        .unwrap_err();
    assert_eq!(
        failure["cause"][0]["error"]["_tag"],
        "EnvironmentAuthorizationError"
    );
    assert!(!log.exists());
    let mut rpc = harness.rpc().await;
    assert_eq!(rpc.ok("shell.openInEditor", payload).await, json!(null));
    let expected = format!("--new-window\n{}\nset=\n", folder.display());
    wait_for_argv(&log, &expected).await;
}

#[tokio::test]
async fn publishes_mac_bundles_and_ssh_routes_after_the_first_snapshot() {
    use kiln_server::editor::SshHost;
    use kiln_server::peer::TailscaleStatus;
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let apps = root.join("Applications");
    script(
        &apps.join("Visual Studio Code 1.2.app/Contents/Resources/app/bin/code"),
        "exit 0",
    );
    script(
        &apps.join("Visual Studio Code - Insiders.app/Contents/Resources/app/bin/code-insiders"),
        "exit 0",
    );
    script(&apps.join("Zed.app/Contents/MacOS/cli"), "exit 0");
    let host = EditorHost::new(
        EditorPlatform::Mac,
        [("PATH", "")],
        root.to_owned(),
        Vec::new(),
    );
    let (release, wait) = std::sync::mpsc::channel();
    let wait = std::sync::Mutex::new(wait);
    let harness = start_with(home, host, |options| {
        options.ssh_host = Some(SshHost::new(
            "sol.example".into(),
            Some("matt".into()),
            |ip| ip.is_ipv6() && ip.is_loopback(),
            || false,
        ));
        options.tailscale_status = Some(TailscaleStatus(Arc::new(move || {
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3))
                .ok()?;
            Some(
                json!({"BackendState":"Running","Self":{"DNSName":"sol.tail1234.ts.net."}})
                    .to_string(),
            )
        })));
    })
    .await;
    let mut rpc = harness.rpc().await;
    let stream = rpc
        .subscribe("subscribeServerConfig", json!({"discoveryDeltas": true}))
        .await;
    let first = tokio::time::timeout(Duration::from_secs(1), rpc.next(stream))
        .await
        .unwrap();
    assert_eq!(first["type"], "snapshot");
    assert!(first["config"]["remoteOpenTargets"].is_null());
    let editors = if first["config"]["availableEditors"] == json!([]) {
        rpc.next_matching(stream, |event| {
            event["config"]["availableEditors"] != json!([])
        })
        .await
    } else {
        first
    };
    assert_eq!(
        editors["config"]["availableEditors"],
        json!(["vscode", "vscode-insiders", "zed"])
    );
    release.send(()).unwrap();
    let routes = rpc
        .next_matching(stream, |event| {
            !event["config"]["remoteOpenTargets"].is_null()
        })
        .await;
    assert_eq!(routes["type"], "snapshot");
    assert_eq!(
        routes["config"]["remoteOpenTargets"],
        json!([
            {"kind":"tailscale","host":"sol.tail1234.ts.net","username":"matt"},
            {"kind":"mdns","host":"sol.local","username":"matt"}
        ])
    );
}

#[tokio::test]
async fn launches_positioned_files_and_preserves_exact_paths() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let bin = root.join(".local/bin");
    let log = root.join("argv");
    let path_bin = root.join("path");
    let fake_zfs = root.join("zfs");
    script(&fake_zfs.join("zed"), "printf 'OpenZFS event daemon\\n'");
    script(
        &path_bin.join("zed"),
        "if [ \"$1\" = --version ]; then printf 'Zed 1.0\\n'; else printf '%s\\n' zed \"$@\" > \"$LOG\"; fi",
    );
    script(
        &bin.join("zeditor"),
        "printf '%s\\n' zeditor \"$@\" > \"$LOG\"",
    );
    script(
        &bin.join("code"),
        "printf '%s\\n' code \"$@\" \"$DISPLAY\" \"$WAYLAND_DISPLAY\" \"$XAUTHORITY\" \"${APPIMAGE-unset}\" \"${APPDIR-unset}\" > \"$LOG\"",
    );
    script(
        &path_bin.join("busctl"),
        r#"printf '%s' '{"data":["DISPLAY=:42","WAYLAND_DISPLAY=wayland-7","XAUTHORITY=/tmp/a b","IGNORED=ignored"]}'"#,
    );
    let diagnostics = root.join("source file.rs");
    let colon = root.join("source:5.rs:99");
    let collision = root.join("source file.rs:3:7");
    std::fs::write(&diagnostics, "").unwrap();
    std::fs::write(&colon, "").unwrap();
    std::fs::write(collision, "").unwrap();
    let path = std::env::join_paths([fake_zfs, path_bin]).unwrap();
    let host = EditorHost::new(
        EditorPlatform::Linux,
        [
            ("PATH", path.as_os_str()),
            ("LOG", log.as_os_str()),
            ("APPIMAGE", "/tmp/kiln.AppImage".as_ref()),
            ("APPDIR", "/tmp/.mount_kiln".as_ref()),
        ],
        root.to_owned(),
        Vec::new(),
    );
    let harness = start(home, host).await;
    let mut rpc = harness.rpc().await;
    let stream = rpc.subscribe("subscribeServerConfig", json!({})).await;
    rpc.next_matching(stream, |event| {
        event["config"]["availableEditors"] == json!(["vscode", "zed"])
    })
    .await;

    let diagnostic = diagnostics.to_str().unwrap();
    let colon = colon.to_str().unwrap();
    let code_env = ":42\nwayland-7\n/tmp/a b\nunset\nunset\n";
    for (input, expected) in [
        (
            json!({"cwd": "~/source file.rs", "editor":"vscode", "position":{"line":2,"column":3}, "projectRoot":" /tmp/work ", "reveal":false}),
            format!("code\n--goto\n{diagnostic}:2:3\n{code_env}"),
        ),
        (
            json!({"cwd": format!("{diagnostic}:7:9"), "editor":"vscode"}),
            format!("code\n--goto\n{diagnostic}:7:9\n{code_env}"),
        ),
        (
            json!({"cwd": colon, "editor":"vscode", "position":{"line":2}}),
            format!("code\n{colon}\n{code_env}"),
        ),
        (
            json!({"cwd": colon, "editor":"vscode", "position":{}}),
            format!("code\n{colon}\n{code_env}"),
        ),
        (
            json!({"cwd": diagnostic, "editor":"zed", "position":{"line":3,"column":7}}),
            format!("zeditor\n{diagnostic}\n"),
        ),
    ] {
        rpc.ok("shell.openInEditor", input).await;
        wait_for_argv(&log, &expected).await;
    }
    // With no zeditor, try the next PATH hit after rejecting OpenZFS.
    std::fs::remove_file(bin.join("zeditor")).unwrap();
    rpc.ok(
        "shell.openInEditor",
        json!({"cwd": diagnostic, "editor":"zed", "position":{"line":4}}),
    )
    .await;
    wait_for_argv(&log, &format!("zed\n{diagnostic}:4\n")).await;
}

async fn wait_for_argv(log: &Path, expected: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while std::fs::read_to_string(log).ok().as_deref() != Some(expected) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected {expected:?}; was {:?}",
            std::fs::read_to_string(log)
        )
    });
    std::fs::remove_file(log).unwrap();
}

#[tokio::test]
async fn returns_t3_launcher_errors_and_payload_defects() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    script(&bin.join("code"), "exit 0");
    let host = EditorHost::new(
        EditorPlatform::Linux,
        [("PATH", bin.as_os_str())],
        home.path().to_owned(),
        Vec::new(),
    );
    let harness = start(home, host).await;
    let mut rpc = harness.rpc().await;
    for (editor, cwd, error) in [
        (
            "vscode-insiders",
            "/tmp/work",
            json!({
                "_tag":"ExternalLauncherCommandNotFoundError", "editor":"vscode-insiders", "command":"code-insiders"
            }),
        ),
        (
            "aqua",
            "/tmp/work",
            json!({
                "_tag":"ExternalLauncherUnsupportedEditorError", "editor":"aqua"
            }),
        ),
        // Captured from an isolated T3 CLI over WebSocket.
        (
            "vscode",
            "/tmp\0work",
            json!({
                "_tag":"ExternalLauncherEditorSpawnError", "command":"code", "args":["/tmp\0work"],
                "cause":{"name":"PlatformError","message":"ChildProcess.spawn: Argument 1 contains a NUL character"},
                "editor":"vscode", "target":"/tmp\0work"
            }),
        ),
    ] {
        let exit = rpc
            .call("shell.openInEditor", json!({"cwd":cwd,"editor":editor}))
            .await
            .unwrap_err();
        assert_eq!(
            exit,
            json!({"_tag":"Failure","cause":[{"_tag":"Fail","error":error}]})
        );
    }
    for payload in [
        json!({"editor":"not-an-editor","cwd":"/tmp/work"}),
        json!({"editor":"vscode","cwd":""}),
        json!({"editor":"vscode","cwd":"/tmp/work","position":{"line":0}}),
        json!({"editor":"vscode","cwd":"/tmp/work","position":{"column":1.5}}),
        json!({"editor":"vscode","cwd":"/tmp/work","projectRoot":"  "}),
    ] {
        let exit = rpc.call("shell.openInEditor", payload).await.unwrap_err();
        assert_eq!(exit["cause"][0]["_tag"], "Die");
    }
}

#[tokio::test]
async fn advertises_tailscale_only_if_it_can_carry_ssh() {
    use kiln_server::editor::SshHost;
    use kiln_server::peer::TailscaleStatus;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    let tailnet_address = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 10));
    for (running, listening, tailscale_ssh, expected) in [
        (true, true, false, true),
        (true, false, true, true),
        (true, false, false, false),
        (false, true, true, false),
    ] {
        let home = tempfile::tempdir().unwrap();
        let host = EditorHost::new(
            EditorPlatform::Linux,
            [("PATH", "")],
            home.path().to_owned(),
            Vec::new(),
        );
        let harness = start_with(home, host, |options| {
            options.ssh_host = Some(SshHost::new(
                "sol".into(), None,
                move |ip| listening && ip == tailnet_address,
                move || tailscale_ssh,
            ));
            options.tailscale_status = Some(TailscaleStatus(Arc::new(move || Some(json!({
                "BackendState": if running { "Running" } else { "Stopped" },
                "Self": {"DNSName": "sol.tail1234.ts.net.", "TailscaleIPs": [tailnet_address.to_string()]},
            }).to_string()))));
        }).await;
        let mut rpc = harness.rpc().await;
        let stream = rpc.subscribe("subscribeServerConfig", json!({})).await;
        if expected {
            let frame = rpc
                .next_matching(stream, |event| {
                    event["config"]["remoteOpenTargets"].is_array()
                })
                .await;
            assert_eq!(
                frame["config"]["remoteOpenTargets"],
                json!([{"kind":"tailscale","host":"sol.tail1234.ts.net"}])
            );
        } else {
            let events = rpc.collect(stream, Duration::from_millis(200)).await;
            assert!(!events.is_empty());
            assert!(
                events
                    .iter()
                    .all(|event| event["config"]["remoteOpenTargets"].is_null())
            );
        }
    }
}

#[tokio::test]
async fn serves_cached_routes_then_clears_a_route_removed_after_the_ttl() {
    use kiln_server::editor::SshHost;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let home = tempfile::tempdir().unwrap();
    let host = EditorHost::new(
        EditorPlatform::Linux,
        [("PATH", "")],
        home.path().to_owned(),
        Vec::new(),
    );
    let listening = Arc::new(AtomicBool::new(true));
    let harness = start_with(home, host, |options| {
        let listening = listening.clone();
        options.ssh_host = Some(SshHost::new(
            "sol.example".into(),
            None,
            move |ip| ip.is_loopback() && listening.load(Ordering::Relaxed),
            || false,
        ));
    })
    .await;
    let mut rpc = harness.rpc().await;
    let config = rpc.subscribe("subscribeServerConfig", json!({})).await;
    let route = json!([{"kind":"mdns","host":"sol.local"}]);
    let first = rpc
        .next_matching(config, |event| {
            event["config"]["remoteOpenTargets"].is_array()
        })
        .await;
    assert_eq!(first["config"]["remoteOpenTargets"], route);

    listening.store(false, Ordering::Relaxed);
    let mut other = harness.rpc().await;
    let cached = other.subscribe("subscribeServerConfig", json!({})).await;
    assert_eq!(
        other.next(cached).await["config"]["remoteOpenTargets"],
        route
    );

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    let refresh = other.subscribe("subscribeServerConfig", json!({})).await;
    assert_eq!(
        other.next(refresh).await["config"]["remoteOpenTargets"],
        route
    );
    let cleared = rpc
        .next_matching(config, |event| {
            event["config"]["remoteOpenTargets"] == json!([])
        })
        .await;
    assert_eq!(cleared["type"], "snapshot");
}

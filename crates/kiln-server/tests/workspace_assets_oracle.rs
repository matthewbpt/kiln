//! Captures the `workspace-file` asset frames of a REAL T3 server (ignored by default; needs
//! `~/.t3/bin/t3`).
//!
//! `cargo test -p kiln-server --test workspace_assets_oracle -- --ignored --nocapture`

mod support;

use serde_json::{Value, json};
use support::oracle::{Oracle, t3_cli};

const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, b'I', b'D', b'A', b'T',
    0x78, 0x9c, 0x63, 0xf8, 0xff, 0xff, 0x3f, 0, 5, 0xfe, 2, 0xfe, 0xa7, 0x35, 0x81, 0x84, 0, 0, 0,
    0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];
const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"4\" height=\"4\"/>";

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_workspace_asset_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let base = format!("http://127.0.0.1:{}", oracle.port);
    let http = reqwest::Client::new();
    let show = |label: &str, value: &Value| println!("{label}: {value}");
    let mut rpc = oracle.rpc().await;

    let repo = tempfile::tempdir().unwrap();
    // The workspace is a folder of its own, so the file outside it stays inside the temp dir.
    let root = repo.path().canonicalize().unwrap().join("project");
    std::fs::create_dir_all(root.join("img dir")).unwrap();
    std::fs::write(root.join("pixel.png"), PNG).unwrap();
    std::fs::write(root.join("img dir/Mixed Case.PNG"), PNG).unwrap();
    std::fs::write(root.join("logo.svg"), SVG).unwrap();
    std::fs::write(root.join("notes.txt"), "hi").unwrap();
    std::fs::write(root.join("data.bin"), [0u8, 1, 2]).unwrap();
    std::fs::write(root.join("fake.png"), "not really a png").unwrap();
    std::fs::write(root.parent().unwrap().join("outside.png"), PNG).unwrap();
    std::os::unix::fs::symlink(
        root.parent().unwrap().join("outside.png"),
        root.join("link.png"),
    )
    .unwrap();

    rpc.ok(
        "projects.mutate",
        json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
               "title": "Demo", "workspaceRoot": root.display().to_string()}),
    )
    .await;
    rpc.ok(
        "orchestration.dispatchCommand",
        json!({"type": "thread.create", "createdBy": "user", "creationSource": "mobile",
               "commandId": "t", "threadId": "thread-1", "projectId": "project-1", "title": "T",
               "modelSelection": {"instanceId": "claudeAgent", "model": "haiku"},
               "runtimeMode": "full-access", "interactionMode": "default",
               "branch": null, "worktreePath": null}),
    )
    .await;

    for (label, thread, path) in [
        ("png", "thread-1", "pixel.png"),
        ("mixed-case-in-dir", "thread-1", "img dir/Mixed Case.PNG"),
        ("svg", "thread-1", "logo.svg"),
        ("fake-png", "thread-1", "fake.png"),
        ("txt", "thread-1", "notes.txt"),
        ("bin", "thread-1", "data.bin"),
        ("missing", "thread-1", "nope.png"),
        ("dotdot", "thread-1", "../outside.png"),
        (
            "absolute-inside",
            "thread-1",
            &format!("{}/pixel.png", root.display()),
        ),
        ("absolute-outside", "thread-1", "/etc/hosts"),
        ("symlink-out", "thread-1", "link.png"),
        ("directory", "thread-1", "img dir"),
        ("unknown-thread", "thread-nope", "pixel.png"),
    ] {
        let result = rpc
            .call(
                "assets.createUrl",
                json!({"resource": {"_tag": "workspace-file", "threadId": thread, "path": path}}),
            )
            .await;
        show(&format!("createUrl({label})"), &json!(result));
        if let Ok(url) = result {
            let relative = url["relativeUrl"].as_str().unwrap();
            let fetched = http.get(format!("{base}{relative}")).send().await.unwrap();
            show("  GET status", &json!(fetched.status().as_u16()));
            show("  GET headers", &json!(format!("{:?}", fetched.headers())));
            show("  GET len", &json!(fetched.bytes().await.unwrap().len()));
            if label == "png" {
                let wrong = relative.rsplit_once('/').unwrap().0.to_owned() + "/other.png";
                let r = http.get(format!("{base}{wrong}")).send().await.unwrap();
                show("  GET wrong name", &json!(r.status().as_u16()));
            }
        }
    }
}

//! `assets.createUrl` for `workspace-file` resources and the signed `GET /api/assets/…` that
//! serves them, checked against frames captured from a real T3 server
//! (`tests/workspace_assets_oracle.rs`; see `fa800c2:docs/reference/attachments.md` §5).

mod support;

use serde_json::{Value, json};
use support::fake_provider::FakeProvider;
use support::{Harness, Rpc};

const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, b'I', b'D', b'A', b'T',
    0x78, 0x9c, 0x63, 0xf8, 0xff, 0xff, 0x3f, 0, 5, 0xfe, 2, 0xfe, 0xa7, 0x35, 0x81, 0x84, 0, 0, 0,
    0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];
const SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"4\" height=\"4\"/>";

/// A server with a project (a folder holding some files, beside an `outside.png` it must not
/// serve) and an empty thread in it. The last value keeps the folders alive.
async fn setup() -> (Harness, Rpc, std::path::PathBuf, tempfile::TempDir) {
    let harness = Harness::start_fake(&FakeProvider::new()).await;
    let mut rpc = harness.rpc().await;
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap().join("project");
    std::fs::create_dir_all(root.join("img dir")).unwrap();
    std::fs::write(root.join("pixel.png"), PNG).unwrap();
    std::fs::write(root.join("img dir/Mixed Case.PNG"), PNG).unwrap();
    std::fs::write(root.join("logo.svg"), SVG).unwrap();
    std::fs::write(root.join("notes.txt"), "hi").unwrap();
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
               "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
               "runtimeMode": "full-access", "interactionMode": "default",
               "branch": null, "worktreePath": null}),
    )
    .await;
    (harness, rpc, root, base)
}

async fn create_url(rpc: &mut Rpc, thread: &str, path: &str) -> Result<Value, Value> {
    rpc.call(
        "assets.createUrl",
        json!({"resource": {"_tag": "workspace-file", "threadId": thread, "path": path}}),
    )
    .await
}

fn error_of(exit: &Value) -> &Value {
    &exit["cause"][0]["error"]
}

#[tokio::test]
async fn a_workspace_image_is_served_through_a_signed_url() {
    let (harness, mut rpc, _, _base) = setup().await;
    let asset = create_url(&mut rpc, "thread-1", "pixel.png").await.unwrap();
    assert_eq!(asset["imageDimensions"], json!({"width": 1, "height": 1}));
    assert!(asset.get("fileRevision").is_none() && asset.get("sourcePath").is_none());
    assert!(asset["expiresAt"].as_u64().unwrap() > 0);
    let relative = asset["relativeUrl"].as_str().unwrap();
    assert!(relative.starts_with("/api/assets/"), "{relative}");
    assert!(relative.ends_with("/pixel.png"), "{relative}");

    let fetched = harness
        .http
        .get(harness.url(relative))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(fetched.headers()["content-type"], "image/png");
    assert_eq!(fetched.headers()["x-content-type-options"], "nosniff");
    assert_eq!(fetched.headers()["cache-control"], "private, max-age=3600");
    assert_eq!(fetched.bytes().await.unwrap().as_ref(), PNG);

    // The name in the URL must be the file's own.
    let (token_part, _) = relative.rsplit_once('/').unwrap();
    let renamed = harness
        .http
        .get(harness.url(&format!("{token_part}/other.png")))
        .send()
        .await
        .unwrap();
    assert_eq!(renamed.status(), 404);
}

#[tokio::test]
async fn extensions_match_in_any_case_and_names_are_percent_encoded() {
    let (harness, mut rpc, _, _base) = setup().await;
    let asset = create_url(&mut rpc, "thread-1", "img dir/Mixed Case.PNG")
        .await
        .unwrap();
    let relative = asset["relativeUrl"].as_str().unwrap();
    assert!(relative.ends_with("/Mixed%20Case.PNG"), "{relative}");
    let fetched = harness
        .http
        .get(harness.url(relative))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(fetched.headers()["content-type"], "image/png");
}

#[tokio::test]
async fn an_svg_is_served_sandboxed_and_has_no_dimensions() {
    let (harness, mut rpc, _, _base) = setup().await;
    let asset = create_url(&mut rpc, "thread-1", "logo.svg").await.unwrap();
    assert!(asset.get("imageDimensions").is_none());
    let fetched = harness
        .http
        .get(harness.url(asset["relativeUrl"].as_str().unwrap()))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.headers()["content-type"], "image/svg+xml");
    assert_eq!(
        fetched.headers()["content-security-policy"],
        "default-src 'none'; style-src 'unsafe-inline'; sandbox"
    );
    assert_eq!(fetched.text().await.unwrap(), SVG);
}

#[tokio::test]
async fn an_absolute_path_inside_the_workspace_is_the_same_file() {
    let (_harness, mut rpc, root, _base) = setup().await;
    let absolute = format!("{}/pixel.png", root.display());
    let asset = create_url(&mut rpc, "thread-1", &absolute).await.unwrap();
    assert!(
        asset["relativeUrl"]
            .as_str()
            .unwrap()
            .ends_with("/pixel.png")
    );
}

#[tokio::test]
async fn refusals_carry_the_error_tags_of_a_real_t3_server() {
    let (_harness, mut rpc, _, _base) = setup().await;
    for (path, tag) in [
        ("notes.txt", "AssetPreviewTypeValidationError"),
        ("img dir", "AssetPreviewTypeValidationError"),
        ("nope.png", "AssetWorkspaceAssetNotFoundError"),
        ("link.png", "AssetWorkspaceAssetNotFoundError"),
        ("../outside.png", "AssetWorkspacePathValidationError"),
        ("/etc/hosts", "AssetWorkspacePathValidationError"),
    ] {
        let exit = create_url(&mut rpc, "thread-1", path).await.unwrap_err();
        let error = error_of(&exit);
        assert_eq!(error["_tag"], tag, "{path}: {exit}");
        assert_eq!(
            error["resource"],
            json!({"_tag": "workspace-file", "threadId": "thread-1", "path": path})
        );
    }
    let outside = create_url(&mut rpc, "thread-1", "../outside.png")
        .await
        .unwrap_err();
    assert_eq!(
        error_of(&outside)["cause"],
        json!({"name": "WorkspacePathOutsideRootError",
               "message": "Workspace file path must be relative to the project root: ../outside.png"})
    );
}

#[tokio::test]
async fn an_unknown_thread_cannot_resolve_a_workspace() {
    let (_harness, mut rpc, _, _base) = setup().await;
    let exit = create_url(&mut rpc, "thread-nope", "pixel.png")
        .await
        .unwrap_err();
    let error = error_of(&exit);
    assert_eq!(error["_tag"], "AssetWorkspaceContextResolutionError");
    assert_eq!(
        error["cause"],
        json!({"name": "OrchestratorProjectionError",
               "message": "Failed to load orchestration projection for thread thread-nope.",
               "cause": {"name": "ProjectionStoreThreadNotFoundError",
                         "message": "No orchestration projection exists for thread thread-nope."}})
    );
}

#[tokio::test]
async fn a_file_swapped_for_a_link_out_of_the_workspace_is_no_longer_served() {
    let (harness, mut rpc, root, _base) = setup().await;
    std::fs::write(root.join("swap.png"), PNG).unwrap();
    let asset = create_url(&mut rpc, "thread-1", "swap.png").await.unwrap();
    let relative = asset["relativeUrl"].as_str().unwrap();
    std::fs::remove_file(root.join("swap.png")).unwrap();
    std::os::unix::fs::symlink(
        root.parent().unwrap().join("outside.png"),
        root.join("swap.png"),
    )
    .unwrap();
    let fetched = harness
        .http
        .get(harness.url(relative))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 404);
}

#[tokio::test]
async fn refusals_equal_the_frames_captured_from_a_real_t3_server() {
    let (_harness, mut rpc, _, _base) = setup().await;
    let fixture = support::fixture("ws/oracle/workspace-assets.json");
    for name in ["txt", "missing", "dotdot", "unknownThread"] {
        let case = &fixture[name];
        let resource = &case["payload"]["resource"];
        let exit = create_url(
            &mut rpc,
            resource["threadId"].as_str().unwrap(),
            resource["path"].as_str().unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!(exit, case["exit"], "{name}");
    }
}

async fn media_url(rpc: &mut Rpc, thread: &str, path: &str) -> Result<Value, Value> {
    rpc.call(
        "assets.createUrl",
        json!({"resource": {"_tag": "media-file", "threadId": thread, "path": path}}),
    )
    .await
}

/// `media-file` is how T3 shows an image a message names (`![](/abs/path.png)`): any image
/// file of the machine by absolute path (an agent's screenshot in a scratch folder), or a
/// path relative to the thread's workspace (`AssetAccess.ts`, `finalizeAbsoluteMediaFileAsset`).
#[tokio::test]
async fn a_media_file_is_any_image_the_message_names_by_path() {
    let (harness, mut rpc, root, _base) = setup().await;
    let outside = root.parent().unwrap().join("outside.png");
    let asset = media_url(&mut rpc, "thread-1", &outside.display().to_string())
        .await
        .unwrap();
    assert_eq!(asset["imageDimensions"], json!({"width": 1, "height": 1}));
    let relative = asset["relativeUrl"].as_str().unwrap();
    assert!(relative.ends_with("/outside.png"), "{relative}");
    let fetched = harness
        .http
        .get(harness.url(relative))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(fetched.headers()["content-type"], "image/png");
    assert_eq!(fetched.bytes().await.unwrap().as_ref(), PNG);

    // Relative to the workspace.
    let asset = media_url(&mut rpc, "thread-1", "img dir/Mixed Case.PNG")
        .await
        .unwrap();
    let fetched = harness
        .http
        .get(harness.url(asset["relativeUrl"].as_str().unwrap()))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 200);

    // Only images, and only files that exist.
    let text = media_url(
        &mut rpc,
        "thread-1",
        &root.join("notes.txt").display().to_string(),
    )
    .await
    .unwrap_err();
    assert_eq!(error_of(&text)["_tag"], "AssetPreviewTypeValidationError");
    let missing = media_url(&mut rpc, "thread-1", "/nowhere/gone.png")
        .await
        .unwrap_err();
    assert_eq!(
        error_of(&missing)["_tag"],
        "AssetWorkspaceAssetNotFoundError"
    );
    assert_eq!(error_of(&missing)["checkedPath"], "/nowhere/gone.png");
    let unknown = media_url(&mut rpc, "nope", "/x.png").await.unwrap_err();
    assert_eq!(
        error_of(&unknown)["_tag"],
        "AssetWorkspaceContextResolutionError"
    );
}

/// A file replaced after its URL was issued is not served under the old URL.
#[tokio::test]
async fn a_media_url_stops_serving_a_replaced_file() {
    let (harness, mut rpc, root, _base) = setup().await;
    let asset = media_url(&mut rpc, "thread-1", "pixel.png").await.unwrap();
    // Renamed over it, so both files exist at once: a deleted file's inode may be reused.
    std::fs::write(root.join("new.png"), PNG).unwrap();
    std::fs::rename(root.join("new.png"), root.join("pixel.png")).unwrap();
    let fetched = harness
        .http
        .get(harness.url(asset["relativeUrl"].as_str().unwrap()))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 404);
}

//! Attachment uploads and asset URLs, checked against frames captured from a real T3 server
//! (`tests/attachments_oracle.rs`; see `fa800c2:docs/reference/attachments.md`).

mod support;

use serde_json::{Value, json};
use support::Harness;

pub const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, b'I', b'D', b'A', b'T',
    0x78, 0x9c, 0x63, 0xf8, 0xff, 0xff, 0x3f, 0, 5, 0xfe, 2, 0xfe, 0xa7, 0x35, 0x81, 0x84, 0, 0, 0,
    0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];

fn failure_error(exit: &Value) -> &Value {
    &exit["cause"][0]["error"]
}

#[tokio::test]
async fn an_uploaded_image_can_be_fetched_through_a_signed_asset_url() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;

    let minted = rpc
        .ok(
            "attachments.createUploadUrl",
            json!({"type": "image", "name": "pixel.png", "mimeType": "image/png", "sizeBytes": PNG.len()}),
        )
        .await;
    let id = minted["attachmentId"].as_str().unwrap();
    assert!(id.starts_with("pending-"), "{id}");
    assert_eq!(
        id.len(),
        "pending-".len() + 36,
        "an image id has no extension: {id}"
    );
    let relative = minted["relativeUrl"].as_str().unwrap();
    assert!(
        relative.starts_with("/api/attachments/upload/"),
        "{relative}"
    );
    assert!(minted["expiresAt"].as_u64().unwrap() > 0);

    let uploaded = harness
        .http
        .post(harness.url(relative))
        .header("content-type", "image/png")
        .body(PNG.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(uploaded.status(), 204);

    let asset = rpc
        .ok(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment", "attachmentId": id, "disposition": "inline"}}),
        )
        .await;
    assert_eq!(asset["imageDimensions"], json!({"width": 1, "height": 1}));
    let relative = asset["relativeUrl"].as_str().unwrap();
    assert!(relative.starts_with("/api/assets/"), "{relative}");
    assert!(relative.ends_with(&format!("/{id}.png")), "{relative}");
    let fetched = harness
        .http
        .get(harness.url(relative))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(fetched.headers()["content-type"], "image/png");
    assert_eq!(fetched.headers()["x-content-type-options"], "nosniff");
    assert_eq!(fetched.bytes().await.unwrap().as_ref(), PNG);
}

#[tokio::test]
async fn a_file_id_carries_its_extension_and_the_body_must_match_the_declared_size() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let minted = rpc
        .ok(
            "attachments.createUploadUrl",
            json!({"type": "file", "name": "notes.txt", "mimeType": "text/plain", "sizeBytes": 5}),
        )
        .await;
    let id = minted["attachmentId"].as_str().unwrap();
    assert!(id.ends_with("-txt"), "{id}");
    let url = harness.url(minted["relativeUrl"].as_str().unwrap());

    let short = harness.http.post(&url).body("hi").send().await.unwrap();
    assert_eq!(short.status(), 400);
    assert_eq!(
        short.text().await.unwrap(),
        "Content-Length must match the upload size."
    );

    let ok = harness.http.post(&url).body("hello").send().await.unwrap();
    assert_eq!(ok.status(), 204);
    let stored = harness
        .home
        .path()
        .join("attachments")
        .join(format!("{id}.txt"));
    assert_eq!(std::fs::read_to_string(stored).unwrap(), "hello");
}

#[tokio::test]
async fn an_upload_to_a_forged_or_unknown_token_is_not_found() {
    let harness = Harness::start().await;
    let forged = harness
        .http
        .post(harness.url("/api/attachments/upload/eyJ2ZXJzaW9uIjoxfQ.AAAA"))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 404);
}

#[tokio::test]
async fn upload_requests_outside_the_contract_limits_are_defects() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let wrong_type = rpc
        .call(
            "attachments.createUploadUrl",
            json!({"type": "image", "name": "x.bmp", "mimeType": "image/bmp", "sizeBytes": 10}),
        )
        .await
        .unwrap_err();
    assert_eq!(wrong_type["cause"][0]["_tag"], "Die");
    let too_big = rpc
        .call(
            "attachments.createUploadUrl",
            json!({"type": "image", "name": "x.png", "mimeType": "image/png", "sizeBytes": 20_000_000}),
        )
        .await
        .unwrap_err();
    assert_eq!(too_big["cause"][0]["_tag"], "Die");
    let file_too_big = rpc
        .call(
            "attachments.createUploadUrl",
            json!({"type": "file", "name": "x.bin", "mimeType": "application/octet-stream", "sizeBytes": 60_000_000}),
        )
        .await
        .unwrap_err();
    assert_eq!(file_too_big["cause"][0]["_tag"], "Die");
}

#[tokio::test]
async fn deleting_a_pending_upload_removes_it_and_a_missing_one_has_a_typed_error() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let minted = rpc
        .ok(
            "attachments.createUploadUrl",
            json!({"type": "image", "name": "pixel.png", "mimeType": "image/png", "sizeBytes": PNG.len()}),
        )
        .await;
    let id = minted["attachmentId"].as_str().unwrap().to_owned();
    harness
        .http
        .post(harness.url(minted["relativeUrl"].as_str().unwrap()))
        .body(PNG.to_vec())
        .send()
        .await
        .unwrap();

    assert_eq!(
        rpc.ok("attachments.delete", json!({"attachmentId": id}))
            .await,
        Value::Null
    );
    let gone = rpc
        .call(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment", "attachmentId": id}}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        failure_error(&gone),
        &json!({"_tag": "AssetAttachmentNotFoundError",
            "resource": {"_tag": "attachment", "attachmentId": id}})
    );
}

/// Exits captured from a real T3 server (`fixtures/ws/oracle/attachments.json`): the typed error
/// and the null result match exactly; a rejected input is a defect on both (its text differs).
#[tokio::test]
async fn failures_and_results_match_a_real_t3_server() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    for (name, case) in support::fixture("ws/oracle/attachments.json")
        .as_object()
        .unwrap()
    {
        let actual = match rpc
            .call(case["method"].as_str().unwrap(), case["payload"].clone())
            .await
        {
            Ok(value) => json!({"_tag": "Success", "value": value}),
            Err(exit) => exit,
        };
        let expected = &case["exit"];
        if expected["cause"][0]["_tag"] == "Die" {
            assert_eq!(actual["_tag"], "Failure", "{name}");
            assert_eq!(actual["cause"][0]["_tag"], "Die", "{name}");
        } else {
            assert_eq!(&actual, expected, "{name}");
        }
    }
}

#[tokio::test]
async fn the_environment_descriptor_advertises_attachment_uploads() {
    let harness = Harness::start().await;
    let descriptor: Value = harness
        .http
        .get(harness.url("/.well-known/t3/environment"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(descriptor["capabilities"]["attachmentUploads"], true);
    assert_eq!(
        descriptor["capabilities"]["fileAttachments"],
        json!({"maxUploadBytes": 52_428_800})
    );
}

mod delivery {
    use super::*;
    use kiln_providers::events::TurnStatus;
    use support::fake_provider::*;
    use support::init_repo;

    async fn upload(
        harness: &Harness,
        rpc: &mut support::rpc::Rpc,
        kind: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Value {
        let minted = rpc
            .ok(
                "attachments.createUploadUrl",
                json!({"type": kind, "name": name, "mimeType": mime, "sizeBytes": bytes.len()}),
            )
            .await;
        let status = harness
            .http
            .post(harness.url(minted["relativeUrl"].as_str().unwrap()))
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 204);
        json!({"type": kind, "id": minted["attachmentId"], "name": name,
            "mimeType": mime, "sizeBytes": bytes.len()})
    }

    async fn project(rpc: &mut support::rpc::Rpc, root: &std::path::Path) {
        rpc.ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
                   "title": "Demo", "workspaceRoot": root.display().to_string()}),
        )
        .await;
    }

    fn finish(ctx: &TurnCtx) -> Vec<Step> {
        vec![turn_running(ctx), terminal(ctx, TurnStatus::Completed)]
    }

    #[tokio::test]
    async fn a_sent_attachment_is_claimed_by_its_thread_and_handed_to_the_provider() {
        let fake = FakeProvider::new();
        let harness = Harness::start_fake(&fake).await;
        let repo = init_repo();
        let mut rpc = harness.rpc().await;
        project(&mut rpc, repo.path()).await;
        let image = upload(&harness, &mut rpc, "image", "pixel.png", "image/png", PNG).await;
        let notes = upload(
            &harness,
            &mut rpc,
            "file",
            "notes.txt",
            "text/plain",
            b"hello",
        )
        .await;
        fake.script(finish);

        let launched = rpc
            .ok(
                "orchestration.launchThread",
                json!({
                    "commandId": "cmd-launch", "projectId": "project-1", "title": "New thread",
                    "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                    "runtimeMode": "full-access", "interactionMode": "default",
                    "workspaceStrategy": {"type": "root"},
                    "initialMessage": {"text": "look at these", "attachments": [image, notes]},
                }),
            )
            .await;
        let thread = launched["threadId"].as_str().unwrap();
        let sent = launched["projection"]["messages"][0]["attachments"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(sent.len(), 2);
        for (claimed, original) in sent.iter().zip([&image, &notes]) {
            let id = claimed["id"].as_str().unwrap();
            assert!(
                id.starts_with(&thread.to_lowercase().replace(
                    |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
                    "-"
                )),
                "{id}"
            );
            assert_ne!(claimed["id"], original["id"]);
            assert_eq!(claimed["name"], original["name"]);
            assert_eq!(claimed["sizeBytes"], original["sizeBytes"]);
        }

        let turn = loop {
            if let Some(turn) = fake.turns().into_iter().next() {
                break turn;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert_eq!(turn.attachments.len(), 2);
        let (first, second) = (&turn.attachments[0], &turn.attachments[1]);
        assert_eq!(
            (
                first.kind.as_str(),
                first.name.as_str(),
                first.mime_type.as_str()
            ),
            ("image", "pixel.png", "image/png")
        );
        assert_eq!(std::fs::read(&first.path).unwrap(), PNG);
        assert!(
            first
                .path
                .starts_with(harness.home.path().join("attachments"))
        );
        assert_eq!(std::fs::read(&second.path).unwrap(), b"hello");
        assert_eq!(second.kind, "file");
    }

    #[tokio::test]
    async fn an_unknown_or_mismatched_attachment_rejects_the_message_without_a_thread_file() {
        let fake = FakeProvider::new();
        let harness = Harness::start_fake(&fake).await;
        let repo = init_repo();
        let mut rpc = harness.rpc().await;
        project(&mut rpc, repo.path()).await;
        let mut image = upload(&harness, &mut rpc, "image", "pixel.png", "image/png", PNG).await;
        image["sizeBytes"] = json!(PNG.len() + 1);
        let refused = rpc
            .call(
                "orchestration.launchThread",
                json!({
                    "commandId": "cmd-launch", "projectId": "project-1", "title": "New thread",
                    "modelSelection": {"instanceId": "claudeAgent", "model": "fake-model"},
                    "runtimeMode": "full-access", "interactionMode": "default",
                    "workspaceStrategy": {"type": "root"},
                    "initialMessage": {"text": "hi", "attachments": [image]},
                }),
            )
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("stored size does not match"),
            "{refused}"
        );
        assert!(fake.turns().is_empty());
    }
}

/// The same server pipeline with the real Claude adapter over a replayed CLI transcript, so the
/// frame Claude's stdin receives can be inspected.
mod claude {
    use super::*;
    use kiln_providers::claude::replay::canned_initialize_response;
    use kiln_providers::claude::{ClaudeAdapter, ClaudeAdapterConfig};
    use kiln_providers::models::ProviderModel;
    use kiln_providers::provider::{ProviderAdapter, ProviderInstance};
    use kiln_providers::replay::{ReplayScript, ReplayStep};
    use std::path::PathBuf;
    use std::sync::Arc;
    use support::init_repo;

    struct ReplayInstance(Arc<ClaudeAdapter>);

    #[async_trait::async_trait]
    impl ProviderInstance for ReplayInstance {
        fn id(&self) -> &str {
            "claudeAgent"
        }
        fn adapter(&self) -> Arc<dyn ProviderAdapter> {
            self.0.clone()
        }
        async fn list_models(
            &self,
            _: PathBuf,
        ) -> kiln_providers::error::Result<Vec<ProviderModel>> {
            Ok(Vec::new())
        }
    }

    /// `simple.ndjson` with any launch accepted and any prompt content accepted (the test then
    /// reads the content the adapter wrote).
    fn script() -> ReplayScript {
        let path = format!(
            "{}/../kiln-providers/tests/fixtures/claude/simple.ndjson",
            env!("CARGO_MANIFEST_DIR")
        );
        let mut steps = vec![ReplayStep::Launch {
            label: "launch".into(),
            check: Box::new(|_| Ok(())),
        }];
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let entry: Value = serde_json::from_str(line).unwrap();
            match entry["type"].as_str().unwrap() {
                "expect_outbound" if entry["label"] == "prompt.offer:1" => {
                    let mut frame = entry["frame"]["message"].clone();
                    frame["message"]["content"] = json!("<any>");
                    frame["uuid"] = json!("<optional>");
                    steps.push(ReplayStep::Expect {
                        label: "prompt".into(),
                        frame,
                        reply: None,
                    });
                }
                "emit_inbound" => steps.push(ReplayStep::Emit {
                    label: "emit".into(),
                    frame: entry["frame"].clone(),
                    after_ms: 0,
                }),
                "runtime_exit" => steps.push(ReplayStep::Exit),
                _ => {}
            }
        }
        ReplayScript::new(
            steps,
            Box::new(|frame| {
                (frame["type"] == "control_request" && frame["request"]["subtype"] == "initialize")
                    .then(|| {
                        json!({"type": "control_response", "response": {
                        "subtype": "success", "request_id": frame["request_id"],
                        "response": canned_initialize_response()}})
                    })
            }),
        )
    }

    #[tokio::test]
    async fn an_image_sent_from_a_client_reaches_claude_as_a_base64_image_block() {
        use base64::Engine as _;
        let script = script();
        let home = tempfile::tempdir().unwrap();
        let mut options = support::options(home.path());
        options.providers = kiln_server::providers::ProviderSetup::Explicit(vec![
            kiln_server::providers::ProviderInstanceSpec {
                instance_id: "claudeAgent".into(),
                driver: "claudeAgent".into(),
                display_name: "Claude (replay)".into(),
                instance: Arc::new(ReplayInstance(Arc::new(ClaudeAdapter::new(
                    ClaudeAdapterConfig::default(),
                    Arc::new(script.clone()),
                )))),
                models: Vec::new(),
                version: None,
            },
        ]);
        let app = kiln_server::App::open(options).unwrap();
        let registry = app.default_registry();
        let server = app.serve(registry).await.unwrap();
        let harness = Harness {
            home,
            base: format!("http://{}", server.local_addr()),
            server,
            http: reqwest::Client::new(),
        };
        let repo = init_repo();
        let mut rpc = harness.rpc().await;
        rpc.ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "cmd-project", "projectId": "project-1",
                   "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
        )
        .await;
        let minted = rpc
            .ok(
                "attachments.createUploadUrl",
                json!({"type": "image", "name": "pixel.png", "mimeType": "image/png", "sizeBytes": PNG.len()}),
            )
            .await;
        harness
            .http
            .post(harness.url(minted["relativeUrl"].as_str().unwrap()))
            .body(PNG.to_vec())
            .send()
            .await
            .unwrap();

        rpc.ok(
            "orchestration.launchThread",
            json!({
                "commandId": "cmd-launch", "projectId": "project-1", "title": "New thread",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-4-6"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"text": "what is in this image?", "attachments": [{
                    "type": "image", "id": minted["attachmentId"], "name": "pixel.png",
                    "mimeType": "image/png", "sizeBytes": PNG.len()}]},
            }),
        )
        .await;
        script.finished().await.unwrap();

        let frames = script.outbound_frames();
        let prompt = frames
            .iter()
            .find(|f| f["type"] == "user")
            .expect("the prompt was written");
        let content = prompt["message"]["content"].as_array().unwrap();
        assert_eq!(
            content[0],
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png",
                "data": base64::engine::general_purpose::STANDARD.encode(PNG)}})
        );
        assert_eq!(content[1]["type"], "text");
        let text = content[1]["text"].as_str().unwrap();
        assert!(
            text.starts_with(
                "what is in this image?\n\n[Attached image \"pixel.png\" is saved at: "
            ),
            "{text}"
        );
        let saved = text
            .split("is saved at: ")
            .nth(1)
            .unwrap()
            .trim_end_matches(']');
        assert_eq!(
            std::fs::read(saved).unwrap(),
            PNG,
            "the path names the claimed copy"
        );
        assert!(saved.contains("/attachments/"), "{saved}");
        harness.stop().await;
    }
}

/// A page `html_render` published is served as T3's `HtmlRenderFrame` asks for it: inline,
/// as UTF-8 HTML, sandboxed so its scripts run in an opaque origin. Asked without `inline`,
/// it downloads.
#[tokio::test]
async fn a_published_html_page_is_served_sandboxed_inline() {
    let harness = Harness::start().await;
    let mut rpc = harness.rpc().await;
    let store = kiln_server::attachments::AttachmentStore::new(
        harness.home.path().join("attachments"),
        Vec::new(),
    );
    let page = "<!doctype html><p>Revenue · Q3</p>";
    let id = store
        .save_thread_file("Thread ABC/1", "html", page.as_bytes())
        .unwrap();
    assert!(
        id.starts_with("thread-abc-1-") && id.ends_with("-html"),
        "{id}"
    );
    assert!(
        harness
            .home
            .path()
            .join(format!("attachments/{id}.html"))
            .is_file()
    );

    let asset = rpc
        .ok(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment", "attachmentId": id,
                "fileName": "Revenue.html", "mimeType": "text/html", "disposition": "inline"}}),
        )
        .await;
    let relative = asset["relativeUrl"].as_str().unwrap();
    assert!(relative.ends_with("/Revenue.html"), "{relative}");
    assert!(asset.get("imageDimensions").is_none());
    let fetched = harness
        .http
        .get(harness.url(relative))
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), 200);
    assert_eq!(
        fetched.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    assert_eq!(
        fetched.headers()["content-security-policy"],
        "sandbox allow-scripts allow-forms allow-popups allow-downloads"
    );
    assert!(fetched.headers().get("content-disposition").is_none());
    assert_eq!(fetched.text().await.unwrap(), page);

    let download = rpc
        .ok(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment", "attachmentId": id, "mimeType": "text/html"}}),
        )
        .await;
    let fetched = harness
        .http
        .get(harness.url(download["relativeUrl"].as_str().unwrap()))
        .send()
        .await
        .unwrap();
    assert!(
        fetched.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment")
    );
    assert_ne!(
        fetched.headers()["content-type"],
        "text/html; charset=utf-8"
    );
}

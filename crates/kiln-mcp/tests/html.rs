//! `html_preview` and `html_render` over real HTTP, with a fake browser and page store.

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kiln_html::{
    Capture, CaptureRequest, ConsoleLevel, ConsoleMessage, HtmlRender, PageStore, RenderError,
    Renderer,
};
use kiln_protocol::orchestration::RuntimeMode;
use serde_json::{Value, json};
use support::*;

struct FakeRenderer;

#[async_trait]
impl Renderer for FakeRenderer {
    async fn capture(&self, request: CaptureRequest) -> Result<Capture, RenderError> {
        Ok(Capture {
            png: vec![0x89, b'P', b'N', b'G'],
            content_height: 316,
            captured_height: 316,
            console_messages: vec![ConsoleMessage {
                level: ConsoleLevel::Log,
                text: format!("width {}", request.width),
            }],
        })
    }

    async fn measure(
        &self,
        _html: &str,
        widths: &[u32],
        _fragment: &str,
    ) -> Result<Vec<(u32, u32)>, RenderError> {
        Ok(widths.iter().map(|w| (*w, 240)).collect())
    }
}

#[derive(Default)]
struct Store(Mutex<Vec<(String, String)>>);

impl PageStore for Store {
    fn save(&self, thread_id: &str, html: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .push((thread_id.to_owned(), html.to_owned()));
        Some(format!(
            "{thread_id}-0457b914-3208-48de-86a6-71531af65cd9-html"
        ))
    }
}

async fn harness() -> (Harness, Arc<Store>) {
    let store = Arc::new(Store::default());
    let html = Arc::new(HtmlRender::new(Arc::new(FakeRenderer), store.clone()));
    (Harness::start_with(|s| s.with_html(html)).await, store)
}

fn failure_text(body: &Value) -> Value {
    serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// Ours are T3's tool definitions as its server advertises them (`t3_html_tools.json`).
#[test]
fn the_definitions_are_t3s() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/t3_html_tools.json")).unwrap();
    let ours: Vec<Value> = serde_json::from_str(include_str!("../src/definitions.json")).unwrap();
    for tool in fixture["tools"].as_array().unwrap() {
        let mine = ours.iter().find(|t| t["name"] == tool["name"]).unwrap();
        assert_eq!(mine, tool);
        // Key order too, since `preserve_order` keeps it.
        assert_eq!(mine.to_string(), tool.to_string());
    }
}

#[tokio::test]
async fn a_preview_answers_with_details_and_the_screenshot_as_an_image() {
    let (h, _) = harness().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "html_preview",
            json!({"html": "<p>Chart</p>", "width": 390, "appearance": "light"}),
        )
        .await;
    let details = json!({
        "width": 390, "contentHeight": 316, "capturedHeight": 316,
        "consoleMessages": [{"level": "log", "text": "width 390"}],
        "screenshot": {"mimeType": "image/png", "width": 390, "height": 316},
    });
    assert_eq!(
        body["result"],
        json!({
            "content": [
                {"type": "text", "text": details.to_string()},
                {"type": "image", "data": "iVBORw==", "mimeType": "image/png"},
            ],
            "structuredContent": details,
            "isError": false,
        })
    );
}

#[tokio::test]
async fn a_preview_failure_names_its_operation_as_t3s_image_tools_do() {
    let (h, _) = harness().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "html_preview",
            json!({"html": "<div style='min-height:100vh'>"}),
        )
        .await;
    let message = "The page uses a viewport height unit (100vh). The frame grows to fit the page, so a size that follows the viewport makes it grow again and again. Let content set the height, or use fixed pixel heights.";
    assert_eq!(
        body["result"],
        json!({
            "content": [{"type": "text", "text": message}],
            "structuredContent": {"error": {
                "_tag": "OrchestratorMcpFailure", "operation": "preview",
                "failureCount": 1, "message": message,
            }},
            "isError": true,
        })
    );
}

#[tokio::test]
async fn html_render_publishes_to_the_callers_thread() {
    let (h, store) = harness().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "html_render",
            json!({"html": "<p>Revenue</p>", "title": "Revenue", "height": 9000}),
        )
        .await;
    let result = json!({
        "htmlRender": {
            "attachmentId": "thr-1-0457b914-3208-48de-86a6-71531af65cd9-html",
            "title": "Revenue",
            "height": 2000,
            "heights": [[320, 240], [375, 240], [430, 240], [520, 240], [640, 240],
                        [728, 240], [860, 240], [1000, 240], [1144, 240]],
        },
        "message": "Shown to the reader above your reply. Don't mention or describe the page; reply with only what it doesn't already say.",
    });
    assert_eq!(body["result"]["structuredContent"], result);
    assert_eq!(body["result"]["isError"], false);
    assert_eq!(body["result"]["content"][0]["text"], result.to_string());
    // What a T3 client reads from the stored tool item, as the provider keeps the result.
    let reference = kiln_html::reference::from_tool_output(
        Some("mcp__t3-code__html_render"),
        Some(&body["result"]["content"]),
    )
    .unwrap();
    assert_eq!(reference.title, "Revenue");
    let saved = store.0.lock().unwrap();
    assert_eq!(saved[0].0, "thr-1");
    assert!(saved[0].1.contains("<p>Revenue</p>"));
}

#[tokio::test]
async fn a_page_comes_from_exactly_one_of_html_or_a_path_full_access_threads_may_pass() {
    let (h, store) = harness().await;
    let full = h.token();
    let session = h.initialize(&full).await;
    let both = h
        .call(
            &full,
            &session,
            "html_render",
            json!({"html": "<p>x</p>", "path": "/tmp/x.html", "title": "x", "height": 100}),
        )
        .await;
    assert_eq!(
        failure_text(&both),
        json!({"_tag": "OrchestratorMcpFailure", "code": "invalid_request",
               "message": "Pass exactly one of html or path."})
    );
    let neither = h
        .call(
            &full,
            &session,
            "html_render",
            json!({"title": "x", "height": 100}),
        )
        .await;
    assert_eq!(failure_text(&neither)["code"], "invalid_request");

    let supervised = h
        .tokens
        .issue(grant("thr-1", "proj-1", RuntimeMode::AutoAcceptEdits))
        .token;
    let session = h.initialize(&supervised).await;
    let denied = h
        .call(
            &supervised,
            &session,
            "html_render",
            json!({"path": "/etc/hosts.html", "title": "x", "height": 100}),
        )
        .await;
    assert_eq!(
        failure_text(&denied),
        json!({"_tag": "OrchestratorMcpFailure", "code": "capability_denied",
               "message": "Pass html instead of path: only full-access threads may pass a path."})
    );
    // A supervised thread may still show HTML it passes inline.
    let inline = h
        .call(
            &supervised,
            &session,
            "html_render",
            json!({"html": "<p>x</p>", "title": "x", "height": 100}),
        )
        .await;
    assert_eq!(inline["result"]["isError"], false);
    assert_eq!(store.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn missing_images_and_unreadable_files_are_invalid_requests() {
    let (h, _) = harness().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let missing = h
        .call(
            &token,
            &session,
            "html_render",
            json!({"html": "<img src='/nope/a.png'>", "title": "x", "height": 100}),
        )
        .await;
    assert_eq!(failure_text(&missing)["code"], "invalid_request");
    let file = h
        .call(
            &token,
            &session,
            "html_render",
            json!({"path": "/nope/page.html", "title": "x", "height": 100}),
        )
        .await;
    assert_eq!(
        failure_text(&file)["message"],
        "/nope/page.html is not a readable HTML document. Pass an absolute path to a regular .html file that starts with <!doctype html> or <html>, or pass html instead."
    );
    // The schema bounds the title and the inline page.
    let long = h
        .call(
            &token,
            &session,
            "html_render",
            json!({"html": "<p>x</p>", "title": "t".repeat(201), "height": 100}),
        )
        .await;
    assert_eq!(long["error"]["code"], -32602, "{long}");
}

#[tokio::test]
async fn without_an_html_engine_the_tools_fail_as_unsupported() {
    let h = Harness::start().await;
    let token = h.token();
    let session = h.initialize(&token).await;
    let body = h
        .call(
            &token,
            &session,
            "html_render",
            json!({"html": "<p>x</p>", "title": "x", "height": 100}),
        )
        .await;
    assert_eq!(
        failure_text(&body),
        json!({"_tag": "OrchestratorMcpFailure", "code": "orchestration_error",
               "message": "HTML pages are not supported by this server."})
    );
}

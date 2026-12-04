//! `html_preview` and `html_render` (`apps/server/src/mcp/toolkits/html/handlers.ts`): the
//! caller's input checked and handed to [`HtmlRender`], the answer shaped as T3's.

use base64::Engine as _;
use kiln_html::{Appearance, HtmlError, HtmlRender, PageSource};
use kiln_protocol::orchestration::RuntimeMode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::ToolResult;
use crate::caller::CallerContext;
use crate::error::{FailureCode, McpFailure};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HtmlPreviewInput {
    pub path: Option<String>,
    pub html: Option<String>,
    pub width: Option<i64>,
    pub appearance: Option<Appearance>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HtmlRenderInput {
    pub path: Option<String>,
    pub html: Option<String>,
    pub title: String,
    pub height: i64,
}

/// What `html_render` tells the agent beside the reference.
pub const RENDERED_MESSAGE: &str = "Shown to the reader above your reply. Don't mention or describe the page; reply with only what it doesn't already say.";

fn unsupported() -> McpFailure {
    McpFailure::orchestration_error("HTML pages are not supported by this server.")
}

fn to_failure(error: HtmlError) -> McpFailure {
    let code = if error.is_invalid_page() {
        FailureCode::InvalidRequest
    } else {
        FailureCode::OrchestrationError
    };
    McpFailure::new(code, error.to_string())
}

/// The server reads a path for the caller, so only a thread that reads files without asking
/// may pass one; a supervised thread passes the HTML its provider already let it read.
fn page_source(
    caller: &CallerContext,
    html: Option<String>,
    path: Option<String>,
) -> Result<PageSource, McpFailure> {
    match (html, path) {
        (Some(html), None) => Ok(PageSource::Html(html)),
        (None, Some(path)) => {
            if caller.limits.runtime_mode != RuntimeMode::FullAccess {
                return Err(McpFailure::capability_denied(
                    "Pass html instead of path: only full-access threads may pass a path.",
                ));
            }
            Ok(PageSource::Path(path))
        }
        _ => Err(McpFailure::invalid_request(
            "Pass exactly one of html or path.",
        )),
    }
}

/// `html_preview`: the result as `encodedResult`, the PNG still inside `screenshot.data`;
/// [`image_tool_result`] moves it into an image block.
pub async fn preview(
    html: Option<&HtmlRender>,
    caller: &CallerContext,
    input: HtmlPreviewInput,
) -> ToolResult {
    let html = html.ok_or_else(unsupported)?;
    let source = page_source(caller, input.html, input.path)?;
    let preview = html
        .preview(source, input.width, input.appearance)
        .await
        .map_err(to_failure)?;
    let mut result = json!({
        "width": preview.width,
        "contentHeight": preview.content_height,
        "capturedHeight": preview.captured_height,
        "consoleMessages": preview.console_messages,
    });
    if let Some(missing) = preview.missing_images {
        result["missingImages"] = json!(missing);
    }
    result["screenshot"] = json!({
        "mimeType": "image/png",
        "data": base64::engine::general_purpose::STANDARD.encode(&preview.png),
        "width": preview.width,
        "height": preview.captured_height,
    });
    Ok(result)
}

/// `html_render`: the page published to the caller's thread.
pub async fn render(
    html: Option<&HtmlRender>,
    caller: &CallerContext,
    input: HtmlRenderInput,
) -> ToolResult {
    let html = html.ok_or_else(unsupported)?;
    let thread = caller.thread.as_ref().ok_or_else(|| {
        McpFailure::new(
            FailureCode::ThreadCredentialRequired,
            "html_render needs a thread scope.",
        )
    })?;
    let source = page_source(caller, input.html, input.path)?;
    let reference = html
        .publish(
            thread.thread_id.as_str(),
            source,
            &input.title,
            input.height,
        )
        .await
        .map_err(to_failure)?;
    Ok(json!({"htmlRender": reference, "message": RENDERED_MESSAGE}))
}

/// T3's `registerImageTool` result: the details as `structuredContent` and JSON text, and the
/// screenshot as an image block the model sees. A failure names its tag and operation.
pub fn image_tool_result(result: ToolResult, operation: &str) -> Value {
    match result {
        Ok(mut value) => {
            let data = value["screenshot"]
                .as_object_mut()
                .and_then(|s| s.shift_remove("data"))
                .unwrap_or_default();
            let mime_type = value["screenshot"]["mimeType"].clone();
            json!({
                "content": [
                    {"type": "text", "text": value.to_string()},
                    {"type": "image", "data": data, "mimeType": mime_type},
                ],
                "structuredContent": value,
                "isError": false,
            })
        }
        Err(failure) => json!({
            "content": [{"type": "text", "text": failure.message}],
            "structuredContent": {"error": {
                "_tag": "OrchestratorMcpFailure",
                "operation": operation,
                "failureCount": 1,
                "message": failure.message,
            }},
            "isError": true,
        }),
    }
}

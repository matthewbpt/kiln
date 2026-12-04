//! What a thread keeps of a page `html_render` showed: T3's `HtmlRenderReference`
//! (`packages/shared/src/htmlRender.ts`) and the rules every client reads it by.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const HTML_RENDER_TOOL_NAME: &str = "html_render";
pub const HTML_RENDER_MIN_HEIGHT: u32 = 80;
pub const HTML_RENDER_MAX_HEIGHT: u32 = 2000;
/// A client fits the frame to the live page up to this height.
pub const HTML_RENDER_MAX_FIT_HEIGHT: u32 = 20_000;
pub const HTML_RENDER_MAX_TITLE_LENGTH: usize = 200;
/// The widths a published page is measured at, for clients of every size.
pub const HTML_RENDER_MEASURE_WIDTHS: [u32; 9] = [320, 375, 430, 520, 640, 728, 860, 1000, 1144];
/// The reply column on desktop.
pub const HTML_RENDER_COLUMN_WIDTH: u32 = 728;
const MAX_MEASURED_HEIGHTS: usize = 24;

/// The page a thread shows: an `-html` attachment, its title, the agent's frame height and the
/// heights measured at [`HTML_RENDER_MEASURE_WIDTHS`] (`[width, height]` pairs, by width).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HtmlRenderReference {
    pub attachment_id: String,
    pub title: String,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heights: Option<Vec<(u32, u32)>>,
}

/// `clampHtmlRenderHeight`.
pub fn clamp_height(height: f64) -> u32 {
    let rounded = js_round(height);
    rounded.clamp(HTML_RENDER_MIN_HEIGHT as f64, HTML_RENDER_MAX_HEIGHT as f64) as u32
}

/// JavaScript's `Math.round`: halves round up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// A title as T3 keeps it: trimmed, at most 200 characters, `HTML` when empty.
pub fn normalize_title(title: &str) -> String {
    let title = utf16_prefix(title.trim(), HTML_RENDER_MAX_TITLE_LENGTH);
    if title.is_empty() {
        "HTML".into()
    } else {
        title.to_owned()
    }
}

/// The longest prefix of `text` at most `units` UTF-16 code units long, never ending on half a
/// character (`String.prototype.slice` would split a surrogate pair; a Rust string cannot).
fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, c) in text.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &text[..index];
        }
    }
    text
}

/// `readHtmlRenderReference`: a reference from untrusted JSON, normalized, or `None`.
pub fn read_reference(value: &Value) -> Option<HtmlRenderReference> {
    let object = value.as_object()?;
    let attachment_id = object.get("attachmentId")?.as_str()?;
    if attachment_id.is_empty() || attachment_id.encode_utf16().count() > 256 {
        return None;
    }
    let title = object.get("title")?.as_str()?;
    let height = object.get("height")?.as_f64()?;
    if !height.is_finite() {
        return None;
    }
    Some(HtmlRenderReference {
        attachment_id: attachment_id.to_owned(),
        title: normalize_title(title),
        height: clamp_height(height),
        heights: object.get("heights").and_then(read_heights),
    })
}

fn read_heights(value: &Value) -> Option<Vec<(u32, u32)>> {
    let entries = value.as_array()?;
    if entries.is_empty() || entries.len() > MAX_MEASURED_HEIGHTS {
        return None;
    }
    let mut heights = Vec::with_capacity(entries.len());
    for entry in entries {
        let pair = entry.as_array().filter(|p| p.len() == 2)?;
        let width = pair[0].as_f64().filter(|w| w.fract() == 0.0)?;
        let height = pair[1].as_f64().filter(|h| h.is_finite())?;
        if !(1.0..=10_000.0).contains(&width) {
            return None;
        }
        heights.push((width as u32, clamp_height(height)));
    }
    heights.sort_by_key(|(width, _)| *width);
    Some(heights)
}

/// The taller of the measurements around `width`, since breakpoints can pick either.
fn measured_height(heights: &[(u32, u32)], width: u32) -> u32 {
    let Some(above) = heights.iter().position(|(w, _)| *w >= width) else {
        return heights[heights.len() - 1].1;
    };
    let low = if heights[above].0 == width {
        above
    } else {
        above.saturating_sub(1)
    };
    heights[low].1.max(heights[above].1)
}

/// `htmlRenderFrameHeight`: how tall a client draws the page at `width`. A height the client
/// measured from the live page (`content_height`) wins over the agent's.
pub fn frame_height(
    reference: &HtmlRenderReference,
    width: u32,
    content_height: Option<f64>,
) -> u32 {
    if let Some(content) = content_height {
        return (content.ceil().max(HTML_RENDER_MIN_HEIGHT as f64) as u32)
            .min(HTML_RENDER_MAX_FIT_HEIGHT);
    }
    let heights = match &reference.heights {
        Some(heights) if !heights.is_empty() => heights,
        _ => return clamp_height(reference.height as f64),
    };
    let cap = if measured_height(heights, HTML_RENDER_COLUMN_WIDTH) > reference.height {
        reference.height
    } else {
        HTML_RENDER_MAX_HEIGHT
    };
    clamp_height(cap.min(measured_height(heights, width)) as f64)
}

/// `htmlRenderFileName`: the name a saved page gets.
pub fn file_name(title: &str) -> String {
    let mut cleaned = String::new();
    let mut gap = false;
    for c in title.chars() {
        let bad = matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            || c.is_control()
            || c.is_whitespace();
        if bad {
            gap = true;
        } else {
            if gap {
                cleaned.push(' ');
                gap = false;
            }
            cleaned.push(c);
        }
    }
    if gap {
        cleaned.push(' ');
    }
    let name = utf16_prefix(cleaned.trim(), 120).trim();
    format!("{}.html", if name.is_empty() { "Page" } else { name })
}

const T3_MCP_SERVER_ALIASES: [&str; 5] = [
    "t3-code",
    "t3_code",
    "t3code",
    "t3-code-direct",
    "t3_code_direct",
];

/// Whether a provider's name for a tool is T3's own `tool` (`resolveT3McpToolId`):
/// `mcp__t3-code__html_render`, `t3-code.html_render` or bare.
pub fn is_t3_tool(tool_name: &str, tool: &str) -> bool {
    let lower = tool_name.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("mcp__")
        && let Some((server, name)) = rest.split_once("__")
    {
        return name == tool && T3_MCP_SERVER_ALIASES.contains(&server);
    }
    for server in T3_MCP_SERVER_ALIASES {
        if let Some(rest) = lower.strip_prefix(server)
            && let Some(name) = rest.strip_prefix(['.', ':', '/'])
        {
            return name == tool;
        }
    }
    tool_name == tool
}

/// `htmlRenderFromToolItem`: the page a completed `html_render` call showed, read from the
/// item's output however the provider kept it (the result's JSON text, its content blocks, or
/// the compact `{htmlRender}` a T3 server projects).
pub fn from_tool_output(
    tool_name: Option<&str>,
    output: Option<&Value>,
) -> Option<HtmlRenderReference> {
    if !is_t3_tool(tool_name?, HTML_RENDER_TOOL_NAME) {
        return None;
    }
    let mut budget = MAX_PARSED_BYTES;
    let (data, failed) = read_result(output?, &mut budget, 0);
    if failed {
        return None;
    }
    read_reference(data?.get("htmlRender")?)
}

const MAX_PARSED_BYTES: usize = 16_384;
const MAX_ENVELOPE_DEPTH: usize = 4;
const MAX_CONTENT_BLOCKS: usize = 32;

/// `readResult` (`packages/shared/src/toolOutput.ts`): the first data object in an MCP result
/// envelope and whether it reports a failure.
fn read_result(value: &Value, budget: &mut usize, depth: usize) -> (Option<Value>, bool) {
    if depth > MAX_ENVELOPE_DEPTH {
        return (None, false);
    }
    match value {
        Value::String(text) => {
            if text.len() > *budget {
                *budget = 0;
                return (None, false);
            }
            *budget -= text.len();
            match serde_json::from_str::<Value>(text) {
                Ok(parsed) => read_result(&parsed, budget, depth + 1),
                Err(_) => (None, false),
            }
        }
        Value::Array(blocks) => {
            if blocks.len() > MAX_CONTENT_BLOCKS {
                return (None, false);
            }
            let mut data = None;
            let mut failed = false;
            for block in blocks {
                let text = &block["text"];
                let text = if text.is_object() {
                    text.get("text").unwrap_or(text)
                } else {
                    text
                };
                let (found, block_failed) = read_result(text, budget, depth + 1);
                if data.is_none() {
                    data = found;
                }
                failed |= block_failed;
            }
            (data, failed)
        }
        Value::Object(object) => {
            let failed = object.get("isError") == Some(&Value::Bool(true))
                || object.get("is_error") == Some(&Value::Bool(true))
                || object.get("_tag").and_then(Value::as_str) == Some("OrchestratorMcpFailure")
                || object.get("error").is_some_and(|e| !e.is_null());
            let content = object
                .get("structuredContent")
                .or_else(|| object.get("content"));
            match content {
                Some(content) => {
                    let (data, nested) = read_result(content, budget, depth + 1);
                    (data, failed || nested)
                }
                None => (Some(value.clone()), failed),
            }
        }
        _ => (None, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/t3_html_render.json")).unwrap()
    }

    #[test]
    fn frame_heights_match_t3() {
        for case in fixture()["frameHeights"].as_array().unwrap() {
            let reference = read_reference(&case["reference"]).unwrap();
            let width = case["width"].as_u64().unwrap() as u32;
            assert_eq!(
                frame_height(&reference, width, case["contentHeight"].as_f64()),
                case["height"].as_u64().unwrap() as u32,
                "{case}"
            );
        }
    }

    #[test]
    fn file_names_match_t3() {
        for pair in fixture()["fileNames"].as_array().unwrap() {
            assert_eq!(file_name(pair[0].as_str().unwrap()), pair[1], "{pair}");
        }
    }

    #[test]
    fn a_reference_is_normalized_as_t3_reads_it() {
        let read = read_reference(&json!({
            "attachmentId": "t-1", "title": "  Revenue  ", "height": 9000.4,
            "heights": [[728, 40], [320, 300]],
        }))
        .unwrap();
        assert_eq!(read.title, "Revenue");
        assert_eq!(read.height, 2000);
        assert_eq!(read.heights, Some(vec![(320, 300), (728, 80)]));
        assert_eq!(
            read_reference(&json!({"attachmentId": "", "title": "x", "height": 1})),
            None
        );
        // One bad pair drops them all, as a partial table would mislead.
        let partial = read_reference(&json!({
            "attachmentId": "a", "title": "", "height": 100, "heights": [[320, 1], [0.5, 1]],
        }))
        .unwrap();
        assert_eq!((partial.title.as_str(), partial.heights), ("HTML", None));
    }

    #[test]
    fn the_page_is_read_from_every_shape_a_provider_keeps() {
        let reference = json!({"attachmentId": "t-1", "title": "Revenue", "height": 240});
        let result = json!({"htmlRender": reference, "message": "Shown."});
        let text = result.to_string();
        let shapes = [
            json!(text),
            json!([{"type": "text", "text": text}]),
            json!({"content": [{"type": "text", "text": text}], "structuredContent": result, "isError": false}),
            json!({"htmlRender": reference}),
        ];
        for output in &shapes {
            for name in [
                "mcp__t3-code__html_render",
                "t3-code.html_render",
                "html_render",
            ] {
                assert_eq!(
                    from_tool_output(Some(name), Some(output)).map(|r| r.attachment_id),
                    Some("t-1".to_owned()),
                    "{name} {output}"
                );
            }
        }
        assert_eq!(
            from_tool_output(Some("mcp__other__html_render"), Some(&shapes[0])),
            None
        );
        let failed = json!({"content": [{"type": "text", "text": text}], "isError": true});
        assert_eq!(from_tool_output(Some("html_render"), Some(&failed)), None);
    }
}

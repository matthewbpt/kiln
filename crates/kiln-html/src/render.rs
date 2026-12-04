//! The seam to a browser: what drawing and measuring a page needs. [`crate::chrome`] is the real
//! one; tests use a fake.

use async_trait::async_trait;
use serde::Serialize;

use crate::theme::Appearance;

/// One page to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct CaptureRequest {
    /// The prepared page (bootstrap injected, images inlined).
    pub html: String,
    /// Viewport width in CSS pixels.
    pub width: u32,
    /// `prefers-color-scheme`.
    pub appearance: Appearance,
    /// Appended to the page URL: the theme the bootstrap applies (`#t3-theme=…`).
    pub url_fragment: String,
    /// Device pixels per CSS pixel of the screenshot (`1` for the agent; more for a sharp card).
    pub scale: f64,
}

/// A console line the page wrote (`ConsoleMessage`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConsoleMessage {
    pub level: ConsoleLevel,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleLevel {
    Log,
    Info,
    Warning,
    Error,
}

/// A drawn page.
#[derive(Clone, Debug, PartialEq)]
pub struct Capture {
    pub png: Vec<u8>,
    /// The page's own height at the width, in CSS pixels.
    pub content_height: u32,
    /// The height the screenshot covers (`content_height`, at most 4000).
    pub captured_height: u32,
    pub console_messages: Vec<ConsoleMessage>,
}

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum RenderError {
    /// No browser to draw with on this machine.
    #[error(
        "No headless browser is available to render the page. Install Google Chrome or Chromium, or set KILN_CHROME to a Chrome or Chromium executable."
    )]
    Unavailable,
    /// `HtmlRenderBrowserError`.
    #[error("Headless Chrome could not render the page: {0}.")]
    Failed(String),
}

#[async_trait]
pub trait Renderer: Send + Sync + 'static {
    /// Loads the page and screenshots it from the top, as tall as its content (at most 4000).
    async fn capture(&self, request: CaptureRequest) -> Result<Capture, RenderError>;

    /// The page's content height at each width (a fresh load per width, dark), by width.
    async fn measure(
        &self,
        html: &str,
        widths: &[u32],
        url_fragment: &str,
    ) -> Result<Vec<(u32, u32)>, RenderError>;
}

//! `html_preview` and `html_render` behind the MCP tools (`HtmlRender.ts` `preview` / `publish`).

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::error::HtmlError;
use crate::page;
use crate::reference::{
    HTML_RENDER_COLUMN_WIDTH, HTML_RENDER_MEASURE_WIDTHS, HtmlRenderReference, clamp_height,
    normalize_title,
};
use crate::render::{CaptureRequest, ConsoleMessage, RenderError, Renderer};
use crate::theme::{self, Appearance, MEASURE_FONTS};

const MIN_PREVIEW_WIDTH: i64 = 240;
const MAX_PREVIEW_WIDTH: i64 = 1_600;
const MAX_CONCURRENT_BROWSERS: usize = 2;
const MEASURE_TIMEOUT: Duration = Duration::from_secs(6);

/// Where a page comes from: inline HTML, or an absolute `.html` path the server reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageSource {
    Html(String),
    Path(String),
}

/// Keeps a published page as a thread attachment.
pub trait PageStore: Send + Sync + 'static {
    /// Stores `html` as an `-html` attachment of the thread and returns its id
    /// (`<thread segment>-<uuid>-html`), or `None` when it could not be written.
    fn save(&self, thread_id: &str, html: &str) -> Option<String>;
}

/// What `html_preview` returns, before it is shaped as a tool result.
#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    pub png: Vec<u8>,
    pub width: u32,
    pub content_height: u32,
    pub captured_height: u32,
    pub console_messages: Vec<ConsoleMessage>,
    pub missing_images: Option<Vec<String>>,
}

pub struct HtmlRender {
    renderer: Arc<dyn Renderer>,
    store: Arc<dyn PageStore>,
    browsers: Semaphore,
}

impl HtmlRender {
    pub fn new(renderer: Arc<dyn Renderer>, store: Arc<dyn PageStore>) -> Self {
        HtmlRender {
            renderer,
            store,
            browsers: Semaphore::new(MAX_CONCURRENT_BROWSERS),
        }
    }

    async fn read_source(source: PageSource) -> Result<String, HtmlError> {
        match source {
            PageSource::Html(html) => Ok(html),
            PageSource::Path(path) => blocking(move || page::read_page_file(&path)).await,
        }
    }

    /// The bootstrap goes in first, so its head scan never runs over inlined image data.
    async fn inline(html: String) -> Result<page::Inlined, HtmlError> {
        blocking(move || page::inline_local_images(&theme::inject_bootstrap(&html))).await
    }

    /// `HtmlRender.preview`: the page drawn at `width` (240 to 1600, default 728).
    pub async fn preview(
        &self,
        source: PageSource,
        width: Option<i64>,
        appearance: Option<Appearance>,
    ) -> Result<Preview, HtmlError> {
        let width = width
            .unwrap_or(HTML_RENDER_COLUMN_WIDTH as i64)
            .clamp(MIN_PREVIEW_WIDTH, MAX_PREVIEW_WIDTH) as u32;
        let appearance = appearance.unwrap_or_default();
        let source = Self::read_source(source).await?;
        page::reject_viewport_height(&source)?;
        let inlined = Self::inline(source).await?;
        let _permit = self.browsers.acquire().await.expect("never closed");
        let capture = self
            .renderer
            .capture(CaptureRequest {
                html: inlined.html,
                width,
                appearance,
                url_fragment: theme::theme_fragment(appearance, MEASURE_FONTS),
                scale: 1.0,
            })
            .await?;
        Ok(Preview {
            png: capture.png,
            width,
            content_height: capture.content_height,
            captured_height: capture.captured_height,
            console_messages: capture.console_messages,
            missing_images: (!inlined.missing.is_empty()).then_some(inlined.missing),
        })
    }

    /// `HtmlRender.publish`: the page checked, stored as a thread attachment and measured at
    /// every client width. Without a browser it is published without heights.
    pub async fn publish(
        &self,
        thread_id: &str,
        source: PageSource,
        title: &str,
        height: i64,
    ) -> Result<HtmlRenderReference, HtmlError> {
        let source = Self::read_source(source).await?;
        page::reject_viewport_height(&source)?;
        let inlined = Self::inline(source).await?;
        if !inlined.missing.is_empty() {
            return Err(HtmlError::ImagesNotFound {
                paths: inlined.missing,
            });
        }
        let html = inlined.html;
        let store = self.store.clone();
        let thread = thread_id.to_owned();
        let saved = html.clone();
        let attachment_id = tokio::task::spawn_blocking(move || store.save(&thread, &saved))
            .await
            .ok()
            .flatten()
            .ok_or(HtmlError::Store)?;
        let heights = self.measure(&html).await;
        Ok(HtmlRenderReference {
            attachment_id,
            title: normalize_title(title),
            height: clamp_height(height as f64),
            heights,
        })
    }

    async fn measure(&self, html: &str) -> Option<Vec<(u32, u32)>> {
        let _permit = self.browsers.acquire().await.expect("never closed");
        let fragment = theme::theme_fragment(Appearance::Dark, MEASURE_FONTS);
        let measured = tokio::time::timeout(
            MEASURE_TIMEOUT,
            self.renderer
                .measure(html, &HTML_RENDER_MEASURE_WIDTHS, &fragment),
        )
        .await
        .unwrap_or_else(|_| {
            Err(RenderError::Failed(format!(
                "measuring took longer than {} seconds",
                MEASURE_TIMEOUT.as_secs()
            )))
        });
        match measured {
            Ok(mut heights) => {
                heights.sort_by_key(|(width, _)| *width);
                Some(heights)
            }
            Err(RenderError::Unavailable) => None,
            Err(error) => {
                tracing::warn!(%error, "could not measure an HTML render; publishing it without heights");
                None
            }
        }
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, HtmlError> + Send + 'static,
) -> Result<T, HtmlError> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or(Err(HtmlError::Store))
}

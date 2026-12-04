//! HTML pages an agent shows in a thread: T3's `html_preview` / `html_render` behind the MCP
//! tools, and what a client needs to draw one.
//!
//! - [`reference`]: the `htmlRender` reference a thread keeps, frame heights, reading it from a
//!   tool item's output.
//! - [`theme`]: T3's page theme (CSS variables, base sheet) and the bootstrap every published
//!   page carries, byte for byte, so T3 clients frame Kiln's pages as their own.
//! - [`page`]: the viewport-height check, local images inlined, page files read.
//! - [`render`]: the browser seam ([`Renderer`]); [`chrome`] drives an installed headless Chrome.
//! - [`service`]: [`HtmlRender`], preview and publish as T3's `HtmlRender` service does them.

#[cfg(unix)]
pub mod chrome;
pub mod error;
pub mod page;
pub mod reference;
pub mod render;
pub mod service;
pub mod theme;

pub use error::HtmlError;
pub use reference::HtmlRenderReference;
pub use render::{Capture, CaptureRequest, ConsoleLevel, ConsoleMessage, RenderError, Renderer};
pub use service::{HtmlRender, PageSource, PageStore, Preview};
pub use theme::Appearance;

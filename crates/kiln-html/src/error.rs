//! Why a page could not be previewed or published, in T3's words (`HtmlRender.ts`).

use crate::render::RenderError;

pub(crate) const MIB: u64 = 1024 * 1024;
pub const MAX_IMAGE_BYTES: u64 = 10 * MIB;
pub const MAX_PAGE_BYTES: u64 = 25 * MIB;

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / MIB as f64)
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum HtmlError {
    #[error(
        "{path} is not a readable HTML document. Pass an absolute path to a regular .html file that starts with <!doctype html> or <html>, or pass html instead."
    )]
    File { path: String },
    #[error("{path} is {}; a page must be at most {}.", mib(*size), mib(MAX_PAGE_BYTES))]
    FileTooLarge { path: String, size: u64 },
    #[error(
        "These local images could not be read: {}. Use absolute paths to existing image files, or remove them.",
        paths.join(", ")
    )]
    ImagesNotFound { paths: Vec<String> },
    #[error("{path} is {}; each local image must be at most {}.", mib(*size), mib(MAX_IMAGE_BYTES))]
    ImageTooLarge { path: String, size: u64 },
    #[error(
        "With its images inlined the page is {}; the limit is {}. Use smaller images.",
        mib(*size),
        mib(MAX_PAGE_BYTES)
    )]
    PageTooLarge { size: u64 },
    #[error(
        "The page uses a viewport height unit ({found}). The frame grows to fit the page, so a size that follows the viewport makes it grow again and again. Let content set the height, or use fixed pixel heights."
    )]
    ViewportHeight { found: String },
    #[error("The HTML render could not be saved.")]
    Store,
    #[error(transparent)]
    Render(#[from] RenderError),
}

impl HtmlError {
    /// Whether the page itself is at fault (`invalid_request`), not the server
    /// (`orchestration_error`): T3's `INVALID_PAGE_ERRORS`.
    pub fn is_invalid_page(&self) -> bool {
        !matches!(self, HtmlError::Store | HtmlError::Render(_))
    }
}

//! The real renderer against an installed headless Chrome. Skipped, with a note, when this
//! machine has none (`KILN_CHROME` or the usual install places).

use kiln_html::chrome::{ChromeRenderer, find_browser};
use kiln_html::theme::{self, Appearance, MEASURE_FONTS};
use kiln_html::{CaptureRequest, ConsoleLevel, RenderError, Renderer};

fn renderer() -> Option<ChromeRenderer> {
    match find_browser() {
        Some(path) => Some(ChromeRenderer::with_executable(Some(path))),
        None => {
            eprintln!(
                "skipped: no Chrome or Chromium found (install one or set KILN_CHROME to run this test)"
            );
            None
        }
    }
}

const PAGE: &str = r#"<!doctype html><html><head><title>Chart</title></head><body>
<div style="height:300px;background:var(--chart-1)"></div>
<script>console.log("drawn", 2); console.error("careful");</script>
</body></html>"#;

#[tokio::test]
async fn a_page_is_drawn_measured_and_its_console_read() {
    let Some(chrome) = renderer() else { return };
    let html = theme::inject_bootstrap(PAGE);
    let capture = chrome
        .capture(CaptureRequest {
            html: html.clone(),
            width: 400,
            appearance: Appearance::Dark,
            url_fragment: theme::theme_fragment(Appearance::Dark, MEASURE_FONTS),
            scale: 1.0,
        })
        .await
        .expect("a capture");
    // 300px of content inside the 8px gutter.
    assert_eq!(capture.content_height, 316);
    assert_eq!(capture.captured_height, 316);
    assert!(capture.png.starts_with(b"\x89PNG"));
    // The PNG header holds the pixel size.
    let width = u32::from_be_bytes(capture.png[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(capture.png[20..24].try_into().unwrap());
    assert_eq!((width, height), (400, 316));
    let texts: Vec<_> = capture
        .console_messages
        .iter()
        .map(|m| (m.level, m.text.as_str()))
        .collect();
    assert!(texts.contains(&(ConsoleLevel::Log, "drawn 2")), "{texts:?}");
    assert!(
        texts.contains(&(ConsoleLevel::Error, "careful")),
        "{texts:?}"
    );

    let sharp = chrome
        .capture(CaptureRequest {
            html: html.clone(),
            width: 400,
            appearance: Appearance::Light,
            url_fragment: theme::theme_fragment(Appearance::Light, MEASURE_FONTS),
            scale: 2.0,
        })
        .await
        .unwrap();
    assert_eq!(
        u32::from_be_bytes(sharp.png[16..20].try_into().unwrap()),
        800
    );

    let wrapping = theme::inject_bootstrap(&format!("<p>{}</p>", "word ".repeat(400)));
    let heights = chrome
        .measure(
            &wrapping,
            &[320, 1144],
            &theme::theme_fragment(Appearance::Dark, MEASURE_FONTS),
        )
        .await
        .unwrap();
    let mut heights = heights;
    heights.sort();
    assert_eq!(heights.len(), 2);
    assert!(
        heights[0].1 > heights[1].1,
        "narrower wraps taller: {heights:?}"
    );
}

#[tokio::test]
async fn a_missing_browser_is_reported_as_unavailable() {
    let chrome = ChromeRenderer::with_executable(None);
    let error = chrome.measure("<p>x</p>", &[320], "").await.unwrap_err();
    assert_eq!(error, RenderError::Unavailable);
    let broken = ChromeRenderer::with_executable(Some("/nonexistent/chrome".into()));
    assert!(matches!(
        broken.measure("<p>x</p>", &[320], "").await,
        Err(RenderError::Failed(_))
    ));
}

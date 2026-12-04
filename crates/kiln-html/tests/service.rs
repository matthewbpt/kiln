//! `HtmlRender` preview and publish with a fake browser.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kiln_html::{
    Appearance, Capture, CaptureRequest, ConsoleLevel, ConsoleMessage, HtmlError, HtmlRender,
    HtmlRenderReference, PageSource, PageStore, RenderError, Renderer,
};

#[derive(Default)]
struct FakeRenderer {
    unavailable: bool,
    captures: Mutex<Vec<CaptureRequest>>,
    measured: Mutex<Vec<(String, Vec<u32>, String)>>,
}

#[async_trait]
impl Renderer for FakeRenderer {
    async fn capture(&self, request: CaptureRequest) -> Result<Capture, RenderError> {
        if self.unavailable {
            return Err(RenderError::Unavailable);
        }
        self.captures.lock().unwrap().push(request);
        Ok(Capture {
            png: b"\x89PNG".to_vec(),
            content_height: 5000,
            captured_height: 4000,
            console_messages: vec![ConsoleMessage {
                level: ConsoleLevel::Error,
                text: "boom".into(),
            }],
        })
    }

    async fn measure(
        &self,
        html: &str,
        widths: &[u32],
        url_fragment: &str,
    ) -> Result<Vec<(u32, u32)>, RenderError> {
        if self.unavailable {
            return Err(RenderError::Unavailable);
        }
        self.measured.lock().unwrap().push((
            html.to_owned(),
            widths.to_vec(),
            url_fragment.to_owned(),
        ));
        Ok(widths.iter().rev().map(|w| (*w, 100_000 / *w)).collect())
    }
}

#[derive(Default)]
struct MemoryStore {
    saved: Mutex<Vec<(String, String)>>,
}

impl PageStore for MemoryStore {
    fn save(&self, thread_id: &str, html: &str) -> Option<String> {
        self.saved
            .lock()
            .unwrap()
            .push((thread_id.to_owned(), html.to_owned()));
        Some(format!(
            "{thread_id}-00000000-0000-0000-0000-000000000001-html"
        ))
    }
}

fn service(renderer: FakeRenderer) -> (HtmlRender, Arc<FakeRenderer>, Arc<MemoryStore>) {
    let renderer = Arc::new(renderer);
    let store = Arc::new(MemoryStore::default());
    (
        HtmlRender::new(renderer.clone(), store.clone()),
        renderer,
        store,
    )
}

#[tokio::test]
async fn a_preview_draws_the_prepared_page_at_a_clamped_width() {
    let (html, renderer, _) = service(FakeRenderer::default());
    let preview = html
        .preview(
            PageSource::Html("<p>Revenue</p><img src=\"/nope/x.png\">".into()),
            Some(5000),
            Some(Appearance::Light),
        )
        .await
        .unwrap();
    assert_eq!(preview.width, 1600);
    assert_eq!(
        (preview.content_height, preview.captured_height),
        (5000, 4000)
    );
    assert_eq!(preview.missing_images, Some(vec!["/nope/x.png".to_owned()]));
    assert_eq!(preview.console_messages[0].text, "boom");
    {
        let captured = renderer.captures.lock().unwrap();
        let request = &captured[0];
        assert!(request.html.contains("<style id=\"t3-theme\">"));
        assert_eq!(request.appearance, Appearance::Light);
        assert_eq!(request.scale, 1.0);
        assert!(
            request
                .url_fragment
                .starts_with("#t3-theme=%7B%22appearance%22%3A%22light%22")
        );
    }

    let narrow = html
        .preview(PageSource::Html("<p>x</p>".into()), Some(10), None)
        .await
        .unwrap();
    assert_eq!(narrow.width, 240);
    assert_eq!(narrow.missing_images, None);
    let default = html
        .preview(PageSource::Html("<p>x</p>".into()), None, None)
        .await
        .unwrap();
    assert_eq!(default.width, 728);
    assert_eq!(
        renderer.captures.lock().unwrap()[2].appearance,
        Appearance::Dark
    );
}

#[tokio::test]
async fn a_preview_without_a_browser_says_how_to_get_one() {
    let (html, _, _) = service(FakeRenderer {
        unavailable: true,
        ..FakeRenderer::default()
    });
    let error = html
        .preview(PageSource::Html("<p>x</p>".into()), None, None)
        .await
        .unwrap_err();
    assert_eq!(error, HtmlError::Render(RenderError::Unavailable));
    assert!(!error.is_invalid_page());
    assert!(
        error
            .to_string()
            .contains("Install Google Chrome or Chromium")
    );
}

#[tokio::test]
async fn pages_that_size_by_the_viewport_are_refused_before_drawing() {
    let (html, renderer, store) = service(FakeRenderer::default());
    let page = || PageSource::Html("<main style='height:100vh'></main>".into());
    let error = html.preview(page(), None, None).await.unwrap_err();
    assert!(matches!(error, HtmlError::ViewportHeight { ref found } if found == "100vh"));
    assert!(error.is_invalid_page());
    let error = html.publish("t", page(), "Chart", 300).await.unwrap_err();
    assert!(matches!(error, HtmlError::ViewportHeight { .. }));
    assert!(renderer.captures.lock().unwrap().is_empty());
    assert!(store.saved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn publishing_stores_the_page_and_measures_it_at_every_width() {
    let (html, renderer, store) = service(FakeRenderer::default());
    let reference = html
        .publish(
            "thread-1",
            PageSource::Html(format!("<p>Quarterly revenue</p>{}", " ".repeat(8_000))),
            "  Revenue  ",
            9_000,
        )
        .await
        .unwrap();
    assert_eq!(
        reference,
        HtmlRenderReference {
            attachment_id: "thread-1-00000000-0000-0000-0000-000000000001-html".into(),
            title: "Revenue".into(),
            height: 2000,
            heights: Some(vec![
                (320, 312),
                (375, 266),
                (430, 232),
                (520, 192),
                (640, 156),
                (728, 137),
                (860, 116),
                (1000, 100),
                (1144, 87),
            ]),
        }
    );
    let saved = store.saved.lock().unwrap();
    assert_eq!(saved[0].0, "thread-1");
    assert!(saved[0].1.contains("<style id=\"t3-theme\">"));
    assert!(saved[0].1.contains("<p>Quarterly revenue</p>"));
    let measured = renderer.measured.lock().unwrap();
    assert_eq!(measured[0].0, saved[0].1);
    assert!(
        measured[0].2.contains("Liberation%20Sans"),
        "measured with Arial-metric fonts"
    );
    assert_eq!(
        serde_json::to_value(&reference).unwrap()["heights"][0],
        serde_json::json!([320, 312])
    );
}

#[tokio::test]
async fn without_a_browser_a_page_is_published_without_heights() {
    let (html, _, _) = service(FakeRenderer {
        unavailable: true,
        ..FakeRenderer::default()
    });
    let reference = html
        .publish("t", PageSource::Html("<p>x</p>".into()), "", 10)
        .await
        .unwrap();
    assert_eq!((reference.title.as_str(), reference.height), ("HTML", 80));
    assert_eq!(reference.heights, None);
    assert!(
        serde_json::to_value(&reference)
            .unwrap()
            .get("heights")
            .is_none()
    );
}

#[tokio::test]
async fn publishing_refuses_a_page_whose_local_images_are_missing() {
    let (html, _, store) = service(FakeRenderer::default());
    let error = html
        .publish(
            "t",
            PageSource::Html("<img src='/nope/a.png'><img src='/nope/b.svg'>".into()),
            "Shots",
            200,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "These local images could not be read: /nope/a.png, /nope/b.svg. Use absolute paths to existing image files, or remove them."
    );
    assert!(store.saved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_page_file_is_read_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("chart.html");
    std::fs::write(
        &file,
        "<!doctype html><html><body><p>From disk</p></body></html>",
    )
    .unwrap();
    let (html, _, store) = service(FakeRenderer::default());
    html.publish(
        "t",
        PageSource::Path(file.to_string_lossy().into_owned()),
        "Chart",
        200,
    )
    .await
    .unwrap();
    assert!(
        store.saved.lock().unwrap()[0]
            .1
            .contains("<p>From disk</p>")
    );
    let error = html
        .preview(PageSource::Path("/nope/chart.html".into()), None, None)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "/nope/chart.html is not a readable HTML document. Pass an absolute path to a regular .html file that starts with <!doctype html> or <html>, or pass html instead."
    );
}

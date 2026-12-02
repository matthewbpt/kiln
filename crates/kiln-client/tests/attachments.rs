//! Composer attachments through the client: classify, upload, send, fetch back.

mod support;

use std::sync::Arc;

use kiln_client::attachments::{Classified, OutgoingAttachment, classify, guess_mime};
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::supervisor::ConnectionState;
use serde_json::json;
use support::{TestServer, registry, wait_for};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";

#[test]
fn files_are_classified_like_t3s_composer() {
    assert_eq!(
        classify("a.png", "image/png"),
        Classified::Image("image/png".into())
    );
    // A drag from another app can carry no type: the extension decides.
    assert_eq!(
        classify("a.JPG", ""),
        Classified::Image("image/jpeg".into())
    );
    assert_eq!(
        classify("a.webp", "application/octet-stream"),
        Classified::Image("image/webp".into())
    );
    assert_eq!(
        classify("notes.txt", "text/plain"),
        Classified::File("text/plain".into())
    );
    assert_eq!(
        classify("noext", ""),
        Classified::File("application/octet-stream".into())
    );
    // SVG is previewed as a file, never sent to a provider as an image.
    assert_eq!(
        classify("x.svg", "image/svg+xml"),
        Classified::File("image/svg+xml".into())
    );
    // Image types providers cannot take.
    assert_eq!(classify("x.bmp", "image/bmp"), Classified::Unsupported);
}

#[test]
fn a_dropped_path_is_typed_by_its_extension() {
    assert_eq!(guess_mime("Notes.TXT"), "text/plain");
    assert_eq!(guess_mime("a.jpeg"), "image/jpeg");
    assert_eq!(guess_mime("Makefile"), "application/octet-stream");
    // The guess feeds the classifier, so a dropped photo is an image and an unknown file a file.
    assert_eq!(
        classify("a.webp", guess_mime("a.webp")),
        Classified::Image("image/webp".into())
    );
    assert_eq!(
        classify("a.rs", guess_mime("a.rs")),
        Classified::File("application/octet-stream".into())
    );
}

async fn connected(server: &TestServer) -> Arc<kiln_client::environment::EnvironmentClient> {
    let registry = registry();
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let client = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    client
}

#[tokio::test]
async fn an_uploaded_attachment_comes_back_through_its_asset_url() {
    let server = TestServer::start().await;
    let client = connected(&server).await;

    let uploaded = client
        .upload_attachment(&OutgoingAttachment {
            name: "pixel.png".into(),
            mime_type: "image/png".into(),
            bytes: Arc::from(PNG),
        })
        .await
        .unwrap();
    assert_eq!(uploaded.kind, "image");
    assert!(uploaded.id.as_str().starts_with("pending-"));
    assert_eq!(uploaded.size_bytes, PNG.len() as u64);
    assert_eq!(
        serde_json::to_value(&uploaded).unwrap()["mimeType"],
        json!("image/png")
    );

    assert_eq!(client.fetch_attachment(&uploaded).await.unwrap(), PNG);
}

#[tokio::test]
async fn limits_are_checked_before_anything_is_sent() {
    let server = TestServer::start().await;
    let client = connected(&server).await;
    let too_big = OutgoingAttachment {
        name: "big.png".into(),
        mime_type: "image/png".into(),
        bytes: Arc::from(vec![0u8; 10 * 1024 * 1024 + 1]),
    };
    let error = client.upload_attachment(&too_big).await.unwrap_err();
    assert!(error.to_string().contains("10 MB"), "{error}");
    let empty = OutgoingAttachment {
        name: "e.txt".into(),
        mime_type: "text/plain".into(),
        bytes: Arc::from(Vec::new()),
    };
    assert!(client.upload_attachment(&empty).await.is_err());
}

#[tokio::test]
async fn a_workspace_image_of_an_unknown_thread_is_refused_in_t3s_words() {
    let server = TestServer::start().await;
    let client = connected(&server).await;
    let error = client
        .fetch_workspace_image("no-such-thread", "pixel.png", 1024)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        kiln_client::attachments::AttachmentError::Refused(
            "Failed to resolve workspace context.".into()
        )
    );
}

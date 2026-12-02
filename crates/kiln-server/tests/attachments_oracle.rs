//! Captures the attachment frames of a REAL T3 server (ignored by default; needs `~/.t3/bin/t3`).
//!
//! `cargo test -p kiln-server --test attachments_oracle -- --ignored --nocapture`

mod support;

use serde_json::{Value, json};
use support::oracle::{Oracle, t3_cli};

const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, b'I', b'D', b'A', b'T',
    0x78, 0x9c, 0x63, 0xf8, 0xff, 0xff, 0x3f, 0, 5, 0xfe, 2, 0xfe, 0xa7, 0x35, 0x81, 0x84, 0, 0, 0,
    0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_attachment_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let base = format!("http://127.0.0.1:{}", oracle.port);
    let http = reqwest::Client::new();
    let show = |label: &str, value: &Value| println!("{label}: {value}");

    let descriptor: Value = http
        .get(format!("{base}/.well-known/t3/environment"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    show("descriptor", &descriptor);

    let mut rpc = oracle.rpc().await;
    let minted = rpc
        .call(
            "attachments.createUploadUrl",
            json!({"type": "image", "name": "pixel.png", "mimeType": "image/png", "sizeBytes": PNG.len()}),
        )
        .await;
    show("createUploadUrl(image)", &json!(minted));
    let minted = minted.unwrap();
    let relative = minted["relativeUrl"].as_str().unwrap();
    let response = http
        .post(format!("{base}{relative}"))
        .header("content-type", "image/png")
        .body(PNG.to_vec())
        .send()
        .await
        .unwrap();
    show("upload status", &json!(response.status().as_u16()));
    show(
        "upload headers",
        &json!(format!("{:?}", response.headers())),
    );

    let wrong = rpc
        .call(
            "attachments.createUploadUrl",
            json!({"type": "image", "name": "pixel.gif", "mimeType": "image/bmp", "sizeBytes": 10}),
        )
        .await;
    show("createUploadUrl(unsupported mime)", &json!(wrong));
    let big = rpc
        .call(
            "attachments.createUploadUrl",
            json!({"type": "image", "name": "big.png", "mimeType": "image/png", "sizeBytes": 20_000_000}),
        )
        .await;
    show("createUploadUrl(too big)", &json!(big));
    let file = rpc
        .call(
            "attachments.createUploadUrl",
            json!({"type": "file", "name": "notes.txt", "mimeType": "text/plain", "sizeBytes": 5}),
        )
        .await;
    show("createUploadUrl(file)", &json!(file));
    let short = http
        .post(format!(
            "{base}{}",
            file.unwrap()["relativeUrl"].as_str().unwrap()
        ))
        .header("content-type", "text/plain")
        .body("hi")
        .send()
        .await
        .unwrap();
    show(
        "short upload",
        &json!([short.status().as_u16(), short.text().await.unwrap()]),
    );

    let id = minted["attachmentId"].as_str().unwrap();
    let url = rpc
        .call(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment", "attachmentId": id, "disposition": "inline"}}),
        )
        .await;
    show("assets.createUrl(attachment)", &json!(url));
    let url = url.unwrap();
    let fetched = http
        .get(format!("{base}{}", url["relativeUrl"].as_str().unwrap()))
        .send()
        .await
        .unwrap();
    show("asset status", &json!(fetched.status().as_u16()));
    show("asset headers", &json!(format!("{:?}", fetched.headers())));
    show("asset len", &json!(fetched.bytes().await.unwrap().len()));
    let missing = rpc
        .call(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment", "attachmentId": "pending-00000000-0000-4000-8000-000000000000"}}),
        )
        .await;
    show("assets.createUrl(missing)", &json!(missing));
    let deleted = rpc
        .call("attachments.delete", json!({"attachmentId": id}))
        .await;
    show("attachments.delete", &json!(deleted));
    let after = rpc
        .call(
            "assets.createUrl",
            json!({"resource": {"_tag": "attachment", "attachmentId": id}}),
        )
        .await;
    show("assets.createUrl(after delete)", &json!(after));
}

mod support;

use serde_json::json;
use support::{
    Harness,
    fake_provider::FakeProvider,
    fake_telegram::{FakeTelegram, TOKEN},
};

async fn start(bot: &FakeTelegram, home: tempfile::TempDir) -> Harness {
    Harness::start_fake_in_with(home, &FakeProvider::default(), |options| {
        options.telegram_api_base = bot.base.clone();
    })
    .await
}

#[tokio::test]
async fn connects_a_bot_and_rejects_bad_tokens_without_echoing_them() {
    let bot = FakeTelegram::start().await;
    let harness = start(&bot, tempfile::tempdir().unwrap()).await;
    let mut rpc = harness.rpc().await;

    let invalid = "999999:private-invalid-token";
    let error = rpc
        .call("kiln.telegram.connect", json!({"token": invalid}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Telegram rejected the bot token"), "{error}");
    assert!(!error.contains(invalid));

    let status = rpc
        .ok("kiln.telegram.connect", json!({"token": TOKEN}))
        .await;
    assert_eq!(status["botName"], "Kiln Test");
    assert_eq!(status["chatUrl"], "https://t.me/kiln_test_bot");
    assert_eq!(status["topicsEnabled"], true);
    assert_eq!(status["mode"], "fullContent");
    assert!(!status.to_string().contains(TOKEN));
    bot.wait_for("setMySettings", |p| p["has_topics_enabled"] == true).await;
    bot.wait_for("getUpdates", |p| p["timeout"].as_u64().unwrap_or_default() > 0).await;

    let secret_dir = harness.home.path().join("secrets");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(secret_dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        let token_file = std::fs::read_dir(&secret_dir).unwrap().map(Result::unwrap)
            .find(|entry| std::fs::read_to_string(entry.path()).as_deref().ok() == Some(TOKEN)).unwrap();
        assert_eq!(token_file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    for entry in std::fs::read_dir(harness.home.path()).unwrap().map(Result::unwrap) {
        if entry.file_type().unwrap().is_file() {
            let bytes = std::fs::read(entry.path()).unwrap();
            assert!(!bytes.windows(TOKEN.len()).any(|part| part == TOKEN.as_bytes()));
        }
    }
    harness.stop().await;
}

//! The bot token is in every Bot API URL. This captures everything logged, at every level,
//! through success and failure, and looks for it. A test binary of its own, because the
//! subscriber is global.

mod support;

use std::{
    io::Write,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::json;
use support::{
    Harness,
    fake_provider::FakeProvider,
    fake_telegram::{FakeTelegram, TOKEN},
};
use tracing_subscriber::{EnvFilter, fmt::MakeWriter, util::SubscriberInitExt};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Log {
    type Writer = Log;
    fn make_writer(&'a self) -> Log {
        self.clone()
    }
}

#[tokio::test]
async fn the_token_is_never_logged() {
    let log = Log::default();
    // Everything, and by name the target that logs whole WebSocket frames, through the
    // subscriber the binaries use: what `RUST_LOG` could ask for at most.
    let filter = EnvFilter::new("trace,tungstenite::protocol=trace,tokio_tungstenite=trace");
    kiln_server::log_subscriber(filter, log.clone()).init();

    let bot = FakeTelegram::start().await;
    let harness = Harness::start_fake_in_with(
        tempfile::tempdir().unwrap(),
        &FakeProvider::default(),
        |options| {
            options.telegram.api_base = bot.base.clone();
            options.telegram.retry = Duration::from_millis(20);
        },
    )
    .await;
    let mut rpc = harness.rpc().await;
    rpc.ok("kiln.telegram.connect", json!({"token": TOKEN}))
        .await;
    bot.wait_for("getUpdates", |_| true).await;

    // A refused request, then a body that is not the Bot API's.
    for reply in [json!({"ok": false, "error_code": 500}), json!("nonsense")] {
        bot.fail("getUpdates", reply);
        let polls = bot.calls("getUpdates").len();
        while bot.calls("getUpdates").len() < polls + 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    // A connection that fails: the fake is gone, and the HTTP client's error names the URL.
    drop(bot);
    for _ in 0..1000 {
        let status = rpc.ok("kiln.telegram.status", json!({})).await;
        if status["problem"]
            .as_str()
            .is_some_and(|p| p.contains("Could not reach"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let error = rpc
        .call("kiln.telegram.configure", json!({"action": "beginPairing"}))
        .await
        .unwrap_err();
    assert!(!error.to_string().contains(TOKEN));
    harness.stop().await;

    let log = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(
        log.contains("Telegram polling is failing"),
        "nothing captured"
    );
    let leaks: Vec<_> = log.lines().filter(|line| line.contains(TOKEN)).collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
}

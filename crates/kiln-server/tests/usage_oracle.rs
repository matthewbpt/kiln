//! Captures the usage frames of a REAL T3 server (ignored by default; needs `~/.t3/bin/t3`):
//! the config's provider `usageLimits`, `server.getUsageSummary` and `server.refreshUsageRates`.
//! Usage files are read only when the account allows it, so the summary of a fresh base dir
//! lists `accessRequests` and reads nothing.
//!
//! `cargo test -p kiln-server --test usage_oracle -- --ignored --nocapture`
//!
//! Prints one JSON line per frame, for pasting into `docs/reference/fixtures/ws/oracle/usage.json`.

mod support;

use serde_json::{Value, json};
use support::oracle::{Oracle, t3_cli};

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_usage_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    let show = |label: &str, value: &Value| println!("{label}: {value}");

    let config = rpc.call("server.getConfig", json!({})).await;
    if let Ok(config) = &config {
        for provider in config["providers"].as_array().into_iter().flatten() {
            show(
                &format!("provider {}", provider["instanceId"]),
                &json!({"driver": provider["driver"], "usageLimits": provider["usageLimits"],
                        "enabled": provider["enabled"], "auth": provider["auth"]}),
            );
        }
    } else {
        show("getConfig", &json!(config));
    }
    show(
        "summary",
        &json!(
            rpc.call(
                "server.getUsageSummary",
                json!({"sinceDay": "2026-11-25", "untilDay": "2026-12-02",
                       "timeZone": "UTC", "awaitRefresh": true})
            )
            .await
        ),
    );
    show(
        "summary-hourly",
        &json!(
            rpc.call(
                "server.getUsageSummary",
                json!({"sinceDay": "2026-12-02", "untilDay": "2026-12-02",
                       "timeZone": "Europe/London", "resolution": "hour"})
            )
            .await
        ),
    );
    show(
        "summary-invalid-window",
        &json!(
            rpc.call(
                "server.getUsageSummary",
                json!({"sinceDay": "2026-12-03", "untilDay": "2026-12-02", "timeZone": "UTC"})
            )
            .await
        ),
    );
    show(
        "refreshRates",
        &json!(rpc.call("server.refreshUsageRates", json!({})).await),
    );
}

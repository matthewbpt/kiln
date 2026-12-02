//! The usage summary the server serves (`server.getUsageSummary`, `server.refreshUsageRates`),
//! checked against T3's schema and against the error frames a real server sent
//! (`fixtures/ws/oracle/usage.json`, captured by `usage_oracle.rs`).

mod support;

use kiln_server::usage::{Roots, SummaryInput, summarize};
use serde_json::{Value, json};
use support::{Harness, ws_schema_validator};

fn oracle_fixture() -> Value {
    let path = format!(
        "{}/../../docs/reference/fixtures/ws/oracle/usage.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn a_summary_of_real_shaped_transcripts_matches_t3s_schema() {
    let dir = tempfile::tempdir().unwrap();
    let roots = Roots {
        claude: dir.path().join("claude"),
        codex: dir.path().join("codex"),
    };
    std::fs::create_dir_all(roots.claude.join("p")).unwrap();
    std::fs::write(
        roots.claude.join("p/s.jsonl"),
        json!({"type": "assistant", "timestamp": "2026-12-02T10:00:00Z", "requestId": "r",
               "message": {"id": "m", "model": "claude-opus-5-5", "usage": {
                   "input_tokens": 3, "cache_read_input_tokens": 9455,
                   "cache_creation_input_tokens": 2338, "output_tokens": 6}}})
        .to_string(),
    )
    .unwrap();
    let summary = summarize(
        &roots,
        &SummaryInput {
            since_day: "2026-12-02".into(),
            until_day: "2026-12-02".into(),
            time_zone: "UTC".into(),
            resolution: None,
            since_time: None,
            until_time: None,
        },
    )
    .unwrap();
    assert!(
        ws_schema_validator("UsageSummary").is_valid(&summary),
        "{summary}"
    );
    // The captured real summary decodes with the same schema, so ours carries the same keys.
    let captured = &oracle_fixture()["summary"]["Ok"];
    assert!(ws_schema_validator("UsageSummary").is_valid(captured));
    let keys = |v: &Value| -> Vec<String> { v.as_object().unwrap().keys().cloned().collect() };
    let (ours, theirs) = (&summary["buckets"][0], &captured["buckets"][0]);
    for key in keys(theirs) {
        assert!(ours.get(&key).is_some(), "bucket key {key} missing: {ours}");
    }
    assert_eq!(keys(&summary["sources"][0]), keys(&captured["sources"][0]));
}

#[tokio::test]
async fn refresh_rates_and_bad_windows_answer_like_t3() {
    let fake = support::fake_provider::FakeProvider::new();
    let harness = Harness::start_fake(&fake).await;
    let mut rpc = harness.rpc().await;
    let pricing = rpc.ok("server.refreshUsageRates", json!({})).await;
    assert!(
        ws_schema_validator("UsagePricing").is_valid(&pricing),
        "{pricing}"
    );

    let captured = &oracle_fixture();
    let failure = rpc
        .call(
            "server.getUsageSummary",
            json!({"sinceDay": "2026-12-03", "untilDay": "2026-12-02", "timeZone": "UTC"}),
        )
        .await
        .unwrap_err();
    let real = &captured["invalidWindow"]["Err"];
    assert_eq!(failure, *real, "ours: {failure}");
}

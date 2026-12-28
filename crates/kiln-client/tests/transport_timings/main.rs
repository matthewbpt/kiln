//! How much slower the client is over WebSocket on loopback than over in-process channels (#152).
//!
//! The tests here only check that the measurement works. To take the timings:
//!
//! ```sh
//! cargo test --release -p kiln-client --test transport_timings -- --ignored --nocapture
//! ```
//!
//! That takes about five minutes and prints a Markdown table. Compare the two connections, not
//! one run with another: the machine's load, which the report includes, moves both.

#[allow(dead_code)]
#[path = "../../../kiln-server/tests/support/fake_provider.rs"]
mod fake_provider;
mod measure;
mod summary;
#[path = "../support/mod.rs"]
mod support;

use measure::{Connection, Sizes, measure};
use summary::Summary;

#[test]
fn a_summary_gives_the_median_the_95th_percentile_and_the_extremes() {
    let samples: Vec<f64> = (1..=20).rev().map(f64::from).collect();
    let summary = Summary::of(&samples);
    assert_eq!(summary.runs, 20);
    assert_eq!(summary.min, 1.0);
    assert_eq!(summary.median, 10.5);
    assert_eq!(summary.p95, 19.0);
    assert_eq!(summary.max, 20.0);
    assert_eq!(Summary::of(&[3.0, 1.0, 2.0]).median, 2.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_case_is_timed_over_both_connections_on_the_same_data() {
    let report = measure(&Sizes {
        runs: 2,
        threads: 6,
        large_thread_turns: vec![1, 3],
        streamed_updates: 5,
        ..Sizes::full()
    })
    .await;

    let names: Vec<_> = report.cases.iter().map(|case| case.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Thread list, from connecting",
            "Open a thread of 100 items",
            "Open a thread of 300 items",
            "Paced turn, delay of one update",
            "Unpaced turn, whole",
        ]
    );
    for case in &report.cases {
        for connection in Connection::BOTH {
            let samples = case.samples(connection);
            // Every update of the paced turn is a sample; a run of any other case is one.
            let expected = if case.name.starts_with("Paced") {
                10
            } else {
                2
            };
            assert_eq!(samples.len(), expected, "{} {connection:?}", case.name);
            assert!(samples.iter().all(|ms| *ms > 0.0), "{samples:?}");
        }
    }
    let text = report.to_string();
    assert!(text.contains("| Open a thread of 300 items |"), "{text}");
}

/// The measurement itself; see the top of this file.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes minutes; run it in a release build to measure"]
async fn timings() {
    if cfg!(debug_assertions) {
        panic!("measure a release build: add --release");
    }
    println!("{}", measure(&Sizes::full()).await);
}

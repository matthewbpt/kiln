//! `orchestration.searchThreads` on our server answers as the real T3 server did for the same
//! scenario (`docs/reference/fixtures/ws/search-threads-real-t3.json`, captured by
//! `real_t3::thread_search_answers_as_a_real_t3_server_does`).

mod support;

use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::supervisor::ConnectionState;
use serde_json::{Value, json};
use support::{TestServer, registry, wait_for};

fn fixture() -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/reference/fixtures/ws/search-threads-real-t3.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// What must agree: everything but the project's random id and message times.
fn comparable(answer: &Value) -> Value {
    let mut answer = answer.clone();
    if let Some(matches) = answer["matches"].as_array_mut() {
        // Our provider reports the unknown model in an assistant message; the real server's
        // failed run leaves none. That is run behaviour, not search.
        matches.retain(|item| {
            !item["messageId"]
                .as_str()
                .is_some_and(|id| id.starts_with("message:provider:"))
        });
        for item in matches {
            let created = item["messageCreatedAt"].as_str().unwrap_or_default();
            assert!(created.ends_with('Z') && created.len() == 24, "{created}");
            item["messageCreatedAt"] = json!("<time>");
            item["projectId"] = json!("<project>");
        }
    }
    answer
}

#[tokio::test]
async fn searches_messages_as_the_real_server_does() {
    let server = TestServer::start().await;
    let registry = registry();
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let client = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    support::search::seed(&client).await;
    let ours = support::search::answers(&client).await;
    let real = fixture();
    assert_eq!(ours.len(), real.len());
    for (ours, real) in ours.iter().zip(&real) {
        assert_eq!(ours["input"], real["input"]);
        // The installed t3 ignores `projectIds`; the reference source and we filter by them.
        if real["input"]["projectIds"].is_array() {
            assert_eq!(ours["answer"], json!({"matches": []}));
            continue;
        }
        assert_eq!(
            comparable(&ours["answer"]),
            comparable(&real["answer"]),
            "{}",
            real["input"]
        );
    }
}

#[tokio::test]
async fn opening_a_thread_from_search_remembers_the_query_as_the_real_server_does() {
    let server = TestServer::start().await;
    let registry = registry();
    let target =
        PairingTarget::from_host_and_code(&server.addr.to_string(), &server.pairing_code())
            .unwrap();
    let client = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
    support::search::seed(&client).await;
    // What the real server stored for these two opens (captured with real_t3): the query is
    // folded, the second open within ten minutes adds a pick but not an open.
    let first = support::search::open_from_search(&client, "  Fix  SIDEBAR ").await;
    assert_eq!(first["score"], 1);
    assert_eq!(
        first["picks"],
        json!([{"query": "fix sidebar", "at": first["openedAt"]}])
    );
    let second = support::search::open_from_search(&client, "cafe").await;
    assert_eq!(second["openedAt"], first["openedAt"]);
    assert_eq!(second["score"], 1);
    let queries: Vec<_> = second["picks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pick| pick["query"].as_str().unwrap())
        .collect();
    assert_eq!(queries, ["cafe", "fix sidebar"]);
    assert!(second["picks"][0]["at"].as_i64().unwrap() >= first["openedAt"].as_i64().unwrap());
}

//! Access requests (Kiln-only): A asks B to be linked, B's user approves or denies, and an
//! approval links A to B at the access B's user chose, with no pairing code carried by hand.
//! Off by default, private sources only, rate-limited, expiring, never approved by itself.

mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::peers::*;

const ROUTE: &str = "/api/kiln/peer-link/access-requests";

async fn allow(env: &mut Env) {
    env.rpc
        .ok("kiln.accessRequests.setEnabled", json!({"enabled": true}))
        .await;
}

/// B's next snapshot with a waiting request; returns it.
async fn waiting(b: &mut Env, stream: u64) -> Value {
    let snapshot = b
        .rpc
        .next_matching(stream, |s| {
            s["incoming"]
                .as_array()
                .is_some_and(|i| i.iter().any(|r| r["status"] == "pending"))
        })
        .await;
    snapshot["incoming"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["status"] == "pending")
        .unwrap()
        .clone()
}

/// A's outgoing request once it is no longer pending and every part asked for has settled.
async fn settled(a: &mut Env, stream: u64) -> Value {
    let snapshot = a
        .rpc
        .next_matching(stream, |s| {
            s["outgoing"].as_array().is_some_and(|o| {
                o.iter().any(|r| {
                    r["status"] != "pending"
                        && r["parts"]
                            .as_object()
                            .is_none_or(|parts| parts.values().all(|p| p["status"] != "pending"))
                })
            })
        })
        .await;
    snapshot["outgoing"][0].clone()
}

#[tokio::test]
async fn an_approved_request_links_the_asking_machine_at_the_access_chosen_there() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let (a_env, b_env) = (a.environment_id().await, b.environment_id().await);

    // Discovery sees Kiln, not yet taking requests.
    let info: Value = reqwest::get(b.harness.url(ROUTE))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        info,
        json!({"kiln": true, "acceptsAccessRequests": false, "version": 2})
    );
    allow(&mut b).await;
    let b_stream = b
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    let a_stream = a
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;

    a.rpc
        .ok(
            "kiln.accessRequests.request",
            json!({"url": b.harness.base, "environmentId": b_env, "access": "full-access"}),
        )
        .await;
    let request = waiting(&mut b, b_stream).await;
    assert_eq!(request["environmentId"], a_env);
    assert_eq!(request["requestedAccess"], "full-access");
    assert_eq!(request["sourceAddress"], "127.0.0.1");
    assert!(request.get("pollToken").is_none(), "{request}");
    // Nothing is linked until the user answers.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        a.rpc.ok("peerLinks.list", json!({})).await["links"],
        json!([])
    );

    // The user here lowers it to read-only and approves.
    b.rpc
        .ok(
            "kiln.accessRequests.answer",
            json!({"requestId": request["requestId"], "approve": true, "access": "read-only"}),
        )
        .await;
    let outgoing = settled(&mut a, a_stream).await;
    assert_eq!(outgoing["status"], "linked", "{outgoing}");
    let links = a.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(links["links"][0]["environmentId"], b_env);
    assert_eq!(links["links"][0]["access"], "read-only");

    // Answered once.
    let again = b
        .rpc
        .call(
            "kiln.accessRequests.answer",
            json!({"requestId": request["requestId"], "approve": false}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        again["cause"][0]["error"]["reason"], "already_answered",
        "{again}"
    );
}

/// The server that asked fetches the answer, and only it can.
#[tokio::test]
async fn a_request_is_work_for_the_server_that_asked_until_it_is_answered() {
    use kiln_server::control::{self, Reply, Request, Work};
    let work =
        async |env: &Env| match control::request(env.harness.home.path(), &Request::Work).await {
            Ok(Reply::Work(work)) => work,
            other => panic!("{other:?}"),
        };
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    allow(&mut b).await;
    let stream = b
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    let ask = json!({"url": b.harness.base, "access": "auto"});
    a.rpc.ok("kiln.accessRequests.request", ask).await;

    let waits = Work {
        access_requests: 1,
        ..Work::default()
    };
    assert_eq!(work(&a).await, waits);

    let request = waiting(&mut b, stream).await;
    let deny = json!({"requestId": request["requestId"], "approve": false});
    b.rpc.ok("kiln.accessRequests.answer", deny).await;
    for _ in 0..400 {
        if work(&a).await.is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{:?}", work(&a).await);
}

#[tokio::test]
async fn a_denied_request_links_nothing() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    allow(&mut b).await;
    let b_stream = b
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    let a_stream = a
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    a.rpc
        .ok(
            "kiln.accessRequests.request",
            json!({"url": b.harness.base, "access": "auto"}),
        )
        .await;
    let request = waiting(&mut b, b_stream).await;
    b.rpc
        .ok(
            "kiln.accessRequests.answer",
            json!({"requestId": request["requestId"], "approve": false}),
        )
        .await;
    assert_eq!(settled(&mut a, a_stream).await["status"], "denied");
    assert_eq!(
        a.rpc.ok("peerLinks.list", json!({})).await["links"],
        json!([])
    );
}

#[tokio::test]
async fn an_unanswered_request_expires() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start_with("project-b", |options| {
        options.access_request_ttl = Duration::from_millis(400);
    })
    .await;
    allow(&mut b).await;
    let a_stream = a
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    a.rpc
        .ok(
            "kiln.accessRequests.request",
            json!({"url": b.harness.base, "access": "auto"}),
        )
        .await;
    assert_eq!(settled(&mut a, a_stream).await["status"], "expired");
    let b_stream = b
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    let snapshot = b.rpc.next(b_stream).await;
    assert_eq!(snapshot["incoming"][0]["status"], "expired", "{snapshot}");
}

#[tokio::test]
async fn requests_are_refused_while_off_and_limited_per_address_and_in_number() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let post = |b: &Env| {
        reqwest::Client::new()
            .post(b.harness.url(ROUTE))
            .json(&json!({"environmentId": "env-x", "label": "X", "requestedAccess": "auto"}))
            .send()
    };
    // Off by default.
    let off = post(&b).await.unwrap();
    assert_eq!(off.status(), 403);
    let body: Value = off.json().await.unwrap();
    assert_eq!(body["error"], "access_requests_off");
    let refused = a
        .rpc
        .call(
            "kiln.accessRequests.request",
            json!({"url": b.harness.base, "access": "auto"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused["cause"][0]["error"]["reason"], "access_requests_off",
        "{refused}"
    );

    allow(&mut b).await;
    // A browser page never asks.
    let from_page = reqwest::Client::new()
        .post(b.harness.url(ROUTE))
        .header("origin", "https://evil.example")
        .json(&json!({"environmentId": "env-x", "label": "X", "requestedAccess": "auto"}))
        .send()
        .await
        .unwrap();
    assert_eq!(from_page.status(), 403);
    // At most five waiting, and five from one address.
    for _ in 0..5 {
        assert_eq!(post(&b).await.unwrap().status(), 200);
    }
    let sixth = post(&b).await.unwrap();
    assert_eq!(sixth.status(), 429);
    // A poll needs the request's own token.
    let stranger = reqwest::Client::new()
        .get(b.harness.url(&format!("{ROUTE}/whatever")))
        .bearer_auth("guess")
        .send()
        .await
        .unwrap();
    assert_eq!(stranger.status(), 404);
}

#[tokio::test]
async fn a_request_for_the_app_and_both_links_is_approved_part_by_part_as_narrowed_there() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let (a_env, b_env) = (a.environment_id().await, b.environment_id().await);
    allow(&mut b).await;
    let b_stream = b
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    let a_stream = a
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    a.rpc
        .ok(
            "kiln.accessRequests.request",
            json!({"url": b.harness.base, "environmentId": b_env, "parts": {
                "environment": {"access": "full-access"},
                "link": {"access": "full-access"},
                "linkBack": {"access": "auto"},
            }}),
        )
        .await;

    // B's user sees exactly what is asked for.
    let request = waiting(&mut b, b_stream).await;
    assert_eq!(
        request["parts"],
        json!({"environment": {"access": "full-access"}, "link": {"access": "full-access"},
               "linkBack": {"access": "auto"}})
    );
    // And narrows it: the app may only look, A's agents get auto, and B links back at auto.
    // Asking for more than was asked is cut down to it.
    b.rpc
        .ok(
            "kiln.accessRequests.answer",
            json!({"requestId": request["requestId"], "approve": true, "parts": {
                "environment": {"access": "read-only"},
                "link": {"access": "auto"},
                "linkBack": {"access": "full-access"},
            }}),
        )
        .await;

    let outgoing = settled(&mut a, a_stream).await;
    assert_eq!(outgoing["status"], "linked", "{outgoing}");
    assert_eq!(outgoing["parts"]["link"]["status"], "done", "{outgoing}");
    assert_eq!(
        outgoing["parts"]["linkBack"]["status"], "done",
        "{outgoing}"
    );
    assert_eq!(
        outgoing["parts"]["environment"]["status"], "ready",
        "{outgoing}"
    );
    assert!(outgoing.get("credential").is_none(), "{outgoing}");

    // A → B at the narrowed access.
    let links = a.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(links["links"][0]["environmentId"], b_env);
    assert_eq!(links["links"][0]["access"], "auto");
    // B → A, linked back over a link below full access because B's user approved it, at the
    // access A asked for (B cannot raise it).
    let back = b.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(back["links"][0]["environmentId"], a_env, "{back}");
    assert_eq!(back["links"][0]["access"], "auto");

    // The app on A collects the client pairing once, and pairs with it at read-only scopes.
    let client = a
        .rpc
        .ok(
            "kiln.accessRequests.collect",
            json!({"requestId": outgoing["requestId"]}),
        )
        .await;
    assert_eq!(client["environmentId"], b_env);
    assert_eq!(client["access"], "read-only");
    let token = b
        .harness
        .exchange(client["credential"].as_str().unwrap())
        .await;
    let session: Value = reqwest::Client::new()
        .get(b.harness.url("/api/auth/session"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let scopes: Vec<&str> = session["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(scopes.contains(&"orchestration:read"), "{scopes:?}");
    assert!(!scopes.contains(&"orchestration:operate"), "{scopes:?}");
    assert!(!scopes.contains(&"access:write"), "{scopes:?}");
    let again = a
        .rpc
        .call(
            "kiln.accessRequests.collect",
            json!({"requestId": outgoing["requestId"]}),
        )
        .await
        .unwrap_err();
    assert_eq!(again["cause"][0]["error"]["reason"], "not_found", "{again}");

    // B's list says the request was collected and linked back.
    let snapshot = b
        .rpc
        .next_matching(b_stream, |s| {
            s["incoming"][0]["collected"] == true && s["incoming"][0]["linkedBack"] == true
        })
        .await;
    assert_eq!(snapshot["incoming"][0]["status"], "approved");
}

#[tokio::test]
async fn parts_left_unticked_there_are_not_granted() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let b_env = b.environment_id().await;
    allow(&mut b).await;
    let b_stream = b
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    let a_stream = a
        .rpc
        .subscribe("kiln.accessRequests.subscribe", json!({}))
        .await;
    a.rpc
        .ok(
            "kiln.accessRequests.request",
            json!({"url": b.harness.base, "environmentId": b_env, "parts": {
                "environment": {"access": "auto"},
                "link": {"access": "auto"},
                "linkBack": {"access": "auto"},
            }}),
        )
        .await;
    let request = waiting(&mut b, b_stream).await;
    // Only the app; no links either way.
    b.rpc
        .ok(
            "kiln.accessRequests.answer",
            json!({"requestId": request["requestId"], "approve": true, "parts": {
                "environment": {"access": "auto"},
            }}),
        )
        .await;
    let outgoing = settled(&mut a, a_stream).await;
    assert_eq!(outgoing["status"], "approved", "{outgoing}");
    assert_eq!(outgoing["parts"]["environment"]["status"], "ready");
    assert_eq!(outgoing["parts"]["link"]["status"], "denied");
    assert_eq!(outgoing["parts"]["linkBack"]["status"], "denied");
    assert_eq!(
        a.rpc.ok("peerLinks.list", json!({})).await["links"],
        json!([])
    );
    assert_eq!(
        b.rpc.ok("peerLinks.list", json!({})).await["links"],
        json!([])
    );
}

#[tokio::test]
async fn a_link_session_with_no_approval_still_cannot_ask_to_be_linked_back_below_full_access() {
    // The allowance an approval leaves is for that machine only: a different link below full
    // access is refused as before.
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let linked = link(&mut a, &b, kiln_protocol::peer::McpClientAccess::Auto).await;
    let back = a
        .rpc
        .ok(
            "kiln.peerLinks.linkBack",
            json!({"environmentId": linked["environmentId"], "access": "auto"}),
        )
        .await;
    assert_eq!(back["reason"], "link_access", "{back}");
    assert_eq!(
        b.rpc.ok("peerLinks.list", json!({})).await["links"],
        json!([])
    );
}

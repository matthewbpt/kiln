//! "Link both ways" (Kiln-only): once A links to B, A asks B over the new link to link back to A
//! with a pairing code A minted for itself (`kiln.peerLinks.linkBack` on A, `POST
//! /api/kiln/peer-link/link-back` on B). B accepts only a full-access link's own session while
//! Linked environments is on there. A peer without the route (real T3) keeps the one-way link.

mod support;

use kiln_protocol::peer::McpClientAccess;
use serde_json::json;
use support::peers::*;

#[tokio::test]
async fn linking_back_makes_the_link_the_other_way_at_the_access_chosen_for_it() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let a_env = a.environment_id().await;
    let linked = link(&mut a, &b, McpClientAccess::FullAccess).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();

    let back = a
        .rpc
        .ok(
            "kiln.peerLinks.linkBack",
            json!({"environmentId": b_env, "access": "auto"}),
        )
        .await;
    assert_eq!(back["type"], "linked", "{back}");
    assert_eq!(back["link"]["environmentId"], a_env);
    assert_eq!(back["link"]["access"], "auto");

    // B now holds a link to A, at the access A chose for it.
    let links = b.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(links["links"][0]["environmentId"], a_env);
    assert_eq!(links["links"][0]["access"], "auto");
    assert_eq!(links["links"][0]["status"], "reachable");
    // And B's agents can work on A through it.
    let mut agent = b.agent("project-b", "full-access").await;
    let projects = agent
        .tool("t3_project_list", json!({"environmentId": a_env}))
        .await
        .unwrap();
    assert_eq!(projects["projects"][0]["id"], "project-a");

    // Asking again changes nothing: B keeps the link it has.
    let again = a
        .rpc
        .ok(
            "kiln.peerLinks.linkBack",
            json!({"environmentId": b_env, "access": "read-only"}),
        )
        .await;
    assert_eq!(again["type"], "linked", "{again}");
    assert_eq!(again["link"]["access"], "auto");
}

#[tokio::test]
async fn a_link_below_full_access_cannot_ask_to_be_linked_back() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let linked = link(&mut a, &b, McpClientAccess::Auto).await;
    let back = a
        .rpc
        .ok(
            "kiln.peerLinks.linkBack",
            json!({"environmentId": linked["environmentId"], "access": "auto"}),
        )
        .await;
    assert_eq!(back["type"], "unsupported", "{back}");
    assert_eq!(back["reason"], "link_access");
    assert!(
        back["message"]
            .as_str()
            .unwrap()
            .contains("needs a Full access link"),
        "{back}"
    );
    let links = b.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(links["links"], json!([]));
}

#[tokio::test]
async fn a_peer_without_link_back_keeps_the_one_way_link_and_says_so() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start_with("project-b", |options| options.kiln_peer_extensions = false).await;
    let linked = link(&mut a, &b, McpClientAccess::FullAccess).await;
    let back = a
        .rpc
        .ok(
            "kiln.peerLinks.linkBack",
            json!({"environmentId": linked["environmentId"], "access": "auto"}),
        )
        .await;
    assert_eq!(back["type"], "unsupported", "{back}");
    assert_eq!(back["reason"], "version");
    assert_eq!(
        back["message"],
        "The other machine doesn't support linking back; link it from there."
    );
    // The link this way stands.
    let links = a.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(links["links"][0]["environmentId"], linked["environmentId"]);
    let links = b.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(links["links"], json!([]));
}

#[tokio::test]
async fn link_back_is_refused_while_linked_environments_is_off_there() {
    let mut a = Env::start("project-a").await;
    let mut b = Env::start("project-b").await;
    let linked = link(&mut a, &b, McpClientAccess::FullAccess).await;
    b.rpc
        .ok(
            "server.updateSettings",
            json!({"patch": {"linkedEnvironmentsEnabled": false}}),
        )
        .await;
    let back = a
        .rpc
        .ok(
            "kiln.peerLinks.linkBack",
            json!({"environmentId": linked["environmentId"], "access": "auto"}),
        )
        .await;
    assert_eq!(back["type"], "unsupported", "{back}");
    assert_eq!(back["reason"], "disabled");

    // The route itself admits only a link's own session.
    let anonymous = reqwest::Client::new()
        .post(b.harness.url("/api/kiln/peer-link/link-back"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
}

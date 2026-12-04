//! `t3_environment_link`: an agent asks the user to link another machine. The thread shows a
//! `link_request` card, a client answers it through `peerLinks.answerRequest` (with a pairing code
//! that goes straight to the link, a link already made, or a decline), and the agent hears the
//! outcome as a notification message (`PeerLinkRequests.ts`).

mod support;

use kiln_protocol::peer::McpClientAccess;
use serde_json::{Value, json};
use support::fake_provider::*;
use support::peers::*;

/// An agent in a thread whose turn stays running, and the thread.
async fn asking_agent(env: &mut Env) -> (Mcp, String) {
    env.fake.script(|ctx| hold_at(ctx, "finish", "working"));
    env.agent_thread("project-a", "full-access").await
}

fn cards(projection: &Value) -> Vec<Value> {
    projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "link_request")
        .cloned()
        .collect()
}

fn message(projection: &Value, id: &str) -> Option<Value> {
    projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id)
        .cloned()
}

#[tokio::test]
async fn an_agent_asks_the_user_links_with_a_pairing_code_and_the_agent_hears_it() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let (mut agent, thread) = asking_agent(&mut a).await;

    let ask = json!({"reason": "To run the tests on Linux", "hint": "linux",
                     "requestedAccess": "auto", "clientRequestId": "link-1"});
    let pending = agent
        .tool("t3_environment_link", ask.clone())
        .await
        .unwrap();
    assert_eq!(pending["status"], "pending");
    let card_id = pending["turnItemId"].as_str().unwrap().to_owned();
    assert!(
        card_id.starts_with(&format!("turn-item:link-request:{thread}:")),
        "{card_id}"
    );
    assert!(card_id.ends_with(":link-1"), "{card_id}");

    let projection = a.until(&thread, |p| !cards(p).is_empty()).await;
    let card = &cards(&projection)[0];
    assert_eq!(card["status"], "waiting");
    assert_eq!(card["linkStatus"], "pending");
    assert_eq!(card["reason"], "To run the tests on Linux");
    assert_eq!(card["hint"], "linux");
    assert_eq!(card["requestedAccess"], "auto");
    assert_eq!(card["title"], "Link an environment");

    // A retry with the same clientRequestId finds the same card.
    let retry = agent
        .tool("t3_environment_link", ask.clone())
        .await
        .unwrap();
    assert_eq!(retry, json!({"status": "pending", "turnItemId": card_id}));

    let code = b.link_code(McpClientAccess::Auto);
    let answered = a
        .rpc
        .ok(
            "peerLinks.answerRequest",
            json!({"threadId": thread, "turnItemId": card_id,
                   "answer": {"type": "link", "urls": [b.harness.base], "access": "auto",
                              "pairingCode": code}}),
        )
        .await;
    assert_eq!(answered, Value::Null);

    let links = a.rpc.ok("peerLinks.list", json!({})).await;
    let b_env = b.environment_id().await;
    assert_eq!(links["links"][0]["environmentId"], b_env);
    assert_eq!(links["links"][0]["access"], "auto");

    let wake_id = format!("message:link-request:{card_id}");
    let projection = a.until(&thread, |p| message(p, &wake_id).is_some()).await;
    let card = &cards(&projection)[0];
    assert_eq!(card["linkStatus"], "linked");
    assert_eq!(card["status"], "completed");
    assert_eq!(card["linkedEnvironmentId"], b_env);
    assert_eq!(card["linkedAccess"], "auto");
    let label = card["linkedLabel"].as_str().unwrap().to_owned();
    let wake = message(&projection, &wake_id).unwrap();
    assert_eq!(
        wake["text"],
        format!(
            "The user linked {label} with auto access. Pass environmentId {b_env} to act there."
        )
    );
    assert_eq!(
        wake["notification"],
        json!({"source": {"kind": "background_task"}, "outcome": "completed",
               "summary": format!("Linked {label}")})
    );
    assert!(
        !projection.to_string().contains(&code),
        "the pairing code never enters the thread"
    );

    // The retry now hears the outcome; asking for the linked machine needs no card.
    let retry = agent.tool("t3_environment_link", ask).await.unwrap();
    assert_eq!(
        retry,
        json!({"status": "linked", "environmentId": b_env, "label": label, "access": "auto"})
    );
    let direct = agent
        .tool("t3_environment_link", json!({"environmentId": b_env}))
        .await
        .unwrap();
    assert_eq!(direct["status"], "linked");

    // An answered card cannot be answered again.
    let again = a
        .rpc
        .call(
            "peerLinks.answerRequest",
            json!({"threadId": thread, "turnItemId": card_id, "answer": {"type": "decline"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        again["cause"][0]["error"],
        json!({"_tag": "PeerLinkRequestError", "reason": "already_answered"}),
        "{again}"
    );
    a.fake.release("finish");
}

#[tokio::test]
async fn a_declined_card_tells_the_agent_and_links_nothing() {
    let mut a = Env::start("project-a").await;
    let (mut agent, thread) = asking_agent(&mut a).await;
    let pending = agent
        .tool(
            "t3_environment_link",
            json!({"url": "http://127.0.0.1:9", "reason": "Deploy"}),
        )
        .await
        .unwrap();
    let card_id = pending["turnItemId"].as_str().unwrap().to_owned();
    a.rpc
        .ok(
            "peerLinks.answerRequest",
            json!({"threadId": thread, "turnItemId": card_id, "answer": {"type": "decline"}}),
        )
        .await;
    let wake_id = format!("message:link-request:{card_id}");
    let projection = a.until(&thread, |p| message(p, &wake_id).is_some()).await;
    assert_eq!(cards(&projection)[0]["linkStatus"], "declined");
    assert_eq!(cards(&projection)[0]["title"], "http://127.0.0.1:9");
    assert_eq!(
        message(&projection, &wake_id).unwrap()["text"],
        "The user declined to link http://127.0.0.1:9."
    );
    let links = a.rpc.ok("peerLinks.list", json!({})).await;
    assert_eq!(links["links"], json!([]));
    a.fake.release("finish");
}

#[tokio::test]
async fn a_refused_pairing_code_fails_the_card_and_use_existing_answers_with_a_link() {
    let mut a = Env::start("project-a").await;
    let b = Env::start("project-b").await;
    let (mut agent, thread) = asking_agent(&mut a).await;

    let first = agent
        .tool("t3_environment_link", json!({"reason": "One"}))
        .await
        .unwrap()["turnItemId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.rpc
        .ok(
            "peerLinks.answerRequest",
            json!({"threadId": thread, "turnItemId": first,
                   "answer": {"type": "link", "urls": [b.harness.base], "access": "auto",
                              "pairingCode": "not-a-code"}}),
        )
        .await;
    let wake = format!("message:link-request:{first}");
    let projection = a.until(&thread, |p| message(p, &wake).is_some()).await;
    assert_eq!(cards(&projection)[0]["linkStatus"], "failed");
    assert_eq!(cards(&projection)[0]["status"], "failed");
    let text = message(&projection, &wake).unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.starts_with("Linking a machine failed: "), "{text}");
    assert!(
        text.ends_with(". Call t3_environment_link again if the user still wants it."),
        "{text}"
    );

    // Linked meanwhile from Settings: the user answers the next card with that link.
    let linked = link(&mut a, &b, McpClientAccess::ReadOnly).await;
    let b_env = linked["environmentId"].as_str().unwrap().to_owned();
    let second = agent
        .tool("t3_environment_link", json!({"reason": "Two"}))
        .await
        .unwrap()["turnItemId"]
        .as_str()
        .unwrap()
        .to_owned();
    a.rpc
        .ok(
            "peerLinks.answerRequest",
            json!({"threadId": thread, "turnItemId": second,
                   "answer": {"type": "use-existing", "environmentId": b_env}}),
        )
        .await;
    let wake = format!("message:link-request:{second}");
    let projection = a.until(&thread, |p| message(p, &wake).is_some()).await;
    let card = cards(&projection)
        .into_iter()
        .find(|c| c["id"] == second)
        .unwrap();
    assert_eq!(card["linkStatus"], "linked");
    assert_eq!(card["linkedAccess"], "read-only");

    // Unknown cards are not found.
    let missing = a
        .rpc
        .call(
            "peerLinks.answerRequest",
            json!({"threadId": thread, "turnItemId": "turn-item:nope", "answer": {"type": "decline"}}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        missing["cause"][0]["error"]["reason"], "not_found",
        "{missing}"
    );
    a.fake.release("finish");
}

#[tokio::test]
async fn asking_with_both_an_id_and_an_address_is_refused() {
    let mut a = Env::start("project-a").await;
    let (mut agent, _thread) = asking_agent(&mut a).await;
    let both = agent
        .tool(
            "t3_environment_link",
            json!({"environmentId": "env-x", "url": "http://127.0.0.1:9"}),
        )
        .await
        .unwrap_err();
    assert_eq!(both["code"], "invalid_request");

    a.fake.release("finish");
}

//! Linking two environments this client holds sessions on, both ways, with T3 wire only: a code
//! minted on the machine linked to with the client's session there, then `peerLinks.link` on the
//! other (T3's `linkWithMintedCode`). One server runs without Kiln's extensions, standing in for
//! a real T3 server, to show nothing Kiln-only is needed.

mod support;

use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::peer_links::{
    LinkTarget, LinkWithCodeError, link_with_minted_code, reachable_urls, session_scopes,
};
use kiln_client::supervisor::ConnectionState;
use kiln_protocol::auth::AuthScope;
use kiln_protocol::peer::McpClientAccess;
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use serde_json::json;
use support::{TestServer, registry, wait_for};

fn target(client: &kiln_client::environment::EnvironmentClient) -> LinkTarget<'_> {
    LinkTarget {
        client,
        environment_id: client.environment_id(),
        label: client.record().label,
        urls: reachable_urls(client, &[]),
    }
}

async fn linked_server(t3_only: bool) -> TestServer {
    TestServer::start_tweaked(
        |options| {
            options.linked_environments = true;
            options.kiln_peer_extensions = !t3_only;
        },
        |_| {},
    )
    .await
}

fn code(server: &TestServer, scopes: Option<Vec<AuthScope>>) -> String {
    issue_pairing_credential(
        server.home.path(),
        PairingOptions {
            label: Some("client test".into()),
            scopes,
            ..PairingOptions::default()
        },
    )
    .unwrap()
    .credential
}

#[tokio::test]
async fn a_client_on_both_machines_links_them_both_ways_with_t3_wire_only() {
    let kiln = linked_server(false).await;
    let t3 = linked_server(true).await;
    let registry = registry();
    let identity = ClientIdentity::default();
    let here = registry
        .pair(
            &PairingTarget::from_host_and_code(&kiln.base_url(), &code(&kiln, None)).unwrap(),
            &identity,
        )
        .await
        .unwrap();
    let there = registry
        .pair(
            &PairingTarget::from_host_and_code(&t3.base_url(), &code(&t3, None)).unwrap(),
            &identity,
        )
        .await
        .unwrap();
    for client in [&here, &there] {
        wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
        wait_for(client.config(), |c| c.is_some()).await;
    }
    let scopes = session_scopes(&there).await.unwrap();
    assert!(scopes.contains(&AuthScope::AccessWrite));
    assert!(scopes.contains(&AuthScope::ProvidersManage));

    // Agents here can use it: the code is minted on the T3 stand-in, the link made here.
    let forward = link_with_minted_code(&here, target(&there), McpClientAccess::Auto)
        .await
        .unwrap();
    assert_eq!(forward["environmentId"], there.environment_id());
    assert_eq!(forward["access"], "auto");
    // Its agents can use this machine: minted here, linked there.
    let reverse = link_with_minted_code(&there, target(&here), McpClientAccess::ReadOnly)
        .await
        .unwrap();
    assert_eq!(reverse["environmentId"], here.environment_id());
    assert_eq!(reverse["access"], "read-only");

    let listed = there.call("peerLinks.list", json!({})).await.unwrap();
    assert_eq!(listed["links"][0]["environmentId"], here.environment_id());
    assert_eq!(listed["links"][0]["status"], "reachable");
    let listed = here.call("peerLinks.list", json!({})).await.unwrap();
    assert_eq!(listed["links"][0]["environmentId"], there.environment_id());
}

#[tokio::test]
async fn a_session_that_cannot_create_pairing_codes_says_so_and_links_nothing() {
    let here_server = linked_server(false).await;
    let there_server = linked_server(false).await;
    let registry = registry();
    let identity = ClientIdentity::default();
    let here = registry
        .pair(
            &PairingTarget::from_host_and_code(&here_server.base_url(), &code(&here_server, None))
                .unwrap(),
            &identity,
        )
        .await
        .unwrap();
    // Only allowed to read and run threads there.
    let there = registry
        .pair(
            &PairingTarget::from_host_and_code(
                &there_server.base_url(),
                &code(
                    &there_server,
                    Some(vec![
                        AuthScope::OrchestrationRead,
                        AuthScope::OrchestrationOperate,
                    ]),
                ),
            )
            .unwrap(),
            &identity,
        )
        .await
        .unwrap();
    for client in [&here, &there] {
        wait_for(client.connection_state(), |s| *s == ConnectionState::Ready).await;
        wait_for(client.config(), |c| c.is_some()).await;
    }
    let scopes = session_scopes(&there).await.unwrap();
    assert!(!scopes.contains(&AuthScope::AccessWrite), "{scopes:?}");
    assert!(!scopes.contains(&AuthScope::ProvidersManage), "{scopes:?}");
    let error = link_with_minted_code(
        &here,
        LinkTarget {
            client: &there,
            environment_id: there.environment_id(),
            label: "There".into(),
            urls: reachable_urls(&there, &[]),
        },
        McpClientAccess::Auto,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error,
        LinkWithCodeError::NoCode(
            "Your session there cannot create pairing codes. Paste a code from there instead."
                .into()
        )
    );
    let listed = here.call("peerLinks.list", json!({})).await.unwrap();
    assert_eq!(listed["links"], json!([]));
}

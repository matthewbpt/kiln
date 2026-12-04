//! The `peerLinks.*` WebSocket RPCs a client uses to manage this environment's links.

use std::sync::Arc;

use futures::StreamExt;
use kiln_protocol::auth::AuthScope;
use kiln_protocol::peer::{PeerLinkCreateInput, PeerLinkError, PeerLinkRemoveInput};
use serde::Deserialize;

use super::client_pairing::PairingFor;
use super::links::PeerLinks;
use super::relay::{PeerThreadRelay, ThreadReadError};
use crate::rpc::{Registry, RpcError, RpcResult};

/// What the pairing is named after on the linked environment. (The session carries no client
/// name here yet; upstream reads it from the client's Connections entry.)
const CLIENT_LABEL: &str = "T3 Code client";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairClientInput {
    environment_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairLinkInput {
    environment_id: String,
    access: kiln_protocol::peer::McpClientAccess,
}

#[derive(Deserialize)]
struct Empty(#[allow(dead_code)] serde_json::Value);

fn fail<T>(error: PeerLinkError) -> RpcResult<T> {
    Err(RpcError::Fail(error.to_json()))
}

/// `peerLinks.list` (`access:read`), `.names` (`orchestration:read`), `.link` and `.unlink`
/// (`access:write`), with upstream's payloads and results.
pub(crate) fn register(registry: &mut Registry, links: Arc<PeerLinks>) {
    let list = links.clone();
    registry.register_unary(
        "peerLinks.list",
        AuthScope::AccessRead,
        move |_, _: Empty| {
            let links = list.clone();
            async move {
                match links.list().await {
                    Ok(links) => Ok(serde_json::json!({"links": links})),
                    Err(error) => fail(error),
                }
            }
        },
    );
    let names = links.clone();
    registry.register_unary(
        "peerLinks.names",
        AuthScope::OrchestrationRead,
        move |_, _: Empty| {
            let links = names.clone();
            async move {
                match links.names() {
                    Ok(links) => Ok(serde_json::json!({"links": links})),
                    Err(error) => fail(error),
                }
            }
        },
    );
    let link = links.clone();
    registry.register_unary(
        "peerLinks.link",
        AuthScope::AccessWrite,
        move |_, input: PeerLinkCreateInput| {
            let links = link.clone();
            async move {
                match links.link(&input).await {
                    Ok(link) => Ok(serde_json::to_value(link).expect("a link encodes")),
                    Err(error) => fail(error),
                }
            }
        },
    );
    let pair_client = links.clone();
    registry.register_unary(
        "peerLinks.pairClient",
        AuthScope::AccessWrite,
        move |ctx, input: PairClientInput| {
            let links = pair_client.clone();
            async move {
                // Never more than the client holds, nor more than a pairing grants.
                let scopes = ctx.session.scopes.clone();
                links
                    .request_pairing(
                        &input.environment_id,
                        CLIENT_LABEL,
                        PairingFor::Client { scopes },
                    )
                    .await
                    .or_else(fail)
            }
        },
    );
    let pair_link = links.clone();
    registry.register_unary(
        "peerLinks.pairLink",
        AuthScope::AccessWrite,
        move |ctx, input: PairLinkInput| {
            let links = pair_link.clone();
            async move {
                // Handing out access takes holding it: the caller gets back a credential it can
                // spend itself.
                ctx.require_scopes(input.access.scopes())?;
                links
                    .request_pairing(
                        &input.environment_id,
                        CLIENT_LABEL,
                        PairingFor::Link {
                            access: input.access,
                        },
                    )
                    .await
                    .or_else(fail)
            }
        },
    );
    registry.register_unary(
        "peerLinks.unlink",
        AuthScope::AccessWrite,
        move |_, input: PeerLinkRemoveInput| {
            let links = links.clone();
            async move {
                match links.unlink(&input.environment_id).await {
                    Ok(result) => Ok(serde_json::to_value(result).expect("a result encodes")),
                    Err(error) => fail(error),
                }
            }
        },
    );
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadInput {
    environment_id: String,
    thread_id: String,
    cursor: Option<String>,
    item_id: Option<String>,
}

fn read_fail(error: ThreadReadError) -> RpcError {
    RpcError::Fail(error.to_json())
}

/// `peerLinks.subscribeThread`, `.threadHistoryPage` and `.threadItem` (`orchestration:read`):
/// a linked environment's thread, relayed to a client of this one.
pub(crate) fn register_relay(registry: &mut Registry, relay: Arc<PeerThreadRelay>) {
    let r = relay.clone();
    registry.register_stream(
        "peerLinks.subscribeThread",
        AuthScope::OrchestrationRead,
        move |_, input: ThreadInput| {
            r.clone()
                .subscribe(input.environment_id, input.thread_id)
                .map(|item| item.map_err(read_fail))
        },
    );
    let r = relay.clone();
    registry.register_unary(
        "peerLinks.threadHistoryPage",
        AuthScope::OrchestrationRead,
        move |_, input: ThreadInput| {
            let relay = r.clone();
            async move {
                let cursor = input.cursor.unwrap_or_default();
                relay
                    .history_page(&input.environment_id, &input.thread_id, &cursor)
                    .await
                    .map_err(read_fail)
            }
        },
    );
    registry.register_unary(
        "peerLinks.threadItem",
        AuthScope::OrchestrationRead,
        move |_, input: ThreadInput| {
            let relay = relay.clone();
            async move {
                let item = input.item_id.unwrap_or_default();
                relay
                    .item(&input.environment_id, &input.thread_id, &item)
                    .await
                    .map_err(read_fail)
            }
        },
    );
}

/// `peerLinks.answerRequest` (`access:write`): the user's answer to an agent's link card.
pub(crate) fn register_answer(
    registry: &mut Registry,
    requests: Arc<super::link_requests::PeerLinkRequests>,
) {
    registry.register_unary(
        "peerLinks.answerRequest",
        AuthScope::AccessWrite,
        move |_, input: super::link_requests::AnswerInput| {
            let requests = requests.clone();
            async move { requests.answer(input).await }
        },
    );
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkBackInput {
    environment_id: String,
    access: kiln_protocol::peer::McpClientAccess,
}

/// `kiln.peerLinks.linkBack` (Kiln-only, `access:write`): asks a linked environment to link back
/// to this one. Handing out access takes holding it, as for `peerLinks.pairLink`.
pub(crate) fn register_link_back(
    registry: &mut Registry,
    state: Arc<crate::ServerState>,
    links: Arc<PeerLinks>,
) {
    registry.register_unary(
        "kiln.peerLinks.linkBack",
        AuthScope::AccessWrite,
        move |ctx, input: LinkBackInput| {
            let (state, links) = (state.clone(), links.clone());
            async move {
                ctx.require_scopes(input.access.scopes())?;
                Ok(
                    super::link_back::ask(&state, &links, &input.environment_id, input.access)
                        .await,
                )
            }
        },
    );
}

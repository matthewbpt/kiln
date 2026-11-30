//! The `peerLinks.*` WebSocket RPCs a client uses to manage this environment's links.

use std::sync::Arc;

use futures::StreamExt;
use serde::Deserialize;
use t3_protocol::auth::AuthScope;
use t3_protocol::peer::{PeerLinkCreateInput, PeerLinkError, PeerLinkRemoveInput};

use super::links::PeerLinks;
use super::relay::{PeerThreadRelay, ThreadReadError};
use crate::rpc::{Registry, RpcError, RpcResult};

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

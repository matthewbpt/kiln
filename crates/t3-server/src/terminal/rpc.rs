//! The terminal RPC methods (`docs/reference/rpc-catalogue.md`, "terminal").

use futures::{StreamExt, stream};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use t3_protocol::auth::AuthScope;
use t3_protocol::terminal::{
    TerminalAttachInput, TerminalClearInput, TerminalCloseInput, TerminalError,
    TerminalObserveInput, TerminalOpenInput, TerminalResizeInput, TerminalWriteInput,
};

use super::TerminalManager;
use crate::rpc::{Registry, RpcContext, RpcError, RpcResult};

fn fail(error: TerminalError) -> RpcError {
    RpcError::Fail(serde_json::to_value(error).unwrap_or(Value::Null))
}

/// Anything the terminal methods accept as "any non-null" (`subscribeTerminalMetadata`).
#[derive(serde::Deserialize)]
struct AnyPayload(#[allow(dead_code)] Value);

/// Sockets of one auth session may each be a viewer, and ids are only unique per connection.
fn viewer_id(ctx: &RpcContext) -> String {
    format!("{}:{}", ctx.session.id, ctx.connection_id)
}

fn encode<T: Serialize>(value: T) -> RpcResult<Value> {
    serde_json::to_value(value).map_err(RpcError::defect)
}

fn unary<P, R, F>(registry: &mut Registry, name: &str, scope: AuthScope, manager: &TerminalManager, run: F)
where
    P: DeserializeOwned + Send + 'static,
    R: Serialize + Send + 'static,
    F: Fn(&TerminalManager, &RpcContext, P) -> Result<R, TerminalError> + Send + Sync + 'static,
{
    let manager = manager.clone();
    registry.register_unary(name, scope, move |ctx, payload: P| {
        let result = run(&manager, &ctx, payload).map_err(fail);
        async move { result }
    });
}

pub(crate) fn register(registry: &mut Registry, manager: &TerminalManager) {
    unary(
        registry,
        "terminal.open",
        AuthScope::TerminalOperate,
        manager,
        |manager, _, input: TerminalOpenInput| manager.open(input),
    );
    unary(
        registry,
        "terminal.write",
        AuthScope::TerminalOperate,
        manager,
        |manager, ctx, input: TerminalWriteInput| {
            manager.write(&input, Some(&viewer_id(ctx))).map(|()| Value::Null)
        },
    );
    unary(
        registry,
        "terminal.resize",
        AuthScope::TerminalOperate,
        manager,
        |manager, ctx, input: TerminalResizeInput| {
            manager.resize(&input, Some(&viewer_id(ctx))).map(|()| Value::Null)
        },
    );
    unary(
        registry,
        "terminal.clear",
        AuthScope::TerminalOperate,
        manager,
        |manager, _, input: TerminalClearInput| manager.clear(&input).map(|()| Value::Null),
    );
    unary(
        registry,
        "terminal.close",
        AuthScope::TerminalOperate,
        manager,
        |manager, _, input: TerminalCloseInput| manager.close(&input).map(|()| Value::Null),
    );

    let attach = manager.clone();
    registry.register_stream(
        "terminal.attach",
        AuthScope::TerminalOperate,
        move |ctx, input: TerminalAttachInput| match attach.attach(input, &viewer_id(&ctx)) {
            Ok(subscription) => subscription
                .into_stream()
                .map(|event| encode(event))
                .boxed(),
            Err(error) => stream::once(async move { Err(fail(error)) }).boxed(),
        },
    );

    let observe = manager.clone();
    registry.register_stream(
        "terminal.observe",
        AuthScope::TerminalRead,
        move |_, input: TerminalObserveInput| match observe.observe(input) {
            Ok(subscription) => subscription
                .into_stream()
                .map(|event| encode(event))
                .boxed(),
            Err(error) => stream::once(async move { Err(fail(error)) }).boxed(),
        },
    );

    let metadata = manager.clone();
    registry.register_stream(
        "subscribeTerminalMetadata",
        AuthScope::TerminalRead,
        move |_, _: AnyPayload| {
            metadata
                .subscribe_metadata()
                .into_stream()
                .map(|event| encode(event))
        },
    );
}

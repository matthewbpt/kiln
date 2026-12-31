//! The RPC method registry.
//!
//! Handlers are registered by method name with the scope the session must hold. Payloads are decoded
//! into the handler's input type before the scope check, as Effect does; a payload that does not
//! decode fails the request with a `Die` defect.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, Stream, StreamExt};
use kiln_protocol::auth::{AuthScope, EnvironmentAuthorizationError};
use kiln_protocol::rpc::{Exit, StreamItem};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::auth::Session;

/// How a request fails.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcError {
    /// A typed error from the method's error schema (encoded, with its `_tag`).
    Fail(Value),
    /// A defect.
    Die(Value),
}

impl RpcError {
    /// A defect carrying an `Error`, encoded as Effect does: `{name, message}`.
    pub fn defect(message: impl std::fmt::Display) -> Self {
        RpcError::Die(json!({"name": "Error", "message": message.to_string()}))
    }

    /// The `EnvironmentAuthorizationError` for a session without `scope`.
    pub fn missing_scope(scope: AuthScope) -> Self {
        RpcError::Fail(
            serde_json::to_value(EnvironmentAuthorizationError::missing(scope))
                .expect("an authorization error encodes"),
        )
    }

    pub fn into_exit(self) -> Exit {
        match self {
            RpcError::Fail(error) => Exit::fail(error),
            RpcError::Die(defect) => Exit::die(defect),
        }
    }
}

pub type RpcResult<T> = Result<T, RpcError>;

/// What a handler knows about the caller.
#[derive(Debug, Clone)]
pub struct RpcContext {
    pub session: Arc<Session>,
    /// The RPC connection this request arrived on. Unique per connection, so a handler can tell two
    /// clients of one auth session apart (T3's `metadata.client.id`).
    pub connection_id: u64,
}

impl RpcContext {
    /// Payload-dependent scopes (`clientRpcRequiredScopes`): the session must hold every one of
    /// `scopes`, checked in order. Fails with the `EnvironmentAuthorizationError` naming the
    /// first it lacks, as the method-level scope check does.
    pub fn require_scopes(&self, scopes: &[AuthScope]) -> RpcResult<()> {
        match scopes.iter().find(|scope| !self.session.has_scope(**scope)) {
            None => Ok(()),
            Some(scope) => Err(RpcError::missing_scope(*scope)),
        }
    }
}

pub(crate) enum Invocation {
    Unary(BoxFuture<'static, RpcResult<Value>>),
    Stream(BoxStream<'static, RpcResult<StreamItem>>),
}

type Prepared = Box<dyn FnOnce(RpcContext) -> Invocation + Send>;
type Decoder = Arc<dyn Fn(Value) -> Result<Prepared, String> + Send + Sync>;

pub(crate) struct Method {
    pub scope: AuthScope,
    /// Decodes the payload; the result runs the handler.
    pub prepare: Decoder,
}

/// Method name → handler.
#[derive(Default, Clone)]
pub struct Registry {
    methods: HashMap<String, Arc<Method>>,
}

impl Registry {
    /// Registers a unary method: one `Exit` per request.
    pub fn register_unary<P, R, F, Fut>(&mut self, name: &str, scope: AuthScope, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + 'static,
        F: Fn(RpcContext, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = RpcResult<R>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.insert(name, scope, move |payload| {
            let payload: P = decode(payload)?;
            let handler = handler.clone();
            Ok(Box::new(move |ctx| {
                Invocation::Unary(
                    handler(ctx, payload)
                        .map(|result| result.and_then(|value| encode(&value)))
                        .boxed(),
                )
            }))
        });
    }

    /// Registers a stream method: `Chunk`s, then an `Exit` when (if) the stream ends.
    pub fn register_stream<P, R, F, S>(&mut self, name: &str, scope: AuthScope, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + 'static,
        F: Fn(RpcContext, P) -> S + Send + Sync + 'static,
        S: Stream<Item = RpcResult<R>> + Send + 'static,
    {
        self.register_stream_items(name, scope, handler, |item| {
            encode(&item).map(StreamItem::Value)
        });
    }

    /// Registers a stream whose items stay typed until the connection sends them.
    pub(crate) fn register_projection_stream<P, R, F, S>(
        &mut self,
        name: &str,
        scope: AuthScope,
        handler: F,
        typed: fn(Box<R>) -> StreamItem,
    ) where
        P: DeserializeOwned + Send + 'static,
        R: 'static,
        F: Fn(RpcContext, P) -> S + Send + Sync + 'static,
        S: Stream<Item = RpcResult<R>> + Send + 'static,
    {
        self.register_stream_items(name, scope, handler, move |item| Ok(typed(Box::new(item))));
    }

    fn register_stream_items<P, R, F, S>(
        &mut self,
        name: &str,
        scope: AuthScope,
        handler: F,
        map_item: impl Fn(R) -> RpcResult<StreamItem> + Copy + Send + Sync + 'static,
    ) where
        P: DeserializeOwned + Send + 'static,
        F: Fn(RpcContext, P) -> S + Send + Sync + 'static,
        S: Stream<Item = RpcResult<R>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.insert(name, scope, move |payload| {
            let payload: P = decode(payload)?;
            let handler = handler.clone();
            Ok(Box::new(move |ctx| {
                Invocation::Stream(
                    handler(ctx, payload)
                        .map(move |item| item.and_then(map_item))
                        .boxed(),
                )
            }))
        });
    }

    fn insert(
        &mut self,
        name: &str,
        scope: AuthScope,
        prepare: impl Fn(Value) -> Result<Prepared, String> + Send + Sync + 'static,
    ) {
        self.methods.insert(
            name.to_owned(),
            Arc::new(Method {
                scope,
                prepare: Arc::new(prepare),
            }),
        );
    }

    /// Has the registered method `name` hold what `admit` gives it, from before its first step until
    /// it has ended or was interrupted. `admit` sees the payload, and may refuse the request.
    pub(crate) fn hold_during<G: Send + Sync + 'static>(
        &mut self,
        name: &str,
        admit: impl Fn(&Value) -> RpcResult<G> + Send + Sync + 'static,
    ) {
        let method = self.get(name).expect("a registered method");
        let admit = Arc::new(admit);
        self.insert(name, method.scope, move |payload| {
            let request = payload.clone();
            let prepared = (method.prepare)(payload)?;
            let admit = admit.clone();
            Ok(Box::new(move |ctx| {
                let held = match admit(&request) {
                    Ok(held) => held,
                    Err(refused) => return Invocation::Unary(async { Err(refused) }.boxed()),
                };
                match prepared(ctx) {
                    Invocation::Unary(work) => Invocation::Unary(
                        async move {
                            // Dropped after the work, also when that is interrupted.
                            let _held = held;
                            work.await
                        }
                        .boxed(),
                    ),
                    Invocation::Stream(items) => Invocation::Stream(
                        // The items are dropped before the closure that holds it.
                        items
                            .map(move |item| {
                                let _held = &held;
                                item
                            })
                            .boxed(),
                    ),
                }
            }))
        });
    }

    #[cfg(test)]
    pub(crate) fn methods_with(&self, scope: AuthScope) -> Vec<&str> {
        let methods = self.methods.iter();
        let with = methods.filter(|(_, method)| method.scope == scope);
        with.map(|(name, _)| name.as_str()).collect()
    }

    pub(crate) fn get(&self, name: &str) -> Option<Arc<Method>> {
        self.methods.get(name).cloned()
    }
}

fn decode<P: DeserializeOwned>(payload: Value) -> Result<P, String> {
    serde_json::from_value(payload).map_err(|error| error.to_string())
}

fn encode<R: Serialize>(value: &R) -> RpcResult<Value> {
    serde_json::to_value(value).map_err(RpcError::defect)
}

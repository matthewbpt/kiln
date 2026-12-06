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
            Some(scope) => Err(RpcError::Fail(
                serde_json::to_value(EnvironmentAuthorizationError::missing(*scope))
                    .expect("an authorization error encodes"),
            )),
        }
    }
}

pub(crate) enum Invocation {
    Unary(BoxFuture<'static, RpcResult<Value>>),
    Stream(BoxStream<'static, RpcResult<StreamItem>>),
}

#[derive(Clone, Copy)]
pub(crate) enum StreamEncoding {
    Json,
    Embedded,
}

type Prepared = Box<dyn FnOnce(RpcContext, StreamEncoding) -> Invocation + Send>;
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
            Ok(Box::new(move |ctx, _| {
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
        self.register_stream_items(name, scope, handler, |item, _| {
            encode(&item).map(StreamItem::Value)
        });
    }

    /// Preserves a projection stream's typed items on the embedded transport.
    pub(crate) fn register_projection_stream<P, R, F, S>(
        &mut self,
        name: &str,
        scope: AuthScope,
        handler: F,
        typed: fn(Box<R>) -> StreamItem,
    ) where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + 'static,
        F: Fn(RpcContext, P) -> S + Send + Sync + 'static,
        S: Stream<Item = RpcResult<R>> + Send + 'static,
    {
        self.register_stream_items(name, scope, handler, move |item, encoding| {
            if matches!(encoding, StreamEncoding::Embedded) {
                Ok(typed(Box::new(item)))
            } else {
                encode(&item).map(StreamItem::Value)
            }
        });
    }

    fn register_stream_items<P, R, F, S>(
        &mut self,
        name: &str,
        scope: AuthScope,
        handler: F,
        map_item: impl Fn(R, StreamEncoding) -> RpcResult<StreamItem> + Copy + Send + Sync + 'static,
    ) where
        P: DeserializeOwned + Send + 'static,
        F: Fn(RpcContext, P) -> S + Send + Sync + 'static,
        S: Stream<Item = RpcResult<R>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        self.insert(name, scope, move |payload| {
            let payload: P = decode(payload)?;
            let handler = handler.clone();
            Ok(Box::new(move |ctx, encoding| {
                Invocation::Stream(
                    handler(ctx, payload)
                        .map(move |item| item.and_then(|value| map_item(value, encoding)))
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

    pub(crate) fn get(&self, name: &str) -> Option<Arc<Method>> {
        self.methods.get(name).cloned()
    }
}

fn decode<P: DeserializeOwned>(payload: Value) -> Result<P, String> {
    serde_json::from_value(payload).map_err(|error| error.to_string())
}

pub(crate) fn encode<R: Serialize>(value: &R) -> RpcResult<Value> {
    serde_json::to_value(value).map_err(RpcError::defect)
}

//! The Kiln-only `kiln.telegram.*` RPCs. All of them, reads included (the status carries the
//! pairing code), need `access:write`: pairing lets a Telegram account into this server.

use kiln_protocol::{
    auth::AuthScope,
    telegram::{self, Action},
};
use serde_json::{Value, json};

use super::Service;
use crate::rpc::{Registry, RpcError};

const SCOPE: AuthScope = AuthScope::AccessWrite;

impl Service {
    pub(crate) fn register(&self, registry: &mut Registry) {
        let s = self.clone();
        registry.register_unary(telegram::STATUS, SCOPE, move |_, _: Value| {
            let s = s.clone();
            async move { Ok(s.current_status()) }
        });
        let s = self.clone();
        registry.register_stream(telegram::SUBSCRIBE, SCOPE, move |_, _: Value| {
            futures::stream::unfold((s.watch_status(), true), |(mut rx, first)| async move {
                if !first {
                    rx.changed().await.ok()?;
                }
                let status = rx.borrow_and_update().clone();
                Some((Ok(status), (rx, false)))
            })
        });
        let s = self.clone();
        registry.register_unary(telegram::CONNECT, SCOPE, move |_, input: Value| {
            let s = s.clone();
            async move {
                let token = input["token"]
                    .as_str()
                    .ok_or_else(|| failure("Enter a Telegram bot token."))?;
                s.connect(token).await.map_err(failure)
            }
        });
        let s = self.clone();
        registry.register_unary(telegram::CONFIGURE, SCOPE, move |_, input: Action| {
            let s = s.clone();
            async move { s.configure(input).await.map_err(failure) }
        });
    }
}

fn failure(message: &'static str) -> RpcError {
    RpcError::Fail(json!({"_tag": "KilnTelegramError", "message": message}))
}

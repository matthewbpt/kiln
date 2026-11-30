//! The orchestrator as the source of what linked environments read of our threads.

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use serde_json::{Value, json};
use t3_protocol::ids::ThreadId;
use t3_protocol::orchestration::SubscribeThreadInput;

use super::LinkedThreadSource;
use crate::orchestrator::{Orchestrator, thread_stream};

pub(crate) struct OrchestratorThreadSource(pub Orchestrator);

#[async_trait]
impl LinkedThreadSource for OrchestratorThreadSource {
    async fn thread_exists(&self, thread_id: &str) -> Result<bool, String> {
        let projection = self
            .0
            .projection(&ThreadId::new(thread_id.to_owned()))
            .await
            .map_err(|e| e.to_string())?;
        Ok(projection.is_some_and(|p| p.thread.deleted_at.is_none()))
    }

    /// The owner's thread subscription with a bounded snapshot: the same items, in order. A
    /// failed read closes the response; the linking environment reports it and reconnects.
    async fn subscribe(&self, thread_id: &str) -> Result<BoxStream<'static, Value>, String> {
        let input: SubscribeThreadInput = serde_json::from_value(json!({
            "threadId": thread_id,
            "acceptBoundedSnapshot": true,
        }))
        .map_err(|e| e.to_string())?;
        Ok(thread_stream(self.0.clone(), input)
            .take_while(|item| futures::future::ready(item.is_ok()))
            .filter_map(|item| async move {
                item.ok()
                    .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
            })
            .boxed())
    }

    /// Threads here are read whole; there are no older pages to fetch.
    async fn history_page(&self, _thread_id: &str, _cursor: &str) -> Result<Value, String> {
        Err("History pages are not served by this server.".into())
    }

    async fn turn_item(&self, thread_id: &str, item_id: &str) -> Result<Value, String> {
        let projection = self
            .0
            .projection(&ThreadId::new(thread_id.to_owned()))
            .await
            .map_err(|e| e.to_string())?
            .ok_or("The thread was not found.")?;
        let item = projection
            .turn_items
            .into_iter()
            .find(|item| item.known().is_some_and(|k| k.id.as_str() == item_id))
            .ok_or("The thread has no such item.")?;
        Ok(json!({"item": item}))
    }
}

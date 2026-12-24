//! The orchestrator as the source of what linked environments read of our threads.

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use kiln_protocol::ids::ThreadId;
use kiln_protocol::orchestration::SubscribeThreadInput;
use serde_json::{Value, json};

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

    /// Threads here are sent whole in the first snapshot, so no cursor ever points at older
    /// items: any cursor reads the empty last page.
    async fn history_page(&self, thread_id: &str, _cursor: &str) -> Result<Value, String> {
        let id = ThreadId::new(thread_id.to_owned());
        let (sequence, projection) = self
            .0
            .blocking(move |store| store.thread_snapshot(&id))
            .await
            .map_err(|e| e.to_string())?;
        projection
            .filter(|p| p.thread.deleted_at.is_none())
            .ok_or("The thread was not found.")?;
        Ok(json!({
            "snapshotSequence": sequence,
            "items": [],
            "nextCursor": null,
            "hasMoreHistory": false,
        }))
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
            .iter()
            .find(|item| item.known().is_some_and(|k| k.id.as_str() == item_id))
            .ok_or("The thread has no such item.")?;
        Ok(json!({"item": crate::wire::turn_item(item.clone())}))
    }
}

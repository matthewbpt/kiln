//! Importing another T3 installation's threads and settings (ticket IMP1, spec:
//! `docs/reference/import.md`).
//!
//! The wizard (in the app) reads a source (a local install's files, or a remote environment's
//! RPCs) and writes into this server through the `import.*` RPCs registered here.

mod apply;
pub mod local;
mod prepare;

use serde_json::json;
use t3_protocol::auth::AuthScope;
use t3_protocol::import::ApplyThreadInput;

use crate::orchestrator::Orchestrator;
use crate::rpc::{Registry, RpcError};

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
    let o = orchestrator.clone();
    registry.register_unary(
        "import.applyThread",
        AuthScope::OrchestrationOperate,
        move |_, input: ApplyThreadInput| {
            let o = o.clone();
            async move {
                let thread_id = input.projection.thread.id.clone();
                o.import_thread(input).await.map_err(|error| {
                    RpcError::Fail(json!({
                        "_tag": "ImportError",
                        "threadId": thread_id,
                        "message": error.to_string(),
                    }))
                })
            }
        },
    );
}

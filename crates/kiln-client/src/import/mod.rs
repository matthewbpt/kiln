//! Importing another T3 installation's projects, threads and settings into one of our
//! environments (ticket IMP1, spec: `fa800c2:docs/reference/import.md`). UI-agnostic.
//!
//! - [`ImportSource`]: what a source offers. [`remote::RemoteSource`] reads another environment
//!   over its RPCs; a local install's files are read by `kiln_server::import::local`, which the
//!   app adapts to this trait (the file reader needs SQLite, which this crate does not).
//! - [`plan`]: what to import and where it goes, suggested from what the target already has.
//! - [`engine`]: runs a plan against the target environment, reporting progress.

pub mod engine;
pub mod plan;
pub mod remote;
pub mod sessions;

use async_trait::async_trait;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::import::ImportCatalog;
use kiln_protocol::orchestration::{ChatAttachment, ThreadProjection};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("{0}")]
    Source(String),
    #[error("{0}")]
    Target(String),
}

impl From<crate::environment::MutationError> for ImportError {
    fn from(error: crate::environment::MutationError) -> Self {
        Self::Source(error.to_string())
    }
}

#[async_trait]
pub trait ImportSource: Send + Sync {
    async fn catalog(&self) -> Result<ImportCatalog, ImportError>;
    /// The whole thread, with tool outputs.
    async fn thread(&self, id: &ThreadId) -> Result<ThreadProjection, ImportError>;
    /// What reading the last thread left out or changed (IMP2), for the result report.
    fn drain_notes(&self) -> Vec<kiln_protocol::import::ImportNote> {
        Vec::new()
    }
    /// An attachment's bytes, `None` when the source no longer has them.
    async fn attachment(&self, attachment: &ChatAttachment)
    -> Result<Option<Vec<u8>>, ImportError>;
    /// The source's server settings (T3's `settings.json`), reduced to what was changed from the
    /// defaults when the source cannot hand over the file itself.
    async fn server_settings(&self) -> Option<Value>;
    /// The source's client settings (`client-settings.json`); only a local install has them.
    async fn client_settings(&self) -> Option<Value>;
}

//! One-shot requests to the text generation model: the saved selection, then other providers
//! that can write (thread titles and branch names).

use std::sync::Arc;

use kiln_protocol::orchestration::ModelSelection;
use kiln_providers::text_generation::Request;
use serde_json::Value;

use crate::{
    git_actions::text::{TextGeneration, ThreadTitleInput},
    orchestrator::Orchestrator,
    settings_store::TEXT_GENERATION_MODEL,
};

#[derive(Debug, Clone)]
pub(crate) struct TextWriter {
    pub settings: tokio::sync::watch::Receiver<Value>,
    pub generator: Arc<dyn TextGeneration>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Words {
    ThreadTitle,
    BranchName,
}

impl TextWriter {
    /// Asks each usable provider in turn, moving on only when one is signed out or out of usage.
    pub(crate) async fn ask(
        &self,
        orchestrator: &Orchestrator,
        words: Words,
        thread_model: &ModelSelection,
        request: &Request<'_>,
        message: &str,
    ) -> Result<String, String> {
        let selection = self.settings.borrow()[TEXT_GENERATION_MODEL].clone();
        let candidates = orchestrator.inner.providers.text_generation_candidates(
            &selection,
            thread_model,
            orchestrator.now(),
        );
        let mut error = "No available provider can generate text.".to_owned();
        for candidate in &candidates {
            let input = ThreadTitleInput {
                request,
                message,
                provider: candidate,
                selection: &candidate.selection,
            };
            let result = match words {
                Words::ThreadTitle => self.generator.thread_title(&input).await,
                Words::BranchName => self.generator.branch_name(&input).await,
            };
            match result {
                Err(detail) if provider_unavailable(&detail) => error = detail,
                result => return result,
            }
        }
        Err(error)
    }
}

pub(crate) fn provider_unavailable(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "401",
        "403",
        "forbidden",
        "unauthorized",
        "quota",
        "usage limit",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

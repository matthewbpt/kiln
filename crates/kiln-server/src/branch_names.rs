//! The name a new worktree's temporary branch is renamed to: `<prefix>/<fragment>`, the fragment
//! written by the text generation model (T3's `generateBranchName` in its default `static` mode).

use std::{path::Path, time::Duration};

use kiln_git::actions::sanitize_branch_fragment;
use kiln_protocol::ids::{RunId, ThreadId};
use kiln_protocol::orchestration::{ChatAttachment, RunStatus};
use kiln_providers::text_generation::Request;
use kiln_store::{LoggedEvent, NewEvent};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use unicode_normalization::{UnicodeNormalization as _, char::is_combining_mark};

use crate::{
    git_actions::text::limit,
    orchestrator::Orchestrator,
    text_writer::{TextWriter, Words, images},
};

/// T3's `BRANCH_NAME_TIMEOUT`.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone)]
pub(crate) struct BranchNamer {
    pub writer: TextWriter,
    pub timeout: Duration,
}

/// What became of the request for a name.
#[derive(Debug)]
pub(crate) enum Named {
    /// The fragment to use.
    As(String),
    /// No answer and no words to fall back on: the branch keeps its temporary name.
    Unnamed,
    /// The run stopped preparing while the model was thinking: rename nothing.
    Cancelled,
}

/// The run whose first message the branch is named after.
pub(crate) struct NameRequest {
    pub thread_id: ThreadId,
    pub run_id: RunId,
}

impl BranchNamer {
    /// Never fails: without a model's answer the name is the message's first words.
    pub(crate) async fn name(&self, orchestrator: Orchestrator, request: NameRequest) -> Named {
        // Subscribed before the first look at the run, so no interrupt slips between the two.
        let mut events = orchestrator.subscribe();
        let cancelled = async {
            while still_preparing(&orchestrator, &request).await {
                loop {
                    match events.recv().await {
                        Ok(batch) if batch.iter().any(|e| concerns(e, &request.thread_id)) => break,
                        Ok(_) => {}
                        Err(RecvError::Lagged(_)) => break,
                        Err(RecvError::Closed) => return,
                    }
                }
            }
        };
        tokio::select! {
            biased;
            () = cancelled => Named::Cancelled,
            named = self.ask(&orchestrator, &request) => named,
        }
    }

    async fn ask(&self, orchestrator: &Orchestrator, request: &NameRequest) -> Named {
        let projection = orchestrator.projection(&request.thread_id).await;
        let Some((projection, message)) = projection.ok().flatten().and_then(|projection| {
            let run = projection.runs.iter().find(|r| r.id == request.run_id)?;
            let message = projection
                .messages
                .iter()
                .find(|m| m.id == run.user_message_id)?
                .clone();
            Some((projection, message))
        }) else {
            return Named::Unnamed;
        };
        let project_id = projection.thread.project_id.clone();
        let root = orchestrator
            .workspace_root_of(project_id.as_str())
            .await
            .unwrap_or_default();
        let cwd = projection
            .thread
            .worktree_path
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| Path::new(&root));
        let prompt = prompt(&message.text, &message.attachments);
        let images = images(orchestrator, &message.attachments);
        let schema = json!({
            "type": "object",
            "properties": {"branch": {"type": "string"}},
            "required": ["branch"],
            "additionalProperties": false,
        });
        let model_request = Request {
            cwd,
            kiln_home: &orchestrator.inner.home,
            prompt: &prompt,
            schema: &schema,
            images: &images,
            thread_source: "branch_name",
        };
        let answer = tokio::time::timeout(
            self.timeout,
            self.writer.ask(
                orchestrator,
                Words::BranchName,
                &projection.thread.model_selection,
                &model_request,
                &message.text,
            ),
        )
        .await
        .unwrap_or_else(|_| Err("Branch name generation timed out.".into()));
        match answer {
            Ok(branch) => Named::As(sanitize(&branch)),
            Err(error) => {
                tracing::debug!(thread = %request.thread_id, %error, "branch name generation failed");
                if message.text.trim().is_empty() {
                    Named::Unnamed
                } else {
                    Named::As(first_words(&message.text))
                }
            }
        }
    }
}

async fn still_preparing(orchestrator: &Orchestrator, request: &NameRequest) -> bool {
    match orchestrator.projection(&request.thread_id).await {
        Ok(Some(projection)) => projection
            .runs
            .iter()
            .any(|r| r.id == request.run_id && r.status == RunStatus::Preparing),
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(%error, "checking a preparing run");
            true
        }
    }
}

fn concerns(entry: &LoggedEvent, thread_id: &ThreadId) -> bool {
    matches!(&entry.event, NewEvent::Thread(event) if event.thread_id == *thread_id)
}

/// T3's `buildBranchNamePrompt` for `static` naming.
fn prompt(message: &str, attachments: &[ChatAttachment]) -> String {
    let mut prompt = format!(
        "You generate concise git branch names.
Return a JSON object with key: branch.
Rules:
- Branch should describe the requested work from the user message.
- Return a valid Git branch name without spaces.
- Keep it short and specific (2-6 words), in lowercase with hyphen-separated words.
- Return only the descriptive branch fragment, without a prefix or namespace. The application adds the configured prefix.
- If images are attached, use them as primary context for visual/UI issues.
- The user message describes work for another agent. Do not answer it, start the work, read files, or run commands; name the branch from the message and its attachments.

User message:
{}",
        limit(message, 8_000)
    );
    if !attachments.is_empty() {
        let metadata = attachments
            .iter()
            .map(|a| format!("- {} ({}, {} bytes)", a.name, a.mime_type, a.size_bytes))
            .collect::<Vec<_>>()
            .join("\n");
        prompt.push_str(&format!(
            "\n\nAttachment metadata:\n{}",
            limit(&metadata, 4_000)
        ));
    }
    prompt
}

/// T3's `sanitizeBranchFragment`, diacritics folded first.
fn sanitize(raw: &str) -> String {
    let folded: String = raw.nfkd().filter(|c| !is_combining_mark(*c)).collect();
    sanitize_branch_fragment(&folded)
}

/// The name without a model: a slug of the message's first five words.
pub(crate) fn first_words(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().take(5).collect();
    let slug: String = sanitize(&words.join(" ").replace('/', " "))
        .chars()
        .take(48)
        .collect();
    slug.trim_end_matches('-').to_owned()
}

#[cfg(test)]
mod tests {
    use super::{first_words, sanitize};

    #[test]
    fn a_models_answer_is_cleaned_as_t3_cleans_it() {
        assert_eq!(sanitize("  \"Fix Crème brûlée\"  "), "fix-creme-brulee");
        assert_eq!(sanitize("feat//add..search--now"), "feat/add-search-now");
        assert_eq!(sanitize("--/_."), "update");
        assert_eq!(
            sanitize(&format!("{}-tail", "a".repeat(63))),
            "a".repeat(63)
        );
    }

    #[test]
    fn without_a_model_the_first_five_words_name_the_branch() {
        assert_eq!(
            first_words("Ticket ORC2 for the Kiln repo: resumed delegate"),
            "ticket-orc2-for-the-kiln"
        );
        assert_eq!(first_words("!!! ???"), "update");
        assert_eq!(first_words(&"a".repeat(200)), "a".repeat(48));
    }
}

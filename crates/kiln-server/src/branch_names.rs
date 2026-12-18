//! The name a new worktree's temporary branch is renamed to: `<prefix>/<fragment>`, the fragment
//! written by the text generation model (T3's `generateBranchName` in its default `static` mode).

use std::{path::Path, time::Duration};

use kiln_protocol::ids::{RunId, ThreadId};
use kiln_protocol::orchestration::{ChatAttachment, RunStatus};
use kiln_providers::text_generation::{Image, Request};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use unicode_normalization::{UnicodeNormalization as _, char::is_combining_mark};

use crate::{
    git_actions::text::limit,
    orchestrator::Orchestrator,
    text_writer::{TextWriter, Words},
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
            loop {
                if !still_preparing(&orchestrator, &request).await {
                    return;
                }
                match events.recv().await {
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
            }
        };
        tokio::select! {
            biased;
            () = cancelled => Named::Cancelled,
            fragment = self.fragment(&orchestrator, &request) => Named::As(fragment),
        }
    }

    async fn fragment(&self, orchestrator: &Orchestrator, request: &NameRequest) -> String {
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
            return first_words("");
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
        let images = message
            .attachments
            .iter()
            .filter(|attachment| attachment.kind == "image")
            .filter_map(|attachment| {
                Some(Image {
                    path: orchestrator.inner.attachments.resolve_path(attachment)?,
                    mime_type: attachment.mime_type.clone(),
                })
            })
            .collect::<Vec<_>>();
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
            Ok(branch) => sanitize(&branch),
            Err(error) => {
                tracing::debug!(thread = %request.thread_id, %error, "branch name generation failed");
                first_words(&message.text)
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

/// T3's `sanitizeBranchFragment`: at most 64 characters of `[a-z0-9/_-]`, else `update`.
fn sanitize(raw: &str) -> String {
    let edge = |c: char| matches!(c, '.' | '/' | '_' | '-') || c.is_whitespace();
    let folded: String = raw
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '`'))
        .collect();
    let mut fragment = String::new();
    for c in folded.trim_matches(edge).chars() {
        let c = match c {
            'a'..='z' | '0'..='9' | '/' | '_' => c,
            _ => '-',
        };
        if !(matches!(c, '/' | '-') && fragment.ends_with(c)) {
            fragment.push(c);
        }
    }
    let fragment: String = fragment.trim_matches(edge).chars().take(64).collect();
    let fragment = fragment.trim_end_matches(edge);
    if fragment.is_empty() {
        "update".into()
    } else {
        fragment.to_owned()
    }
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

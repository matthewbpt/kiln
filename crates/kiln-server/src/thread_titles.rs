//! Thread title context, provider routing and request-scoped outbox completion.

use std::{path::Path, sync::Arc, time::Duration};

use kiln_domain::TitleKind;
use kiln_protocol::orchestration::{
    ChatAttachment, Command, ConversationMessage, MessageRole, TitleRegenerationOutcome,
    TitleRegenerationStatus,
};
use kiln_providers::text_generation::{Image, Request};
use kiln_store::EffectRecord;
use serde_json::{Value, json};

use crate::{
    git_actions::text::{TextGeneration, ThreadTitleInput},
    orchestrator::{DispatchError, Orchestrator},
    settings_store::TEXT_GENERATION_MODEL,
};

pub(crate) struct ThreadTitles {
    pub settings: tokio::sync::watch::Receiver<Value>,
    pub generator: Arc<dyn TextGeneration>,
}

impl ThreadTitles {
    pub(crate) async fn run(
        &self,
        orchestrator: &Orchestrator,
        record: &EffectRecord,
        kind: TitleKind,
    ) -> Result<(), String> {
        let mut events = orchestrator.subscribe();
        let Some(projection) = orchestrator
            .projection(&record.thread_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(());
        };
        let request_id = record
            .command_id
            .as_ref()
            .ok_or("Missing title request ID.")?;
        let current = |thread: &kiln_protocol::orchestration::AppThread| {
            thread.deleted_at.is_none()
                && thread
                    .title_regeneration
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_some_and(|request| &request.request_id == request_id)
        };
        if !current(&projection.thread) {
            return Ok(());
        }
        let regenerate = matches!(kind, TitleKind::Regenerate);
        let source = match kind {
            TitleKind::Initial { message_id } => projection
                .messages
                .iter()
                .find(|message| message.id == message_id && !message.streaming)
                .map(|message| {
                    (
                        limit_message(title_message_text(&message.text), 8_000),
                        message.attachments.clone(),
                    )
                }),
            TitleKind::Regenerate => context(&projection.messages),
        };
        let Some((message, attachments)) =
            source.filter(|(text, attachments)| !text.trim().is_empty() || !attachments.is_empty())
        else {
            return failed(
                orchestrator,
                record,
                regenerate,
                "This thread has no messages to title yet.",
            )
            .await;
        };
        let project_id = projection.thread.project_id.clone();
        let project = orchestrator
            .blocking(move |store| store.project(&project_id))
            .await
            .map_err(|error| error.to_string())?;
        let cwd = projection
            .thread
            .worktree_path
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_dir())
            .or_else(|| {
                project
                    .as_ref()
                    .map(|project| Path::new(&project.workspace_root))
            })
            .unwrap_or(&orchestrator.inner.home);
        let previous = regenerate.then_some(projection.thread.title.as_str());
        let settings = self.settings.borrow().clone();
        let prompt = prompt(
            &message,
            previous,
            project.as_ref().map(|project| project.title.as_str()),
            settings["threadTitleInstructions"]
                .as_str()
                .unwrap_or_default(),
            &attachments,
        );
        let images = attachments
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
            "properties": {"title": {"type": "string"}, "needsRefinement": {"type": "boolean"}},
            "required": ["title", "needsRefinement"],
            "additionalProperties": false,
        });
        let request = Request {
            cwd,
            kiln_home: &orchestrator.inner.home,
            prompt: &prompt,
            schema: &schema,
            images: &images,
        };
        let generate = async {
            let mut delays = [2, 4].into_iter();
            loop {
                let attempt = self.generate(
                    orchestrator,
                    &settings[TEXT_GENERATION_MODEL],
                    &projection.thread.model_selection,
                    &request,
                    &message,
                );
                let error =
                    match tokio::time::timeout(kiln_providers::text_generation::TIMEOUT, attempt)
                        .await
                        .unwrap_or_else(|_| Err("Title generation timed out.".into()))
                        .and_then(|title| clean_title(&title))
                    {
                        Ok(title) => return Ok(title),
                        Err(error) => error,
                    };
                if regenerate || provider_unavailable(&error) {
                    return Err(error);
                }
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
        };
        let cancelled = async {
            use kiln_protocol::orchestration::EventBody;
            use kiln_store::NewEvent;
            use tokio::sync::broadcast::error::RecvError;

            loop {
                match events.recv().await {
                    Ok(batch) => {
                        let latest = batch.iter().rev().find_map(|entry| match &entry.event {
                            NewEvent::Thread(event) if event.thread_id == record.thread_id => {
                                match &event.body {
                                    EventBody::ThreadChanged(_, thread) => Some(thread),
                                    _ => None,
                                }
                            }
                            _ => None,
                        });
                        if latest.is_some_and(|thread| !current(thread)) {
                            return;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        let id = record.thread_id.clone();
                        let shell = orchestrator
                            .blocking(move |store| store.thread_shell(&id))
                            .await;
                        match shell {
                            Ok(Some(shell))
                                if shell
                                    .title_regeneration
                                    .as_ref()
                                    .and_then(Option::as_ref)
                                    .is_some_and(|request| &request.request_id == request_id) => {}
                            Ok(_) => return,
                            Err(error) => tracing::warn!(%error, "checking title request"),
                        }
                    }
                    Err(RecvError::Closed) => return,
                }
            }
        };
        let result = tokio::select! {
            biased;
            () = cancelled => return Ok(()),
            result = generate => result,
        };
        match result {
            Ok(title) => {
                let changed = title != "New thread" && previous != Some(title.as_str());
                let outcome = regenerate.then_some(TitleRegenerationOutcome {
                    status: if changed {
                        TitleRegenerationStatus::Renamed
                    } else {
                        TitleRegenerationStatus::Unchanged
                    },
                    message: None,
                });
                complete(orchestrator, record, changed.then_some(title), outcome).await
            }
            Err(error) => {
                tracing::debug!(thread = %record.thread_id, %error, "title generation failed");
                failed(orchestrator, record, regenerate, &error).await
            }
        }
    }

    async fn generate(
        &self,
        orchestrator: &Orchestrator,
        selection: &Value,
        thread_model: &kiln_protocol::orchestration::ModelSelection,
        request: &Request<'_>,
        message: &str,
    ) -> Result<String, String> {
        let providers = &orchestrator.inner.providers;
        let mut error = "No available provider can generate a title.".to_owned();
        let candidates =
            providers.text_generation_candidates(selection, thread_model, orchestrator.now());
        for candidate in &candidates {
            let result = self
                .generator
                .thread_title(&ThreadTitleInput {
                    request,
                    message,
                    provider: candidate,
                    selection: &candidate.selection,
                })
                .await;
            match result {
                Err(detail) if provider_unavailable(&detail) => error = detail,
                result => return result,
            }
        }
        Err(error)
    }
}

pub(crate) async fn failed(
    orchestrator: &Orchestrator,
    record: &EffectRecord,
    regenerate: bool,
    error: &str,
) -> Result<(), String> {
    let outcome = regenerate.then(|| TitleRegenerationOutcome {
        status: TitleRegenerationStatus::Failed,
        message: Some(
            error
                .lines()
                .map(str::trim)
                .rfind(|line| !line.is_empty())
                .unwrap_or("Title generation failed.")
                .chars()
                .take(300)
                .collect(),
        ),
    });
    complete(orchestrator, record, None, outcome).await
}

async fn complete(
    orchestrator: &Orchestrator,
    record: &EffectRecord,
    title: Option<String>,
    outcome: Option<TitleRegenerationOutcome>,
) -> Result<(), String> {
    let Some(request_id) = &record.command_id else {
        return Ok(());
    };
    let command = Command::ThreadTitleRegenerationComplete {
        command_id: format!("{request_id}:title-complete").into(),
        thread_id: record.thread_id.clone(),
        request_id: request_id.clone(),
        title,
        outcome,
    };
    match orchestrator.dispatch(command).await {
        Ok(_) | Err(DispatchError::Rejected(_)) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn provider_unavailable(error: &str) -> bool {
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

fn clean_title(raw: &str) -> Result<String, String> {
    let wrapped = serde_json::from_str::<Value>(raw.trim()).ok();
    let raw = wrapped
        .as_ref()
        .and_then(|value| value["title"].as_str())
        .unwrap_or(raw);
    let line = raw.trim().lines().next().unwrap_or_default().trim();
    let line = [('"', '"'), ('\'', '\''), ('`', '`')]
        .iter()
        .find_map(|&(open, close)| line.strip_prefix(open)?.strip_suffix(close))
        .unwrap_or(line);
    let title = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.eq_ignore_ascii_case("title") {
        return Err("The model returned the placeholder title.".into());
    }
    Ok(if title.is_empty() {
        "New thread".into()
    } else if units(&title) > 120 {
        format!(
            "{}...",
            title
                .chars()
                .scan(0, |length, ch| {
                    *length += ch.len_utf16();
                    (*length <= 117).then_some(ch)
                })
                .collect::<String>()
                .trim_end()
        )
    } else {
        title
    })
}

const OMITTED: &str = "[Earlier content truncated]\n\n";
const TRUNCATED: &str = "\n[Content truncated]\n";

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn limit_message(text: &str, budget: usize) -> String {
    if units(text) <= budget {
        return text.to_owned();
    }
    let Some(available) = budget.checked_sub(TRUNCATED.len()).filter(|n| *n > 0) else {
        return String::new();
    };
    let head_budget = available.div_ceil(2);
    let mut head_units = 0;
    let head = text
        .chars()
        .take_while(|ch| {
            head_units += ch.len_utf16();
            head_units <= head_budget
        })
        .collect::<String>();
    let mut tail_units = 0;
    let tail_bytes: usize = text
        .chars()
        .rev()
        .take_while(|ch| {
            tail_units += ch.len_utf16();
            tail_units <= available - head_budget
        })
        .map(char::len_utf8)
        .sum();
    format!("{head}{TRUNCATED}{}", &text[text.len() - tail_bytes..])
}

fn title_message_text(text: &str) -> &str {
    const ATTACHMENT_ONLY: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";
    let stripped = text
        .get(.."Ultrathink:".len())
        .filter(|prefix| prefix.eq_ignore_ascii_case("Ultrathink:"))
        .map_or(text, |_| text["Ultrathink:".len()..].trim_start());
    if stripped == ATTACHMENT_ONLY {
        ""
    } else {
        text
    }
}

/// Retain the first user message, reserve space for assistant context, then redistribute.
fn context(messages: &[ConversationMessage]) -> Option<(String, Vec<ChatAttachment>)> {
    let sections = messages
        .iter()
        .filter_map(|message| {
            let prefix = match message.role {
                MessageRole::User => "USER:\n",
                MessageRole::Assistant => "ASSISTANT:\n",
                MessageRole::System => return None,
            };
            let mut contents = title_message_text(&message.text).trim().to_owned();
            if message.streaming || (contents.is_empty() && message.attachments.is_empty()) {
                return None;
            }
            if !message.attachments.is_empty() {
                if !contents.is_empty() {
                    contents.push('\n');
                }
                let names = message
                    .attachments
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                contents.push_str(&format!("[Attachments: {names}]"));
            }
            Some((message, prefix, contents))
        })
        .collect::<Vec<_>>();
    let first = sections
        .iter()
        .position(|(message, ..)| message.role == MessageRole::User);
    let mut selected = vec![String::new(); sections.len()];
    let mut remaining = 8_000 - OMITTED.len();
    let mut add = |index: usize, reserve: usize| {
        if !selected[index].is_empty() {
            return;
        }
        let (_, prefix, contents) = &sections[index];
        let limit = remaining
            .saturating_sub(reserve)
            .min(2_000)
            .saturating_sub(prefix.len() + 2);
        if limit <= TRUNCATED.len() {
            return;
        }
        let included = limit_message(contents, limit);
        if included.is_empty() {
            return;
        }
        remaining -= prefix.len() + units(&included) + 2;
        selected[index] = included;
    };
    if let Some(first) = first {
        add(first, 0);
    }
    for (role, reserve) in [(MessageRole::User, 2_000), (MessageRole::Assistant, 0)] {
        for (index, (message, ..)) in sections.iter().enumerate().rev() {
            if message.role == role {
                add(index, reserve);
            }
        }
    }
    for role in [MessageRole::User, MessageRole::Assistant] {
        for (index, (message, _, contents)) in sections.iter().enumerate().rev() {
            if message.role != role || selected[index].is_empty() {
                continue;
            }
            let old = units(&selected[index]);
            let expanded = limit_message(contents, old + remaining);
            remaining = remaining + old - units(&expanded);
            selected[index] = expanded;
        }
    }
    let first_attachment = first.and_then(|index| sections[index].0.attachments.first());
    let mut recent = Vec::new();
    let mut retained = Vec::new();
    let mut truncated = false;
    for ((message, prefix, contents), included) in sections.into_iter().zip(selected) {
        truncated |= included != contents;
        if included.is_empty() {
            continue;
        }
        retained.push(format!("{prefix}{included}"));
        recent.extend(
            message
                .attachments
                .iter()
                .filter(|a| Some(&a.id) != first_attachment.map(|a| &a.id)),
        );
    }
    if retained.is_empty() {
        return None;
    }
    let skip = recent
        .len()
        .saturating_sub(if first_attachment.is_some() { 3 } else { 4 });
    let attachments = first_attachment
        .into_iter()
        .chain(recent.into_iter().skip(skip))
        .cloned()
        .collect();
    let marker = if truncated { OMITTED } else { "" };
    Some((format!("{marker}{}", retained.join("\n\n")), attachments))
}

fn prompt(
    message: &str,
    previous: Option<&str>,
    project: Option<&str>,
    instructions: &str,
    attachments: &[ChatAttachment],
) -> String {
    let (purpose, content) = match previous {
        Some(title) => (format!("Regenerate the title for an existing Kiln thread so the user can recognize it weeks later.\nThe previous title was {}.\nReturn JSON with keys title and needsRefinement. Set needsRefinement to false.\n\nDetermine the title in this order:\n1. Read the USER messages first. Identify the latest explicit durable goal. The original subject remains until the user clearly changes the subject.\n2. Use ASSISTANT messages to resolve vague links, unnamed code, and discovered product nouns. Do not promote one assistant finding into the subject unless the user adopts it.\n3. Compare the subject with the previous title. Preserve accurate scope words, especially when earlier content is truncated. Replace a generic, artifact-based, or outdated title.\n4. Title the durable subject and desired outcome, independent of the current workflow state.", json!(title)), "Thread contents"),
        None => ("Generate a title that will help the user recognize this Kiln thread weeks later.\nReturn JSON with keys title and needsRefinement. Set needsRefinement to true only if the subject is still unknown, such as an unresolved link, \"fix this\", or an unexplained attachment. Otherwise set it to false.\n\nBefore answering, identify the subject, the user's desired outcome, and any incidental directions about doing the work. Title the subject and outcome.".into(), "User message"),
    };
    let length = if instructions.trim().is_empty() {
        "- 3-8 words, fewer than 40 characters."
    } else {
        "- Follow the user's title instructions at the end of this prompt. They override conflicting editorial rules, including length and format."
    };
    let avoid = project
        .map(|project| {
            format!(
                "- Never include the project name ({}). The UI already shows it next to the title.",
                json!(project)
            )
        })
        .unwrap_or_else(|| "- Avoid project names already visible in the UI.".into());
    let mut prompt = format!("{purpose}

Editorial rules:
{length}
- Use a compact noun phrase or clear action phrase.
- Capture the umbrella goal when the request lists several symptoms, steps or implementation details.
- For questions about thread behavior, use the referenced thread's topic only if the question is about that work.
- Name the product change. Omit incidental mocks, plans, reports, branches, PRs, tests, CI and monitoring.
- Omit models, subagents, tools and output formats unless they are the topic.
- For reviews, name what is being reviewed and its durable concern. For research, name the question domain.
- Do not claim completion or copy and truncate a thread message.
{avoid}
- Avoid quotes, labels, filler and trailing punctuation.
- Use attached images as primary context for UI issues. If a linked PR or issue is the only subject, use the stated action plus its number. Do not infer the subject from local git history.");
    if previous.is_some() {
        prompt.push_str("\n- Keep the previous title if it is already accurate. Otherwise return a meaningfully improved title.");
    }
    prompt.push_str(&format!("\n\n{content}:\n{message}"));
    if !instructions.trim().is_empty() {
        prompt.push_str(&format!(
            "\n\nTitle instructions from the user:\n{}",
            instructions.trim()
        ));
    }
    if !attachments.is_empty() {
        let metadata = attachments
            .iter()
            .map(|a| format!("- {} ({}, {} bytes)", a.name, a.mime_type, a.size_bytes))
            .collect::<Vec<_>>()
            .join("\n");
        prompt.push_str(&format!(
            "\n\nAttachment metadata:\n{}",
            limit_message(&metadata, 4_000)
        ));
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_answer_matches_t3s_whitespace_wrapping_and_unicode_boundary() {
        assert_eq!(
            clean_title(r#"{"title":"  \"Fix    checkout\"\nsecond line "}"#).unwrap(),
            "Fix checkout"
        );
        assert_eq!(clean_title("`  `").unwrap(), "New thread");
        assert!(clean_title("'title'").is_err());
        assert_eq!(
            clean_title(&"😃".repeat(75)).unwrap(),
            format!("{}...", "😃".repeat(58))
        );
    }

    fn message(id: &str, role: &str, text: String, streaming: bool) -> ConversationMessage {
        serde_json::from_value(json!({
            "id": id, "threadId": "thread", "role": role, "text": text,
            "createdBy": "user", "creationSource": "web", "streaming": streaming,
            "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z",
            "attachments": [],
        }))
        .unwrap()
    }

    #[test]
    fn regenerated_context_keeps_the_first_request_and_excludes_streaming_or_system_messages() {
        let (body, _) = context(&[
            message(
                "first",
                "user",
                format!("Original subject {} tail", "a".repeat(4_000)),
                false,
            ),
            message("system", "system", "PRIVATE SYSTEM TEXT".into(), false),
            message("streaming", "assistant", "UNFINISHED".into(), true),
            message(
                "answer",
                "assistant",
                format!("First answer {}", "b".repeat(4_000)),
                false,
            ),
            message(
                "last",
                "user",
                format!("New user details {}", "😃".repeat(3_000)),
                false,
            ),
        ])
        .unwrap();
        assert!(body.starts_with("[Earlier content truncated]\n\nUSER:\nOriginal subject"));
        assert!(body.contains("tail\n\nASSISTANT:\nFirst answer"));
        assert!(body.contains("\n\nUSER:\nNew user details"));
        assert!(!body.contains("PRIVATE SYSTEM TEXT"));
        assert!(!body.contains("UNFINISHED"));
        assert!(units(&body) <= 8_000);
    }
}

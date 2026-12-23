//! Answers to provider questions from the paired chat.

use kiln_protocol::{
    ids::{RuntimeRequestId, ThreadId},
    orchestration::{
        Command, ResponseCapability, RuntimeRequestKind, RuntimeRequestStatus, ThreadProjection,
        TurnItem, TurnItemBody, UserInputQuestion,
    },
    telegram::Mode,
};
use kiln_store::{
    TelegramButton, TelegramChoice, TelegramQuestionChoice as Choice, TelegramQuestionDraft,
};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use super::{Service, notify::Recipient};
use crate::orchestrator::DispatchError;

const STALE: &str = "This question is no longer pending.";
const UNAVAILABLE: &str = "Could not answer a Telegram question.";

pub(super) enum TextAnswer {
    PassThrough,
    Handled(Option<String>),
}

pub(super) fn pending_questions<'a>(
    source: &'a ThreadProjection,
    id: &RuntimeRequestId,
) -> Option<&'a [UserInputQuestion]> {
    if source.thread.deleted_at.is_some()
        || source.thread.archived_at.is_some()
        || !source.runtime_requests.iter().any(|request| {
            &request.id == id
                && request.kind == RuntimeRequestKind::UserInput
                && request.status == RuntimeRequestStatus::Pending
                && matches!(request.response_capability, ResponseCapability::Live { .. })
        })
    {
        return None;
    }
    source
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find_map(|item| match &item.body {
            TurnItemBody::UserInputRequest(asked) if &asked.request_id == id => {
                Some(asked.questions.as_slice())
            }
            _ => None,
        })
}

enum Input<'a> {
    Text(&'a str),
    Button(Choice),
}

enum Next {
    Stay(String),
    Advance(Option<Value>),
}

fn option_value(question: &UserInputQuestion, index: usize) -> Option<&str> {
    let option = question.options.get(index)?;
    Some(option.value.as_deref().unwrap_or(option.label.trim()))
}

fn apply_input(
    question: &UserInputQuestion,
    draft: &mut TelegramQuestionDraft,
    input: Input<'_>,
) -> Next {
    use Next::{Advance, Stay};
    match input {
        Input::Text(_) if question.allow_custom_answer == Some(false) => {
            Stay("Choose one of the offered answers.".into())
        }
        Input::Text(text) => {
            let text = if question.initial_answer.is_some() {
                text
            } else {
                text.trim()
            };
            if text.is_empty() && question.required != Some(false) {
                Stay("Type an answer or choose an option.".into())
            } else {
                Advance(Some(json!(text)))
            }
        }
        Input::Button(Choice::Option(index)) => {
            let Some(value) = option_value(question, index) else {
                return Stay(STALE.into());
            };
            if question.multi_select != Some(true) {
                return Advance(Some(json!(value)));
            }
            if draft.selected.contains(&index) {
                return Stay("Already selected.".into());
            }
            draft.selected.push(index);
            let labels: Vec<_> = draft
                .selected
                .iter()
                .filter_map(|index| question.options.get(*index))
                .map(|option| option.label.as_str())
                .collect();
            Stay(format!("Selected: {}", labels.join(", ")))
        }
        Input::Button(Choice::Confirm) => {
            let selected: Vec<_> = draft
                .selected
                .iter()
                .filter_map(|index| option_value(question, *index))
                .collect();
            if selected.is_empty() && question.required == Some(true) {
                Stay("Choose at least one option.".into())
            } else {
                Advance(Some(json!(selected)))
            }
        }
        Input::Button(Choice::Clear) => {
            draft.selected.clear();
            Stay("Selection cleared.".into())
        }
        Input::Button(Choice::Skip) => Advance(question.options.is_empty().then_some(json!(""))),
    }
}

impl Service {
    pub(super) async fn answer_question_text(
        &self,
        recipient: Recipient,
        topic_thread: &ThreadId,
        command_id: &str,
        text: &str,
        connection: &watch::Receiver<u64>,
    ) -> Result<TextAnswer, &'static str> {
        let store = &self.0.storage.store;
        let drafts = store
            .telegram_question_drafts(
                recipient.bot_id,
                recipient.account.chat_id,
                topic_thread,
                command_id,
            )
            .map_err(|_| UNAVAILABLE)?;
        if drafts.iter().any(Option::is_none) {
            return Ok(TextAnswer::Handled(None));
        }
        let drafts = || drafts.iter().flatten();
        let replay = drafts().find(|draft| {
            draft
                .last_input
                .as_ref()
                .is_some_and(|(id, _)| id == command_id)
        });
        // A replay belongs to the same request, even if another question is now waiting here.
        for draft in replay
            .into_iter()
            .chain(drafts().filter(|_| replay.is_none()))
        {
            if replay.is_some()
                && draft
                    .last_input
                    .as_ref()
                    .is_some_and(|(_, step)| *step != draft.step)
            {
                break;
            }
            let projection = self.question_source(&draft.thread_id).await?;
            let Some(questions) = projection
                .as_ref()
                .and_then(|source| pending_questions(source, &draft.request_id))
                .filter(|questions| draft.step < questions.len())
            else {
                continue;
            };
            let answer = self
                .apply_answer(
                    recipient,
                    draft.clone(),
                    questions,
                    command_id,
                    Input::Text(text),
                    connection,
                )
                .await?;
            return Ok(TextAnswer::Handled(
                (!matches!(answer.as_str(), "Answered." | "Answer saved.")).then_some(answer),
            ));
        }
        Ok(if replay.is_some() {
            TextAnswer::Handled(None)
        } else {
            TextAnswer::PassThrough
        })
    }

    pub(super) async fn answer_question_press(
        &self,
        recipient: Recipient,
        command_id: &str,
        button: TelegramButton,
        connection: &watch::Receiver<u64>,
    ) -> Result<String, &'static str> {
        let TelegramChoice::Question { step, action } = button.choice else {
            return Ok(STALE.into());
        };
        let (bot, chat) = (recipient.bot_id, recipient.account.chat_id);
        let draft = self
            .0
            .storage
            .store
            .telegram_question_draft(bot, chat, &button.thread_id, &button.request_id)
            .map_err(|_| UNAVAILABLE)?;
        let Some(draft) = draft.filter(|draft| draft.step == step) else {
            return Ok(STALE.into());
        };
        let projection = self.question_source(&button.thread_id).await?;
        let Some(questions) = projection
            .as_ref()
            .and_then(|source| pending_questions(source, &button.request_id))
            .filter(|questions| step < questions.len())
        else {
            return Ok(STALE.into());
        };
        self.apply_answer(
            recipient,
            draft,
            questions,
            command_id,
            Input::Button(action),
            connection,
        )
        .await
    }

    async fn apply_answer(
        &self,
        recipient: Recipient,
        mut draft: TelegramQuestionDraft,
        questions: &[UserInputQuestion],
        command_id: &str,
        input: Input<'_>,
        connection: &watch::Receiver<u64>,
    ) -> Result<String, &'static str> {
        let question = &questions[draft.step];
        if matches!(input, Input::Text(_)) {
            draft.last_input = Some((command_id.into(), draft.step));
        }
        let next = apply_input(question, &mut draft, input);
        let advanced = matches!(next, Next::Advance(_));
        let mut final_answer = None;
        let reply = match next {
            Next::Stay(reply) => reply,
            Next::Advance(value) if draft.step + 1 == questions.len() => {
                let mut answers = draft.answers.clone();
                answers.extend(value.map(|value| (question.id.clone(), value)));
                final_answer = Some(answers);
                "Answered.".into()
            }
            Next::Advance(value) => {
                draft
                    .answers
                    .extend(value.map(|value| (question.id.clone(), value)));
                draft.selected.clear();
                draft.step += 1;
                "Answer saved.".into()
            }
        };
        {
            // Held so a revoked chat cannot save an answer under its old pairing.
            let state = self.0.state.lock().unwrap();
            if state.config.mode != Mode::FullContent
                || connection.has_changed().unwrap_or(true)
                || state.config.paired != Some(recipient.account)
                || state.config.bot.as_ref().map(|bot| bot.id) != Some(recipient.bot_id)
                || !self
                    .0
                    .storage
                    .store
                    .save_telegram_question_draft(
                        recipient.bot_id,
                        recipient.account.chat_id,
                        &draft,
                    )
                    .map_err(|_| UNAVAILABLE)?
            {
                return Ok(STALE.into());
            }
        }
        if let Some(answers) = final_answer {
            return self
                .submit_question(&draft.thread_id, &draft.request_id, command_id, answers)
                .await;
        }
        if advanced {
            self.0.question_changed.notify_one();
        }
        Ok(reply)
    }

    async fn question_source(
        &self,
        thread: &ThreadId,
    ) -> Result<Option<ThreadProjection>, &'static str> {
        self.0
            .orchestrator
            .projection(thread)
            .await
            .map_err(|_| UNAVAILABLE)
    }

    async fn submit_question(
        &self,
        thread: &ThreadId,
        request: &RuntimeRequestId,
        command_id: &str,
        answers: Map<String, Value>,
    ) -> Result<String, &'static str> {
        let command: Command = serde_json::from_value(json!({
            "type": "runtime-request.respond",
            "commandId": command_id,
            "threadId": thread,
            "requestId": request,
            "answers": answers,
        }))
        .map_err(|_| UNAVAILABLE)?;
        self.0.options.pauses.reach(super::pauses::COMMIT).await;
        match self.0.orchestrator.dispatch(command).await {
            Ok(_) => Ok("Answered.".into()),
            Err(DispatchError::Rejected(reason)) => {
                let projection = self.question_source(thread).await?;
                Ok(
                    if projection
                        .as_ref()
                        .and_then(|source| pending_questions(source, request))
                        .is_some()
                    {
                        reason
                    } else {
                        STALE.into()
                    },
                )
            }
            Err(DispatchError::Internal(error)) => {
                tracing::warn!(%error, "A Telegram question answer failed");
                Err(UNAVAILABLE)
            }
        }
    }
}

//! Answers to provider questions from the paired chat.

use super::{Committed, Service, gate::Grant, messages::Routed, notify::Recipient};
use kiln_protocol::{
    ids::{RuntimeRequestId, ThreadId},
    orchestration::{
        Command, ResponseCapability, RuntimeRequestKind, RuntimeRequestStatus, ThreadProjection,
        TurnItem, TurnItemBody, UserInputQuestion,
    },
};
use kiln_store::{
    TelegramButton, TelegramChoice, TelegramQuestionChoice as Choice, TelegramQuestionDraft,
    TelegramRoute, TelegramTypedAnswer,
};
use serde_json::{Map, Value, json};

const STALE: &str = "This question is no longer pending.";
const UNAVAILABLE: &str = "Could not answer a Telegram question.";
pub(super) const ANSWERED: &str = "Answered.";
const ON_ITS_WAY: &str =
    "The question here is still on its way, so nothing was sent. Answer it when it arrives.";
const SNOOZED: &str = "This thread is snoozed and has a question waiting, so nothing was sent. Unsnooze it, or \
     answer in Kiln.";
/// How long typed text waits for a question that is being sent right now.
const SHOWING_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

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
    questions_of(source, id)
}

/// The questions of a request, whatever has become of it.
pub(super) fn questions_of<'a>(
    source: &'a ThreadProjection,
    id: &RuntimeRequestId,
) -> Option<&'a [UserInputQuestion]> {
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

/// The questions of a thread that a live session is waiting on. One whose details have not
/// arrived yet counts, with none; one that neither text nor a button can answer does not.
fn answerable(
    source: &ThreadProjection,
) -> impl Iterator<Item = (&ThreadId, &RuntimeRequestId, &[UserInputQuestion])> {
    source.runtime_requests.iter().filter_map(|request| {
        let live = source.thread.deleted_at.is_none()
            && source.thread.archived_at.is_none()
            && request.kind == RuntimeRequestKind::UserInput
            && request.status == RuntimeRequestStatus::Pending
            && matches!(request.response_capability, ResponseCapability::Live { .. });
        if !live {
            return None;
        }
        let questions = pending_questions(source, &request.id).unwrap_or_default();
        let closed =
            |q: &UserInputQuestion| q.options.is_empty() && q.allow_custom_answer == Some(false);
        (!questions.first().is_some_and(closed)).then_some((
            &source.thread.id,
            &request.id,
            questions,
        ))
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
    /// Takes typed text as the answer to the question waiting in this topic, going by the
    /// requests themselves rather than by what has been delivered. `None`: nothing is asked.
    pub(super) async fn route_answer(
        &self,
        recipient: Recipient,
        thread: &ThreadId,
        sources: &[ThreadProjection],
        command_id: &str,
        text: &str,
        grant: Grant,
    ) -> Result<Option<Routed>, &'static str> {
        let waiting: Vec<_> = sources.iter().flat_map(answerable).collect();
        if waiting.is_empty() {
            return Ok(None);
        }
        let shown = match self.shown_question(recipient, thread, &waiting)? {
            Some(shown) => Some(shown),
            None => {
                // It may have just landed and not yet be recorded.
                let _ = tokio::time::timeout(SHOWING_WAIT, self.0.showing.lock()).await;
                self.shown_question(recipient, thread, &waiting)?
            }
        };
        if let Some((draft, questions)) = shown {
            let input = Input::Text(text);
            let route = self
                .take_answer(recipient, draft, questions, input, command_id, grant)
                .await?;
            let route = match route {
                Some(route) => route,
                None => self
                    .record_route(
                        recipient,
                        command_id,
                        TelegramRoute::Say {
                            text: Some(STALE.into()),
                        },
                        grant,
                    )
                    .map_err(|_| UNAVAILABLE)?,
            };
            return Ok(Some(Routed::To(route)));
        }
        let snoozed = self
            .active_thread(thread)?
            .is_some_and(|shell| kiln_domain::is_snoozed(&shell, self.0.options.clock.now()));
        let route = TelegramRoute::Say {
            text: Some(if snoozed { SNOOZED } else { ON_ITS_WAY }.into()),
        };
        let route = self
            .record_route(recipient, command_id, route, grant)
            .map_err(|_| UNAVAILABLE)?;
        Ok(Some(Routed::To(route)))
    }

    /// The first of these questions whose current step the chat has been shown in full.
    fn shown_question<'a>(
        &self,
        recipient: Recipient,
        thread: &ThreadId,
        waiting: &[(&'a ThreadId, &'a RuntimeRequestId, &'a [UserInputQuestion])],
    ) -> Result<Option<(TelegramQuestionDraft, &'a [UserInputQuestion])>, &'static str> {
        for &(source, request, questions) in waiting {
            let draft = self
                .0
                .storage
                .store
                .telegram_question_draft(
                    recipient.bot_id,
                    recipient.account.chat_id,
                    source,
                    request,
                )
                .map_err(|_| UNAVAILABLE)?;
            if let Some(draft) = draft.filter(|draft| {
                &draft.topic_thread_id == thread
                    && draft.shown == Some(draft.step)
                    && draft.step < questions.len()
            }) {
                return Ok(Some((draft, questions)));
            }
        }
        Ok(None)
    }

    pub(super) async fn answer_question_press(
        &self,
        recipient: Recipient,
        command_id: &str,
        button: TelegramButton,
        grant: Grant,
    ) -> Result<String, &'static str> {
        let TelegramChoice::Question { step, action } = button.choice else {
            return Ok(STALE.into());
        };
        let (bot, chat) = (recipient.bot_id, recipient.account.chat_id);
        if let Some(recorded) = self
            .0
            .storage
            .store
            .telegram_route(bot, command_id)
            .map_err(|_| UNAVAILABLE)?
        {
            return match recorded {
                TelegramRoute::Answer {
                    thread_id,
                    request_id,
                    answers,
                    ..
                } => {
                    self.submit_question(&thread_id, &request_id, command_id, answers, grant, None)
                        .await
                }
                _ => Ok(String::new()),
            };
        }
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
        let input = Input::Button(action);
        Ok(
            match self
                .take_answer(recipient, draft, questions, input, command_id, grant)
                .await?
            {
                Some(TelegramRoute::Answer {
                    thread_id,
                    request_id,
                    answers,
                    ..
                }) => {
                    self.submit_question(&thread_id, &request_id, command_id, answers, grant, None)
                        .await?
                }
                Some(TelegramRoute::Say { text }) => text.unwrap_or_else(|| "Answer saved.".into()),
                _ => STALE.into(),
            },
        )
    }

    /// Saves what an answer does to the draft, and returns what is left to do: submit every
    /// answer, or say something. The update route is saved with it, under `command_id`.
    /// `None`: the question is no longer the chat's to answer.
    async fn take_answer(
        &self,
        recipient: Recipient,
        mut draft: TelegramQuestionDraft,
        questions: &[UserInputQuestion],
        input: Input<'_>,
        command_id: &str,
        grant: Grant,
    ) -> Result<Option<TelegramRoute>, &'static str> {
        let question = &questions[draft.step];
        let mut advanced = false;
        let typed = matches!(input, Input::Text(_));
        let route = match apply_input(question, &mut draft, input) {
            Next::Stay(reply) => TelegramRoute::Say { text: Some(reply) },
            Next::Advance(value) if draft.step + 1 == questions.len() => {
                let mut answers = draft.answers.clone();
                if !typed {
                    answers.extend(value.map(|value| (question.id.clone(), value)));
                }
                TelegramRoute::Answer {
                    thread_id: draft.thread_id.clone(),
                    request_id: draft.request_id.clone(),
                    answers,
                    typed: typed.then(|| TelegramTypedAnswer {
                        question_id: question.id.clone(),
                        trim: question.initial_answer.is_none(),
                    }),
                }
            }
            Next::Advance(value) => {
                draft
                    .answers
                    .extend(value.map(|value| (question.id.clone(), value)));
                draft.selected.clear();
                draft.step += 1;
                advanced = true;
                TelegramRoute::Say { text: None }
            }
        };
        self.0.options.pauses.reach(super::pauses::ROUTE).await;
        // Passed, so that a revoked chat cannot save an answer under its old pairing.
        let pass = self.0.gate.pass(grant).await;
        if pass.is_none() || !self.may_act(grant) {
            return self
                .record_route(recipient, command_id, TelegramRoute::Revoked, grant)
                .map(Some)
                .map_err(|_| UNAVAILABLE);
        }
        let record = (command_id, &route, self.now());
        if !self
            .0
            .storage
            .store
            .save_telegram_question_draft(
                recipient.bot_id,
                recipient.account.chat_id,
                &draft,
                record,
            )
            .map_err(|_| UNAVAILABLE)?
        {
            return Ok(None);
        }
        if advanced {
            self.0.question_changed.notify_one();
        }
        Ok(Some(route))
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

    pub(super) async fn submit_question(
        &self,
        thread: &ThreadId,
        request: &RuntimeRequestId,
        command_id: &str,
        answers: Map<String, Value>,
        grant: Grant,
        text: Option<super::messages::TextCommit>,
    ) -> Result<String, &'static str> {
        let command: Command = serde_json::from_value(json!({
            "type": "runtime-request.respond",
            "commandId": command_id,
            "threadId": thread,
            "requestId": request,
            "answers": answers,
        }))
        .map_err(|_| UNAVAILABLE)?;
        Ok(
            match self.commit_if(command, grant, UNAVAILABLE, text).await? {
                Committed::Done => ANSWERED.into(),
                Committed::Rejected(reason) => {
                    let projection = self.question_source(thread).await?;
                    let pending = projection
                        .as_ref()
                        .and_then(|source| pending_questions(source, request));
                    if pending.is_some() {
                        reason
                    } else {
                        STALE.into()
                    }
                }
                Committed::Revoked => STALE.into(),
            },
        )
    }
}

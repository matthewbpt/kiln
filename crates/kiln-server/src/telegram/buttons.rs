//! What a button press from the paired account does. A button's data is an opaque id; what it
//! stands for is looked up, so it survives a restart and can be revoked.

use kiln_protocol::{
    orchestration::{ApprovalDecision, Command, RuntimeRequestStatus},
    telegram::Mode,
};
use kiln_store::{TelegramButton, TelegramChoice};
use serde_json::json;

use super::{Service, client::BotClient, poll::Reply, updates::Press};
use crate::orchestrator::DispatchError;

const GONE: &str = "That button no longer works.";
const NOT_PENDING: &str = "This request is no longer pending.";
/// The most `answerCallbackQuery` takes.
const ANSWER_LIMIT: usize = 200;
const UNREADABLE: &str = "Could not act on a Telegram button.";

impl Service {
    /// Acts on a press before its update is saved, so anything done here must be safe to do
    /// again. Every press is answered, or Telegram leaves it spinning.
    pub(super) async fn on_press(
        &self,
        client: &BotClient,
        (bot_id, chat_id, update_id): (i64, i64, i64),
        press: &Press,
    ) -> Result<Vec<Reply>, &'static str> {
        let button = match &press.data {
            Some(data) => self
                .0
                .storage
                .store
                .telegram_button(bot_id, chat_id, data)
                .map_err(|_| UNREADABLE)?,
            None => None,
        };
        let mut replies = Vec::new();
        let answer = match button {
            Some(button) if matches!(button.choice, TelegramChoice::Decision(_)) => {
                let command_id = format!("telegram:{bot_id}:{update_id}");
                self.respond(command_id, button).await?
            }
            Some(button) => {
                let command_id =
                    format!("telegram:{bot_id}:{chat_id}:{update_id}:press:{}", press.id);
                self.answer_question_press((bot_id, chat_id), &command_id, button)
                    .await?
            }
            None => {
                let menu = match &press.data {
                    Some(data) => self
                        .0
                        .storage
                        .store
                        .telegram_menu_button(data)
                        .map_err(|_| UNREADABLE)?,
                    None => None,
                };
                match menu {
                    Some(menu) if self.0.state.lock().unwrap().config.mode == Mode::FullContent => {
                        let (answer, reply) =
                            self.on_menu((bot_id, chat_id), menu, &press.message)?;
                        replies.extend(reply);
                        answer
                    }
                    _ => GONE.into(),
                }
            }
        };
        // A late answer is refused; that is no reason to handle the press again.
        let answer: String = answer.chars().take(ANSWER_LIMIT).collect();
        let _ = client.answer_press(&press.id, &answer).await;
        Ok(replies)
    }

    /// Makes the choice a button stands for, if its request is still waiting for one. Returns
    /// what to tell the user; `Err` leaves the press to be handled again.
    async fn respond(
        &self,
        command_id: String,
        button: TelegramButton,
    ) -> Result<String, &'static str> {
        let TelegramChoice::Decision(decision) = button.choice else {
            return Ok(GONE.into());
        };
        {
            let state = self.0.state.lock().unwrap();
            if !(state.config.remote_approvals && state.config.mode == Mode::FullContent) {
                return Ok(GONE.into());
            }
        }
        if !self.is_pending(&button).await? {
            return Ok(NOT_PENDING.into());
        }
        let command: Command = serde_json::from_value(json!({
            "type": "runtime-request.respond",
            "commandId": command_id,
            "threadId": button.thread_id,
            "requestId": button.request_id,
            "decision": decision,
        }))
        .map_err(|_| UNREADABLE)?;
        match self.0.orchestrator.dispatch(command).await {
            Ok(_) => Ok(match decision {
                ApprovalDecision::Accept => "Approved.",
                _ => "Declined.",
            }
            .into()),
            // Answered elsewhere between the look and the answer.
            Err(DispatchError::Rejected(_)) if !self.is_pending(&button).await? => {
                Ok(NOT_PENDING.into())
            }
            Err(DispatchError::Rejected(reason)) => Ok(reason),
            Err(DispatchError::Internal(error)) => {
                tracing::warn!(%error, "A Telegram approval failed");
                Err(UNREADABLE)
            }
        }
    }

    async fn is_pending(&self, button: &TelegramButton) -> Result<bool, &'static str> {
        let projection = self
            .0
            .orchestrator
            .projection(&button.thread_id)
            .await
            .map_err(|_| UNREADABLE)?;
        Ok(projection.is_some_and(|projection| {
            projection.thread.deleted_at.is_none()
                && projection.runtime_requests.iter().any(|request| {
                    request.id == button.request_id
                        && request.status == RuntimeRequestStatus::Pending
                })
        }))
    }
}

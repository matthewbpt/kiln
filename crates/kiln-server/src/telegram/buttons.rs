//! What a button press from the paired account does. A button's data is an opaque id; what it
//! stands for is looked up, so it survives a restart and can be revoked.

use kiln_protocol::{
    orchestration::{ApprovalDecision, Command, RuntimeRequestStatus},
    telegram::Mode,
};
use kiln_store::{TelegramButton, TelegramChoice, TelegramMenuAction};
use serde_json::json;
use tokio::sync::watch;

use super::{
    CHANGED, Service,
    client::{BotClient, Button, Text},
    notify::Recipient,
    poll::Reply,
    updates::Press,
};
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
        recipient: Recipient,
        update_id: i64,
        press: &Press,
        connection: &watch::Receiver<u64>,
    ) -> Result<Vec<Reply>, &'static str> {
        let (bot_id, chat_id) = (recipient.bot_id, recipient.account.chat_id);
        if let Some(data) = &press.data
            && let Some((action, offered_at)) = self
                .0
                .storage
                .store
                .telegram_menu_button(data)
                .map_err(|_| UNREADABLE)?
            && self.full_content(connection)
        {
            let here = |text| Reply::new(chat_id, press.message.message_thread_id, text);
            return Ok(match action {
                TelegramMenuAction::SnoozeThread { thread_id, minutes } => {
                    let command_id = format!(
                        "telegram:{bot_id}:{chat_id}:{update_id}:snooze:{}",
                        press.id
                    );
                    let answer = self.snooze_thread(thread_id, minutes, command_id).await?;
                    answer_press(client, press, &answer).await;
                    Vec::new()
                }
                TelegramMenuAction::ThreadPage { page } => {
                    answer_press(client, press, "").await;
                    vec![here(self.threads_page(page, connection).await?)]
                }
                TelegramMenuAction::OpenThread { thread_id } => {
                    answer_press(client, press, "").await;
                    vec![here(
                        self.open_thread(client, recipient, &thread_id, connection)
                            .await?,
                    )]
                }
                action => {
                    let (answer, reply) = self.on_menu(
                        (bot_id, chat_id),
                        (action, offered_at),
                        &press.message,
                        connection,
                    )?;
                    answer_press(client, press, &answer).await;
                    reply.into_iter().collect()
                }
            });
        }
        let button = match &press.data {
            Some(data) => self
                .0
                .storage
                .store
                .telegram_button(bot_id, chat_id, data)
                .map_err(|_| UNREADABLE)?,
            None => None,
        };
        let answer = match button {
            Some(button) if matches!(button.choice, TelegramChoice::Decision(_)) => {
                let command_id = format!("telegram:{bot_id}:{update_id}");
                self.respond(command_id, button).await?
            }
            Some(button) => {
                let command_id =
                    format!("telegram:{bot_id}:{chat_id}:{update_id}:press:{}", press.id);
                self.answer_question_press(recipient, &command_id, button, connection)
                    .await?
            }
            None => GONE.into(),
        };
        answer_press(client, press, &answer).await;
        Ok(Vec::new())
    }

    pub(super) fn full_content(&self, connection: &watch::Receiver<u64>) -> bool {
        let state = self.0.state.lock().unwrap();
        state.config.mode == Mode::FullContent && !connection.has_changed().unwrap_or(true)
    }

    /// Builds a keyboard of opaque actions before it can be delivered to the paired account.
    pub(super) fn menu_text(
        &self,
        text: String,
        rows: Vec<Vec<(String, TelegramMenuAction)>>,
        connection: &watch::Receiver<u64>,
    ) -> Result<Text, &'static str> {
        let mut actions = Vec::new();
        let buttons = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(label, action)| {
                        let id = uuid::Uuid::new_v4().simple().to_string();
                        actions.push((id.clone(), action));
                        Button { label, data: id }
                    })
                    .collect()
            })
            .collect();
        let state = self.0.state.lock().unwrap();
        if state.config.mode != Mode::FullContent || connection.has_changed().unwrap_or(true) {
            return Err(CHANGED);
        }
        self.0
            .storage
            .store
            .save_telegram_menu_buttons(&actions, self.now())
            .map_err(|_| UNREADABLE)?;
        Ok(Text {
            buttons,
            ..Text::from(text)
        })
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
        self.0.options.pauses.reach(super::pauses::COMMIT).await;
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

async fn answer_press(client: &BotClient, press: &Press, answer: &str) {
    // A late answer is refused; that is no reason to handle the press again.
    let answer: String = answer.chars().take(ANSWER_LIMIT).collect();
    let _ = client.answer_press(&press.id, &answer).await;
}

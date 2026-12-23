//! What a button press from the paired account does. A button's data is an opaque id; what it
//! stands for is looked up, so it survives a restart and can be revoked.

use super::{
    CHANGED, Committed, Service,
    client::{BotClient, Button, Text},
    gate::Grant,
    messages,
    notify::Recipient,
    outbox::Patience,
    poll::Reply,
    updates::Press,
};
use kiln_protocol::orchestration::{ApprovalDecision, Command, RuntimeRequestStatus};
use kiln_store::{
    TelegramButton, TelegramChoice, TelegramMenuAction, TelegramMenuWait, TelegramRoute,
};
use serde_json::json;

pub(super) const GONE: &str = "That button no longer works.";
const NOT_PENDING: &str = "This request is no longer pending.";
/// The most `answerCallbackQuery` takes.
const ANSWER_LIMIT: usize = 200;
const UNREADABLE: &str = "Could not act on a Telegram button.";

#[derive(Clone, Copy)]
pub(super) struct MenuUpdate<'a> {
    pub recipient: Recipient,
    pub command_id: &'a str,
    pub grant: Grant,
}

impl Service {
    /// Acts on a press before its update is saved, so anything done here must be safe to do
    /// again. Every press is answered, or Telegram leaves it spinning.
    pub(super) async fn on_press(
        &self,
        client: &BotClient,
        recipient: Recipient,
        update_id: i64,
        press: &Press,
        grant: Grant,
    ) -> Result<Vec<Reply>, &'static str> {
        let (bot_id, chat_id) = (recipient.bot_id, recipient.account.chat_id);
        let command_id = messages::command_id(
            bot_id,
            chat_id,
            update_id,
            format_args!("press:{}", press.id),
        );
        let menu = MenuUpdate {
            recipient,
            command_id: &command_id,
            grant,
        };
        if matches!(
            self.0
                .storage
                .store
                .telegram_route(bot_id, &command_id)
                .map_err(|_| UNREADABLE)?,
            Some(TelegramRoute::Menu)
        ) {
            self.answer_press(client, press, "", grant).await;
            return Ok(Vec::new());
        }
        if let Some(data) = &press.data
            && let Some((action, offered_at)) = self
                .0
                .storage
                .store
                .telegram_menu_button(data)
                .map_err(|_| UNREADABLE)?
            && self.may_act(grant)
        {
            let here = |text| Reply::new(chat_id, press.message.message_thread_id, text);
            return Ok(match action {
                TelegramMenuAction::SnoozeThread { thread_id, minutes } => {
                    let answer = self
                        .snooze_thread(thread_id, minutes, command_id, grant)
                        .await?;
                    self.answer_press(client, press, &answer, grant).await;
                    Vec::new()
                }
                TelegramMenuAction::ThreadPage { page } => {
                    self.answer_press(client, press, "", grant).await;
                    vec![here(self.threads_page(page, menu).await?)]
                }
                TelegramMenuAction::OpenThread { thread_id } => {
                    let text = self
                        .open_thread(client, recipient, &thread_id, grant)
                        .await?;
                    self.record_menu(menu, &[], TelegramMenuWait::Keep).await?;
                    self.answer_press(client, press, "", grant).await;
                    vec![here(text)]
                }
                action => {
                    let (answer, reply) = self
                        .on_menu(menu, (action, offered_at), &press.message)
                        .await?;
                    self.answer_press(client, press, &answer, grant).await;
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
        let (answer, response_grant) = match button {
            Some(button) if matches!(button.choice, TelegramChoice::Decision(_)) => (
                self.respond(command_id, button, grant).await?,
                grant.for_approvals(),
            ),
            Some(button) => (
                self.answer_question_press(recipient, &command_id, button, grant)
                    .await?,
                grant,
            ),
            None => (GONE.into(), grant),
        };
        self.answer_press(client, press, &answer, response_grant)
            .await;
        Ok(Vec::new())
    }

    /// Builds a keyboard of opaque actions before it can be delivered to the paired account.
    pub(super) async fn menu_text(
        &self,
        text: String,
        rows: Vec<Vec<(String, TelegramMenuAction)>>,
        menu: MenuUpdate<'_>,
        waiting: TelegramMenuWait<'_>,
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
        self.record_menu(menu, &actions, waiting).await?;
        Ok(Text {
            buttons,
            ..Text::from(text)
        })
    }

    pub(super) async fn record_menu(
        &self,
        menu: MenuUpdate<'_>,
        buttons: &[(String, TelegramMenuAction)],
        waiting: TelegramMenuWait<'_>,
    ) -> Result<(), &'static str> {
        let pass = self.0.gate.pass(menu.grant).await;
        if pass.is_none() || !self.may_act(menu.grant) {
            return Err(CHANGED);
        }
        let recipient = menu.recipient;
        self.0
            .storage
            .store
            .save_telegram_menu(
                (recipient.bot_id, recipient.account.chat_id),
                menu.command_id,
                self.now(),
                buttons,
                waiting,
            )
            .map_err(|_| UNREADABLE)
    }

    /// Makes the choice a button stands for, if its request is still waiting for one. Returns
    /// what to tell the user; `Err` leaves the press to be handled again.
    async fn respond(
        &self,
        command_id: String,
        button: TelegramButton,
        grant: Grant,
    ) -> Result<String, &'static str> {
        let TelegramChoice::Decision(decision) = button.choice else {
            return Ok(GONE.into());
        };
        let grant = grant.for_approvals();
        if !(self.may_act(grant) && self.0.state.lock().unwrap().config.remote_approvals) {
            return Ok(GONE.into());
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
        Ok(match self.commit(command, grant, UNREADABLE).await? {
            Committed::Done => match decision {
                ApprovalDecision::Accept => "Approved.".into(),
                _ => "Declined.".into(),
            },
            // Answered elsewhere between the look and the answer.
            Committed::Rejected(_) if !self.is_pending(&button).await? => NOT_PENDING.into(),
            Committed::Rejected(reason) => reason,
            Committed::Revoked => GONE.into(),
        })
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

    async fn answer_press(&self, client: &BotClient, press: &Press, answer: &str, grant: Grant) {
        // Empty acknowledgements and the fixed revoked-button reply carry no thread content.
        if answer.is_empty() || answer == GONE {
            let _ = client.answer_press(&press.id, answer).await;
            return;
        }

        let answer: String = answer.chars().take(ANSWER_LIMIT).collect();
        let sent = self
            .0
            .outbox
            .run(
                Patience::Brief,
                Some(grant),
                async || self.may_act(grant),
                || async {
                    self.0
                        .options
                        .pauses
                        .reach(super::pauses::CALLBACK_SEND)
                        .await;
                    client.answer_press(&press.id, &answer).await
                },
            )
            .await;
        if matches!(sent, Ok(None)) {
            // Clear the spinner even if the chat has lost access to the answer.
            let _ = client.answer_press(&press.id, "").await;
        }
    }
}

/// The row that turns the pages of a menu, if it has more than one.
pub(super) fn page_turns(
    page: usize,
    pages: usize,
    action: impl Fn(usize) -> TelegramMenuAction,
) -> Option<Vec<(String, TelegramMenuAction)>> {
    let previous = (page > 0).then(|| ("‹ Previous".to_owned(), action(page - 1)));
    let next = (page + 1 < pages).then(|| ("Next ›".to_owned(), action(page + 1)));
    let row: Vec<_> = previous.into_iter().chain(next).collect();
    (!row.is_empty()).then_some(row)
}

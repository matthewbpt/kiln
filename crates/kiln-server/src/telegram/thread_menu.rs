//! Browsing active threads and opening their Telegram topics.

use std::{cmp::Reverse, collections::HashMap};

use super::{
    CHANGED, Service, UNTITLED,
    buttons::page_turns,
    client::{BotClient, Text},
    commands::{COMMAND_FAILED, THREAD_GONE},
    gate::Grant,
    notify::Recipient,
};
use chrono::{DateTime, Utc};
use kiln_domain::{
    alerts::{RequestKind, Target, child_requests, thread_target},
    is_snoozed,
};
use kiln_protocol::{
    ids::ThreadId,
    orchestration::{ProviderFailureClass, RuntimeRequestKind, ShellThreadStatus, ThreadShell},
};
use kiln_store::TelegramMenuAction;

const PAGE_SIZE: usize = 8;
const TITLE_LIMIT: usize = 36;

fn status(
    thread: &ThreadShell,
    child_needs_user: bool,
    now: DateTime<Utc>,
) -> (bool, &'static str) {
    use ShellThreadStatus::*;

    if let Some(request) = &thread.pending_runtime_request {
        return (
            true,
            if request.kind == RuntimeRequestKind::UserInput {
                "Needs an answer"
            } else {
                "Needs approval"
            },
        );
    }
    if child_needs_user || thread.pending_guest_message_count.unwrap_or(0) > 0 {
        return (true, "Needs attention");
    }
    if is_snoozed(thread, now) {
        return (false, "Snoozed");
    }
    match thread.status {
        Idle => (false, "Idle"),
        Preparing => (false, "Preparing"),
        Queued => (false, "Queued"),
        Starting => (false, "Starting"),
        Running => (false, "Running"),
        Waiting => (false, "Waiting"),
        Completed => (false, "Completed"),
        Interrupted => (false, "Stopped"),
        Failed if thread.last_error_class == Some(Some(ProviderFailureClass::UsageLimit)) => {
            (true, "Usage limited")
        }
        Failed => (true, "Failed"),
        Cancelled => (false, "Cancelled"),
        RolledBack => (false, "Rolled back"),
    }
}

fn thread_label(title: &str, status: &str) -> String {
    let mut chars = title.trim().chars();
    let mut label: String = chars.by_ref().take(TITLE_LIMIT).collect();
    if chars.next().is_some() {
        label.push('…');
    }
    if label.is_empty() {
        label = UNTITLED.into();
    }
    format!("{label} — {status}")
}

impl Service {
    pub(super) async fn threads_page(
        &self,
        page: usize,
        menu: super::buttons::MenuUpdate<'_>,
    ) -> Result<Text, &'static str> {
        let snapshot = self
            .0
            .orchestrator
            .blocking(|store| store.shell_snapshot())
            .await
            .map_err(|_| COMMAND_FAILED)?;
        let targets: HashMap<_, _> = snapshot
            .threads
            .iter()
            .map(|thread| (&thread.id, thread_target(thread)))
            .collect();
        let child_requests = child_requests(snapshot.threads.iter().map(|thread| {
            let waiting = thread.pending_runtime_request.as_ref();
            // Which kind does not matter here, only that one is waiting.
            let kind = waiting.map(|_| RequestKind::Approval);
            (&thread.id, &targets[&thread.id], kind)
        }));
        let now = self.0.options.clock.now();
        let mut threads: Vec<_> = snapshot
            .threads
            .iter()
            .filter(|thread| targets.get(&thread.id) == Some(&Target::Thread))
            .map(|thread| {
                let (needs_user, status) =
                    status(thread, child_requests.contains_key(&thread.id), now);
                (thread, needs_user, status)
            })
            .collect();
        if threads.is_empty() {
            return Ok("There are no active threads.".into());
        }
        threads.sort_unstable_by_key(|(thread, needs_user, _)| {
            (Reverse(*needs_user), Reverse(thread.updated_at), &thread.id)
        });
        let pages = threads.len().div_ceil(PAGE_SIZE);
        let page = page.min(pages - 1);
        let mut rows: Vec<_> = threads
            .chunks(PAGE_SIZE)
            .nth(page)
            .expect("page in range")
            .iter()
            .map(|(thread, _, status)| {
                vec![(
                    thread_label(&thread.title, status),
                    TelegramMenuAction::OpenThread {
                        thread_id: thread.id.clone(),
                    },
                )]
            })
            .collect();
        rows.extend(page_turns(page, pages, |page| {
            TelegramMenuAction::ThreadPage { page }
        }));
        self.menu_text(
            format!("Active threads ({}/{pages})", page + 1),
            rows,
            menu,
            kiln_store::TelegramMenuWait::Keep,
        )
        .await
    }

    pub(super) async fn open_thread(
        &self,
        client: &BotClient,
        recipient: Recipient,
        thread: &ThreadId,
        grant: Grant,
    ) -> Result<Text, &'static str> {
        if self.active_thread(thread)?.is_none() {
            return Ok(THREAD_GONE.into());
        }
        let applies = async || {
            self.may_act(grant)
                && self
                    .active_thread(thread)
                    .is_ok_and(|thread| thread.is_some())
        };
        let topic = match self
            .open_thread_topic(recipient, client, thread, grant, applies)
            .await
        {
            Ok(Some(topic)) => topic,
            Ok(None) => return Ok("That thread's topic is no longer available.".into()),
            Err(error) => {
                return Ok(format!("Could not open the topic. {}", error.message()).into());
            }
        };
        let state = self.0.state.lock().unwrap();
        let bot = state.config.bot.as_ref().ok_or(CHANGED)?;
        Ok(format!(
            "Open the thread in Telegram\nhttps://t.me/{}/{topic}",
            bot.username
        )
        .into())
    }
}

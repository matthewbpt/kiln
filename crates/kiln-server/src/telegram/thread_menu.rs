//! Browsing active threads and opening their Telegram topics.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
};

use chrono::{DateTime, Utc};
use kiln_domain::alerts::{Target, listed_ancestor, thread_target};
use kiln_protocol::{
    ids::ThreadId,
    orchestration::{ProviderFailureClass, RuntimeRequestKind, ShellThreadStatus, ThreadShell},
};
use kiln_store::TelegramMenuAction;
use tokio::sync::watch;

use super::{
    CHANGED, Service,
    client::{BotClient, Text},
    commands::COMMAND_FAILED,
    notify::Recipient,
};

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
    if thread
        .snoozed_until
        .flatten()
        .is_some_and(|until| until.as_datetime() > now)
    {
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
        label = "Untitled thread".into();
    }
    format!("{label} — {status}")
}

impl Service {
    pub(super) async fn threads_page(
        &self,
        page: usize,
        connection: &watch::Receiver<u64>,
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
        let child_requests: HashSet<_> = snapshot
            .threads
            .iter()
            .filter(|thread| thread.pending_runtime_request.is_some())
            .filter_map(|thread| match targets.get(&thread.id)? {
                Target::Parent(parent) => listed_ancestor(parent, |id| targets.get(id)),
                _ => None,
            })
            .collect();
        let now = self.0.options.clock.now();
        let mut threads: Vec<_> = snapshot
            .threads
            .iter()
            .filter(|thread| targets.get(&thread.id) == Some(&Target::Thread))
            .map(|thread| {
                let (needs_user, status) = status(thread, child_requests.contains(&thread.id), now);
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
        let mut navigation = Vec::new();
        if page > 0 {
            navigation.push((
                "Previous".into(),
                TelegramMenuAction::ThreadPage { page: page - 1 },
            ));
        }
        if page + 1 < pages {
            navigation.push((
                "Next".into(),
                TelegramMenuAction::ThreadPage { page: page + 1 },
            ));
        }
        if !navigation.is_empty() {
            rows.push(navigation);
        }
        self.menu_text(
            format!("Active threads ({}/{pages})", page + 1),
            rows,
            connection,
        )
    }

    pub(super) async fn open_thread(
        &self,
        client: &BotClient,
        recipient: Recipient,
        thread: &ThreadId,
        connection: &watch::Receiver<u64>,
    ) -> Result<Text, &'static str> {
        if self.active_thread(thread)?.is_none() {
            return Ok("That thread is archived or deleted.".into());
        }
        let applies = async || {
            self.full_content(connection)
                && self
                    .active_thread(thread)
                    .is_ok_and(|thread| thread.is_some())
        };
        let topic = match self
            .open_thread_topic(recipient, client, thread, applies)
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

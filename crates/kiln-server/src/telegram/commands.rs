//! The bot's slash commands: the one list its command menu shows, and the one place a command
//! is routed. A new command needs an entry in [`MENU`] and an arm in `on_command`.

use kiln_protocol::{
    ids::{RunId, ThreadId},
    orchestration::{Command, ThreadShell},
    telegram::Mode,
};
use kiln_store::{TelegramMenuAction, TelegramMenuWait, TelegramRoute};

use super::{
    CHANGED, Committed, Service, client::Text, describe::not_stopped, gate::Grant,
    notify::Recipient,
};

pub(super) const THREAD_GONE: &str = "That thread is archived or deleted.";
pub(super) const COMMAND_FAILED: &str = "Could not act on a Telegram command.";
const SNOOZE_DURATIONS: &[(i64, &str)] = &[(60, "1 hour"), (180, "3 hours"), (1440, "1 day")];

/// A command as the menu lists it.
#[derive(serde::Serialize)]
pub(super) struct Entry {
    /// 1-32 of `a-z`, `0-9` and `_`, without the slash.
    pub command: &'static str,
    pub description: &'static str,
}

/// The commands that work.
const MENU: &[Entry] = &[
    Entry {
        command: "new",
        description: "Start a new thread",
    },
    Entry {
        command: "threads",
        description: "Browse active threads and open their topics",
    },
    Entry {
        command: "stop",
        description: "Stop the current run in this topic",
    },
    Entry {
        command: "snooze",
        description: "Quiet alerts for the thread in this topic",
    },
    Entry {
        command: "help",
        description: "List Kiln commands",
    },
];

/// The menu of the paired chat in this mode.
pub(super) fn menu(mode: Mode) -> &'static [Entry] {
    match mode {
        Mode::FullContent => MENU,
        Mode::AlertsOnly => &[],
    }
}

pub(super) const TOPIC_POINTER: &str =
    "Use /threads to open a thread, or send /new to start one. See /help for commands.";

/// The command a message gives, if it is one: `/name` or `/name@bot`, then anything. A path
/// such as `/usr/bin` is not.
pub(super) fn named(text: &str) -> Option<&str> {
    let word = text.split_whitespace().next()?.strip_prefix('/')?;
    let name = word.split_once('@').map_or(word, |(name, _)| name);
    let valid = (1..=32).contains(&name.len())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    valid.then_some(name)
}

impl Service {
    /// What to say to a command. None of them reaches an agent.
    pub(super) async fn on_command(
        &self,
        name: &str,
        menu: super::buttons::MenuUpdate<'_>,
        topic: Option<i64>,
    ) -> Result<Text, &'static str> {
        let recipient = menu.recipient;
        let reply = match name {
            "new" => return self.new_command(menu).await,
            "threads" => return self.threads_page(0, menu).await,
            "snooze" => {
                let Some(thread) =
                    self.command_thread(recipient.bot_id, recipient.account.chat_id, topic)?
                else {
                    return Ok("Use /snooze in a thread's topic. Use /threads to open one.".into());
                };
                return self.snooze_menu(thread, menu).await;
            }
            // Telegram's own greeting, sent when the chat is opened.
            "start" => "Kiln is connected. See /help for commands.".into(),
            "help" => MENU
                .iter()
                .map(|entry| format!("/{} — {}", entry.command, entry.description))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => format!("Kiln has no /{name} command. See /help for commands."),
        };
        Ok(reply.into())
    }

    fn command_thread(
        &self,
        bot_id: i64,
        chat_id: i64,
        topic: Option<i64>,
    ) -> Result<Option<ThreadId>, &'static str> {
        match topic {
            Some(topic) => self
                .0
                .storage
                .store
                .telegram_topic_thread(bot_id, chat_id, topic)
                .map_err(|_| COMMAND_FAILED),
            None => Ok(None),
        }
    }

    pub(super) fn active_thread(
        &self,
        thread: &ThreadId,
    ) -> Result<Option<ThreadShell>, &'static str> {
        self.0
            .storage
            .store
            .thread_shell(thread)
            .map(|shell| shell.filter(|shell| shell.archived_at.is_none()))
            .map_err(|_| COMMAND_FAILED)
    }

    async fn snooze_menu(
        &self,
        thread_id: ThreadId,
        menu: super::buttons::MenuUpdate<'_>,
    ) -> Result<Text, &'static str> {
        if self.active_thread(&thread_id)?.is_none() {
            return Ok(THREAD_GONE.into());
        }
        let row = SNOOZE_DURATIONS
            .iter()
            .map(|&(minutes, label)| {
                (
                    label.into(),
                    TelegramMenuAction::SnoozeThread {
                        thread_id: thread_id.clone(),
                        minutes,
                    },
                )
            })
            .collect();
        self.menu_text(
            "Snooze this thread for…".into(),
            vec![row],
            menu,
            TelegramMenuWait::Keep,
        )
        .await
    }

    pub(super) async fn snooze_thread(
        &self,
        thread_id: ThreadId,
        minutes: i64,
        command_id: String,
        grant: Grant,
    ) -> Result<String, &'static str> {
        let Some(&(_, label)) = SNOOZE_DURATIONS
            .iter()
            .find(|&&(duration, _)| duration == minutes)
        else {
            return Ok("That snooze duration is no longer available.".into());
        };
        let until = self.0.options.clock.now() + chrono::Duration::minutes(minutes);
        self.dispatch_management(
            Command::ThreadSnooze {
                command_id: command_id.into(),
                thread_id,
                snoozed_until: until.to_rfc3339(),
            },
            &format!("Snoozed for {label}."),
            grant,
        )
        .await
    }

    /// What `/stop` here is to do. The run it stops is settled now, so that a replay cannot
    /// stop a later one.
    pub(super) fn stop_route(
        &self,
        recipient: Recipient,
        topic: Option<i64>,
    ) -> Result<TelegramRoute, &'static str> {
        let say = |text: &str| {
            Ok(TelegramRoute::Say {
                text: Some(text.to_owned()),
            })
        };
        let thread = self.command_thread(recipient.bot_id, recipient.account.chat_id, topic)?;
        let Some(thread_id) = thread else {
            return say("Use /stop in a thread's topic. Use /threads to open one.");
        };
        let Some(thread) = self.active_thread(&thread_id)? else {
            return say(THREAD_GONE);
        };
        let Some(run_id) = thread.active_run_id else {
            return say("Nothing is running in this topic.");
        };
        if thread.latest_run_id.as_ref() == Some(&run_id)
            && thread.latest_run_stop_requested == Some(true)
            && !self.did_not_stop(&thread_id)?
        {
            return say("The current run is already stopping.");
        }
        Ok(TelegramRoute::Stop { thread_id, run_id })
    }

    /// Whether the thread's provider goes on with a run that was stopped, so that it can be
    /// stopped again.
    fn did_not_stop(&self, thread: &ThreadId) -> Result<bool, &'static str> {
        let projection = self.0.storage.store.thread_projection(thread);
        let projection = projection.map_err(|_| COMMAND_FAILED)?;
        Ok(projection.is_some_and(|thread| not_stopped(&thread).is_some()))
    }

    pub(super) async fn stop(
        &self,
        thread_id: ThreadId,
        run_id: RunId,
        command_id: &str,
        grant: Grant,
    ) -> Result<String, &'static str> {
        self.dispatch_management(
            Command::RunInterrupt {
                command_id: command_id.into(),
                thread_id,
                run_id,
                reason: None,
                hold_queue: None,
            },
            "Stopping the current run.",
            grant,
        )
        .await
    }

    async fn dispatch_management(
        &self,
        command: Command,
        success: &str,
        grant: Grant,
    ) -> Result<String, &'static str> {
        Ok(match self.commit(command, grant, COMMAND_FAILED).await? {
            Committed::Done => success.into(),
            Committed::Rejected(reason) => reason,
            Committed::Revoked => CHANGED.into(),
        })
    }
}

//! `/new`: the projects as buttons, then the chosen one's next message as the prompt of a new
//! thread, launched as the desktop's new-thread page would launch it.
//!
//! The wait is kept in the store, so a restart loses neither it nor, on a replay of the prompt,
//! the knowledge that the prompt has been used.

use std::path::Path;

use kiln_domain::new_thread;
use kiln_git::repo::{self, ListRefs};
use kiln_protocol::{
    ids::{ProjectId, ThreadId},
    orchestration::{
        Actor, CreationSource, InteractionMode, ModelSelection, ProjectShell, ThreadEnvMode,
        WorkspaceStrategy,
    },
};
use kiln_store::{TelegramAccount, TelegramMenuAction, TelegramNewThread};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::orchestrator::{InitialMessage, LaunchInput};

use super::{
    Service,
    client::{BotClient, Button, Text},
    messages::NOT_DELIVERED,
    notify::Recipient,
    outbox::Patience,
    poll::Reply,
    updates::{Message, PressedMessage},
};

/// How long a list of projects, and then the wait for a prompt, stays good.
const LIFETIME_SECS: i64 = 10 * 60;
const PAGE: usize = 8;
/// A button's label is cut off by the client well before this.
const LABEL_LIMIT: usize = 60;

pub(super) const EXPIRED: &str =
    "That /new has expired, so nothing was sent. Send /new to start again.";
const LIST_EXPIRED: &str = "That list has expired. Send /new again.";
const PROJECT_GONE: &str = "That project is gone. Send /new again.";

/// What a message is to a waiting `/new`.
pub(super) enum Prompt {
    For(TelegramNewThread),
    /// It would have been the prompt, but came too late.
    Expired,
    No,
}

impl Service {
    fn save_waiting(
        &self,
        bot_id: i64,
        chat_id: i64,
        waiting: Option<&TelegramNewThread>,
    ) -> Result<(), &'static str> {
        self.0
            .storage
            .store
            .save_telegram_new_thread(bot_id, chat_id, waiting)
            .map_err(|_| NOT_DELIVERED)
    }

    pub(super) fn forget_new_thread(&self, bot_id: i64, chat_id: i64) -> Result<(), &'static str> {
        self.save_waiting(bot_id, chat_id, None)
    }

    /// The projects, one button each, with more pages if they do not fit.
    pub(super) fn project_list(&self, page: usize) -> Result<Text, &'static str> {
        let store = &self.0.storage.store;
        let mut projects = store.projects().map_err(|_| NOT_DELIVERED)?;
        if projects.is_empty() {
            return Ok("There are no projects yet. Add one in Kiln, then send /new again.".into());
        }
        projects.sort_by_cached_key(|project| project.title.to_lowercase());
        let pages = projects.len().div_ceil(PAGE);
        let page = page.min(pages - 1);
        let mut rows: Vec<Vec<(String, TelegramMenuAction)>> = projects
            .iter()
            .skip(page * PAGE)
            .take(PAGE)
            .map(|project| {
                let action = TelegramMenuAction::NewProject {
                    project_id: project.id.clone(),
                };
                vec![(label(project, &projects), action)]
            })
            .collect();
        let mut turn = Vec::new();
        if page > 0 {
            let action = TelegramMenuAction::NewPage { page: page - 1 };
            turn.push(("‹ Previous".to_owned(), action));
        }
        if page + 1 < pages {
            let action = TelegramMenuAction::NewPage { page: page + 1 };
            turn.push(("Next ›".to_owned(), action));
        }
        rows.extend((!turn.is_empty()).then_some(turn));
        rows.push(vec![("Cancel".to_owned(), TelegramMenuAction::NewCancel)]);
        let mut text = Text::from(
            if pages > 1 {
                format!("Which project? (page {} of {pages})", page + 1)
            } else {
                "Which project?".into()
            }
            .as_str(),
        );
        text.buttons = self.menu_buttons(rows)?;
        Ok(text)
    }

    fn menu_buttons(
        &self,
        rows: Vec<Vec<(String, TelegramMenuAction)>>,
    ) -> Result<Vec<Vec<Button>>, &'static str> {
        let mut records = Vec::new();
        let rows = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(label, action)| {
                        let data = uuid::Uuid::new_v4().simple().to_string();
                        records.push((data.clone(), action));
                        Button { label, data }
                    })
                    .collect()
            })
            .collect();
        self.0
            .storage
            .store
            .save_telegram_menu_buttons(&records, self.now())
            .map_err(|_| NOT_DELIVERED)?;
        Ok(rows)
    }

    /// A tap on a button of `/new`: what to answer it with, and how its message changes.
    pub(super) fn on_menu(
        &self,
        (bot_id, chat_id): (i64, i64),
        (action, offered_at): (TelegramMenuAction, i64),
        message: &PressedMessage,
    ) -> Result<(String, Option<Reply>), &'static str> {
        if action != TelegramMenuAction::NewCancel
            && self.now().saturating_sub(offered_at) > LIFETIME_SECS
        {
            return Ok((LIST_EXPIRED.into(), None));
        }
        let rewrite = |text| Some(Reply::rewrite(chat_id, message.message_id, text));
        Ok(match action {
            TelegramMenuAction::NewPage { page } => {
                (String::new(), rewrite(self.project_list(page)?))
            }
            TelegramMenuAction::NewCancel => {
                self.forget_new_thread(bot_id, chat_id)?;
                let text = "Cancelled. No thread was started.";
                (text.into(), rewrite(text.into()))
            }
            TelegramMenuAction::NewProject { project_id } => {
                let projects = self.0.storage.store.projects().map_err(|_| NOT_DELIVERED)?;
                let Some(project) = projects.iter().find(|p| p.id == project_id) else {
                    return Ok((PROJECT_GONE.into(), None));
                };
                let waiting = TelegramNewThread {
                    project_id,
                    picked_at: self.now(),
                    topic: message.message_thread_id,
                    command_id: None,
                };
                self.save_waiting(bot_id, chat_id, Some(&waiting))?;
                let mut text = Text::from(
                    format!(
                        "Send the prompt for a new thread in {}.",
                        label(project, &projects)
                    )
                    .as_str(),
                );
                let cancel = ("Cancel".to_owned(), TelegramMenuAction::NewCancel);
                text.buttons = self.menu_buttons(vec![vec![cancel]])?;
                (String::new(), rewrite(text))
            }
        })
    }

    /// Whether this message is the prompt `/new` waits for. A message to another thread's
    /// topic is not, and ends the wait.
    pub(super) fn prompt_for(
        &self,
        bot_id: i64,
        chat_id: i64,
        command_id: &str,
        message: &Message,
        thread: &Option<ThreadId>,
    ) -> Result<Prompt, &'static str> {
        let waiting = self
            .0
            .storage
            .store
            .telegram_new_thread(bot_id, chat_id)
            .map_err(|_| NOT_DELIVERED)?;
        let Some(mut waiting) = waiting else {
            return Ok(Prompt::No);
        };
        match &waiting.command_id {
            // A replay of the prompt: launching again finds what the first attempt made.
            Some(used) if used == command_id => return Ok(Prompt::For(waiting)),
            Some(_) => return Ok(Prompt::No),
            None => {}
        }
        if thread.is_some() && message.message_thread_id != waiting.topic {
            self.forget_new_thread(bot_id, chat_id)?;
            return Ok(Prompt::No);
        }
        // Judged by when it was sent, so that one waiting while the server was off still counts.
        let sent = message.date.unwrap_or_else(|| self.now());
        if sent.saturating_sub(waiting.picked_at) > LIFETIME_SECS {
            self.forget_new_thread(bot_id, chat_id)?;
            return Ok(Prompt::Expired);
        }
        // Claimed before anything is made.
        waiting.command_id = Some(command_id.to_owned());
        self.save_waiting(bot_id, chat_id, Some(&waiting))?;
        Ok(Prompt::For(waiting))
    }

    /// Launches the thread and points the user to its topic.
    pub(super) async fn start_thread(
        &self,
        client: &BotClient,
        (bot_id, account): (i64, TelegramAccount),
        waiting: TelegramNewThread,
        message: &Message,
        prompt: &str,
    ) -> Result<Vec<Reply>, &'static str> {
        let chat = account.chat_id;
        let here = |text: &str| Reply::new(chat, message.message_thread_id, text.into());
        let command_id = waiting.command_id.ok_or(NOT_DELIVERED)?;
        let thread = match self
            .launch(&command_id, &waiting.project_id, prompt)
            .await?
        {
            Ok(thread) => thread,
            Err(why) => {
                let said = format!("Could not start the thread: {why}\nSend /new to try again.");
                return Ok(vec![here(&said)]);
            }
        };
        let recipient = Recipient { bot_id, account };
        let applies = async || self.recipient() == Some(recipient);
        let topic = self
            .ensure_topic(recipient, client, &thread, Patience::Brief, applies)
            .await;
        let bot = self.0.state.lock().unwrap().config.bot.clone();
        Ok(match (topic, bot) {
            (Ok(Some(topic)), Some(bot)) => {
                let intro = "This is the new thread's topic. Type here to message it.";
                let link = format!("Thread started: https://t.me/{}/{topic}", bot.username);
                vec![Reply::new(chat, Some(topic), intro.into()), here(&link)]
            }
            _ => vec![here(
                "Thread started. Its topic will appear with its first alert.",
            )],
        })
    }

    /// `Ok(Err)` is why there is no thread, in words for the user.
    async fn launch(
        &self,
        command_id: &str,
        project_id: &ProjectId,
        prompt: &str,
    ) -> Result<Result<ThreadId, String>, &'static str> {
        let store = &self.0.storage.store;
        let made = store
            .accepted_thread_create_id(&command_id.into())
            .map_err(|_| NOT_DELIVERED)?;
        let Some(project) = store.project(project_id).map_err(|_| NOT_DELIVERED)? else {
            return Ok(Err("the project is gone.".into()));
        };
        let selection = match self.model_for(&project) {
            Ok(selection) => selection,
            Err(why) => return Ok(Err(why)),
        };
        // Checked before launching, so that no empty thread is left behind.
        let instance = selection.instance_id.as_str();
        if made.is_none()
            && self
                .0
                .orchestrator
                .inner
                .providers
                .usable(instance)
                .is_err()
        {
            return Ok(Err(format!("provider {instance} is not available.")));
        }
        let workspace_strategy = match self.workspace_for(&project).await {
            Ok(strategy) => strategy,
            Err(why) => return Ok(Err(why)),
        };
        let input = LaunchInput {
            command_id: command_id.to_owned(),
            creation_source: Some(CreationSource::Mobile),
            thread_id: None,
            reuse_existing_thread: None,
            project_id: project_id.to_string(),
            // The seed of the generated title, which replaces only that.
            title: crate::effects::title_from(prompt),
            generate_title: Some(true),
            model_selection: selection,
            runtime_mode: self
                .project_setting(&project.id, "defaultRuntimeMode")
                .unwrap_or_default(),
            interaction_mode: InteractionMode::Default,
            workspace_strategy,
            initial_message: Some(InitialMessage {
                message_id: None,
                text: prompt.to_owned(),
                context: None,
                attachments: Vec::new(),
                scheduled_task_id: None,
            }),
            link_origin: None,
            delegated_from: None,
        };
        Ok(match self.0.orchestrator.launch(input, Actor::User).await {
            Ok(launched) => Ok(launched.thread_id),
            Err(error) => Err(error.message),
        })
    }

    /// A server setting as it applies to one project: its override, else the server's.
    fn project_setting<T: DeserializeOwned>(&self, project: &ProjectId, key: &str) -> Option<T> {
        let mut settings = self.0.server.settings.current();
        let value = match settings["projectSettingsOverrides"][project.as_str()].get(key) {
            Some(value) => value.clone(),
            None => settings.get_mut(key).map(Value::take)?,
        };
        serde_json::from_value(value).ok()
    }

    /// The project's default model, else the server's, else the first provider's.
    fn model_for(&self, project: &ProjectShell) -> Result<ModelSelection, String> {
        if let Some(selection) = project
            .default_model_selection
            .clone()
            .or_else(|| self.project_setting(&project.id, "defaultModelSelection"))
        {
            return Ok(selection);
        }
        let providers = self
            .0
            .orchestrator
            .inner
            .providers
            .server_providers(&self.0.server.home, "");
        let models = |provider: &Value| provider["models"].as_array().cloned().unwrap_or_default();
        new_thread::default_provider(
            &providers,
            |provider| !models(provider).is_empty(),
            new_thread::provider_usable,
        )
        .and_then(|provider| {
            let models = models(provider);
            let model = new_thread::default_model(&models, |m| m["isDefault"] == true)?;
            serde_json::from_value(serde_json::json!({
                "instanceId": provider["instanceId"], "model": model["slug"],
            }))
            .ok()
        })
        .ok_or_else(|| "no provider is available.".into())
    }

    /// The project's checkout, or a new worktree from its default branch if that is what the
    /// project's new threads use.
    async fn workspace_for(&self, project: &ProjectShell) -> Result<WorkspaceStrategy, String> {
        let root = WorkspaceStrategy::Root { branch: None };
        if self.0.orchestrator.is_scratch_project(&project.id).await {
            return Ok(root);
        }
        let mode: Option<ThreadEnvMode> = project
            .default_thread_env_mode
            .flatten()
            .or_else(|| self.project_setting(&project.id, "defaultThreadEnvMode"));
        // The same first page the desktop's branch picker reads.
        let page = repo::list_refs(Path::new(&project.workspace_root), &ListRefs::default())
            .await
            .unwrap_or_default();
        if !page.is_repo {
            return Ok(root);
        }
        if mode != Some(ThreadEnvMode::Worktree) {
            let current = page.refs.iter().find(|r| r.current && !r.is_remote);
            return Ok(WorkspaceStrategy::Root {
                branch: current.map(|r| r.name.clone()),
            });
        }
        let base = new_thread::default_base(&page.refs, |r| r.is_default, |r| r.current)
            .ok_or("the repository has no branch to start a worktree from.")?;
        let from_origin: Option<bool> =
            self.project_setting(&project.id, "newWorktreesStartFromOrigin");
        Ok(WorkspaceStrategy::Worktree {
            base_ref: base.name.clone(),
            branch: None,
            start_from_origin: (from_origin != Some(false)).then_some(true),
            repositories: None,
        })
    }
}

/// The project's title, with its folder when another project has the same one.
fn label(project: &ProjectShell, all: &[ProjectShell]) -> String {
    let twin = all
        .iter()
        .any(|other| other.id != project.id && other.title == project.title);
    let folder = Path::new(&project.workspace_root)
        .file_name()
        .filter(|_| twin);
    let label = match folder {
        Some(folder) => format!("{} ({})", project.title, folder.to_string_lossy()),
        None => project.title.clone(),
    };
    label.chars().take(LABEL_LIMIT).collect()
}

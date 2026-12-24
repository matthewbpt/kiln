//! `/new`: the projects as buttons, then the chosen one's next message as the prompt of a new
//! thread, launched as the desktop's new-thread page would launch it.
//!
//! The wait is kept in the store, so a restart loses neither it nor, on a replay of the prompt,
//! the knowledge that the prompt has been used.

use std::path::Path;

use crate::orchestrator::{InitialMessage, LaunchInput};
use kiln_domain::new_thread;
use kiln_git::repo::{self, ListRefs};
use kiln_protocol::{
    ids::{ProjectId, ThreadId},
    orchestration::{
        Actor, CreationSource, InteractionMode, ModelSelection, ProjectShell, ThreadEnvMode,
        WorkspaceStrategy,
    },
};
use kiln_store::{TelegramMenuAction, TelegramMenuWait, TelegramNewThread};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{
    Service,
    buttons::{GONE, MenuUpdate, page_turns},
    client::{BotClient, Text},
    gate::Grant,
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
    For(ProjectId),
    /// It would have been the prompt, but came too late.
    Expired,
    No,
}

impl Service {
    fn waiting(
        &self,
        bot_id: i64,
        chat_id: i64,
    ) -> Result<Option<TelegramNewThread>, &'static str> {
        self.0
            .storage
            .store
            .telegram_new_thread(bot_id, chat_id)
            .map_err(|_| NOT_DELIVERED)
    }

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

    /// Ends the wait for a prompt. A list of projects not yet picked from stays good.
    pub(super) fn stop_waiting_for_prompt(
        &self,
        bot_id: i64,
        chat_id: i64,
    ) -> Result<(), &'static str> {
        match self.waiting(bot_id, chat_id)? {
            Some(waiting) if waiting.project_id.is_some() => {
                self.save_waiting(bot_id, chat_id, None)
            }
            _ => Ok(()),
        }
    }

    /// `/new`: replaces any earlier one, whose buttons then do nothing.
    pub(super) async fn new_command(&self, menu: MenuUpdate<'_>) -> Result<Text, &'static str> {
        let waiting = TelegramNewThread {
            launch: uuid::Uuid::new_v4().simple().to_string(),
            project_id: None,
            picked_at: self.now(),
            topic: None,
        };
        self.project_list(
            &waiting.launch,
            0,
            menu,
            TelegramMenuWait::Replace(Some(&waiting)),
        )
        .await
    }

    /// The projects, one button each, with more pages if they do not fit.
    async fn project_list(
        &self,
        launch: &str,
        page: usize,
        menu: MenuUpdate<'_>,
        waiting: TelegramMenuWait<'_>,
    ) -> Result<Text, &'static str> {
        let store = &self.0.storage.store;
        let mut projects = store.projects().map_err(|_| NOT_DELIVERED)?;
        if projects.is_empty() {
            self.record_menu(menu, &[], waiting).await?;
            return Ok("There are no projects yet. Add one in Kiln, then send /new again.".into());
        }
        projects.sort_by_cached_key(|project| project.title.to_lowercase());
        let pages = projects.len().div_ceil(PAGE);
        let page = page.min(pages - 1);
        let launch = || launch.to_owned();
        let mut rows: Vec<Vec<(String, TelegramMenuAction)>> = projects
            .iter()
            .skip(page * PAGE)
            .take(PAGE)
            .map(|project| {
                let action = TelegramMenuAction::NewProject {
                    launch: launch(),
                    project_id: project.id.clone(),
                };
                vec![(label(project, &projects), action)]
            })
            .collect();
        rows.extend(page_turns(page, pages, |page| {
            TelegramMenuAction::NewPage {
                launch: launch(),
                page,
            }
        }));
        let cancel = TelegramMenuAction::NewCancel { launch: launch() };
        rows.push(vec![("Cancel".to_owned(), cancel)]);
        self.menu_text(
            if pages > 1 {
                format!("Which project? (page {} of {pages})", page + 1)
            } else {
                "Which project?".into()
            },
            rows,
            menu,
            waiting,
        )
        .await
    }

    /// A tap on a button of `/new`: what to answer it with, and how its message changes.
    pub(super) async fn on_menu(
        &self,
        menu: MenuUpdate<'_>,
        (action, offered_at): (TelegramMenuAction, i64),
        message: &PressedMessage,
    ) -> Result<(String, Option<Reply>), &'static str> {
        let recipient = menu.recipient;
        let (bot_id, chat_id) = (recipient.bot_id, recipient.account.chat_id);
        let launch = match &action {
            TelegramMenuAction::NewPage { launch, .. }
            | TelegramMenuAction::NewProject { launch, .. } => {
                if self.now().saturating_sub(offered_at) > LIFETIME_SECS {
                    return Ok((LIST_EXPIRED.into(), None));
                }
                launch.clone()
            }
            TelegramMenuAction::NewCancel { launch } => launch.clone(),
            _ => return Err(NOT_DELIVERED),
        };
        // Only the buttons of the `/new` now waiting do anything.
        if self
            .waiting(bot_id, chat_id)?
            .is_none_or(|waiting| waiting.launch != launch)
        {
            return Ok((GONE.into(), None));
        }
        let rewrite = |text| Some(Reply::rewrite(chat_id, message.message_id, text));
        Ok(match action {
            TelegramMenuAction::NewPage { page, .. } => (
                String::new(),
                rewrite(
                    self.project_list(&launch, page, menu, TelegramMenuWait::Keep)
                        .await?,
                ),
            ),
            TelegramMenuAction::NewCancel { .. } => {
                self.record_menu(menu, &[], TelegramMenuWait::Replace(None))
                    .await?;
                let text = "Cancelled. No thread was started.";
                (text.into(), rewrite(text.into()))
            }
            TelegramMenuAction::NewProject { project_id, .. } => {
                let projects = self.0.storage.store.projects().map_err(|_| NOT_DELIVERED)?;
                let Some(project) = projects.iter().find(|p| p.id == project_id) else {
                    return Ok((PROJECT_GONE.into(), None));
                };
                let cancel = TelegramMenuAction::NewCancel {
                    launch: launch.clone(),
                };
                let waiting = TelegramNewThread {
                    launch,
                    project_id: Some(project_id),
                    picked_at: self.now(),
                    topic: message.message_thread_id,
                };
                self.0.options.pauses.reach(super::pauses::COMMIT).await;
                if !self.may_act(menu.grant) {
                    return Ok((GONE.into(), None));
                }
                let prompt = format!(
                    "Send the prompt for a new thread in {}.",
                    label(project, &projects)
                );
                let rows = vec![vec![("Cancel".to_owned(), cancel)]];
                (
                    String::new(),
                    rewrite(
                        self.menu_text(
                            prompt,
                            rows,
                            menu,
                            TelegramMenuWait::Replace(Some(&waiting)),
                        )
                        .await?,
                    ),
                )
            }
            _ => return Err(NOT_DELIVERED),
        })
    }

    /// Whether this message is the prompt `/new` waits for: it must come from where the
    /// project was picked. A message to another thread's topic also ends the wait.
    pub(super) fn prompt_for(
        &self,
        bot_id: i64,
        chat_id: i64,
        message: &Message,
        thread: &Option<ThreadId>,
    ) -> Result<Prompt, &'static str> {
        let Some(waiting) = self.waiting(bot_id, chat_id)? else {
            return Ok(Prompt::No);
        };
        let Some(project_id) = waiting.project_id else {
            return Ok(Prompt::No);
        };
        if message.message_thread_id != waiting.topic {
            if thread.is_some() {
                self.save_waiting(bot_id, chat_id, None)?;
            }
            return Ok(Prompt::No);
        }
        // Judged by when it was sent, so that one waiting while the server was off still counts.
        let sent = message.date.unwrap_or_else(|| self.now());
        if sent.saturating_sub(waiting.picked_at) > LIFETIME_SECS {
            self.save_waiting(bot_id, chat_id, None)?;
            return Ok(Prompt::Expired);
        }
        Ok(Prompt::For(project_id))
    }

    /// Launches the thread and points the user to its topic.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn start_thread(
        &self,
        client: &BotClient,
        recipient: Recipient,
        project_id: &ProjectId,
        topic: Option<i64>,
        command_id: &str,
        prompt: &str,
        grant: Grant,
        text: Option<super::messages::TextCommit>,
    ) -> Result<Vec<Reply>, &'static str> {
        let chat = recipient.account.chat_id;
        let here = |text: &str| Reply::new(chat, topic, text.into());
        let thread = match self
            .launch(command_id, project_id, prompt, grant, text)
            .await?
        {
            Ok(thread) => thread,
            Err(why) => {
                let said = format!("Could not start the thread: {why}\nSend /new to try again.");
                return Ok(vec![here(&said)]);
            }
        };
        let applies = async || self.recipient() == Some(recipient);
        let topic = self
            .ensure_topic(recipient, client, &thread, Patience::Brief, grant, applies)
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
        grant: Grant,
        text: Option<super::messages::TextCommit>,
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
            terminal_session: None,
        };
        self.0.options.pauses.reach(super::pauses::COMMIT).await;
        let precondition = self.precondition(grant, text);
        Ok(
            match self
                .0
                .orchestrator
                .launch_if(input, Actor::User, Some(precondition))
                .await
            {
                Ok(launched) => Ok(launched.thread_id),
                Err(error) => Err(error.message),
            },
        )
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

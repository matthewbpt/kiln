//! The composer's popup and queue, as [`AppState`] holds them: what the cursor's word offers
//! ([`ComposerMenu`], pure rules in [`super::composer_menu`]), the messages waiting behind a
//! running agent ([`ThreadQueue`], rules in [`super::queue`]), and a queued message being edited.
//! Built beside the attachment glue in `attachments.rs`, and likewise leaves the text itself to
//! the view's text field: the view tells this module what was typed and applies what it answers.

use std::ops::Range;

use kiln_protocol::composer_context::Excerpt;

use super::composer_context::DraftQuotes;
use super::composer_menu::{
    self as rules, BuiltInCommand, MenuItem, Trigger, TriggerKind, detect_trigger,
};
use super::files::{EntryKind, FileEntry};
use super::queue::{EditingQueued, FollowUp, ThreadQueue};
use super::{
    AppState, Command, ComposerTarget, EnvironmentId, Handoff, ItemId, ItemKind, ProviderKind,
    ThreadId, Update,
};

/// How many files a `@` search asks for (T3's `COMPOSER_PATH_SEARCH_LIMIT`).
pub const PATH_SEARCH_LIMIT: usize = 80;

/// The open suggestion popup.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposerMenu {
    /// Which composer it belongs to.
    pub target: ComposerTarget,
    /// The word it completes (`None` while it lists models after `/model`).
    pub trigger: Option<Trigger>,
    pub items: Vec<MenuItem>,
    pub highlighted: usize,
    /// A `@` search is out; the rows are the last answer's (or none yet).
    pub loading: bool,
    /// The query the path rows answer.
    answered: Option<String>,
    /// The query the last search was sent for.
    requested: Option<String>,
    /// The text the model list was opened on: typing anything else closes it.
    models_for: Option<String>,
}

impl ComposerMenu {
    pub fn kind(&self) -> Option<TriggerKind> {
        self.trigger.as_ref().map(|t| t.kind)
    }

    pub fn highlighted_item(&self) -> Option<&MenuItem> {
        self.items.get(self.highlighted)
    }

    /// What the popup says when it has no rows.
    pub fn empty_message(&self) -> &'static str {
        match self.kind() {
            Some(TriggerKind::Path) if self.loading => "Searching…",
            Some(TriggerKind::Path) => "No matching files or folders.",
            Some(TriggerKind::Skill) => "No skills found. Try / to browse provider commands.",
            _ => "No matching command.",
        }
    }
}

/// What picking a row does to the composer's text. The view applies it.
#[derive(Clone, Debug, PartialEq)]
pub enum MenuAccept {
    /// Replace `range` with `text`; `mention` marks the part that is a file chip (as byte
    /// offsets into `text`).
    Replace {
        range: Range<usize>,
        text: String,
        mention: Option<Range<usize>>,
    },
    /// Remove `range` (the typed `/model`) and show the model list.
    OpenModels { range: Range<usize> },
    /// Switch the thread to this model.
    PickModel { instance_id: String, slug: String },
}

impl AppState {
    // ---- the follow-up setting -------------------------------------------------------

    pub fn follow_up(&self) -> FollowUp {
        self.follow_up
    }

    pub fn set_follow_up(&mut self, follow_up: FollowUp) {
        self.follow_up = follow_up;
    }

    // ---- the queue -------------------------------------------------------------------

    /// The messages waiting in the selected thread.
    pub fn queue(&self) -> &ThreadQueue {
        static EMPTY: std::sync::OnceLock<ThreadQueue> = std::sync::OnceLock::new();
        self.selected()
            .and_then(|id| self.queues.get(id))
            .unwrap_or_else(|| EMPTY.get_or_init(ThreadQueue::default))
    }

    pub(super) fn set_queue(&mut self, thread_id: ThreadId, queue: ThreadQueue) {
        // A message being edited that left the queue (it started, or was removed elsewhere)
        // stays in the composer as an ordinary draft.
        if let Some(editing) = self.editing_queued.get(&thread_id)
            && queue.message(&editing.run_id).is_none()
        {
            let editing = self.editing_queued.remove(&thread_id).expect("checked");
            if self.drafts.get(&thread_id).map(String::as_str) == Some(editing.original.as_str()) {
                self.drafts
                    .insert(thread_id.clone(), editing.stashed.clone());
                self.draft_quotes
                    .insert(thread_id.clone(), editing.stashed_quotes);
                if self.selected() == Some(&thread_id) {
                    self.composer_reset = Some(editing.stashed);
                }
                self.prune_excerpts(&thread_id);
            }
        }
        self.pull_request_panel.queue_changed(&thread_id, &queue);
        self.queues.insert(thread_id, queue);
    }

    /// What sending now would hand the open thread's conversation over to.
    pub fn pending_handoff(&self) -> Option<Handoff> {
        if self.new_draft.is_some() {
            return None;
        }
        let last_ran = self.queue().last_ran.as_ref()?;
        self.composer_catalog()
            .pending_handoff(last_ran, &self.composer_model()?)
    }

    /// Why the open thread's last message was refused, until it is sent again or dismissed.
    pub fn send_refusal(&self) -> Option<&str> {
        self.send_refusals
            .get(self.selected().filter(|_| self.new_draft.is_none())?)
            .map(String::as_str)
    }

    pub fn dismiss_send_refusal(&mut self) {
        if let Some(thread) = self.selected().cloned() {
            self.send_refusals.remove(&thread);
        }
    }

    /// The server would not take a message. Its text goes back to the composer, so it can be sent
    /// again. One shown in the conversation stays there when it cannot go back whole: with
    /// attachments or quotes, or with a draft in its way. Whether the conversation changed.
    pub(super) fn refuse_send(
        &mut self,
        thread_id: &ThreadId,
        message_id: &ItemId,
        text: String,
        reason: String,
    ) -> bool {
        self.send_refusals.insert(thread_id.clone(), reason);
        self.pull_request_panel
            .message_refused(thread_id, message_id);
        let editing = self.editing_queued.get_mut(thread_id);
        let draft = match editing {
            // The draft waits for the edit to end.
            Some(editing) => &mut editing.stashed,
            None => self.drafts.entry(thread_id.clone()).or_default(),
        };
        let shown = self
            .transcripts
            .get_mut(thread_id)
            .filter(|transcript| transcript.get(message_id).is_some());
        let changed = shown.is_some();
        if let Some(transcript) = shown {
            let whole = matches!(
                transcript.get(message_id).map(|item| &item.kind),
                Some(ItemKind::UserMessage { attachments, context, .. })
                    if attachments.is_empty() && context.is_empty()
            );
            if !whole || !draft.is_empty() {
                return false;
            }
            transcript.remove(message_id);
        }
        // A queued message is shown nowhere else, so it goes ahead of what was typed since.
        *draft = if draft.is_empty() {
            text
        } else {
            format!("{text}\n\n{draft}")
        };
        if self.selected() == Some(thread_id)
            && self.new_draft.is_none()
            && !self.editing_queued.contains_key(thread_id)
        {
            self.composer_reset = self.drafts.get(thread_id).cloned();
        }
        changed
    }

    /// The draft the text field must show now, if a queued edit ended without the view's help.
    pub fn take_composer_reset(&mut self) -> Option<String> {
        self.composer_reset.take()
    }

    /// Whether the selected thread's run can take a steering message (the provider allows it).
    pub fn composer_can_steer(&self) -> bool {
        self.selected()
            .and_then(|id| self.queues.get(id))
            .is_none_or(|q| q.can_steer)
    }

    /// Whether the selected thread has an agent running (a send then queues or steers).
    pub fn composer_running(&self) -> bool {
        // A run waiting on an approval is as active as one working.
        self.new_draft.is_none()
            && self
                .selected()
                .and_then(|id| self.thread_status(id))
                .is_some_and(|s| {
                    matches!(
                        s,
                        super::ThreadStatus::Running | super::ThreadStatus::Waiting
                    )
                })
    }

    /// The queued message being edited in the selected thread's composer.
    pub fn editing_queued(&self) -> Option<&EditingQueued> {
        self.selected().and_then(|id| self.editing_queued.get(id))
    }

    /// Puts a queued message in the composer to be edited. Returns the text the composer shows
    /// (`None`: no such message).
    pub fn begin_edit_queued(&mut self, run_id: &str) -> Option<String> {
        let thread_id = self.selected().cloned()?;
        let queued = self.queues.get(&thread_id)?.message(run_id)?;
        let (text, original_context) = (queued.text.clone(), queued.context.clone());
        let quotes = DraftQuotes {
            excerpts: Excerpt::in_context(original_context.as_ref()),
            origins: self
                .pull_request_panel
                .origins_of(&thread_id, &queued.message_id),
        };
        // Editing a second message keeps the first's stashed draft, not the first's text.
        let (stashed, stashed_quotes) = match self.editing_queued.remove(&thread_id) {
            Some(previous) => (previous.stashed, previous.stashed_quotes),
            None => (
                self.draft().to_owned(),
                self.draft_quotes.remove(&thread_id).unwrap_or_default(),
            ),
        };
        self.editing_queued.insert(
            thread_id.clone(),
            EditingQueued {
                run_id: run_id.to_owned(),
                original: text.clone(),
                stashed,
                stashed_quotes,
                original_context,
            },
        );
        // Before the text, which links to them.
        self.draft_quotes.insert(thread_id, quotes);
        self.set_draft(text.clone());
        self.menu = None;
        Some(text)
    }

    /// Stops editing: the composer gets the draft it had. Returns that text (`None`: nothing
    /// was being edited).
    pub fn cancel_edit_queued(&mut self) -> Option<String> {
        let thread_id = self.selected().cloned()?;
        let editing = self.editing_queued.remove(&thread_id)?;
        self.draft_quotes.insert(thread_id, editing.stashed_quotes);
        self.set_draft(editing.stashed.clone());
        self.menu = None;
        Some(editing.stashed)
    }

    // ---- the popup ---------------------------------------------------------------------

    pub fn composer_menu(&self) -> Option<&ComposerMenu> {
        self.menu.as_ref()
    }

    pub fn close_composer_menu(&mut self) {
        self.menu = None;
    }

    /// The workspace `@` searches: the open thread's worktree (else its project's folder), or
    /// the new-thread draft's project.
    fn mention_root(&self) -> Option<(EnvironmentId, String)> {
        if let Some(draft) = &self.new_draft {
            let project = self.project(draft.project_id.as_ref()?)?;
            return Some((draft.environment_id.clone(), project.workspace_root.clone()));
        }
        let root = self.selected_file_root()?;
        Some((root.environment_id, root.cwd))
    }

    /// Everything `/` offers for the open composer, in T3's order: its own commands, the
    /// provider's, then skills.
    fn slash_items(&self) -> Vec<MenuItem> {
        let mut items = vec![MenuItem::BuiltIn {
            command: BuiltInCommand::Model,
            description: "Switch response model for this thread".to_owned(),
        }];
        let catalog = self.composer_catalog();
        let Some(instance) = self
            .composer_model()
            .and_then(|m| catalog.instance(&m.instance_id))
        else {
            return items;
        };
        let folder = self.mention_root();
        let skills = instance.skills_in(folder.as_ref().map(|(_, cwd)| cwd.as_str()));
        let skill_names: std::collections::HashSet<String> =
            skills.iter().map(|s| s.name.to_lowercase()).collect();
        // T3's own commands replace the provider's of the same name, and a skill shows once,
        // as a skill. (T3 also replaces `/clear`, with a fresh session we do not have yet: the
        // provider's stays.)
        let own = |name: &str| name.eq_ignore_ascii_case("model");
        items.extend(
            instance
                .slash_commands
                .iter()
                .filter(|c| !own(&c.name) && !skill_names.contains(&c.name.to_lowercase()))
                .map(|c| MenuItem::Command {
                    name: c.name.clone(),
                    description: c.description.clone(),
                    hint: c.hint.clone(),
                }),
        );
        items.extend(skills.iter().map(|s| MenuItem::Skill {
            name: s.name.clone(),
            display_name: s.display_name.clone(),
            description: s.description.clone(),
            scope: s.scope.clone(),
        }));
        items
    }

    fn skill_items(&self) -> Vec<MenuItem> {
        self.slash_items()
            .into_iter()
            .filter(|i| matches!(i, MenuItem::Skill { .. }))
            .collect()
    }

    /// The rows for a `/` or `$` word.
    fn command_rows(&self, trigger: &Trigger) -> Vec<MenuItem> {
        match trigger.kind {
            TriggerKind::Slash => {
                let items =
                    rules::slash_items_for_position(self.slash_items(), trigger.range.start == 0);
                rules::search_slash(&items, &trigger.query)
            }
            TriggerKind::Skill => rules::search_skills(&self.skill_items(), &trigger.query),
            TriggerKind::Path => Vec::new(),
        }
    }

    /// Asks for the skills Codex or Antigravity offers in the composer's folder: plugins and
    /// projects add their own. The server answers from memory when it read them a moment ago.
    fn ask_for_workspace_skills(&self) -> Option<Command> {
        let instance_id = self.composer_model()?.instance_id;
        let driver = &self.composer_catalog().instance(&instance_id)?.driver;
        if !matches!(
            ProviderKind::from_instance(driver),
            ProviderKind::Codex | ProviderKind::Antigravity
        ) {
            return None;
        }
        let (environment_id, cwd) = self.mention_root()?;
        Some(Command::RefreshWorkspaceSkills {
            environment_id,
            instance_id,
            cwd,
        })
    }

    /// The providers changed: an open `/` or `$` popup lists what they offer now, with the
    /// highlight on the row it was on.
    pub(super) fn refill_composer_menu(&mut self) {
        let Some(menu) = &self.menu else { return };
        let Some(trigger) = menu
            .trigger
            .as_ref()
            .filter(|t| t.kind != TriggerKind::Path)
        else {
            return;
        };
        let items = self.command_rows(trigger);
        let highlighted = menu
            .highlighted_item()
            .and_then(|row| items.iter().position(|item| item.label() == row.label()))
            .unwrap_or(0);
        if let Some(menu) = &mut self.menu {
            menu.items = items;
            menu.highlighted = highlighted;
        }
    }

    /// The composer's text or caret changed: show, update or close the popup. Returns the
    /// requests the popup needs, if any.
    pub fn composer_text_changed(&mut self, text: &str, cursor: usize) -> Vec<Command> {
        let target = self.composer_target();
        if matches!(target, ComposerTarget::Nothing) || self.new_draft_is_launching() {
            self.menu = None;
            return Vec::new();
        }
        // The model list after `/model` stays until something is typed.
        if let Some(menu) = &self.menu
            && menu.models_for.as_deref() == Some(text)
            && menu.target == target
        {
            return Vec::new();
        }
        let Some(trigger) = detect_trigger(text, cursor) else {
            self.menu = None;
            return Vec::new();
        };
        let previous = self.menu.take().filter(|m| m.target == target);
        let mut commands = Vec::new();
        let mut menu = ComposerMenu {
            target: target.clone(),
            trigger: Some(trigger.clone()),
            items: Vec::new(),
            highlighted: 0,
            loading: false,
            answered: None,
            requested: None,
            models_for: None,
        };
        match trigger.kind {
            TriggerKind::Slash | TriggerKind::Skill => {
                menu.items = self.command_rows(&trigger);
                let was_open = previous.is_some_and(|p| {
                    matches!(p.kind(), Some(TriggerKind::Slash | TriggerKind::Skill))
                });
                if !was_open {
                    commands.extend(self.ask_for_workspace_skills());
                }
            }
            TriggerKind::Path => {
                // The last answer stays up while the next is awaited, so the list does not
                // flash empty on every keystroke.
                if let Some(previous) = previous.filter(|p| p.kind() == Some(TriggerKind::Path)) {
                    menu.items = previous.items;
                    menu.answered = previous.answered;
                    menu.requested = previous.requested;
                }
                let root = self.mention_root();
                if menu.requested.as_deref() != Some(trigger.query.as_str())
                    && let Some((environment_id, cwd)) = root.clone()
                {
                    menu.requested = Some(trigger.query.clone());
                    commands.push(Command::SearchEntries {
                        target: target.clone(),
                        environment_id,
                        cwd,
                        query: trigger.query.clone(),
                    });
                }
                // Without a workspace there is nothing to wait for.
                menu.loading =
                    root.is_some() && menu.answered.as_deref() != Some(trigger.query.as_str());
            }
        }
        self.menu = Some(menu);
        commands
    }

    fn new_draft_is_launching(&self) -> bool {
        self.new_draft
            .as_ref()
            .is_some_and(|d| d.launching.is_some())
    }

    /// The server answered a `@` search.
    pub(super) fn entries_found(
        &mut self,
        target: ComposerTarget,
        query: String,
        result: Result<Vec<FileEntry>, String>,
    ) {
        let Some(menu) = &mut self.menu else { return };
        if menu.target != target || menu.kind() != Some(TriggerKind::Path) {
            return;
        }
        // An answer for what was typed a moment ago does not replace the newer search's.
        if menu.requested.as_deref() != Some(query.as_str()) {
            return;
        }
        let current = menu.trigger.as_ref().map(|t| t.query.as_str());
        if let Ok(entries) = result {
            menu.items = entries
                .into_iter()
                .map(|e| MenuItem::Path {
                    directory: e.kind == EntryKind::Directory,
                    path: e.path,
                })
                .collect();
            menu.answered = Some(query.clone());
        } else {
            menu.items.clear();
            menu.answered = Some(query.clone());
        }
        menu.loading = current != Some(query.as_str());
        menu.highlighted = 0;
    }

    /// Up (`-1`) and down (`1`) in the popup; the ends wrap.
    pub fn move_menu_highlight(&mut self, delta: isize) {
        let Some(menu) = &mut self.menu else { return };
        let count = menu.items.len() as isize;
        if count == 0 {
            return;
        }
        menu.highlighted = (menu.highlighted as isize + delta).rem_euclid(count) as usize;
    }

    pub fn set_menu_highlight(&mut self, index: usize) {
        if let Some(menu) = &mut self.menu {
            menu.highlighted = index.min(menu.items.len().saturating_sub(1));
        }
    }

    /// Picks a row (the highlighted one when `index` is `None`): what the text becomes.
    pub fn accept_menu_item(&mut self, index: Option<usize>, text: &str) -> Option<MenuAccept> {
        let menu = self.menu.as_ref()?;
        let item = menu.items.get(index.unwrap_or(menu.highlighted))?.clone();
        // The word the popup was opened for must still be there (the text may have moved on).
        let range = menu
            .trigger
            .as_ref()
            .map(|t| t.range.clone())
            .filter(|r| text.is_char_boundary(r.start) && text.is_char_boundary(r.end));
        if menu.trigger.is_some() && range.is_none() {
            self.menu = None;
            return None;
        }
        let accept = match (item, range) {
            (MenuItem::Path { path, .. }, Some(range)) => {
                let link = rules::serialize_file_link(&path);
                let text_after = format!("{link} ");
                Some(MenuAccept::Replace {
                    range: rules::extend_for_trailing_space(text, range, &text_after),
                    mention: Some(0..link.len()),
                    text: text_after,
                })
            }
            (MenuItem::BuiltIn { command, .. }, Some(range)) => match command {
                BuiltInCommand::Model => Some(MenuAccept::OpenModels { range }),
            },
            (MenuItem::Command { name, .. }, Some(range)) => {
                let replacement = format!("/{name} ");
                Some(MenuAccept::Replace {
                    range: rules::extend_for_trailing_space(text, range, &replacement),
                    text: replacement,
                    mention: None,
                })
            }
            (MenuItem::Skill { name, .. }, Some(range)) => {
                // Claude expands a skill when `/name` starts the message; the others take
                // `$name` (T3 inserts that and the server rewrites it for Claude).
                let claude = self
                    .composer_model()
                    .is_some_and(|m| m.provider == super::ProviderKind::ClaudeAgent);
                let replacement = if claude && range.start == 0 {
                    format!("/{name} ")
                } else {
                    format!("${name} ")
                };
                Some(MenuAccept::Replace {
                    range: rules::extend_for_trailing_space(text, range, &replacement),
                    text: replacement,
                    mention: None,
                })
            }
            (
                MenuItem::Model {
                    instance_id, slug, ..
                },
                _,
            ) => Some(MenuAccept::PickModel { instance_id, slug }),
            _ => None,
        };
        if accept.is_some() {
            self.menu = None;
        }
        accept
    }

    /// Shows the model list (after `/model` was picked and its text removed); typing anything
    /// but `text` closes it.
    pub fn open_model_menu(&mut self, text: &str) {
        let target = self.composer_target();
        let Some(model) = self.composer_model() else {
            return;
        };
        let catalog = self.composer_catalog();
        let items: Vec<MenuItem> = catalog
            .picker(Some(&model))
            .into_iter()
            .filter(|g| g.usable)
            .flat_map(|group| {
                let (provider, instance_id) = (group.label.clone(), group.instance_id.clone());
                group.models.into_iter().map(move |m| MenuItem::Model {
                    instance_id: instance_id.clone(),
                    slug: m.slug,
                    name: m.name,
                    provider: provider.clone(),
                    selected: m.selected,
                })
            })
            .collect();
        let highlighted = items
            .iter()
            .position(|i| matches!(i, MenuItem::Model { selected: true, .. }))
            .unwrap_or(0);
        self.menu = Some(ComposerMenu {
            target,
            trigger: None,
            items,
            highlighted,
            loading: false,
            answered: None,
            requested: None,
            models_for: Some(text.to_owned()),
        });
    }

    pub(super) fn apply_entries(&mut self, update: Update) {
        if let Update::EntriesSearched {
            target,
            query,
            result,
        } = update
        {
            self.entries_found(target, query, result);
        }
    }
}

#[cfg(test)]
mod tests;

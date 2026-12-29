//! Terminal threads (Kiln-only): the new-thread page's choice of Chat or Terminal, which threads
//! run in their provider's own CLI, and what is said when that CLI is not running.
//!
//! No T3 record says what a thread runs in, so the server is asked once about a thread that is
//! opened or working ([`Command::LoadSurface`]). It never changes, so the answer is kept.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{
    AppState, ApprovalState, Command, ConnectionState, EnvironmentId, ItemKind, ProviderKind,
    QuestionState, Surface, ThreadId, ThreadStatus,
};

/// What the app knows of the threads' surfaces.
#[derive(Default)]
pub(super) struct TerminalThreads {
    surfaces: HashMap<ThreadId, Surface>,
    /// Asked of the server, which has not answered or could not.
    asked: HashSet<ThreadId>,
    /// Terminal threads showing their recorded conversation instead of the terminal.
    conversation: HashSet<ThreadId>,
    /// Launched or resumed here, and the server has not said yet that the CLI was started.
    launching: HashSet<ThreadId>,
    start_errors: HashMap<ThreadId, String>,
    /// What new threads start as, by provider driver (Settings). Chat where nothing is said.
    defaults: BTreeMap<String, Surface>,
}

impl TerminalThreads {
    /// A Terminal thread is being created here.
    pub(super) fn launch(&mut self, thread: &ThreadId) {
        self.surfaces.insert(thread.clone(), Surface::Terminal);
        self.launching.insert(thread.clone());
    }

    /// The launch or resuming of `thread` is over, with why its CLI did not start, if so.
    pub(super) fn launched(&mut self, thread: &ThreadId, error: Option<String>) {
        if self.launching.remove(thread)
            && let Some(error) = error
        {
            self.start_errors.insert(thread.clone(), error);
        }
    }

    /// The server's answer; `None` when it could not be asked.
    pub(super) fn loaded(&mut self, thread: ThreadId, surface: Option<Surface>) {
        if let Some(surface) = surface {
            self.asked.remove(&thread);
            self.surfaces.insert(thread, surface);
        }
    }

    /// Lets a question that failed be asked again.
    pub(super) fn ask_again(&mut self, thread: &ThreadId) {
        self.asked.remove(thread);
    }

    /// A machine went away: what it was asked is asked again once it is back.
    pub(super) fn disconnected(&mut self) {
        self.asked.clear();
    }

    pub(super) fn forget(&mut self, thread: &ThreadId) {
        self.surfaces.remove(thread);
        self.asked.remove(thread);
        self.conversation.remove(thread);
        self.launching.remove(thread);
        self.start_errors.remove(thread);
    }
}

/// How the program in a terminal is doing, as its stream tells: a Terminal thread's CLI or a shell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProgramStatus {
    /// The server has not answered yet.
    #[default]
    Connecting,
    Running,
    /// It ended, `failed` when with an error; its last output is still there.
    Exited {
        failed: bool,
    },
    /// It could not be started; the terminal says why.
    Failed,
    /// The server has no terminal for it: it was not started yet, or the server restarted.
    Missing,
}

impl ProviderKind {
    /// What the provider calls its CLI.
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::ClaudeAgent => "Claude Code",
            other => other.label(),
        }
    }
}

impl AppState {
    // ---- the new-thread page -----------------------------------------------------------

    /// What the draft's thread will run in, or `None` where there is no choice: the server or
    /// the picked provider has no Terminal threads, so it is a Chat thread. The provider's default
    /// until the user picks.
    pub fn draft_surface(&self) -> Option<Surface> {
        let draft = self.new_draft.as_ref()?;
        let support = self
            .environments
            .iter()
            .find(|e| e.id == draft.environment_id)?
            .terminal_threads
            .as_ref()?;
        let instance = self
            .catalog_of_environment(&draft.environment_id)
            .instance(&draft.model.instance_id)?;
        let offered = support.offers(&draft.model.instance_id, &instance.driver);
        offered.then(|| {
            draft
                .surface
                .unwrap_or_else(|| self.default_surface(&instance.driver))
        })
    }

    pub fn set_draft_surface(&mut self, surface: Surface) {
        if let Some(draft) = &mut self.new_draft
            && draft.launching.is_none()
        {
            draft.surface = Some(surface);
        }
    }

    /// Why the draft cannot start in the terminal as it is.
    pub fn draft_surface_problem(&self) -> Option<&'static str> {
        let attached = !self.new_draft.as_ref()?.attachments.is_empty();
        (attached && self.draft_surface() == Some(Surface::Terminal)).then_some(
            "A Terminal thread starts with text only. Remove the attached files, or choose Chat.",
        )
    }

    // ---- the default for each provider --------------------------------------------------

    /// The providers whose CLI a machine of this app can run in a thread, so with a default to
    /// set. Each server says which.
    pub fn terminal_providers(&self) -> Vec<ProviderKind> {
        let supported = |driver: &str| {
            self.environments
                .iter()
                .filter_map(|e| e.terminal_threads.as_ref())
                .any(|support| support.drivers.iter().any(|d| d == driver))
        };
        ProviderKind::ALL
            .into_iter()
            .filter(|provider| supported(provider.default_instance_id()))
            .collect()
    }

    /// What this app starts a provider's new threads as. It belongs to the app: servers never hear
    /// of it, so threads started by anything else stay Chat threads.
    pub fn default_surface(&self, driver: &str) -> Surface {
        let defaults = &self.terminal_threads.defaults;
        defaults.get(driver).copied().unwrap_or_default()
    }

    pub fn set_default_surface(&mut self, driver: &str, surface: Surface) {
        let defaults = &mut self.terminal_threads.defaults;
        defaults.insert(driver.to_owned(), surface);
    }

    /// Every default the user has set, by provider driver.
    pub fn default_surfaces(&self) -> &BTreeMap<String, Surface> {
        &self.terminal_threads.defaults
    }

    pub fn restore_default_surfaces(&mut self, defaults: BTreeMap<String, Surface>) {
        self.terminal_threads.defaults = defaults;
    }

    // ---- open threads ------------------------------------------------------------------

    /// Whether the thread runs in its provider's own CLI. A thread the server has not been heard
    /// about counts as a Chat thread; the server refuses a message to it if it is not.
    pub fn runs_in_terminal(&self, id: &ThreadId) -> bool {
        self.terminal_threads.surfaces.get(id) == Some(&Surface::Terminal)
    }

    /// Whether the thread's main area is its terminal, rather than the conversation.
    pub fn shows_terminal(&self, id: &ThreadId) -> bool {
        self.runs_in_terminal(id) && !self.terminal_threads.conversation.contains(id)
    }

    /// Switches a Terminal thread between its terminal and the recorded conversation.
    pub fn show_conversation(&mut self, id: &ThreadId, on: bool) {
        if !on {
            self.terminal_threads.conversation.remove(id);
        } else if self.runs_in_terminal(id) {
            self.terminal_threads.conversation.insert(id.clone());
        }
    }

    /// The machine whose server has the thread.
    pub fn thread_environment(&self, id: &ThreadId) -> Option<EnvironmentId> {
        self.environment_of(id).map(|e| e.id.clone())
    }

    /// The CLI's name, for a Terminal thread.
    pub fn cli_name(&self, id: &ThreadId) -> &'static str {
        self.threads
            .get(id)
            .map_or("The CLI", |thread| thread.model.provider.cli_name())
    }

    /// Whether **Resume** is offered: the CLI is not running, and nobody here is starting it.
    pub fn can_resume_cli(&self, id: &ThreadId, status: ProgramStatus) -> bool {
        let ended = match status {
            ProgramStatus::Connecting | ProgramStatus::Running => false,
            ProgramStatus::Exited { .. } | ProgramStatus::Failed | ProgramStatus::Missing => true,
        };
        ended
            && self.runs_in_terminal(id)
            && !self.terminal_threads.launching.contains(id)
            && self.threads.get(id).is_some_and(|thread| !thread.archived)
    }

    /// Starts the thread's CLI again. Asking twice starts it once.
    pub fn resume_cli(&mut self, id: &ThreadId) -> Option<Command> {
        let known = &mut self.terminal_threads;
        known.start_errors.remove(id);
        known
            .launching
            .insert(id.clone())
            .then(|| Command::ResumeCli {
                thread_id: id.clone(),
            })
    }

    /// The CLI runs, whoever started it: what went wrong before is over.
    pub fn cli_runs(&mut self, id: &ThreadId) {
        self.terminal_threads.start_errors.remove(id);
    }

    /// Whether ending the thread would end a CLI in the middle of a turn. A thread whose surface
    /// is not known yet counts if it can be a Terminal thread.
    pub fn cli_is_working(&self, id: &ThreadId) -> bool {
        self.in_a_turn(id)
            && match self.terminal_threads.surfaces.get(id) {
                Some(surface) => *surface == Surface::Terminal,
                None => self.may_run_in_terminal(id),
            }
    }

    /// Also while the turn waits for the user or its subagents go on after it, unlike [`Self::is_working`].
    pub(super) fn in_a_turn(&self, id: &ThreadId) -> bool {
        self.threads.get(id).is_some_and(|thread| {
            thread.activity.run_active
                || thread.activity.running_subagent_count.unwrap_or(0) > 0
                || matches!(
                    self.thread_status(id),
                    Some(ThreadStatus::Running | ThreadStatus::Waiting)
                )
        })
    }

    /// Whether the thread's server can run its provider's CLI.
    fn may_run_in_terminal(&self, id: &ThreadId) -> bool {
        let (Some(thread), Some(environment)) = (self.threads.get(id), self.environment_of(id))
        else {
            return false;
        };
        let instance = self
            .catalog_of_environment(&environment.id)
            .instance(&thread.model.instance_id);
        !self.is_linked(id)
            && environment
                .terminal_threads
                .as_ref()
                .zip(instance)
                .is_some_and(|(support, instance)| support.drivers.contains(&instance.driver))
    }

    /// What to say beside the terminal: why its CLI is not running, or what it does not show.
    pub fn cli_notice(&self, id: &ThreadId, status: ProgramStatus) -> Option<String> {
        let name = self.cli_name(id);
        let known = &self.terminal_threads;
        match status {
            ProgramStatus::Running => self.subagent_waits(id),
            _ if known.launching.contains(id) => Some(format!("Starting {name}…")),
            ProgramStatus::Connecting => None,
            _ if known.start_errors.contains_key(id) => {
                Some(format!("{name} did not start: {}", known.start_errors[id]))
            }
            ProgramStatus::Missing => Some(format!("{name} is not running.")),
            ProgramStatus::Failed => Some(format!("{name} did not start.")),
            ProgramStatus::Exited { failed: true } if self.closed_before_a_prompt(id) => {
                Some(format!(
                    "{name} closed before its first prompt. If it asked whether you trust this \
                 folder, “No, exit” was preselected: choose “Yes, I trust this folder” before \
                 you press Enter."
                ))
            }
            ProgramStatus::Exited { .. } => Some(format!("{name} has exited.")),
        }
    }

    /// That a subagent of Claude's asks something its CLI does not show: it draws that prompt only
    /// once the server lets go of the request, which a key press in the terminal makes it do.
    fn subagent_waits(&self, id: &ThreadId) -> Option<String> {
        let thread = self.threads.get(id)?;
        if thread.model.provider != ProviderKind::ClaudeAgent {
            return None;
        }
        let items = self.transcripts.get(id)?.items();
        let wanted = items.iter().find_map(|item| match &item.kind {
            ItemKind::Approval {
                state: ApprovalState::Pending,
                unanswerable: None,
                by_subagent: true,
                ..
            } => Some("approval"),
            ItemKind::Question {
                state: QuestionState::Pending,
                unanswerable: None,
                by_subagent: true,
                ..
            } => Some("an answer"),
            _ => None,
        })?;
        Some(format!(
            "A subagent is waiting for {wanted}. Press a key in the terminal to see it, or answer \
             in Conversation."
        ))
    }

    /// Whether Claude's CLI, now closed, never took a prompt. Each prompt is recorded as a run.
    fn closed_before_a_prompt(&self, id: &ThreadId) -> bool {
        self.threads.get(id).is_some_and(|thread| {
            thread.model.provider == ProviderKind::ClaudeAgent
                && thread.activity.latest_run_id.is_none()
        })
    }

    /// Asks what the open thread and the working ones run in (archiving or deleting one of those
    /// may need a yes first), unless that is known, was asked, or their servers have no Terminal
    /// threads.
    pub(super) fn want_surfaces(&mut self) {
        let known = &self.terminal_threads;
        let working = self
            .threads
            .keys()
            .filter(|id| !known.surfaces.contains_key(*id) && !known.asked.contains(*id))
            .filter(|id| self.in_a_turn(id) && self.may_run_in_terminal(id));
        let wanted: Vec<ThreadId> = self
            .selected()
            .into_iter()
            .chain(working)
            .cloned()
            .collect();
        for id in wanted {
            let can_ask = !self.is_linked(&id)
                && self.environment_of(&id).is_some_and(|e| {
                    e.terminal_threads.is_some() && e.connection == ConnectionState::Connected
                });
            if can_ask
                && !self.terminal_threads.surfaces.contains_key(&id)
                && self.terminal_threads.asked.insert(id.clone())
            {
                self.pending_loads
                    .push(Command::LoadSurface { thread_id: id });
            }
        }
    }
}

#[cfg(test)]
mod tests;

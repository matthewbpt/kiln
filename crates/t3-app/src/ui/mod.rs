//! GPUI views. One [`Workspace`] entity owns the [`AppState`] and the
//! backend; the submodules render its parts (sidebar, thread view, composer,
//! command palette) as `impl Workspace` blocks.

mod archived;
mod branch_picker;
mod composer;
mod confirm_settings;
mod diff_panel;
mod draft;
mod environment_dialog;
mod files;
mod git_actions;
mod manage;
mod network;
mod palette;
mod project_dialog;
mod project_settings;
mod pull_requests;
mod question_card;
mod right_panel;
mod settings;
mod sidebar;
mod tasks_panel;
mod terminal_dock;
pub mod terminal_pane;
mod thread_view;

use std::collections::HashMap;
use std::rc::Rc;

use chrono::Utc;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::backend::Backend;
use crate::model::{
    AppState, Command, Confirmation, DraftTarget, ProjectId, RequestId, ThreadId, TranscriptChange,
    Update,
};
use crate::theme::ActiveTokens as _;
use environment_dialog::AddEnvironmentDialog;
use project_dialog::AddProjectDialog;
use terminal_dock::ThreadTerminals;

actions!(
    t3r,
    [
        NewThread,
        NewThreadInCurrentProject,
        NewThreadWithoutProject,
        ToggleCommandPalette,
        OpenSettings,
        PaletteNext,
        PalettePrevious,
        ToggleTerminal,
        ToggleDiff,
        ToggleFiles,
        NewTerminal,
        CloseFileTab,
        NextFileTab,
        PreviousFileTab,
        FindInFile,
        SelectNextThread,
        SelectPreviousThread,
        CloseOverlay,
        Quit
    ]
);

/// The sidebar's clock ticks at least this often (ages shown on rows) and at most this soon
/// after the last tick (a wake time a moment away is not worth a busy loop).
const CLOCK_MAX: std::time::Duration = std::time::Duration::from_secs(30);
const CLOCK_MIN: std::time::Duration = std::time::Duration::from_millis(200);

const MIN_SIDEBAR_WIDTH: f32 = 200.;
const MAX_SIDEBAR_WIDTH: f32 = 480.;

/// `cmd-<key>` on macOS, `ctrl-<key>` elsewhere (`KeyBinding::new` can't
/// resolve `secondary-` without the OS).
#[cfg(target_os = "macos")]
macro_rules! secondary {
    ($key:literal) => {
        concat!("cmd-", $key)
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! secondary {
    ($key:literal) => {
        concat!("ctrl-", $key)
    };
}

/// Registers the app's key bindings.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        // New thread: choose a project first. Shift-N goes straight to the current project, and
        // alt-N starts one without a project (T3's `chat.new`, `chat.newLocal`, …).
        KeyBinding::new(secondary!("n"), NewThread, None),
        KeyBinding::new(secondary!("shift-o"), NewThread, None),
        KeyBinding::new(secondary!("shift-n"), NewThreadInCurrentProject, None),
        KeyBinding::new(secondary!("alt-n"), NewThreadWithoutProject, None),
        KeyBinding::new(secondary!("k"), ToggleCommandPalette, None),
        KeyBinding::new(secondary!("j"), ToggleTerminal, None),
        KeyBinding::new(secondary!("d"), ToggleDiff, None),
        KeyBinding::new(secondary!("shift-e"), ToggleFiles, None),
        KeyBinding::new(secondary!("shift-j"), NewTerminal, None),
        // File tabs. The editor's own find takes ⌘F once it has focus.
        KeyBinding::new(secondary!("w"), CloseFileTab, Some("Workspace")),
        KeyBinding::new(secondary!("shift-]"), NextFileTab, Some("Workspace")),
        KeyBinding::new(secondary!("shift-["), PreviousFileTab, Some("Workspace")),
        KeyBinding::new(secondary!("f"), FindInFile, Some("Workspace && !Input")),
        KeyBinding::new(secondary!("q"), Quit, None),
        KeyBinding::new(secondary!(","), OpenSettings, None),
        // The palette's search field would otherwise keep the arrow keys for itself.
        KeyBinding::new("down", PaletteNext, Some("Palette > Input")),
        KeyBinding::new("up", PalettePrevious, Some("Palette > Input")),
        KeyBinding::new("escape", CloseOverlay, Some("Palette > Input")),
        KeyBinding::new("escape", CloseOverlay, Some("Settings > Input")),
        KeyBinding::new("escape", CloseOverlay, Some("RenameDialog > Input")),
        KeyBinding::new("escape", CloseOverlay, Some("InlineRename > Input")),
        KeyBinding::new("escape", CloseOverlay, Some("CustomSnooze > Input")),
        KeyBinding::new("escape", CloseOverlay, Some("ProjectSettings > Input")),
        // Arrow keys navigate threads unless a text field has focus (the
        // field's own bindings win there); cmd/ctrl-alt works everywhere.
        KeyBinding::new("down", SelectNextThread, Some("Workspace && !Terminal")),
        KeyBinding::new("up", SelectPreviousThread, Some("Workspace && !Terminal")),
        KeyBinding::new(secondary!("alt-down"), SelectNextThread, None),
        KeyBinding::new(secondary!("alt-up"), SelectPreviousThread, None),
        KeyBinding::new("escape", CloseOverlay, Some("Workspace && !Terminal")),
        // Tab and ⇧Tab are shell keys (completion, back-tab). The window root binds them to
        // focus navigation (`gpui_base`'s `Root`, `tab` → `Tab`), and a matching binding is
        // dispatched before the pane's `on_key_down` ever sees the key, so unbind them under the
        // terminal (the deeper context wins) and let the pane send them to the PTY.
        KeyBinding::new("tab", NoAction, Some("Terminal")),
        KeyBinding::new("shift-tab", NoAction, Some("Terminal")),
    ]);
}

pub struct Workspace {
    pub(crate) state: AppState,
    backend: Rc<dyn Backend>,
    focus: FocusHandle,
    composer: Entity<TextareaState>,
    transcript: ListState,
    /// Thread whose transcript `transcript` currently mirrors.
    list_thread: Option<ThreadId>,
    sidebar_width: Pixels,
    resizing_sidebar: bool,
    resizing_terminal: bool,
    resizing_right_panel: bool,
    right_panel_width: Pixels,
    diff_rows: diff_panel::DiffRows,
    diff_scroll: UniformListScrollHandle,
    /// The text and editors of the files open as tabs, as far as they have been shown.
    file_viewers: HashMap<crate::model::FileRef, files::FileViewer>,
    tree_scroll: UniformListScrollHandle,
    /// The visible rows of the right panel's file tree, as last drawn.
    tree_rows: Rc<Vec<crate::model::TreeRow>>,
    /// The path of the file in view, for highlighting its row.
    tree_active: Option<String>,
    /// A file the tree should scroll to as soon as its row is there.
    tree_reveal: Option<String>,
    terminals: HashMap<ThreadId, ThreadTerminals>,
    question_inputs: HashMap<(RequestId, String), (Entity<InputState>, Subscription)>,
    terminal_height: Pixels,
    terminal_command: Option<(String, Vec<String>)>,
    palette: Option<palette::PaletteState>,
    branch_picker: Option<branch_picker::BranchPickerState>,
    settings_open: bool,
    settings_rename: Option<settings::RenameState>,
    settings_link: Option<settings::LinkForm>,
    network_ui: network::NetworkUi,
    preferences_path: Option<std::path::PathBuf>,
    add_environment: Option<AddEnvironmentDialog>,
    add_project: Option<AddProjectDialog>,
    rename: Option<manage::RenameDialog>,
    /// A thread's title being edited in its sidebar row.
    inline_rename: Option<manage::InlineRename>,
    custom_snooze: Option<manage::CustomSnoozeDialog>,
    project_settings: Option<project_settings::ProjectSettingsDialog>,
    confirm: Option<Confirmation>,
    /// The commit dialog of the header's Git actions, and the default-branch question.
    git_commit: Option<git_actions::CommitDialog>,
    git_confirm: Option<git_actions::DefaultBranchConfirm>,
    /// The native folder picker is open: don't stack a second one.
    picking_project_folder: bool,
    /// A problem to show in the sidebar until dismissed (e.g. a failed add-project).
    notice: Option<String>,
    /// A neutral confirmation to show in the sidebar until dismissed (e.g. "Path copied").
    info: Option<String>,
    /// Projects the backend reported that we asked for: opened once the window is at hand.
    opened_projects: Vec<ProjectId>,
    /// A new-thread draft's thread has arrived: its composer takes over once the window is at hand.
    launched: bool,
    /// The selection the backend was last told about.
    backend_selection: Option<ThreadId>,
    _updates: Task<()>,
    /// Wakes the sidebar when a snooze ends or a thread's time in Working runs out.
    _clock: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(backend: Rc<dyn Backend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .submit_on_enter(true)
                .auto_grow(1, 10)
                .placeholder("Ask anything, @tag files, / for commands")
        });
        let subscriptions = vec![
            cx.subscribe_in(&composer, window, Self::on_composer_event),
            // Coming back to the window reads what finished while it was in the background.
            cx.observe_window_activation(window, |this, window, cx| {
                this.flush_visits(window, false);
                cx.notify();
            }),
        ];

        let rx = backend.subscribe();
        // Whatever the backend already has (the snapshot) goes into the very
        // first frame; the rest streams in through the pump below.
        let initial: Vec<Update> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let updates = cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                // Coalesce whatever else is queued into one notify.
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                let applied = this.update_in(cx, |this, window, cx| {
                    for update in batch {
                        this.apply_update(update, cx);
                    }
                    for project in std::mem::take(&mut this.opened_projects) {
                        this.open_added_project(&project, window, cx);
                    }
                    if std::mem::take(&mut this.launched) {
                        this.draft_launched(window, cx);
                    }
                    this.flush_visits(window, false);
                    cx.notify();
                });
                if applied.is_err() {
                    break;
                }
            }
        });

        // The sidebar's clock: re-reads the list when something in it changes by itself.
        let clock = cx.spawn(async move |this, cx| {
            loop {
                let wait = this.update(cx, |this, cx| {
                    let now = Utc::now();
                    this.state.tick(now);
                    this.state.expire_git_notices(now);
                    cx.notify();
                    let wake = [this.state.next_wake(now), this.state.git_notice_wake()]
                        .into_iter()
                        .flatten()
                        .filter(|at| *at > now)
                        .min();
                    wake.map_or(CLOCK_MAX, |at| {
                        (at - now)
                            .to_std()
                            .unwrap_or_default()
                            .clamp(CLOCK_MIN, CLOCK_MAX)
                    })
                });
                let Ok(wait) = wait else {
                    break;
                };
                cx.background_executor().timer(wait).await;
            }
        });

        let transcript = ListState::new(0, ListAlignment::Top, px(1200.));
        transcript.set_follow_mode(FollowMode::Tail);

        let mut this = Self {
            state: AppState::default(),
            backend,
            focus: cx.focus_handle(),
            composer,
            transcript,
            list_thread: None,
            sidebar_width: px(272.),
            resizing_sidebar: false,
            resizing_terminal: false,
            resizing_right_panel: false,
            right_panel_width: right_panel::default_width(),
            diff_rows: Default::default(),
            diff_scroll: UniformListScrollHandle::new(),
            file_viewers: HashMap::new(),
            tree_scroll: UniformListScrollHandle::new(),
            tree_rows: Rc::new(Vec::new()),
            tree_active: None,
            tree_reveal: None,
            terminals: HashMap::new(),
            question_inputs: HashMap::new(),
            terminal_height: terminal_dock::default_height(),
            terminal_command: None,
            palette: None,
            branch_picker: None,
            settings_open: false,
            settings_rename: None,
            settings_link: None,
            network_ui: Default::default(),
            preferences_path: None,
            add_environment: None,
            add_project: None,
            rename: None,
            inline_rename: None,
            custom_snooze: None,
            project_settings: None,
            confirm: None,
            git_commit: None,
            git_confirm: None,
            picking_project_folder: false,
            notice: None,
            info: None,
            opened_projects: Vec::new(),
            launched: false,
            backend_selection: None,
            _updates: updates,
            _clock: clock,
            _subscriptions: subscriptions,
        };
        for update in initial {
            this.apply_update(update, cx);
        }
        // Actions only reach the workspace when focus is inside it.
        this.focus.focus(window, cx);
        this
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Current text in the composer field.
    pub fn composer_value(&self, cx: &App) -> String {
        self.composer.read(cx).value().to_string()
    }

    /// Focus handle of the composer's text field.
    pub fn composer_focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.focus_handle(cx)
    }

    fn apply_update(&mut self, update: Update, cx: &App) {
        let is_snapshot = matches!(update, Update::Snapshot(_));
        let outcome = self.state.apply(update);
        if is_snapshot && self.state.selected().is_none() && !self.state.is_drafting() {
            self.state.select_next();
        }
        if let Some(result) = outcome.add_environment {
            self.finish_add_environment(result);
        }
        if let Some(result) = outcome.link_environment {
            self.finish_link_environment(result);
        }
        if let Some(message) = outcome.action_error {
            self.notice = Some(message);
        }
        if let Some(message) = outcome.add_project_error {
            self.finish_add_project_error(message);
        }
        if let Some((environment, partial, result)) = outcome.directory_listing {
            self.finish_directory_listing(&environment, partial, result, cx);
        }
        self.opened_projects.extend(outcome.added_project);
        self.launched |= outcome.launched.is_some();
        let state = &self.state;
        self.terminals.retain(|id, _| state.thread(id).is_some());
        if self.state.right_panel().shows_changes()
            && self
                .state
                .selected()
                .is_some_and(|id| outcome.turns_changed.contains(id))
        {
            self.load_diff();
        }
        for thread in &outcome.turns_changed {
            // The agent edits files: what is on view may have changed.
            self.refresh_files_after_turn(thread);
        }
        for thread in outcome.git_refresh {
            if self.state.selected() == Some(&thread) {
                self.refresh_git_status_of(&thread);
            }
        }
        if let Some((thread, branch)) = outcome.git_branch_created {
            let command = self.state.follow_created_branch(&thread, &branch);
            self.execute(command);
        }
        let selected = self.state.selected().cloned();
        self.sync_backend_selection();
        if selected != self.list_thread {
            self.sync_transcript_list();
            return;
        }
        for (thread, change) in outcome.transcript_changes {
            if Some(&thread) != selected.as_ref() {
                continue;
            }
            match change {
                TranscriptChange::Reset => self.sync_transcript_list(),
                TranscriptChange::Inserted(ix) => self.transcript.splice(ix..ix, 1),
                TranscriptChange::Updated(ix) => self.transcript.remeasure_items(ix..ix + 1),
            }
        }
    }

    /// Tells the backend which thread is shown, so it streams that one only.
    fn sync_backend_selection(&mut self) {
        let selected = self.state.selected().cloned();
        if selected != self.backend_selection {
            self.backend_selection = selected.clone();
            self.backend.select_thread(selected);
            // A thread's folder may have changed since it was last shown.
            self.refresh_git_status();
        }
    }

    /// Resets the virtualized list to the selected thread's transcript.
    fn sync_transcript_list(&mut self) {
        self.list_thread = self.state.selected().cloned();
        let count = self
            .list_thread
            .as_ref()
            .map_or(0, |id| self.state.transcript(id).items().len());
        self.transcript.reset(count);
        self.transcript.set_follow_mode(FollowMode::Tail);
    }

    /// After an optimistic local edit (send, approval response): grow the
    /// list to the transcript and re-measure.
    fn after_local_transcript_edit(&mut self) {
        let Some(thread) = &self.list_thread else {
            return;
        };
        let len = self.state.transcript(thread).items().len();
        let have = self.transcript.item_count();
        if len > have {
            self.transcript.splice(have..have, len - have);
        }
        self.transcript.remeasure();
    }

    fn execute(&self, command: Option<Command>) {
        if let Some(command) = command {
            self.backend.execute(command);
        }
    }

    /// Tells the server about the thread on screen: opened, or finished while it is shown.
    /// `by_user` is for a thread the user just picked (that is a visit whatever the window
    /// says); otherwise only while the window is the one in front, so a run that ends while the
    /// app is in the background stays *Done*.
    fn flush_visits(&mut self, window: &Window, by_user: bool) {
        if (by_user || window.is_window_active())
            && let Some(command) = self.state.pending_visit(chrono::Utc::now())
        {
            self.backend.execute(command);
        }
    }

    /// Call after anything that may have changed the selection.
    fn selection_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_backend_selection();
        self.flush_visits(window, true);
        if self.state.selected() != self.list_thread.as_ref() {
            self.sync_transcript_list();
            let draft = self.state.draft().to_string();
            self.composer
                .update(cx, |c, cx| c.set_value(draft, window, cx));
        }
        if self.state.right_panel().shows_changes()
            && let Some(thread) = self.state.selected()
            && self.state.diffs().state(thread).is_none()
        {
            self.load_diff();
        }
        // The file tree follows the thread's folder.
        let commands = self.state.ensure_tree();
        for command in commands {
            self.backend.execute(command);
        }
        cx.notify();
    }

    pub fn select_thread(&mut self, id: &ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select(id);
        self.selection_changed(window, cx);
    }

    /// New thread: pick a project first. With nowhere to put a thread, adding a project is the
    /// way forward.
    fn new_thread(&mut self, _: &NewThread, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.new_thread_choices().is_empty() {
            if self.add_project.is_none() {
                self.open_add_project(None, window, cx);
            }
            return;
        }
        self.open_new_thread_palette(window, cx);
    }

    /// New thread in the current project, without asking (shift-click, ⇧⌘N).
    pub(crate) fn new_thread_in_current_project(
        &mut self,
        _: &NewThreadInCurrentProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.state.current_target() {
            Some(target) => self.start_draft_for(target, window, cx),
            None => self.new_thread(&NewThread, window, cx),
        }
    }

    /// New thread with no project (⌥⌘N).
    fn new_thread_without_project(
        &mut self,
        _: &NewThreadWithoutProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_no_project_draft(window, cx);
    }

    /// A draft with no project, on the current machine (else this computer).
    pub(crate) fn start_no_project_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(environment) = self.state.no_project_target() {
            self.start_draft_for(DraftTarget::NoProject(environment), window, cx);
        }
    }

    /// Opens the new-thread page for a project.
    pub(crate) fn new_thread_in(
        &mut self,
        project: &ProjectId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_draft_for(DraftTarget::Project(project.clone()), window, cx);
    }

    pub(crate) fn start_draft_for(
        &mut self,
        target: DraftTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let command = self.state.start_draft(target);
        self.show_new_thread(command, window, cx);
    }

    /// Shows whatever new-thread draft or thread the state is on now (after `start_draft`, or an
    /// "add project" that opened an existing project).
    pub(crate) fn show_new_thread(
        &mut self,
        command: Option<Command>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.execute(command);
        self.palette = None;
        self.selection_changed(window, cx);
        let draft = self.state.draft().to_string();
        self.composer
            .update(cx, |c, cx| c.set_value(draft, window, cx));
        self.composer.focus_handle(cx).focus(window, cx);
    }

    /// The thread a draft launched is open: its composer starts empty.
    fn draft_launched(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selection_changed(window, cx);
        self.composer
            .update(cx, |c, cx| c.set_value("", window, cx));
        self.composer.focus_handle(cx).focus(window, cx);
    }

    fn select_next(&mut self, _: &SelectNextThread, window: &mut Window, cx: &mut Context<Self>) {
        self.state.select_next();
        self.selection_changed(window, cx);
    }

    fn select_previous(
        &mut self,
        _: &SelectPreviousThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.select_previous();
        self.selection_changed(window, cx);
    }

    fn close_overlay(&mut self, _: &CloseOverlay, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirm.is_some() {
            self.close_confirm(cx);
        } else if self.inline_rename.is_some() {
            self.cancel_inline_rename(window, cx);
        } else if self.custom_snooze.is_some() {
            self.close_custom_snooze(window, cx);
        } else if self.project_settings.is_some() {
            self.close_project_settings(window, cx);
        } else if self.rename.is_some() {
            self.close_rename(window, cx);
        } else if self.add_environment.is_some() {
            self.add_environment = None;
            cx.notify();
        } else if self.add_project.is_some() {
            self.close_add_project(cx);
        } else if self.settings_rename.is_some() {
            self.settings_rename = None;
            cx.notify();
        } else if self.settings_open {
            self.close_settings(window, cx);
        } else if self.branch_picker.is_some() {
            self.close_branch_picker(window, cx);
        } else if self.palette.is_some() {
            self.close_palette(window, cx);
        } else {
            cx.propagate();
        }
    }

    pub(crate) fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let command = self.state.submit_composer(Utc::now());
        // A draft keeps its text until the server has the thread (a refusal leaves it to resend).
        if command.is_some() && !self.state.is_drafting() {
            self.composer
                .update(cx, |c, cx| c.set_value("", window, cx));
            self.after_local_transcript_edit();
        }
        self.execute(command);
        cx.notify();
    }

    pub(crate) fn stop_turn(&mut self, cx: &mut Context<Self>) {
        let command = self.state.stop();
        self.execute(command);
        cx.notify();
    }

    fn on_composer_event(
        &mut self,
        composer: &Entity<TextareaState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                let value = composer.read(cx).value().to_string();
                if value != self.state.draft() {
                    self.state.set_draft(value);
                    cx.notify();
                }
            }
            InputEvent::PressEnter { shift: false, .. } => self.submit_composer(window, cx),
            _ => {}
        }
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let sidebar = self.render_sidebar(window, cx);
        let main = self.render_main(window, cx);

        div()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::new_thread))
            .on_action(cx.listener(Self::new_thread_in_current_project))
            .on_action(cx.listener(Self::new_thread_without_project))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::toggle_palette))
            .on_action(cx.listener(Self::palette_next))
            .on_action(cx.listener(Self::palette_previous))
            .on_action(cx.listener(Self::open_settings_action))
            .on_action(cx.listener(Self::toggle_terminal))
            .on_action(cx.listener(Self::toggle_diff))
            .on_action(cx.listener(Self::toggle_files))
            .on_action(cx.listener(Self::new_terminal))
            .on_action(cx.listener(Self::close_overlay))
            .on_action(cx.listener(Self::close_file_tab_action))
            .on_action(cx.listener(Self::next_file_tab))
            .on_action(cx.listener(Self::previous_file_tab))
            .on_action(cx.listener(Self::find_in_file))
            .on_action(|_: &Quit, _, cx| cx.quit())
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if this.resizing_sidebar {
                    this.sidebar_width = ev
                        .position
                        .x
                        .clamp(px(MIN_SIDEBAR_WIDTH), px(MAX_SIDEBAR_WIDTH));
                    cx.notify();
                }
                if this.resizing_right_panel {
                    let window_width = window.bounds().size.width;
                    this.right_panel_width = (window_width - ev.position.x)
                        .clamp(px(right_panel::MIN_PANEL_WIDTH), window_width * 0.7);
                    cx.notify();
                }
                if this.resizing_terminal {
                    let window_height = window.bounds().size.height;
                    this.terminal_height = (window_height - ev.position.y)
                        .clamp(px(terminal_dock::MIN_TERMINAL_HEIGHT), window_height * 0.75);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.resizing_sidebar || this.resizing_terminal || this.resizing_right_panel
                    {
                        this.resizing_sidebar = false;
                        this.resizing_right_panel = false;
                        this.resizing_terminal = false;
                        cx.notify();
                    }
                }),
            )
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .bg(tokens.background)
            .text_color(tokens.foreground)
            .text_size(px(14.))
            .when(self.resizing_sidebar, |d| d.cursor_col_resize())
            .child(sidebar)
            .child(
                // Resize handle straddling the sidebar's border.
                div()
                    .id("sidebar-resize")
                    .flex_none()
                    .w(px(5.))
                    .ml(px(-3.))
                    .h_full()
                    .cursor_col_resize()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.resizing_sidebar = true;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    ),
            )
            .child(main)
            .children(self.render_right_panel(cx))
            .when(self.settings_open, |d| {
                d.child(self.render_settings(window, cx))
            })
            .when(self.palette.is_some(), |d| {
                d.child(self.render_palette(window, cx))
            })
            .when(self.branch_picker.is_some(), |d| {
                d.child(self.render_branch_picker(window, cx))
            })
            .when(self.add_environment.is_some(), |d| {
                d.child(self.render_add_environment(window, cx))
            })
            .when(self.add_project.is_some(), |d| {
                d.child(self.render_add_project(window, cx))
            })
            .when(self.rename.is_some(), |d| {
                d.child(self.render_rename(window, cx))
            })
            .when(self.project_settings.is_some(), |d| {
                d.child(self.render_project_settings(window, cx))
            })
            .when(self.custom_snooze.is_some(), |d| {
                d.child(self.render_custom_snooze(window, cx))
            })
            .when(self.git_commit.is_some(), |d| {
                d.child(self.render_git_commit(window, cx))
            })
            .when(self.git_confirm.is_some(), |d| {
                d.child(self.render_git_confirm(window, cx))
            })
            .when(self.confirm.is_some(), |d| {
                d.child(self.render_confirm(window, cx))
            })
    }
}

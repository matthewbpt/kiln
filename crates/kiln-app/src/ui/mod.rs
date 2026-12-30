//! GPUI views. One [`Workspace`] entity owns the [`AppState`] and the
//! backend; the submodules render its parts (sidebar, thread view, composer,
//! command palette) as `impl Workspace` blocks.

mod archived;
mod attachments;
mod available;
mod backdrop;
mod background;
mod branch_picker;
mod citations;
mod composer;
mod composer_menu;
mod confirm_settings;
mod context_chips;
mod diff_comment;
mod diff_panel;
mod draft;
mod editor;
mod environment_dialog;
mod files;
mod git_actions;
mod image_viewer;
mod import_wizard;
mod issues;
mod keymap;
mod link_card;
mod linked;
mod machines;
mod manage;
mod mcp_sign_in;
mod model_picker;
mod network;
mod notifications;
mod palette;
mod project_dialog;
mod project_settings;
mod pull_request_panel;
mod pull_requests;
mod question_card;
mod queue;
mod quit;
mod revert;
mod right_panel;
mod scheduled_tasks;
mod secret_card;
mod server;
mod settings;
mod settings_providers;
mod settings_telegram;
mod sidebar;
mod tasks_panel;
mod terminal_dock;
pub mod terminal_pane;
mod terminal_thread;
mod thread_find;
mod thread_view;
mod usage;
mod usage_page;
mod window_frame;
mod workspaces;
mod worktree_picker;

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use chrono::Utc;
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::backend::Backend;
use crate::model::{
    AppState, Command, Confirmation, DraftTarget, ProjectId, RequestId, SelectionOutcome, ThreadId,
    TranscriptChange, Update,
};
use crate::notify::{Delivery, NullDelivery};
use crate::theme::ActiveTokens as _;
use environment_dialog::AddEnvironmentDialog;
use import_wizard::ImportWizardView;
pub use keymap::Platform;
use project_dialog::AddProjectDialog;
pub use quit::install_quit;
use terminal_dock::ThreadTerminals;
pub use window_frame::{main_window_options, set_window_platform};

actions!(
    kiln,
    [
        NewThread,
        NewThreadInCurrentProject,
        NewThreadWithoutProject,
        ToggleCommandPalette,
        CiteSelectionFocus,
        EditCitationComment,
        CommentOnDiffLines,
        DiffLineNext,
        DiffLinePrevious,
        DiffLinesExtendDown,
        DiffLinesExtendUp,
        OpenFilePalette,
        OpenSettings,
        PaletteNext,
        PalettePrevious,
        ToggleTerminal,
        ToggleDiff,
        ToggleFiles,
        OpenEditor,
        NewTerminal,
        CloseFileTab,
        NextFileTab,
        PreviousFileTab,
        FindInFile,
        SelectNextThread,
        SelectPreviousThread,
        ToggleSettled,
        CloseOverlay,
        PreviousImage,
        NextImage,
        ViewerFocusNext,
        ViewerFocusPrevious,
        ComposerMenuNext,
        ComposerMenuPrevious,
        ComposerMenuAccept,
        ComposerMenuDismiss,
        SettingsSectionNext,
        SettingsSectionPrevious,
        SettingsSectionFirst,
        SettingsSectionLast,
        ToggleUsage,
        Quit,
        QuitAndStopServer
    ]
);

/// A period of Settings → Usage, by its place among the four.
#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = kiln, no_json)]
pub(super) struct UsagePeriod(pub(super) usize);

/// The sidebar's clock ticks at least this often (ages shown on rows) and at most this soon
/// after the last tick (a wake time a moment away is not worth a busy loop).
const CLOCK_MAX: std::time::Duration = std::time::Duration::from_secs(30);
const CLOCK_MIN: std::time::Duration = std::time::Duration::from_millis(200);

/// How tall a transcript row counts before it is first drawn: a rough average, so the
/// scrollbar's thumb is about the right size and every row is reachable from the first frame.
/// Each row's real height replaces it once drawn.
const ROW_HEIGHT_HINT: f32 = 96.;
const MIN_SIDEBAR_WIDTH: f32 = 200.;
const MAX_SIDEBAR_WIDTH: f32 = 480.;

/// Registers the app's key bindings for this OS.
pub fn bind_keys(cx: &mut App) {
    bind_keys_for(Platform::current(), cx);
}

/// Registers the key bindings of `platform` (tests bind the Linux table on a Mac host).
pub fn bind_keys_for(platform: Platform, cx: &mut App) {
    let bindings: Vec<KeyBinding> = keymap::bindings(platform)
        .into_iter()
        .map(|b| b.into_key_binding(cx))
        .collect();
    cx.bind_keys(bindings);
}

pub struct Workspace {
    pub(crate) state: AppState,
    backend: Rc<dyn Backend>,
    focus: FocusHandle,
    composer: Entity<TextareaState>,
    /// What the suggestion popup was last asked about: the composer, its text and its caret.
    menu_synced: Option<(crate::model::ComposerTarget, String, usize)>,
    /// A `@` search waiting out its rest before it is sent.
    menu_search: Option<Task<()>>,
    menu_scroll: ScrollHandle,
    /// The queue shows all its messages, not the first few.
    queue_expanded: bool,
    transcript: ListState,
    /// Thread whose transcript `transcript` currently mirrors.
    list_thread: Option<ThreadId>,
    /// The rows `transcript` lists: that thread's conversation, turns folded and tools grouped.
    rows: Vec<crate::model::timeline::TimelineRow>,
    /// The search hit the list has already scrolled to, so a later update does not scroll again.
    jumped_to: Option<(ThreadId, String)>,
    /// Decoded images for the composer's thumbnails and the transcript's, by attachment key.
    images: HashMap<String, Arc<Image>>,
    /// Images pasted so far: names the next (`pasted-image-N.png`).
    pasted_images: u32,
    sidebar_width: Pixels,
    resizing_sidebar: bool,
    resizing_terminal: bool,
    resizing_right_panel: bool,
    /// Who draws the title bar, as of the last frame.
    chrome: window_frame::Chrome,
    /// A press in a title strip that moves the window once the pointer moves.
    window_move_pending: bool,
    /// The window's corner radii as of the last frame (non-zero only with our decorations).
    corner_radii: gpui_kit::Corners<Pixels>,
    right_panel_width: Pixels,
    diff_rows: diff_panel::DiffRows,
    diff_scroll: UniformListScrollHandle,
    /// Lines selected in the changes view, and comments being written about them.
    diff_comments: diff_comment::DiffComments,
    /// The text and editors of the files open as tabs, as far as they have been shown.
    file_viewers: HashMap<crate::model::FileRef, files::FileViewer>,
    /// A line to scroll a file to once its text is in the editor (a path clicked in the
    /// transcript, `file:42`).
    reveal_line: Option<(crate::model::FileRef, u32)>,
    /// Assistant messages with their file paths made links: item id → (hash of the text and
    /// folder it was made from, the result), so a frame does not scan the text again.
    linkified: HashMap<String, (u64, SharedString)>,
    tree_scroll: UniformListScrollHandle,
    /// The visible rows of the right panel's file tree, as last drawn.
    tree_rows: Rc<Vec<crate::model::TreeRow>>,
    /// The path of the file in view, for highlighting its row.
    tree_active: Option<String>,
    /// A file the tree should scroll to as soon as its row is there.
    tree_reveal: Option<String>,
    terminals: HashMap<ThreadId, ThreadTerminals>,
    /// The CLIs of Terminal threads shown so far.
    agents: HashMap<ThreadId, terminal_thread::AgentTerminal>,
    draft_branch_input: Option<draft::DraftBranchInput>,
    question_inputs: HashMap<(RequestId, String), (Entity<InputState>, Subscription)>,
    /// The inputs of the open secret card, by card and field.
    secret_inputs: HashMap<(String, usize), (Entity<InputState>, Subscription)>,
    /// The open `t3_environment_link` card's form.
    link_card_form: Option<link_card::LinkCardForm>,
    /// The paste field of the open MCP sign-in dialog.
    mcp_sign_in_input: Option<mcp_sign_in::McpSignInInput>,
    /// How linking back went, shown under Settings' links until Settings closes.
    settings_link_notice: Option<String>,
    /// What is ticked on each access-request prompt, until answered.
    access_prompt_choice: HashMap<String, crate::model::AccessParts>,
    /// Settings → Machines: a link being turned on, why a toggle can't be, and a request form.
    machine_pending: Option<machines::PendingLink>,
    machine_notice: Option<machines::MachineNotice>,
    machine_request: Option<machines::RequestForm>,
    terminal_height: Pixels,
    terminal_command: Option<(String, Vec<String>)>,
    palette: Option<palette::PaletteState>,
    thread_find: Option<thread_find::ThreadFind>,
    model_picker: Option<model_picker::PickerState>,
    branch_picker: Option<branch_picker::BranchPickerState>,
    worktree_picker: Option<worktree_picker::WorktreePickerState>,
    settings_open: bool,
    pull_request_next_read: pull_request_panel::NextRead,
    /// Which section Settings shows; kept while closed, for the session.
    settings_nav: crate::model::settings_nav::SettingsNav,
    /// Settings' own focus, so its nav takes the arrow keys.
    settings_focus: FocusHandle,
    settings_scroll: ScrollHandle,
    /// The image viewer's controls, and what had focus before it opened (`Some` while open; the
    /// inner `None` when nothing had).
    viewer_focus: image_viewer::ViewerFocus,
    viewer_return_focus: Option<Option<FocusHandle>>,
    /// Focus of each image thumbnail in the transcript, by element id.
    thumbnail_focus: HashMap<SharedString, FocusHandle>,
    /// The context id of the quoted output whose excerpt the composer shows.
    inspected_context: Option<String>,
    /// Quotes of assistant responses: citing, their comments, and going to their source.
    citations: citations::Citations,
    /// Settings → Usage: what it shows and what it has read.
    usage: crate::model::usage_page::UsagePage,
    usage_filter: Option<usage_page::UsageFilter>,
    /// The Scheduled tasks page, when open.
    scheduled: Option<scheduled_tasks::ScheduledUi>,
    /// How many task saves this window asked for. It outlives the page, so a late answer never
    /// matches a later form.
    scheduled_saves: u64,
    telegram: Option<settings_telegram::TelegramUi>,
    settings_rename: Option<settings::RenameState>,
    /// Settings → Providers' selection and editor inputs, once shown.
    providers_ui: Option<settings_providers::ProvidersUi>,
    settings_link: Option<settings::LinkForm>,
    network_ui: network::NetworkUi,
    preferences_path: Option<std::path::PathBuf>,
    add_environment: Option<AddEnvironmentDialog>,
    import_wizard: Option<ImportWizardView>,
    add_project: Option<AddProjectDialog>,
    rename: Option<manage::RenameDialog>,
    workspace_name: Option<workspaces::WorkspaceNameDialog>,
    /// A thread's title being edited in its sidebar row.
    inline_rename: Option<manage::InlineRename>,
    custom_snooze: Option<manage::CustomSnoozeDialog>,
    project_settings: Option<project_settings::ProjectSettingsDialog>,
    confirm: Option<Confirmation>,
    quit_dialog: Option<quit::QuitDialog>,
    /// "Don't show again" was ticked on the notice that the server goes on.
    quit_notice_dismissed: bool,
    /// The server has stopped for Quit and Stop Server: quit once the window is at hand.
    quit_now: bool,
    /// The process of the replaced server whose notice the user has closed.
    replacement_seen: Option<u32>,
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
    /// The selection moved and the composer's field has yet to be refilled (see
    /// [`Self::refill_composer`]).
    composer_stale: bool,
    /// The selection the backend was last told about.
    backend_selection: Option<ThreadId>,
    /// The child threads the backend was last asked to read the requests of.
    backend_requests: Vec<ThreadId>,
    /// How desktop notifications and alert sounds reach the user.
    delivery: Rc<dyn Delivery>,
    /// Whether the window is the one in front (notifications for what you can see are skipped).
    window_active: bool,
    /// Whether any of the window can be seen: not minimised, nor wholly covered where the platform
    /// can tell.
    window_visible: bool,
    /// Where a clicked notification reports its thread (it may be clicked from any thread).
    notification_clicks: async_channel::Sender<ThreadId>,
    _notification_clicks: Task<()>,
    _updates: Task<()>,
    /// Wakes the sidebar when a snooze ends or a thread's time in Working runs out.
    _clock: Task<()>,
    _background_ticker: Task<()>,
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
            cx.observe_self(Self::read_pull_request_when_due),
            // Coming back to the window reads what finished while it was in the background.
            cx.observe_window_activation(window, |this, window, cx| {
                this.window_active = window.is_window_active();
                this.flush_visits(window);
                cx.notify();
            }),
            {
                let this = cx.weak_entity();
                window.observe_window_visibility(move |visibility, _, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.window_visible = visibility.is_visible();
                        cx.notify();
                    });
                })
            },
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
                    this.refill_composer(window, cx);
                    for project in std::mem::take(&mut this.opened_projects) {
                        this.open_added_project(&project, window, cx);
                    }
                    if std::mem::take(&mut this.launched) {
                        this.draft_launched(window, cx);
                    }
                    // A queued message being edited left the queue: the field gets the draft back.
                    if let Some(draft) = this.state.take_composer_reset() {
                        this.set_composer_text(&draft, window, cx);
                    }
                    this.process_notifications(Utc::now());
                    this.flush_visits(window);
                    if this.quit_now {
                        window.remove_window();
                    }
                    cx.notify();
                });
                if applied.is_err() {
                    break;
                }
            }
        });

        // The elapsed time of the open thread's background work, or of the subagent it is,
        // counts seconds (T3's `tickTextContent`); nothing redraws while there is none.
        let background_ticker = cx.spawn(async move |this, cx| {
            loop {
                let ticking = this.update(cx, |this, cx| {
                    let subagent_live = this
                        .state
                        .selected()
                        .is_some_and(|id| this.state.subagent_is_live(id));
                    if this.state.background_tick(Utc::now()).is_some()
                        || subagent_live
                        || this.state.right_panel().shows_tasks()
                        // Its uptime.
                        || (this.settings_open
                            && this.settings_section() == crate::model::settings_nav::SettingsSection::Server)
                    {
                        cx.notify();
                    }
                });
                if ticking.is_err() {
                    break;
                }
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
            }
        });

        // The sidebar's clock: re-reads the list when something in it changes by itself.
        let clock = cx.spawn(async move |this, cx| {
            loop {
                let wait = this.update(cx, |this, cx| {
                    let now = Utc::now();
                    this.state.tick(now);
                    this.state.expire_git_notices(now);
                    // A wake completion's grace may have run out.
                    this.process_notifications(now);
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

        let (notification_clicks, clicked) = async_channel::unbounded::<ThreadId>();
        let clicks = cx.spawn_in(window, async move |this, cx| {
            while let Ok(thread) = clicked.recv().await {
                let handled = this.update_in(cx, |this, window, cx| {
                    this.open_from_notification(&thread, window, cx)
                });
                if handled.is_err() {
                    break;
                }
            }
        });

        let transcript = ListState::new(0, ListAlignment::Top, px(1200.));
        transcript.set_follow_mode(FollowMode::Tail);

        let mut this = Self {
            state: AppState::default(),
            backend,
            focus: cx.focus_handle(),
            composer,
            menu_synced: None,
            menu_search: None,
            menu_scroll: ScrollHandle::new(),
            queue_expanded: false,
            transcript,
            list_thread: None,
            rows: Vec::new(),
            jumped_to: None,
            images: HashMap::new(),
            pasted_images: 0,
            sidebar_width: px(272.),
            resizing_sidebar: false,
            resizing_terminal: false,
            resizing_right_panel: false,
            chrome: window_frame::Chrome::default(),
            window_move_pending: false,
            corner_radii: Default::default(),
            right_panel_width: right_panel::default_width(),
            diff_rows: Default::default(),
            diff_scroll: UniformListScrollHandle::new(),
            diff_comments: diff_comment::DiffComments::new(cx),
            file_viewers: HashMap::new(),
            reveal_line: None,
            linkified: HashMap::new(),
            tree_scroll: UniformListScrollHandle::new(),
            tree_rows: Rc::new(Vec::new()),
            tree_active: None,
            tree_reveal: None,
            terminals: HashMap::new(),
            agents: HashMap::new(),
            draft_branch_input: None,
            question_inputs: HashMap::new(),
            secret_inputs: HashMap::new(),
            link_card_form: None,
            mcp_sign_in_input: None,
            settings_link_notice: None,
            access_prompt_choice: HashMap::new(),
            machine_pending: None,
            machine_notice: None,
            machine_request: None,
            terminal_height: terminal_dock::default_height(),
            terminal_command: None,
            palette: None,
            thread_find: None,
            model_picker: None,
            branch_picker: None,
            worktree_picker: None,
            settings_open: false,
            pull_request_next_read: Default::default(),
            settings_nav: Default::default(),
            settings_focus: cx.focus_handle(),
            settings_scroll: ScrollHandle::new(),
            viewer_focus: image_viewer::ViewerFocus::new(cx),
            viewer_return_focus: None,
            thumbnail_focus: HashMap::new(),
            inspected_context: None,
            citations: citations::Citations::new(cx),
            usage: Default::default(),
            usage_filter: None,
            scheduled: None,
            scheduled_saves: 0,
            telegram: None,
            settings_rename: None,
            providers_ui: None,
            settings_link: None,
            network_ui: Default::default(),
            preferences_path: None,
            add_environment: None,
            import_wizard: None,
            add_project: None,
            rename: None,
            workspace_name: None,
            inline_rename: None,
            custom_snooze: None,
            project_settings: None,
            confirm: None,
            quit_dialog: None,
            quit_notice_dismissed: false,
            quit_now: false,
            replacement_seen: None,
            git_commit: None,
            git_confirm: None,
            picking_project_folder: false,
            notice: None,
            info: None,
            opened_projects: Vec::new(),
            launched: false,
            composer_stale: false,
            backend_selection: None,
            backend_requests: Vec::new(),
            delivery: Rc::new(NullDelivery),
            window_active: window.is_window_active(),
            window_visible: window.is_visible(),
            notification_clicks,
            _notification_clicks: clicks,
            _updates: updates,
            _clock: clock,
            _background_ticker: background_ticker,
            _subscriptions: subscriptions,
        };
        for update in initial {
            this.apply_update(update, cx);
        }
        this.refill_composer(window, cx);
        let workspace = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            workspace
                .update(cx, |this, cx| this.may_close(window, cx))
                .unwrap_or(true)
        });
        // Actions only reach the workspace when focus is inside it.
        this.focus.focus(window, cx);
        this
    }

    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Current text in the composer field.
    /// The message the window is showing as a notice, if any.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Where the transcript is scrolled to: the first visible item and the pixels into it.
    pub fn transcript_scroll_top(&self) -> (usize, Pixels) {
        let top = self.transcript.logical_scroll_top();
        (top.item_ix, top.offset_in_item)
    }

    /// How far down the transcript is scrolled, from 0 (top) to 1 (end), or `None` while it all
    /// fits in the viewport.
    pub fn transcript_scroll_fraction(&self) -> Option<f32> {
        let max = self.transcript.max_offset_for_scrollbar().y;
        if max <= px(0.) {
            return None;
        }
        let offset = -self.transcript.scroll_px_offset_for_scrollbar().y;
        Some((offset / max).clamp(0., 1.))
    }

    /// Whether the transcript sticks to its end as new output arrives.
    pub fn transcript_following_tail(&self) -> bool {
        self.transcript.is_following_tail()
    }

    /// Scrolls the transcript to `fraction` of the way down (0 top, 1 end), as dragging its
    /// scrollbar's thumb there would: reaching the end sticks to it again.
    pub fn scroll_transcript_to_fraction(&mut self, fraction: f32, cx: &mut Context<Self>) {
        let max = self.transcript.max_offset_for_scrollbar().y;
        let offset = max * fraction.clamp(0., 1.);
        self.transcript
            .set_offset_from_scrollbar(point(px(0.), -offset));
        cx.notify();
    }

    /// Scrolls the transcript a page down (or up), keeping a little of the last page in view.
    pub fn page_transcript(&mut self, down: bool, cx: &mut Context<Self>) {
        let max = self.transcript.max_offset_for_scrollbar().y;
        let viewport = self.transcript.viewport_bounds().size.height;
        if max <= px(0.) || viewport <= px(0.) {
            return;
        }
        let page = (viewport - px(40.)).max(viewport / 2.);
        // Following the tail, the list reports an offset past its end: start from the end.
        let offset = (-self.transcript.scroll_px_offset_for_scrollbar().y).min(max);
        let target = if down { offset + page } else { offset - page };
        self.scroll_transcript_to_fraction((target / max).clamp(0., 1.), cx);
    }

    pub fn composer_value(&self, cx: &App) -> String {
        self.composer.read(cx).value().to_string()
    }

    /// The labels of the chips in the composer's text (its file mentions).
    pub fn composer_chips(&self, cx: &App) -> Vec<String> {
        self.composer
            .read(cx)
            .tokens()
            .iter()
            .map(|span| span.token().label().to_string())
            .collect()
    }

    /// Focus handle of the composer's text field.
    pub fn composer_focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.focus_handle(cx)
    }

    fn apply_update(&mut self, update: Update, cx: &mut Context<Self>) {
        if let Update::ThreadRemoved(thread) = &update {
            self.diff_comments.forget(thread);
        }
        self.apply_update_inner(update, cx);
        // A thread opened from a search lands on its message once the transcript has loaded.
        self.jump_to_find_target();
        self.step_citation();
        self.refresh_thread_find(cx);
    }

    /// Scrolls the transcript to the message a search hit opened, once it is in the list.
    fn jump_to_find_target(&mut self) {
        self.state.drop_stale_find_target();
        let Some(target) = self.state.find_target().cloned() else {
            self.jumped_to = None;
            return;
        };
        let Some(message) = target.message_id else {
            return;
        };
        let key = (target.thread_id.clone(), message.clone());
        if self.jumped_to.as_ref() == Some(&key)
            || self.list_thread.as_ref() != Some(&target.thread_id)
        {
            return;
        }
        let Some(item) = self
            .state
            .transcript(&target.thread_id)
            .items()
            .iter()
            .position(|item| item.id.as_str() == message)
        else {
            return;
        };
        let Some(ix) = self.reveal_item(item) else {
            return;
        };
        // Not the tail: the list should stay where the match is.
        self.transcript.set_follow_mode(FollowMode::Normal);
        self.transcript.scroll_to_reveal_item(ix);
        self.jumped_to = Some(key);
    }

    fn apply_update_inner(&mut self, update: Update, cx: &mut Context<Self>) {
        if let Update::PaletteFilesSearched { request_id, result } = update {
            self.apply_palette_files(request_id, result);
            return;
        }
        if let Update::Import(event) = update {
            self.apply_import_event(event, cx);
            return;
        }
        let update = match update {
            Update::ConfirmServerAction { action, work } => {
                self.ask_server_action(action, work.as_ref());
                return;
            }
            Update::ServerWork(work) => {
                self.server_work(work);
                return;
            }
            Update::ServerStopCutsOff(work) => {
                self.server_stop_cuts_off(work);
                return;
            }
            Update::ServerStopped(result) => {
                self.quit_now |= self.server_stopped(result);
                return;
            }
            Update::UsageRead {
                environment_id,
                window,
                reading,
            } => {
                self.usage.apply_reading(environment_id, &window, reading);
                return;
            }
            Update::LimitsRead {
                environment_id,
                automatic,
            } => {
                self.usage.limits_read(&environment_id, automatic);
                return;
            }
            other => other,
        };
        let is_snapshot = matches!(update, Update::Snapshot(_));
        if let Update::ProvidersRefreshed(result) = &update {
            self.providers_refreshed(result.as_ref().err().cloned());
        }
        let environments_changed =
            matches!(update, Update::Snapshot(_) | Update::EnvironmentUpserted(_));
        let showed_changes = self.state.right_panel().shows_changes();
        let mut outcome = self.state.apply(update);
        if environments_changed {
            self.usage_follow_environments();
        }
        if outcome.workspace_membership_changed || outcome.editor_preferences_changed {
            self.save_preferences(cx);
        }
        for load in self.state.take_attachment_loads() {
            self.backend.execute(load);
        }
        for command in std::mem::take(&mut outcome.follow_ups) {
            self.backend.execute(command);
        }
        let mut moved = std::mem::take(&mut outcome.selection);
        if is_snapshot {
            moved = moved.then(self.state.open_first_thread(chrono::Utc::now()));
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
        if let Some(url) = outcome.open_url {
            cx.open_url(&url);
        }
        if let Some((action, result)) = outcome.scheduled_action {
            self.finish_scheduled_action(action, result);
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
        self.agents.retain(|id, _| state.thread(id).is_some());
        if self.state.right_panel().shows_changes()
            && (!showed_changes
                || self
                    .state
                    .selected()
                    .is_some_and(|id| outcome.turns_changed.contains(id)))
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
        if moved != SelectionOutcome::default() {
            self.apply_selection_outcome(moved, cx);
        }
        let selected = self.state.selected().cloned();
        self.sync_backend_selection();
        if selected != self.list_thread {
            self.sync_transcript_list();
            return;
        }
        let mut updated = Vec::new();
        for (thread, change) in outcome.transcript_changes {
            if Some(&thread) != selected.as_ref() {
                continue;
            }
            match change {
                TranscriptChange::Reset => {
                    self.sync_transcript_list();
                    return;
                }
                TranscriptChange::Inserted(_) => {}
                TranscriptChange::Updated(ix) => updated.push(ix),
            }
        }
        // A turn that finished folds even when no item changed: always rebuild.
        self.refresh_rows(&updated);
    }

    /// Rebuilds the conversation's rows and tells the list which ones changed. `updated` are the
    /// items that changed in place, whose rows are measured again.
    pub(super) fn refresh_rows(&mut self, updated: &[usize]) {
        let rows = self
            .list_thread
            .as_ref()
            .map(|thread| self.state.timeline_rows(thread))
            .unwrap_or_default();
        let old = std::mem::replace(&mut self.rows, rows);
        let new = &self.rows;
        let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        let room = old.len().min(new.len()) - prefix;
        let suffix = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take(room)
            .take_while(|(a, b)| a == b)
            .count();
        if prefix + suffix != old.len() || old.len() != new.len() {
            self.transcript
                .splice(prefix..old.len() - suffix, new.len() - prefix - suffix);
            // New rows get the estimate too (the list's builder hints only rows without one).
            let _ = self
                .transcript
                .clone()
                .with_uniform_item_height(px(ROW_HEIGHT_HINT));
        }
        for (ix, row) in self.rows.iter().enumerate() {
            if row.item_indices().iter().any(|item| updated.contains(item)) {
                self.transcript.remeasure_items(ix..ix + 1);
            }
        }
    }

    /// The row showing transcript item `item`, opening the folded turn it is hidden in.
    fn reveal_item(&mut self, item: usize) -> Option<usize> {
        let find = |rows: &[crate::model::timeline::TimelineRow]| {
            rows.iter()
                .position(|row| row.item_indices().contains(&item))
        };
        if let Some(ix) = find(&self.rows) {
            return Some(ix);
        }
        let thread = self.list_thread.clone()?;
        let folds: Vec<String> = self
            .rows
            .iter()
            .filter_map(|row| match row {
                crate::model::timeline::TimelineRow::TurnFold {
                    key,
                    expanded: false,
                    ..
                } => Some(key.clone()),
                _ => None,
            })
            .collect();
        for key in folds {
            self.state.toggle_turn_expanded(&thread, &key);
            if find(&self.state.timeline_rows(&thread)).is_some() {
                self.refresh_rows(&[]);
                return find(&self.rows);
            }
            self.state.toggle_turn_expanded(&thread, &key);
        }
        None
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
        let waiting = self.state.child_request_threads();
        if waiting != self.backend_requests {
            self.backend_requests.clone_from(&waiting);
            self.backend.watch_requests(waiting);
        }
    }

    /// Resets the virtualized list to the selected thread's transcript. Rows not yet drawn count
    /// as [`ROW_HEIGHT_HINT`] tall until they are, so the scrollbar can reach every one.
    fn sync_transcript_list(&mut self) {
        self.list_thread = self.state.selected().cloned();
        match &self.list_thread {
            // A thread read again keeps the selection in the responses it still has.
            Some(thread) => {
                let transcript = self.state.transcript(thread);
                self.citations.retain(|item| transcript.get(item).is_some());
            }
            None => self.citations.retain(|_| false),
        }
        self.jumped_to = None;
        self.rows = self
            .list_thread
            .as_ref()
            .map(|id| self.state.timeline_rows(id))
            .unwrap_or_default();
        self.transcript
            .reset_with_uniform_height(self.rows.len(), px(ROW_HEIGHT_HINT));
        self.transcript.set_follow_mode(FollowMode::Tail);
    }

    /// After an optimistic local edit (send, approval response): grow the
    /// list to the transcript and re-measure.
    fn after_local_transcript_edit(&mut self) {
        self.refresh_rows(&[]);
        self.transcript.remeasure();
    }

    fn execute(&self, command: Option<Command>) {
        if let Some(command) = command {
            self.backend.execute(command);
        }
    }

    /// Tells the server about a run that finished on the thread on screen, or an open that waited
    /// for the window: only while the window is the one in front, so a run that ends while the
    /// app is in the background stays *Done*.
    fn flush_visits(&mut self, window: &Window) {
        if window.is_window_active()
            && let Some(command) = self.state.pending_visit(chrono::Utc::now())
        {
            self.backend.execute(command);
        }
    }

    /// Sends what a move of the selection asks for and brings the view to the open thread.
    pub(super) fn follow_selection(
        &mut self,
        outcome: SelectionOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_selection_outcome(outcome, cx);
        self.refill_composer(window, cx);
    }

    /// The only consumer of a [`SelectionOutcome`]. It needs no window, so updates use it too;
    /// [`Self::refill_composer`] does the part that does.
    fn apply_selection_outcome(&mut self, outcome: SelectionOutcome, cx: &mut Context<Self>) {
        for command in outcome.commands {
            self.backend.execute(command);
        }
        self.sync_backend_selection();
        for command in outcome.follow_ups {
            self.backend.execute(command);
        }
        for load in self.state.take_attachment_loads() {
            self.backend.execute(load);
        }
        self.composer_stale |= outcome.composer_retargeted;
        if self.state.selected() != self.list_thread.as_ref() {
            self.queue_expanded = false;
            self.sync_transcript_list();
        }
        self.refresh_file_palette(cx);
        self.jump_to_find_target();
        self.step_citation();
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

    /// Fills the composer's field again if it now belongs to another thread or draft.
    fn refill_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.composer_stale) {
            let draft = self.state.draft().to_string();
            self.set_composer_text(&draft, window, cx);
        }
    }

    pub fn select_thread(&mut self, id: &ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let outcome = self.state.select(id, chrono::Utc::now());
        self.follow_selection(outcome, window, cx);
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
        let outcome = self.state.start_draft(target);
        self.show_new_thread(outcome, window, cx);
    }

    /// Shows whatever new-thread draft or thread the state is on now (after `start_draft`, or an
    /// "add project" that opened an existing project).
    pub(crate) fn show_new_thread(
        &mut self,
        outcome: SelectionOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette = None;
        self.follow_selection(outcome, window, cx);
        self.composer.focus_handle(cx).focus(window, cx);
    }

    /// The thread a draft launched is open: typing goes on there.
    fn draft_launched(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_agent_terminal(window, cx);
        self.focus_main(window, cx);
    }

    /// ⌘⇧S: settles the open thread, or brings it back from Settled.
    pub(super) fn toggle_settled(
        &mut self,
        _: &ToggleSettled,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let command = self.state.toggle_selected_settled();
        self.execute(command);
        cx.notify();
    }

    fn select_next(&mut self, _: &SelectNextThread, window: &mut Window, cx: &mut Context<Self>) {
        let outcome = self.state.select_next(chrono::Utc::now());
        self.follow_selection(outcome, window, cx);
    }

    fn select_previous(
        &mut self,
        _: &SelectPreviousThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let outcome = self.state.select_previous(chrono::Utc::now());
        self.follow_selection(outcome, window, cx);
    }

    fn has_dialog_open(&self) -> bool {
        self.other_dialog_open() || self.image_viewer_open()
    }

    /// Any full-window dialog but the image viewer, which closes when one opens.
    fn other_dialog_open(&self) -> bool {
        self.settings_open
            || self.scheduled.is_some()
            || self.branch_picker.is_some()
            || self.state.draft_worktrees_open()
            || self.add_environment.is_some()
            || self.state.pending_mcp_sign_in().is_some()
            || self.import_wizard.is_some()
            || self.add_project.is_some()
            || self.rename.is_some()
            || self.workspace_name.is_some()
            || self.project_settings.is_some()
            || self.custom_snooze.is_some()
            || self.git_commit.is_some()
            || self.git_confirm.is_some()
            || self.confirm.is_some()
            || self.quit_dialog.is_some()
            || self.state.pending_revert().is_some()
    }

    fn close_overlay(&mut self, _: &CloseOverlay, window: &mut Window, cx: &mut Context<Self>) {
        if self.quit_dialog.is_some() {
            self.cancel_quit(window, cx);
        } else if self.confirm.is_some() {
            self.close_confirm(cx);
        } else if self.state.pending_revert().is_some() {
            self.close_revert(cx);
        } else if self.image_viewer_open() {
            self.close_image_viewer(window, cx);
        } else if self.inline_rename.is_some() {
            self.cancel_inline_rename(window, cx);
        } else if self.custom_snooze.is_some() {
            self.close_custom_snooze(window, cx);
        } else if self.scheduled.is_some() {
            self.escape_scheduled_tasks(window, cx);
        } else if self.project_settings.is_some() {
            self.close_project_settings(window, cx);
        } else if self.rename.is_some() {
            self.close_rename(window, cx);
        } else if self.import_wizard.is_some() {
            self.close_import_wizard(cx);
        } else if self.state.pending_mcp_sign_in().is_some() {
            self.cancel_mcp_sign_in(cx);
        } else if self.add_environment.is_some() {
            self.add_environment = None;
            cx.notify();
        } else if self.add_project.is_some() {
            self.close_add_project(cx);
        } else if self.workspace_name.is_some() {
            self.close_workspace_name(window, cx);
        } else if self.settings_rename.is_some() {
            self.settings_rename = None;
            cx.notify();
        } else if self.settings_open && self.usage.close_model() {
            cx.notify();
        } else if self.settings_open {
            self.close_settings(window, cx);
        } else if self.state.draft_worktrees_open() {
            self.close_worktree_picker(window, cx);
        } else if self.branch_picker.is_some() {
            self.close_branch_picker(window, cx);
        } else if self.palette.is_some() {
            self.close_palette(window, cx);
        } else if !self.escape_diff_comment(window, cx)
            && !self.dismiss_cite(window, cx)
            && !self.escape_comment(window, cx)
        {
            cx.propagate();
        }
    }

    pub(crate) fn submit_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_composer_with(false, window, cx);
    }

    /// Sends the message; `alternate` (⌘/Ctrl held) does the other of queue and steer while the
    /// agent works.
    pub(crate) fn submit_composer_with(
        &mut self,
        alternate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A comment that is too long to send stays open, saying so.
        if !self.finish_comment(cx) {
            return;
        }
        if self.state.take_usage_command() {
            self.refresh_opened_usage_strip();
            self.set_composer_text("", window, cx);
            cx.notify();
            return;
        }
        let command = self.state.submit_composer_with(Utc::now(), alternate);
        // A draft keeps its text until the server has the thread (a refusal leaves it to resend).
        if command.is_some() && !self.state.is_drafting() {
            // Normally empty; after saving an edited queued message, the draft it displaced.
            let draft = self.state.draft().to_string();
            self.set_composer_text(&draft, window, cx);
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
            InputEvent::PressEnter { shift: false, .. } if self.composer_menu_takes_enter() => {
                self.accept_menu_item(None, window, cx)
            }
            InputEvent::PressEnter {
                shift: false,
                secondary,
            } => self.submit_composer_with(*secondary, window, cx),
            InputEvent::Blur => {
                self.state.close_composer_menu();
                cx.notify();
            }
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
        if self.worktree_picker.is_some() && !self.state.draft_worktrees_open() {
            self.close_worktree_picker(window, cx);
        }
        self.sync_image_viewer(window, cx);
        self.sync_citations(window, cx);
        self.sync_agent_terminal(window, cx);
        let tokens = *cx.tokens();
        self.chrome = window_frame::Chrome::of(window, cx);
        let radii = gpui_kit::component::window_corner_radii(window, cx);
        self.corner_radii = radii;
        let sidebar = self
            .render_sidebar(window, cx)
            .rounded_tl(radii.top_left)
            .rounded_bl(radii.bottom_left);
        let can_stop_server = self.server_can_stop();
        let window_controls = self.render_window_controls(&tokens, window, cx);
        let tasks = self
            .state
            .selected()
            .map_or_else(Vec::new, |id| self.state.tasks(id));
        let task_counts = crate::model::TaskCounts::of(&tasks);
        let main = self.render_main(task_counts, window, cx);
        let main = if self.right_panel_shown() {
            main
        } else {
            main.rounded_tr(radii.top_right)
                .rounded_br(radii.bottom_right)
        };

        div()
            .id("workspace")
            .key_context(if self.citations.offers_cite() {
                "Workspace CiteSelection"
            } else {
                "Workspace"
            })
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::focus_cite))
            .on_action(cx.listener(Self::new_thread))
            .on_action(cx.listener(Self::new_thread_in_current_project))
            .on_action(cx.listener(Self::new_thread_without_project))
            .on_action(cx.listener(Self::switch_workspace_shortcut))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::toggle_settled))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::toggle_palette))
            .on_action(cx.listener(Self::open_file_palette))
            .on_action(cx.listener(Self::palette_next))
            .on_action(cx.listener(Self::palette_previous))
            .on_action(cx.listener(Self::open_settings_action))
            .on_action(cx.listener(Self::toggle_usage))
            .on_action(cx.listener(Self::usage_period_shortcut))
            .on_action(cx.listener(Self::toggle_terminal))
            .on_action(cx.listener(Self::toggle_diff))
            .on_action(cx.listener(Self::toggle_files))
            .on_action(cx.listener(Self::open_preferred_editor))
            .on_action(cx.listener(Self::new_terminal))
            .on_action(cx.listener(Self::close_overlay))
            .on_action(cx.listener(Self::close_file_tab_action))
            .on_action(cx.listener(Self::next_file_tab))
            .on_action(cx.listener(Self::previous_file_tab))
            .on_action(cx.listener(Self::find_in_file))
            .on_action(cx.listener(|this, _: &Quit, window, cx| this.quit(window, cx)))
            // Without the listener the menu item is dimmed.
            .when(can_stop_server, |d| {
                d.on_action(cx.listener(|this, _: &QuitAndStopServer, window, cx| {
                    this.quit_and_stop_server(window, cx)
                }))
            })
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
                    this.window_move_pending = false;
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
            .rounded_tl(radii.top_left)
            .rounded_tr(radii.top_right)
            .rounded_bl(radii.bottom_left)
            .rounded_br(radii.bottom_right)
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
            .children(self.render_right_panel(&tasks, task_counts.active, window, cx))
            .children(window_controls)
            .when(self.settings_open, |d| {
                d.child(self.render_settings(window, cx))
            })
            .children(self.render_usage_model(cx))
            .when(self.scheduled.is_some(), |d| {
                d.child(self.render_scheduled_tasks(window, cx))
            })
            .when(self.palette.is_some(), |d| {
                d.child(self.render_palette(window, cx))
            })
            .children(self.render_worktree_picker(cx))
            .when(self.branch_picker.is_some(), |d| {
                d.child(self.render_branch_picker(window, cx))
            })
            .when(self.add_environment.is_some(), |d| {
                d.child(self.render_add_environment(window, cx))
            })
            .when_some(self.state.pending_mcp_sign_in(), |d, prompt| {
                d.child(self.render_mcp_sign_in_dialog(prompt, window, cx))
            })
            .when(self.import_wizard.is_some(), |d| {
                d.child(self.render_import_wizard(window, cx))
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
            .when(self.workspace_name.is_some(), |d| {
                d.child(self.render_workspace_name(cx))
            })
            .when(self.confirm.is_some(), |d| {
                d.child(self.render_confirm(window, cx))
            })
            .when(self.state.pending_revert().is_some(), |d| {
                d.child(self.render_revert(window, cx))
            })
            .when_some(self.state.image_view(), |d, view| {
                d.child(self.render_image_viewer(view, window, cx))
            })
            .when(!self.state.toasts().is_empty(), |d| {
                d.child(self.render_toasts(cx))
            })
            .children(self.render_access_request_prompt(cx))
            .children(
                self.quit_dialog
                    .as_ref()
                    .map(|dialog| self.render_quit_dialog(dialog, cx)),
            )
    }
}

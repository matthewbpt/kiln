//! The view-model: UI-agnostic application state for the desktop shell.
//!
//! A [`Backend`](crate::backend::Backend) streams [`Update`]s in; [`AppState::apply`]
//! folds them into environments → projects → threads and per-thread
//! transcripts. User intents (send, stop, approve, new thread) are methods that
//! update local state optimistically and return the [`Command`] the UI forwards
//! to the backend. Nothing in here touches GPUI, so it is unit-tested directly.

use std::sync::Arc;

pub mod archived;
pub mod attachments;
pub mod background;
pub mod catalog;
pub mod checkpoints;
pub mod child_requests;
pub mod citations;
pub mod composer_context;
pub mod composer_menu;
mod composer_state;
pub mod diff;
pub mod diff_comment;
pub mod discovery;
pub mod draft;
pub mod editor;
pub mod files;
pub mod git_actions;
pub mod image_viewer;
pub mod import;
pub mod issues;
pub mod link_card;
pub mod linked;
pub mod links;
pub mod machines;
pub mod manage;
pub mod markdown_images;
pub mod mcp_sign_in;
pub mod model_picker;
pub mod network;
pub mod notifications;
pub mod palette;
pub mod path_links;
pub mod prefs;
pub mod projects;
pub mod providers;
pub mod pull_request_panel;
pub mod pull_requests;
pub mod question;
pub mod queue;
pub mod scheduled;
pub mod search;
mod selection;
pub mod server;
pub mod settings_nav;
pub mod sidebar;
pub mod snooze;
pub mod subagent_bar;
pub mod task_environments;
mod tasks;
pub mod terminal_threads;
pub mod timeline;
mod transcript;
mod types;
pub mod usage;
pub mod usage_page;
mod workspaces;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use kiln_domain::pull_request_watch::Told;
use selection::{Cause, Destination, OpenDraft};

pub use kiln_protocol::terminal_thread::Surface;

pub use archived::{ArchivedSnapshot, ArchivedView};
pub use attachments::{ComposerAttachment, ComposerAttachments, ComposerTarget, Preview};
pub use catalog::Catalog;
pub use checkpoints::{PendingRevert, RevertPoint, ThreadCheckpoints};
pub use composer_state::{ComposerMenu, MenuAccept, PATH_SEARCH_LIMIT};
pub use discovery::{
    AccessParts, AccessRequests, AvailableMachine, IncomingAccessRequest, OutgoingAccessRequest,
    OutgoingParts, PartOutcome,
};
pub use draft::{
    BranchChoice, BranchPicker, BranchSearch, DraftTarget, GitRef, LaunchTarget, MachineChoice,
    NewThreadChoice, NewThreadDraft, REFS_PAGE_SIZE, RefList, WorkspaceMode, WorkspaceOption,
    WorkspacePlan, WorktreeChoice, WorktreePicker, WorktreeSelection,
};
pub use files::{
    EntryKind, FileBody, FileDoc, FileEntry, FileRef, FileTree, FilesState, IMAGE_MAX_BYTES,
    IconKind, PanelView, RightPanel, RowKind, TabId, TabInfo, TreeRow, ViewMode, WorkspaceRoot,
    image_mime,
};
pub use git_actions::{
    Cta, DefaultBranchCopy, GitAction, GitActionResult, GitFile, GitNotice, GitPullRequest,
    GitStatus, MenuItem, MenuKind, Quick, RunRequest, ThreadGit,
};
pub use image_viewer::{ImageState, ImageView};
pub use issues::{IssueRef, IssueStatus, IssueTone, ThreadIssues};
pub use link_card::{LinkAnswer, LinkCard, LinkCardStatus};
pub use linked::{LinkedHistory, LinkedRead, LinkedThread, RemoteOpening, linked_thread_id};
pub use links::{LinkAccess, LinkStatus, LinkedEnvironment};
pub use machines::{EnvironmentAccess, LinkDirection, Machine, MachinePart, Reverse, TurnOn};
pub use manage::{Confirmation, ConfirmedAction};
pub use mcp_sign_in::{McpSignInCard, McpSignInPhase, McpSignInPrompt};
pub use network::{CreatedPairing, NetworkAccess};
pub use notifications::{Alert, NotificationMode, NotificationSettings};
pub use prefs::{
    Confirmations, Preferences, ProjectWorkspace, SidebarListMode, ThemePreference,
    WorkspacePreferences,
};
pub use projects::AddProject;
pub use pull_requests::{
    BadgeKind, BranchPullRequest, PullRequestBadge, PullRequestRef, PullRequestState,
    ThreadPullRequests,
};
pub use queue::{EditingQueued, FollowUp, QueuedMessage, SendMode, ThreadQueue};
pub use scheduled::{
    EnvironmentTasks, LastRun, ScheduleKind, ScheduledTask, ScheduledTasks, TaskAction, TaskDraft,
    TaskSchedule, TaskWorkspace, ThreadMode, WorkspaceKind,
};
pub use selection::SelectionOutcome;
pub use sidebar::{GroupKey, RowTriage, SidebarGroup, SidebarList, SidebarRow, SidebarShelf};
pub use task_environments::ONCE_NOT_SUPPORTED;
pub use tasks::{
    RemoteTask, Task, TaskCounts, TaskDetail, TaskStatus, TaskTreeInfo, compact_duration,
    detail_preview, display_title, elapsed_label, summarize_tasks,
};
pub use terminal_threads::ProgramStatus;
pub use transcript::{Transcript, TranscriptChange};
pub use types::*;

/// Everything a backend knows at subscribe time.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub environments: Vec<Environment>,
    pub projects: Vec<Project>,
    /// The environments whose project list the backend has received (`InitialProjects`); see
    /// [`AppState::projects_loaded`].
    pub project_lists: Vec<EnvironmentId>,
    pub threads: Vec<ThreadShell>,
    pub transcripts: Vec<(ThreadId, Vec<Arc<TranscriptItem>>)>,
    pub catalogs: Vec<(EnvironmentId, Catalog)>,
    pub checkpoints: Vec<(ThreadId, ThreadCheckpoints)>,
}

/// A change pushed by the backend.
// Updates are sent and applied once; a thread shell is the common one, so boxing it would only
// add an allocation to every upsert.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum Update {
    Snapshot(Snapshot),
    EnvironmentUpserted(Environment),
    EditorConfig {
        environment_id: EnvironmentId,
        config: editor::EditorConfig,
    },
    EditorOpened {
        result: Result<Option<EnvironmentId>, String>,
    },
    /// Drops the environment with everything under it (projects, threads).
    EnvironmentRemoved(EnvironmentId),
    /// The first shell snapshot may arrive after the backend's subscription snapshot.
    InitialProjects {
        environment_id: EnvironmentId,
        projects: Vec<Project>,
    },
    ProjectUpserted(Project),
    ProjectRemoved(ProjectId),
    ThreadUpserted(ThreadShell),
    ThreadRemoved(ThreadId),
    /// Replaces a whole transcript (first load of a thread, or a re-ordering).
    TranscriptLoaded {
        thread_id: ThreadId,
        items: Vec<Arc<TranscriptItem>>,
    },
    ItemUpserted {
        thread_id: ThreadId,
        item: Arc<TranscriptItem>,
    },
    /// The subagents a thread's projection lists (delegated tasks and native subagents), as of
    /// now: replaces what was held for the thread.
    TasksLoaded {
        thread_id: ThreadId,
        tasks: Vec<Task>,
    },
    /// What a child of the open thread is waiting on the user for, whole (none once it is no
    /// longer watched).
    RequestsLoaded {
        thread_id: ThreadId,
        items: Vec<Arc<TranscriptItem>>,
    },
    /// Where a provider-native subagent thread's work stands, from its projection (`None`: not
    /// started yet).
    SubagentRunLoaded {
        thread_id: ThreadId,
        run: Option<subagent_bar::SubagentRun>,
    },
    /// How full a thread's context window is, from its projection (`None`: not measured).
    ContextLoaded {
        thread_id: ThreadId,
        context: Option<usage::ContextWindow>,
    },
    /// The background work a thread's agent left running, from its projection, as of now.
    BackgroundWorkLoaded {
        thread_id: ThreadId,
        tasks: Vec<background::BackgroundTask>,
    },
    /// Where an environment's read of a usage window stands ([`Command::ReadUsage`]).
    UsageRead {
        environment_id: EnvironmentId,
        window: kiln_protocol::usage::UsageSummaryInput,
        reading: kiln_client::usage::Reading,
    },
    /// An environment finished re-reading its limits ([`Command::RefreshLimits`]).
    LimitsRead {
        environment_id: EnvironmentId,
        automatic: bool,
    },
    /// The environment's providers and models (its server config changed).
    ProvidersUpdated {
        environment_id: EnvironmentId,
        catalog: Catalog,
    },
    /// What reading a linked issue (`issues.detail`) found, answering a [`Command::LoadIssue`].
    IssueLoaded {
        /// The issue's identity ([`IssueRef::id`]).
        id: String,
        result: Result<IssueStatus, String>,
    },
    /// What one method of a [`Command::ReadPullRequest`] answered.
    PullRequestRead {
        target: pull_request_panel::PullRequestTarget,
        /// The number the command gave that method.
        request: u64,
        answer: pull_request_panel::PullRequestAnswer,
    },
    /// A thread's checkpoints: the turns that have diffs and where it can be rewound to.
    Checkpoints {
        thread_id: ThreadId,
        checkpoints: ThreadCheckpoints,
    },
    /// The server's answer to a [`Command::LoadDiff`]: the diff text, or why it failed.
    DiffLoaded {
        thread_id: ThreadId,
        scope: diff::DiffScope,
        result: Result<String, String>,
    },
    /// The import wizard's backend work (IMP1).
    Import(import::ImportEvent),
    /// The outcome of a [`Command::AddEnvironment`]: `None` on success.
    AddEnvironmentFinished {
        error: Option<String>,
    },
    AssistantDelta {
        thread_id: ThreadId,
        item_id: ItemId,
        delta: String,
    },
    /// A [`Command::CreateProject`] the server refused (or could not be asked). Success needs no
    /// update of its own: the project arrives as a [`Update::ProjectUpserted`].
    ProjectCreateFailed {
        project_id: ProjectId,
        message: String,
    },
    /// A project or thread command the server refused (or could not be asked): the message to
    /// show. Success needs no update of its own; the change arrives through the shell stream.
    ActionFailed {
        message: String,
    },
    /// The server would not take a message, and why.
    SendRefused {
        thread_id: ThreadId,
        message_id: ItemId,
        /// What it said, to be sent again.
        text: String,
        message: String,
    },
    /// The server's answer to a [`Command::BrowseDirectory`].
    DirectoryBrowsed {
        environment_id: EnvironmentId,
        partial_path: String,
        result: Result<DirectoryListing, String>,
    },
    /// The links this computer's server holds to other environments (`peerLinks.list`).
    LinksLoaded(Vec<LinkedEnvironment>),
    /// This computer's server as Settings shows it: addresses, paired devices.
    NetworkAccessChanged(Box<NetworkAccess>),
    /// This computer's server's `linkedEnvironmentsEnabled` (Settings → Labs), as its config
    /// reports it.
    LinkedEnvironmentsSetting(bool),
    /// This computer's server's usage-limit settings (Settings → Threads), as its config reports.
    LimitRecoverySettings(LimitRecoverySettings),
    /// Whether this computer's server makes worktrees with worktrunk (`worktreeManager` is
    /// `"worktrunk"`, Settings → Threads), as its config reports it.
    WorktrunkSetting(bool),
    /// The local server's text generation model and its available choices.
    TextGenerationSettings(Option<TextGenerationSettings>),
    TextGenerationModelSaveFailed(String),
    /// A [`Command::RefreshProviders`] ended. Every one gets this answer, however it went.
    ProvidersRefreshed(Result<(), String>),
    TitleRegenerationNotice(String),
    /// The answer to a [`Command::CreatePairingLink`].
    PairingLinkCreated(Result<CreatedPairing, String>),
    /// A [`Command::ControlServer`] would cut this work off (`None`: the server did not say), so
    /// it waits for the user's word.
    ConfirmServerAction {
        action: network::ServerAction,
        work: Option<kiln_server::control::Work>,
    },
    /// The answer to [`Command::AskServerWork`]. `None`: the server did not say, or not in time.
    ServerWork(Option<kiln_server::control::Work>),
    /// The server goes on: a [`Command::StopServer`] would cut this work off (`None`: the server did
    /// not say), so the user has to confirm it first.
    ServerStopCutsOff(Option<kiln_server::control::Work>),
    /// The answer to [`Command::StopServer`]: it has stopped, or why it goes on.
    ServerStopped(Result<(), String>),
    /// The machines a [`Command::DiscoverMachines`] found.
    MachinesDiscovered(Vec<AvailableMachine>),
    /// This computer's server's access requests changed.
    AccessRequestsChanged(AccessRequests),
    /// What this app read of an environment with its session there: scopes, links, settings.
    MachineAccess {
        environment_id: EnvironmentId,
        access: EnvironmentAccess,
    },
    /// The outcome of a [`Command::LinkEnvironment`]: `error` is `None` on success, and
    /// `notice` says how linking back went when it was asked for.
    LinkEnvironmentFinished {
        error: Option<String>,
        notice: Option<String>,
    },
    /// A page of local refs or a live branch check for the existing-worktree picker.
    DraftWorktreesRead {
        request_id: uuid::Uuid,
        result: Result<RefList, String>,
    },
    /// A project's git refs (`vcs.listRefs`), answering a [`Command::LoadRefs`].
    RefsLoaded {
        environment_id: EnvironmentId,
        cwd: String,
        /// What was searched for (empty: all refs) and where the page started.
        query: String,
        cursor: u64,
        result: Result<RefList, String>,
    },
    /// A folder's entries (`projects.listEntries`), answering a [`Command::ListDirectory`].
    DirectoryListed {
        environment_id: EnvironmentId,
        cwd: String,
        /// The folder listed, relative to `cwd` (empty: the top level).
        directory: String,
        result: Result<Vec<FileEntry>, String>,
    },
    /// A file's contents (`projects.readFile`), answering a [`Command::ReadFile`].
    FileRead {
        environment_id: EnvironmentId,
        cwd: String,
        path: String,
        result: Result<FileBody, String>,
    },
    /// An environment's scheduled tasks, whole (`scheduledTasks.subscribe` sends the list each
    /// time it changes).
    ScheduledTasksChanged {
        environment_id: EnvironmentId,
        tasks: EnvironmentTasks,
    },
    /// What a [`Command::SaveScheduledTask`] or its siblings came to.
    ScheduledTaskActionDone {
        action: TaskAction,
        result: Result<(), String>,
    },
    /// The server's answer to a [`Command::LoadArchived`].
    ArchivedLoaded {
        environment_id: EnvironmentId,
        result: Result<ArchivedSnapshot, String>,
    },
    /// A thread folder's git status (`vcs.refreshStatus`), answering a
    /// [`Command::LoadGitStatus`].
    GitStatusLoaded {
        thread_id: ThreadId,
        result: Result<GitStatus, String>,
    },
    /// A running git action moved to a new phase, or a commit hook printed a line.
    GitActionProgress {
        thread_id: ThreadId,
        action_id: String,
        label: Option<String>,
        output: Option<String>,
    },
    /// A git action ended: its toast, or why it failed.
    GitActionFinished {
        thread_id: ThreadId,
        action_id: String,
        result: Result<GitActionResult, String>,
    },
    /// The answer to a [`Command::StartMcpSignIn`]: the address to sign in at, or `None` when the
    /// server needs no sign-in any more.
    McpSignInStarted {
        thread_id: ThreadId,
        server: String,
        result: Result<Option<String>, String>,
    },
    /// The answer to a [`Command::CompleteMcpSignIn`].
    McpSignInCompleted {
        thread_id: ThreadId,
        server: String,
        result: Result<(), String>,
    },
    /// A URL to open in the browser, or why there is none ([`Command::OpenHtmlRender`]).
    OpenUrl(Result<String, String>),
    /// An image's bytes (`assets.createUrl` then the signed GET), answering a
    /// [`Command::LoadAttachment`].
    AttachmentLoaded {
        attachment_id: String,
        result: Result<std::sync::Arc<[u8]>, String>,
    },
    /// The answer to a [`Command::SearchEntries`]: the workspace's files and folders matching
    /// what follows `@`.
    EntriesSearched {
        target: ComposerTarget,
        query: String,
        result: Result<Vec<FileEntry>, String>,
    },
    /// The answer to a filename palette search.
    PaletteFilesSearched {
        request_id: u64,
        result: Result<Vec<FileEntry>, String>,
    },
    /// How reading a thread of a linked environment is going (the backend's answer to a
    /// [`Command::OpenLinkedThread`], again at every change).
    LinkedRead {
        thread_id: ThreadId,
        read: LinkedRead,
    },
    /// One environment's answer to a [`Command::SearchThreads`].
    ThreadsSearched {
        query: String,
        environment_id: EnvironmentId,
        result: Result<Vec<search::SearchHit>, String>,
    },
    /// The messages waiting behind a thread's running agent (from its projection).
    QueueLoaded {
        thread_id: ThreadId,
        queue: ThreadQueue,
    },
    /// What pull request watches have told a thread's agent, from its projection.
    WatchTold {
        thread_id: ThreadId,
        told: Told,
    },
    /// A [`Command::LaunchThread`] the server refused (or could not be asked): the thread was
    /// never created.
    LaunchFailed {
        thread_id: ThreadId,
        message: String,
    },
    /// The server created a Terminal thread; `start_error` is why its CLI did not start.
    CliLaunched {
        thread_id: ThreadId,
        start_error: Option<String>,
    },
    /// Answers [`Command::ResumeCli`]; `error` is why the CLI did not start.
    CliResumed {
        thread_id: ThreadId,
        error: Option<String>,
    },
    /// Answers [`Command::LoadSurface`]; `None` when the server could not be asked.
    SurfaceLoaded {
        thread_id: ThreadId,
        surface: Option<Surface>,
    },
    /// An environment's provider instances and their statuses (Settings → Providers).
    ProviderSettings {
        environment_id: EnvironmentId,
        settings: providers::ProviderSettings,
    },
    /// The update RPC returned. The config stream reports the update itself.
    ProviderUpdateFinished {
        target: providers::ProviderUpdateTarget,
        error: Option<String>,
    },
}

/// An intent for the backend, produced by [`AppState`] methods.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    OpenEditor(editor::EditorEffect),
    UpdateModelFavorites {
        environment_id: EnvironmentId,
        patch: serde_json::Value,
    },

    /// The import wizard's reads and writes (IMP1).
    Import(import::ImportRequest),
    SendMessage {
        thread_id: ThreadId,
        /// Client-chosen, like T3's `messageId`, so the echo dedupes.
        message_id: ItemId,
        text: String,
        model: ModelSelection,
        runtime_mode: RuntimeMode,
        /// Uploaded before the message is sent.
        attachments: Vec<kiln_client::attachments::OutgoingAttachment>,
        /// The records the text's `t3-context://` links name, as the message's `context`.
        context: Option<serde_json::Value>,
        /// Start a run, queue behind the running one, or steer it.
        mode: SendMode,
    },
    /// Search a workspace for the files `@` offers (`projects.searchEntries`); answered by
    /// [`Update::EntriesSearched`].
    SearchEntries {
        target: ComposerTarget,
        environment_id: EnvironmentId,
        cwd: String,
        query: String,
    },
    /// Search the current checkout for the filename palette.
    SearchPaletteFiles {
        request_id: u64,
        root: WorkspaceRoot,
        query: String,
    },
    /// Rewrite a queued message (`queued-run.edit`; its attachments are kept).
    EditQueuedRun {
        thread_id: ThreadId,
        run_id: String,
        text: String,
        /// The message's records after the edit; `None` leaves them as they were.
        context: Option<serde_json::Value>,
    },
    /// Drop a queued message (`queued-run.cancel`).
    CancelQueuedRun {
        thread_id: ThreadId,
        run_id: String,
    },
    /// Steer a queued message into the running turn (`queued-message.promote-to-steer`).
    SteerQueuedRun {
        thread_id: ThreadId,
        run_id: String,
    },
    /// Start a queued message now, while nothing runs (`queued-run.start`).
    StartQueuedRun {
        thread_id: ThreadId,
        run_id: String,
    },
    /// Fetch an image a message carries, for its thumbnail; answered by
    /// [`Update::AttachmentLoaded`].
    LoadAttachment {
        thread_id: ThreadId,
        attachment: MessageAttachment,
    },
    Stop {
        thread_id: ThreadId,
    },
    /// Fetch a page `html_render` showed and draw it with headless Chrome at the reply column's
    /// width; answered by [`Update::AttachmentLoaded`] under [`html_render_key`] (a PNG).
    LoadHtmlRender {
        thread_id: ThreadId,
        attachment_id: String,
        title: String,
        appearance: kiln_html::Appearance,
    },
    /// Open a page `html_render` showed in the browser, through a signed asset URL served
    /// sandboxed; answered by [`Update::OpenUrl`].
    OpenHtmlRender {
        thread_id: ThreadId,
        attachment_id: String,
        title: String,
    },
    /// Fetch an image a message names by path (`assets.createUrl` with a `media-file`, then the
    /// GET); answered by [`Update::AttachmentLoaded`] under [`markdown_image_key`].
    LoadMarkdownImage {
        thread_id: ThreadId,
        /// As the message wrote it.
        source: String,
    },
    /// Answers to a pending question, keyed by question id.
    RespondToQuestion {
        thread_id: ThreadId,
        request_id: RequestId,
        answers: Vec<(String, question::Answer)>,
    },
    DismissQuestion {
        thread_id: ThreadId,
        request_id: RequestId,
    },
    /// Answers a `request_secret` card (`secrets.answerRequest`). The values go to the server
    /// only; nothing keeps them.
    AnswerSecret {
        thread_id: ThreadId,
        turn_item_id: String,
        answer: SecretAnswer,
    },
    /// Answers a `t3_environment_link` card (`peerLinks.answerRequest`). A pairing code goes to
    /// the server only; nothing keeps it.
    AnswerLinkRequest {
        thread_id: ThreadId,
        turn_item_id: String,
        answer: LinkAnswer,
    },
    /// Asks the agent's session to start signing in to an MCP server
    /// (`provider.mcpSignIn.start`); answered by [`Update::McpSignInStarted`].
    StartMcpSignIn {
        thread_id: ThreadId,
        server: String,
    },
    /// Finishes the sign-in with the address the browser ended on
    /// (`provider.mcpSignIn.complete`); answered by [`Update::McpSignInCompleted`].
    CompleteMcpSignIn {
        thread_id: ThreadId,
        server: String,
        callback_url: String,
    },
    ArchiveThread {
        thread_id: ThreadId,
    },
    UnarchiveThread {
        thread_id: ThreadId,
    },
    /// `thread.visit`: the user opened the thread (or a run finished while they were on it), so
    /// what finished before `visited_at` is read (clears the *Done* tag).
    VisitThread {
        thread_id: ThreadId,
        visited_at: DateTime<Utc>,
        /// The user opened the thread, as opposed to new activity on an open one.
        opened: bool,
        /// The palette query the thread was picked from (`thread.visit`'s `searchQuery`).
        search_query: Option<String>,
    },
    /// Search every message of the listed environments (`orchestration.searchThreads`); answered
    /// by one [`Update::ThreadsSearched`] each.
    SearchThreads {
        query: String,
        environment_ids: Vec<EnvironmentId>,
    },
    /// `thread.settle` / `thread.unsettle`.
    SetThreadSettled {
        thread_id: ThreadId,
        settled: bool,
    },
    /// Permanently delete a thread and its history (`thread.delete`).
    DeleteThread {
        thread_id: ThreadId,
    },
    /// `thread.pin` / `thread.unpin`.
    SetThreadPinned {
        thread_id: ThreadId,
        pinned: bool,
    },
    /// `thread.snooze`: hide the thread until `until`.
    SnoozeThread {
        thread_id: ThreadId,
        until: DateTime<Utc>,
    },
    /// `thread.unsnooze`: wake the thread now.
    WakeThread {
        thread_id: ThreadId,
    },
    /// `thread.mark-unread`: the thread's last run reads as unseen again.
    MarkThreadUnread {
        thread_id: ThreadId,
    },
    /// `thread.metadata.update` with `regenerateTitle`: the server writes a new title.
    RegenerateThreadTitle {
        thread_id: ThreadId,
    },
    /// `thread.auto-settle.set`: let the thread settle on its own, or never.
    SetThreadAutoSettle {
        thread_id: ThreadId,
        enabled: bool,
    },
    /// `scheduledTasks.upsert`: create or edit a task; `input` is the whole input. Answered by
    /// [`Update::ScheduledTaskActionDone`].
    SaveScheduledTask {
        environment_id: EnvironmentId,
        /// Comes back in [`TaskAction::Save`], so an answer finds the form that asked.
        request: u64,
        input: serde_json::Value,
    },
    /// `scheduledTasks.setEnabled`: pause or resume.
    SetScheduledTaskEnabled {
        environment_id: EnvironmentId,
        id: String,
        enabled: bool,
    },
    /// `scheduledTasks.runNow`.
    RunScheduledTask {
        environment_id: EnvironmentId,
        id: String,
    },
    /// `scheduledTasks.delete`.
    DeleteScheduledTask {
        environment_id: EnvironmentId,
        id: String,
    },
    /// Read a linked issue's state (`issues.detail`); answered by [`Update::IssueLoaded`].
    LoadIssue {
        environment_id: EnvironmentId,
        link: IssueRef,
    },
    /// Read a pull request (`pullRequests.detail`, `.checks`, `.activity`), each method under the
    /// request number beside it and answered by its own [`Update::PullRequestRead`].
    /// `invalidate` first drops what the server has cached of it (`pullRequests.invalidate`).
    ReadPullRequest {
        target: pull_request_panel::PullRequestTarget,
        reads: Vec<(pull_request_panel::PullRequestMethod, u64)>,
        invalidate: bool,
    },
    /// `thread.issue.unlink`: stop showing this issue beside the thread. The issue is untouched.
    UnlinkIssue {
        thread_id: ThreadId,
        link: IssueRef,
    },
    /// `thread.pull-request.unlink`: stop tracking this pull request (by its URL) on the thread.
    UnlinkPullRequest {
        thread_id: ThreadId,
        url: String,
    },
    /// `thread.pull-request.watch`: start or stop waking the agent when this pull request (by
    /// its URL) changes.
    SetPullRequestWatching {
        thread_id: ThreadId,
        url: String,
        watching: bool,
    },
    RenameThread {
        thread_id: ThreadId,
        title: String,
    },
    /// `project.update` with a new title.
    RenameProject {
        project_id: ProjectId,
        title: String,
    },
    /// `project.update` archiving (or bringing back) a project; threads and files are kept.
    SetProjectArchived {
        project_id: ProjectId,
        archived: bool,
    },
    /// `project.delete` with `force`: the project's threads go with it. Files on disk stay.
    DeleteProject {
        project_id: ProjectId,
    },
    /// `project.update` pinning (or unpinning) a project.
    SetProjectPinned {
        project_id: ProjectId,
        pinned: bool,
    },
    /// `project.update` of one project setting.
    UpdateProject {
        project_id: ProjectId,
        change: ProjectChange,
    },
    /// Read a thread of a linked environment through `via`, the environment that holds the
    /// link (`peerLinks.subscribeThread`). `id` is the stand-in thread the read is held under;
    /// answered by [`Update::LinkedRead`] and the stand-in's transcript. Asking again for a
    /// read the backend has is harmless.
    OpenLinkedThread {
        id: ThreadId,
        via: EnvironmentId,
        environment_id: String,
        thread_id: ThreadId,
    },
    /// Ask a linked thread's environment again now (the read failed, or waits to try again).
    RetryLinkedThread {
        id: ThreadId,
    },
    /// Load the turns before the ones a linked thread shows (`peerLinks.threadHistoryPage`).
    LoadEarlierLinked {
        id: ThreadId,
    },
    /// Read the archived threads of an environment (`orchestration.getArchivedShellSnapshot`);
    /// answered by [`Update::ArchivedLoaded`].
    LoadArchived {
        environment_id: EnvironmentId,
    },
    /// Rename an environment locally (the server's own name is untouched).
    RenameEnvironment {
        environment_id: EnvironmentId,
        label: String,
    },
    /// Retry connecting now.
    ReconnectEnvironment {
        environment_id: EnvironmentId,
    },
    /// Fetch a diff; answered by [`Update::DiffLoaded`].
    LoadDiff {
        thread_id: ThreadId,
        scope: diff::DiffScope,
        request: diff::DiffRequest,
    },
    RespondToApproval {
        thread_id: ThreadId,
        request_id: RequestId,
        decision: ApprovalDecision,
    },
    /// `checkpoint.rollback`: rewind the thread to a checkpoint, restoring its files too when
    /// asked. The later runs leave the transcript once the server has rewound.
    RevertToTurn {
        thread_id: ThreadId,
        checkpoint_id: String,
        scope_id: String,
        restore_files: bool,
    },
    /// The first send of a new-thread draft (`orchestration.launchThread`): creates the thread
    /// in the chosen workspace with its first message. A new worktree is prepared by the server.
    LaunchThread {
        /// Client-chosen, like T3's `threadId`.
        thread_id: ThreadId,
        /// Client-chosen, so the server's echo of the message dedupes.
        message_id: ItemId,
        environment_id: EnvironmentId,
        target: LaunchTarget,
        text: String,
        model: ModelSelection,
        runtime_mode: RuntimeMode,
        workspace: WorkspacePlan,
        attachments: Vec<kiln_client::attachments::OutgoingAttachment>,
        /// Terminal: the thread runs in the provider's own CLI, which is given `text` (it may
        /// be empty) and no attachments.
        surface: Surface,
    },
    /// Read whether a thread is a Terminal thread; answered by [`Update::SurfaceLoaded`].
    LoadSurface {
        thread_id: ThreadId,
    },
    /// Start a Terminal thread's CLI again; answered by [`Update::CliResumed`].
    ResumeCli {
        thread_id: ThreadId,
    },
    /// Read a thread folder's git status (`vcs.refreshStatus`); answered by
    /// [`Update::GitStatusLoaded`].
    LoadGitStatus {
        thread_id: ThreadId,
        environment_id: EnvironmentId,
        cwd: String,
    },
    /// Commit, push and/or open a pull request (`git.runStackedAction`); progress and the end
    /// come back as [`Update::GitActionProgress`] and [`Update::GitActionFinished`].
    RunGitAction {
        thread_id: ThreadId,
        environment_id: EnvironmentId,
        cwd: String,
        project_id: ProjectId,
        /// Client-chosen, to match progress to the action.
        action_id: String,
        action: GitAction,
        commit_message: Option<String>,
        /// Check out a new branch named from the commit first.
        feature_branch: bool,
        /// Only these files (`None`: all changes).
        file_paths: Option<Vec<String>>,
    },
    /// Fast-forward the branch (`vcs.pull`); ends as an [`Update::GitActionFinished`].
    PullGitBranch {
        thread_id: ThreadId,
        environment_id: EnvironmentId,
        cwd: String,
        action_id: String,
    },
    /// `thread.metadata.update` with a new branch: the thread follows the branch an action made.
    SetThreadBranch {
        thread_id: ThreadId,
        branch: String,
        /// The branch the thread has now, so a thread that moved meanwhile is left alone.
        expected: Option<String>,
    },
    /// Read one local-ref page, or confirm a branch in its listed worktree.
    ReadDraftWorktrees {
        request_id: uuid::Uuid,
        environment_id: EnvironmentId,
        cwd: String,
        cursor: u64,
        branch: Option<String>,
    },
    /// List a project's git refs (`vcs.listRefs`); answered by [`Update::RefsLoaded`].
    LoadRefs {
        environment_id: EnvironmentId,
        cwd: String,
        /// Only refs matching this (empty: all of them).
        query: String,
        /// Where the page starts (`0` for the first).
        cursor: u64,
    },
    /// List one folder of a workspace (`projects.listEntries`); answered by
    /// [`Update::DirectoryListed`].
    ListDirectory {
        environment_id: EnvironmentId,
        cwd: String,
        /// Relative to `cwd`; empty for the top level.
        directory: String,
    },
    /// Read a workspace file (`projects.readFile`); answered by [`Update::FileRead`].
    ReadFile {
        environment_id: EnvironmentId,
        cwd: String,
        path: String,
    },
    /// Fetch an image of a thread's workspace through a signed asset URL (`assets.createUrl`
    /// with a `workspace-file`, then the GET), as T3's file viewer does; answered by
    /// [`Update::FileRead`] like [`Command::ReadFile`].
    ReadImage {
        environment_id: EnvironmentId,
        /// The folder the thread's files are in, which names the tab the answer is for.
        cwd: String,
        thread_id: ThreadId,
        /// Relative to the thread's folder.
        path: String,
    },
    /// Register a folder on an environment's machine as a project (`projects.mutate`
    /// `project.create`). The project shows up as an [`Update::ProjectUpserted`].
    CreateProject {
        environment_id: EnvironmentId,
        /// Client-chosen, like T3's `newProjectId()`.
        project_id: ProjectId,
        title: String,
        workspace_root: String,
    },
    /// List the folders matching `partial_path` on an environment's machine
    /// (`filesystem.browse`); answered by [`Update::DirectoryBrowsed`].
    BrowseDirectory {
        environment_id: EnvironmentId,
        partial_path: String,
    },
    /// Pair with a server: `target` is a pairing link, or a host when `code` is given.
    AddEnvironment {
        target: String,
        code: Option<String>,
    },
    RemoveEnvironment {
        environment_id: EnvironmentId,
    },
    /// Start, stop or restart this computer's server. Unless `confirmed`, one that would cut work
    /// off is answered with [`Update::ConfirmServerAction`] instead.
    ControlServer {
        action: network::ServerAction,
        confirmed: bool,
    },
    /// Restart this computer's server once that cuts nothing off, or (`false`) no longer wait for
    /// that.
    RestartServerWhenIdle(bool),
    /// Find out what stopping this computer's server would cut off (answered by
    /// [`Update::ServerWork`], within seconds).
    AskServerWork,
    /// Stop this computer's server, which runs as a process of its own that an app started
    /// (answered by [`Update::ServerStopped`]). Without `confirmed`, a stop that would cut work off
    /// is answered with [`Update::ServerStopCutsOff`] instead.
    StopServer {
        confirmed: bool,
    },
    /// Look at the network addresses again (answered by [`Update::NetworkAccessChanged`]).
    RefreshNetworkAccess,
    /// Let devices on the network connect to this computer's server (or only this computer).
    /// Restarts the server; failures come back as [`Update::ActionFailed`].
    SetRemoteAccess {
        enabled: bool,
    },
    /// Put this computer's server on the tailnet as its own device (built-in Tailscale), or take
    /// it off, without a restart. Failures come back as [`Update::ActionFailed`].
    SetBuiltInTailscale {
        enabled: bool,
    },
    /// Name the tailnet device (empty: `kiln-<this machine>`). A device that is on rejoins under
    /// the new name. Failures come back as [`Update::ActionFailed`].
    SetTailscaleHostname {
        name: String,
    },
    /// Turn Linked environments on or off on this computer's server (`server.updateSettings`).
    /// Its config confirms with [`Update::LinkedEnvironmentsSetting`]; a failure comes back as
    /// [`Update::ActionFailed`] and the setting it still holds.
    SetLinkedEnvironments {
        enabled: bool,
    },
    /// Turn one usage-limit setting on or off on this computer's server
    /// (`server.updateSettings`); confirmed by [`Update::LimitRecoverySettings`].
    SetLimitRecoverySetting {
        setting: LimitRecoverySetting,
        enabled: bool,
    },
    /// Have this computer's server make and remove worktrees with worktrunk, or with git
    /// (`server.updateSettings` `worktreeManager`); confirmed by [`Update::WorktrunkSetting`].
    SetWorktrunk {
        enabled: bool,
    },
    SetTextGenerationModel {
        selection: ModelSelection,
    },
    /// Make a one-time pairing link for `base_url` (one of the server's addresses); answered by
    /// [`Update::PairingLinkCreated`].
    CreatePairingLink {
        base_url: String,
    },
    /// End a paired device's session.
    RevokeDevice {
        session_id: String,
    },
    /// Cancel a pairing code that has not been used.
    RevokePairingLink {
        id: String,
    },
    /// End every paired device's session but this app's own.
    RevokeOtherDevices,
    /// Ask the server for its links; answered by [`Update::LinksLoaded`].
    RefreshLinks,
    /// Read again what this app knows of each saved environment: its links and this app's
    /// scopes there. Answered by [`Update::MachineAccess`].
    RefreshMachines,
    /// Link another environment to this computer's server: `target` is a link URL (with the
    /// code in it), or a host when `code` is given. Answered by
    /// [`Update::LinkEnvironmentFinished`].
    LinkEnvironment {
        target: String,
        code: Option<String>,
        access: LinkAccess,
        /// Kiln-only: once linked, ask that machine to link back to this one at this access
        /// (`kiln.peerLinks.linkBack`).
        link_back: Option<LinkAccess>,
    },
    /// Forget a link (and end its session there).
    UnlinkEnvironment {
        linked_environment_id: String,
    },
    /// Look for machines nearby; answered by [`Update::MachinesDiscovered`].
    DiscoverMachines,
    /// Ask a Kiln machine for access (Kiln-only access request): any of showing it in this
    /// app, a link to it, and its link back.
    RequestAccess {
        url: String,
        environment_id: String,
        parts: AccessParts,
    },
    /// Answer an access request another machine sent this one, granting `parts` (each at most
    /// what was asked).
    AnswerAccessRequest {
        request_id: String,
        approve: bool,
        parts: AccessParts,
    },
    /// Link this computer and a saved environment directly, with this app's sessions on both:
    /// mint a one-use link code on the machine linked to, and `peerLinks.link` on the other.
    LinkMachine {
        environment_id: String,
        direction: LinkDirection,
        access: LinkAccess,
    },
    /// Forget a saved environment's link to this computer (`peerLinks.unlink` there).
    UnlinkMachine {
        environment_id: String,
    },
    /// "Allow access requests" on this computer's server.
    SetAccessRequestsEnabled(bool),
    /// Settings → Providers: `server.updateSettings` with this `providerInstanceMutation` on
    /// this computer's server; its config confirms (a failure is an [`Update::ActionFailed`]).
    MutateProviderInstance {
        mutation: serde_json::Value,
    },
    /// Settings → Providers' refresh (`server.refreshProviders` on this computer's server).
    RefreshProviders,
    UpdateProvider(providers::ProviderUpdateTarget),
    UpdateAllProviders(Vec<providers::ProviderUpdateTarget>),
    /// Re-read the allowance of the provider instance a thread runs on (`server.refreshProviders`
    /// with `limitsOnly` on the thread's environment). The answer arrives as `providerStatuses`.
    RefreshUsageLimits {
        thread_id: ThreadId,
        instance_id: String,
    },
    /// Read the skills a provider offers in a folder (`server.refreshProviders` with `cwd`), for
    /// the composer's popup. The answer arrives as `providerStatuses`.
    RefreshWorkspaceSkills {
        environment_id: EnvironmentId,
        instance_id: String,
        cwd: String,
    },
    /// Settings → Usage: read `window` from each environment. `refresh` asks for new prices and
    /// a fresh scan. Answered by [`Update::UsageRead`].
    ReadUsage {
        environment_ids: Vec<EnvironmentId>,
        window: kiln_protocol::usage::UsageSummaryInput,
        refresh: bool,
    },
    /// Settings → Usage → Limits: re-read every provider's allowance on each environment.
    /// `automatic` reads are rate limited. Answered by [`Update::LimitsRead`].
    RefreshLimits {
        environment_ids: Vec<EnvironmentId>,
        automatic: bool,
    },
}

/// One edit of a project's settings.
#[derive(Clone, Debug, PartialEq)]
pub enum ProjectChange {
    DefaultModel(Option<ModelSelection>),
    DefaultThreadEnvMode(Option<DefaultWorkspace>),
    AutoPull(bool),
    /// The whole list of scripts.
    Scripts(Vec<ProjectScript>),
}

/// What [`AppState::apply`] changed that a view may need to react to.
#[derive(Debug, Default)]
pub struct ApplyOutcome {
    pub editor_preferences_changed: bool,
    /// A URL the browser should open ([`Update::OpenUrl`]).
    pub open_url: Option<String>,
    pub transcript_changes: Vec<(ThreadId, TranscriptChange)>,
    /// Set by [`Update::AddEnvironmentFinished`]: `Err` carries the message to show.
    pub add_environment: Option<Result<(), String>>,
    /// Set by [`Update::LinkEnvironmentFinished`]: `Err` carries the message to show, `Ok` a
    /// notice about linking back.
    pub link_environment: Option<Result<Option<String>, String>>,
    /// Threads whose turn count changed (an open diff should refresh).
    pub turns_changed: Vec<ThreadId>,
    /// The project a [`Command::CreateProject`] made has arrived: open it.
    pub added_project: Option<ProjectId>,
    /// Project workspace assignments changed and should be saved.
    pub workspace_membership_changed: bool,
    /// Set by [`Update::ProjectCreateFailed`]: the message to show.
    pub add_project_error: Option<String>,
    /// Set by [`Update::ActionFailed`]: the message to show.
    pub action_error: Option<String>,
    /// Set by [`Update::DirectoryBrowsed`]: what was asked, and what came back.
    pub directory_listing: Option<(EnvironmentId, String, Result<DirectoryListing, String>)>,
    /// The thread a new-thread draft launched has arrived and is now the open thread.
    pub launched: Option<ThreadId>,
    /// Threads whose git status is out of date (an action just ran): read it again.
    pub git_refresh: Vec<ThreadId>,
    /// A git action checked out a new branch for this thread.
    pub git_branch_created: Option<(ThreadId, String)>,
    /// A scheduled-task request finished: the page closes its form or shows the failure.
    pub scheduled_action: Option<(TaskAction, Result<(), String>)>,
    /// Commands the update calls for (reading again what it changed).
    pub follow_ups: Vec<Command>,
    /// The update moved the selection. `#[must_use]` does not reach a field: the view must
    /// pass this on itself.
    pub selection: SelectionOutcome,
}

/// Where a terminal for a thread can run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalTarget {
    /// On this machine, in `cwd`.
    Local { cwd: String },
    /// On the thread's remote environment's server, over the terminal RPCs.
    Remote {
        environment_id: EnvironmentId,
        cwd: String,
    },
    /// The thread is unknown.
    Unsupported,
}

/// The composer's primary button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    Send { enabled: bool },
    Stop,
}

#[derive(Default)]
pub struct AppState {
    pub(crate) editor: editor::EditorState,
    thread_search: search::ThreadSearch,
    /// The message a search hit opened, until the user dismisses it.
    find_target: Option<search::FindTarget>,
    /// The quoted response being opened (see `citations`), and why the last could not be shown.
    citation_jump: Option<citations::CitationJump>,
    citation_notice: Option<citations::CitationNotice>,
    environments: Vec<Environment>,
    projects: Vec<Project>,
    threads: HashMap<ThreadId, ThreadShell>,
    transcripts: HashMap<ThreadId, Transcript>,
    /// How far each MCP server's sign-in has got, per thread.
    mcp_sign_ins: HashMap<(ThreadId, String), McpSignInPhase>,
    /// The subagent rows each thread's projection lists (see [`tasks`]).
    tasks: HashMap<ThreadId, Vec<Task>>,
    /// Removed child shells may still be referenced by a live parent's projection.
    removed_task_threads: HashMap<ThreadId, Option<EnvironmentId>>,
    /// Threads of linked environments read through another (see [`linked`]).
    linked: linked::LinkedThreads,
    /// The task each thread's Tasks view has open in its detail pane.
    task_details: HashMap<ThreadId, String>,
    /// Where each provider-native subagent thread's work stands (see [`subagent_bar`]).
    subagent_runs: HashMap<ThreadId, subagent_bar::SubagentRun>,
    child_requests: HashMap<ThreadId, Vec<Arc<TranscriptItem>>>,
    /// Each thread's context-window fill, from its projection (see [`usage`]).
    contexts: HashMap<ThreadId, usage::ContextWindow>,
    /// The background work each thread's agent left running (see [`background`]).
    background: HashMap<ThreadId, Vec<background::BackgroundTask>>,
    /// The thread whose background work shows its Details.
    background_details: Option<ThreadId>,
    /// The thread whose limits strip is open above the composer (`/usage-limits`).
    usage_strip: Option<ThreadId>,
    selection: selection::Selection,
    /// Groups of the thread list the user closed.
    collapsed: HashSet<GroupKey>,
    show_archived: bool,
    list_mode: SidebarListMode,
    workspace_preferences: WorkspacePreferences,
    /// The Working and Settled shelves, closed unless the user opens them.
    working_expanded: bool,
    snoozed_expanded: bool,
    settled_expanded: bool,
    /// Threads that just stopped working and are held in Working for a moment.
    working_holds: HashMap<ThreadId, sidebar::WorkingHold>,
    /// Which thread actions ask first.
    confirmations: Confirmations,
    /// Which alerts are watched for and how they are shown (see [`notifications`]).
    notification_settings: notifications::NotificationSettings,
    watcher: notifications::Watcher,
    toasts: notifications::Toasts,
    /// The thread whose opening the server has been told about.
    visit_opened: Option<ThreadId>,
    expanded_items: HashSet<ItemId>,
    /// The finished turns the user opened, per thread, for the session (T3's `expandedRunIds`).
    expanded_turns: HashMap<ThreadId, HashSet<String>>,
    /// The tool groups the user opened, by their first call.
    expanded_groups: HashSet<ItemId>,
    drafts: HashMap<ThreadId, String>,
    /// The files waiting in each thread's composer.
    composer_attachments: HashMap<ThreadId, ComposerAttachments>,
    /// The terminal output and diff comments in each thread's draft (see `composer_context`).
    draft_quotes: HashMap<ThreadId, composer_context::DraftQuotes>,
    /// What Enter does while the agent runs.
    follow_up: FollowUp,
    /// The messages waiting behind each thread's running agent.
    queues: HashMap<ThreadId, ThreadQueue>,
    /// The queued message each thread's composer is editing.
    editing_queued: HashMap<ThreadId, EditingQueued>,
    /// The open `@` / `/` suggestion popup.
    menu: Option<ComposerMenu>,
    /// The composer's text field must be set to this draft (a queued edit ended on its own).
    composer_reset: Option<String>,
    /// Why each thread's last message was refused.
    send_refusals: HashMap<ThreadId, String>,
    /// Thumbnails of the images messages carry, by attachment id.
    previews: HashMap<String, Preview>,
    /// The image open in the viewer (IMG1).
    image_viewer: Option<image_viewer::OpenImage>,
    /// What each linked issue looked like when last read.
    issue_states: issues::IssueStates,
    /// The right panel's Pull request tab.
    pull_request_panel: pull_request_panel::PullRequestPanel,
    /// Fetches the model wants made; the view hands them to the backend.
    pending_loads: Vec<Command>,
    composer_overrides: HashMap<ThreadId, (ModelSelection, RuntimeMode)>,
    /// Threads with a send in flight that the backend hasn't reported on yet.
    pending_send: HashSet<ThreadId>,
    /// Draft typed with no thread selected.
    orphan_draft: String,
    empty_transcript: Transcript,
    catalogs: HashMap<EnvironmentId, Catalog>,
    diffs: diff::DiffPanelState,
    /// Where each thread can be rewound to, and which turns have diffs.
    checkpoints: HashMap<ThreadId, ThreadCheckpoints>,
    /// The "Edit from here?" question being asked.
    pending_revert: Option<PendingRevert>,
    /// The sidebar's file tree and each thread's open file tabs.
    files: FilesState,
    question_drafts: HashMap<RequestId, HashMap<String, question::DraftAnswer>>,
    /// The last model picked in each project: what its next new thread starts with.
    last_model: HashMap<ProjectId, ModelSelection>,
    /// The user's default model (settings), used when a project has no last pick.
    default_model: Option<ModelSelection>,
    /// The machines this computer's server is linked to, in the order it lists them.
    linked_environments: Vec<LinkedEnvironment>,
    network: Option<NetworkAccess>,
    /// The local server's `linkedEnvironmentsEnabled`; `None` until it reports.
    linked_environments_enabled: Option<bool>,
    /// Machines found nearby (Kiln-only discovery), and whether a search is running.
    available_machines: Vec<AvailableMachine>,
    discovering: bool,
    /// This computer's server's access requests (Kiln-only).
    access_requests: AccessRequests,
    /// What this app read of each environment with its session there (see [`machines`]).
    environment_access: HashMap<String, EnvironmentAccess>,
    /// Where this app's session was last seen to lack `orchestration:operate`. A later read of
    /// its scopes that fails does not change that.
    tasks_denied: HashSet<EnvironmentId>,
    /// The local server's usage-limit settings; `None` until it reports.
    limit_recovery_settings: Option<LimitRecoverySettings>,
    /// Whether the local server makes worktrees with worktrunk; `None` until it reports.
    worktrunk_enabled: Option<bool>,
    pub text_generation: Option<TextGenerationSettings>,
    pub text_generation_error: Option<String>,
    scheduled: ScheduledTasks,
    created_pairing: Option<Result<CreatedPairing, String>>,
    /// Threads the user confirmed deleting, until the server reports them gone.
    deleting: HashSet<ThreadId>,
    /// A project we asked the server to create and will open once it shows up.
    pending_project: Option<ProjectId>,
    /// Workspaces captured at creation, independent of which project the dialog will open.
    pending_project_workspaces:
        HashMap<(EnvironmentId, ProjectId), projects::PendingProjectWorkspace>,
    /// Environments whose project list has been received; see [`AppState::projects_loaded`].
    received_project_lists: HashSet<EnvironmentId>,
    /// Project ids observed during this app session, including projects subsequently removed.
    seen_projects: HashSet<(EnvironmentId, ProjectId)>,
    /// The new-thread page, while it is up (no thread is selected then).
    new_draft: Option<NewThreadDraft>,
    /// What each environment's archived threads look like (the archived browser).
    archived: HashMap<EnvironmentId, ArchivedView>,
    /// Unsent drafts set aside while the user looks elsewhere, by repository (or project).
    stashed_drafts: HashMap<String, NewThreadDraft>,
    /// The workspace last picked for each repository (or project): where its next draft starts.
    last_workspace: HashMap<String, WorkspaceMode>,
    /// The base branch last picked for each repository (or project).
    last_base_branch: HashMap<String, String>,
    /// Each thread folder's git status and the action running in it.
    git: HashMap<ThreadId, ThreadGit>,
    /// Settings → Providers: the last provider snapshot from each environment.
    provider_settings: HashMap<EnvironmentId, providers::ProviderSettings>,
    /// The provider updates asked for this session (see [`providers`]). They outlive snapshots and
    /// their environment's connection, so a late result still finds its request.
    provider_updates: HashMap<providers::ProviderUpdateTarget, providers::RequestedUpdate>,
    /// Which threads run in their provider's own CLI (see [`terminal_threads`]).
    terminal_threads: terminal_threads::TerminalThreads,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextGenerationSettings {
    pub selection: ModelSelection,
    pub catalog: Catalog,
    pub environment: EnvironmentId,
}

pub fn default_text_generation_model() -> ModelSelection {
    let settings = kiln_protocol::server_config::default_server_settings();
    let selection = serde_json::from_value(
        settings[kiln_server::settings_store::TEXT_GENERATION_MODEL].clone(),
    )
    .expect("bundled text generation selection");
    crate::client::map::model_selection(&selection)
}

fn fallback_catalog() -> &'static Catalog {
    static FALLBACK: std::sync::OnceLock<Catalog> = std::sync::OnceLock::new();
    FALLBACK.get_or_init(Catalog::fallback)
}

impl AppState {
    // ---- backend updates ----------------------------------------------------

    pub fn apply(&mut self, update: Update) -> ApplyOutcome {
        let mut out = self.apply_changes(update);
        let left = self.leave_removed_thread();
        out.selection = std::mem::take(&mut out.selection).then(left);
        out
    }

    fn apply_changes(&mut self, update: Update) -> ApplyOutcome {
        let mut out = ApplyOutcome::default();
        match update {
            Update::Snapshot(snapshot) => {
                out.workspace_membership_changed =
                    self.refresh_snapshot_project_workspaces(&snapshot.projects);
                self.received_project_lists = snapshot.project_lists.into_iter().collect();
                self.environments = snapshot.environments;
                self.projects = snapshot.projects;
                // The reads of linked threads are this client's own, not the backend's.
                let stand_ins: Vec<ThreadShell> = self
                    .linked
                    .ids()
                    .filter_map(|id| self.threads.get(id).cloned())
                    .collect();
                self.threads = snapshot
                    .threads
                    .into_iter()
                    .chain(stand_ins)
                    .map(|t| (t.id.clone(), t))
                    .collect();
                for (id, items) in &snapshot.transcripts {
                    for item in items {
                        self.want_previews(id, &item.kind);
                    }
                }
                self.transcripts = snapshot
                    .transcripts
                    .into_iter()
                    .map(|(id, items)| (id, Transcript::new(items)))
                    .collect();
                self.catalogs = snapshot.catalogs.into_iter().collect();
                self.checkpoints = snapshot.checkpoints.into_iter().collect();
                let threads = &self.threads;
                self.tasks.retain(|id, _| threads.contains_key(id));
                self.removed_task_threads
                    .retain(|id, _| !threads.contains_key(id));
                self.pending_send.clear();
                self.drop_orphaned_draft();
                out.added_project = self.take_pending_project_if_present();
                for id in self.threads.keys() {
                    out.transcript_changes
                        .push((id.clone(), TranscriptChange::Reset));
                }
                let with_issues: Vec<ThreadId> = self
                    .threads
                    .values()
                    .filter(|t| !t.issues.is_empty())
                    .map(|t| t.id.clone())
                    .collect();
                for id in with_issues {
                    self.want_issues(&id);
                }
            }
            Update::EnvironmentUpserted(env) => {
                if env.connection != ConnectionState::Connected {
                    self.terminal_threads.disconnected();
                }
                match self.environments.iter_mut().find(|e| e.id == env.id) {
                    Some(existing) => *existing = env,
                    None => self.environments.push(env),
                }
            }
            Update::EditorConfig {
                environment_id,
                config,
            } => {
                self.editor.configs.insert(environment_id, config);
            }
            Update::EditorOpened { result } => match result {
                Ok(Some(environment_id)) => {
                    out.editor_preferences_changed = self
                        .editor
                        .opened_over_ssh
                        .insert(environment_id.as_str().to_owned());
                }
                Ok(None) => {}
                Err(message) => out.action_error = Some(message),
            },
            Update::EnvironmentRemoved(id) => {
                self.editor.configs.remove(&id);
                self.provider_settings.remove(&id);
                self.environment_access.remove(id.as_str());
                self.tasks_denied.remove(&id);
                self.received_project_lists.remove(&id);
                self.forget_linked_via(&id);
                self.environments.retain(|e| e.id != id);
                self.pending_project_workspaces
                    .retain(|(environment, _), _| *environment != id);
                self.catalogs.remove(&id);
                self.scheduled.forget(&id);
                let gone: Vec<ProjectId> = self
                    .projects
                    .iter()
                    .filter(|p| p.environment_id == id)
                    .map(|p| p.id.clone())
                    .collect();
                for project in gone {
                    self.remove_project(&project);
                }
                self.drop_orphaned_draft();
            }
            Update::InitialProjects {
                environment_id,
                projects,
            } => {
                self.received_project_lists.insert(environment_id);
                for project in projects {
                    out.workspace_membership_changed |= self.upsert_project(project, false);
                }
                out.added_project = self.take_pending_project_if_present();
            }
            Update::ProjectUpserted(project) => {
                out.workspace_membership_changed = self.upsert_project(project, true);
                out.added_project = self.take_pending_project_if_present();
            }
            Update::ProjectCreateFailed {
                project_id,
                message,
            } => {
                self.pending_project_workspaces
                    .retain(|(_, pending), _| *pending != project_id);
                // A refusal for a project we are no longer waiting on (cancelled, replaced) is stale.
                if self.pending_project.as_ref() == Some(&project_id) {
                    self.pending_project = None;
                    out.add_project_error = Some(message);
                }
            }
            Update::EntriesSearched { .. } => self.apply_entries(update),
            Update::ThreadsSearched {
                query,
                environment_id,
                result,
            } => self.apply_thread_search(query, environment_id, result),
            Update::QueueLoaded { thread_id, queue } => self.set_queue(thread_id, queue),
            Update::WatchTold { thread_id, told } => {
                self.pull_request_panel.watch_told(thread_id, told);
            }
            Update::LinkedRead { thread_id, read } => {
                self.set_linked_read(&thread_id, read);
                self.citation_read_changed(&thread_id);
            }
            Update::SendRefused {
                thread_id,
                message_id,
                text,
                message,
            } => {
                if self.refuse_send(&thread_id, &message_id, text, message) {
                    out.transcript_changes
                        .push((thread_id, TranscriptChange::Reset));
                }
            }
            Update::ActionFailed { message } => {
                // A refused delete leaves its thread where it was.
                self.deleting.clear();
                out.action_error = Some(message);
            }
            Update::DirectoryBrowsed {
                environment_id,
                partial_path,
                result,
            } => out.directory_listing = Some((environment_id, partial_path, result)),
            Update::ProjectRemoved(id) => {
                self.remove_project(&id);
                self.drop_orphaned_draft();
            }
            Update::ThreadUpserted(shell) => {
                self.pending_send.remove(&shell.id);
                let id = shell.id.clone();
                self.removed_task_threads.remove(&id);
                self.threads.insert(id.clone(), shell.clone());
                self.keep_linked_choice(&id);
                // After the insert: the move reads the thread's issues and reports its visit.
                if let Some(moved) = self.finish_launch(&shell, Utc::now()) {
                    out.launched = Some(id.clone());
                    out.selection = moved;
                }
                self.want_issues(&id);
            }
            Update::ScheduledTasksChanged {
                environment_id,
                tasks,
            } => self.scheduled.set(environment_id, tasks),
            Update::ScheduledTaskActionDone { action, result } => {
                out.scheduled_action = Some((action, result));
            }
            Update::IssueLoaded { id, result } => {
                self.issue_states.finish(&id, result, Utc::now());
            }
            Update::PullRequestRead {
                target,
                request,
                answer,
            } => {
                self.pull_request_panel
                    .answered(&target, request, answer, Utc::now());
            }
            Update::DraftWorktreesRead { request_id, result } => {
                out.follow_ups
                    .extend(self.apply_draft_worktrees(request_id, result));
            }
            Update::RefsLoaded {
                environment_id,
                cwd,
                query,
                cursor,
                result,
            } => out.follow_ups.extend(self.apply_refs(
                &environment_id,
                &cwd,
                &query,
                cursor,
                result,
            )),
            Update::GitStatusLoaded { thread_id, result } => {
                // A folder that cannot be read keeps what it showed: the next read may work.
                if let Ok(status) = result {
                    self.git.entry(thread_id).or_default().status = Some(status);
                }
            }
            Update::GitActionProgress {
                thread_id,
                action_id,
                label,
                output,
            } => {
                if let Some(running) = self
                    .git
                    .get_mut(&thread_id)
                    .and_then(|g| g.running.as_mut())
                    .filter(|r| r.action_id == action_id)
                {
                    running.label = label.unwrap_or_else(|| running.label.clone());
                    if output.is_some() {
                        running.output = output;
                    }
                }
            }
            Update::GitActionFinished {
                thread_id,
                action_id,
                result,
            } => self.finish_git_action(thread_id, &action_id, result, &mut out),
            Update::LaunchFailed { thread_id, message } => {
                // The thread may have been made before its launch failed: it says why.
                self.terminal_threads
                    .launched(&thread_id, Some(message.clone()));
                if !self.threads.contains_key(&thread_id) {
                    self.terminal_threads.forget(&thread_id);
                }
                self.fail_launch(&thread_id, message)
            }
            Update::CliLaunched {
                thread_id,
                start_error,
            } => self.terminal_threads.launched(&thread_id, start_error),
            Update::CliResumed { thread_id, error } => {
                self.terminal_threads.launched(&thread_id, error)
            }
            Update::SurfaceLoaded { thread_id, surface } => {
                self.terminal_threads.loaded(thread_id, surface)
            }
            Update::ArchivedLoaded {
                environment_id,
                result,
            } => self.finish_archived_load(environment_id, result),
            Update::ThreadRemoved(id) => {
                // A server drops an archived thread from its live shell stream; a thread archived
                // here stays (as archived) unless it is being deleted.
                let deleting = self.deleting.remove(&id);
                if deleting || !self.threads.get(&id).is_some_and(|t| t.archived) {
                    if !self.is_linked(&id)
                        && self.threads.get(&id).is_some_and(|shell| {
                            shell.lineage.subagent || shell.lineage.delegated_from.is_some()
                        })
                    {
                        let env = self.environment_of(&id).map(|env| env.id.clone());
                        self.removed_task_threads.insert(id.clone(), env);
                    }
                    self.remove_thread(&id);
                }
            }
            Update::TranscriptLoaded { thread_id, items } => {
                for item in &items {
                    self.want_previews(&thread_id, &item.kind);
                }
                self.pull_request_panel
                    .in_conversation(&thread_id, items.iter().map(|item| &item.id));
                self.transcripts
                    .insert(thread_id.clone(), Transcript::new(items));
                self.sync_pending_approval(&thread_id);
                self.citation_transcript_read(&thread_id);
                out.transcript_changes
                    .push((thread_id, TranscriptChange::Reset));
            }
            Update::ItemUpserted { thread_id, item } => {
                self.pull_request_panel
                    .in_conversation(&thread_id, std::iter::once(&item.id));
                let transcript = self.transcripts.entry(thread_id.clone()).or_default();
                let change = transcript.upsert(item);
                // After the upsert: it keeps the bytes a message sent from here already has.
                let (TranscriptChange::Inserted(ix) | TranscriptChange::Updated(ix)) = change
                else {
                    unreachable!("an upsert inserts or updates")
                };
                let item = Arc::clone(&transcript.items()[ix]);
                self.want_previews(&thread_id, &item.kind);
                self.sync_pending_approval(&thread_id);
                out.transcript_changes.push((thread_id, change));
            }
            Update::TasksLoaded { thread_id, tasks } => self.set_tasks(thread_id, tasks),
            Update::SubagentRunLoaded { thread_id, run } => self.set_subagent_run(thread_id, run),
            Update::RequestsLoaded { thread_id, items } => {
                self.set_child_requests(thread_id, items)
            }
            Update::ContextLoaded { thread_id, context } => self.set_context(thread_id, context),
            Update::BackgroundWorkLoaded { thread_id, tasks } => {
                self.set_background_work(thread_id, tasks)
            }
            Update::McpSignInStarted {
                thread_id,
                server,
                result,
            } => {
                let phase = match result {
                    Ok(Some(authorization_url)) => {
                        out.open_url = Some(authorization_url.clone());
                        McpSignInPhase::AwaitingAddress {
                            authorization_url,
                            error: None,
                        }
                    }
                    Ok(None) => McpSignInPhase::SignedIn,
                    Err(detail) => McpSignInPhase::Failed(detail),
                };
                self.mcp_sign_ins.insert((thread_id, server), phase);
            }
            Update::McpSignInCompleted {
                thread_id,
                server,
                result,
            } => {
                let key = (thread_id, server);
                let phase = match (result, self.mcp_sign_ins.get(&key)) {
                    (Ok(()), _) => McpSignInPhase::SignedIn,
                    (Err(error), Some(McpSignInPhase::Completing { authorization_url })) => {
                        McpSignInPhase::AwaitingAddress {
                            authorization_url: authorization_url.clone(),
                            error: Some(error),
                        }
                    }
                    (Err(error), _) => McpSignInPhase::Failed(error),
                };
                self.mcp_sign_ins.insert(key, phase);
            }
            Update::OpenUrl(Ok(url)) => out.open_url = Some(url),
            Update::OpenUrl(Err(error)) => out.action_error = Some(error),
            Update::AttachmentLoaded {
                attachment_id,
                result,
            } => {
                self.previews.insert(
                    attachment_id,
                    match result {
                        Ok(bytes) => Preview::Ready(bytes),
                        Err(error) => Preview::Failed(error),
                    },
                );
            }
            // Settings → Usage holds these itself.
            Update::UsageRead { .. } | Update::LimitsRead { .. } => {}
            Update::ProvidersUpdated {
                environment_id,
                catalog,
            } => {
                self.catalogs.insert(environment_id, catalog);
                self.refill_composer_menu();
            }
            Update::Checkpoints {
                thread_id,
                checkpoints,
            } => {
                if self.diffs.set_turns(&thread_id, checkpoints.turns.clone()) {
                    out.turns_changed.push(thread_id.clone());
                }
                self.checkpoints.insert(thread_id, checkpoints);
            }
            Update::DiffLoaded {
                thread_id,
                scope,
                result,
            } => self.diffs.finish(&thread_id, scope, result),
            Update::DirectoryListed {
                environment_id,
                cwd,
                directory,
                result,
            } => self.files.apply_listing(
                &WorkspaceRoot {
                    environment_id,
                    cwd,
                },
                &directory,
                result,
            ),
            Update::FileRead {
                environment_id,
                cwd,
                path,
                result,
            } => self.files.apply_read(
                &FileRef {
                    root: WorkspaceRoot {
                        environment_id,
                        cwd,
                    },
                    path,
                },
                result,
            ),
            // The wizard (in the view) takes these; nothing here changes.
            Update::Import(_) | Update::PaletteFilesSearched { .. } => {}
            Update::AddEnvironmentFinished { error } => {
                out.add_environment = Some(error.map_or(Ok(()), Err));
            }
            Update::LinksLoaded(links) => self.linked_environments = links,
            Update::NetworkAccessChanged(network) => self.network = Some(*network),
            Update::LinkedEnvironmentsSetting(on) => self.linked_environments_enabled = Some(on),
            Update::LimitRecoverySettings(settings) => {
                self.limit_recovery_settings = Some(settings)
            }
            Update::WorktrunkSetting(on) => self.worktrunk_enabled = Some(on),
            Update::TextGenerationSettings(settings) => self.text_generation = settings,
            Update::TextGenerationModelSaveFailed(error) => {
                self.text_generation_error = Some(error)
            }
            Update::TitleRegenerationNotice(message) => out.action_error = Some(message),
            Update::ProvidersRefreshed(result) => out.action_error = result.err(),
            Update::ProviderSettings {
                environment_id,
                settings,
            } => {
                self.provider_settings.insert(environment_id, settings);
            }
            Update::ProviderUpdateFinished { target, error } => {
                self.finish_provider_update(&target, error);
            }
            Update::PairingLinkCreated(result) => self.created_pairing = Some(result),
            // The workspace asks.
            Update::ConfirmServerAction { .. } => {}
            // The window's quit dialog asked, and acts on it.
            Update::ServerWork(_) | Update::ServerStopCutsOff(_) | Update::ServerStopped(_) => {}
            Update::MachinesDiscovered(machines) => {
                self.available_machines = machines;
                self.discovering = false;
            }
            Update::AccessRequestsChanged(requests) => {
                // Something settled: links (either way) and devices changed with it.
                if self.access_requests.settled_since(&requests) {
                    out.follow_ups.extend([
                        Command::RefreshLinks,
                        Command::RefreshMachines,
                        Command::RefreshNetworkAccess,
                    ]);
                }
                self.access_requests = requests;
            }
            Update::MachineAccess {
                environment_id,
                access,
            } => {
                match access.can_operate() {
                    Some(true) => {
                        self.tasks_denied.remove(&environment_id);
                    }
                    Some(false) => {
                        self.tasks_denied.insert(environment_id.clone());
                    }
                    None => {}
                }
                self.environment_access
                    .insert(environment_id.as_str().to_owned(), access);
            }
            Update::LinkEnvironmentFinished { error, notice } => {
                out.link_environment = Some(error.map_or(Ok(notice), Err));
            }
            Update::AssistantDelta {
                thread_id,
                item_id,
                delta,
            } => {
                if let Some(change) = self
                    .transcripts
                    .get_mut(&thread_id)
                    .and_then(|t| t.append_assistant_delta(&item_id, &delta))
                {
                    out.transcript_changes.push((thread_id, change));
                }
            }
        }
        out
    }

    fn remove_project(&mut self, id: &ProjectId) {
        self.pending_project_workspaces
            .retain(|(_, pending), _| pending != id);
        self.projects.retain(|p| &p.id != id);
        let gone: Vec<ThreadId> = self
            .threads
            .values()
            .filter(|t| &t.project_id == id)
            .map(|t| t.id.clone())
            .collect();
        for thread in gone {
            self.remove_thread(&thread);
        }
    }

    fn remove_thread(&mut self, id: &ThreadId) {
        self.linked.remove(id);
        self.task_details.remove(id);
        self.threads.remove(id);
        self.keep_linked_choice(id);
        self.diffs.forget(id);
        self.checkpoints.remove(id);
        self.files.forget_thread(id);
        self.transcripts.remove(id);
        self.tasks.remove(id);
        self.subagent_runs.remove(id);
        self.child_requests.remove(id);
        self.background.remove(id);
        if self.background_details.as_ref() == Some(id) {
            self.background_details = None;
        }
        self.drafts.remove(id);
        self.draft_quotes.remove(id);
        self.composer_overrides.remove(id);
        self.pending_send.remove(id);
        self.queues.remove(id);
        self.pull_request_panel.forget_thread(id);
        self.editing_queued.remove(id);
        self.terminal_threads.forget(id);
    }

    fn sync_pending_approval(&mut self, thread_id: &ThreadId) {
        let pending = match self.transcripts.get(thread_id) {
            Some(transcript) => transcript.has_pending_approval(),
            None => self
                .child_requests
                .get(thread_id)
                .is_some_and(|items| items.iter().any(|item| item.is_pending_approval())),
        };
        if let Some(shell) = self.threads.get_mut(thread_id) {
            shell.has_pending_approval = pending;
        }
    }

    // ---- reads ----------------------------------------------------------------

    pub fn environments(&self) -> &[Environment] {
        &self.environments
    }

    /// The machines this computer's server is linked to (Settings → Linked environments).
    pub fn linked_environments(&self) -> &[LinkedEnvironment] {
        &self.linked_environments
    }

    /// This computer's server as Settings shows it; `None` until known, or when the app has no
    /// server of its own (demo, remote-only).
    /// Every environment's scheduled tasks.
    pub fn scheduled_tasks(&self) -> &ScheduledTasks {
        &self.scheduled
    }

    /// The projects a scheduled task can run in on `environment`: not archived, pinned first.
    pub fn task_projects(&self, environment: &EnvironmentId) -> Vec<&Project> {
        let mut projects: Vec<&Project> = self
            .projects
            .iter()
            .filter(|p| &p.environment_id == environment && !p.archived)
            .collect();
        projects.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        projects
    }

    /// The models `environment` offers, or the built-in ones until it reports its own.
    pub fn catalog_for(&self, environment: &EnvironmentId) -> &Catalog {
        self.catalog_of_environment(environment)
    }

    pub fn network_access(&self) -> Option<&NetworkAccess> {
        self.network.as_ref()
    }

    /// The pairing link made last (or why it failed), until [`AppState::clear_created_pairing`].
    pub fn created_pairing(&self) -> Option<&Result<CreatedPairing, String>> {
        self.created_pairing.as_ref()
    }

    pub fn clear_created_pairing(&mut self) {
        self.created_pairing = None;
    }

    // ---- linked environments ----------------------------------------------------

    /// The command that links the machine `target` names, or `None` while nothing is typed.
    /// A link URL carries its code; a bare host needs `code`.
    pub fn link_environment(
        &self,
        target: &str,
        code: &str,
        access: LinkAccess,
        link_back: Option<LinkAccess>,
    ) -> Option<Command> {
        let (target, code) = (target.trim(), code.trim());
        (!target.is_empty()).then(|| Command::LinkEnvironment {
            target: target.to_owned(),
            code: (!code.is_empty()).then(|| code.to_owned()),
            access,
            link_back,
        })
    }

    // ---- discovery and access requests (Kiln-only) -----------------------------------

    /// Starts a search for machines nearby.
    pub fn discover_machines(&mut self) -> Command {
        self.discovering = true;
        Command::DiscoverMachines
    }

    pub fn discovering(&self) -> bool {
        self.discovering
    }

    pub fn available_machines(&self) -> &[AvailableMachine] {
        &self.available_machines
    }

    pub fn access_requests(&self) -> &AccessRequests {
        &self.access_requests
    }

    /// Answers a waiting request: gone from the prompt at once, the server's update follows.
    pub fn answer_access_request(
        &mut self,
        request_id: &str,
        approve: bool,
        parts: AccessParts,
    ) -> Option<Command> {
        // Never more than was asked for.
        let asked = self
            .access_requests
            .incoming
            .iter()
            .find(|r| r.request_id == request_id)
            .map(|r| r.parts);
        let asked = asked?;
        let narrow =
            |asked: Option<LinkAccess>, chosen: Option<LinkAccess>| Some(asked?.min(chosen?));
        let parts = AccessParts {
            environment: narrow(asked.environment, parts.environment),
            link: narrow(asked.link, parts.link),
            link_back: narrow(asked.link_back, parts.link_back),
        };
        // Nothing granted is a no.
        let approve = approve && !parts.is_empty();
        self.access_requests
            .incoming
            .retain(|r| r.request_id != request_id);
        Some(Command::AnswerAccessRequest {
            request_id: request_id.to_owned(),
            approve,
            parts,
        })
    }

    pub fn set_access_requests_enabled(&mut self, on: bool) -> Command {
        self.access_requests.enabled = on;
        if !on {
            self.access_requests.incoming.clear();
        }
        Command::SetAccessRequestsEnabled(on)
    }

    /// Forgets a link: gone from the list at once, and the command ends it on the server.
    /// Settings → Labs → Linked environments: `None` until this computer's server reports.
    pub fn linked_environments_enabled(&self) -> Option<bool> {
        self.linked_environments_enabled
    }

    /// Settings → Threads → Usage limits: `None` until this computer's server reports.
    pub fn limit_recovery_settings(&self) -> Option<LimitRecoverySettings> {
        self.limit_recovery_settings
    }

    /// Settings → Threads → Worktrees: `None` until this computer's server reports.
    pub fn worktrunk_enabled(&self) -> Option<bool> {
        self.worktrunk_enabled
    }

    /// Flips the worktrunk switch at once and asks the server to change the setting.
    pub fn set_worktrunk(&mut self, enabled: bool) -> Command {
        self.worktrunk_enabled = Some(enabled);
        Command::SetWorktrunk { enabled }
    }

    /// Settings → Providers: `None` until this computer's server reports.
    pub fn provider_settings(&self) -> Option<&providers::ProviderSettings> {
        let local = self
            .environments
            .iter()
            .find(|e| e.kind == EnvironmentKind::Local)?;
        self.provider_settings_for(&local.id)
    }

    pub fn provider_settings_for(
        &self,
        id: &EnvironmentId,
    ) -> Option<&providers::ProviderSettings> {
        self.provider_settings.get(id)
    }

    /// Flips one usage-limit switch at once and asks the server to change the setting.
    pub fn set_limit_recovery_setting(
        &mut self,
        setting: LimitRecoverySetting,
        enabled: bool,
    ) -> Command {
        let mut settings = self.limit_recovery_settings.unwrap_or_default();
        match setting {
            LimitRecoverySetting::AutoResume => settings.auto_resume = enabled,
            LimitRecoverySetting::Snooze => settings.snooze = enabled,
        }
        self.limit_recovery_settings = Some(settings);
        Command::SetLimitRecoverySetting { setting, enabled }
    }

    /// Flips the switch at once and asks the server to change the setting.
    pub fn set_linked_environments(&mut self, enabled: bool) -> Command {
        self.linked_environments_enabled = Some(enabled);
        Command::SetLinkedEnvironments { enabled }
    }

    pub fn unlink_environment(&mut self, linked_environment_id: &str) -> Command {
        self.linked_environments
            .retain(|link| link.environment_id != linked_environment_id);
        Command::UnlinkEnvironment {
            linked_environment_id: linked_environment_id.to_owned(),
        }
    }

    pub fn has_projects(&self) -> bool {
        !self.projects.is_empty()
    }

    /// Whether `environment`'s project list has been received: a machine without one has not
    /// reported its projects yet, so it is not known to be empty.
    pub fn projects_loaded(&self, environment: &EnvironmentId) -> bool {
        self.received_project_lists.contains(environment)
    }

    pub fn thread(&self, id: &ThreadId) -> Option<&ThreadShell> {
        self.threads.get(id)
    }

    pub fn project(&self, id: &ProjectId) -> Option<&Project> {
        self.projects.iter().find(|p| &p.id == id)
    }

    pub fn transcript(&self, id: &ThreadId) -> &Transcript {
        self.transcripts.get(id).unwrap_or(&self.empty_transcript)
    }

    pub fn show_archived(&self) -> bool {
        self.show_archived
    }

    pub fn is_expanded(&self, id: &ItemId) -> bool {
        self.expanded_items.contains(id)
    }

    /// The derived status, with the loaded transcript (which sees local
    /// approval responses first) taking precedence over the shell's flag and
    /// an in-flight send counting as running.
    pub fn thread_status(&self, id: &ThreadId) -> Option<ThreadStatus> {
        let shell = self.threads.get(id)?;
        let pending_approval = match self.transcripts.get(id) {
            Some(t) => t.has_pending_approval(),
            None => shell.has_pending_approval,
        };
        if !pending_approval && self.pending_send.contains(id) {
            return Some(ThreadStatus::Running);
        }
        Some(shell.status_given(pending_approval))
    }

    /// Where a terminal for `id` runs: the thread's worktree, else its project's workspace
    /// root. In this machine's environment that is a local PTY; in any other, the server's.
    pub fn terminal_target(&self, id: &ThreadId) -> TerminalTarget {
        let Some(thread) = self.threads.get(id) else {
            return TerminalTarget::Unsupported;
        };
        let Some(project) = self.project(&thread.project_id) else {
            return TerminalTarget::Unsupported;
        };
        let local = self
            .environments
            .iter()
            .any(|e| e.id == project.environment_id && e.kind == EnvironmentKind::Local);
        let cwd = thread
            .worktree_path
            .clone()
            .unwrap_or_else(|| project.workspace_root.clone());
        if local {
            TerminalTarget::Local { cwd }
        } else {
            TerminalTarget::Remote {
                environment_id: project.environment_id.clone(),
                cwd,
            }
        }
    }

    // ---- sidebar intents -----------------------------------------------------------

    pub fn toggle_show_archived(&mut self) {
        self.show_archived = !self.show_archived;
    }

    /// The conversation's rows: finished turns folded, tool calls grouped (see [`timeline`]).
    pub fn timeline_rows(&self, id: &ThreadId) -> Vec<timeline::TimelineRow> {
        let no_turns = HashSet::new();
        let working = matches!(
            self.thread_status(id),
            Some(ThreadStatus::Running | ThreadStatus::Waiting)
        ) || self.threads.get(id).is_some_and(|t| t.activity.run_active);
        let root = self.file_root_of(id).map(|root| root.cwd);
        let title = |thread: &str| {
            self.threads
                .get(&ThreadId::new(thread))
                .filter(|t| !t.archived)
                .map(|t| t.title.trim().to_owned())
                .filter(|title| !title.is_empty())
        };
        timeline::timeline_rows(&timeline::TimelineInput {
            items: self.transcript(id).items(),
            working,
            show_activity: self.is_working(id),
            expanded_turns: self.expanded_turns.get(id).unwrap_or(&no_turns),
            expanded_groups: &self.expanded_groups,
            root: root.as_deref(),
            thread_title: &title,
        })
    }

    /// Opens or closes a finished turn's folded work.
    pub fn toggle_turn_expanded(&mut self, thread: &ThreadId, key: &str) {
        let open = self.expanded_turns.entry(thread.clone()).or_default();
        if !open.remove(key) {
            open.insert(key.to_owned());
        }
    }

    /// Opens or closes a group of tool calls.
    pub fn toggle_group_expanded(&mut self, anchor: &ItemId) {
        if !self.expanded_groups.remove(anchor) {
            self.expanded_groups.insert(anchor.clone());
        }
    }

    pub fn toggle_item_expanded(&mut self, id: &ItemId) {
        if !self.expanded_items.remove(id) {
            self.expanded_items.insert(id.clone());
        }
    }

    // ---- composer ------------------------------------------------------------------

    pub fn draft(&self) -> &str {
        if let Some(draft) = &self.new_draft {
            return &draft.text;
        }
        match self.selected() {
            Some(id) => self.drafts.get(id).map_or("", String::as_str),
            None => &self.orphan_draft,
        }
    }

    pub fn set_draft(&mut self, text: impl Into<String>) {
        let text = text.into();
        if let Some(draft) = &mut self.new_draft {
            draft.text = text;
            return;
        }
        match self.selected() {
            Some(id) => {
                let id = id.clone();
                self.drafts.insert(id.clone(), text);
                self.prune_excerpts(&id);
            }
            None => self.orphan_draft = text,
        }
    }

    // ---- composer attachments (see `attachments`) ---------------------------------------

    /// The files waiting in the open composer (a thread's, or the new-thread page's).
    pub fn composer_attachments(&self) -> &[ComposerAttachment] {
        if let Some(draft) = &self.new_draft {
            return draft.attachments.items();
        }
        self.selected()
            .and_then(|id| self.composer_attachments.get(id))
            .map_or(&[], ComposerAttachments::items)
    }

    /// The composer that is open now.
    pub fn composer_target(&self) -> ComposerTarget {
        if self.new_draft.is_some() {
            ComposerTarget::Draft
        } else {
            self.selected()
                .cloned()
                .map_or(ComposerTarget::Nothing, ComposerTarget::Thread)
        }
    }

    fn attachments_of(&mut self, target: &ComposerTarget) -> Option<&mut ComposerAttachments> {
        match target {
            ComposerTarget::Draft => self.new_draft.as_mut().map(|d| &mut d.attachments),
            ComposerTarget::Thread(id) if self.threads.contains_key(id) => {
                Some(self.composer_attachments.entry(id.clone()).or_default())
            }
            _ => None,
        }
    }

    /// Adds a pasted, dropped or picked file to the open composer; `Err` says why it cannot be
    /// sent.
    pub fn add_composer_attachment(
        &mut self,
        name: &str,
        mime_type: &str,
        bytes: std::sync::Arc<[u8]>,
    ) -> Result<(), String> {
        let target = self.composer_target();
        self.add_composer_attachment_to(&target, name, mime_type, bytes)
    }

    /// Adds a file to the composer it was meant for, which may no longer be the open one. `Err`
    /// also when that composer is gone (its thread deleted, its draft closed).
    pub fn add_composer_attachment_to(
        &mut self,
        target: &ComposerTarget,
        name: &str,
        mime_type: &str,
        bytes: std::sync::Arc<[u8]>,
    ) -> Result<(), String> {
        let attachments = self
            .attachments_of(target)
            .ok_or_else(|| format!("'{name}' was not attached: that message is no longer open."))?;
        attachments.add(name, mime_type, bytes).map(|_| ())
    }

    pub fn remove_composer_attachment(&mut self, id: u64) {
        let target = self.composer_target();
        if let Some(attachments) = self.attachments_of(&target) {
            attachments.remove(id);
        }
    }

    /// The bytes to draw an attachment's thumbnail from, if this computer has them.
    pub fn attachment_preview(
        &self,
        attachment: &MessageAttachment,
    ) -> Option<std::sync::Arc<[u8]>> {
        attachment
            .local
            .clone()
            .or_else(|| match self.previews.get(&attachment.id) {
                Some(Preview::Ready(bytes)) => Some(bytes.clone()),
                _ => None,
            })
    }

    /// How far drawing an `html_render` page has come, or `None` before anyone asked.
    pub fn html_render_preview(
        &self,
        attachment_id: &str,
        appearance: kiln_html::Appearance,
    ) -> Option<&Preview> {
        self.previews
            .get(&html_render_key(attachment_id, appearance))
    }

    /// Asks once for a picture of a page in this appearance: the load to run, or `None` when it
    /// is already here or on its way.
    pub fn request_html_render(
        &mut self,
        thread_id: &ThreadId,
        reference: &kiln_html::HtmlRenderReference,
        appearance: kiln_html::Appearance,
    ) -> Option<Command> {
        let key = html_render_key(&reference.attachment_id, appearance);
        if self.previews.contains_key(&key) {
            return None;
        }
        self.previews.insert(key, Preview::Loading);
        Some(Command::LoadHtmlRender {
            thread_id: thread_id.clone(),
            attachment_id: reference.attachment_id.clone(),
            title: reference.title.clone(),
            appearance,
        })
    }

    /// Whether fetching an attachment's bytes failed (the thumbnail shows a placeholder).
    pub fn attachment_failed(&self, attachment: &MessageAttachment) -> bool {
        matches!(self.previews.get(&attachment.id), Some(Preview::Failed(_)))
    }

    /// The fetches the model wants made: thumbnails messages need that are not here yet (each
    /// asked for once), linked issues not read lately, and what the open and working threads run in.
    pub fn take_attachment_loads(&mut self) -> Vec<Command> {
        self.want_surfaces();
        std::mem::take(&mut self.pending_loads)
    }

    /// Queues a read of each issue the thread links that has not been read lately (or ever).
    fn want_issues(&mut self, thread_id: &ThreadId) {
        let reads = self.issue_reads(thread_id, Utc::now());
        self.pending_loads.extend(reads);
    }

    /// The reads of the thread's linked issues that are due at `now`, marked as being made.
    fn issue_reads(&mut self, thread_id: &ThreadId, now: DateTime<Utc>) -> Vec<Command> {
        let Some(thread) = self.threads.get(thread_id) else {
            return Vec::new();
        };
        let Some(environment_id) = self
            .project(&thread.project_id)
            .map(|project| project.environment_id.clone())
        else {
            return Vec::new();
        };
        let links = thread.issues.links.clone();
        links
            .into_iter()
            .filter(|link| self.issue_states.want(link, now))
            .map(|link| Command::LoadIssue {
                environment_id: environment_id.clone(),
                link,
            })
            .collect()
    }

    /// What the last read of a linked issue found.
    pub fn issue_status(&self, link: &IssueRef) -> Option<&IssueStatus> {
        self.issue_states.status(link)
    }

    /// What a thread's issues look like together (the sidebar badge's colour), once read.
    pub fn thread_issue_status(&self, thread: &ThreadShell) -> Option<&IssueStatus> {
        let statuses: Vec<Option<&IssueStatus>> = thread
            .issues
            .links
            .iter()
            .map(|link| self.issue_states.status(link))
            .collect();
        issues::aggregate(&statuses)
    }

    /// Stops showing one of the thread's linked issues.
    pub fn unlink_issue(&self, id: &ThreadId, issue_id: &str) -> Option<Command> {
        let thread = self.threads.get(id).filter(|t| !t.archived)?;
        thread
            .issues
            .links
            .iter()
            .find(|link| link.id == issue_id)
            .map(|link| Command::UnlinkIssue {
                thread_id: id.clone(),
                link: link.clone(),
            })
    }

    /// The bytes of an image a message of `thread_id` names by path, once fetched.
    pub fn markdown_image(
        &self,
        thread_id: &ThreadId,
        source: &str,
    ) -> Option<std::sync::Arc<[u8]>> {
        match self.previews.get(&markdown_image_key(thread_id, source)) {
            Some(Preview::Ready(bytes)) => Some(bytes.clone()),
            _ => None,
        }
    }

    fn want_previews(&mut self, thread_id: &ThreadId, kind: &ItemKind) {
        if let ItemKind::AssistantMessage {
            markdown,
            streaming: false,
        } = kind
        {
            for source in markdown_images::local_image_sources(markdown) {
                let key = markdown_image_key(thread_id, &source);
                if image_mime(&markdown_images::media_path(&source)).is_none()
                    || self.previews.contains_key(&key)
                {
                    continue;
                }
                self.previews.insert(key, Preview::Loading);
                self.pending_loads.push(Command::LoadMarkdownImage {
                    thread_id: thread_id.clone(),
                    source,
                });
            }
            return;
        }
        let ItemKind::UserMessage { attachments, .. } = kind else {
            return;
        };
        for attachment in attachments.iter().filter(|a| a.needs_fetch()) {
            if self.previews.contains_key(&attachment.id) {
                continue;
            }
            self.previews
                .insert(attachment.id.clone(), Preview::Loading);
            self.pending_loads.push(Command::LoadAttachment {
                thread_id: thread_id.clone(),
                attachment: attachment.clone(),
            });
        }
    }

    fn composer_selection(&self, id: &ThreadId) -> Option<(ModelSelection, RuntimeMode)> {
        self.composer_overrides.get(id).cloned().or_else(|| {
            self.threads
                .get(id)
                .map(|t| (t.model.clone(), t.runtime_mode))
        })
    }

    pub fn composer_model(&self) -> Option<ModelSelection> {
        if let Some(draft) = &self.new_draft {
            return Some(draft.model.clone());
        }
        self.selected()
            .and_then(|id| self.composer_selection(id))
            .map(|(m, _)| m)
    }

    pub fn composer_runtime_mode(&self) -> Option<RuntimeMode> {
        if let Some(draft) = &self.new_draft {
            return Some(draft.runtime_mode);
        }
        self.selected()
            .and_then(|id| self.composer_selection(id))
            .map(|(_, r)| r)
    }

    pub fn set_composer_model(&mut self, model: ModelSelection) {
        self.edit_composer_selection(|m, _| *m = model);
        self.remember_model();
    }

    pub fn composer_environment(&self) -> Option<&EnvironmentId> {
        if let Some(draft) = &self.new_draft {
            return Some(&draft.environment_id);
        }
        Some(
            &self
                .project(&self.selected_thread()?.project_id)?
                .environment_id,
        )
    }

    /// The selected thread's environment's catalog (the built-in list when the server
    /// reported none).
    pub fn composer_catalog(&self) -> &Catalog {
        if let Some(draft) = &self.new_draft {
            return self.catalog_of_environment(&draft.environment_id);
        }
        match self
            .selected_thread()
            .map(|t| self.catalog_of_project(&t.project_id))
        {
            Some(catalog) => catalog,
            None => fallback_catalog(),
        }
    }

    /// The list that names the models in the selected thread's transcript. A thread read from a
    /// linked machine ran on that machine, whatever this client's composer offers.
    pub fn transcript_catalog(&self) -> &Catalog {
        match self.selected().and_then(|id| self.linked(id)) {
            Some(linked) => {
                self.catalog_of_environment(&EnvironmentId::new(&linked.environment_id))
            }
            None => self.composer_catalog(),
        }
    }

    /// The thread's model as the server it runs on names it.
    pub fn thread_model_label(&self, thread: &ThreadShell) -> String {
        self.catalog_of_project(&thread.project_id)
            .model_label(&thread.model)
    }

    /// The models a project's machine offers (its settings' default-model picker).
    pub fn project_catalog(&self, project: &ProjectId) -> &Catalog {
        self.catalog_of_project(project)
    }

    fn catalog_of_project(&self, project: &ProjectId) -> &Catalog {
        match self.project(project) {
            Some(p) => self.catalog_of_environment(&p.environment_id),
            None => fallback_catalog(),
        }
    }

    fn catalog_of_environment(&self, environment: &EnvironmentId) -> &Catalog {
        self.catalogs
            .get(environment)
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| fallback_catalog())
    }

    /// The catalog the settings' default-model picker offers: the local environment's, else any
    /// environment's, else the built-in list.
    pub fn settings_catalog(&self) -> &Catalog {
        self.settings_environment()
            .and_then(|id| self.catalogs.get(id))
            .unwrap_or_else(|| fallback_catalog())
    }

    /// The machine whose catalog Settings offers: this computer's first, else any that reported
    /// one.
    pub fn settings_environment(&self) -> Option<&EnvironmentId> {
        self.environments
            .iter()
            .filter(|e| e.kind == EnvironmentKind::Local)
            .chain(self.environments.iter())
            .find(|e| self.catalogs.get(&e.id).is_some_and(|c| !c.is_empty()))
            .map(|e| &e.id)
    }

    /// Picks a model from the catalog (resetting its options).
    pub fn select_composer_model(&mut self, instance_id: &str, slug: &str) {
        if let Some(selection) = self.composer_catalog().select_model(instance_id, slug) {
            self.set_composer_model(selection);
        }
    }

    pub fn set_composer_option(&mut self, id: &str, value: OptionValue) {
        if let Some(current) = self.composer_model() {
            self.set_composer_model(catalog::with_option(&current, id, value));
        }
    }

    fn remember_model(&mut self) {
        if let Some(draft) = &self.new_draft {
            if let Some(project) = draft.project_id.clone() {
                self.last_model.insert(project, draft.model.clone());
            }
            return;
        }
        if let (Some(thread), Some(model)) = (self.selected_thread(), self.composer_model()) {
            let project = thread.project_id.clone();
            self.last_model.insert(project, model);
        }
    }

    pub fn default_model(&self) -> Option<&ModelSelection> {
        self.default_model.as_ref()
    }

    pub fn set_default_model(&mut self, model: Option<ModelSelection>) {
        self.default_model = model;
    }

    pub fn last_models(&self) -> &HashMap<ProjectId, ModelSelection> {
        &self.last_model
    }

    pub fn restore_last_models(&mut self, models: HashMap<ProjectId, ModelSelection>) {
        self.last_model = models;
    }

    pub fn set_composer_runtime_mode(&mut self, mode: RuntimeMode) {
        self.edit_composer_selection(|_, r| *r = mode);
    }

    fn edit_composer_selection(
        &mut self,
        edit: impl FnOnce(&mut ModelSelection, &mut RuntimeMode),
    ) {
        if let Some(draft) = &mut self.new_draft {
            edit(&mut draft.model, &mut draft.runtime_mode);
            return;
        }
        let Some(id) = self.selected().cloned() else {
            return;
        };
        let Some((mut model, mut mode)) = self.composer_selection(&id) else {
            return;
        };
        edit(&mut model, &mut mode);
        self.composer_overrides.insert(id, (model, mode));
    }

    pub fn composer_action(&self) -> ComposerAction {
        if self.new_draft.is_some() {
            return ComposerAction::Send {
                enabled: self.draft_can_send(),
            };
        }
        let has_content =
            !self.draft().trim().is_empty() || !self.composer_attachments().is_empty();
        // A running agent shows Stop until there is something to send it (a follow-up).
        if self.composer_running() && !has_content && self.editing_queued().is_none() {
            ComposerAction::Stop
        } else {
            ComposerAction::Send {
                enabled: self.selected().is_some() && has_content,
            }
        }
    }

    /// Enter / Send: emits the message, appends it optimistically, clears the
    /// draft and bumps the thread. `None` when there's nothing to send or a
    /// turn is already running.
    pub fn submit_composer(&mut self, now: DateTime<Utc>) -> Option<Command> {
        self.submit_composer_with(now, false)
    }

    /// [`Self::submit_composer`] with ⌘/Ctrl held (`alternate`): while the agent runs, the
    /// other of queueing and steering.
    pub fn submit_composer_with(&mut self, now: DateTime<Utc>, alternate: bool) -> Option<Command> {
        if self.new_draft.is_some() {
            return self.submit_draft();
        }
        if self.composer_action() != (ComposerAction::Send { enabled: true }) {
            return None;
        }
        let thread_id = self.selected().cloned()?;
        self.menu = None;
        self.send_refusals.remove(&thread_id);
        if self.editing_queued.contains_key(&thread_id) {
            // A queued message cannot be emptied: remove it instead.
            let original = self.editing_queued[&thread_id].original_context.clone();
            let (text, context) = self.message_context(&thread_id, self.draft(), original.as_ref());
            if text.is_empty() {
                return None;
            }
            let editing = self.editing_queued.remove(&thread_id).expect("checked");
            self.drafts.insert(thread_id.clone(), editing.stashed);
            let edited = self
                .draft_quotes
                .insert(thread_id.clone(), editing.stashed_quotes);
            self.prune_excerpts(&thread_id);
            let queued = self
                .queues
                .get(&thread_id)
                .and_then(|queue| queue.message(&editing.run_id));
            if let Some(queued) = queued {
                let origins = edited.unwrap_or_default().origins;
                self.pull_request_panel
                    .queued_message_edited(&thread_id, queued, origins);
            }
            return Some(Command::EditQueuedRun {
                thread_id,
                run_id: editing.run_id,
                text,
                context,
            });
        }
        let (model, runtime_mode) = self.composer_selection(&thread_id)?;
        let mode = queue::resolve_send_mode(
            self.composer_running(),
            self.follow_up,
            alternate,
            self.composer_can_steer(),
        );
        let (text, context) = self.message_context(&thread_id, self.draft(), None);
        if text.is_empty() && self.composer_attachments().is_empty() {
            return None;
        }
        let message_id = ItemId::new(uuid::Uuid::new_v4().to_string());
        let (attachments, shown) = self
            .composer_attachments
            .remove(&thread_id)
            .map(|mut a| a.take())
            .unwrap_or_default();

        self.drafts.remove(&thread_id);
        let quotes = self.draft_quotes.remove(&thread_id).unwrap_or_default();
        // A queued message is not part of the conversation yet: it waits above the composer
        // until its run starts.
        if mode != SendMode::Queue {
            self.transcripts
                .entry(thread_id.clone())
                .or_default()
                .upsert(TranscriptItem {
                    turn: Default::default(),
                    id: message_id.clone(),
                    created_at: now,
                    kind: ItemKind::UserMessage {
                        text: text.clone(),
                        attachments: shown,
                        context: Excerpt::in_context(context.as_ref()),
                    },
                });
            if let Some(shell) = self.threads.get_mut(&thread_id) {
                shell.updated_at = now;
            }
            self.pending_send.insert(thread_id.clone());
        }
        self.pull_request_panel.message_sent(
            &thread_id,
            &message_id,
            &text,
            context.as_ref(),
            quotes.origins,
        );
        Some(Command::SendMessage {
            thread_id,
            message_id,
            text,
            model,
            runtime_mode,
            attachments,
            context,
            mode,
        })
    }

    pub fn stop(&mut self) -> Option<Command> {
        if !self.composer_running() {
            return None;
        }
        let thread_id = self.selected().cloned()?;
        Some(Command::Stop { thread_id })
    }

    // ---- command palette -------------------------------------------------------------

    /// Everything the palette lists, in default order: actions, then threads (newest first,
    /// archived last), then "new thread in …" per project.
    pub fn palette_items(&self, shortcut: &dyn Fn(&str) -> String) -> Vec<palette::PaletteItem> {
        use palette::{PaletteAction as A, PaletteGroup, PaletteItem, PaletteTarget};
        let mut items = Vec::new();
        let has_projects = !self.projects.is_empty();
        if has_projects {
            items.push(PaletteItem::action(
                A::NewThread,
                "New thread",
                &shortcut("N"),
            ));
        }
        if let Some(thread) = self.selected() {
            if let editor::EditorControl::Ready { preferred, .. } = self.editor_control(thread)
                && let Some(editor) = preferred.supported()
            {
                items.push(PaletteItem::action(
                    A::OpenEditor,
                    &format!("Open in {}", editor.label),
                    &shortcut("O"),
                ));
            }
            if self.runs_in_terminal(thread) {
                let title = if self.shows_terminal(thread) {
                    "Show conversation"
                } else {
                    "Show agent terminal"
                };
                items.push(PaletteItem::action(A::ToggleConversation, title, ""));
            }
            items.push(PaletteItem::action(
                A::ToggleTerminal,
                "Toggle terminal",
                &shortcut("J"),
            ));
            items.push(PaletteItem::action(
                A::ToggleDiff,
                "Toggle diff panel",
                &shortcut("D"),
            ));
            items.push(PaletteItem::action(
                A::ToggleFiles,
                "Toggle files panel",
                &shortcut("⇧E"),
            ));
        }
        let connected = self.connected_environments();
        if connected.len() > 1 {
            for environment in connected {
                items.push(PaletteItem {
                    group: PaletteGroup::Action,
                    title: format!("Add project on {}…", environment.label),
                    subtitle: String::new(),
                    hint: String::new(),
                    target: PaletteTarget::AddProjectIn(environment.id.clone()),
                });
            }
        } else {
            items.push(PaletteItem::action(A::AddProject, "Add project…", ""));
        }
        items.push(PaletteItem::action(
            A::AddEnvironment,
            "Add environment…",
            "",
        ));
        items.push(PaletteItem::action(A::ImportFromT3, "Import…", ""));
        if let Some(thread) = self.selected_thread().filter(|t| !t.archived) {
            items.push(PaletteItem::action(
                A::ArchiveThread,
                &format!("Archive thread: {}", thread.title),
                "",
            ));
        }
        if let Some(thread) = self.selected_thread().filter(|t| t.archived) {
            items.push(PaletteItem::action(
                A::UnarchiveThread,
                &format!("Unarchive thread: {}", thread.title),
                "",
            ));
        }
        if let Some(thread) = self
            .selected_thread()
            .filter(|t| t.activity.settled || self.can_settle(&t.id))
        {
            let verb = if thread.activity.settled {
                "Un-settle"
            } else {
                "Settle"
            };
            items.push(PaletteItem::action(
                A::ToggleSettled,
                &format!("{verb} thread: {}", thread.title),
                &shortcut("⇧S"),
            ));
        }
        if let Some(thread) = self.selected_thread() {
            items.push(PaletteItem::action(
                A::RenameThread,
                &format!("Rename thread: {}", thread.title),
                "",
            ));
        }
        items.push(PaletteItem::action(
            A::ToggleArchived,
            if self.show_archived {
                "Hide archived threads"
            } else {
                "Show archived threads"
            },
            "",
        ));
        items.push(PaletteItem::action(
            A::SwitchTheme,
            "Switch theme",
            "system → light → dark",
        ));
        items.push(PaletteItem::action(
            A::OpenSettings,
            "Open settings",
            &shortcut(","),
        ));
        if self
            .network_access()
            .is_some_and(NetworkAccess::can_stop_on_quit)
        {
            items.push(PaletteItem::action(
                A::QuitAndStopServer,
                "Quit and Stop Server",
                "",
            ));
        }
        items.push(PaletteItem::action(A::OpenUsage, "Usage", &shortcut("U")));
        items.push(PaletteItem::action(
            A::OpenScheduledTasks,
            "Scheduled tasks",
            "Prompts that run on a schedule",
        ));

        items.push(PaletteItem {
            group: PaletteGroup::Action,
            title: "All projects".into(),
            subtitle: String::new(),
            hint: String::new(),
            target: PaletteTarget::Workspace(None),
        });
        items.extend(self.workspaces().iter().map(|workspace| PaletteItem {
            group: PaletteGroup::Action,
            title: format!("Switch to workspace: {}", workspace.name),
            subtitle: String::new(),
            hint: String::new(),
            target: PaletteTarget::Workspace(Some(workspace.id.clone())),
        }));

        let env_label = |project: &Project| {
            self.environments
                .iter()
                .find(|e| e.id == project.environment_id)
                .map(|e| e.label.clone())
                .unwrap_or_default()
        };
        let mut threads: Vec<&ThreadShell> = self
            .threads
            .values()
            .filter(|thread| self.is_listed(thread))
            .collect();
        threads.sort_by(|a, b| {
            a.archived
                .cmp(&b.archived)
                .then(b.updated_at.cmp(&a.updated_at))
                .then(a.id.cmp(&b.id))
        });
        for thread in threads {
            let Some(project) = self.project(&thread.project_id) else {
                continue;
            };
            let mut subtitle = format!("{} · {}", project.name, env_label(project));
            if thread.archived {
                subtitle = format!("Archived · {subtitle}");
            }
            items.push(PaletteItem {
                group: PaletteGroup::Thread,
                title: thread.title.clone(),
                subtitle,
                hint: String::new(),
                target: PaletteTarget::Thread(thread.id.clone()),
            });
        }
        for project in self
            .projects
            .iter()
            .filter(|p| !p.archived && !self.is_scratch(p))
        {
            items.push(PaletteItem {
                group: PaletteGroup::Project,
                title: format!("New thread in {}", project.name),
                subtitle: env_label(project),
                hint: String::new(),
                target: PaletteTarget::NewThreadIn(project.id.clone()),
            });
        }
        items
    }

    /// Archives a thread (optimistically) and moves the selection to a neighbour; an archived
    /// task leaves you on the thread that started it.
    pub fn archive_thread(&mut self, id: &ThreadId, now: DateTime<Utc>) -> SelectionOutcome {
        if self.threads.get(id).is_none_or(|t| t.archived) {
            return SelectionOutcome::default();
        }
        let leaving = self.selected() == Some(id) && !self.show_archived;
        // Read before the thread changes: it drops out of the order.
        let next = leaving.then(|| self.neighbour_of(id, |_| true));
        if let Some(thread) = self.threads.get_mut(id) {
            thread.archived = true;
        }
        let mut outcome = if let Some(next) = next {
            let to = Destination::of(next, now);
            self.move_selection(to, OpenDraft::SetAside, Cause::User)
        } else {
            self.stay_on_thread(now)
        };
        outcome.commands.push(Command::ArchiveThread {
            thread_id: id.clone(),
        });
        outcome
    }

    // ---- diff panel ------------------------------------------------------------------

    pub fn diffs(&self) -> &diff::DiffPanelState {
        &self.diffs
    }

    pub fn diffs_mut(&mut self) -> &mut diff::DiffPanelState {
        &mut self.diffs
    }

    // ---- checkpoints -------------------------------------------------------------------

    /// Where "Edit from here" on this user message would rewind to, if it can: the provider
    /// rewinds conversations, nothing is running, and the thread kept a checkpoint for it.
    pub fn revert_point(&self, thread: &ThreadId, message: &ItemId) -> Option<&RevertPoint> {
        if !self.can_rewind(thread) {
            return None;
        }
        self.checkpoints.get(thread)?.reverts.get(message)
    }

    /// The thread's provider can rewind its conversation and no turn is running.
    fn can_rewind(&self, thread: &ThreadId) -> bool {
        let Some(shell) = self.threads.get(thread) else {
            return false;
        };
        // In a Terminal thread the CLI's own commands do this.
        if shell.activity.run_active || shell.has_pending_approval || self.runs_in_terminal(thread)
        {
            return false;
        }
        self.project(&shell.project_id)
            .map(|p| self.catalog_of_environment(&p.environment_id))
            .and_then(|catalog| catalog.instance(&shell.model.instance_id))
            .is_some_and(|instance| instance.supports_rollback)
    }

    /// The user chose "Edit from here" on a message: asks what to do with the files.
    pub fn begin_revert(&mut self, thread: &ThreadId, message: &ItemId) {
        let Some(point) = self.revert_point(thread, message).cloned() else {
            return;
        };
        let text = match self.transcript(thread).get(message).map(|i| &i.kind) {
            Some(ItemKind::UserMessage { text, .. }) => text.clone(),
            _ => return,
        };
        let can_restore_files = self
            .threads
            .get(thread)
            .is_some_and(|t| t.worktree_path.is_some());
        self.pending_revert = Some(PendingRevert {
            thread_id: thread.clone(),
            message_id: message.clone(),
            text,
            point,
            can_restore_files,
        });
    }

    pub fn pending_revert(&self) -> Option<&PendingRevert> {
        self.pending_revert.as_ref()
    }

    pub fn cancel_revert(&mut self) {
        self.pending_revert = None;
    }

    /// Confirms the question: the command that rewinds the thread, and the message goes back to
    /// the composer (after what is already typed there, as in T3).
    pub fn confirm_revert(&mut self, restore_files: bool) -> Option<Command> {
        let pending = self.pending_revert.take()?;
        if restore_files && !pending.files_enabled() {
            return None;
        }
        let current = self
            .drafts
            .get(&pending.thread_id)
            .cloned()
            .unwrap_or_default();
        let restored = match (current.is_empty(), pending.text.is_empty()) {
            (_, true) => current,
            (true, false) => pending.text.clone(),
            (false, false) => format!("{current}\n\n{}", pending.text),
        };
        self.drafts.insert(pending.thread_id.clone(), restored);
        Some(Command::RevertToTurn {
            thread_id: pending.thread_id,
            checkpoint_id: pending.point.checkpoint_id,
            scope_id: pending.point.scope_id,
            restore_files,
        })
    }

    // ---- questions ------------------------------------------------------------------

    /// The first unanswered question in the selected thread.
    /// The selected thread's first secret card still waiting for the user.
    pub fn pending_secret(&self) -> Option<&SecretCard> {
        let id = self.selected()?;
        self.transcripts
            .get(id)?
            .items()
            .iter()
            .find_map(|i| match &i.kind {
                ItemKind::SecretRequest(card) if card.status == SecretCardStatus::Pending => {
                    Some(card)
                }
                _ => None,
            })
    }

    /// Answers a pending secret card of the selected thread, closing it here at once (the
    /// server's update follows). `None` when it is not pending.
    pub fn answer_secret(&mut self, turn_item_id: &str, answer: SecretAnswer) -> Option<Command> {
        let thread_id = self.selected().cloned()?;
        let transcript = self.transcripts.get_mut(&thread_id)?;
        let item = transcript
            .items()
            .iter()
            .find(|i| {
                matches!(&i.kind, ItemKind::SecretRequest(card)
                    if card.turn_item_id == turn_item_id && card.status == SecretCardStatus::Pending)
            })
            .map(|i| i.id.clone())?;
        let status = match answer {
            SecretAnswer::Save(_) => SecretCardStatus::Saved,
            SecretAnswer::Decline => SecretCardStatus::Declined,
        };
        transcript.update_kind(&item, |kind| {
            if let ItemKind::SecretRequest(card) = kind {
                card.status = status;
            }
            true
        });
        Some(Command::AnswerSecret {
            thread_id,
            turn_item_id: turn_item_id.to_owned(),
            answer,
        })
    }

    /// Where signing in to `server` stands in the selected thread.
    pub fn mcp_sign_in_phase(&self, server: &str) -> McpSignInPhase {
        self.selected()
            .and_then(|id| self.mcp_sign_ins.get(&(id.clone(), server.to_owned())))
            .cloned()
            .unwrap_or_default()
    }

    /// The sign-in of the selected thread that waits for the address the browser ended on.
    pub fn pending_mcp_sign_in(&self) -> Option<McpSignInPrompt> {
        let thread_id = self.selected()?;
        self.transcripts
            .get(thread_id)?
            .items()
            .iter()
            .find_map(|item| {
                let ItemKind::McpSignIn(card) = &item.kind else {
                    return None;
                };
                match self
                    .mcp_sign_ins
                    .get(&(thread_id.clone(), card.server.clone()))?
                {
                    McpSignInPhase::AwaitingAddress {
                        authorization_url,
                        error,
                    } => Some(McpSignInPrompt {
                        server: card.server.clone(),
                        authorization_url: authorization_url.clone(),
                        error: error.clone(),
                        completing: false,
                    }),
                    McpSignInPhase::Completing { authorization_url } => Some(McpSignInPrompt {
                        server: card.server.clone(),
                        authorization_url: authorization_url.clone(),
                        error: None,
                        completing: true,
                    }),
                    _ => None,
                }
            })
    }

    /// Starts signing in to `server` for the selected thread. `None` unless it is waiting for
    /// the user (or failed before, so "Try again" works).
    pub fn start_mcp_sign_in(&mut self, server: &str) -> Option<Command> {
        let thread_id = self.selected().cloned()?;
        if !matches!(
            self.mcp_sign_in_phase(server),
            McpSignInPhase::Needed | McpSignInPhase::Failed(_)
        ) {
            return None;
        }
        self.mcp_sign_ins.insert(
            (thread_id.clone(), server.to_owned()),
            McpSignInPhase::Starting,
        );
        Some(Command::StartMcpSignIn {
            thread_id,
            server: server.to_owned(),
        })
    }

    /// Finishes signing in with the pasted address. `None` when the address is blank or no
    /// sign-in waits for one.
    pub fn complete_mcp_sign_in(&mut self, server: &str, address: &str) -> Option<Command> {
        let thread_id = self.selected().cloned()?;
        let callback_url = address.trim();
        if callback_url.is_empty() {
            return None;
        }
        let McpSignInPhase::AwaitingAddress {
            authorization_url, ..
        } = self.mcp_sign_in_phase(server)
        else {
            return None;
        };
        self.mcp_sign_ins.insert(
            (thread_id.clone(), server.to_owned()),
            McpSignInPhase::Completing { authorization_url },
        );
        Some(Command::CompleteMcpSignIn {
            thread_id,
            server: server.to_owned(),
            callback_url: callback_url.to_owned(),
        })
    }

    /// Closes the paste dialog; the card offers "Sign in" again.
    pub fn cancel_mcp_sign_in(&mut self, server: &str) {
        let Some(thread_id) = self.selected().cloned() else {
            return;
        };
        let key = (thread_id, server.to_owned());
        if matches!(
            self.mcp_sign_ins.get(&key),
            Some(McpSignInPhase::AwaitingAddress { .. })
        ) {
            self.mcp_sign_ins.remove(&key);
        }
    }

    /// The selected thread's first link card still waiting for the user.
    pub fn pending_link_request(&self) -> Option<&LinkCard> {
        let id = self.selected()?;
        self.transcripts
            .get(id)?
            .items()
            .iter()
            .find_map(|i| match &i.kind {
                ItemKind::LinkRequest(card) if card.status == LinkCardStatus::Pending => Some(card),
                _ => None,
            })
    }

    /// Answers a pending link card of the selected thread, closing it here at once (the server's
    /// update, with the outcome, follows). `None` when it is not pending.
    pub fn answer_link_request(
        &mut self,
        turn_item_id: &str,
        answer: LinkAnswer,
    ) -> Option<Command> {
        let thread_id = self.selected().cloned()?;
        let transcript = self.transcripts.get_mut(&thread_id)?;
        let item = transcript
            .items()
            .iter()
            .find(|i| {
                matches!(&i.kind, ItemKind::LinkRequest(card)
                    if card.turn_item_id == turn_item_id && card.status == LinkCardStatus::Pending)
            })
            .map(|i| i.id.clone())?;
        let status = match answer {
            LinkAnswer::Decline => LinkCardStatus::Declined,
            // Linked once the server says so; until then the card is just no longer asking.
            _ => LinkCardStatus::Cancelled,
        };
        transcript.update_kind(&item, |kind| {
            if let ItemKind::LinkRequest(card) = kind {
                card.status = status;
            }
            true
        });
        Some(Command::AnswerLinkRequest {
            thread_id,
            turn_item_id: turn_item_id.to_owned(),
            answer,
        })
    }

    pub fn pending_question(&self) -> Option<&TranscriptItem> {
        let id = self.selected()?;
        self.transcripts
            .get(id)?
            .items()
            .iter()
            .map(Arc::as_ref)
            .find(|i| {
                matches!(
                    i.kind,
                    ItemKind::Question {
                        state: QuestionState::Pending,
                        by_message: false,
                        unanswerable: None,
                        ..
                    }
                )
            })
    }

    pub fn question_draft(
        &self,
        request: &RequestId,
        question_id: &str,
    ) -> Option<&question::DraftAnswer> {
        self.question_drafts.get(request)?.get(question_id)
    }

    fn question_of(&self, request: &RequestId, question_id: &str) -> Option<Question> {
        self.pending_question_questions(request)?
            .into_iter()
            .find(|q| q.id == question_id)
    }

    pub fn toggle_question_option(&mut self, request: &RequestId, question_id: &str, value: &str) {
        let Some(q) = self.question_of(request, question_id) else {
            return;
        };
        let drafts = self.question_drafts.entry(request.clone()).or_default();
        let next = question::toggle_option(&q, drafts.get(question_id), value);
        drafts.insert(question_id.to_owned(), next);
    }

    /// An option picked in the timeline. A lone single-choice question is answered at once;
    /// anything else waits for Submit.
    pub fn pick_question_option(
        &mut self,
        request: &RequestId,
        question_id: &str,
        value: &str,
    ) -> Option<Command> {
        let lone = self
            .pending_question_questions(request)
            .is_some_and(|questions| question::answered_by_one_pick(&questions));
        if lone {
            // A second click on the same option must send it, not clear it.
            self.question_drafts.remove(request);
        }
        self.toggle_question_option(request, question_id, value);
        if lone {
            self.submit_question(request)
        } else {
            None
        }
    }

    pub fn set_question_custom(&mut self, request: &RequestId, question_id: &str, text: &str) {
        let Some(q) = self.question_of(request, question_id) else {
            return;
        };
        let drafts = self.question_drafts.entry(request.clone()).or_default();
        let next = question::set_custom_answer(&q, drafts.get(question_id), text);
        drafts.insert(question_id.to_owned(), next);
    }

    /// Whether every required question has an answer.
    pub fn question_ready(&self, request: &RequestId) -> bool {
        self.pending_question_questions(request)
            .is_some_and(|qs| question::build_answers(&qs, &self.drafts_of(request)).is_some())
    }

    fn drafts_of(&self, request: &RequestId) -> HashMap<String, question::DraftAnswer> {
        self.question_drafts
            .get(request)
            .cloned()
            .unwrap_or_default()
    }

    /// The thread a pending question was asked in: the open one, or a child of it.
    pub fn question_thread(&self, request: &RequestId) -> Option<ThreadId> {
        self.question_owner(request).map(|(thread, _)| thread)
    }

    fn pending_question_questions(&self, request: &RequestId) -> Option<Vec<Question>> {
        self.question_owner(request).map(|(_, questions)| questions)
    }

    /// The thread that asked a pending question (the open one, or a child of it), and what.
    fn question_owner(&self, request: &RequestId) -> Option<(ThreadId, Vec<Question>)> {
        self.answerable_items()
            .find_map(|(thread, item)| match &item.kind {
                ItemKind::Question {
                    request_id,
                    questions,
                    state: QuestionState::Pending,
                    ..
                } if request_id == request => Some((thread.clone(), questions.clone())),
                _ => None,
            })
    }

    /// Sends the answers (marking the question answered locally). `None` while a required
    /// question is unanswered.
    pub fn submit_question(&mut self, request: &RequestId) -> Option<Command> {
        let (thread_id, questions) = self.question_owner(request)?;
        let answers = question::build_answers(&questions, &self.drafts_of(request))?;
        let summary: Vec<(String, String)> = answers
            .iter()
            .map(|(id, answer)| {
                let header = questions
                    .iter()
                    .find(|q| &q.id == id)
                    .map_or(id.clone(), |q| q.header.clone());
                let text = match answer {
                    question::Answer::Single(s) => s.clone(),
                    question::Answer::Multi(list) => list.join(", "),
                };
                (header, text)
            })
            .collect();
        self.resolve_question(&thread_id, request, QuestionState::Answered, summary);
        Some(Command::RespondToQuestion {
            thread_id,
            request_id: request.clone(),
            answers,
        })
    }

    pub fn dismiss_question(&mut self, request: &RequestId) -> Option<Command> {
        let (thread_id, _) = self.question_owner(request)?;
        self.resolve_question(&thread_id, request, QuestionState::Dismissed, Vec::new());
        Some(Command::DismissQuestion {
            thread_id,
            request_id: request.clone(),
        })
    }

    fn resolve_question(
        &mut self,
        thread_id: &ThreadId,
        request: &RequestId,
        new_state: QuestionState,
        summary: Vec<(String, String)>,
    ) {
        self.question_drafts.remove(request);
        self.edit_request(thread_id, request, |kind| {
            if let ItemKind::Question { state, answers, .. } = kind {
                *state = new_state;
                answers.clone_from(&summary);
            }
        });
        self.sync_pending_approval(thread_id);
    }

    // ---- approvals -----------------------------------------------------------------

    /// The first unresolved approval in the selected thread.
    pub fn pending_approval(&self) -> Option<&TranscriptItem> {
        let id = self.selected()?;
        self.transcripts
            .get(id)?
            .items()
            .iter()
            .map(Arc::as_ref)
            .find(|i| {
                matches!(
                    i.kind,
                    ItemKind::Approval {
                        state: ApprovalState::Pending,
                        unanswerable: None,
                        ..
                    }
                )
            })
    }

    /// Resolves a pending approval of the open thread, or of a child of it, optimistically.
    pub fn respond_to_approval(
        &mut self,
        request: &RequestId,
        decision: ApprovalDecision,
    ) -> Option<Command> {
        let thread_id = self.answerable_items().find_map(|(thread, item)| {
            matches!(&item.kind, ItemKind::Approval { request_id, state: ApprovalState::Pending, .. } if request_id == request)
                .then(|| thread.clone())
        })?;
        self.edit_request(&thread_id, request, |kind| {
            if let ItemKind::Approval { state, .. } = kind {
                *state = ApprovalState::Resolved(decision);
            }
        });
        self.sync_pending_approval(&thread_id);
        Some(Command::RespondToApproval {
            thread_id,
            request_id: request.clone(),
            decision,
        })
    }
}

fn default_model() -> ModelSelection {
    ModelSelection::new(ProviderKind::Codex, ProviderKind::Codex.models()[0])
}

/// Where an image a message names by path is kept among the fetched previews.
pub fn markdown_image_key(thread_id: &ThreadId, source: &str) -> String {
    format!("markdown-image:{}:{source}", thread_id.as_str())
}

/// The key a picture of an `html_render` page is kept under: one per appearance, as the page
/// follows the app's theme.
pub fn html_render_key(attachment_id: &str, appearance: kiln_html::Appearance) -> String {
    format!("html-render:{}:{attachment_id}", appearance.as_str())
}

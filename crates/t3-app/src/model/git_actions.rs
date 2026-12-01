//! Git actions in the thread header: what the branch's status allows, and what a run is doing.
//!
//! The rules are T3's (`GitActionsControl.logic.ts`, `gitActions.ts`): which of Commit / Push /
//! Create PR are enabled and why not, the one-click action the button offers for the branch's
//! state, and the default-branch confirmation. The wire is read by [`crate::client`]; this
//! module has no I/O.

/// The three things the menu offers (T3's `GitActionMenuItem.id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKind {
    Commit,
    Push,
    PullRequest,
}

/// One stacked action (`GitStackedAction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitAction {
    Commit,
    Push,
    CreatePr,
    CommitPush,
    CommitPushPr,
}

impl GitAction {
    pub fn wire(self) -> &'static str {
        match self {
            GitAction::Commit => "commit",
            GitAction::Push => "push",
            GitAction::CreatePr => "create_pr",
            GitAction::CommitPush => "commit_push",
            GitAction::CommitPushPr => "commit_push_pr",
        }
    }

    pub fn from_wire(text: &str) -> Option<GitAction> {
        Some(match text {
            "commit" => GitAction::Commit,
            "push" => GitAction::Push,
            "create_pr" => GitAction::CreatePr,
            "commit_push" => GitAction::CommitPush,
            "commit_push_pr" => GitAction::CommitPushPr,
            _ => return None,
        })
    }

    pub fn commits(self) -> bool {
        matches!(
            self,
            GitAction::Commit | GitAction::CommitPush | GitAction::CommitPushPr
        )
    }
}

/// What to run: an action and how (`git.runStackedAction`'s input, less the identities).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRequest {
    pub action: GitAction,
    pub commit_message: Option<String>,
    /// Check out a new branch named from the commit first.
    pub feature_branch: bool,
    /// Only these files (`None`: all changes).
    pub file_paths: Option<Vec<String>>,
}

impl RunRequest {
    /// The action as it is: all changes, the current branch, a written message.
    pub fn plain(action: GitAction) -> Self {
        Self {
            action,
            commit_message: None,
            feature_branch: false,
            file_paths: None,
        }
    }
}

/// A changed file of the working tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitFile {
    pub path: String,
    pub insertions: u64,
    pub deletions: u64,
}

/// The open pull request the branch has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitPullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub open: bool,
}

/// A thread's folder as `vcs.refreshStatus` reports it (`VcsStatusResult`, the parts the control
/// reads).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitStatus {
    pub is_repo: bool,
    pub has_primary_remote: bool,
    pub is_default_ref: bool,
    pub branch: Option<String>,
    pub files: Vec<GitFile>,
    pub insertions: u64,
    pub deletions: u64,
    pub has_upstream: bool,
    pub ahead: u64,
    pub behind: u64,
    pub ahead_of_default: u64,
    pub pr: Option<GitPullRequest>,
    /// `sourceControlProvider` is GitHub: what the host's pull requests are called.
    pub github: bool,
    /// What the branch changes against `base_ref` (or, with none, the uncommitted changes).
    pub changes_base: Option<String>,
    pub changes_insertions: u64,
    pub changes_deletions: u64,
}

impl GitStatus {
    pub fn has_changes(&self) -> bool {
        !self.files.is_empty()
    }

    /// What this host calls a pull request: "PR".
    pub fn term(&self) -> &'static str {
        if self.github { "PR" } else { "change request" }
    }

    fn has_open_pr(&self) -> bool {
        self.pr.as_ref().is_some_and(|pr| pr.open)
    }

    fn ahead_of_default_or_ahead(&self) -> u64 {
        if self.ahead_of_default > 0 {
            self.ahead_of_default
        } else {
            self.ahead
        }
    }
}

/// One entry of the Git actions menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    pub kind: MenuKind,
    pub label: String,
    pub disabled: bool,
    /// Why it is disabled.
    pub reason: Option<String>,
}

impl MenuItem {
    /// The action it starts (the commit dialog opens first for Commit).
    pub fn action(&self) -> GitAction {
        match self.kind {
            MenuKind::Commit => GitAction::Commit,
            MenuKind::Push => GitAction::Push,
            MenuKind::PullRequest => GitAction::CreatePr,
        }
    }
}

/// `buildMenuItems` with `getMenuActionDisabledReason`.
pub fn menu_items(status: &GitStatus, busy: bool) -> Vec<MenuItem> {
    let term = status.term();
    let has_branch = status.branch.is_some();
    let has_remote = status.has_primary_remote;
    let behind = status.behind > 0;
    let can_push_without_upstream = has_remote && !status.has_upstream;
    let can_commit = !busy && status.has_changes();
    let can_push = !busy
        && has_branch
        && !behind
        && status.ahead > 0
        && (status.has_upstream || can_push_without_upstream);
    let can_create = !busy
        && has_branch
        && !status.has_open_pr()
        && status.ahead_of_default_or_ahead() > 0
        && !behind
        && (status.has_upstream || can_push_without_upstream);

    let reason = |text: String, disabled: bool| disabled.then_some(text);
    let busy_or = |text: String| {
        if busy {
            "Git action in progress.".to_owned()
        } else {
            text
        }
    };

    let commit = MenuItem {
        kind: MenuKind::Commit,
        label: "Commit".into(),
        disabled: !can_commit,
        reason: reason(
            busy_or("Worktree is clean. Make changes before committing.".into()),
            !can_commit,
        ),
    };
    if !has_remote {
        return vec![commit];
    }
    let push_reason = if !has_branch {
        "Detached HEAD: check out a branch before pushing."
    } else if behind {
        "Branch is behind upstream. Pull/rebase before pushing."
    } else if status.ahead == 0 {
        "No local commits to push."
    } else {
        "Push is currently unavailable."
    };
    let push = MenuItem {
        kind: MenuKind::Push,
        label: "Push".into(),
        disabled: !can_push,
        reason: reason(busy_or(push_reason.into()), !can_push),
    };
    if status.has_open_pr() {
        return vec![commit, push];
    }
    let pr_reason = if !has_branch {
        format!("Detached HEAD: check out a branch before creating a {term}.")
    } else if status.ahead_of_default_or_ahead() == 0 {
        format!("No local commits to include in a {term}.")
    } else if behind {
        format!("Branch is behind upstream. Pull/rebase before creating a {term}.")
    } else {
        format!("Create {term} is currently unavailable.")
    };
    let pull_request = MenuItem {
        kind: MenuKind::PullRequest,
        label: format!(
            "Create {}",
            if status.github {
                "PR"
            } else {
                "change request"
            }
        ),
        disabled: !can_create,
        reason: reason(busy_or(pr_reason), !can_create),
    };
    vec![commit, push, pull_request]
}

/// What the button's main click does (`GitQuickAction`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Quick {
    Run {
        label: String,
        action: GitAction,
    },
    Pull {
        label: String,
    },
    /// Nothing to do (or something in the way): the hint says why.
    Hint {
        label: String,
        hint: String,
    },
}

impl Quick {
    pub fn label(&self) -> &str {
        match self {
            Quick::Run { label, .. } | Quick::Pull { label } | Quick::Hint { label, .. } => label,
        }
    }

    pub fn is_disabled(&self) -> bool {
        matches!(self, Quick::Hint { .. })
    }
}

/// `resolveQuickAction`.
pub fn quick_action(status: &GitStatus, busy: bool) -> Quick {
    let term = status.term();
    let short = if status.github {
        "PR"
    } else {
        "change request"
    };
    let hint = |label: &str, hint: String| Quick::Hint {
        label: label.to_owned(),
        hint,
    };
    let run = |label: String, action| Quick::Run { label, action };
    if busy {
        return hint("Commit", "Git action in progress.".into());
    }
    let has_changes = status.has_changes();
    let open_pr = status.has_open_pr();
    let ahead = status.ahead > 0;
    let behind = status.behind > 0;
    let is_default = status.is_default_ref;
    if status.branch.is_none() {
        return hint(
            "Commit",
            format!("Create and checkout a ref before pushing or opening a {term}."),
        );
    }
    if has_changes {
        if behind || (!status.has_upstream && !status.has_primary_remote) {
            return run("Commit".into(), GitAction::Commit);
        }
        if open_pr || is_default {
            return run("Commit & push".into(), GitAction::CommitPush);
        }
        return run(format!("Commit, push & {short}"), GitAction::CommitPushPr);
    }
    if !status.has_upstream {
        if !status.has_primary_remote {
            return hint(
                "Publish repository",
                "Add an \"origin\" remote to publish this repository.".into(),
            );
        }
        if !ahead {
            return if open_pr {
                hint("Commit", "Branch is up to date. No action needed.".into())
            } else {
                hint("Push", "No local commits to push.".into())
            };
        }
        if open_pr || is_default {
            return run("Push".into(), GitAction::Push);
        }
        return run(format!("Push & create {short}"), GitAction::CreatePr);
    }
    if ahead && behind {
        return hint(
            "Sync ref",
            "Branch has diverged from upstream. Rebase/merge first.".into(),
        );
    }
    if behind {
        return Quick::Pull {
            label: "Pull".into(),
        };
    }
    if ahead {
        if open_pr || is_default {
            return run("Push".into(), GitAction::Push);
        }
        return run(format!("Push & create {short}"), GitAction::CreatePr);
    }
    if open_pr {
        return hint("Commit", "Branch is up to date. No action needed.".into());
    }
    if status.ahead_of_default_or_ahead() > 0 && !is_default {
        return run(format!("Create {short}"), GitAction::CreatePr);
    }
    hint("Commit", "Branch is up to date. No action needed.".into())
}

/// `requiresDefaultBranchConfirmation`: pushing to the default branch asks first.
pub fn requires_default_branch_confirmation(action: GitAction, is_default: bool) -> bool {
    is_default
        && matches!(
            action,
            GitAction::Push | GitAction::CreatePr | GitAction::CommitPush | GitAction::CommitPushPr
        )
}

/// The words of the default-branch dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultBranchCopy {
    pub title: String,
    pub description: String,
    pub continue_label: String,
}

/// `resolveDefaultBranchActionDialogCopy`.
pub fn default_branch_copy(
    action: GitAction,
    branch: &str,
    includes_commit: bool,
    github: bool,
) -> DefaultBranchCopy {
    let short = if github { "PR" } else { "change request" };
    let long = if github {
        "pull request"
    } else {
        "change request"
    };
    let tail =
        "You can continue on this ref or create a feature ref and run the same action there.";
    if matches!(action, GitAction::Push | GitAction::CommitPush) {
        return if includes_commit {
            DefaultBranchCopy {
                title: "Commit & push to default ref?".into(),
                description: format!(
                    "This action will commit and push changes on \"{branch}\". {tail}"
                ),
                continue_label: format!("Commit & push to {branch}"),
            }
        } else {
            DefaultBranchCopy {
                title: "Push to default ref?".into(),
                description: format!("This action will push local commits on \"{branch}\". {tail}"),
                continue_label: format!("Push to {branch}"),
            }
        };
    }
    if includes_commit {
        DefaultBranchCopy {
            title: format!("Commit, push & create {short} from default ref?"),
            description: format!(
                "This action will commit, push, and create a {long} on \"{branch}\". {tail}"
            ),
            continue_label: format!("Commit, push & create {short}"),
        }
    } else {
        DefaultBranchCopy {
            title: format!("Push & create {short} from default ref?"),
            description: format!(
                "This action will push local commits and create a {long} on \"{branch}\". {tail}"
            ),
            continue_label: format!("Push & create {short}"),
        }
    }
}

/// `resolveFeatureBranchUnavailableReason`: a feature branch is named from the commit message,
/// so the action must commit changes.
pub fn feature_branch_unavailable(
    action: GitAction,
    branch: &str,
    has_changes: bool,
) -> Option<String> {
    if !has_changes {
        return Some(format!(
            "There are no changes to commit, so a feature branch can't be named. Create a branch yourself or continue on {branch}."
        ));
    }
    if matches!(action, GitAction::Push | GitAction::CreatePr) {
        return Some(format!(
            "This action doesn't commit your changes, so a feature branch can't be named. Create a branch yourself or continue on {branch}."
        ));
    }
    None
}

/// What the toast's button does (`GitRunStackedActionToastCta`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cta {
    None,
    OpenPullRequest { label: String, url: String },
    Run { label: String, action: GitAction },
}

/// An outcome to show until dismissed: a finished action's toast, or why it failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitNotice {
    pub title: String,
    pub description: Option<String>,
    pub cta: Cta,
    pub failed: bool,
}

/// A finished action as the app needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitActionResult {
    pub notice: GitNotice,
    /// The feature branch the action checked out.
    pub created_branch: Option<String>,
}

/// What a running action is doing now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Running {
    pub action_id: String,
    pub label: String,
    /// The last line a commit hook printed.
    pub output: Option<String>,
}

/// One thread's git state in the model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadGit {
    pub status: Option<GitStatus>,
    pub running: Option<Running>,
    pub notice: Option<GitNotice>,
    /// When a success notice appeared: it goes away by itself ([`SUCCESS_VISIBLE`]).
    pub notice_at: Option<DateTime<Utc>>,
}

/// How long a success notice stays (`GIT_ACTION_SUCCESS_VISIBLE_MS`). A failure stays until
/// dismissed.
pub const SUCCESS_VISIBLE: chrono::Duration = chrono::Duration::seconds(10);

impl ThreadGit {
    pub fn busy(&self) -> bool {
        self.running.is_some()
    }
}

use chrono::{DateTime, Utc};

use super::{AppState, ApplyOutcome, Command, EnvironmentId, ProjectId, ThreadId};

impl AppState {
    /// A thread's git state: status, the running action, the last outcome.
    pub fn git(&self, thread: &ThreadId) -> Option<&ThreadGit> {
        self.git.get(thread)
    }

    /// Where a thread's git actions run: its worktree, else its project's folder.
    fn git_target(&self, thread: &ThreadId) -> Option<(EnvironmentId, ProjectId, String)> {
        let shell = self.threads.get(thread)?;
        let project = self.project(&shell.project_id)?;
        let cwd = shell
            .worktree_path
            .clone()
            .unwrap_or_else(|| project.workspace_root.clone());
        Some((project.environment_id.clone(), project.id.clone(), cwd))
    }

    /// Read the thread folder's git status again.
    pub fn load_git_status(&self, thread: &ThreadId) -> Option<Command> {
        let (environment_id, _, cwd) = self.git_target(thread)?;
        Some(Command::LoadGitStatus {
            thread_id: thread.clone(),
            environment_id,
            cwd,
        })
    }

    /// Start a git action. `None` while another one runs in this thread, or when the thread has
    /// no folder to run in.
    pub fn run_git_action(&mut self, thread: &ThreadId, request: RunRequest) -> Option<Command> {
        let (environment_id, project_id, cwd) = self.git_target(thread)?;
        let entry = self.git.entry(thread.clone()).or_default();
        if entry.busy() {
            return None;
        }
        let action_id = uuid::Uuid::new_v4().to_string();
        entry.notice = None;
        entry.running = Some(Running {
            action_id: action_id.clone(),
            label: "Starting source control action...".into(),
            output: None,
        });
        Some(Command::RunGitAction {
            thread_id: thread.clone(),
            environment_id,
            cwd,
            project_id,
            action_id,
            action: request.action,
            commit_message: request.commit_message.filter(|m| !m.trim().is_empty()),
            feature_branch: request.feature_branch,
            file_paths: request.file_paths,
        })
    }

    /// Fast-forward the branch to its upstream.
    pub fn pull_git_branch(&mut self, thread: &ThreadId) -> Option<Command> {
        let (environment_id, _, cwd) = self.git_target(thread)?;
        let entry = self.git.entry(thread.clone()).or_default();
        if entry.busy() {
            return None;
        }
        let action_id = uuid::Uuid::new_v4().to_string();
        entry.notice = None;
        entry.running = Some(Running {
            action_id: action_id.clone(),
            label: "Pulling latest changes...".into(),
            output: None,
        });
        Some(Command::PullGitBranch {
            thread_id: thread.clone(),
            environment_id,
            cwd,
            action_id,
        })
    }

    pub fn dismiss_git_notice(&mut self, thread: &ThreadId) {
        if let Some(entry) = self.git.get_mut(thread) {
            entry.notice = None;
            entry.notice_at = None;
        }
    }

    /// Drops the success notices that have been up long enough.
    pub fn expire_git_notices(&mut self, now: DateTime<Utc>) {
        for entry in self.git.values_mut() {
            if entry
                .notice_at
                .is_some_and(|at| now - at >= SUCCESS_VISIBLE)
            {
                entry.notice = None;
                entry.notice_at = None;
            }
        }
    }

    /// When the next success notice should go.
    pub fn git_notice_wake(&self) -> Option<DateTime<Utc>> {
        self.git
            .values()
            .filter_map(|g| g.notice_at)
            .map(|at| at + SUCCESS_VISIBLE)
            .min()
    }

    pub(super) fn finish_git_action(
        &mut self,
        thread: ThreadId,
        action_id: &str,
        result: Result<GitActionResult, String>,
        out: &mut ApplyOutcome,
    ) {
        let entry = self.git.entry(thread.clone()).or_default();
        if entry
            .running
            .as_ref()
            .is_some_and(|r| r.action_id != action_id)
        {
            return;
        }
        entry.running = None;
        match result {
            Ok(done) => {
                if let Some(branch) = done.created_branch {
                    out.git_branch_created = Some((thread.clone(), branch));
                }
                entry.notice = Some(done.notice);
                entry.notice_at = Some(Utc::now());
            }
            Err(message) => {
                entry.notice = Some(GitNotice {
                    title: "Action failed".into(),
                    description: Some(message),
                    cta: Cta::None,
                    failed: true,
                });
                entry.notice_at = None;
            }
        }
        // Whatever it did, the folder is not as the status said.
        out.git_refresh.push(thread);
    }

    /// The thread follows the branch an action made, when it still has the one it had.
    pub fn follow_created_branch(&self, thread: &ThreadId, branch: &str) -> Option<Command> {
        let current = self.threads.get(thread)?.branch.clone();
        (current.as_deref() != Some(branch)).then(|| Command::SetThreadBranch {
            thread_id: thread.clone(),
            branch: branch.to_owned(),
            expected: current,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature() -> GitStatus {
        GitStatus {
            is_repo: true,
            has_primary_remote: true,
            github: true,
            branch: Some("feature/x".into()),
            has_upstream: true,
            ..GitStatus::default()
        }
    }

    fn dirty(mut status: GitStatus) -> GitStatus {
        status.files = vec![GitFile {
            path: "a.txt".into(),
            insertions: 1,
            deletions: 0,
        }];
        status
    }

    fn labels(items: &[MenuItem]) -> Vec<(&str, bool)> {
        items
            .iter()
            .map(|i| (i.label.as_str(), i.disabled))
            .collect()
    }

    #[test]
    fn the_menu_enables_what_the_branch_can_do() {
        let clean = feature();
        assert_eq!(
            labels(&menu_items(&clean, false)),
            [("Commit", true), ("Push", true), ("Create PR", true)]
        );
        let ahead = GitStatus {
            ahead: 2,
            ahead_of_default: 2,
            ..dirty(feature())
        };
        assert_eq!(
            labels(&menu_items(&ahead, false)),
            [("Commit", false), ("Push", false), ("Create PR", false)]
        );
        // Busy turns everything off, with the reason.
        let busy = menu_items(&ahead, true);
        assert!(busy.iter().all(|i| i.disabled));
        assert_eq!(busy[0].reason.as_deref(), Some("Git action in progress."));
    }

    #[test]
    fn a_branch_with_a_pull_request_does_not_offer_another() {
        let status = GitStatus {
            ahead: 1,
            pr: Some(GitPullRequest {
                number: 3,
                title: "t".into(),
                url: "u".into(),
                open: true,
            }),
            ..feature()
        };
        let items = menu_items(&status, false);
        assert_eq!(items.len(), 2);
        assert!(!items[1].disabled);
    }

    #[test]
    fn without_a_remote_only_commit_is_offered() {
        let status = GitStatus {
            has_primary_remote: false,
            has_upstream: false,
            ..dirty(feature())
        };
        assert_eq!(labels(&menu_items(&status, false)), [("Commit", false)]);
    }

    #[test]
    fn disabled_entries_say_why() {
        let behind = GitStatus {
            ahead: 1,
            behind: 1,
            ..feature()
        };
        let items = menu_items(&behind, false);
        assert_eq!(
            items[1].reason.as_deref(),
            Some("Branch is behind upstream. Pull/rebase before pushing.")
        );
        assert_eq!(
            items[2].reason.as_deref(),
            Some("Branch is behind upstream. Pull/rebase before creating a PR.")
        );
        assert_eq!(
            items[0].reason.as_deref(),
            Some("Worktree is clean. Make changes before committing.")
        );
    }

    #[test]
    fn the_button_offers_the_next_step_for_the_branchs_state() {
        // Changes on a feature branch: the whole stack.
        assert_eq!(
            quick_action(&dirty(feature()), false),
            Quick::Run {
                label: "Commit, push & PR".into(),
                action: GitAction::CommitPushPr
            }
        );
        // Changes on the default branch: no pull request from it.
        let on_default = GitStatus {
            is_default_ref: true,
            ..dirty(feature())
        };
        assert_eq!(
            quick_action(&on_default, false),
            Quick::Run {
                label: "Commit & push".into(),
                action: GitAction::CommitPush
            }
        );
        // Commits not pushed, no pull request yet.
        let ahead = GitStatus {
            ahead: 1,
            ahead_of_default: 1,
            ..feature()
        };
        assert_eq!(
            quick_action(&ahead, false),
            Quick::Run {
                label: "Push & create PR".into(),
                action: GitAction::CreatePr
            }
        );
        // Pushed but no pull request.
        let pushed = GitStatus {
            ahead_of_default: 2,
            ..feature()
        };
        assert_eq!(
            quick_action(&pushed, false),
            Quick::Run {
                label: "Create PR".into(),
                action: GitAction::CreatePr
            }
        );
        // Behind: pull. Diverged: stop.
        let behind = GitStatus {
            behind: 1,
            ..feature()
        };
        assert_eq!(
            quick_action(&behind, false),
            Quick::Pull {
                label: "Pull".into()
            }
        );
        let diverged = GitStatus {
            ahead: 1,
            behind: 1,
            ..feature()
        };
        assert_eq!(quick_action(&diverged, false).label(), "Sync ref");
        assert!(quick_action(&diverged, false).is_disabled());
        // Nothing to do.
        assert!(quick_action(&feature(), false).is_disabled());
        assert!(quick_action(&dirty(feature()), true).is_disabled());
    }

    #[test]
    fn an_unpublished_branch_pushes_and_a_remoteless_one_commits() {
        let unpublished = GitStatus {
            has_upstream: false,
            ahead: 1,
            ahead_of_default: 1,
            ..feature()
        };
        assert_eq!(
            quick_action(&unpublished, false),
            Quick::Run {
                label: "Push & create PR".into(),
                action: GitAction::CreatePr
            }
        );
        let no_remote = GitStatus {
            has_primary_remote: false,
            has_upstream: false,
            ..dirty(feature())
        };
        assert_eq!(
            quick_action(&no_remote, false),
            Quick::Run {
                label: "Commit".into(),
                action: GitAction::Commit
            }
        );
    }

    #[test]
    fn a_host_that_is_not_github_has_change_requests() {
        let status = GitStatus {
            github: false,
            ..dirty(feature())
        };
        assert_eq!(
            quick_action(&status, false).label(),
            "Commit, push & change request"
        );
    }

    #[test]
    fn only_pushing_actions_ask_before_touching_the_default_branch() {
        assert!(!requires_default_branch_confirmation(
            GitAction::Commit,
            true
        ));
        assert!(requires_default_branch_confirmation(GitAction::Push, true));
        assert!(requires_default_branch_confirmation(
            GitAction::CommitPushPr,
            true
        ));
        assert!(!requires_default_branch_confirmation(
            GitAction::Push,
            false
        ));
    }

    #[test]
    fn the_default_branch_dialog_names_the_branch_and_the_action() {
        let copy = default_branch_copy(GitAction::CommitPush, "main", true, true);
        assert_eq!(copy.title, "Commit & push to default ref?");
        assert_eq!(copy.continue_label, "Commit & push to main");
        let copy = default_branch_copy(GitAction::CreatePr, "main", false, true);
        assert_eq!(copy.title, "Push & create PR from default ref?");
        assert!(copy.description.contains("pull request on \"main\""));
        let copy = default_branch_copy(GitAction::CommitPushPr, "main", true, false);
        assert_eq!(copy.continue_label, "Commit, push & create change request");
    }

    #[test]
    fn a_feature_branch_needs_changes_to_commit() {
        assert!(feature_branch_unavailable(GitAction::CommitPush, "main", false).is_some());
        assert!(feature_branch_unavailable(GitAction::Push, "main", true).is_some());
        assert_eq!(
            feature_branch_unavailable(GitAction::CommitPush, "main", true),
            None
        );
    }
}

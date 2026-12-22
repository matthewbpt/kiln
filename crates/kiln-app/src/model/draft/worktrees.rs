use std::path::Path;

use super::{AppState, Command, RefList, WorkspaceMode, comparable};
use crate::model::SessionStatus;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeSelection {
    pub branch: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeChoice {
    pub checkout: WorktreeSelection,
    pub threads: usize,
    pub running: bool,
    pub preparing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreePicker {
    pub choices: Vec<WorktreeChoice>,
    pub loading: bool,
    pub confirming: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct WorktreeRead {
    pub(super) visible: bool,
    refs: Vec<WorktreeSelection>,
    pending: Option<Pending>,
    error: Option<String>,
    listed: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Pending {
    id: uuid::Uuid,
    purpose: Purpose,
}

#[derive(Clone, Debug, PartialEq)]
enum Purpose {
    List(u64),
    Confirm(WorktreeSelection),
}

impl AppState {
    pub fn open_draft_worktrees(&mut self) -> Option<Command> {
        if !self
            .draft_workspace_options()
            .iter()
            .any(|o| o.mode == WorkspaceMode::ExistingWorktree)
        {
            return None;
        }
        self.read_draft_worktrees(true)
    }

    pub(super) fn read_draft_worktrees(&mut self, visible: bool) -> Option<Command> {
        let cwd = self.draft_project()?.workspace_root.clone();
        let draft = self.new_draft.as_mut()?;
        draft.worktree_read = Some(WorktreeRead {
            visible,
            refs: Vec::new(),
            pending: None,
            error: None,
            listed: false,
        });
        self.request_draft_worktrees(cwd, Purpose::List(0))
    }

    pub fn close_draft_worktrees(&mut self) -> Option<Command> {
        let draft = self.new_draft.as_mut()?;
        if !draft.worktree_read.as_ref()?.visible {
            return None;
        }
        draft.worktree_read = None;
        if draft.recheck_worktree {
            return self.read_draft_worktrees(false);
        }
        None
    }

    pub fn draft_worktrees_open(&self) -> bool {
        self.new_draft
            .as_ref()
            .and_then(|draft| draft.worktree_read.as_ref())
            .is_some_and(|read| read.visible)
    }

    pub fn draft_worktree_validation_error(&self) -> Option<&str> {
        let read = self.new_draft.as_ref()?.worktree_read.as_ref()?;
        (!read.visible).then_some(read.error.as_deref()).flatten()
    }

    pub fn draft_worktree_picker(&self, query: &str) -> Option<WorktreePicker> {
        let draft = self.new_draft.as_ref()?;
        let read = draft.worktree_read.as_ref().filter(|read| read.visible)?;
        let query = query.trim().to_lowercase();
        let pending = read.pending.as_ref().map(|pending| &pending.purpose);
        Some(WorktreePicker {
            choices: read
                .refs
                .iter()
                .filter(|_| read.listed)
                .filter(|pick| {
                    pick.branch.to_lowercase().contains(&query)
                        || pick.path.to_lowercase().contains(&query)
                })
                .map(|pick| self.worktree_choice(pick))
                .collect(),
            loading: matches!(pending, Some(Purpose::List(_))),
            confirming: matches!(pending, Some(Purpose::Confirm(_))),
            error: read.error.clone(),
        })
    }

    fn worktree_choice(&self, checkout: &WorktreeSelection) -> WorktreeChoice {
        let mut choice = WorktreeChoice {
            checkout: checkout.clone(),
            threads: 0,
            running: false,
            preparing: false,
        };
        if let Some(draft) = &self.new_draft {
            for thread in self.threads.values().filter(|thread| {
                self.project(&thread.project_id)
                    .is_some_and(|project| project.environment_id == draft.environment_id)
                    && thread
                        .worktree_path
                        .as_deref()
                        .is_some_and(|path| comparable(path) == comparable(&checkout.path))
            }) {
                choice.threads += 1;
                choice.preparing |= thread.activity.preparing;
                choice.running |= thread.activity.run_active
                    || matches!(
                        thread.session,
                        Some(SessionStatus::Starting | SessionStatus::Running)
                    );
            }
        }
        choice
    }

    pub fn pick_draft_worktree(&mut self, pick: &WorktreeSelection) -> Option<Command> {
        let draft = self.new_draft.as_ref()?;
        let read = draft.worktree_read.as_ref()?;
        if draft.launching.is_some()
            || !read.visible
            || !read.listed
            || !read.refs.contains(pick)
            || self.worktree_choice(pick).preparing
        {
            return None;
        }
        self.request_draft_worktrees(pick.path.clone(), Purpose::Confirm(pick.clone()))
    }

    fn request_draft_worktrees(&mut self, cwd: String, purpose: Purpose) -> Option<Command> {
        let draft = self.new_draft.as_mut()?;
        let read = draft.worktree_read.as_mut()?;
        let request_id = uuid::Uuid::new_v4();
        let (cursor, branch) = match &purpose {
            Purpose::List(cursor) => (*cursor, None),
            Purpose::Confirm(pick) => (0, Some(pick.branch.clone())),
        };
        read.error = None;
        read.pending = Some(Pending {
            id: request_id,
            purpose,
        });
        Some(Command::ReadDraftWorktrees {
            request_id,
            environment_id: draft.environment_id.clone(),
            cwd,
            cursor,
            branch,
        })
    }

    pub(in crate::model) fn apply_draft_worktrees(
        &mut self,
        request_id: uuid::Uuid,
        result: Result<RefList, String>,
    ) -> Option<Command> {
        let cwd = self.draft_project()?.workspace_root.clone();
        let draft = self.new_draft.as_mut()?;
        let read = draft.worktree_read.as_mut()?;
        if read.pending.as_ref()?.id != request_id {
            return None;
        }
        let pending = read.pending.take()?;
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                let message = match pending.purpose {
                    // With the picker shut this was the recheck that sending waits for.
                    Purpose::List(_) if !read.visible => format!(
                        "Could not list worktrees. Choose “Existing worktree…” again to retry. {error}"
                    ),
                    Purpose::List(_) => format!("Could not list worktrees. {error}"),
                    Purpose::Confirm(pick) => {
                        format!("Could not confirm worktree at {}. {error}", pick.path)
                    }
                };
                read.error = Some(message);
                return None;
            }
        };
        match pending.purpose {
            Purpose::List(cursor) => {
                let project_path = comparable(&cwd);
                read.refs
                    .extend(page.refs.into_iter().filter_map(|reference| {
                        let path = reference.worktree_path?;
                        let worktree_path = comparable(&path);
                        let contains_project = Path::new(&project_path).starts_with(&worktree_path);
                        (!reference.current && !reference.is_remote && !contains_project).then_some(
                            WorktreeSelection {
                                branch: reference.name,
                                path,
                            },
                        )
                    }));
                if let Some(next) = page.next_cursor.filter(|&next| next > cursor) {
                    return self.request_draft_worktrees(cwd, Purpose::List(next));
                }
                read.listed = true;
                draft.recheck_worktree = false;
                if draft
                    .existing_worktree
                    .as_ref()
                    .is_some_and(|pick| !read.refs.contains(pick))
                {
                    draft.existing_worktree = None;
                    draft.workspace = WorkspaceMode::CurrentCheckout;
                    draft.workspace_explicit = false;
                    draft.error = Some("The selected worktree is gone or its branch changed. Using Current checkout.".into());
                }
                if !read.visible {
                    draft.worktree_read = None;
                }
            }
            Purpose::Confirm(pick) => {
                if page.is_repo
                    && page
                        .refs
                        .iter()
                        .any(|r| r.name == pick.branch && r.current && !r.is_remote)
                    && !self.worktree_choice(&pick).preparing
                {
                    let draft = self.new_draft.as_mut()?;
                    draft.workspace = WorkspaceMode::ExistingWorktree;
                    draft.recheck_worktree = false;
                    draft.existing_worktree = Some(pick);
                    draft.workspace_explicit = true;
                    draft.worktree_read = None;
                    draft.error = None;
                } else {
                    let read = self.new_draft.as_mut()?.worktree_read.as_mut()?;
                    read.error = Some(format!(
                        "Worktree at {} disappeared, changed branches, or is still being set up. Pick another worktree or reopen the list.",
                        pick.path
                    ));
                }
            }
        }
        None
    }
}

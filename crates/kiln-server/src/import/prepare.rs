//! Turns a source thread's projection into one this server can hold (spec:
//! `fa800c2:docs/reference/import.md` §4). Pure: no I/O but the `path_exists` probe it is handed.
//!
//! What changes, and why:
//! - the project id (the thread may be mapped to a project that already exists here);
//! - paths, through the wizard's prefix map;
//! - anything that lives in a process or on another machine: provider sessions are dropped, a
//!   thread from another machine loses its native session refs and checkpoints, a worktree that
//!   does not exist here is dropped;
//! - work that was in flight at the source cannot finish here, so it is closed as interrupted.

use std::sync::Arc;

use kiln_protocol::import::{ApplyThreadInput, ImportNote, NoteKind, PathRemap};
use kiln_protocol::orchestration::{
    ItemStatus, NodeStatus, ProviderThreadStatus, ProviderTurnStatus, RunAttemptStatus, RunStatus,
    RuntimeRequestStatus, ThreadProjection, TurnItem,
};

pub(crate) struct Prepared {
    pub projection: ThreadProjection,
    pub notes: Vec<ImportNote>,
}

/// `path` with the first matching prefix of `map` replaced, matching whole segments only.
pub(crate) fn remap_path(path: &str, map: &[PathRemap]) -> String {
    for PathRemap { from, to } in map {
        let from = from.trim_end_matches('/');
        if from.is_empty() {
            continue;
        }
        if path == from {
            return to.clone();
        }
        if let Some(rest) = path.strip_prefix(from)
            && rest.starts_with('/')
        {
            return format!("{}{rest}", to.trim_end_matches('/'));
        }
    }
    path.to_owned()
}

pub(crate) fn prepare(
    mut p: ThreadProjection,
    input: &ApplyThreadInput,
    path_exists: impl Fn(&str) -> bool,
) -> Prepared {
    let mut notes = Vec::new();
    let map = &input.path_map;
    p.thread.project_id = input.target_project_id.clone();

    // Worktree: remapped, then dropped when it is not here.
    if let Some(path) = p.thread.worktree_path.take() {
        let mapped = remap_path(&path, map);
        if path_exists(&mapped) {
            p.thread.worktree_path = Some(mapped);
        } else {
            notes.push(ImportNote {
                kind: NoteKind::WorktreeDropped,
                detail: format!(
                    "{path} is not on this computer; \"{}\" uses its project's folder",
                    p.thread.title
                ),
            });
        }
    }

    // Provider sessions are processes of the source: none survives. Their threads stay as
    // history; on another machine the native conversation they name does not exist either.
    p.provider_sessions.clear();
    let mut dropped_native = 0usize;
    for provider_thread in &mut p.provider_threads {
        provider_thread.provider_session_id = None;
        if provider_thread.status == ProviderThreadStatus::Active {
            provider_thread.status = ProviderThreadStatus::Idle;
        }
        if !input.same_machine {
            dropped_native += usize::from(provider_thread.native_thread_ref.is_some());
            provider_thread.native_thread_ref = None;
            provider_thread.native_conversation_head_ref = None;
        }
    }
    if dropped_native > 0 {
        notes.push(ImportNote {
            kind: NoteKind::NativeSessionDropped,
            detail: format!(
                "\"{}\": the provider's session lives on the source; the next message starts a fresh one with the transcript",
                p.thread.title
            ),
        });
    }

    // Checkpoints are refs inside the source's repository.
    if input.same_machine {
        for scope in &mut p.checkpoint_scopes {
            scope.cwd = remap_path(&scope.cwd, map);
            scope.repository_path = scope.repository_path.take().map(|r| remap_path(&r, map));
        }
    } else if !p.checkpoint_scopes.is_empty() || !p.checkpoints.is_empty() {
        p.checkpoint_scopes.clear();
        p.checkpoints.clear();
        for run in &mut p.runs {
            run.checkpoint_id = None;
        }
        for node in &mut p.nodes {
            node.checkpoint_scope_id = None;
        }
        notes.push(ImportNote {
            kind: NoteKind::CheckpointsDropped,
            detail: format!(
                "\"{}\": its checkpoints are in the source's repository, so turns cannot be reverted",
                p.thread.title
            ),
        });
    }

    // In flight at the source: closed, not resumed.
    let closed_at = p.thread.updated_at;
    let mut interrupted = 0usize;
    for run in &mut p.runs {
        let next = match run.status {
            RunStatus::Queued => Some(RunStatus::Cancelled),
            RunStatus::Preparing
            | RunStatus::Starting
            | RunStatus::Running
            | RunStatus::Waiting => Some(RunStatus::Interrupted),
            _ => None,
        };
        if let Some(next) = next {
            interrupted += 1;
            run.status = next;
            run.completed_at.get_or_insert(closed_at);
        }
    }
    for attempt in &mut p.attempts {
        if matches!(
            attempt.status,
            RunAttemptStatus::Pending | RunAttemptStatus::Running
        ) {
            attempt.status = RunAttemptStatus::Interrupted;
            attempt.completed_at.get_or_insert(closed_at);
        }
    }
    for node in &mut p.nodes {
        if matches!(
            node.status,
            NodeStatus::Pending | NodeStatus::Running | NodeStatus::Waiting
        ) {
            node.status = NodeStatus::Interrupted;
            node.completed_at.get_or_insert(closed_at);
        }
    }
    for turn in &mut p.provider_turns {
        if matches!(
            turn.status,
            ProviderTurnStatus::Pending | ProviderTurnStatus::Running
        ) {
            turn.status = ProviderTurnStatus::Interrupted;
            turn.completed_at.get_or_insert(closed_at);
        }
    }
    for request in &mut p.runtime_requests {
        if request.status == RuntimeRequestStatus::Pending {
            request.status = RuntimeRequestStatus::Cancelled;
            request.resolved_at.get_or_insert(closed_at);
        }
    }
    for item in Arc::make_mut(&mut p.turn_items) {
        if let TurnItem::Known(known) = item
            && matches!(
                known.status,
                ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting
            )
        {
            let known = Arc::make_mut(known);
            known.status = ItemStatus::Interrupted;
            known.completed_at.get_or_insert(closed_at);
        }
    }
    if interrupted > 0 {
        notes.push(ImportNote {
            kind: NoteKind::RunsInterrupted,
            detail: format!(
                "\"{}\": {interrupted} unfinished turn(s) were closed as interrupted",
                p.thread.title
            ),
        });
    }

    Prepared {
        projection: p,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(from: &str, to: &str) -> Vec<PathRemap> {
        vec![PathRemap {
            from: from.into(),
            to: to.into(),
        }]
    }

    #[test]
    fn a_path_is_remapped_by_whole_segments() {
        let m = map("/Users/a/code", "/home/b/code");
        assert_eq!(remap_path("/Users/a/code", &m), "/home/b/code");
        assert_eq!(
            remap_path("/Users/a/code/app/src", &m),
            "/home/b/code/app/src"
        );
        // Not a segment boundary.
        assert_eq!(
            remap_path("/Users/a/code-old/app", &m),
            "/Users/a/code-old/app"
        );
        assert_eq!(remap_path("/elsewhere", &m), "/elsewhere");
    }

    #[test]
    fn a_trailing_slash_on_either_side_does_not_matter() {
        let m = map("/Users/a/code/", "/home/b/code/");
        assert_eq!(remap_path("/Users/a/code/x", &m), "/home/b/code/x");
    }
}

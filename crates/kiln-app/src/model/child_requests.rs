//! What the children of the open thread are waiting on the user for, answerable from the parent
//! (#169). T3 shows its children's approvals above the parent's composer
//! (`createChildThreadApprovalsAtom`); Kiln shows their blocking questions there too.
//!
//! Only threads that are waiting are read, and only their pending requests are kept: the UI asks
//! the backend to watch [`AppState::child_request_threads`], which answers with
//! [`Update::RequestsLoaded`](super::Update::RequestsLoaded).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{AppState, ItemKind, QuestionState, RequestId, ThreadId, ThreadShell, TranscriptItem};

/// A request of a child thread.
pub struct ChildRequest<'a> {
    pub thread: &'a ThreadId,
    /// The child's title.
    pub title: String,
    pub item: &'a TranscriptItem,
}

/// An approval, or a question the child is stopped on. A question it answers to by message is an
/// ordinary part of its conversation and stays there.
pub fn needs_the_user(item: &TranscriptItem) -> bool {
    item.is_pending_approval()
        || matches!(
            item.kind,
            ItemKind::Question {
                state: QuestionState::Pending,
                by_message: false,
                unanswerable: None,
                ..
            }
        )
}

fn request_id(item: &TranscriptItem) -> Option<&RequestId> {
    match &item.kind {
        ItemKind::Approval { request_id, .. } | ItemKind::Question { request_id, .. } => {
            Some(request_id)
        }
        _ => None,
    }
}

impl AppState {
    /// The descendants of the open thread that wait on the user: its subagents and side chats,
    /// and tasks linked environments delegated to them. A provider's own subagents ask on their
    /// parent thread, and a subagent whose run is over asks nothing (T3's `subagentRequest`).
    pub fn child_request_threads(&self) -> Vec<ThreadId> {
        let Some(open) = self.selected() else {
            return Vec::new();
        };
        let mut children = HashMap::<&ThreadId, Vec<&ThreadShell>>::new();
        for shell in self.threads.values() {
            let parent = if shell.lineage.subagent || shell.lineage.side_chat {
                shell.lineage.parent.as_ref()
            } else {
                self.task_parent(&shell.id).map(|parent| &parent.id)
            };
            if let Some(parent) = parent {
                children.entry(parent).or_default().push(shell);
            }
        }
        let mut seen = HashSet::from([open]);
        let mut pending = vec![open];
        let mut waiting = Vec::new();
        while let Some(parent) = pending.pop() {
            for shell in children.get(parent).into_iter().flatten() {
                if !seen.insert(&shell.id) {
                    continue;
                }
                pending.push(&shell.id);
                let asks = shell.activity.pending_request.is_some() || shell.has_pending_approval;
                let live = shell.lineage.side_chat
                    || (!shell.lineage.provider_created && shell.activity.run_active);
                if asks && live && !shell.archived && !self.is_linked(&shell.id) {
                    waiting.push(shell.id.clone());
                }
            }
        }
        waiting.sort();
        waiting
    }

    /// The requests to show in the open thread for its children, oldest first.
    pub fn child_requests(&self) -> Vec<ChildRequest<'_>> {
        let mut requests: Vec<_> = self
            .child_request_threads()
            .iter()
            .filter_map(|id| self.child_requests.get_key_value(id))
            .flat_map(|(thread, items)| {
                let title = self
                    .threads
                    .get(thread)
                    .map(|shell| super::tasks::display_title(shell.title.trim()))
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| "Subagent".into());
                items
                    .iter()
                    .filter(|item| needs_the_user(item))
                    .map(move |item| ChildRequest {
                        thread,
                        title: title.clone(),
                        item,
                    })
            })
            .collect();
        requests.sort_by_key(|request| request.item.created_at);
        requests
    }

    pub(super) fn set_child_requests(&mut self, thread: ThreadId, items: Vec<Arc<TranscriptItem>>) {
        if items.is_empty() {
            self.child_requests.remove(&thread);
        } else {
            self.child_requests.insert(thread, items);
        }
    }

    /// The items a request can be answered from: the open thread's, then its children's.
    pub(super) fn answerable_items(
        &self,
    ) -> impl Iterator<Item = (&ThreadId, &TranscriptItem)> + '_ {
        let open = self
            .selected()
            .and_then(|id| Some((id, self.transcripts.get(id)?)))
            .into_iter()
            .flat_map(|(id, transcript)| transcript.items().iter().map(move |item| (id, item)));
        // Only walked for a request the open thread does not have.
        let children = std::iter::once_with(|| self.child_requests())
            .flatten()
            .map(|request| (request.thread, request.item));
        open.map(|(id, item)| (id, item.as_ref())).chain(children)
    }

    /// Changes a request of `thread` wherever this client holds it.
    pub(super) fn edit_request(
        &mut self,
        thread: &ThreadId,
        request: &RequestId,
        edit: impl Fn(&mut ItemKind),
    ) {
        if let Some(transcript) = self.transcripts.get_mut(thread) {
            let item = transcript
                .items()
                .iter()
                .find(|item| request_id(item) == Some(request))
                .map(|item| item.id.clone());
            if let Some(item) = item {
                transcript.update_kind(&item, |kind| {
                    edit(kind);
                    true
                });
            }
        }
        for item in self.child_requests.get_mut(thread).into_iter().flatten() {
            if request_id(item) == Some(request) {
                edit(&mut Arc::make_mut(item).kind);
            }
        }
    }
}

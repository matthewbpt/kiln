//! The sidebar's local projection: projects and thread summaries kept current from
//! `orchestration.subscribeShell` (`fa800c2:docs/reference/orchestration.md` §4).

use std::collections::BTreeMap;

use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::orchestration::{
    ProjectShell, ShellLocation, ShellStreamItem, SubscribeShellInput, ThreadShell,
};

/// How current a projection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncStatus {
    /// No live stream: the data, if any, is what was last seen.
    #[default]
    Disconnected,
    /// A stream is open and still delivering the snapshot or replay.
    Synchronizing,
    /// Caught up; updates are live.
    Live,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ShellState {
    pub status: SyncStatus,
    /// The server sequence this state reflects; the resume cursor. `None` before any snapshot.
    pub cursor: Option<u64>,
    pub projects: BTreeMap<ProjectId, ProjectShell>,
    pub threads: BTreeMap<ThreadId, ThreadShell>,
    pub archived_threads: BTreeMap<ThreadId, ThreadShell>,
    /// Why the last stream failed, if it did.
    pub error: Option<String>,
}

/// What an item asks the subscription to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Continue,
    /// The server cannot resume from our cursor: forget it and subscribe again from scratch.
    ResubscribeFromScratch,
}

impl ShellState {
    /// The request to (re)open the stream: resumes from the cursor when there is one.
    pub fn subscribe_input(&self) -> SubscribeShellInput {
        SubscribeShellInput {
            after_sequence: self.cursor,
            request_completion_marker: Some(true),
            ..SubscribeShellInput::default()
        }
    }

    /// A stream opened: wait for its snapshot or replay.
    pub fn stream_opened(&mut self) {
        self.status = SyncStatus::Synchronizing;
        self.error = None;
    }

    /// The stream ended. Keeps the data and the cursor, so a reconnect can resume.
    pub fn stream_closed(&mut self, error: Option<String>) {
        self.status = SyncStatus::Disconnected;
        if error.is_some() {
            self.error = error;
        }
    }

    pub fn forget_cursor(&mut self) {
        self.cursor = None;
    }

    /// Whether `item` changed anything a reader could see is reported through [`Applied`] only for
    /// control flow; callers notify observers on every call.
    pub fn apply(&mut self, item: ShellStreamItem) -> Applied {
        match item {
            ShellStreamItem::Snapshot {
                snapshot,
                resolved_repository_identity_roots: Some(resolved),
            } if self.cursor.is_some() => {
                // Enrichment: the server follows the authoritative snapshot with one that has
                // empty thread lists and only newly resolved repository identities. It must not
                // replace anything (`mergeShellSnapshotProjects` in the TS client).
                for next in &snapshot.projects {
                    if let Some(known) = self.projects.get_mut(&next.id)
                        && known.workspace_root == next.workspace_root
                        && (resolved.contains(&known.workspace_root)
                            || known
                                .repository_identity
                                .as_ref()
                                .is_none_or(|i| i.is_none()))
                        && matches!(next.repository_identity, Some(Some(_)))
                    {
                        known.repository_identity = next.repository_identity.clone();
                    }
                }
            }
            ShellStreamItem::Snapshot { snapshot, .. } => {
                // A snapshot replaces everything, whatever the cursor was.
                self.cursor = Some(snapshot.snapshot_sequence);
                self.projects = snapshot
                    .projects
                    .into_iter()
                    .map(|p| (p.id.clone(), p))
                    .collect();
                self.threads = snapshot
                    .threads
                    .into_iter()
                    .map(|t| (t.id.clone(), t))
                    .collect();
                self.archived_threads = snapshot
                    .archived_threads
                    .into_iter()
                    .map(|t| (t.id.clone(), t))
                    .collect();
            }
            ShellStreamItem::Synchronized => self.status = SyncStatus::Live,
            ShellStreamItem::SnapshotRequired => return Applied::ResubscribeFromScratch,
            ShellStreamItem::ProjectUpdated { sequence, project } => {
                if self.advance(sequence) {
                    self.projects.insert(project.id.clone(), *project);
                }
            }
            ShellStreamItem::ProjectRemoved {
                sequence,
                project_id,
            } => {
                if self.advance(sequence) {
                    self.projects.remove(&project_id);
                }
            }
            ShellStreamItem::ThreadUpdated {
                sequence,
                location,
                thread,
            } => {
                if self.advance(sequence) {
                    let id = thread.id.clone();
                    let (keep, other) = self.locations(location);
                    other.remove(&id);
                    keep.insert(id, *thread);
                }
            }
            ShellStreamItem::ThreadRemoved {
                sequence,
                location,
                thread_id,
            } => {
                if self.advance(sequence) {
                    self.locations(location).0.remove(&thread_id);
                }
            }
        }
        Applied::Continue
    }

    /// Takes a sequence into account; `false` for one already applied (a duplicate).
    fn advance(&mut self, sequence: u64) -> bool {
        if self.cursor.is_some_and(|cursor| sequence <= cursor) {
            return false;
        }
        self.cursor = Some(sequence);
        true
    }

    /// `(the map for location, the other map)`.
    fn locations(
        &mut self,
        location: ShellLocation,
    ) -> (
        &mut BTreeMap<ThreadId, ThreadShell>,
        &mut BTreeMap<ThreadId, ThreadShell>,
    ) {
        match location {
            ShellLocation::Active => (&mut self.threads, &mut self.archived_threads),
            ShellLocation::Archive => (&mut self.archived_threads, &mut self.threads),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn frames() -> Vec<Value> {
        let text = include_str!("../../../docs/reference/fixtures/ws/mobile-session.json");
        serde_json::from_str::<Vec<Value>>(text)
            .unwrap()
            .into_iter()
            .map(|entry| entry["frame"].clone())
            .collect()
    }

    fn items() -> Vec<ShellStreamItem> {
        frames()[11]["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| serde_json::from_value(v.clone()).unwrap())
            .collect()
    }

    fn snapshot_state() -> ShellState {
        let mut state = ShellState::default();
        state.stream_opened();
        for item in items() {
            state.apply(item);
        }
        state
    }

    /// A thread-updated item built from the fixture's thread, with another title.
    fn thread_update(sequence: u64, location: &str, title: &str) -> ShellStreamItem {
        let mut thread =
            serde_json::to_value(snapshot_state().threads.values().next().unwrap()).unwrap();
        thread["title"] = json!(title);
        serde_json::from_value(json!({
            "kind": "thread.updated", "sequence": sequence, "location": location, "thread": thread
        }))
        .unwrap()
    }

    #[test]
    fn the_real_snapshot_and_marker_make_the_state_live() {
        let state = snapshot_state();
        assert_eq!(state.status, SyncStatus::Live);
        assert_eq!(state.cursor, Some(0));
        assert_eq!(state.projects.len(), 1);
        assert_eq!(state.threads.len(), 1);
    }

    #[test]
    fn updates_advance_the_cursor_and_duplicates_are_dropped() {
        let mut state = snapshot_state();
        state.apply(thread_update(3, "active", "renamed"));
        assert_eq!(state.cursor, Some(3));
        assert_eq!(state.threads.values().next().unwrap().title, "renamed");
        // A replayed older or equal sequence changes nothing.
        state.apply(thread_update(3, "active", "stale"));
        state.apply(thread_update(2, "active", "stale"));
        assert_eq!(state.threads.values().next().unwrap().title, "renamed");
        assert_eq!(state.cursor, Some(3));
    }

    #[test]
    fn archiving_moves_a_thread_between_lists() {
        let mut state = snapshot_state();
        state.apply(thread_update(1, "archive", "t"));
        assert!(state.threads.is_empty());
        assert_eq!(state.archived_threads.len(), 1);
        state.apply(thread_update(2, "active", "t"));
        assert_eq!(state.threads.len(), 1);
        assert!(state.archived_threads.is_empty());
        let id = state.threads.keys().next().unwrap().clone();
        state.apply(ShellStreamItem::ThreadRemoved {
            sequence: 3,
            location: ShellLocation::Active,
            thread_id: id,
        });
        assert!(state.threads.is_empty());
    }

    #[test]
    fn a_resume_asks_after_the_cursor_and_keeps_data_while_disconnected() {
        let mut state = snapshot_state();
        state.apply(thread_update(7, "active", "t"));
        state.stream_closed(Some("socket closed".into()));
        assert_eq!(state.status, SyncStatus::Disconnected);
        assert_eq!(state.threads.len(), 1, "stale data stays visible");
        let input = state.subscribe_input();
        assert_eq!(input.after_sequence, Some(7));
        assert_eq!(input.request_completion_marker, Some(true));
        assert_eq!(input.http_snapshot_fallback, None);
    }

    #[test]
    fn a_snapshot_after_a_resume_replaces_everything() {
        let mut state = snapshot_state();
        state.apply(thread_update(9, "active", "t"));
        state.stream_closed(None);
        state.stream_opened();
        // The server could not replay and sent a fresh snapshot with a lower sequence.
        for item in items() {
            state.apply(item);
        }
        assert_eq!(state.cursor, Some(0));
        assert_eq!(state.status, SyncStatus::Live);
        assert_eq!(
            state.threads.values().next().unwrap().title,
            snapshot_state().threads.values().next().unwrap().title
        );
    }

    #[test]
    fn snapshot_required_means_resubscribe_without_a_cursor() {
        let mut state = snapshot_state();
        assert_eq!(
            state.apply(ShellStreamItem::SnapshotRequired),
            Applied::ResubscribeFromScratch
        );
        state.forget_cursor();
        assert_eq!(state.subscribe_input().after_sequence, None);
    }

    /// The server's "enrichment" snapshot: empty thread lists, only newly resolved identities.
    fn enrichment(identity: Value) -> ShellStreamItem {
        let mut project =
            serde_json::to_value(snapshot_state().projects.values().next().unwrap()).unwrap();
        project["repositoryIdentity"] = identity;
        let root = project["workspaceRoot"].clone();
        serde_json::from_value(json!({
            "kind": "snapshot",
            "snapshot": {
                "schemaVersion": 1, "snapshotSequence": 0,
                "threads": [], "archivedThreads": [], "projects": [project],
            },
            "resolvedRepositoryIdentityRoots": [root],
        }))
        .unwrap()
    }

    #[test]
    fn an_enrichment_snapshot_merges_identities_without_wiping_threads() {
        let mut state = snapshot_state();
        state.apply(thread_update(3, "active", "live"));
        let identity = json!({"canonicalKey": "github.com/acme/app", "locator": {"source": "git-remote", "remoteName": "origin", "remoteUrl": "https://github.com/acme/app"}});
        state.apply(enrichment(identity.clone()));
        assert_eq!(state.threads.len(), 1, "threads survive");
        assert_eq!(state.threads.values().next().unwrap().title, "live");
        assert_eq!(state.cursor, Some(3), "the cursor does not move");
        assert_eq!(
            state.projects.values().next().unwrap().repository_identity,
            Some(Some(identity))
        );
    }
}

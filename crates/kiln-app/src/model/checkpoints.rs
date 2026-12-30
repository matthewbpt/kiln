//! Checkpoints as the UI uses them: which turns have a diff, and where a thread can be rewound
//! to ("Edit from here" on a user message). The server derives nothing for the client; this is
//! T3's `deriveThreadCheckpointSummaries` / `deriveRevertTurnCountByUserMessageId` over the
//! thread projection (see `client::map::checkpoints`).

use std::collections::HashMap;

use super::{ItemId, ThreadId};

/// A place a thread can be rewound to: just before a user message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevertPoint {
    /// The turn count the thread keeps (0: back to its start).
    pub turn: u64,
    pub checkpoint_id: String,
    pub scope_id: String,
    /// The checkpoint has a snapshot of the files, so "revert files too" can restore them.
    pub files_restorable: bool,
}

/// What one thread's checkpoints offer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadCheckpoints {
    /// The turns that have a diff, in order. After a rewind they have gaps (1, 3): turn counts
    /// are run ordinals, which keep growing.
    pub turns: Vec<u64>,
    /// Rewind points by the id of the user message they sit before.
    pub reverts: HashMap<ItemId, RevertPoint>,
}

/// The user asked to edit from a message: what the confirmation shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRevert {
    pub thread_id: ThreadId,
    /// The message that returns to the composer.
    pub message_id: ItemId,
    pub text: String,
    pub point: RevertPoint,
    /// The thread works in a worktree of its own, the only place the server restores files.
    pub can_restore_files: bool,
}

impl PendingRevert {
    pub fn title(&self) -> &'static str {
        "Edit from here?"
    }

    pub fn description(&self) -> &'static str {
        "Rewind chat to before this message. Your prompt returns to the composer. \u{201c}Revert files too\u{201d} also undoes your own edits."
    }

    /// "Revert files too" needs a snapshot to restore from and a worktree it may overwrite.
    pub fn files_enabled(&self) -> bool {
        self.can_restore_files && self.point.files_restorable
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    use super::*;
    use crate::model::{
        AppState, Catalog, Command, ConnectionState, Environment, EnvironmentId, EnvironmentKind,
        ItemKind, ModelSelection, ProjectId, ProviderKind, RuntimeMode, Snapshot, ThreadShell,
        TranscriptItem, Update,
    };

    fn shell(worktree: Option<&str>) -> ThreadShell {
        let now = Utc.timestamp_opt(1_790_000_000, 0).unwrap();
        ThreadShell {
            id: ThreadId::new("t1"),
            project_id: ProjectId::new("p"),
            title: "t1".into(),
            session: None,
            has_pending_approval: false,
            last_error: None,
            created_at: now,
            updated_at: now,
            branch: None,
            worktree_path: worktree.map(str::to_owned),
            model: ModelSelection::new(ProviderKind::ClaudeAgent, "haiku"),
            runtime_mode: RuntimeMode::FullAccess,
            archived: false,
            activity: Default::default(),
            pull_requests: Default::default(),
            issues: Default::default(),
            lineage: Default::default(),
        }
    }

    fn point(files_restorable: bool) -> RevertPoint {
        RevertPoint {
            turn: 1,
            checkpoint_id: "checkpoint:x:name:1".into(),
            scope_id: "checkpoint-scope:x".into(),
            files_restorable,
        }
    }

    /// A thread with one user message that can be rewound to `point`, on a provider that does
    /// (or does not) rewind conversations.
    fn state(rewinds: bool, worktree: Option<&str>, point: RevertPoint) -> AppState {
        let mut s = AppState::default();
        let environment = EnvironmentId::new("e");
        s.apply(Update::Snapshot(Snapshot {
            environments: vec![Environment {
                id: environment.clone(),
                label: "e".into(),
                kind: EnvironmentKind::Local,
                connection: ConnectionState::Connected,
                scratch_root: None,
                pull_request_watch: false,
                pull_request_checks: false,
                telegram: false,
                terminal_threads: None,
                scheduled_tasks: Default::default(),
            }],
            projects: vec![crate::model::Project {
                id: ProjectId::new("p"),
                environment_id: environment.clone(),
                name: "p".into(),
                workspace_root: "/p".into(),
                archived: false,
                repository_key: None,
                repository_name: None,
                repository_at_root: false,
                default_workspace: None,
                pinned: false,
                settings: Default::default(),
            }],
            threads: vec![shell(worktree)],
            transcripts: vec![(
                ThreadId::new("t1"),
                vec![std::sync::Arc::new(TranscriptItem {
                    turn: Default::default(),
                    id: ItemId::new("m1"),
                    created_at: Utc.timestamp_opt(1_790_000_000, 0).unwrap(),
                    kind: ItemKind::UserMessage {
                        text: "fix the build".into(),
                        attachments: Vec::new(),
                        context: Vec::new(),
                    },
                })],
            )],
            ..Default::default()
        }));
        s.apply(Update::ProvidersUpdated {
            environment_id: environment,
            catalog: Catalog::from_wire(&[json!({
                "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
                "models": [{"slug": "haiku", "name": "Haiku"}],
                "supportsConversationRollback": rewinds,
            })]),
        });
        s.apply(Update::Checkpoints {
            thread_id: ThreadId::new("t1"),
            checkpoints: ThreadCheckpoints {
                turns: vec![1],
                reverts: [(ItemId::new("m1"), point)].into(),
            },
        });
        s
    }

    fn ids() -> (ThreadId, ItemId) {
        (ThreadId::new("t1"), ItemId::new("m1"))
    }

    #[test]
    fn only_a_provider_that_rewinds_conversations_offers_edit_from_here() {
        let (thread, message) = ids();
        assert!(
            state(true, None, point(true))
                .revert_point(&thread, &message)
                .is_some()
        );
        assert!(
            state(false, None, point(true))
                .revert_point(&thread, &message)
                .is_none()
        );
    }

    #[test]
    fn a_running_turn_blocks_edit_from_here() {
        let (thread, message) = ids();
        let mut s = state(true, None, point(true));
        let mut running = shell(None);
        running.activity.run_active = true;
        s.apply(Update::ThreadUpserted(running));
        assert!(s.revert_point(&thread, &message).is_none());
    }

    /// The server refuses it there: the CLI holds the conversation.
    #[test]
    fn a_terminal_thread_does_not_offer_edit_from_here() {
        let (thread, message) = ids();
        let mut s = state(true, None, point(true));
        s.apply(Update::SurfaceLoaded {
            thread_id: thread.clone(),
            surface: Some(crate::model::Surface::Terminal),
        });
        assert!(s.revert_point(&thread, &message).is_none());
        s.begin_revert(&thread, &message);
        assert!(s.pending_revert().is_none());
    }

    #[test]
    fn confirming_rewinds_and_returns_the_message_to_the_composer() {
        let (thread, message) = ids();
        let mut s = state(true, Some("/wt"), point(true));
        s.begin_revert(&thread, &message);
        let pending = s.pending_revert().unwrap();
        assert_eq!(pending.text, "fix the build");
        assert!(pending.files_enabled());

        let command = s.confirm_revert(true).unwrap();
        assert_eq!(
            command,
            Command::RevertToTurn {
                thread_id: thread.clone(),
                checkpoint_id: "checkpoint:x:name:1".into(),
                scope_id: "checkpoint-scope:x".into(),
                restore_files: true,
            }
        );
        assert!(s.pending_revert().is_none());
        s.go_to(&thread);
        assert_eq!(s.draft(), "fix the build");
    }

    #[test]
    fn the_message_goes_after_what_is_already_typed() {
        let (thread, message) = ids();
        let mut s = state(true, None, point(true));
        s.go_to(&thread);
        s.set_draft("also run the tests");
        s.begin_revert(&thread, &message);
        s.confirm_revert(false).unwrap();
        assert_eq!(s.draft(), "also run the tests\n\nfix the build");
    }

    #[test]
    fn files_can_only_come_back_from_a_snapshot_in_the_threads_own_worktree() {
        let (thread, message) = ids();
        // No worktree of its own: the server refuses to restore files into the shared checkout.
        let mut shared = state(true, None, point(true));
        shared.begin_revert(&thread, &message);
        assert!(!shared.pending_revert().unwrap().files_enabled());
        assert!(shared.confirm_revert(true).is_none());
        // A worktree but no snapshot to restore from.
        let mut unsnapped = state(true, Some("/wt"), point(false));
        unsnapped.begin_revert(&thread, &message);
        assert!(!unsnapped.pending_revert().unwrap().files_enabled());
        // Keeping the changes is always possible.
        let mut keep = state(true, None, point(false));
        keep.begin_revert(&thread, &message);
        assert!(matches!(
            keep.confirm_revert(false),
            Some(Command::RevertToTurn {
                restore_files: false,
                ..
            })
        ));
    }

    #[test]
    fn cancelling_changes_nothing() {
        let (thread, message) = ids();
        let mut s = state(true, Some("/wt"), point(true));
        s.begin_revert(&thread, &message);
        s.cancel_revert();
        assert!(s.pending_revert().is_none());
        s.go_to(&thread);
        assert_eq!(s.draft(), "");
    }
}

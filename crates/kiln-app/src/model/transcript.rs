//! One thread's transcript: ordered items with upsert-by-id.

use std::collections::HashMap;
use std::sync::Arc;

use super::types::{ItemId, ItemKind, TranscriptItem};

/// How a transcript changed, so a virtualized list can splice instead of
/// re-measuring everything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptChange {
    /// Everything replaced.
    Reset,
    /// A new item at this index.
    Inserted(usize),
    /// The item at this index changed in place.
    Updated(usize),
}

#[derive(Clone, Debug, Default)]
pub struct Transcript {
    items: Vec<Arc<TranscriptItem>>,
    index: HashMap<ItemId, usize>,
}

impl Transcript {
    pub fn new(items: Vec<Arc<TranscriptItem>>) -> Self {
        let mut transcript = Self::default();
        for item in items {
            transcript.upsert(item);
        }
        transcript
    }

    pub fn items(&self) -> &[Arc<TranscriptItem>] {
        &self.items
    }

    pub fn get(&self, id: &ItemId) -> Option<&TranscriptItem> {
        self.index.get(id).map(|&ix| self.items[ix].as_ref())
    }

    /// Replaces the item with the same id in place, or appends it.
    pub fn upsert(&mut self, item: impl Into<Arc<TranscriptItem>>) -> TranscriptChange {
        let mut item = item.into();
        match self.index.get(&item.id) {
            Some(&ix) => {
                if let (
                    ItemKind::UserMessage {
                        attachments: shown, ..
                    },
                    ItemKind::UserMessage {
                        attachments: incoming,
                        ..
                    },
                ) = (&self.items[ix].kind, &item.kind)
                    && shown.iter().any(|attachment| attachment.local.is_some())
                    && incoming.iter().any(|attachment| attachment.local.is_none())
                    && let ItemKind::UserMessage {
                        attachments: incoming,
                        ..
                    } = &mut Arc::make_mut(&mut item).kind
                {
                    super::attachments::carry_local_bytes(shown, incoming);
                }
                self.items[ix] = item;
                TranscriptChange::Updated(ix)
            }
            None => {
                let ix = self.items.len();
                self.index.insert(item.id.clone(), ix);
                self.items.push(item);
                TranscriptChange::Inserted(ix)
            }
        }
    }

    /// Takes an item out.
    pub fn remove(&mut self, id: &ItemId) -> Option<Arc<TranscriptItem>> {
        let ix = self.index.remove(id)?;
        let item = self.items.remove(ix);
        for later in self.index.values_mut().filter(|later| **later > ix) {
            *later -= 1;
        }
        Some(item)
    }

    /// Appends streamed text to an assistant message. Unknown ids and
    /// non-assistant items are ignored.
    pub fn append_assistant_delta(&mut self, id: &ItemId, delta: &str) -> Option<TranscriptChange> {
        let &ix = self.index.get(id)?;
        let item = &mut self.items[ix];
        if !matches!(item.kind, ItemKind::AssistantMessage { .. }) {
            return None;
        }
        match &mut Arc::make_mut(item).kind {
            ItemKind::AssistantMessage { markdown, .. } => {
                markdown.push_str(delta);
                Some(TranscriptChange::Updated(ix))
            }
            _ => unreachable!("checked the item kind before editing"),
        }
    }

    pub fn update_kind(
        &mut self,
        id: &ItemId,
        edit: impl FnOnce(&mut ItemKind) -> bool,
    ) -> Option<TranscriptChange> {
        let &ix = self.index.get(id)?;
        edit(&mut Arc::make_mut(&mut self.items[ix]).kind).then_some(TranscriptChange::Updated(ix))
    }

    /// Whether the agent waits on the user (an approval or a question).
    pub fn has_pending_approval(&self) -> bool {
        self.items.iter().any(|item| item.is_awaiting_user())
    }
}

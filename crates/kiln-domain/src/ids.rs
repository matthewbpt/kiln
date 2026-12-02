/// The only source of randomness the core needs: unique suffixes for event ids.
///
/// Derived ids (runs, attempts, root nodes, user turn items) come from
/// `kiln_protocol::ids` and never use this.
pub trait IdSource {
    /// A fresh uuid-shaped string.
    fn uuid(&mut self) -> String;
}

/// Counts up from 1: `00000000-0000-4000-8000-000000000001`. For tests and replays.
#[derive(Clone, Debug, Default)]
pub struct SequentialIds(u64);

impl SequentialIds {
    pub fn new() -> Self {
        Self::default()
    }
}

impl IdSource for SequentialIds {
    fn uuid(&mut self) -> String {
        self.0 += 1;
        format!("00000000-0000-4000-8000-{:012}", self.0)
    }
}

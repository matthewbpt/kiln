use t3_protocol::orchestration::ThreadProjection;
use t3_protocol::time::Timestamp;

use crate::{Caps, IdSource, Plan, Rejection};

/// What a provider adapter reports about a turn.
#[derive(Clone, Debug, PartialEq)]
pub enum ProviderInput {}

#[derive(Clone, Debug, PartialEq)]
pub enum TurnOutcome {}

pub fn ingest(
    _input: &ProviderInput,
    _thread: &ThreadProjection,
    _caps: &Caps,
    _now: Timestamp,
    _ids: &mut dyn IdSource,
) -> Result<Plan, Rejection> {
    Ok(Plan::default())
}

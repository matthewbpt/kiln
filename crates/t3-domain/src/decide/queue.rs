use t3_protocol::ids::RunId;
use t3_protocol::orchestration::Command;

use crate::ctx::Ctx;
use crate::Rejection;

pub(crate) fn start_next_queued(_: &mut Ctx) {}
pub(super) fn cancel(_: &mut Ctx, _: &RunId) -> Result<(), Rejection> {
    Err(Rejection::Unsupported("queued-run.cancel".into()))
}
pub(super) fn start(_: &mut Ctx, _: &RunId) -> Result<(), Rejection> {
    Err(Rejection::Unsupported("queued-run.start".into()))
}
pub(super) fn edit(_: &mut Ctx, _: &Command) -> Result<(), Rejection> {
    Err(Rejection::Unsupported("queued-run.edit".into()))
}
pub(super) fn resume(_: &mut Ctx) -> Result<(), Rejection> {
    Err(Rejection::Unsupported("queue.resume".into()))
}
pub(super) fn cancel_all_queued(_: &mut Ctx) {}

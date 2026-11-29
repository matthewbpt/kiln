use t3_protocol::ids::RunId;
use t3_protocol::orchestration::Command;

use crate::ctx::Ctx;
use crate::Rejection;

pub(super) fn interrupt(_: &mut Ctx, _: &RunId, _: Option<&str>, _: bool) -> Result<(), Rejection> {
    Err(Rejection::Unsupported("run.interrupt".into()))
}
pub(super) fn stop(_: &mut Ctx, _: Option<&str>) -> Result<(), Rejection> {
    Err(Rejection::Unsupported("thread.stop".into()))
}
pub(super) fn respond(_: &mut Ctx, _: &Command) -> Result<(), Rejection> {
    Err(Rejection::Unsupported("runtime-request.respond".into()))
}
pub(super) fn interrupt_active_turns(_: &mut Ctx) {}

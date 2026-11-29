use t3_protocol::orchestration::MessageDispatch;

use crate::ctx::Ctx;
use crate::Rejection;

pub(super) fn dispatch(_ctx: &mut Ctx, _message: &MessageDispatch) -> Result<(), Rejection> {
    Err(Rejection::Unsupported("message.dispatch".into()))
}

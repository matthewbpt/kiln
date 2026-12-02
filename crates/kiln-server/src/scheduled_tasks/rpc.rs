//! The `scheduledTasks.*` methods (`ws.ts`). Every failure is a `ScheduledTaskError`.

use futures::StreamExt;
use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::ScheduledTaskId;
use kiln_protocol::scheduled_task::{
    IdInput, ListResult, MIN_INTERVAL_MS, MutationResult, ScheduledTaskError, SetEnabledInput,
    UpsertInput, UpsertSchedule,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::service::ScheduledTaskService;
use crate::rpc::{Registry, RpcContext, RpcError, RpcResult};

fn failure(error: ScheduledTaskError) -> RpcError {
    RpcError::Fail(serde_json::to_value(error).unwrap_or(Value::Null))
}

/// Webhook URLs start agents: only an operate-scoped session sees them.
fn visible(ctx: &RpcContext, mut result: ListResult) -> ListResult {
    if !ctx.session.has_scope(AuthScope::OrchestrationOperate) {
        for task in &mut result.tasks {
            task.webhook = None;
        }
    }
    result
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeliveriesInput {
    id: ScheduledTaskId,
    #[allow(dead_code)]
    accept_any_outcome: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeliveryInput {
    id: ScheduledTaskId,
    #[allow(dead_code)]
    delivery_id: String,
}

pub(crate) fn register(registry: &mut Registry, service: &ScheduledTaskService) {
    let s = service.clone();
    registry.register_stream(
        "scheduledTasks.subscribe",
        AuthScope::OrchestrationRead,
        move |ctx, _: Value| {
            s.subscribe().map(move |listed| match listed {
                Ok(result) => Ok(visible(&ctx, result)),
                Err(error) => Err(failure(error)),
            })
        },
    );

    let s = service.clone();
    registry.register_unary(
        "scheduledTasks.upsert",
        AuthScope::OrchestrationOperate,
        move |_, input: UpsertInput| {
            let s = s.clone();
            async move {
                // T3 decodes this bound with the payload, so a short interval is a defect, not a
                // `ScheduledTaskError`.
                if let UpsertSchedule::Interval { every_ms } = &input.schedule
                    && *every_ms < MIN_INTERVAL_MS
                {
                    return Err(RpcError::Die(json!(format!(
                        "Expected a value greater than or equal to {MIN_INTERVAL_MS}\n  at [\"schedule\"][\"everyMs\"]"
                    ))));
                }
                s.upsert(input).await.map_err(failure)
            }
        },
    );

    let s = service.clone();
    registry.register_unary(
        "scheduledTasks.setEnabled",
        AuthScope::OrchestrationOperate,
        move |_, input: SetEnabledInput| {
            let s = s.clone();
            async move { s.set_enabled(input).await.map_err(failure) }
        },
    );

    let s = service.clone();
    registry.register_unary(
        "scheduledTasks.delete",
        AuthScope::OrchestrationOperate,
        move |_, input: IdInput| {
            let s = s.clone();
            async move { s.delete(&input.id).await.map_err(failure) }
        },
    );

    let s = service.clone();
    registry.register_unary(
        "scheduledTasks.runNow",
        AuthScope::OrchestrationOperate,
        move |_, input: IdInput| {
            let s = s.clone();
            async move {
                let outcome = s.run_now(&input.id).await.map_err(failure)?;
                Ok(MutationResult { task: outcome.task })
            }
        },
    );

    let s = service.clone();
    registry.register_unary(
        "scheduledTasks.rotateWebhookToken",
        AuthScope::OrchestrationOperate,
        move |_, input: IdInput| {
            let s = s.clone();
            async move { s.rotate_webhook_token(&input.id).await.map_err(failure) }
        },
    );

    // Nothing receives webhook requests here, so there is never a delivery to show.
    let s = service.clone();
    registry.register_unary(
        "scheduledTasks.listWebhookDeliveries",
        AuthScope::OrchestrationOperate,
        move |_, input: DeliveriesInput| {
            let s = s.clone();
            async move {
                s.list().await.map_err(failure)?;
                let _ = &input.id;
                RpcResult::Ok(json!({"deliveries": []}))
            }
        },
    );

    let s = service.clone();
    registry.register_unary(
        "scheduledTasks.getWebhookDelivery",
        AuthScope::OrchestrationOperate,
        move |_, input: DeliveryInput| {
            let _ = &s;
            async move {
                Err::<Value, _>(failure(ScheduledTaskError::new(
                    "Webhook delivery not found.",
                    Some(input.id),
                )))
            }
        },
    );
}

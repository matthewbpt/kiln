//! Secrets the user gives an agent through `request_secret`'s private card (`SecretRequests.ts`).
//!
//! A value never reaches the thread: the card (`secret_request.record`) learns only its status.
//! Answers wait here, in memory, until the asking call takes them: as a one-use `secretRef`, or
//! written to an owner-only file its commands can read (`delivery: "file"`). Nothing is kept on
//! disk except those files.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kiln_protocol::ids::{ThreadId, TurnItemId};
use kiln_protocol::orchestration::{
    Command, SecretRequestItem, SecretRequestStatus, TurnItem, TurnItemBody,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::orchestrator::Orchestrator;
use kiln_protocol::auth::AuthScope;

use crate::rpc::{Registry, RpcError};

const REF_PREFIX: &str = "secret-ref:";

/// The values of one answered card: one per field, or one unnamed (`None`).
type Values = Vec<(Option<String>, String)>;

pub(crate) struct SecretRequests {
    files_dir: PathBuf,
    answers: Mutex<HashMap<(String, String), Values>>,
    refs: Mutex<HashMap<String, String>>,
}

/// `SecretRequestError` (`packages/contracts/src/secretRequest.ts`), by `reason`.
fn error(reason: &str) -> RpcError {
    RpcError::Fail(json!({"_tag": "SecretRequestError", "reason": reason}))
}

impl SecretRequests {
    pub fn new(home: &Path) -> Self {
        Self {
            files_dir: home.join("secrets").join("files"),
            answers: Mutex::default(),
            refs: Mutex::default(),
        }
    }

    /// Holds a card's answer for the call that asked.
    fn hold(&self, thread: &str, item: &str, values: Values) {
        self.answers
            .lock()
            .unwrap()
            .insert((thread.to_owned(), item.to_owned()), values);
    }

    fn drop_answer(&self, thread: &str, item: &str) {
        self.answers
            .lock()
            .unwrap()
            .remove(&(thread.to_owned(), item.to_owned()));
    }

    /// The answer to a saved card, once: the asking call takes it.
    pub fn take(&self, thread: &str, item: &str) -> Option<Values> {
        self.answers
            .lock()
            .unwrap()
            .remove(&(thread.to_owned(), item.to_owned()))
    }

    /// A one-use reference to `value` (`secret-ref:<32 hex>`).
    pub fn issue_ref(&self, value: String) -> String {
        let reference = format!("{REF_PREFIX}{}", uuid::Uuid::new_v4().simple());
        self.refs.lock().unwrap().insert(reference.clone(), value);
        reference
    }

    /// Writes `value` to a new owner-only file (`0600` in a `0700` folder) and returns its path.
    pub fn write_file(&self, value: &str) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(&self.files_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&self.files_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let file = self
            .files_dir
            .join(uuid::Uuid::new_v4().simple().to_string());
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(&file)?.write_all(value.as_bytes())?;
        Ok(file)
    }
}

/// `SecretRequestAnswerInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnswerInput {
    thread_id: ThreadId,
    turn_item_id: TurnItemId,
    answer: Value,
}

/// The card `turn_item_id` of `thread`, with its run.
pub(crate) fn card(
    projection: &kiln_protocol::orchestration::ThreadProjection,
    turn_item_id: &str,
) -> Option<(
    kiln_protocol::orchestration::KnownTurnItem,
    SecretRequestItem,
)> {
    projection
        .turn_items
        .iter()
        .filter_map(TurnItem::known)
        .find(|item| item.id.as_str() == turn_item_id)
        .and_then(|item| match &item.body {
            TurnItemBody::SecretRequest(card) => Some((item.clone(), card.clone())),
            _ => None,
        })
}

/// A `secret_request.record` for `card` with a new status.
pub(crate) fn record(
    command_id: String,
    thread_id: &ThreadId,
    item: &kiln_protocol::orchestration::KnownTurnItem,
    card: &SecretRequestItem,
    status: SecretRequestStatus,
) -> Command {
    Command::SecretRequestRecord {
        command_id: command_id.into(),
        thread_id: thread_id.clone(),
        run_id: item.run_id.clone().expect("cards belong to runs"),
        node_id: item.node_id.clone().expect("cards belong to runs"),
        turn_item_id: item.id.clone(),
        label: card.label.clone(),
        reason: card.reason.clone(),
        url: card.url.clone(),
        placeholder: card.placeholder.clone(),
        delivery: card.delivery.clone(),
        fields: card.fields.clone(),
        secret_status: status,
    }
}

/// The values an answer gives a card, or `None` when it does not answer exactly its fields
/// (`answerValues`).
fn answer_values(card: &SecretRequestItem, answer: &Value) -> Option<Values> {
    let filled = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(String::from)
    };
    match &card.fields {
        None => Some(vec![(None, filled(&answer["secret"])?)]),
        Some(fields) => {
            let values = answer["values"].as_object()?;
            if values.len() != fields.len() {
                return None;
            }
            fields
                .iter()
                .map(|field| Some((Some(field.name.clone()), filled(values.get(&field.name)?)?)))
                .collect()
        }
    }
}

async fn answer(orchestrator: &Orchestrator, input: AnswerInput) -> Result<Value, RpcError> {
    let secrets = &orchestrator.inner.secrets;
    let thread = input.thread_id;
    let item_id = input.turn_item_id.as_str().to_owned();
    let projection = orchestrator
        .projection(&thread)
        .await
        .map_err(|_| error("load_failed"))?
        .ok_or_else(|| error("not_found"))?;
    let (item, card) = card(&projection, &item_id).ok_or_else(|| error("not_found"))?;
    let Some(run_id) = item.run_id.clone() else {
        return Err(error("not_found"));
    };
    if card.secret_status != SecretRequestStatus::Pending {
        return Err(error("already_answered"));
    }
    let run_live = projection
        .runs
        .iter()
        .find(|run| run.id == run_id)
        .is_some_and(crate::effects::run_is_open);
    if !run_live {
        return Err(error("agent_stopped"));
    }
    let values = match input.answer["type"].as_str() {
        Some("decline") => None,
        Some("save") => {
            Some(answer_values(&card, &input.answer).ok_or_else(|| error("fields_mismatch"))?)
        }
        Some("reference") => return Err(error("reference_unreadable")),
        _ => return Err(RpcError::defect("Unknown secret request answer.")),
    };
    let status = if values.is_some() {
        SecretRequestStatus::Saved
    } else {
        SecretRequestStatus::Declined
    };
    let saved = values.is_some();
    if let Some(values) = values {
        secrets.hold(thread.as_str(), &item_id, values);
    }
    let status_name = if saved { "saved" } else { "declined" };
    let command = record(
        format!("secret-request:{item_id}:{status_name}"),
        &thread,
        &item,
        &card,
        status,
    );
    if orchestrator.dispatch(command).await.is_err() {
        secrets.drop_answer(thread.as_str(), &item_id);
        return Err(error("record_failed"));
    }
    if saved {
        // The asking call may have closed the card meanwhile: then no one takes the values.
        let recorded = orchestrator
            .projection(&thread)
            .await
            .ok()
            .flatten()
            .and_then(|p| card_status(&p, &item_id));
        if recorded != Some(SecretRequestStatus::Saved) {
            secrets.drop_answer(thread.as_str(), &item_id);
            return Err(error("agent_stopped"));
        }
    }
    Ok(Value::Null)
}

pub(crate) fn card_status(
    projection: &kiln_protocol::orchestration::ThreadProjection,
    turn_item_id: &str,
) -> Option<SecretRequestStatus> {
    card(projection, turn_item_id).map(|(_, card)| card.secret_status)
}

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
    let o = orchestrator.clone();
    registry.register_unary(
        "secrets.answerRequest",
        AuthScope::OrchestrationOperate,
        move |_, input: AnswerInput| {
            let o = o.clone();
            async move { answer(&o, input).await }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_file_is_new_and_owner_only() {
        let home = tempfile::tempdir().unwrap();
        let secrets = SecretRequests::new(home.path());
        let file = secrets.write_file("hunter2").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hunter2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(file.parent().unwrap()), 0o700);
        }
        assert_ne!(secrets.write_file("other").unwrap(), file);
    }

    #[test]
    fn an_answer_must_fill_exactly_the_cards_fields() {
        let card = |fields: Option<Value>| SecretRequestItem {
            label: "Login".into(),
            reason: "r".into(),
            url: None,
            placeholder: None,
            delivery: None,
            fields: fields.map(|f| serde_json::from_value(f).unwrap()),
            secret_status: SecretRequestStatus::Pending,
        };
        let single = card(None);
        assert_eq!(
            answer_values(&single, &json!({"type": "save", "secret": " tok "})),
            Some(vec![(None, "tok".into())])
        );
        assert_eq!(
            answer_values(&single, &json!({"type": "save", "secret": "  "})),
            None
        );
        let pair = card(Some(
            json!([{"name": "email", "label": "Email", "secret": false},
                                     {"name": "password", "label": "Password"}]),
        ));
        assert_eq!(
            answer_values(
                &pair,
                &json!({"type": "save", "values": {"email": "a@b.c", "password": "pw"}})
            ),
            Some(vec![
                (Some("email".into()), "a@b.c".into()),
                (Some("password".into()), "pw".into())
            ])
        );
        assert_eq!(
            answer_values(
                &pair,
                &json!({"type": "save", "values": {"email": "a@b.c"}})
            ),
            None
        );
        assert_eq!(
            answer_values(&pair, &json!({"type": "save", "secret": "x"})),
            None
        );
    }
}

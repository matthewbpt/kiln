use kiln_protocol::ids::CommandId;

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// The command id was already recorded as rejected; retrying it fails the same way.
    #[error("command {command_id} was previously rejected: {error}")]
    CommandPreviouslyRejected {
        command_id: CommandId,
        error: String,
    },
    /// The command id belongs to a different aggregate than the retry names.
    #[error("command id {command_id} is already used for {existing_kind} {existing_id}")]
    CommandIdConflict {
        command_id: CommandId,
        existing_kind: String,
        existing_id: String,
    },
    /// A stored row does not decode (or the database is newer than this build).
    #[error("corrupt store: {0}")]
    Corrupt(String),
}

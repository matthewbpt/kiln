/// Errors a provider adapter reports to its caller.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("{driver} does not support {operation}")]
    Unsupported {
        driver: &'static str,
        operation: &'static str,
    },
    #[error("provider turn {0} is not the active turn")]
    NoActiveTurn(String),
    #[error("a provider turn is already running")]
    TurnInProgress,
    #[error("unknown runtime request {0}")]
    UnknownRuntimeRequest(String),
    #[error("failed to start the provider process: {0}")]
    Spawn(String),
    /// The provider is installed but not signed in (`requiresSignIn` in the TS adapters).
    #[error("{0}")]
    SignInRequired(String),
    #[error("provider protocol error: {0}")]
    Protocol(String),
    /// An MCP sign-in step failed. The text is safe to show: it never carries URLs, codes or
    /// tokens (`ProviderMcpSignInError.detail`).
    #[error("{0}")]
    McpSignIn(String),
    #[error("the provider session has closed")]
    SessionClosed,
}

pub type Result<T> = std::result::Result<T, ProviderError>;

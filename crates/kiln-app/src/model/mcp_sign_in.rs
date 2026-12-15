//! The "Sign in to <server>" card (`system_notice` with `mcpSignIn`, MSI1) and where the user is
//! in signing in. The card is the server's notice; the progress is only the app's, kept per
//! thread and server so every card for that server settles together.

/// A `system_notice` turn item that names an MCP server needing a sign-in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpSignInCard {
    pub server: String,
}

/// Where the sign-in of one server stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum McpSignInPhase {
    /// Not started: the card offers "Sign in".
    #[default]
    Needed,
    /// `provider.mcpSignIn.start` is out.
    Starting,
    /// The browser was sent to `authorization_url`; the user may paste the address it ended on.
    /// `error` is why the last paste did not work.
    AwaitingAddress {
        authorization_url: String,
        error: Option<String>,
    },
    /// `provider.mcpSignIn.complete` is out.
    Completing {
        authorization_url: String,
    },
    SignedIn,
    /// Starting failed; the card offers "Try again".
    Failed(String),
}

impl McpSignInCard {
    pub fn title(&self) -> String {
        format!("Sign in to {}", self.server)
    }

    /// The quiet row the card settles into.
    pub fn signed_in_line(&self) -> String {
        format!("Signed in to {}", self.server)
    }
}

/// The dialog's view of a sign-in that waits for the pasted address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpSignInPrompt {
    pub server: String,
    pub authorization_url: String,
    pub error: Option<String>,
    pub completing: bool,
}

//! MCP server status and sign-in helpers for the Claude session (`ClaudeAdapterV2.ts`
//! `announceMcpSignIns`, `mcpSignIn`).

use serde_json::Value;

/// One entry of `system/init` `mcp_servers` or of the `mcp_status` reply's `mcpServers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct McpStatus {
    pub name: String,
    pub status: String,
    pub scope: Option<String>,
}

impl McpStatus {
    /// Every claude.ai connector the user never connected reports `needs-auth` too; those are
    /// not theirs to sign in to from a thread.
    fn is_claude_ai_connector(&self) -> bool {
        self.scope.as_deref() == Some("claudeai") || self.name.starts_with("claude.ai ")
    }

    pub fn needs_sign_in(&self) -> bool {
        self.status == "needs-auth" && !self.is_claude_ai_connector()
    }

    /// Worth asking again for: its status may still settle into one that needs a sign-in.
    pub fn may_still_settle(&self) -> bool {
        self.status == "pending" && !self.is_claude_ai_connector()
    }
}

/// The statuses in `list` (an array of `{name, status, scope?}`); entries without a name are skipped.
pub(super) fn parse_statuses(list: &Value) -> Vec<McpStatus> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(McpStatus {
                name: entry["name"].as_str()?.to_owned(),
                status: entry["status"].as_str().unwrap_or_default().to_owned(),
                scope: entry["scope"].as_str().map(String::from),
            })
        })
        .collect()
}

/// A URL copied from an address bar, which can hide its `http://` (`pastedUrl`).
pub(super) fn pasted_url(value: &str) -> Option<String> {
    let pasted = value.trim();
    let has_scheme = pasted.split_once("://").is_some_and(|(scheme, _)| {
        let mut chars = scheme.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    let full = if has_scheme {
        pasted.to_owned()
    } else {
        format!("http://{pasted}")
    };
    url::Url::parse(&full).ok().map(|url| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_pasted_address_may_lack_its_scheme() {
        assert_eq!(
            pasted_url(" localhost:8080/cb?code=1 ").as_deref(),
            Some("http://localhost:8080/cb?code=1")
        );
        assert_eq!(
            pasted_url("https://a.example/cb?x=1").as_deref(),
            Some("https://a.example/cb?x=1")
        );
        assert_eq!(pasted_url("not an address"), None);
        assert_eq!(pasted_url(""), None);
    }

    #[test]
    fn claude_ai_connectors_never_need_a_sign_in_from_a_thread() {
        let list = json!([
            {"name": "linear", "status": "needs-auth"},
            {"name": "claude.ai Gmail", "status": "needs-auth"},
            {"name": "other", "status": "needs-auth", "scope": "claudeai"},
            {"name": "files", "status": "connected"},
            {"status": "needs-auth"},
        ]);
        let needing: Vec<_> = parse_statuses(&list)
            .into_iter()
            .filter(McpStatus::needs_sign_in)
            .map(|s| s.name)
            .collect();
        assert_eq!(needing, ["linear"]);
    }
}

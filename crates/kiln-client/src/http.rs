//! Small helpers for the environment HTTP routes shared by pairing and connecting.

use kiln_protocol::http::ORCHESTRATION_PROTOCOL_VERSION;
use kiln_protocol::server_config::ExecutionEnvironmentDescriptor;

/// An origin with a trailing slash, so routes can be appended.
pub(crate) fn base_url(origin: &str) -> String {
    if origin.ends_with('/') {
        origin.to_owned()
    } else {
        format!("{origin}/")
    }
}

/// `http(s)://host/` → `ws(s)://host/`.
pub(crate) fn ws_base_url(http_base: &str) -> String {
    if let Some(rest) = http_base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_base.to_owned()
    }
}

/// Clients need a server that speaks orchestration protocol 2; an absent version means 1.
pub(crate) fn check_descriptor(
    descriptor: &ExecutionEnvironmentDescriptor,
) -> Result<(), IncompatibleServer> {
    let version = descriptor.orchestration_protocol_version.unwrap_or(1);
    if version == ORCHESTRATION_PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(IncompatibleServer { version })
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "the server speaks orchestration protocol {version}, this client needs {}",
    ORCHESTRATION_PROTOCOL_VERSION
)]
pub struct IncompatibleServer {
    pub version: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_urls() {
        assert_eq!(base_url("http://h:1"), "http://h:1/");
        assert_eq!(base_url("http://h:1/"), "http://h:1/");
        assert_eq!(ws_base_url("https://h/"), "wss://h/");
        assert_eq!(ws_base_url("http://h:1/"), "ws://h:1/");
    }
}

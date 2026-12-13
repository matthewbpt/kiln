//! T3's external editor contract (`packages/contracts/src/editor.ts`).

use std::fmt::{self, Write as _};
use std::num::NonZeroU64;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditorId {
    Cursor,
    Trae,
    Kiro,
    #[serde(rename = "vscode")]
    VsCode,
    #[serde(rename = "vscode-insiders")]
    VsCodeInsiders,
    Vscodium,
    Zed,
    Antigravity,
    Idea,
    Aqua,
    Clion,
    Datagrip,
    Dataspell,
    Goland,
    Phpstorm,
    Pycharm,
    Rider,
    Rubymine,
    Rustrover,
    Webstorm,
    FileManager,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LaunchStyle {
    Goto,
    DirectPath,
}

pub struct Editor {
    pub id: EditorId,
    pub label: &'static str,
    pub commands: &'static [&'static str],
    pub style: LaunchStyle,
    pub remote_scheme: &'static str,
    pub mac_bundle: &'static str,
}

pub const EDITORS: &[Editor] = &[
    Editor {
        id: EditorId::VsCode,
        label: "VS Code",
        commands: &["code"],
        style: LaunchStyle::Goto,
        remote_scheme: "vscode",
        mac_bundle: "Visual Studio Code",
    },
    Editor {
        id: EditorId::VsCodeInsiders,
        label: "VS Code Insiders",
        commands: &["code-insiders"],
        style: LaunchStyle::Goto,
        remote_scheme: "vscode-insiders",
        mac_bundle: "Visual Studio Code - Insiders",
    },
    Editor {
        id: EditorId::Zed,
        label: "Zed",
        commands: &["zed", "zeditor"],
        style: LaunchStyle::DirectPath,
        remote_scheme: "zed",
        mac_bundle: "Zed",
    },
];

impl EditorId {
    pub fn supported(self) -> Option<&'static Editor> {
        EDITORS.iter().find(|editor| editor.id == self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchEditorInput {
    #[serde(deserialize_with = "non_empty")]
    pub cwd: String,
    pub editor: EditorId,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub position: Option<EditorPosition>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_trimmed"
    )]
    pub project_root: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub reveal: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorPosition {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub line: Option<NonZeroU64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_value"
    )]
    pub column: Option<NonZeroU64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteOpenTargetKind {
    Tailscale,
    Mdns,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteOpenTarget {
    pub kind: RemoteOpenTargetKind,
    #[serde(deserialize_with = "trimmed")]
    pub host: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_trimmed"
    )]
    pub username: Option<String>,
}

fn require_non_empty<E: serde::de::Error>(value: String) -> Result<String, E> {
    if value.is_empty() {
        return Err(E::custom("expected a non-empty string"));
    }
    Ok(value)
}

fn non_empty<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    require_non_empty(String::deserialize(de)?)
}

fn trimmed<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    require_non_empty(String::deserialize(de)?.trim().to_owned())
}

fn optional_trimmed<'de, D: Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    trimmed(de).map(Some)
}

fn optional_value<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum LauncherError {
    #[serde(rename = "ExternalLauncherCommandNotFoundError")]
    CommandNotFound { editor: EditorId, command: String },
    #[serde(rename = "ExternalLauncherUnsupportedEditorError")]
    Unsupported { editor: EditorId },
    #[serde(rename = "ExternalLauncherEditorSpawnError")]
    Spawn {
        command: String,
        args: Vec<String>,
        cause: Box<Value>,
        editor: EditorId,
        target: String,
    },
}

impl fmt::Display for EditorId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let wire_id = serde_json::to_string(self).map_err(|_| fmt::Error)?;
        formatter.write_str(wire_id.trim_matches('"'))
    }
}

impl fmt::Display for LauncherError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CommandNotFound { command, .. } => {
                write!(formatter, "Editor command not found: {command}")
            }
            Self::Unsupported { editor } => write!(formatter, "Unsupported editor: {editor}"),
            Self::Spawn {
                command,
                args,
                editor,
                target,
                ..
            } => {
                write!(
                    formatter,
                    "Failed to launch '{target}' in {editor} with '{command}"
                )?;
                for arg in args {
                    write!(formatter, " {arg}")?;
                }
                formatter.write_char('\'')
            }
        }
    }
}

fn encode_component(value: &str) -> String {
    let mut encoded = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            encoded.push(char::from(b));
        } else {
            write!(encoded, "%{b:02X}").expect("writing to a String");
        }
    }
    encoded
}

/// Build an editor link for a remote folder, using T3's editor URL formats.
pub fn build_remote_open_url(
    editor: EditorId,
    target: &RemoteOpenTarget,
    path: &str,
) -> Option<String> {
    let editor = editor.supported()?;
    let scheme = editor.remote_scheme;
    let posix = path.replace('\\', "/");
    let rooted = if posix.starts_with('/') {
        posix
    } else {
        format!("/{posix}")
    };
    let windows_system_drive = matches!(path.as_bytes(), [b'c' | b'C', b':', b'/' | b'\\', ..]);
    let path = if editor.id == EditorId::Zed && windows_system_drive {
        &rooted[3..]
    } else {
        &rooted
    };
    let path = path
        .split('/')
        .map(encode_component)
        .collect::<Vec<_>>()
        .join("/");
    let host = &target.host;
    let user = target.username.as_deref();
    if editor.id == EditorId::Zed {
        let host = encode_component(host);
        let destination = user.map_or_else(
            || host.clone(),
            |user| format!("{}@{host}", encode_component(user)),
        );
        return Some(format!("{scheme}://ssh/{destination}{path}"));
    }

    let plain = user.map_or_else(|| host.clone(), |user| format!("{user}@{host}"));
    let destination = if plain.contains('+') {
        #[derive(Serialize)]
        struct Authority<'a> {
            #[serde(rename = "hostName")]
            host: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            user: Option<&'a str>,
        }
        let bytes = serde_json::to_vec(&Authority { host, user }).expect("serializing strings");
        bytes.into_iter().fold(String::new(), |mut hex, byte| {
            write!(hex, "{byte:02x}").expect("writing to a String");
            hex
        })
    } else {
        encode_component(&plain)
    };
    Some(format!(
        "{scheme}://vscode-remote/ssh-remote+{destination}{path}?windowId=_blank"
    ))
}

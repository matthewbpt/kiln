//! `t3.json`, the checked-in project file (`packages/contracts/src/t3ProjectFile.ts`, loader
//! `apps/server/src/project/T3ProjectFileLoader.ts`).

use std::path::Path;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Deserializer, Serialize};

pub const T3_PROJECT_FILE_NAME: &str = "t3.json";
pub const T3_PROJECT_FILE_SCHEMA_URL: &str = "https://t3.codes/schema/t3.json";

const PATH_MAX_LENGTH: usize = 512;
const COMMAND_MAX_LENGTH: usize = 4096;
const MAX_SCRIPTS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadEnvMode {
    Local,
    Worktree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeSubmodules {
    Recursive,
    TopLevel,
    None,
}

/// `ProjectScriptIcon` (`packages/contracts/src/project.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectScriptIcon {
    #[default]
    Play,
    Test,
    Lint,
    Configure,
    Build,
    Debug,
}

/// A script entry in `t3.json`. Unlike a stored `ProjectScript` it has no id and its flags are
/// optional.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct T3ProjectFileScript {
    #[serde(deserialize_with = "trimmed")]
    pub name: String,
    #[serde(deserialize_with = "trimmed")]
    pub command: String,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<ProjectScriptIcon>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub run_on_worktree_create: Option<bool>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub run_on_settle: Option<bool>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub stop_on_settle: Option<bool>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub r#async: Option<bool>,
    #[serde(
        default,
        deserialize_with = "some_trimmed",
        skip_serializing_if = "Option::is_none"
    )]
    pub preview_url: Option<String>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_open_preview: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeLayout {
    #[serde(deserialize_with = "trimmed_command")]
    pub create: String,
    #[serde(
        default,
        deserialize_with = "some_trimmed_command",
        skip_serializing_if = "Option::is_none"
    )]
    pub remove: Option<String>,
}

/// The decoded `t3.json`. Unknown keys are ignored, as the TS schema does.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct T3ProjectFile {
    #[serde(
        rename = "$schema",
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub schema: Option<String>,
    #[serde(
        default,
        deserialize_with = "some_trimmed_path",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon_path: Option<String>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_thread_env_mode: Option<ThreadEnvMode>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_submodules: Option<WorktreeSubmodules>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub ignore_repositories: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "some",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_layout: Option<WorktreeLayout>,
    #[serde(
        default,
        deserialize_with = "some_trimmed_path",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_sparse_patterns_path: Option<String>,
    #[serde(
        default,
        deserialize_with = "scripts",
        skip_serializing_if = "Option::is_none"
    )]
    pub scripts: Option<Vec<T3ProjectFileScript>>,
}

/// An optional key that, when present, must hold a value (not `null`), like `Schema.optionalKey`.
fn some<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Trimmed, non-empty, at most `max` UTF-16 units (JS string length).
fn trim_checked<E: serde::de::Error>(raw: String, max: Option<usize>) -> Result<String, E> {
    let value = raw.trim().to_string();
    if value.is_empty() {
        return Err(E::custom("expected a non-empty string"));
    }
    if max.is_some_and(|max| raw.encode_utf16().count() > max) {
        return Err(E::custom("string too long"));
    }
    Ok(value)
}

fn trimmed<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    trim_checked(String::deserialize(d)?, None)
}

fn trimmed_command<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    trim_checked(String::deserialize(d)?, Some(COMMAND_MAX_LENGTH))
}

fn some_trimmed<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    trimmed(d).map(Some)
}

fn some_trimmed_command<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    trimmed_command(d).map(Some)
}

fn some_trimmed_path<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    trim_checked(String::deserialize(d)?, Some(PATH_MAX_LENGTH)).map(Some)
}

fn scripts<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<T3ProjectFileScript>>, D::Error> {
    let scripts = Vec::<T3ProjectFileScript>::deserialize(d)?;
    if scripts.len() > MAX_SCRIPTS {
        return Err(serde::de::Error::custom("too many scripts"));
    }
    Ok(Some(scripts))
}

/// `fromLenientJson` (`packages/shared/src/schemaJson.ts`): drop `//` and `/* */` comments and
/// trailing commas outside string literals.
pub fn strip_lenient_json(input: &str) -> String {
    static COMMENTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"("(?:[^"\\]|\\.)*")|//[^\r\n]*|/\*[\s\S]*?\*/"#).unwrap());
    static TRAILING_COMMAS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"("(?:[^"\\]|\\.)*")|,(\s*[}\]])"#).unwrap());
    // Whitespace keeps adjacent tokens apart.
    let stripped = COMMENTS.replace_all(input, |c: &Captures| {
        if c.get(1).is_some() {
            c[0].to_string()
        } else {
            " ".to_string()
        }
    });
    TRAILING_COMMAS
        .replace_all(&stripped, |c: &Captures| match (c.get(1), c.get(2)) {
            (Some(_), _) => c[0].to_string(),
            (None, Some(bracket)) => bracket.as_str().to_string(),
            (None, None) => String::new(),
        })
        .into_owned()
}

/// Parse `t3.json` contents (JSONC). `None` when the file is invalid in any way.
pub fn parse_t3_project_file(contents: &str) -> Option<T3ProjectFile> {
    let value: serde_json::Value = serde_json::from_str(&strip_lenient_json(contents)).ok()?;
    if !value.is_object() {
        return None;
    }
    serde_json::from_value(value).ok()
}

/// Load `<workspace_root>/t3.json`. Never fails: a missing, unreadable or invalid file is `None`
/// (invalid files are logged). Callers wanting defaults use `.unwrap_or_default()`.
pub async fn load_t3_project_file(workspace_root: &Path) -> Option<T3ProjectFile> {
    let path = workspace_root.join(T3_PROJECT_FILE_NAME);
    let raw = match tokio::fs::read_to_string(&path).await {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "failed to read t3.json");
            return None;
        }
    };
    let parsed = parse_t3_project_file(&raw);
    if parsed.is_none() {
        tracing::warn!(path = %path.display(), "t3.json is invalid; ignoring it");
    }
    parsed
}

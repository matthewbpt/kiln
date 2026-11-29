//! Repository identity: a stable key for "which repository is this", derived from git remotes.
//!
//! Ports `normalizeGitRemoteUrl` / `parseGitRemoteRepository` (`packages/shared/src/git.ts`) and
//! a subset of `RepositoryIdentityResolver` (`apps/server/src/project/RepositoryIdentityResolver.ts`).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::git::Git;

/// The host and repository path a remote names (lower case, no port).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRepository {
    pub host: String,
    pub path: String,
}

static GIT_SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.git$").unwrap());
static TRAILING_SLASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/+$").unwrap());
static URL_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:ssh|https?|git)://").unwrap());
static DRIVE_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z]:").unwrap());
static SCP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:[^-@/\\:\s][^/\\:\s]*@)?(\[[0-9a-f:.]+\]|[^@:/\\\s\[\]]+):/?((?:[^/\s]| )+(?:/(?:[^/\s]| )+)+)$",
    )
    .unwrap()
});
static GENERIC_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9+.-]*)://(?:([^/?#]*)@)?([^?#]*)").unwrap());

fn strip_git_suffix(path: &str) -> String {
    GIT_SUFFIX.replace(path, "").into_owned()
}

fn strip_trailing_slashes(path: &str) -> String {
    TRAILING_SLASHES.replace(path, "").into_owned()
}

/// `decodeURIComponent`: strict, fails on malformed escapes or invalid UTF-8.
fn decode_uri_component(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `encodeURIComponent`.
fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn canonical_path_segment(segment: &str) -> String {
    match decode_uri_component(segment) {
        Some(decoded) => encode_uri_component(&decoded.to_lowercase()).to_lowercase(),
        None => segment.to_lowercase(),
    }
}

/// A repository path in one lower-case spelling (`canonicalRepositoryPath`).
pub fn canonical_repository_path(path: &str) -> String {
    path.split('/')
        .map(canonical_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn lower_case_remote(value: &str, drop_suffix: bool) -> String {
    let trimmed = strip_trailing_slashes(value.trim());
    let dropped = if drop_suffix {
        strip_git_suffix(&trimmed)
    } else {
        trimmed
    };
    dropped.to_lowercase()
}

/// `parseGitRemoteRepository`: host and canonical path, or `None` for a remote naming no host.
pub fn parse_git_remote_repository(value: &str) -> Option<RemoteRepository> {
    let normalized = lower_case_remote(value, false);

    if URL_SCHEME.is_match(&normalized) {
        let url = url::Url::parse(&value.trim().to_lowercase()).ok()?;
        let path = canonical_repository_path(&strip_trailing_slashes(url.path()));
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let host = url.host_str().unwrap_or("");
        if !host.is_empty() && segments.len() > 1 {
            return Some(RemoteRepository {
                host: host.to_string(),
                path: strip_trailing_slashes(&strip_git_suffix(&segments.join("/"))),
            });
        }
    }

    // A userless one-letter prefix is a Windows drive, not an SCP host.
    if DRIVE_PREFIX.is_match(&normalized) {
        return None;
    }
    let captures = SCP.captures(&normalized)?;
    let scp_host = captures.get(1)?.as_str();
    let scp_path = captures.get(2)?.as_str();
    let path = canonical_repository_path(&strip_trailing_slashes(&strip_git_suffix(scp_path)));
    if !scp_host.starts_with('[') {
        return Some(RemoteRepository {
            host: scp_host.to_string(),
            path,
        });
    }
    // Spell an IPv6 host as the URL branch does.
    let url = url::Url::parse(&format!("ssh://{scp_host}")).ok()?;
    Some(RemoteRepository {
        host: url.host_str()?.to_string(),
        path,
    })
}

/// `normalizeGitRemoteUrl`: `host/path` for a remote that names a host, otherwise the remote
/// itself in lower case with credentials, query and fragment removed.
pub fn normalize_git_remote_url(value: &str) -> String {
    if let Some(repo) = parse_git_remote_repository(value) {
        return format!("{}/{}", repo.host, repo.path);
    }
    let remote = lower_case_remote(value, true);
    let Some(captures) = GENERIC_URL.captures(&remote) else {
        return remote;
    };
    let scheme = captures.get(1).map_or("", |m| m.as_str());
    let userinfo = captures.get(2).map_or("", |m| m.as_str());
    let rest = captures.get(3).map_or("", |m| m.as_str());
    let user = userinfo.split_once(':').map_or(userinfo, |(user, _)| user);
    let login = if scheme == "ssh" && !user.is_empty() {
        format!("{user}@")
    } else {
        String::new()
    };
    lower_case_remote(&format!("{scheme}://{login}{rest}"), true)
}

/// `RepositoryIdentityLocator` from `packages/contracts/src/environment.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryIdentityLocator {
    /// Always `"git-remote"`.
    pub source: String,
    pub remote_name: String,
    pub remote_url: String,
}

/// `RepositoryOrigin`: a fork's own remote, when it differs from the identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryOrigin {
    pub canonical_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// `RepositoryIdentity` from `packages/contracts/src/environment.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepositoryIdentity {
    pub canonical_key: String,
    pub locator: RepositoryIdentityLocator,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RepositoryOrigin>,
}

static DISPLAY_PATH_A: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:[^@/:\s]+@[^:/\s]+:/?|(?:ssh|https?|git)://[^/]+/)((?:[^/\s]+/)+[^/\s]+?)(?:\.git)?/?$",
    )
    .unwrap()
});
static DISPLAY_PATH_B: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[^@:/\\\s]{2,}:/?((?:[^/\s]+/)+[^/\s]+?)(?:\.git)?/?$").unwrap()
});

/// `repositoryPathFromRemoteUrl`: the repository path as written in the remote (case kept).
fn repository_path_from_remote_url(url: &str) -> Option<String> {
    let remote = url.trim();
    let trimmed = if URL_SCHEME.is_match(remote) {
        remote.split(['?', '#']).next().unwrap_or("")
    } else {
        remote
    };
    if trimmed.is_empty() {
        return None;
    }
    let captures = DISPLAY_PATH_A.captures(trimmed).or_else(|| {
        // The TS pattern has `:(?!:)` here; emulate the lookahead.
        let colon = trimmed.find(':')?;
        if trimmed[colon + 1..].starts_with(':') {
            return None;
        }
        DISPLAY_PATH_B.captures(trimmed)
    })?;
    let path = captures.get(1)?.as_str().trim();
    (!path.is_empty()).then(|| path.to_string())
}

fn repository_path_of(canonical_key: &str, remote_url: &str) -> String {
    let canonical_path = canonical_key
        .split('/')
        .skip(1)
        .collect::<Vec<_>>()
        .join("/");
    let Some(display) = repository_path_from_remote_url(remote_url) else {
        return canonical_path;
    };
    let wanted = canonical_repository_path(&canonical_path);
    [display.clone(), format!("{display}.git")]
        .into_iter()
        .find(|path| canonical_repository_path(path) == wanted)
        .unwrap_or(canonical_path)
}

/// Source-control provider kind for well-known public hosts.
fn recognize_provider(remote_url: &str) -> Option<&'static str> {
    let host = parse_git_remote_repository(remote_url)?.host;
    match host.as_str() {
        "github.com" => Some("github"),
        h if h.ends_with(".ghe.com") => Some("github"),
        "gitlab.com" => Some("gitlab"),
        "bitbucket.org" => Some("bitbucket"),
        "codeberg.org" => Some("forgejo"),
        "git.cafe" => Some("gitcafe"),
        "dev.azure.com" | "ssh.dev.azure.com" => Some("azure-devops"),
        h if h.ends_with(".visualstudio.com") => Some("azure-devops"),
        _ => None,
    }
}

/// Local paths such as `gb-local=.` would give unrelated repos the same identity.
fn is_local_remote_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("file:") {
        return true;
    }
    static SCHEME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://").unwrap());
    static DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z]:[\\/]").unwrap());
    if SCHEME.is_match(url) {
        return false;
    }
    if DRIVE.is_match(url) {
        return true;
    }
    match (url.find(':'), url.find(['/', '\\'])) {
        (None, _) => true,
        (Some(colon), Some(slash)) => slash < colon,
        (Some(_), None) => false,
    }
}

/// `withoutRemoteUrlCredentials`: the identity names the remote, not the login used to reach it.
fn without_remote_url_credentials(url: &str) -> String {
    static HTTP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://").unwrap());
    static USERINFO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(https?://)[^/?#]*@").unwrap());
    static QUERY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\?[^#]*").unwrap());
    if !HTTP.is_match(url) {
        return url.to_string();
    }
    let without_user = USERINFO.replace(url, "$1");
    QUERY.replacen(&without_user, 1, "").into_owned()
}

fn parse_remote_fetch_urls(
    stdout: &str,
    configured: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    static LINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(\S+)\t(.+) \((fetch|push)\)(?:\s+\[[^\]]+\])?$").unwrap());
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in stdout.lines() {
        let Some(c) = LINE.captures(line) else {
            continue;
        };
        let (name, fetch_url, direction) = (&c[1], &c[2], &c[3]);
        let url = match configured.get(name) {
            Some(configured) if recognize_provider(configured).is_some() => configured.as_str(),
            _ => fetch_url,
        };
        if direction != "fetch" || url.is_empty() || is_local_remote_url(url) {
            continue;
        }
        let url = without_remote_url_credentials(url);
        match remotes.iter_mut().find(|(n, _)| n == name) {
            Some(entry) => entry.1 = url,
            None => remotes.push((name.to_string(), url)),
        }
    }
    remotes
}

fn pick_marked_remote(remotes: &[(String, String)], config: &str) -> Option<(String, String)> {
    static MARK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^remote\.(.+)\.gh-resolved\s+(\S+)$").unwrap());
    let marks: Vec<(&String, &String, String)> = config
        .lines()
        .filter_map(|line| {
            let c = MARK.captures(line.trim())?;
            let (name, url) = remotes.iter().find(|(n, _)| n == &c[1])?;
            Some((name, url, c[2].to_string()))
        })
        .collect();
    let [(name, url, value)] = marks.as_slice() else {
        return None;
    };
    if value == "base" {
        return Some(((*name).clone(), (*url).clone()));
    }
    let host = parse_git_remote_repository(url).map(|r| r.host);
    let marked = value.to_lowercase();
    remotes
        .iter()
        .find(|(_, candidate)| {
            parse_git_remote_repository(candidate).map(|r| r.host) == host
                && normalize_git_remote_url(candidate)
                    .split('/')
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join("/")
                    == marked
        })
        .cloned()
}

fn pick_primary_remote(remotes: &[(String, String)], config: &str) -> Option<(String, String)> {
    if let Some(marked) = pick_marked_remote(remotes, config) {
        return Some(marked);
    }
    for preferred in ["upstream", "origin"] {
        if let Some(found) = remotes.iter().find(|(n, _)| n == preferred) {
            return Some(found.clone());
        }
    }
    let mut sorted = remotes.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted.into_iter().next()
}

/// Resolve the identity of the repository containing `cwd` from its git remotes. Returns `None`
/// outside a repository or when it has no usable (non-local) remote.
///
/// Not yet ported: `ssh -G` host-alias resolution and per-host key rewrites.
pub async fn resolve_repository_identity(cwd: &Path) -> Option<RepositoryIdentity> {
    if !cwd.is_dir() {
        return None;
    }
    let git = Git::new(cwd);
    let top = git.run(["rev-parse", "--show-toplevel"]).await.ok()?;
    let root_path = top.strip_suffix('\n').unwrap_or(&top).to_string();
    if root_path.is_empty() {
        return None;
    }
    let root = Git::new(Path::new(&root_path));
    let remote_out = root.run(["remote", "-v"]).await.ok()?;
    let config = root
        .run(["config", "--get-regexp", r"^remote\..*\.(url|gh-resolved)$"])
        .await
        .unwrap_or_default();
    let mut configured = BTreeMap::new();
    static URL_LINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^remote\.(\S+)\.url (.+)$").unwrap());
    for line in config.lines() {
        if let Some(c) = URL_LINE.captures(line) {
            configured
                .entry(c[1].to_string())
                .or_insert_with(|| c[2].to_string());
        }
    }
    let remotes = parse_remote_fetch_urls(&remote_out, &configured);
    let (remote_name, remote_url) = pick_primary_remote(&remotes, &config)?;

    let canonical_key = normalize_git_remote_url(&remote_url);
    let repository_path = repository_path_of(&canonical_key, &remote_url);
    let segments: Vec<&str> = repository_path
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let origin = remotes
        .iter()
        .find(|(n, _)| n == "origin")
        .and_then(|(_, origin_url)| {
            let key = normalize_git_remote_url(origin_url);
            (key != canonical_key).then(|| RepositoryOrigin {
                display_name: Some(repository_path_of(&key, origin_url)).filter(|s| !s.is_empty()),
                canonical_key: key,
                remote_url: Some(origin_url.clone()),
            })
        });
    Some(RepositoryIdentity {
        provider: recognize_provider(&remote_url).map(str::to_string),
        locator: RepositoryIdentityLocator {
            source: "git-remote".into(),
            remote_name,
            remote_url,
        },
        web_url: None,
        root_path: Some(root_path),
        display_name: (!repository_path.is_empty()).then(|| repository_path.clone()),
        owner: segments.first().map(|s| s.to_string()),
        name: segments.last().map(|s| s.to_string()),
        origin,
        canonical_key,
    })
}

//! Non-interactive git clone and its user-facing diagnostics.

use std::{collections::VecDeque, ffi::OsStr, path::Path, process::Stdio, sync::LazyLock};

use regex::Regex;
use tokio::io::AsyncReadExt;
use url::Url;

use crate::git::Git;

const FAILED: &str = "The repository could not be cloned.";

/// Check the destination before looking up or contacting a remote.
pub async fn prepare_destination(path: &Path) -> Result<&Path, &'static str> {
    let parent = path.parent().unwrap_or(path);
    match tokio::fs::read_dir(path).await {
        Ok(mut entries) => match entries.next_entry().await {
            Ok(None) => {}
            Ok(Some(_)) => return Err("Destination path already exists and is not empty."),
            Err(_) => return Err("Destination path already exists and is not a directory."),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|_| "The source control operation could not be completed.")?;
        }
        Err(_) => return Err("Destination path already exists and is not a directory."),
    }
    Ok(parent)
}

fn redact_url(remote: &str) -> String {
    if let Ok(mut url) = Url::parse(remote)
        && (!url.username().is_empty() || url.password().is_some() || url.query().is_some())
    {
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        return url.into();
    }
    remote.to_owned()
}

fn redact_diagnostic(line: &str) -> String {
    static USERINFO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/?#]+@").unwrap());
    static QUERY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)\b([a-z][a-z0-9+.-]*://[^\s?]*)\?[^\s]*"#).unwrap());
    let line = QUERY.replace_all(line, "$1");
    USERINFO.replace_all(&line, "$1").into_owned()
}

async fn clone_once(destination: &Path, remote: &str) -> Result<(), String> {
    let (Some(parent), Some(leaf)) = (destination.parent(), destination.file_name()) else {
        return Err(FAILED.into());
    };
    // A pathless URL with a query containing @ can be misread by git as userinfo.
    static PATHLESS_QUERY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^([a-z][a-z0-9+.-]*://[^/?#]+)\?").unwrap());
    let remote = PATHLESS_QUERY.replace(remote, "$1/?");
    let mut child = Git::new(parent)
        .env("GIT_PROGRESS_DELAY", "0")
        .command([
            OsStr::new("clone"),
            OsStr::new("--progress"),
            OsStr::new("--"),
            OsStr::new(remote.as_ref()),
            leaf,
        ])
        .stdout(Stdio::null())
        .spawn()
        .map_err(|_| FAILED.to_owned())?;
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let mut tail = VecDeque::with_capacity(4);
    let mut line = Vec::new();
    let mut truncated = false;
    let mut bytes = [0; 8192];
    let shown = redact_url(&remote);
    loop {
        let count = stderr
            .read(&mut bytes)
            .await
            .map_err(|_| FAILED.to_owned())?;
        if count == 0 {
            if !truncated {
                remember_diagnostic(&mut tail, &line, &remote, &shown);
            }
            break;
        }
        for &byte in &bytes[..count] {
            if matches!(byte, b'\r' | b'\n') {
                if !truncated {
                    remember_diagnostic(&mut tail, &line, &remote, &shown);
                }
                line.clear();
                truncated = false;
            } else if line.len() < 64 * 1024 {
                line.push(byte);
            } else {
                // A clipped URL may end in the middle of its credentials.
                truncated = true;
            }
        }
    }
    let status = child.wait().await.map_err(|_| FAILED.to_owned())?;
    if status.success() {
        Ok(())
    } else if tail.is_empty() {
        Err(FAILED.into())
    } else {
        Err(tail.into_iter().collect::<Vec<_>>().join(" "))
    }
}

fn remember_diagnostic(tail: &mut VecDeque<String>, raw: &[u8], remote: &str, shown: &str) {
    let line = String::from_utf8_lossy(raw);
    let line = line.trim();
    const PROGRESS: &[&str] = &[
        "Cloning into",
        "Enumerating objects:",
        "Counting objects:",
        "Compressing objects:",
        "Receiving objects:",
        "Resolving deltas:",
        "Updating files:",
        "Filtering content:",
        "Total ",
    ];
    let body = line.strip_prefix("remote: ").unwrap_or(line);
    if line.is_empty() || PROGRESS.iter().any(|prefix| body.starts_with(prefix)) {
        return;
    }
    if tail.len() == 4 {
        tail.pop_front();
    }
    tail.push_back(redact_diagnostic(&line.replace(remote, shown)));
}

fn ssh_rejected(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("permission denied") || error.contains("host key verification failed")
}

fn ssh_to_https(remote: &str) -> Option<String> {
    static SCP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:[^@/\s]+@)?(\[[^\]@/\s]+\]|[^:/\s\[\]]+):([^/].*)$").unwrap()
    });
    let (host, path) = if let Some(captures) = SCP.captures(remote) {
        (captures[1].to_owned(), captures[2].to_owned())
    } else {
        let url = Url::parse(remote).ok()?;
        if url.scheme() != "ssh" || url.port().is_some() {
            return None;
        }
        (
            url.host_str()?.to_owned(),
            url.path().strip_prefix('/')?.to_owned(),
        )
    };
    if host.len() == 1 || path.is_empty() {
        return None;
    }
    if host.eq_ignore_ascii_case("ssh.dev.azure.com") {
        let parts: Vec<_> = path.split('/').collect();
        return match parts.as_slice() {
            ["v3", organization, project, repo] => Some(format!(
                "https://dev.azure.com/{organization}/{project}/_git/{repo}"
            )),
            _ => None,
        };
    }
    let host = match host.to_ascii_lowercase().as_str() {
        "ssh.bitbucket.org" | "altssh.bitbucket.org" => "bitbucket.org",
        _ => &host,
    };
    Some(format!("https://{host}/{path}"))
}

/// Clone without a transfer deadline. Dropping the request kills its git process.
pub async fn repository(
    destination: &Path,
    remote: &str,
    https_url: Option<&str>,
    allow_https_fallback: bool,
) -> Result<String, String> {
    match clone_once(destination, remote).await {
        Ok(()) => Ok(redact_url(remote)),
        Err(error) => {
            let fallback = if allow_https_fallback && ssh_rejected(&error) {
                https_url
                    .map(str::to_owned)
                    .or_else(|| ssh_to_https(remote))
            } else {
                None
            };
            let Some(https) = fallback.filter(|https| https != remote) else {
                return Err(error);
            };
            clone_once(destination, &https).await.map_err(|fallback| {
                format!("{error} Cloning over HTTPS instead also failed: {fallback}")
            })?;
            Ok(redact_url(&https))
        }
    }
}

//! Stopping a home's server from another process, over its [control socket](crate::control), and
//! waiting until it has: `kiln-server stop` and the desktop app.

use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;

use crate::control::{self, Reply, Request};
use crate::home_lock;

/// How long to wait for a server that is stopping: longer than a shutdown takes.
pub const PATIENCE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    NotRunning,
    /// The process ID is missing if the server never said it.
    Was {
        pid: Option<u32>,
    },
}

/// Asks the server of `home` to stop, whichever that is, and returns once it has. An error says why
/// it is still running.
pub async fn stop(home: &Path, patience: Duration) -> anyhow::Result<Stopped> {
    ask(home, None, patience).await
}

/// [`stop`], as an app does it: only the server with this process ID, and only if an app started
/// it. One that has the home in its place by now is left alone.
pub async fn stop_the_apps(home: &Path, pid: u32, patience: Duration) -> anyhow::Result<Stopped> {
    ask(home, Some(pid), patience).await
}

async fn ask(home: &Path, only: Option<u32>, patience: Duration) -> anyhow::Result<Stopped> {
    let in_use = || {
        home_lock::in_use(home)
            .with_context(|| format!("looking for the server of {}", home.display()))
    };
    let Some(found) = in_use()? else {
        return Ok(Stopped::NotRunning);
    };
    let mut pid = only.or(found.holder.map(|holder| holder.pid));
    let stopped = async {
        let mut asked = false;
        // Until the lock is free, or another server's.
        while let Some(now) = in_use()? {
            let holder = now.holder.map(|holder| holder.pid);
            if pid.is_some() && holder.is_some() && holder != pid {
                break;
            }
            pid = pid.or(holder);
            // No answer: it is still starting, or ending already.
            if !asked && let Ok(reply) = control::request(home, &Request::Stop { pid: only }).await
            {
                match reply {
                    Reply::AnotherServer => break,
                    Reply::Stopping { pid: answered } => pid = Some(answered),
                    Reply::Refused { reason } => anyhow::bail!("The server refused: {reason}."),
                    other => anyhow::bail!("The server answered {other:?}."),
                }
                asked = true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    };
    match tokio::time::timeout(patience, stopped).await {
        Ok(result) => result.map(|()| Stopped::Was { pid }),
        Err(_) => Err(slow(home, pid, patience)),
    }
}

/// Waits until the server with this process ID, which is stopping, has left `home`. Whoever has it
/// next is left alone.
pub async fn wait(home: &Path, pid: u32, patience: Duration) -> anyhow::Result<()> {
    let gone = async {
        while let Some(now) = home_lock::in_use(home)? {
            if now.holder.is_some_and(|holder| holder.pid != pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::Ok(())
    };
    match tokio::time::timeout(patience, gone).await {
        Ok(result) => result,
        Err(_) => Err(slow(home, Some(pid), patience)),
    }
}

fn slow(home: &Path, pid: Option<u32>, patience: Duration) -> anyhow::Error {
    anyhow::anyhow!(
        "{} did not stop within {} seconds. It is still running.",
        describe(home, pid),
        patience.as_secs()
    )
}

/// The server of `home`, for a message.
pub(crate) fn describe(home: &Path, pid: Option<u32>) -> String {
    match pid {
        Some(pid) => format!("the server of {} (process ID {pid})", home.display()),
        None => format!("the server of {}", home.display()),
    }
}

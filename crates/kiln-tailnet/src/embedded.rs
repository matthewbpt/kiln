//! The real node: Tailscale's tsnet, through the Go shim in `go/kiln_tailnet.go`. Every call
//! into Go may block (disk, network, waiting for a login), so each runs on a blocking thread.

use std::ffi::{CStr, CString, c_char, c_int};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::FromRawFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;

use crate::{Config, Launcher, Node, Status, TailnetListener, WhoIs, prepare_dir};

unsafe extern "C" {
    fn KilnTsFree(p: *mut c_char);
    fn KilnTsNew(
        dir: *mut c_char,
        hostname: *mut c_char,
        auth_key: *mut c_char,
        control_url: *mut c_char,
        verbose: c_int,
        out: *mut c_int,
        err_out: *mut *mut c_char,
    ) -> c_int;
    fn KilnTsStart(h: c_int, err_out: *mut *mut c_char) -> c_int;
    fn KilnTsStatusJSON(h: c_int, out: *mut *mut c_char, err_out: *mut *mut c_char) -> c_int;
    fn KilnTsListen(
        h: c_int,
        port: c_int,
        tls: c_int,
        out: *mut c_int,
        err_out: *mut *mut c_char,
    ) -> c_int;
    fn KilnTsAccept(
        h: c_int,
        l: c_int,
        conn_out: *mut c_int,
        addr_out: *mut *mut c_char,
        err_out: *mut *mut c_char,
    ) -> c_int;
    fn KilnTsCloseListener(h: c_int, l: c_int) -> c_int;
    fn KilnTsClose(h: c_int) -> c_int;
}

/// Takes ownership of a string Go malloc'd.
fn take(p: *mut c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: Go's C.CString: NUL-terminated, malloc'd, ours to free.
    let text = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { KilnTsFree(p) };
    text
}

/// Runs a shim call that reports failure as -1 plus a message.
fn call(f: impl FnOnce(*mut *mut c_char) -> c_int) -> Result<(), String> {
    let mut err = std::ptr::null_mut();
    if f(&mut err) == 0 {
        Ok(())
    } else {
        Err(take(err))
    }
}

fn c_string(text: &str) -> Result<CString, String> {
    CString::new(text).map_err(|_| "a NUL byte in the Tailscale settings".to_owned())
}

#[derive(Debug)]
pub(crate) struct Embedded;

#[async_trait::async_trait]
impl Launcher for Embedded {
    async fn start(&self, config: Config) -> Result<Arc<dyn Node>, String> {
        let handle = tokio::task::spawn_blocking(move || -> Result<c_int, String> {
            prepare_dir(&config.dir)
                .map_err(|error| format!("preparing {}: {error}", config.dir.display()))?;
            let dir = c_string(&config.dir.to_string_lossy())?;
            let hostname = c_string(&config.hostname)?;
            let auth_key = c_string(config.auth_key.as_ref().map_or("", |k| k.expose()))?;
            let control_url = c_string(config.control_url.as_deref().unwrap_or(""))?;
            let verbose = std::env::var_os("KILN_TAILSCALE_VERBOSE").is_some() as c_int;
            let mut handle = 0;
            // SAFETY: the strings outlive the call; Go copies them.
            call(|err| unsafe {
                KilnTsNew(
                    dir.as_ptr().cast_mut(),
                    hostname.as_ptr().cast_mut(),
                    auth_key.as_ptr().cast_mut(),
                    control_url.as_ptr().cast_mut(),
                    verbose,
                    &mut handle,
                    err,
                )
            })?;
            if let Err(error) = call(|err| unsafe { KilnTsStart(handle, err) }) {
                unsafe { KilnTsClose(handle) };
                return Err(error);
            }
            Ok(handle)
        })
        .await
        .map_err(|error| error.to_string())??;
        let node = Arc::new(EmbeddedNode {
            handle,
            status: watch::channel(Status::Starting).0,
            last_json: Mutex::new(None),
        });
        tokio::spawn(poll_status(Arc::downgrade(&node)));
        Ok(node)
    }
}

struct EmbeddedNode {
    handle: c_int,
    status: watch::Sender<Status>,
    /// The latest `ipnstate.Status`, for `whois`.
    last_json: Mutex<Option<String>>,
}

impl EmbeddedNode {
    fn settled(&self) -> bool {
        matches!(
            *self.status.borrow(),
            Status::Stopped | Status::Failed { .. }
        )
    }
}

/// Follows the node's state: every second until it runs, then every few.
async fn poll_status(node: std::sync::Weak<EmbeddedNode>) {
    loop {
        let Some(strong) = node.upgrade() else { return };
        if strong.settled() {
            return;
        }
        let handle = strong.handle;
        let read = tokio::task::spawn_blocking(move || {
            let mut out = std::ptr::null_mut();
            call(|err| unsafe { KilnTsStatusJSON(handle, &mut out, err) }).map(|()| take(out))
        })
        .await;
        let mut pause = Duration::from_secs(1);
        if let Ok(Ok(json)) = read
            && let Some(status) = Status::from_ipn_json(&json)
        {
            if matches!(status, Status::Running { .. }) {
                pause = Duration::from_secs(5);
            }
            *strong.last_json.lock().unwrap() = Some(json);
            // Checked under the watch's lock: a close meanwhile is never overwritten.
            strong.status.send_if_modified(|current| {
                let settled = matches!(current, Status::Stopped | Status::Failed { .. });
                let changed = !settled && *current != status;
                if changed {
                    *current = status;
                }
                changed
            });
        }
        drop(strong);
        tokio::time::sleep(pause).await;
    }
}

#[async_trait::async_trait]
impl Node for EmbeddedNode {
    fn status(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    async fn listen_tls(&self, port: u16) -> Result<TailnetListener, String> {
        let handle = self.handle;
        let listener = tokio::task::spawn_blocking(move || {
            let mut id = 0;
            call(|err| unsafe { KilnTsListen(handle, port as c_int, 1, &mut id, err) }).map(|()| id)
        })
        .await
        .map_err(|error| error.to_string())??;
        let local = match &*self.status.borrow() {
            Status::Running { ips, .. } => ips.first().copied(),
            _ => None,
        };
        let local = SocketAddr::new(local.unwrap_or(IpAddr::from([100, 64, 0, 0])), port);
        let (sender, tailnet) = TailnetListener::new(local, move || unsafe {
            KilnTsCloseListener(handle, listener);
        });
        std::thread::Builder::new()
            .name("kiln-tailnet-accept".into())
            .spawn(move || {
                loop {
                    let mut fd = -1;
                    let mut addr = std::ptr::null_mut();
                    let accepted = call(|err| unsafe {
                        KilnTsAccept(handle, listener, &mut fd, &mut addr, err)
                    });
                    if let Err(error) = accepted {
                        tracing::debug!(%error, "tailnet listener closed");
                        return;
                    }
                    // SAFETY: a fresh socket-pair end that Go handed over to us.
                    let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
                    let Ok(from) = take(addr).parse::<SocketAddr>() else {
                        // Without the caller's address it cannot be told from this machine.
                        continue;
                    };
                    if sender.blocking_send((stream, from)).is_err() {
                        return;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(tailnet)
    }

    fn whois(&self, ip: IpAddr) -> Option<WhoIs> {
        WhoIs::from_ipn_json(self.last_json.lock().unwrap().as_deref()?, ip)
    }

    async fn close(&self) {
        self.status.send_replace(Status::Stopped);
        let handle = self.handle;
        let _ = tokio::task::spawn_blocking(move || unsafe { KilnTsClose(handle) }).await;
    }
}

impl Drop for EmbeddedNode {
    fn drop(&mut self) {
        // Closing twice is harmless: Go forgets the handle on the first close. Off the async
        // runtime's threads, since closing may wait on the network.
        let handle = self.handle;
        let _ = std::thread::Builder::new()
            .name("kiln-tailnet-close".into())
            .spawn(move || unsafe {
                KilnTsClose(handle);
            });
    }
}

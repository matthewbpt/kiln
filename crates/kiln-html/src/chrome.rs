//! The real [`Renderer`]: a headless Chrome or Chromium already on the machine, driven over the
//! DevTools protocol on a pipe (`--remote-debugging-pipe`: the browser reads fd 3 and writes
//! fd 4, NUL-delimited JSON), as T3's `headlessChrome.ts` does. No port is opened and nothing is
//! downloaded: T3 installs Chrome for Testing's headless shell; Kiln looks for an installed one
//! (`KILN_CHROME`, then the usual places) and says so when there is none.
//!
//! The page is served to the browser from memory at `http://t3-page.localhost/page.html` by
//! intercepting the request (`Fetch`), so it has an origin of its own and loads remote URLs
//! as-is. Each capture launches a browser with a fresh temporary profile and closes it after.

use std::collections::HashMap;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use futures::StreamExt as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};

use crate::render::{Capture, CaptureRequest, ConsoleLevel, ConsoleMessage, RenderError, Renderer};
use crate::theme::Appearance;

const MAX_CONSOLE_MESSAGES: usize = 20;
const MAX_CONSOLE_TEXT_CHARS: usize = 500;
const VIEWPORT_HEIGHT: u32 = 800;
const MAX_CAPTURE_HEIGHT: u32 = 4_000;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
const MEASURE_CONCURRENCY: usize = 3;
const PAGE_ORIGIN: &str = "http://t3-page.localhost";
const PAGE_URL: &str = "http://t3-page.localhost/page.html";
const PAGE_NAME: &str = "page.html";

/// Wait for fonts and two paint frames to capture late layout.
const SETTLE_EXPRESSION: &str = "document.fonts.ready.then(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)))))";
/// `scrollHeight` is at least the viewport height; a shorter page is measured by its root box.
const MEASURE_EXPRESSION: &str = "(() => { const root = document.documentElement; return root.scrollHeight > root.clientHeight ? root.scrollHeight : root.getBoundingClientRect().height; })()";

/// Headless Chrome on this machine. [`ChromeRenderer::system`] looks for one at each use, so a
/// browser installed later is found without a restart; without one, every call fails with
/// [`RenderError::Unavailable`].
#[derive(Clone, Debug)]
pub struct ChromeRenderer {
    /// `None`: look with [`find_browser`] at each use.
    executable: Option<Option<PathBuf>>,
}

impl ChromeRenderer {
    /// The browser [`find_browser`] finds, looked for at each use.
    pub fn system() -> Self {
        ChromeRenderer { executable: None }
    }

    /// This executable, or none at all.
    pub fn with_executable(executable: Option<PathBuf>) -> Self {
        ChromeRenderer {
            executable: Some(executable),
        }
    }

    fn require(&self) -> Result<PathBuf, RenderError> {
        match &self.executable {
            Some(fixed) => fixed.clone(),
            None => find_browser(),
        }
        .ok_or(RenderError::Unavailable)
    }
}

/// A Chrome-family browser: `KILN_CHROME` when set, else Google Chrome, Chromium, Edge or Brave
/// where they install (macOS), or on `PATH` (Linux, also `chrome-headless-shell`).
pub fn find_browser() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("KILN_CHROME").filter(|p| !p.is_empty()) {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    candidates().into_iter().find(|p| p.is_file())
}

#[cfg(target_os = "macos")]
fn candidates() -> Vec<PathBuf> {
    let apps = [
        "Google Chrome.app/Contents/MacOS/Google Chrome",
        "Chromium.app/Contents/MacOS/Chromium",
        "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
        "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push(PathBuf::from(home).join("Applications"));
    }
    roots
        .iter()
        .flat_map(|root| apps.iter().map(move |app| root.join(app)))
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn candidates() -> Vec<PathBuf> {
    let names = [
        "chrome-headless-shell",
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "brave-browser",
    ];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    names
        .iter()
        .flat_map(|name| dirs.iter().map(move |dir| dir.join(name)))
        .collect()
}

#[async_trait]
impl Renderer for ChromeRenderer {
    async fn capture(&self, request: CaptureRequest) -> Result<Capture, RenderError> {
        let browser = Browser::launch(&self.require()?).await?;
        let work = async {
            let page = browser
                .open_page(request.width, request.appearance, request.scale)
                .await?;
            let content_height = browser
                .load(&page, &request.html, &request.url_fragment)
                .await?;
            let captured_height = content_height.clamp(1, MAX_CAPTURE_HEIGHT);
            let png = browser
                .screenshot(&page, request.width, captured_height)
                .await?;
            Ok(Capture {
                png,
                content_height,
                captured_height,
                console_messages: browser.console_messages(&page),
            })
        };
        let result = tokio::time::timeout(CAPTURE_TIMEOUT, work)
            .await
            .unwrap_or_else(|_| {
                Err(RenderError::Failed(format!(
                    "the page did not finish loading within {} seconds",
                    CAPTURE_TIMEOUT.as_secs()
                )))
            });
        browser.close().await;
        result
    }

    async fn measure(
        &self,
        html: &str,
        widths: &[u32],
        url_fragment: &str,
    ) -> Result<Vec<(u32, u32)>, RenderError> {
        let browser = Browser::launch(&self.require()?).await?;
        // A fresh load per width, since pages may lay out only at load.
        let result = futures::stream::iter(widths.iter().copied())
            .map(|width| {
                let browser = &browser;
                async move {
                    let page = browser.open_page(width, Appearance::Dark, 1.0).await?;
                    let height = browser.load(&page, html, url_fragment).await;
                    browser.close_page(&page).await;
                    Ok::<_, RenderError>((width, height?))
                }
            })
            .buffer_unordered(MEASURE_CONCURRENCY)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>();
        browser.close().await;
        result
    }
}

#[derive(Default)]
struct PageState {
    main_frame_id: String,
    /// The page's bytes, base64, served for [`PAGE_URL`].
    body: Option<Arc<String>>,
    loaded: Option<oneshot::Sender<()>>,
    console: Vec<ConsoleMessage>,
    omitted: usize,
}

type Reply = Result<Value, String>;

#[derive(Default)]
struct Shared {
    pending: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    pages: Mutex<HashMap<String, PageState>>,
    next_id: AtomicU64,
}

struct Page {
    target_id: String,
    session_id: String,
}

struct Browser {
    child: tokio::sync::Mutex<tokio::process::Child>,
    outbox: mpsc::UnboundedSender<Vec<u8>>,
    shared: Arc<Shared>,
    context_id: String,
    stderr: Arc<Mutex<String>>,
    // Removed when the browser is gone.
    _profile: tempfile::TempDir,
}

fn failed(reason: impl Into<String>) -> RenderError {
    RenderError::Failed(reason.into())
}

/// Two pipes for the browser's fd 3 (it reads) and fd 4 (it writes): (browser's read end,
/// our write end), (our read end, browser's write end). All close on exec.
fn pipes() -> std::io::Result<((OwnedFd, OwnedFd), (OwnedFd, OwnedFd))> {
    fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `pipe` succeeded, so both are open descriptors that nothing else owns.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for fd in fds {
            // SAFETY: `fd` is open; this only sets its close-on-exec flag.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        Ok((read, write))
    }
    let to_browser = pipe()?;
    let (ours, theirs) = pipe()?;
    Ok((to_browser, (ours, theirs)))
}

impl Browser {
    async fn launch(executable: &Path) -> Result<Browser, RenderError> {
        use std::os::fd::AsRawFd;
        let profile = tempfile::Builder::new()
            .prefix("kiln-html-preview-")
            .tempdir()
            .map_err(|_| failed("a temporary directory could not be created"))?;
        let ((browser_reads, we_write), (we_read, browser_writes)) =
            pipes().map_err(|_| failed("the browser could not be started"))?;
        let mut command = tokio::process::Command::new(executable);
        command
            .args([
                "--headless=new",
                "--remote-debugging-pipe",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-gpu",
                "--hide-scrollbars",
                "--mute-audio",
                "--block-new-web-contents",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
                // A full Chrome, unlike the headless shell, would otherwise reach for the
                // keychain, sync and component updates.
                "--use-mock-keychain",
                "--password-store=basic",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-default-apps",
                "--disable-extensions",
                "--disable-sync",
            ])
            .args(no_sandbox().then_some("--no-sandbox"))
            .arg(format!(
                "--user-data-dir={}",
                profile.path().join("profile").display()
            ))
            .arg("about:blank")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let (reads, writes) = (browser_reads.as_raw_fd(), browser_writes.as_raw_fd());
        // SAFETY: between fork and exec this only calls async-signal-safe `fcntl`, `dup2` and
        // `close` on descriptors that are open in the child.
        unsafe {
            command.pre_exec(move || {
                // Move both above fd 4 first, so placing one cannot overwrite the other.
                let high_reads = libc::fcntl(reads, libc::F_DUPFD, 10);
                let high_writes = libc::fcntl(writes, libc::F_DUPFD, 10);
                if high_reads < 0
                    || high_writes < 0
                    || libc::dup2(high_reads, 3) < 0
                    || libc::dup2(high_writes, 4) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(high_reads);
                libc::close(high_writes);
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|_| failed("the browser could not be started"))?;
        drop((browser_reads, browser_writes));

        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let tail = stderr.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 2048];
                while let Ok(n) = pipe.read(&mut buffer).await {
                    if n == 0 {
                        break;
                    }
                    let mut tail = tail.lock().unwrap();
                    tail.push_str(&String::from_utf8_lossy(&buffer[..n]));
                    if tail.len() > 2048 {
                        let mut cut = tail.len() - 2048;
                        while !tail.is_char_boundary(cut) {
                            cut += 1;
                        }
                        tail.drain(..cut);
                    }
                }
            });
        }

        let writer = tokio::net::unix::pipe::Sender::from_owned_fd(we_write)
            .map_err(|_| failed("the browser could not be started"))?;
        let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(we_read)
            .map_err(|_| failed("the browser could not be started"))?;
        let (outbox, mut queued) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let mut writer = writer;
            while let Some(message) = queued.recv().await {
                if writer.write_all(&message).await.is_err() {
                    break;
                }
            }
        });
        let shared = Arc::new(Shared::default());
        tokio::spawn(read_loop(reader, shared.clone(), outbox.clone()));

        let mut browser = Browser {
            child: tokio::sync::Mutex::new(child),
            outbox,
            shared,
            context_id: String::new(),
            stderr,
            _profile: profile,
        };
        // Chrome's default context can stall Fetch interception during navigation.
        let context = browser
            .send("Target.createBrowserContext", json!({}), None)
            .await;
        match context {
            Ok(context) => {
                browser.context_id = context["browserContextId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                Ok(browser)
            }
            Err(error) => {
                let output = browser.stderr.lock().unwrap().clone();
                if !output.is_empty() {
                    tracing::warn!(%output, "headless Chrome did not start");
                }
                browser.close().await;
                Err(error)
            }
        }
    }

    async fn send(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, RenderError> {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (reply, answer) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(id, reply);
        enqueue(&self.outbox, id, method, params, session_id);
        match answer.await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(message)) => {
                tracing::debug!(method, %message, "a DevTools command failed");
                Err(failed(format!("{method} failed")))
            }
            Err(_) => Err(failed("the browser exited unexpectedly")),
        }
    }

    async fn open_page(
        &self,
        width: u32,
        appearance: Appearance,
        scale: f64,
    ) -> Result<Page, RenderError> {
        let target = self
            .send(
                "Target.createTarget",
                json!({"url": "about:blank", "browserContextId": self.context_id}),
                None,
            )
            .await?;
        let target_id = target["targetId"].as_str().unwrap_or_default().to_owned();
        let attached = self
            .send(
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
                None,
            )
            .await?;
        let session_id = attached["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        self.shared.pages.lock().unwrap().insert(
            session_id.clone(),
            PageState {
                // A page target's id is its main frame's id.
                main_frame_id: target_id.clone(),
                ..PageState::default()
            },
        );
        let session = Some(session_id.as_str());
        for (method, params) in [
            ("Page.enable", json!({})),
            ("Runtime.enable", json!({})),
            ("Log.enable", json!({})),
            (
                "Emulation.setEmulatedMedia",
                json!({"features": [{"name": "prefers-color-scheme", "value": appearance.as_str()}]}),
            ),
            // No use for WebRTC, whose ICE servers resolve names on their own.
            (
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source": "delete window.RTCPeerConnection; delete window.webkitRTCPeerConnection;", "runImmediately": true}),
            ),
            // The page itself, and every document navigation, which keeps the main frame on it.
            (
                "Fetch.enable",
                json!({"patterns": [
                    {"urlPattern": format!("{PAGE_ORIGIN}/*")},
                    {"urlPattern": "*", "resourceType": "Document"},
                ]}),
            ),
            (
                "Emulation.setDeviceMetricsOverride",
                json!({"width": width, "height": VIEWPORT_HEIGHT, "deviceScaleFactor": scale, "mobile": false}),
            ),
        ] {
            self.send(method, params, session).await?;
        }
        Ok(Page {
            target_id,
            session_id,
        })
    }

    /// Navigates to the page and returns its content height once fonts and layout settle.
    async fn load(&self, page: &Page, html: &str, url_fragment: &str) -> Result<u32, RenderError> {
        let (loaded, on_load) = oneshot::channel();
        {
            let mut pages = self.shared.pages.lock().unwrap();
            let state = pages.entry(page.session_id.clone()).or_default();
            state.body = Some(Arc::new(
                base64::engine::general_purpose::STANDARD.encode(html.as_bytes()),
            ));
            state.loaded = Some(loaded);
        }
        let session = Some(page.session_id.as_str());
        let navigation = self
            .send(
                "Page.navigate",
                json!({"url": format!("{PAGE_URL}{url_fragment}")}),
                session,
            )
            .await?;
        if navigation["errorText"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
        {
            return Err(failed("the page could not be opened"));
        }
        on_load
            .await
            .map_err(|_| failed("the browser exited unexpectedly"))?;
        self.send(
            "Runtime.evaluate",
            json!({"expression": SETTLE_EXPRESSION, "awaitPromise": true}),
            session,
        )
        .await?;
        let measured = self
            .send(
                "Runtime.evaluate",
                json!({"expression": MEASURE_EXPRESSION, "returnByValue": true}),
                session,
            )
            .await?;
        let height = measured["result"]["value"]
            .as_f64()
            .ok_or_else(|| failed("Runtime.evaluate returned an unexpected result"))?;
        Ok(height.ceil().max(0.0) as u32)
    }

    async fn screenshot(
        &self,
        page: &Page,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, RenderError> {
        let shot = self
            .send(
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "captureBeyondViewport": true,
                    "clip": {"x": 0, "y": 0, "width": width, "height": height, "scale": 1},
                }),
                Some(&page.session_id),
            )
            .await?;
        base64::engine::general_purpose::STANDARD
            .decode(shot["data"].as_str().unwrap_or_default())
            .map_err(|_| failed("Page.captureScreenshot returned an unexpected result"))
    }

    fn console_messages(&self, page: &Page) -> Vec<ConsoleMessage> {
        let pages = self.shared.pages.lock().unwrap();
        let Some(state) = pages.get(&page.session_id) else {
            return Vec::new();
        };
        let mut messages = state.console.clone();
        if state.omitted > 0 {
            messages.push(ConsoleMessage {
                level: ConsoleLevel::Warning,
                text: format!("{} more console messages were omitted.", state.omitted),
            });
        }
        messages
    }

    async fn close_page(&self, page: &Page) {
        let _ = self
            .send(
                "Target.closeTarget",
                json!({"targetId": page.target_id}),
                None,
            )
            .await;
        self.shared.pages.lock().unwrap().remove(&page.session_id);
    }

    /// Asks the browser to quit (signals can miss a confined one), then kills what is left.
    async fn close(&self) {
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        enqueue(&self.outbox, id, "Browser.close", json!({}), None);
        let mut child = self.child.lock().await;
        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}

/// Root must opt out of Chrome's sandbox to run; `KILN_CHROME_NO_SANDBOX=1` does it for others
/// (containers without user namespaces).
fn no_sandbox() -> bool {
    // SAFETY: `geteuid` has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    root || std::env::var("KILN_CHROME_NO_SANDBOX").is_ok_and(|v| v == "1")
}

fn enqueue(
    outbox: &mpsc::UnboundedSender<Vec<u8>>,
    id: u64,
    method: &str,
    params: Value,
    session_id: Option<&str>,
) {
    let mut message = json!({"id": id, "method": method, "params": params});
    if let Some(session) = session_id {
        message["sessionId"] = json!(session);
    }
    let mut bytes = message.to_string().into_bytes();
    bytes.push(0);
    let _ = outbox.send(bytes);
}

/// Reads the browser's messages: replies go to their waiters, page events are handled here
/// (serving the page, load, console). At the end, every waiter learns the browser is gone.
async fn read_loop(
    mut reader: tokio::net::unix::pipe::Receiver,
    shared: Arc<Shared>,
    outbox: mpsc::UnboundedSender<Vec<u8>>,
) {
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buffer.extend_from_slice(&chunk[..n]);
        while let Some(end) = buffer.iter().position(|b| *b == 0) {
            let raw: Vec<u8> = buffer.drain(..=end).collect();
            if let Ok(message) = serde_json::from_slice::<Value>(&raw[..raw.len() - 1]) {
                receive(&shared, &outbox, message);
            }
        }
    }
    shared.pending.lock().unwrap().clear();
    for state in shared.pages.lock().unwrap().values_mut() {
        state.loaded = None;
    }
}

fn receive(shared: &Shared, outbox: &mpsc::UnboundedSender<Vec<u8>>, message: Value) {
    if let Some(id) = message["id"].as_u64() {
        if let Some(waiter) = shared.pending.lock().unwrap().remove(&id) {
            let reply = match message.get("error") {
                Some(error) => Err(error["message"].as_str().unwrap_or("error").to_owned()),
                None => Ok(message["result"].clone()),
            };
            let _ = waiter.send(reply);
        }
        return;
    }
    let (Some(session), Some(method)) = (message["sessionId"].as_str(), message["method"].as_str())
    else {
        return;
    };
    let params = &message["params"];
    let mut pages = shared.pages.lock().unwrap();
    let Some(page) = pages.get_mut(session) else {
        return;
    };
    match method {
        "Page.loadEventFired" => {
            if let Some(loaded) = page.loaded.take() {
                let _ = loaded.send(());
            }
        }
        "Fetch.requestPaused" => {
            let request_id = params["requestId"].as_str().unwrap_or_default();
            let url = params["request"]["url"].as_str().unwrap_or_default();
            let url = url.split('#').next().unwrap_or_default();
            let id = shared.next_id.fetch_add(1, Ordering::Relaxed) + 1;
            if url == PAGE_URL
                && let Some(body) = &page.body
            {
                enqueue(
                    outbox,
                    id,
                    "Fetch.fulfillRequest",
                    json!({
                        "requestId": request_id,
                        "responseCode": 200,
                        "responseHeaders": [{"name": "Content-Type", "value": "text/html; charset=utf-8"}],
                        "body": body.as_str(),
                    }),
                    Some(session),
                );
                return;
            }
            // Subframes may show other sites; the main frame stays on the page.
            let other_site_frame = params["resourceType"] == "Document"
                && params["frameId"].as_str() != Some(page.main_frame_id.as_str())
                && !url.starts_with(&format!("{PAGE_ORIGIN}/"));
            if other_site_frame {
                enqueue(
                    outbox,
                    id,
                    "Fetch.continueRequest",
                    json!({"requestId": request_id}),
                    Some(session),
                );
            } else {
                enqueue(
                    outbox,
                    id,
                    "Fetch.failRequest",
                    json!({"requestId": request_id, "errorReason": "AccessDenied"}),
                    Some(session),
                );
            }
        }
        _ => {
            if let Some(console) = console_message(method, params) {
                if page.console.len() >= MAX_CONSOLE_MESSAGES {
                    page.omitted += 1;
                } else {
                    page.console.push(ConsoleMessage {
                        level: console.level,
                        text: clip(&console.text.replace(PAGE_URL, PAGE_NAME)),
                    });
                }
            }
        }
    }
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_CONSOLE_TEXT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn remote_object_text(value: &Value) -> String {
    match &value["value"] {
        Value::String(text) => text.clone(),
        other => value["description"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| match other {
                Value::Null if value.get("value").is_none() => {
                    value["type"].as_str().unwrap_or_default().to_owned()
                }
                other => other.to_string(),
            }),
    }
}

/// `consoleMessageFromEvent`.
fn console_message(method: &str, params: &Value) -> Option<ConsoleMessage> {
    match method {
        "Runtime.consoleAPICalled" => {
            let level = match params["type"].as_str()? {
                "log" | "debug" | "dir" | "dirxml" | "table" | "trace" => ConsoleLevel::Log,
                "info" => ConsoleLevel::Info,
                "warning" => ConsoleLevel::Warning,
                "error" | "assert" => ConsoleLevel::Error,
                _ => return None,
            };
            let text = params["args"]
                .as_array()?
                .iter()
                .map(remote_object_text)
                .collect::<Vec<_>>()
                .join(" ");
            Some(ConsoleMessage { level, text })
        }
        "Runtime.exceptionThrown" => {
            let details = &params["exceptionDetails"];
            let text = details["exception"]["description"]
                .as_str()
                .or_else(|| details["text"].as_str())?;
            Some(ConsoleMessage {
                level: ConsoleLevel::Error,
                text: text.to_owned(),
            })
        }
        "Log.entryAdded" => {
            let entry = &params["entry"];
            let level = match entry["level"].as_str()? {
                "error" => ConsoleLevel::Error,
                "warning" => ConsoleLevel::Warning,
                _ => return None,
            };
            let text = entry["text"].as_str()?;
            let text = match entry["url"].as_str() {
                Some(url) if !url.is_empty() => format!("{text} {url}"),
                _ => text.to_owned(),
            };
            Some(ConsoleMessage { level, text })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_events_read_as_t3_reads_them() {
        let logged = console_message(
            "Runtime.consoleAPICalled",
            &json!({"type": "warning", "args": [{"type": "string", "value": "low"}, {"type": "number", "value": 3, "description": "3"}]}),
        );
        assert_eq!(
            logged,
            Some(ConsoleMessage {
                level: ConsoleLevel::Warning,
                text: "low 3".into()
            })
        );
        let thrown = console_message(
            "Runtime.exceptionThrown",
            &json!({"exceptionDetails": {"text": "Uncaught", "exception": {"type": "object", "description": "ReferenceError: x is not defined"}}}),
        );
        assert_eq!(thrown.unwrap().text, "ReferenceError: x is not defined");
        let network = console_message(
            "Log.entryAdded",
            &json!({"entry": {"level": "error", "text": "Failed to load", "url": "https://x/a.js"}}),
        );
        assert_eq!(network.unwrap().text, "Failed to load https://x/a.js");
        assert_eq!(
            console_message(
                "Log.entryAdded",
                &json!({"entry": {"level": "info", "text": "x"}})
            ),
            None
        );
        assert_eq!(clip(&"é".repeat(501)), format!("{}…", "é".repeat(500)));
    }
}

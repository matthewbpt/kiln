//! Stopping, starting and restarting the server that runs as a process of its own, and noticing
//! when it ends or another one takes the home.

use std::os::unix::process::ExitStatusExt as _;
use std::sync::{Arc, Weak};
use std::time::Duration;

use kiln_server::control::{self, Reply, Request, Work};
use kiln_server::detached;
use kiln_server::home_lock::{self, Holder};

use super::{HostStatus, Hosting, SeparateStart, ServerControl, Settled};
use crate::model::network::{LocalServer, ServerAction, ServerProcess};
use crate::network::{self, DesktopSettings, PortProbe};

/// How often to look whether the server still has the home. While one does, a look takes no lock.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How long the server has to say what it is doing.
const WORK_WAIT: Duration = Duration::from_secs(5);
/// How long a process whose lock is free takes to be reaped, so that its exit status is known.
const EXIT_WAIT: Duration = Duration::from_secs(2);

impl HostStatus {
    /// Uses the server of `home` on `port`.
    pub(super) fn attach(&mut self, home: &std::path::Path, port: u16) {
        let state = kiln_server::runtime_state::read(home).filter(|state| state.port == port);
        self.hosting = Hosting::Attached;
        self.started_by_app = super::attached_to_an_apps(home, port);
        self.port = port;
        self.exposure = super::attached_exposure(home, port);
        self.tailscale = super::attached_tailnet(home, port);
        self.notice = (!self.started_by_app).then(|| {
            format!(
                "Using the kiln-server already running on port {port}. Network access is \
                 set by how that server was started (`--host`)."
            )
        });
        self.server = LocalServer {
            process: state.map(|state| ServerProcess {
                pid: state.pid,
                version: state.server_version,
                started_at: state.started_at,
            }),
            // Any other server writes to its own terminal.
            log: self.started_by_app.then(|| detached::log_file(home)),
            ..self.server.next()
        };
    }

    fn ended(&mut self, crash: Option<String>) {
        self.hosting = Hosting::Stopped;
        self.server.crashed = crash.is_some();
        self.server.process = None;
        self.notice = crash.map(|reason| format!("The server crashed: {reason}."));
        self.tailscale.status = None;
        self.endpoints = Vec::new();
    }
}

impl ServerControl {
    /// What stopping the server now would cut off.
    pub async fn work(&self) -> Result<Work, String> {
        let asked = control::request(&self.home, &Request::Work);
        match tokio::time::timeout(WORK_WAIT, asked).await {
            Ok(Ok(Reply::Work(work))) => Ok(work),
            Ok(Ok(Reply::Refused { reason })) => Err(reason),
            Ok(Ok(other)) => Err(format!("unexpected answer: {other:?}")),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("the server does not answer".to_owned()),
        }
    }

    /// Does `action` to a server that is a process of its own, and returns once it is done.
    /// Refused for the user's own server and while another is under way.
    pub async fn perform(&self, action: ServerAction) -> Result<(), String> {
        let Ok(_one) = self.changing.try_lock() else {
            return Err("The server is already being started or stopped.".to_owned());
        };
        self.status
            .send_modify(|status| status.server.action = Some(action));
        let result = async {
            if action != ServerAction::Start {
                self.stop_server().await?;
            }
            if action != ServerAction::Stop {
                self.start_again().await?;
            }
            Ok(())
        }
        .await;
        self.status
            .send_modify(|status| status.server.action = None);
        result
    }

    /// Starts the server where it was, with what is saved now, or uses one that runs by now.
    async fn start_again(&self) -> Result<(), String> {
        let mut options = self.options.clone();
        let Some(separate) = options.separate.clone() else {
            return Err("This app doesn't run the server as a process of its own.".to_owned());
        };
        let before = self.status();
        // Paired devices know that port.
        options.port = before.port;
        let settings = DesktopSettings::load(&self.home);
        let tailscale = settings.tailscale();
        let start = SeparateStart {
            options: &options,
            separate: &separate,
            exposure: settings.server_exposure_mode,
            environment_id: &before.environment_id,
            tailscale_hostname: tailscale.enabled.then(|| tailscale.effective_hostname()),
        };
        let mut started = None;
        let settled = start.settle(&mut started).await;
        let ends_with_app = started
            .as_ref()
            .is_some_and(super::DetachedServer::ends_with_starter);
        if let Some(started) = started {
            *self.started.lock().unwrap() = Some(Arc::new(started));
        }
        let failed = match &settled {
            Settled::Stopped(reason) => Some(reason.clone()),
            _ => None,
        };
        let addresses = self.tailscale.lock().unwrap().clone();
        self.status.send_modify(|status| {
            settled.show(status, &self.home);
            status.stops_on_quit = ends_with_app;
            status.endpoints = super::endpoints(status, &addresses);
        });
        self.attached.notify_one();
        failed.map_or(Ok(()), Err)
    }

    /// Notices that the server ended, or that another one has the home.
    async fn look(&self) {
        let before = self.status();
        if before.server.action.is_some() {
            return;
        }
        let Ok(found) = home_lock::in_use(&self.home) else {
            return;
        };
        let Some(in_use) = found else {
            if before.hosting == Hosting::Attached {
                let crash = self.crash(&before).await;
                self.change(&before, |status| status.ended(crash));
            }
            return;
        };
        // Without a port it is starting or stopping: the next look tells.
        let Some(Holder {
            pid,
            port: Some(port),
        }) = in_use.holder
        else {
            return;
        };
        let known = before.server.process.as_ref().map(|process| process.pid);
        if before.hosting == Hosting::Attached && known.is_none_or(|known| known == pid) {
            return;
        }
        if network::probe_port(port, &before.environment_id).await == PortProbe::OurServer {
            let addresses = self.tailscale.lock().unwrap().clone();
            self.change(&before, |status| {
                status.attach(&self.home, port);
                // Someone else started it.
                status.stops_on_quit = false;
                status.endpoints = super::endpoints(status, &addresses);
            });
            self.attached.notify_one();
        }
    }

    /// Changes the status unless the app itself has started, stopped or changed the server since
    /// `before`.
    fn change(&self, before: &HostStatus, change: impl FnOnce(&mut HostStatus)) {
        self.status.send_if_modified(|status| {
            let same = status.server == before.server && status.hosting == before.hosting;
            if same {
                change(status);
            }
            same
        });
    }

    /// Why the server that was running ended, if it wasn't stopped.
    async fn crash(&self, before: &HostStatus) -> Option<String> {
        let started = self.started.lock().unwrap().clone();
        let pid = before.server.process.as_ref().map(|process| process.pid);
        if let Some(started) = started.filter(|started| Some(started.pid()) == pid) {
            let mut exited = started.watch_exit();
            let exit = tokio::time::timeout(EXIT_WAIT, exited.wait_for(Option::is_some)).await;
            if let Ok(Ok(exit)) = exit
                && let Some(status) = *exit
            {
                return (!status.success()).then(|| match status.signal() {
                    // "signal: 9 (SIGKILL)"
                    Some(_) => format!("it was ended by {}", status.to_string().replace(':', "")),
                    None => format!("it ended with {status}"),
                });
            }
        }
        // An earlier app started it, so nobody here is told how it ended.
        home_lock::ended_abruptly(&self.home)
            .unwrap_or_default()
            .then(|| "it ended without shutting down".to_owned())
    }
}

/// Keeps the status true to what runs, for as long as the control lives.
pub(super) async fn follow(control: Weak<ServerControl>) {
    loop {
        let Some(this) = control.upgrade() else {
            return;
        };
        this.look().await;
        let running = this.started.lock().unwrap().clone();
        let running = running.filter(|server| server.exited().is_none());
        drop(this);
        let ended = async {
            match running {
                Some(server) => {
                    let _ = server.watch_exit().wait_for(Option::is_some).await;
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = tokio::time::sleep(LOOK_EVERY) => {}
            () = ended => {}
        }
    }
}

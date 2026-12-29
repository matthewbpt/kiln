//! Stopping, starting and restarting the server, and noticing
//! when it ends or another one takes the home.

use std::os::unix::process::ExitStatusExt as _;
use std::sync::{Arc, Weak};
use std::time::Duration;

use kiln_server::control::{self, Reply, Request, Work};
use kiln_server::detached;
use kiln_server::home_lock::{self, Holder};

use super::{HostOptions, HostStatus, Hosting, SeparateStart, ServerControl, Settled};
use crate::model::network::{CutsOff, LocalServer, OtherBuild, ServerAction, ServerProcess};
use crate::network::{self, DesktopSettings, PortProbe};

/// How often to look whether the server still has the home. While one does, a look takes no lock.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// In how many of these looks to ask an older or newer server what it is doing.
const WORK_EVERY: u32 = 3;
/// How long the server has to say what it is doing.
const WORK_WAIT: Duration = Duration::from_secs(5);
/// How long a process whose lock is free takes to be reaped, so that its exit status is known.
const EXIT_WAIT: Duration = Duration::from_secs(2);

/// Why this app's own server could not take over the home.
fn cant_restart(home: &std::path::Path) -> Option<String> {
    kiln_server::database_is_too_new(home).then(|| {
        "A newer build of Kiln has upgraded the database, which this app's own server can't open, \
         so it can't take over. Update the app."
            .to_owned()
    })
}

impl HostStatus {
    /// Uses the home's server on `port`.
    pub(super) fn attach(&mut self, options: &HostOptions, port: u16) {
        let home = &options.home;
        let state = kiln_server::runtime_state::read(home).filter(|state| state.port == port);
        self.hosting = Hosting::Attached;
        self.started_by_app = super::attached_to_an_apps(home, port);
        self.port = port;
        self.exposure = super::attached_exposure(home, port);
        self.tailscale = super::attached_tailnet(home, port);
        let build = state.as_ref().and_then(|state| state.build.as_ref());
        self.notice = match build {
            _ if self.started_by_app => None,
            None => Some(format!(
                "Using the server of an older version of Kiln, already running on port {port}. \
                 Network access is set there."
            )),
            Some(_) => Some(format!(
                "Using the kiln-server already running on port {port}. Network access is \
                 set by how that server was started (`--host`)."
            )),
        };
        self.server = LocalServer {
            other_build: OtherBuild::of(build, &options.separate.build),
            cant_restart: cant_restart(home),
            process: state.map(|state| ServerProcess {
                pid: state.pid,
                version: state.server_version,
                build: state.build,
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
        self.server.gone();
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

    /// Does `action` to the server, and returns once it is done.
    /// Refused for the user's own server and while another is under way.
    pub async fn perform(&self, action: ServerAction) -> Result<(), String> {
        let Ok(_one) = self.changing.try_lock() else {
            return Err("The server is already being started or stopped.".to_owned());
        };
        // Before the stop: afterwards there would be no server at all.
        if action == ServerAction::Restart
            && let Some(reason) = cant_restart(&self.home)
        {
            return Err(reason);
        }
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
        let before = self.status();
        // Paired devices know that port.
        options.port = before.port;
        let settings = DesktopSettings::load(&self.home);
        let tailscale = settings.tailscale();
        let start = SeparateStart {
            options: &options,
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
            settled.show(status, &self.options);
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
        let holder = match found {
            Some(in_use) => in_use.holder,
            None => match self.look_for_an_older(&before).await {
                Some(older) => Some(older),
                None => {
                    if before.hosting == Hosting::Attached {
                        let crash = self.crash(&before).await;
                        self.change(&before, |status| status.ended(crash));
                    }
                    return;
                }
            },
        };
        // Without a port it is starting or stopping: the next look tells.
        let Some(Holder {
            pid,
            port: Some(port),
        }) = holder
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
                status.attach(&self.options, port);
                // Someone else started it.
                status.stops_on_quit = false;
                status.endpoints = super::endpoints(status, &addresses);
            });
            self.attached.notify_one();
        }
    }

    /// The server from before homes had a lock, if one runs. One that this app uses may be too busy
    /// to answer.
    async fn look_for_an_older(&self, before: &HostStatus) -> Option<Holder> {
        let older = super::without_a_lock(&self.home)?;
        let used = before.hosting == Hosting::Attached
            && before.server.process.as_ref().map(|process| process.pid) == Some(older.pid);
        match network::probe_port(older.port?, &before.environment_id).await {
            PortProbe::OurServer => Some(older),
            PortProbe::Occupied { .. } if used => Some(older),
            _ => None,
        }
    }

    /// Finds out what a restart would cut off, while the app suggests one.
    async fn look_at_work(&self) {
        let before = self.status();
        if before.server.other_build.is_none() || before.server.action.is_some() {
            return;
        }
        let cuts_off = self.work().await.map_or(CutsOff::Unknown, CutsOff::Work);
        let known = before
            .server
            .other_build
            .as_ref()
            .map(|other| &other.cuts_off);
        if known == Some(&cuts_off) {
            return;
        }
        self.change(&before, |status| {
            if let Some(other) = &mut status.server.other_build {
                other.cuts_off = cuts_off;
            }
        });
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
    let mut looks: u32 = 0;
    loop {
        let Some(this) = control.upgrade() else {
            return;
        };
        this.look().await;
        if looks.is_multiple_of(WORK_EVERY) {
            this.look_at_work().await;
        }
        looks = looks.wrapping_add(1);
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

//! Stopping, starting and restarting the server, and noticing when it ends or another one takes the
//! home.

use std::os::unix::process::ExitStatusExt as _;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use kiln_server::control::{self, Reply, Request, Work};
use kiln_server::detached;
use kiln_server::home_lock::{self, Holder};
use kiln_server::stop;

use super::{HostOptions, HostStatus, Hosting, SeparateStart, ServerControl, Settled};
use crate::model::network::{Age, CutsOff, LocalServer, OtherBuild, ServerAction, ServerProcess};
use crate::network::{self, DesktopSettings, Exposure, PortProbe};

/// How often to look whether the server still has the home. While one does, a look takes no lock.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// In how many of these looks to ask an older or newer server what it is doing.
const WORK_EVERY: u32 = 3;
/// How long the server has to say what it is doing.
const WORK_WAIT: Duration = Duration::from_secs(5);
/// How long a process whose lock is free takes to be reaped, so that its exit status is known.
const EXIT_WAIT: Duration = Duration::from_secs(2);
/// How long an app that starts gives something that is only just starting on the older server.
const SETTLE_WAIT: Duration = Duration::from_secs(4);
/// How long `kiln-server --version` may take.
const VERSION_WAIT: Duration = Duration::from_secs(10);

/// Why this app's own server could not take over the home.
fn cant_restart(home: &std::path::Path) -> Option<String> {
    kiln_server::database_is_too_new(home).then(|| {
        "A newer build of Kiln has upgraded the database, which this app's own server can't open, \
         so it can't take over. Update the app."
            .to_owned()
    })
}

/// What came of replacing the server if it is idle.
enum Replacement {
    Done,
    /// It goes on, because of this work. Empty: a shell may be about to start a command.
    Busy(Work),
    /// It had gone already. Whatever has the home now was not looked at, so it is left alone.
    Gone,
}

/// What came of an action that the user was not asked about.
#[derive(Debug, PartialEq, Eq)]
pub enum Unasked {
    Done,
    /// The server goes on: a stop would cut this off. `None`: it did not say what, or can't
    /// promise that it is nothing.
    CutsOff(Option<Work>),
}

/// Why a server isn't restarted that the user chose that for.
const REPLACED_MEANWHILE: &str = "The server has stopped or another server has taken its place, so \
     it won't be restarted.";
/// The answer to cancelling a restart that can't be prevented any more.
const RESTART_HAS_BEGUN: &str = "The restart has already begun.";

impl HostStatus {
    /// The process ID of the server that is shown.
    fn pid(&self) -> Option<u32> {
        self.server.process.as_ref().map(|process| process.pid)
    }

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
        let Some(_one) = self.turn_for(action).await? else {
            return Ok(());
        };
        let work = async {
            if action != ServerAction::Start {
                self.stop_now(stop::PATIENCE).await?;
            }
            if action != ServerAction::Stop {
                self.start_again(None).await?;
            }
            Ok(())
        };
        self.show_action(action, work).await
    }

    /// [`Self::perform`] without having asked the user, so only if that cuts nothing off.
    pub async fn perform_unasked(&self, action: ServerAction) -> Result<Unasked, String> {
        match self.turn_for(action).await? {
            Some(_one) => self.do_unasked(action).await,
            None => Ok(Unasked::Done),
        }
    }

    /// The caller holds [`Self::changing`].
    pub(super) async fn do_unasked(&self, action: ServerAction) -> Result<Unasked, String> {
        let since = Instant::now();
        let stops = loop {
            if action == ServerAction::Start {
                break None;
            }
            let Some(pid) = self.apps_server(stop::PATIENCE).await? else {
                break None;
            };
            let request = Request::StopIfIdle { pid };
            let asked = control::request(&self.home, &request);
            // A server drops the request of an app that has given up on it.
            match tokio::time::timeout(WORK_WAIT, asked).await {
                Ok(Ok(Reply::Stopping { .. })) => break Some(pid),
                Ok(Ok(Reply::Busy { work })) if !work.is_empty() => {
                    return Ok(Unasked::CutsOff(Some(work)));
                }
                // A shell may be about to start a command, or another server has the home by now.
                Ok(Ok(Reply::Busy { .. } | Reply::AnotherServer))
                    if since.elapsed() < SETTLE_WAIT => {}
                Ok(Err(_)) if self.is_gone(pid) && since.elapsed() < SETTLE_WAIT => {}
                // One from before the request refuses it, and stops once the user agrees.
                answer => {
                    tracing::info!(?answer, "the server did not stop unasked");
                    return Ok(Unasked::CutsOff(None));
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let work = async {
            if let Some(pid) = stops {
                stop::wait(&self.home, pid, stop::PATIENCE)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
            }
            if action != ServerAction::Start {
                self.has_stopped();
            }
            if action != ServerAction::Stop {
                self.start_again(None).await?;
            }
            Ok(Unasked::Done)
        };
        self.show_action(action, work).await
    }

    /// Waits until nobody else changes the server, for as long as the guard lives. `None`: that has
    /// done `action` already.
    async fn turn_for(
        &self,
        action: ServerAction,
    ) -> Result<Option<tokio::sync::MutexGuard<'_, ()>>, String> {
        let one = match self.changing.try_lock() {
            Ok(one) => one,
            Err(_) if self.status().server.action.is_some() => {
                return Err("The server is already being started or stopped.".to_owned());
            }
            // It is only being asked whether it is idle.
            Err(_) => {
                let pid = |status: HostStatus| status.server.process.map(|process| process.pid);
                let before = pid(self.status());
                let one = self.changing.lock().await;
                if action == ServerAction::Restart && pid(self.status()) != before {
                    return Ok(None);
                }
                one
            }
        };
        // Before the stop: afterwards there would be no server at all.
        if action == ServerAction::Restart
            && let Some(reason) = cant_restart(&self.home)
        {
            return Err(reason);
        }
        Ok(Some(one))
    }

    /// Does `work`, with `action` in the status meanwhile. The caller holds [`Self::changing`].
    pub(super) async fn show_action<T>(
        &self,
        action: ServerAction,
        work: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        self.status.send_modify(|status| {
            status.server.action = Some(action);
            status.server.waits_for_idle = false;
        });
        let result = work.await;
        self.status
            .send_modify(|status| status.server.action = None);
        result
    }

    /// Replaces an older server that an app started, if it is idle, as this app starts. Tried once:
    /// afterwards it is up to the user, so this app never replaces a server over and over.
    pub(super) async fn replace_older(&self) {
        let status = self.status();
        let older = |other: &OtherBuild| other.age == Age::Older;
        let Some(pid) = status.pid() else { return };
        if !status.server.other_build.as_ref().is_some_and(older)
            || !status.started_by_app
            // Said in the notice already.
            || status.server.cant_restart.is_some()
        {
            return;
        }
        let _one = self.changing.lock().await;
        let replaced = async {
            self.can_replace().await?;
            let since = Instant::now();
            loop {
                match self.replace_if_idle(pid, self.options.exposure).await? {
                    Replacement::Busy(work)
                        if work.is_only_starting() && since.elapsed() < SETTLE_WAIT =>
                    {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    Replacement::Busy(_) | Replacement::Done => return Ok(()),
                    Replacement::Gone => {
                        self.look().await;
                        return Ok(());
                    }
                }
            }
        }
        .await;
        self.not_replaced(replaced);
    }

    /// Restarts the server as soon as that cuts nothing off, or (`false`) no longer waits for that.
    /// An error says why it won't, or that it is too late to cancel.
    pub async fn restart_when_idle(&self, wait: bool) -> Result<(), String> {
        if !wait {
            return self.cancel_restart().await;
        }
        let chosen = self.status().pid();
        self.can_replace().await?;
        let mut replaced = false;
        self.status.send_if_modified(|status| {
            replaced = status.pid() != chosen;
            // Under way: too late to change.
            if replaced || status.server.action.is_some() || status.hosting != Hosting::Attached {
                return false;
            }
            status.server.not_replaced = None;
            !std::mem::replace(&mut status.server.waits_for_idle, true)
        });
        match replaced {
            true => Err(REPLACED_MEANWHILE.to_owned()),
            false => Ok(()),
        }
    }

    /// The server may have been asked to stop if it is idle, and stops even if nobody waits for
    /// its answer. So only that answer tells whether the restart was prevented.
    async fn cancel_restart(&self) -> Result<(), String> {
        let mut changes = self.status.subscribe();
        let begun = tokio::select! {
            biased;
            under_way = changes.wait_for(|status| status.server.action.is_some()) => {
                under_way.is_ok_and(|status| status.server.action == Some(ServerAction::Restart))
            }
            // Not being asked any more, or it is all over.
            _one = self.changing.lock() => {
                self.status.send_modify(|status| status.server.waits_for_idle = false);
                self.status.borrow().server.replaced_another
            }
        };
        match begun {
            true => Err(RESTART_HAS_BEGUN.to_owned()),
            false => Ok(()),
        }
    }

    /// Restarts the server if the user waits for it to be idle, and it is.
    async fn look_for_idle(&self) {
        // Someone else is changing it: the next look tells.
        let Ok(_one) = self.changing.try_lock() else {
            return;
        };
        let status = self.status();
        if let Some(pid) = status.pid()
            && status.server.waits_for_idle
        {
            // Of one that is gone, the next look tells.
            let replaced = self.replace_if_idle(pid, None).await;
            self.not_replaced(replaced.map(|_| ()));
        }
    }

    fn not_replaced(&self, result: Result<(), String>) {
        let Err(reason) = result else { return };
        tracing::warn!("the server was not replaced: {reason}");
        self.status.send_modify(|status| {
            status.server.waits_for_idle = false;
            // Otherwise the notice says why none runs.
            if status.hosting == Hosting::Attached {
                status.server.not_replaced = Some(reason);
            }
        });
    }

    /// Whether this app's own server could take over, found out while the other still runs: it is
    /// there, runs, is of this app's build, and can open the database.
    async fn can_replace(&self) -> Result<(), String> {
        let separate = &self.options.separate;
        if let Some(reason) = cant_restart(&self.home) {
            return Err(reason);
        }
        let program = separate.program.display();
        let version = tokio::process::Command::new(&separate.program)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let output = match tokio::time::timeout(VERSION_WAIT, version).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return Err(format!(
                    "This app's own server can't run: {program}: {error}."
                ));
            }
            Err(_) => {
                return Err(format!(
                    "This app's own server, {program}, does not answer."
                ));
            }
        };
        let said = String::from_utf8_lossy(&output.stdout);
        let own = format!("kiln-server {}", separate.build);
        if said.trim() == own {
            return Ok(());
        }
        Err(format!(
            "This app's own server, {program}, is not of the app's build, so it was not used."
        ))
    }

    /// Has the server with this process ID stop if that cuts nothing off, and starts this app's own
    /// in its place. The caller holds [`Self::changing`]. `exposure`: instead of the saved one.
    async fn replace_if_idle(
        &self,
        pid: u32,
        exposure: Option<Exposure>,
    ) -> Result<Replacement, String> {
        let request = Request::StopIfIdle { pid };
        let asked = control::request(&self.home, &request);
        // It stops even if nobody hears the answer, so it gets as long as a stop.
        match tokio::time::timeout(stop::PATIENCE, asked).await {
            Ok(Ok(Reply::Stopping { .. })) => {}
            Ok(Ok(Reply::AnotherServer)) => return Ok(Replacement::Gone),
            Ok(Ok(Reply::Busy { work })) => {
                self.status.send_if_modified(|status| {
                    let Some(other) = &mut status.server.other_build else {
                        return false;
                    };
                    let cuts_off = CutsOff::Work(work.clone());
                    std::mem::replace(&mut other.cuts_off, cuts_off.clone()) != cuts_off
                });
                return Ok(Replacement::Busy(work));
            }
            // Nobody answers between the end of one server and the start of the next.
            Ok(Err(_)) if self.is_gone(pid) => return Ok(Replacement::Gone),
            answer => {
                tracing::warn!(?answer, "asking the server to stop if it is idle");
                return Err(
                    "The server can't restart by itself when nothing is running.".to_owned(),
                );
            }
        }
        self.status
            .send_modify(|status| status.server.action = Some(ServerAction::Restart));
        let result = async {
            stop::wait(&self.home, pid, stop::PATIENCE)
                .await
                .map_err(|error| format!("{error:#}"))?;
            self.status.send_modify(|status| status.ended(None));
            self.start_again(exposure).await
        }
        .await;
        self.status.send_modify(|status| {
            status.server.action = None;
            status.server.replaced_another =
                status.hosting == Hosting::Attached && status.server.other_build.is_none();
        });
        result.map(|()| Replacement::Done)
    }

    /// Whether the server with this process ID no longer has the home.
    fn is_gone(&self, pid: u32) -> bool {
        match home_lock::in_use(&self.home) {
            Ok(Some(in_use)) => in_use.holder.is_some_and(|holder| holder.pid != pid),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Starts the server where it was, with what is saved now, or uses one that runs by now.
    /// `exposure`: instead of the saved one.
    async fn start_again(&self, exposure: Option<Exposure>) -> Result<(), String> {
        let mut options = self.options.clone();
        let before = self.status();
        // Paired devices know that port.
        options.port = before.port;
        let settings = DesktopSettings::load(&self.home);
        let tailscale = settings.tailscale();
        let start = SeparateStart {
            options: &options,
            exposure: exposure.unwrap_or(settings.server_exposure_mode),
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
        if before.server.other_build.is_none()
            || before.server.action.is_some()
            // Asked by [`Self::look_for_idle`] then.
            || before.server.waits_for_idle
        {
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
        this.look_for_idle().await;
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

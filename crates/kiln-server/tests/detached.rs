//! The server as the app starts it: a real `kiln-server` in a process of its own.

mod support;

use std::fs::File;
use std::io::Read as _;
use std::os::fd::FromRawFd as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kiln_server::control::{self, CONTROL_SOCKET, Reply, Request, Work};
use kiln_server::detached::{self, DetachedServer, StartOptions};
use kiln_server::home_lock;
use kiln_server::runtime_state::{self, RuntimeState};
use support::process::{DEADLINE, serve, without_providers};

fn options(home: &Path) -> StartOptions {
    without_providers(home);
    let env = [
        ("HOME", home.as_os_str()),
        ("SHELL", "/bin/sh".as_ref()),
        ("PATH", "/usr/bin:/bin".as_ref()),
    ];
    StartOptions {
        program: env!("CARGO_BIN_EXE_kiln-server").into(),
        home: home.to_path_buf(),
        host: "127.0.0.1".into(),
        port: 0,
        tailscale_hostname: None,
        env: Some(env.map(|(name, value)| (name.into(), value.into())).into()),
        // So that no test leaves one behind.
        ends_with_starter: true,
    }
}

fn until<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(started.elapsed() < DEADLINE, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn listening(server: &DetachedServer, home: &Path) -> RuntimeState {
    until("the server listens", || {
        assert_eq!(server.exited(), None, "{}", server.failure());
        runtime_state::read(home).filter(|state| state.pid == server.pid() && state.port != 0)
    })
}

fn ended(server: &DetachedServer) {
    until("the server ends", || server.exited());
}

fn log(home: &Path) -> String {
    std::fs::read_to_string(detached::log_file(home)).unwrap()
}

#[test]
fn it_runs_apart_from_the_app_and_is_marked_as_the_apps() {
    let home = tempfile::tempdir().unwrap();

    let server = DetachedServer::start(&options(home.path())).unwrap();

    assert!(listening(&server, home.path()).started_by_app);
    // A terminal that closes, or Ctrl-C in it, reaches only its own session.
    // SAFETY: only reads the session of a process this test started.
    let session = unsafe { libc::getsid(server.pid() as libc::pid_t) };
    assert_eq!(session, server.pid() as libc::pid_t);
}

#[test]
fn a_server_the_user_started_is_not_marked() {
    let home = tempfile::tempdir().unwrap();
    let mut server = serve(home.path());
    assert!(!server.listening(home.path()).started_by_app);
}

#[tokio::test]
async fn one_tied_to_the_app_ends_with_it_however_the_app_ends() {
    let home = tempfile::tempdir().unwrap();
    let server = DetachedServer::start(&options(home.path())).unwrap();
    listening(&server, home.path());

    assert!(server.end().await);

    assert!(server.exited().unwrap().success());
    assert_eq!(home_lock::in_use(home.path()).unwrap(), None);

    // The app is gone without a word: its end of the pipe closes with it.
    let server = DetachedServer::start(&options(home.path())).unwrap();
    listening(&server, home.path());
    drop(server);
    until("the server ends", || {
        home_lock::in_use(home.path())
            .unwrap()
            .is_none()
            .then_some(())
    });
}

#[tokio::test]
async fn one_that_is_not_tied_to_the_app_goes_on() {
    let home = tempfile::tempdir().unwrap();
    let mut options = options(home.path());
    options.ends_with_starter = false;
    let server = DetachedServer::start(&options).unwrap();
    let pid = listening(&server, home.path()).pid;

    assert!(!server.end().await);
    drop(server);

    std::thread::sleep(Duration::from_millis(500));
    let holder = home_lock::in_use(home.path()).unwrap().unwrap().holder;
    assert_eq!(holder.unwrap().pid, pid);
    let stop = kiln_server::control::Request::Stop { pid: None };
    kiln_server::control::request(home.path(), &stop)
        .await
        .unwrap();
}

#[test]
fn a_failed_start_gives_its_reason_there_and_in_the_log() {
    let home = tempfile::tempdir().unwrap();
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut options = options(home.path());
    options.port = taken.local_addr().unwrap().port();

    let server = DetachedServer::start(&options).unwrap();
    ended(&server);

    let reason = server.failure();
    let address = format!("binding 127.0.0.1:{}", options.port);
    assert!(reason.contains(&address), "{reason}");
    assert!(!reason.contains('\n'), "{reason}");
    assert!(log(home.path()).contains(&address));
}

#[test]
fn a_start_that_is_killed_says_how_it_ended() {
    let home = tempfile::tempdir().unwrap();
    let server = DetachedServer::start(&options(home.path())).unwrap();
    // SAFETY: signals the process this test started, which nothing has waited for yet.
    unsafe { libc::kill(server.pid() as libc::pid_t, libc::SIGKILL) };
    ended(&server);
    assert!(
        server.failure().contains("signal: 9"),
        "{}",
        server.failure()
    );
}

#[test]
fn each_start_has_its_own_log_and_keeps_the_one_before() {
    let home = tempfile::tempdir().unwrap();
    let mut pids = Vec::new();
    for _ in 0..2 {
        let server = DetachedServer::start(&options(home.path())).unwrap();
        listening(&server, home.path());
        pids.push(server.pid());
        until("it says it listens", || {
            log(home.path()).contains("listening on").then_some(())
        });
        if pids.len() == 1 {
            std::fs::write(home.path().join("first"), log(home.path())).unwrap();
        }
        drop(server);
        until("the server ends", || {
            home_lock::in_use(home.path())
                .unwrap()
                .is_none()
                .then_some(())
        });
    }

    let first = std::fs::read_to_string(home.path().join("first")).unwrap();
    let kept = std::fs::read_to_string(detached::previous_log_file(home.path())).unwrap();
    assert!(kept.starts_with(&first), "{kept}");
    assert_ne!(log(home.path()), kept);
}

/// Two apps started at once each start a server; the one that comes too late must not take the
/// other's log away.
#[test]
fn a_start_that_finds_a_server_leaves_that_ones_log_alone() {
    let home = tempfile::tempdir().unwrap();
    let first = DetachedServer::start(&options(home.path())).unwrap();
    listening(&first, home.path());

    let second = DetachedServer::start(&options(home.path())).unwrap();
    ended(&second);

    assert!(
        second.failure().contains("already used"),
        "{}",
        second.failure()
    );
    assert!(!detached::previous_log_file(home.path()).exists());
    assert!(!log(home.path()).contains("already used"));
    assert_eq!(first.exited(), None);
}

/// The app may have been open since before the profile changed.
#[test]
fn every_start_reads_the_login_shells_environment_afresh() {
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join(".profile");
    let first_path = home.path().join("first-path");
    let second_path = home.path().join("second-path");
    for path in [&first_path, &second_path] {
        std::fs::write(&profile, format!("PATH={}:$PATH\n", path.display())).unwrap();
        let server = DetachedServer::start(&options(home.path())).unwrap();
        listening(&server, home.path());
        let expected = format!("PATH={}:", path.display());
        until("it logs its PATH", || {
            log(home.path()).contains(&expected).then_some(())
        });
        drop(server);
        until("the server ends", || {
            home_lock::in_use(home.path())
                .unwrap()
                .is_none()
                .then_some(())
        });
    }
    assert!(!log(home.path()).contains(&*first_path.to_string_lossy()));
}

/// What an AppImage's runtime leaves an app with: the image's files at `$APPDIR`, for as long as
/// the app runs.
struct Image {
    mount: tempfile::TempDir,
}

impl Image {
    fn new() -> Image {
        let image = Image {
            mount: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(image.program().parent().unwrap()).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_kiln-server"), image.program()).unwrap();
        image
    }

    /// Another version: the same server by way of a script.
    fn newer() -> Image {
        let image = Image::new();
        let script = format!(
            "#!/bin/sh\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_kiln-server")
        );
        std::fs::write(image.program(), script).unwrap();
        image
    }

    fn program(&self) -> PathBuf {
        self.mount.path().join("usr/bin/kiln-server")
    }

    fn options(&self, home: &Path) -> StartOptions {
        let mut options = options(home);
        options.program = self.program();
        let bin = self.mount.path().join("usr/bin");
        options.env = Some(vec![
            ("HOME".into(), home.into()),
            ("SHELL".into(), "/bin/sh".into()),
            (
                "PATH".into(),
                format!("{}:/usr/bin:/bin", bin.display()).into(),
            ),
            ("APPDIR".into(), self.mount.path().into()),
            ("APPIMAGE".into(), "/downloads/Kiln.AppImage".into()),
            ("ARGV0".into(), "./Kiln.AppImage".into()),
            ("OWD".into(), "/downloads".into()),
        ]);
        options
    }
}

/// The program a process runs, as it was started.
fn program_of(pid: u32) -> PathBuf {
    let ps = std::process::Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let args = String::from_utf8(ps.stdout).unwrap();
    args.split_whitespace().next().unwrap().into()
}

fn stopped(home: &Path) {
    until("the server ends", || {
        home_lock::in_use(home).unwrap().is_none().then_some(())
    });
}

#[test]
fn from_an_appimage_it_runs_on_after_the_images_files_are_gone() {
    let home = tempfile::tempdir().unwrap();
    let image = Image::new();
    let mount = image.mount.path().to_path_buf();

    let server = DetachedServer::start(&image.options(home.path())).unwrap();
    listening(&server, home.path());
    drop(image);

    let program = program_of(server.pid());
    assert!(program.starts_with(home.path()), "{}", program.display());
    assert!(program.exists());
    // Nor may what it starts look for things there.
    until("it logs its PATH", || {
        log(home.path()).contains("PATH=").then_some(())
    });
    let log = log(home.path());
    assert!(!log.contains(&*mount.to_string_lossy()), "{log}");
    assert_eq!(server.exited(), None);
}

#[tokio::test]
async fn an_appimages_old_copies_go_but_never_one_that_a_server_runs_from() {
    let home = tempfile::tempdir().unwrap();
    let image = Image::new();
    let mut options = image.options(home.path());
    options.ends_with_starter = false;
    let old = DetachedServer::start(&options).unwrap();
    listening(&old, home.path());
    let old_copy = program_of(old.pid());
    // The app that started it is gone.
    drop(old);

    let newer = Image::newer();
    let refused = DetachedServer::start(&newer.options(home.path())).unwrap();
    ended(&refused);
    drop(refused);
    assert!(old_copy.exists());

    let stop = kiln_server::control::Request::Stop { pid: None };
    kiln_server::control::request(home.path(), &stop)
        .await
        .unwrap();
    stopped(home.path());
    until("the old copy is free", || {
        let server = DetachedServer::start(&newer.options(home.path())).unwrap();
        listening(&server, home.path());
        drop(server);
        stopped(home.path());
        (!old_copy.exists()).then_some(())
    });
}

/// The runtime of an AppImage unmounts it once everything that has its pipe is gone, and nothing
/// uses its folder, which it leaves open as 1023.
#[test]
fn it_keeps_nothing_open_that_the_app_was_started_with() {
    let home = tempfile::tempdir().unwrap();
    let mut ends = [0; 2];
    // SAFETY: `ends` has room for both; they are owned right after, and so is the copy. No other
    // test here opens a thousand files. Without close-on-exec, as a runtime leaves its own.
    let (mut read, write) = unsafe {
        assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
        assert_eq!(libc::dup2(ends[1], 1023), 1023);
        let high = File::from_raw_fd(1023);
        (
            File::from_raw_fd(ends[0]),
            [File::from_raw_fd(ends[1]), high],
        )
    };
    let server = DetachedServer::start(&options(home.path())).unwrap();
    listening(&server, home.path());

    drop(write);

    let (closed, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || closed.send(read.read(&mut [0]).unwrap()));
    assert_eq!(seen.recv_timeout(DEADLINE), Ok(0));
    assert_eq!(server.exited(), None);
}

/// The app has given up on a server that hung, and told the user that it goes on.
#[tokio::test]
async fn a_request_to_stop_if_idle_is_dropped_when_its_client_has_gone_before_the_answer() {
    use std::io::{BufRead as _, Write as _};
    let home = tempfile::tempdir().unwrap();
    let server = DetachedServer::start(&options(home.path())).unwrap();
    listening(&server, home.path());
    let pid = server.pid();
    let mut client =
        std::os::unix::net::UnixStream::connect(home.path().join(CONTROL_SOCKET)).unwrap();
    // The server has the connection before it hangs.
    writeln!(client, r#"{{"type":"work"}}"#).unwrap();
    let mut answer = String::new();
    let mut answers = std::io::BufReader::new(client.try_clone().unwrap());
    answers.read_line(&mut answer).unwrap();
    // SAFETY: plain syscalls, on a process this test started.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };
    // Until it has stopped it can still answer.
    let since = Instant::now();
    loop {
        let ps = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        if ps.stdout.trim_ascii().starts_with(b"T") {
            break;
        }
        assert!(since.elapsed() < DEADLINE, "the server does not stop");
        std::thread::sleep(Duration::from_millis(10));
    }

    writeln!(client, r#"{{"type":"stopIfIdle","pid":{pid}}}"#).unwrap();
    drop((client, answers));
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };

    // It had the request before this one, and still takes work.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let work = control::request(home.path(), &Request::Work).await;
    assert_eq!(work.unwrap(), Reply::Work(Work::default()));
    assert_eq!(server.exited(), None);
    // One that waits for its answer gets it.
    let stopped = control::request(home.path(), &Request::StopIfIdle { pid }).await;
    assert_eq!(stopped.unwrap(), Reply::Stopping { pid });
}

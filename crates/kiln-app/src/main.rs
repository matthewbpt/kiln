//! `kiln`: the desktop app.
//!
//! Starts the server in-process on port 3774 (the same as `kiln-server`), pairs with it and shows
//! it as the "Local" environment next to any saved remote environments. It listens on loopback
//! only until network access is switched on in Settings, which lets the T3 mobile app and other
//! machines pair with it. When a `kiln-server` of the same home already runs on the port, the app
//! uses that one.
//!
//! Before anything else it takes PATH and friends from the user's login shell (as T3 does; see
//! `kiln_server::login_shell`), so a `Kiln.app` started from Finder finds the provider CLIs.
//!
//! Flags:
//!   --no-embedded-server       don't start a server (remote environments only)
//!   --separate-server          run the server as a process of its own, the `kiln-server` beside
//!                              this program, which goes on when the app quits (temporary: this
//!                              will be the only way). It logs to $KILN_HOME/logs/server.log
//!   --stop-server-on-quit      stop that server when the app ends, however it ends, if this app
//!                              started it
//!   --remote-access            allow network access (not saved), until the server stops or the
//!                              setting is changed; ignored, with a notice, for a kiln-server that
//!                              no app started
//!   --local-only               loopback only (not saved), likewise
//!   --pair <link>              pair with a server on startup (pairing link)
//!   --version                  print the version and build, then exit
//!   --install-desktop-entry    (Linux) install `kiln.desktop`, launching this binary, and the
//!                              icons under $XDG_DATA_HOME (default ~/.local/share), then exit
//! Env (the old `T3R_*` names still work for HOME, PORT, DEMO, APPEARANCE and
//! WINDOW_DECORATIONS, with a deprecation warning):
//!   KILN_HOME=dir              state directory (default ~/.kiln; moved from ~/.t3r on first start)
//!   KILN_PORT=N                server port (default 3774; 0: any free port)
//!   KILN_DEMO=1                in-memory demo data instead of real servers
//!   KILN_APPEARANCE=light|dark force an appearance instead of following the system
//!   KILN_EXIT_AFTER=N          quit after N seconds (scripted screenshots); implies
//!                              --stop-server-on-quit
//!   KILN_WINDOW_DECORATIONS=server  (Linux) ask the window manager for its title bar instead
//!                              of drawing ours (the compositor may not offer one)

use std::ffi::OsString;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::*;
use kiln_app::backend::Backend;
use kiln_app::demo::DemoBackend;
use kiln_app::host::{SeparateServer, ServerControl};
use kiln_app::launch::{Launch, LaunchOptions, launch};
use kiln_app::network::Exposure;
use kiln_app::theme;
use kiln_app::ui::Workspace;
use kiln_server::cli::StopSignals;

/// Flags and env → how to start. `None` means the demo backend.
/// `original_env`: this process's environment before it took the login shell's.
fn launch_options(original_env: &[(OsString, OsString)]) -> Option<LaunchOptions> {
    if kiln_server::env_var("KILN_DEMO").is_some_and(|v| !v.is_empty() && v != "0") {
        return None;
    }
    let mut options = LaunchOptions::new(kiln_server::default_home());
    if let Some(port) = kiln_server::env_var("KILN_PORT").and_then(|p| p.parse().ok()) {
        options.port = port;
    }
    let mut separate = false;
    let mut stop_on_quit = exit_after().is_some();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--no-embedded-server" => options.embedded = false,
            "--separate-server" => separate = true,
            "--stop-server-on-quit" => stop_on_quit = true,
            "--remote-access" => options.exposure = Some(Exposure::NetworkAccessible),
            "--local-only" => options.exposure = Some(Exposure::LocalOnly),
            "--pair" => options.pair = args.next(),
            other => eprintln!("kiln: ignoring unknown argument {other:?}"),
        }
    }
    if separate {
        match SeparateServer::beside_this_program() {
            Ok(server) => {
                options.separate = Some(SeparateServer {
                    env: Some(original_env.to_vec()),
                    stop_on_quit,
                    ..server
                });
            }
            Err(error) => tracing::error!("--separate-server: {error}"),
        }
    }
    Some(options)
}

/// `KILN_EXIT_AFTER`.
fn exit_after() -> Option<Duration> {
    let seconds = std::env::var("KILN_EXIT_AFTER").ok()?.parse().ok()?;
    Some(Duration::from_secs(seconds))
}

/// `--install-desktop-entry`: puts Kiln in the desktop's launcher with its icon.
fn install_desktop_entry() -> anyhow::Result<()> {
    let data_home =
        kiln_app::icon::data_home(std::env::var_os("XDG_DATA_HOME"), std::env::home_dir())
            .ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    let exe = std::env::current_exe()?;
    for path in kiln_app::icon::install_desktop_entry(&data_home, &exe)? {
        println!("{}", path.display());
    }
    Ok(())
}

/// Logs go to stderr; when that isn't a terminal (launched from Finder, the Dock or a launcher,
/// where stderr goes nowhere) also to `<KILN_HOME>/logs/kiln.log`. The previous run's log is kept
/// as `kiln.previous.log`.
fn init_logging() {
    use std::io::IsTerminal;
    use tracing_subscriber::fmt::writer::{BoxMakeWriter, MakeWriterExt};

    let filter = kiln_server::log_filter("warn");
    let log_file = (!std::io::stderr().is_terminal())
        .then(|| {
            let dir = kiln_server::default_home().join("logs");
            std::fs::create_dir_all(&dir).ok()?;
            let path = dir.join("kiln.log");
            let _ = std::fs::rename(&path, dir.join("kiln.previous.log"));
            std::fs::File::create(path).ok()
        })
        .flatten();
    let (writer, ansi) = match log_file {
        Some(file) => (
            BoxMakeWriter::new(std::io::stderr.and(std::sync::Mutex::new(file))),
            false,
        ),
        None => (BoxMakeWriter::new(std::io::stderr), true),
    };
    tracing_subscriber::util::SubscriberInitExt::init(kiln_server::log_subscriber_with(
        filter, writer, ansi,
    ));
}

/// Stops the server, if it is to stop with the app, and exits on SIGINT, SIGTERM, SIGHUP or
/// `kiln-server stop`. Send it the server once it has started; a signal that arrives earlier waits
/// for that.
fn stop_on_signal(
    runtime: &tokio::runtime::Runtime,
) -> tokio::sync::watch::Sender<Option<Option<Arc<ServerControl>>>> {
    let (server, started) = tokio::sync::watch::channel(None::<Option<Arc<ServerControl>>>);
    let _guard = runtime.enter();
    match StopSignals::listen() {
        Ok(mut stop) => {
            runtime.spawn(async move {
                let server = || {
                    let mut started = started.clone();
                    async move {
                        let started = started.wait_for(Option::is_some).await;
                        started.ok().and_then(|server| server.clone().flatten())
                    }
                };
                let asked = async {
                    match server().await {
                        Some(server) => server.stop_requested().await,
                        None => std::future::pending().await,
                    }
                };
                let code = tokio::select! {
                    signal = stop.next() => 128 + signal,
                    () = asked => 0,
                };
                let stopped = async {
                    if let Some(server) = server().await {
                        server.shutdown().await;
                    }
                };
                // Asked again (a start or a stop that hangs): leave. The next start ends any
                // provider left behind.
                tokio::select! {
                    () = stopped => {}
                    _ = stop.next() => {}
                }
                std::process::exit(code);
            });
        }
        Err(error) => tracing::warn!(%error, "not watching for signals"),
    }
    server
}

fn main() {
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
    {
        println!("kiln {}", kiln_build::Build::this());
        return;
    }
    if std::env::args()
        .skip(1)
        .any(|arg| arg == "--install-desktop-entry")
    {
        if let Err(error) = install_desktop_entry() {
            eprintln!("kiln: could not install the desktop entry: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    let original_env: Vec<_> = std::env::vars_os().collect();
    // Launched from Finder, the Dock or a launcher, PATH is launchd's minimal one: take the
    // user's login-shell environment (as T3 does) so `claude`, `codex` and `agy` are found.
    // SAFETY: first thing in main; no other thread exists yet.
    let shell_env = unsafe { kiln_server::login_shell::hydrate_process_environment() };
    // A `.app` starts in `/`; T3's packaged app runs its server from the home directory.
    if std::env::current_dir().is_ok_and(|cwd| cwd == std::path::Path::new("/"))
        && let Some(home) = std::env::home_dir()
    {
        let _ = std::env::set_current_dir(home);
    }
    init_logging();
    kiln_server::login_shell::log_outcome(&shell_env);

    // GPUI's executors aren't tokio; backend I/O runs on this runtime and is
    // bridged back through channels (see docs/reference/gpui-libghostty.md).
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();
    let server_to_stop = stop_on_signal(&runtime);

    // UI preferences (theme, default and last-used models) live next to the server data; the
    // demo world keeps none.
    let preferences_path =
        launch_options(&original_env).map(|options| options.home.join("ui-preferences.json"));
    let (backend, launched): (Rc<dyn Backend>, Option<Launch>) = match launch_options(&original_env)
    {
        None => (Rc::new(DemoBackend::new(handle.clone())), None),
        Some(options) => match runtime.block_on(launch(handle.clone(), options)) {
            Ok(launched) => (
                Rc::new(launched.backend.clone()) as Rc<dyn Backend>,
                Some(launched),
            ),
            Err(error) => {
                eprintln!("kiln: could not start: {error:#}");
                std::process::exit(1);
            }
        },
    };

    let server = launched.as_ref().and_then(|launched| launched.host.clone());
    let _ = server_to_stop.send(Some(server.clone()));

    gpui_kit::application()
        .with_assets(kiln_app::assets::AppAssets)
        .run(move |cx: &mut App| {
            #[cfg(target_os = "macos")]
            kiln_app::icon::set_dock_icon();
            kiln_app::init(cx);
            // Quitting on macOS ends the process inside `run`, so the server, and with it every
            // provider, stops here. Blocking: GPUI waits only a moment for a returned future.
            if let Some(server) = server {
                let handle = handle.clone();
                cx.on_app_quit(move |_| {
                    handle.block_on(server.shutdown());
                    async {}
                })
                .detach();
            }

            let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
            gpui_kit::open_window(
                kiln_app::ui::main_window_options(bounds),
                cx,
                move |window, cx| {
                    theme::follow_system_appearance(window, cx);
                    let workspace = cx.new(|cx| {
                        let mut workspace = Workspace::new(backend, window, cx);
                        workspace.set_notification_delivery(kiln_app::notify::platform());
                        if let Some(path) = preferences_path {
                            // First run next to a T3 Code install: offer to bring it over, once.
                            let marker = path.with_file_name("import-offered");
                            workspace.set_preferences_file(path, window, cx);
                            workspace.offer_import_on_first_run(marker, window, cx);
                        }
                        workspace
                    });
                    if let Some(appearance) = theme::forced_appearance() {
                        theme::apply(appearance, cx);
                    }
                    kiln_app::ui::install_quit(&workspace, window.window_handle(), cx);
                    workspace
                },
            )
            .expect("failed to open window");

            cx.on_window_closed(|cx, _| cx.quit()).detach();
            cx.activate(true);

            if let Some(wait) = exit_after() {
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(wait).await;
                    cx.update(|cx| cx.quit());
                })
                .detach();
            }
        });
    if let Some(launched) = launched {
        runtime.block_on(launched.shutdown());
    }
    drop(runtime);
}

//! `t3r`: the desktop app.
//!
//! Starts t3-server in-process on port 3774 (the same as `t3r-server`), pairs with it and shows
//! it as the "Local" environment next to any saved remote environments. It listens on loopback
//! only until network access is switched on in Settings, which lets the T3 mobile app and other
//! machines pair with it. When a `t3r-server` of the same home already runs on the port, the app
//! uses that one.
//!
//! Flags:
//!   --no-embedded-server       don't start the in-process server (remote environments only)
//!   --remote-access            allow network access for this run (not saved)
//!   --local-only               loopback only for this run (not saved)
//!   --pair <link>              pair with a server on startup (pairing link)
//! Env:
//!   T3R_HOME=dir               state directory (default ~/.t3r)
//!   T3R_PORT=N                 server port (default 3774; 0: any free port)
//!   T3R_DEMO=1                 in-memory demo data instead of real servers
//!   T3R_APPEARANCE=light|dark  force an appearance instead of following the system
//!   T3R_EXIT_AFTER=N           quit after N seconds (scripted screenshots)

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::*;
use t3_app::backend::Backend;
use t3_app::demo::DemoBackend;
use t3_app::launch::{Launch, LaunchOptions, launch};
use t3_app::network::Exposure;
use t3_app::theme;
use t3_app::ui::Workspace;

/// Flags and env → how to start. `None` means the demo backend.
fn launch_options() -> Option<LaunchOptions> {
    if std::env::var("T3R_DEMO").is_ok_and(|v| !v.is_empty() && v != "0") {
        return None;
    }
    let mut options = LaunchOptions::new(t3_server::default_home());
    if let Some(port) = std::env::var("T3R_PORT").ok().and_then(|p| p.parse().ok()) {
        options.port = port;
    }
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--no-embedded-server" => options.embedded = false,
            "--remote-access" => options.exposure = Some(Exposure::NetworkAccessible),
            "--local-only" => options.exposure = Some(Exposure::LocalOnly),
            "--pair" => options.pair = args.next(),
            other => eprintln!("t3r: ignoring unknown argument {other:?}"),
        }
    }
    Some(options)
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    // GPUI's executors aren't tokio; backend I/O runs on this runtime and is
    // bridged back through channels (see docs/reference/gpui-libghostty.md).
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();

    // UI preferences (theme, default and last-used models) live next to the server data; the
    // demo world keeps none.
    let preferences_path = launch_options().map(|options| options.home.join("ui-preferences.json"));
    let (backend, launched): (Rc<dyn Backend>, Option<Launch>) = match launch_options() {
        None => (Rc::new(DemoBackend::new(handle.clone())), None),
        Some(options) => match runtime.block_on(launch(handle.clone(), options)) {
            Ok(launched) => (
                Rc::new(launched.backend.clone()) as Rc<dyn Backend>,
                Some(launched),
            ),
            Err(error) => {
                eprintln!("t3r: could not start: {error:#}");
                std::process::exit(1);
            }
        },
    };

    gpui_kit::application()
        .with_assets(t3_app::assets::AppAssets)
        .run(move |cx: &mut App| {
            t3_app::init(cx);

            let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("t3r".into()),
                        appears_transparent: true,
                        traffic_light_position: Some(point(px(16.), px(18.))),
                    }),
                    window_min_size: Some(size(px(720.), px(480.))),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    theme::follow_system_appearance(window, cx);
                    let workspace = cx.new(|cx| {
                        let mut workspace = Workspace::new(backend, window, cx);
                        workspace.set_notification_delivery(t3_app::notify::platform());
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
                    workspace
                },
            )
            .expect("failed to open window");

            cx.on_window_closed(|cx, _| cx.quit()).detach();
            cx.activate(true);

            if let Some(secs) = std::env::var("T3R_EXIT_AFTER")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
            {
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(secs))
                        .await;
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

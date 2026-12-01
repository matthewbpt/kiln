//! Renders the real app (embedded server + saved environments) to a PNG without needing screen
//! recording permission: `GPUI Window::render_to_image`.
//!
//!   cargo run -p t3-app --example screenshot -- out.png [--pair LINK] [--select TITLE]
//!       [--dialog] [--wait SECS] [--dark] [--no-embedded-server] [--demo]
//!       [--terminal SCRIPT] [--palette [QUERY]] [--settings] [--diff]
//!       [--list-mode merged|byMachine|byProject] [--open-shelves]
//! Env: T3R_HOME (use a temp dir!).

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::*;
use t3_app::backend::Backend;
use t3_app::demo::DemoBackend;
use t3_app::launch::{LaunchOptions, launch};
use t3_app::theme;
use t3_app::ui::Workspace;

fn main() {
    let mut args = std::env::args().skip(1);
    let out = args.next().expect("output path");
    let mut options = LaunchOptions::new(t3_server::default_home());
    // Never the app's real port: a screenshot must not collide with a running t3r-server.
    options.port = 0;
    let (mut select, mut dialog, mut wait, mut dark) = (None, false, 4u64, false);
    let (mut demo, mut terminal, mut diff) = (false, None::<String>, false);
    let (mut palette, mut settings) = (None::<String>, false);
    let (mut list_mode, mut open_shelves) = (None::<String>, false);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pair" => options.pair = args.next(),
            "--select" => select = args.next(),
            "--dialog" => dialog = true,
            "--wait" => wait = args.next().and_then(|s| s.parse().ok()).unwrap_or(wait),
            "--dark" => dark = true,
            "--demo" => demo = true,
            "--diff" => diff = true,
            "--settings" => settings = true,
            "--palette" => palette = Some(args.next().unwrap_or_default()),
            "--terminal" => terminal = args.next(),
            "--list-mode" => list_mode = args.next(),
            "--open-shelves" => open_shelves = true,
            "--no-embedded-server" => options.embedded = false,
            other => panic!("unknown argument {other}"),
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (backend, _launched): (Rc<dyn Backend>, _) = if demo {
        (Rc::new(DemoBackend::new(runtime.handle().clone())), None)
    } else {
        let launched = runtime
            .block_on(launch(runtime.handle().clone(), options))
            .expect("launch");
        (Rc::new(launched.backend.clone()), Some(launched))
    };

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            t3_app::init(cx);
            theme::apply(
                if dark {
                    theme::Appearance::Dark
                } else {
                    theme::Appearance::Light
                },
                cx,
            );
            let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
            let (window, view) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                move |window, cx| cx.new(|cx| Workspace::new(backend, window, cx)),
            )
            .expect("window");
            cx.activate(true);
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(wait))
                    .await;
                {
                    let _ = window.update(cx, |_, window, cx| {
                        view.update(cx, |ws, cx| {
                            if let Some(mode) = list_mode
                                .as_deref()
                                .and_then(t3_app::model::SidebarListMode::parse)
                            {
                                ws.set_list_mode(mode, cx);
                            }
                            if open_shelves {
                                ws.open_shelves(cx);
                            }
                            if let Some(title) = &select {
                                let id = ws.state().navigation_order().into_iter().find(|id| {
                                    ws.state()
                                        .thread(id)
                                        .is_some_and(|t| t.title.contains(title.as_str()))
                                });
                                if let Some(id) = id {
                                    ws.select_thread(&id, window, cx);
                                }
                            }
                            if dialog {
                                ws.open_add_environment(window, cx);
                            }
                            if diff {
                                ws.show_diff(cx);
                            }
                            if let Some(query) = &palette {
                                ws.show_palette(query, window, cx);
                            }
                            if settings {
                                ws.open_settings(window, cx);
                            }
                            if let Some(script) = &terminal {
                                ws.set_terminal_command("sh", vec!["-c".into(), script.clone()]);
                                ws.toggle_terminal_for_screenshot(window, cx);
                            }
                        });
                    });
                }
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let image = window.update(cx, |_, window, cx| {
                    // The window may not be ticking frames while unfocused: draw explicitly.
                    let needed = window.draw(cx);
                    needed.clear(cx);
                    window.render_to_image()
                });
                match image {
                    Ok(Ok(image)) => {
                        image.save(&out).expect("save png");
                        eprintln!("saved {out}");
                    }
                    other => eprintln!("render_to_image failed: {other:?}"),
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    drop(runtime);
}

//! `t3r`: the desktop app.
//!
//! Env:
//!   T3R_APPEARANCE=light|dark  force an appearance instead of following the system
//!   T3R_EXIT_AFTER=N           quit after N seconds (scripted screenshots)

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::*;
use t3_app::backend::DemoBackend;
use t3_app::theme;
use t3_app::ui::Workspace;

fn main() {
    // GPUI's executors aren't tokio; backend I/O runs on this runtime and is
    // bridged back through channels (see docs/reference/gpui-libghostty.md).
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            t3_app::init(cx);

            let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
            let backend = Rc::new(DemoBackend::new(handle));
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
                    match theme::forced_appearance() {
                        Some(appearance) => theme::apply(appearance, cx),
                        None => theme::follow_system_appearance(window, cx),
                    }
                    cx.new(|cx| Workspace::new(backend, window, cx))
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
    drop(runtime);
}

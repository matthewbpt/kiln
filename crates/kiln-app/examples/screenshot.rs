//! Renders the real app (its server + saved environments) to a PNG without needing screen
//! recording permission: `GPUI Window::render_to_image`.
//!
//!   cargo run -p kiln-app --example screenshot -- out.png [--pair LINK] [--select TITLE]
//!       [--dialog] [--wait SECS] [--settle SECS] [--dark] [--no-embedded-server] [--demo]
//!       [--terminal SCRIPT] [--palette [QUERY]] [--settings] [--settings-section SLUG] [--scheduled [form]] [--diff]
//!       [--list-mode merged|byMachine|byProject] [--open-shelves] [--hover-thread ID]
//!       [--revert N] [--turn-diff N]
//!       [--files] [--open PATH]... [--expand DIR]... [--source] [--tab N] [--size WxH]
//!       [--git commit|confirm:ACTION|run:ACTION]...
//!       [--attach] [--send-attached] [--view-image N] [--compose TEXT] [--send TEXT]... [--queue] [--usage strip]
//!       [--settings-section usage --usage cost|tokens|limits|day|24h|model:NAME]
//!       [--import PATH [--import-steps N]] [--cite offer|comment|sent] [--hold SECS]
//!       [--diff-comment written|added|sent] [--project PATH] [--terminal-thread choice|TEXT]
//! The server is the built `kiln-server` (`cargo build -p kiln-server`); it stops when the example
//! ends.
//! `--import PATH` opens the import wizard on a T3 data folder; `--import-steps N` presses
//! Continue N times (2 s apart) before the capture.
//! `--settle SECS` waits that long after opening the thread before the shot (default 3; an
//! `html_render` card needs headless Chrome to draw its page).
//! `--attach` puts a generated image and a text file in the composer; `--send-attached` also
//! sends them (with `--demo`, so the transcript shows them as sent).
//! `--view-image N` opens the Nth image (from 0) of the last message that has images, large.
//! `--send TEXT` sends TEXT from the composer (repeat it for several messages; with `--demo`).
//! `--hold SECS` keeps the window open that long after the shot, for `agent-desktop`.
//! `--cite offer` selects words of the demo's first thread's response, so **Cite** shows;
//! `comment` also cites them, `sent` sends the quote and opens its chip.
//! `--diff-comment written` (with `--diff --demo`) writes a comment on lines 4 to 6 of the demo's
//! diff; `added` adds it to the message and opens its chip, `sent` sends it and opens that one.
//! `--project PATH` adds that folder to the server as a project.
//! `--terminal-thread choice` picks Terminal on a new thread's page; any other TEXT is its first
//! message (`""` for none) and starts the thread, `--settle` seconds before the shot.
//! `--compose TEXT` types TEXT in the composer (`@ma` and `/` open the suggestion popup); `--queue`
//! shows the thread working with two messages queued behind it.
//! `--diff` / `--files` / `--tasks` / `--pull-request` open the right panel on Changes / Files /
//! Subagents / Pull request;
//! `--open-task ID` clicks a task of the selected thread (a detail pane, or a read through a link).
//! `--open-link HREF` clicks a transcript link (`crates/x.rs:42`); `--expand-tools` opens the
//! folded turns, tool groups and tool calls' output.
//! `--scroll FRACTION` scrolls the transcript that far down (0 top, 1 end) before the shot, as
//! dragging its scrollbar would.
//! `--select-thread ID` opens a thread by id (tasks are not in the sidebar list).
//! `--hover-thread ID` puts the pointer over that thread's sidebar row (its hover controls).
//! Env: KILN_HOME (use a temp dir!). `KILN_DEMO_DOG1=1` adds DOG1's "Ship DOG1" thread to `--demo`
//! (`--select-thread t-dogfood`: notices, a thread link, an inline image, a secret card).
//! Linux: GPUI cannot render offscreen there, so the example falls back to capturing the live X11
//! window with `import`/`xwininfo`; run it as `env -u WAYLAND_DISPLAY ...` (XWayland).

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::*;
use kiln_app::backend::Backend;
use kiln_app::demo::DemoBackend;
use kiln_app::host::SeparateServer;
use kiln_app::launch::{LaunchOptions, launch};
use kiln_app::theme;
use kiln_app::ui::Workspace;

/// Linux fallback for `render_to_image`: captures the example's window with ImageMagick `import`.
/// Needs the X11 backend (`env -u WAYLAND_DISPLAY`, i.e. XWayland) plus `xwininfo` and `import`.
fn capture_x11_window(out: &str) -> Result<(), String> {
    let run = |program: &str, args: &[&str]| {
        std::process::Command::new(program)
            .args(args)
            .output()
            .map_err(|error| format!("{program}: {error}"))
    };
    let tree = run("xwininfo", &["-root", "-tree"])?;
    let tree = String::from_utf8_lossy(&tree.stdout);
    // The window is titled "Kiln" in the app and untitled in this example: take either, as long as
    // it is a real window (not one of the 1x1 helper windows).
    let id = tree
        .lines()
        .filter(|line| line.contains("(has no name): ()") || line.contains("\"Kiln\": ()"))
        .filter(|line| {
            line.split_whitespace()
                .find(|word| word.contains('+') && !word.starts_with("0x"))
                .and_then(|geometry| geometry.split_once('x'))
                .and_then(|(width, _)| width.parse::<u32>().ok())
                .is_some_and(|width| width > 100)
        })
        .find_map(|line| line.split_whitespace().next())
        .ok_or("no X11 window to capture (run with WAYLAND_DISPLAY unset)")?;
    let status = run("import", &["-window", id, out])?.status;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("import exited {status}"))
}

/// An image (a gradient with a disc) and a text file, to attach.
fn sample_attachments() -> Vec<(&'static str, &'static str, Vec<u8>)> {
    let image = image::RgbaImage::from_fn(320, 220, |x, y| {
        let inside = (x as f32 - 160.).hypot(y as f32 - 110.) < 60.;
        if inside {
            image::Rgba([250, 204, 21, 255])
        } else {
            image::Rgba([(x * 255 / 320) as u8, 90, (y * 255 / 220) as u8, 255])
        }
    });
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .expect("encode");
    vec![
        ("screenshot.png", "image/png", png.into_inner()),
        ("notes.txt", "text/plain", b"remember the milk\n".to_vec()),
    ]
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out = args.next().expect("output path");
    let example = std::env::current_exe().expect("this program's path");
    let server = SeparateServer {
        // Examples are built into a folder of their own beside the programs.
        program: example.with_file_name("../kiln-server"),
        build: kiln_build::Build::this().clone(),
        env: None,
        stop_on_quit: true,
    };
    let mut options = LaunchOptions::new(kiln_server::default_home(), Some(server));
    // Never the app's real port: a screenshot must not collide with a running kiln-server.
    options.port = 0;
    let (mut select, mut dialog, mut wait, mut dark) = (None, false, 4u64, false);
    let mut settle = 3u64;
    let (mut demo, mut terminal, mut diff) = (false, None::<String>, false);
    let (mut tasks, mut select_thread) = (false, None::<String>);
    let mut pull_request = false;
    let mut open_task = None::<String>;
    let (mut palette, mut settings) = (None::<String>, false);
    let mut settings_section: Option<String> = None;
    let mut scheduled = None::<bool>;
    let (mut import, mut import_steps) = (None::<String>, 0usize);
    let mut search_open = false;
    let (mut list_mode, mut open_shelves) = (None::<String>, false);
    let mut hover_thread = None::<String>;
    let mut size_arg = None::<(f32, f32)>;
    let (mut files, mut open_files, mut expand) =
        (false, Vec::<String>::new(), Vec::<String>::new());
    let (mut source, mut tab) = (false, None::<usize>);
    let mut git = Vec::<String>::new();
    let (mut revert, mut turn_diff) = (None::<usize>, None::<u64>);
    let (mut attach, mut send_attached) = (false, false);
    let mut view_image: Option<usize> = None;
    let (mut compose, mut queue) = (None::<String>, false);
    let mut sends: Vec<String> = Vec::new();
    let mut cite = None::<String>;
    let mut diff_comment = None::<String>;
    let mut hold = 0u64;
    let (mut project, mut terminal_thread) = (None::<String>, None::<String>);
    let mut usage: Vec<String> = Vec::new();
    let (mut open_links, mut expand_tools) = (Vec::<String>::new(), false);
    let mut scroll = None::<f32>;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pair" => options.pair = args.next(),
            "--select" => select = args.next(),
            "--dialog" => dialog = true,
            "--wait" => wait = args.next().and_then(|s| s.parse().ok()).unwrap_or(wait),
            "--settle" => settle = args.next().and_then(|s| s.parse().ok()).unwrap_or(settle),
            "--dark" => dark = true,
            "--demo" => demo = true,
            "--diff" => diff = true,
            "--tasks" => tasks = true,
            "--pull-request" => pull_request = true,
            "--open-task" => open_task = args.next(),
            "--select-thread" => select_thread = args.next(),
            "--settings" => settings = true,
            "--settings-section" => {
                settings = true;
                settings_section = args.next();
            }
            "--import" => import = Some(args.next().unwrap_or_default()),
            "--import-steps" => {
                import_steps = args.next().and_then(|s| s.parse().ok()).unwrap_or(0)
            }
            "--scheduled" => scheduled = Some(false),
            "form" if scheduled == Some(false) => scheduled = Some(true),
            "--palette" => palette = Some(args.next().unwrap_or_default()),
            "--search-open" => {
                palette = args.next();
                search_open = true;
            }
            "--terminal" => terminal = args.next(),
            "--list-mode" => list_mode = args.next(),
            "--open-shelves" => open_shelves = true,
            "--hover-thread" => hover_thread = args.next(),
            "--files" => files = true,
            "--open" => open_files.extend(args.next()),
            "--open-link" => open_links.extend(args.next()),
            "--expand-tools" => expand_tools = true,
            "--scroll" => scroll = args.next().and_then(|s| s.parse().ok()),
            "--expand" => expand.extend(args.next()),
            "--source" => source = true,
            "--attach" => attach = true,
            "--view-image" => view_image = args.next().and_then(|s| s.parse().ok()),
            "--compose" => compose = args.next(),
            "--cite" => cite = args.next(),
            "--diff-comment" => diff_comment = args.next(),
            "--project" => project = args.next(),
            "--terminal-thread" => terminal_thread = args.next(),
            "--hold" => hold = args.next().and_then(|s| s.parse().ok()).unwrap_or(0),
            "--send" => sends.extend(args.next()),
            "--queue" => queue = true,
            "--usage" => usage.extend(args.next()),
            "--send-attached" => {
                attach = true;
                send_attached = true;
            }
            "--size" => {
                size_arg = args.next().and_then(|s| {
                    let (w, h) = s.split_once('x')?;
                    Some((w.parse::<f32>().ok()?, h.parse::<f32>().ok()?))
                })
            }
            "--git" => git.extend(args.next()),
            "--revert" => revert = args.next().and_then(|s| s.parse().ok()),
            "--turn-diff" => turn_diff = args.next().and_then(|s| s.parse().ok()),
            "--tab" => tab = args.next().and_then(|s| s.parse().ok()),
            "--no-embedded-server" => options.separate = None,
            other => panic!("unknown argument {other}"),
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (backend, launched): (Rc<dyn Backend>, _) = if demo {
        (Rc::new(DemoBackend::new(runtime.handle().clone())), None)
    } else {
        let launched = runtime
            .block_on(launch(runtime.handle().clone(), options))
            .expect("launch");
        (Rc::new(launched.backend.clone()), Some(launched))
    };

    let add_project = project.map(|path| {
        use kiln_app::model::{Command, EnvironmentId, ProjectId};
        let launched = launched.as_ref().expect("--project needs a server");
        let host = launched.host.as_ref().expect("--project needs a server");
        let title = std::path::Path::new(&path).file_name().unwrap_or_default();
        let command = Command::CreateProject {
            environment_id: EnvironmentId::new(host.status().environment_id),
            project_id: ProjectId::new("screenshot"),
            title: title.to_string_lossy().into_owned(),
            workspace_root: path,
        };
        (launched.backend.clone(), command)
    });

    gpui_kit::application()
        .with_assets(kiln_app::assets::AppAssets)
        .run(move |cx: &mut App| {
            kiln_app::init(cx);
            theme::apply(
                if dark {
                    theme::Appearance::Dark
                } else {
                    theme::Appearance::Light
                },
                cx,
            );
            let (width, height) = size_arg.unwrap_or((1280., 820.));
            let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
            // Linux captures the live window, so it opens the app's own (with its title bar).
            let options = if cfg!(target_os = "linux") {
                kiln_app::ui::main_window_options(bounds)
            } else {
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                }
            };
            let (window, view) = gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| Workspace::new(backend, window, cx))
            })
            .expect("window");
            cx.activate(true);
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(wait))
                    .await;
                if let Some((backend, command)) = add_project {
                    backend.execute(command);
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                }
                {
                    let _ = window.update(cx, |_, window, cx| {
                        view.update(cx, |ws, cx| {
                            if let Some(mode) = list_mode
                                .as_deref()
                                .and_then(kiln_app::model::SidebarListMode::parse)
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
                            if let Some(id) = &select_thread {
                                ws.select_thread(
                                    &kiln_app::model::ThreadId::new(id.as_str()),
                                    window,
                                    cx,
                                );
                            }
                            if let Some(id) = &open_task {
                                ws.open_task_for_screenshot(id, window, cx);
                            }
                            if files {
                                ws.show_right_panel(kiln_app::model::PanelView::Files, cx);
                            }
                            for dir in &expand {
                                ws.toggle_file_dir_for_screenshot(dir, cx);
                            }
                            for path in &open_files {
                                ws.open_file(path, cx);
                            }
                            if expand_tools {
                                ws.expand_tools_for_screenshot(cx);
                            }
                            for href in &open_links {
                                ws.open_link_for_screenshot(href, window, cx);
                            }
                            if source {
                                ws.set_file_mode(kiln_app::model::ViewMode::Source, cx);
                            }
                            if attach {
                                for (name, mime, bytes) in sample_attachments() {
                                    ws.attach_bytes(name, mime, bytes.into(), cx);
                                }
                                if send_attached {
                                    ws.send_for_screenshot(window, cx);
                                }
                            }
                            for text in &sends {
                                ws.compose_for_screenshot(text, window, cx);
                                ws.send_for_screenshot(window, cx);
                            }
                            if let Some(n) = view_image {
                                ws.open_image_for_screenshot(n, window, cx);
                            }
                            if queue {
                                ws.queue_for_screenshot(cx);
                            }
                            if let Some(text) = &compose {
                                ws.compose_for_screenshot(text, window, cx);
                            }
                            if let Some(n) = tab {
                                ws.activate_nth_tab_for_screenshot(n, cx);
                            }
                            for what in &git {
                                ws.git_for_screenshot(what, window, cx);
                            }
                            if dialog {
                                ws.open_add_environment(window, cx);
                            }
                            if tasks {
                                ws.show_right_panel(kiln_app::model::PanelView::Tasks, cx);
                            }
                            if pull_request {
                                ws.show_right_panel(kiln_app::model::PanelView::PullRequest, cx);
                            }
                            if diff {
                                ws.show_right_panel(kiln_app::model::PanelView::Changes, cx);
                            }
                            if let Some(n) = turn_diff {
                                ws.open_turn_diff_for_screenshot(n, cx);
                            }
                            if let Some(n) = revert {
                                ws.begin_revert_for_screenshot(n, cx);
                            }
                            if let Some(query) = &palette {
                                ws.show_palette(query, window, cx);
                            }
                            if let Some(form) = scheduled {
                                ws.scheduled_for_screenshot(form, window, cx);
                            }
                            if settings {
                                use kiln_app::model::settings_nav::SettingsSection;
                                match settings_section.as_deref().and_then(|slug| {
                                    SettingsSection::ALL.into_iter().find(|s| s.slug() == slug)
                                }) {
                                    Some(section) => ws.open_settings_at(section, window, cx),
                                    None => ws.open_settings(window, cx),
                                }
                            }
                            // After Settings, so `--usage` can drive its Usage page.
                            for what in &usage {
                                ws.usage_for_screenshot(what, cx);
                            }
                            if let Some(path) = &import {
                                ws.import_for_screenshot(path, window, cx);
                            }
                            if let Some(script) = &terminal {
                                ws.set_terminal_command("sh", vec!["-c".into(), script.clone()]);
                                ws.toggle_terminal_for_screenshot(window, cx);
                            }
                        });
                    });
                }
                for _ in 0..import_steps {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    let _ = window.update(cx, |_, _, cx| {
                        view.update(cx, |ws, cx| ws.import_continue_for_screenshot(cx))
                    });
                }
                cx.background_executor()
                    .timer(Duration::from_secs(settle))
                    .await;
                if let Some(fraction) = scroll {
                    // Draw first so the list knows its viewport, then scroll and let it settle.
                    let _ = window.update(cx, |_, window, cx| window.draw(cx).clear(cx));
                    let _ = window.update(cx, |_, _, cx| {
                        view.update(cx, |ws, cx| ws.scroll_transcript_to_fraction(fraction, cx))
                    });
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                }
                if search_open {
                    // Open the first message hit, as a click would, and let the list settle on it.
                    let _ = window.update(cx, |_, window, cx| {
                        view.update(cx, |ws, cx| {
                            ws.run_palette_selection_for_screenshot(window, cx)
                        })
                    });
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                }
                // Images decode off the main thread after the first draw that asks for them: draw
                // once to start them, give them a moment, then draw the frame to save.
                let _ = window.update(cx, |_, window, cx| window.draw(cx).clear(cx));
                if let Some(until) = &cite {
                    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
                    let step = |cx: &mut AsyncApp, act: &dyn Fn(&mut Window, &mut App)| {
                        let _ = window.update(cx, |_, window, cx| {
                            act(window, cx);
                            window.render_frame(cx);
                        });
                    };
                    step(cx, &|window, cx| {
                        let row = window.find("message-s4").bounds();
                        let from = row.origin + point(px(1.), px(11.));
                        window.drag(from, from + point(px(420.), px(0.)), cx);
                    });
                    if until != "offer" {
                        step(cx, &|window, cx| window.click("cite-selection", cx));
                        step(cx, &|window, cx| window.input("Is this still true?", cx));
                    }
                    if until == "sent" {
                        step(cx, &|window, cx| window.press("secondary-enter", cx));
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                        step(cx, &|window, cx| {
                            let chip = window
                                .find_by_label("Cited response: Is this still true?, show quote")
                                .bounds()
                                .center();
                            window.drag(chip, chip, cx);
                        });
                    }
                }
                if let Some(text) = &terminal_thread {
                    use gpui_kit::test::TestWindowExt as _;
                    let step = |cx: &mut AsyncApp, act: &dyn Fn(&mut Window, &mut App)| {
                        let _ = window.update(cx, |_, window, cx| {
                            window.render_frame(cx);
                            act(window, cx);
                            window.render_frame(cx);
                        });
                    };
                    step(cx, &|window, cx| window.press("secondary-shift-n", cx));
                    // With no thread open yet it asks for the project: the first one.
                    step(cx, &|window, cx| {
                        if window.try_find("command-palette").is_some() {
                            window.press("secondary-1", cx);
                        }
                    });
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    step(cx, &|window, cx| {
                        if window.try_find("draft-surface-terminal").is_some() {
                            window.click("draft-surface-terminal", cx);
                        } else {
                            eprintln!("--terminal-thread: the choice is not offered here");
                        }
                    });
                    if text != "choice" {
                        let _ = window.update(cx, |_, window, cx| {
                            view.update(cx, |ws, cx| ws.compose_for_screenshot(text, window, cx))
                        });
                        step(cx, &|window, cx| window.click("send", cx));
                        // A window that cannot be seen gets no frames, and the terminal takes its
                        // size from one: draw while the CLI starts.
                        for _ in 0..settle * 5 {
                            cx.background_executor()
                                .timer(Duration::from_millis(200))
                                .await;
                            step(cx, &|_, _| {});
                        }
                    }
                }
                if let Some(until) = &diff_comment {
                    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
                    let step = |cx: &mut AsyncApp, act: &dyn Fn(&mut Window, &mut App)| {
                        let _ = window.update(cx, |_, window, cx| {
                            act(window, cx);
                            window.render_frame(cx);
                        });
                    };
                    step(cx, &|window, cx| {
                        let line = |label| window.find_by_label(label).bounds().center();
                        let from = line("Comment on removed line 4 of sidebar.rs");
                        let to = line("Comment on added line 6 of sidebar.rs");
                        window.drag(from, to, cx);
                    });
                    step(cx, &|window, cx| {
                        window.input("Is the prelude import needed here?", cx)
                    });
                    if until != "written" {
                        step(cx, &|window, cx| window.press("secondary-enter", cx));
                    }
                    if until == "added" {
                        step(cx, &|window, cx| window.press("left", cx));
                        step(cx, &|window, cx| window.press("alt-enter", cx));
                    }
                    if until == "sent" {
                        step(cx, &|window, cx| window.press("enter", cx));
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                        step(cx, &|window, cx| {
                            let chip = window
                                .find_by_label(
                                    "sidebar.rs L4 to L6, show comment and captured lines",
                                )
                                .bounds()
                                .center();
                            window.drag(chip, chip, cx);
                        });
                    }
                }
                if let Some(id) = &hover_thread {
                    // The row's bounds come from the frame just drawn (gpui-kit's test registry).
                    use gpui_kit::test::TestWindowExt as _;
                    let _ = window.update(cx, |_, window, cx| {
                        let Some(row) = window.try_find(SharedString::from(format!("thread-{id}")))
                        else {
                            eprintln!("--hover-thread: no row for {id} in the sidebar");
                            return;
                        };
                        let event = MouseMoveEvent {
                            position: row.bounds().center(),
                            pressed_button: None,
                            modifiers: Modifiers::default(),
                        };
                        window.dispatch_event(PlatformInput::MouseMove(event), cx);
                        window.draw(cx).clear(cx);
                    });
                }
                cx.background_executor().timer(Duration::from_secs(1)).await;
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
                    other => {
                        eprintln!("render_to_image failed: {other:?}");
                        // GPUI's Linux platform cannot render offscreen: grab the live window.
                        if cfg!(target_os = "linux") {
                            match capture_x11_window(&out) {
                                Ok(()) => {
                                    eprintln!("saved {out} (captured with ImageMagick import)")
                                }
                                Err(error) => eprintln!("window capture failed: {error}"),
                            }
                        }
                    }
                }
                cx.background_executor()
                    .timer(Duration::from_secs(hold))
                    .await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    drop(runtime);
}

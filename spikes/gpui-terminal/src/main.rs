//! Feasibility spike: GPUI window + libghostty-vt terminal pane.
//!
//! Run: `cargo run` (from spikes/gpui-terminal).
//! Env:
//!   SPIKE_AUTOTYPE="echo hi\n"  type this into the terminal ~1.5s after
//!                               launch, through the real keystroke path
//!                               (GPUI dispatch → key encoder → PTY).
//!   SPIKE_EXIT_AFTER=5          quit after N seconds (for scripted runs).

mod keys;
mod pty;
mod terminal_view;

use std::time::Duration;

use gpui_kit::component::{ActiveTheme as _, label::Label};
use gpui_kit::*;

use terminal_view::TerminalView;

struct Workspace {
    terminal: Entity<TerminalView>,
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let title = self.terminal.read(cx).title.clone();
        let threads = ["Fix flaky test", "Add diff view", "Port sidebar"];

        div()
            .flex()
            .flex_row()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                // Sidebar placeholder (projects / threads in the real app).
                div()
                    .flex()
                    .flex_col()
                    .w(px(220.))
                    .h_full()
                    .flex_none()
                    .gap_1()
                    .p_3()
                    .pt(px(36.)) // clear the macOS traffic lights
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.border)
                    .child(Label::new("t3-rust").text_sm())
                    .child(div().h(px(8.)))
                    .child(Label::new("PROJECTS").text_xs().text_color(theme.muted_foreground))
                    .children(threads.iter().map(|t| {
                        div()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .text_sm()
                            .child(t.to_string())
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .h(px(32.))
                            .px_3()
                            .flex()
                            .items_center()
                            .border_b_1()
                            .border_color(theme.border)
                            .text_sm()
                            .child(format!("Terminal — {title}")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .p_2()
                            .bg(rgb(0x1d1f21))
                            .child(self.terminal.clone()),
                    ),
            )
    }
}

fn keystrokes_for(text: &str) -> Vec<Keystroke> {
    text.chars()
        .map(|c| {
            let (key, key_char, shift) = match c {
                '\n' => ("enter".to_string(), None, false),
                '\t' => ("tab".to_string(), None, false),
                ' ' => ("space".to_string(), Some(" ".to_string()), false),
                c if c.is_ascii_uppercase() => (
                    c.to_ascii_lowercase().to_string(),
                    Some(c.to_string()),
                    true,
                ),
                c => (c.to_string(), Some(c.to_string()), false),
            };
            Keystroke {
                modifiers: Modifiers {
                    shift,
                    ..Default::default()
                },
                key,
                key_char,
            }
        })
        .collect()
}

fn main() {
    gpui_kit::application().run(|cx: &mut App| {
        gpui_kit::init(cx);

        let bounds = Bounds::new(point(px(120.), px(120.)), size(px(1100.), px(700.)));
        let (window, _ws) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("t3-rust · gpui + libghostty spike".into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            cx,
            |window, cx| {
                let terminal = cx.new(|cx| {
                    TerminalView::new(window, cx).expect("failed to start terminal")
                });
                cx.new(|_| Workspace { terminal })
            },
        )
        .expect("failed to open window");

        cx.on_window_closed(|cx, _| cx.quit()).detach();
        cx.activate(true);

        if let Ok(text) = std::env::var("SPIKE_AUTOTYPE") {
            let text = text.replace("\\n", "\n");
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(1500))
                    .await;
                let _ = window.update(cx, |_, window, cx| {
                    for ks in keystrokes_for(&text) {
                        window.dispatch_keystroke(ks, cx);
                    }
                });
            })
            .detach();
        }
        if let Some(secs) = std::env::var("SPIKE_EXIT_AFTER")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
        {
            cx.spawn(async move |cx| {
                cx.background_executor().timer(Duration::from_secs(secs)).await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        }
    });
}

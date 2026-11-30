//! Command palette (stub): a modal list of a few commands and recent threads.
//! Filtering and the full command set land with UI2.

use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;

use super::{NewThread, Workspace};
use crate::theme::ActiveTokens as _;

const RECENT_THREADS: usize = 6;

impl Workspace {
    pub(super) fn render_palette(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let archived_label = if self.state.show_archived() {
            "Hide archived threads"
        } else {
            "Show archived threads"
        };
        let row = |id: SharedString, icon: IconName, label: SharedString| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .h(px(32.))
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .hover(|s| s.bg(tokens.accent))
                .child(Icon::new(icon).small().text_color(tokens.muted_foreground))
                .child(div().flex_1().truncate().child(label))
        };

        let mut threads: Vec<_> = self
            .state
            .sidebar()
            .into_iter()
            .flat_map(|e| e.projects)
            .flat_map(|p| p.threads)
            .map(|t| (t.id.clone(), t.title.clone(), t.updated_at))
            .collect();
        threads.sort_by_key(|t| std::cmp::Reverse(t.2));
        threads.truncate(RECENT_THREADS);

        let card = div()
            .id("command-palette")
            .flex()
            .flex_col()
            .w(px(560.))
            .max_h(px(420.))
            .p_2()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .px_3()
                    .py_2()
                    .mb_1()
                    .border_b_1()
                    .border_color(tokens.border)
                    .text_color(tokens.muted_foreground)
                    .child("Type a command… (search coming soon)"),
            )
            .child(
                row(
                    "palette-new-thread".into(),
                    IconName::Plus,
                    "New thread".into(),
                )
                .on_click(
                    cx.listener(|this, _, window, cx| this.new_thread(&NewThread, window, cx)),
                ),
            )
            .child(
                row(
                    "palette-add-environment".into(),
                    IconName::Globe,
                    "Add environment…".into(),
                )
                .on_click(cx.listener(|this, _, window, cx| this.open_add_environment(window, cx))),
            )
            .child(
                row(
                    "palette-archived".into(),
                    IconName::Inbox,
                    archived_label.into(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.toggle_show_archived();
                    this.palette_open = false;
                    cx.notify();
                })),
            )
            .child(
                div()
                    .px_3()
                    .pt_3()
                    .pb_1()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child("Recent threads"),
            )
            .children(threads.into_iter().map(|(id, title, _)| {
                row(
                    format!("palette-thread-{}", id.as_str()).into(),
                    IconName::FileText,
                    title.into(),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.palette_open = false;
                    this.select_thread(&id, window, cx);
                }))
            }));

        div()
            .id("palette-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .justify_center()
            .pt(px(96.))
            .bg(black().opacity(0.25))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.palette_open = false;
                    cx.notify();
                }),
            )
            .child(card)
    }
}

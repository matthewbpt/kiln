//! The right panel: the selected thread's changes, its project's files, its tasks and its pull
//! request, one view at a time,
//! switched by tabs at the top. Resizable by its left edge, closable; it remembers the view it
//! was last on (as T3 does for its right panel, which has Diff and Files tabs).

use gpui_kit::component::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::diff_panel::icon_button;
use super::sidebar::TITLEBAR_HEIGHT;
use super::window_frame::claim_press;
use super::{ToggleDiff, ToggleFiles, Workspace};
use crate::model::{Command, PanelView};
use crate::theme::{ActiveTokens as _, Tokens};

pub(crate) const MIN_PANEL_WIDTH: f32 = 320.;
const DEFAULT_PANEL_WIDTH: f32 = 560.;
/// The row of view-specific controls under the tabs.
pub(super) const TOOLBAR_HEIGHT: f32 = 34.;

pub(crate) fn default_width() -> Pixels {
    px(DEFAULT_PANEL_WIDTH)
}

impl Workspace {
    pub fn right_panel_open(&self) -> bool {
        self.state.right_panel().open
    }

    /// Whether the panel is drawn: open, and not beside a read of a thread on another machine
    /// (which has no folder, changes or tasks of its own here).
    pub(super) fn right_panel_shown(&self) -> bool {
        self.right_panel_open()
            && !self
                .state
                .selected()
                .is_some_and(|id| self.state.is_linked(id))
    }

    /// The view the panel is on, or was last on while it is closed.
    pub fn right_panel_view(&self) -> PanelView {
        self.state.right_panel().view
    }

    /// Opens the panel on `view` (scripted setups, screenshots, the tabs).
    pub fn show_right_panel(&mut self, view: PanelView, cx: &mut Context<Self>) {
        let commands = self.state.show_right_panel(view);
        self.after_panel_change(commands, cx);
    }

    /// The header button: opens the panel on the view it was last on, or closes it.
    pub(super) fn toggle_right_panel(&mut self, cx: &mut Context<Self>) {
        let commands = self.state.toggle_right_panel();
        self.after_panel_change(commands, cx);
    }

    fn close_right_panel(&mut self, cx: &mut Context<Self>) {
        self.state.close_right_panel();
        cx.notify();
    }

    /// ⌘D: the changes, or closes the panel when they are what it shows.
    pub(super) fn toggle_diff(&mut self, _: &ToggleDiff, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_view(PanelView::Changes, cx);
    }

    /// ⇧⌘E: the files, or closes the panel when they are what it shows.
    pub(super) fn toggle_files(&mut self, _: &ToggleFiles, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_view(PanelView::Files, cx);
    }

    pub(super) fn toggle_view(&mut self, view: PanelView, cx: &mut Context<Self>) {
        let panel = self.state.right_panel();
        if panel.open && panel.view == view {
            self.close_right_panel(cx);
        } else {
            self.show_right_panel(view, cx);
        }
    }

    /// What follows the panel opening or changing view: the changes are read afresh, the tree's
    /// top level listed (`commands`).
    fn after_panel_change(&mut self, commands: Vec<Command>, cx: &mut Context<Self>) {
        self.run(commands);
        if self.state.right_panel().shows_changes() {
            self.load_diff();
        }
        cx.notify();
    }

    pub(super) fn render_right_panel(
        &mut self,
        tasks: &[crate::model::Task],
        working: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let panel = self.state.right_panel();
        if !self.right_panel_shown() {
            return None;
        }
        let tokens = *cx.tokens();
        let (toolbar, body) = match panel.view {
            PanelView::Changes => self.render_changes_view(cx),
            PanelView::Files => self.render_files_view(&tokens, cx),
            PanelView::Tasks => self.render_tasks_view(tasks, &tokens, cx),
            PanelView::PullRequest => self.render_pull_request_view(cx),
        };
        let tasks_label = if working > 0 {
            format!("Subagents · {working}")
        } else {
            "Subagents".to_owned()
        };
        let pull_request_label = self
            .state
            .selected_pull_request()
            .map(|shown| self.state.pull_request_tab_label(&shown.target));
        let tab = |view: PanelView, id: &'static str, label: String| {
            let active = panel.view == view;
            div()
                .id(id)
                .test_support()
                .role(gpui::Role::Button)
                .aria_label(label.clone())
                .tab_index(0)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .h(px(24.))
                .px_3()
                .rounded(px(5.))
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .when(active, |d| {
                    d.bg(tokens.card).shadow_xs().text_color(tokens.foreground)
                })
                .when(!active, |d| {
                    d.text_color(tokens.muted_foreground)
                        .hover(|s| s.text_color(tokens.foreground))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.show_right_panel(view, cx)))
                .child(label)
        };

        let window_width = window.viewport_size().width;
        let mut max_width = window_width * 0.55;
        if self.state.selected_file_root().is_some() && !self.state.is_drafting() {
            max_width = max_width.min(
                (window_width - self.sidebar_width - px(super::editor::EDITOR_HEADER_WIDTH))
                    .max(px(0.)),
            );
        }
        Some(
            div()
                .id("right-panel")
                .test_support()
                .flex()
                .flex_row()
                .flex_none()
                .w(self.right_panel_width)
                // A narrow window never pushes the panel (and its close button) off screen.
                .max_w(max_width)
                .h_full()
                .border_l_1()
                .border_color(tokens.border)
                .bg(tokens.background)
                .rounded_tr(self.corner_radii.top_right)
                .rounded_br(self.corner_radii.bottom_right)
                .child(
                    // Drag handle straddling the left border.
                    div()
                        .id("right-panel-resize")
                        .flex_none()
                        .w(px(5.))
                        .ml(px(-3.))
                        .h_full()
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.resizing_right_panel = true;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_2()
                                .h(px(TITLEBAR_HEIGHT))
                                .px_3()
                                .border_b_1()
                                .border_color(tokens.border)
                                .when(self.chrome.draws_controls(), |d| {
                                    d.pr(px(super::window_frame::CONTROLS_WIDTH))
                                })
                                .child(claim_press(tabs(
                                    [
                                        Some(tab(
                                            PanelView::Changes,
                                            "right-panel-changes",
                                            "Changes".into(),
                                        )),
                                        Some(tab(
                                            PanelView::Files,
                                            "right-panel-files",
                                            "Files".into(),
                                        )),
                                        Some(tab(
                                            PanelView::Tasks,
                                            "right-panel-tasks",
                                            tasks_label,
                                        )),
                                        pull_request_label.map(|label| {
                                            tab(
                                                PanelView::PullRequest,
                                                "right-panel-pull-request",
                                                label,
                                            )
                                        }),
                                    ]
                                    .into_iter()
                                    .flatten(),
                                    &tokens,
                                )))
                                .child(div().flex_1().min_w_0())
                                .child(claim_press(
                                    icon_button("right-panel-close", IconName::Close, &tokens)
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.close_right_panel(cx)
                                            }),
                                        ),
                                ))
                                .map(|strip| self.title_strip(strip, cx)),
                        )
                        .children(toolbar)
                        .child(body),
                ),
        )
    }
}

/// The segmented control holding the panel's view tabs.
/// It scrolls sideways in a panel too narrow for all of them, which keeps the close button in view.
fn tabs(views: impl IntoIterator<Item = impl IntoElement>, tokens: &Tokens) -> Stateful<Div> {
    div()
        .id("right-panel-tabs")
        .flex()
        .min_w_0()
        .overflow_x_scroll()
        .gap_0p5()
        .p_0p5()
        .rounded_md()
        .bg(tokens.accent)
        .children(views)
}

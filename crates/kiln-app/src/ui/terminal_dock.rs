//! The per-thread terminal drawer: tabs of [`TerminalPane`]s under the composer.

use std::path::PathBuf;

use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_terminal::SpawnOptions;

use super::terminal_pane::{PaneEvent, TerminalPane};
use super::{NewTerminal, ToggleTerminal, Workspace};
use crate::backend::TerminalRequest;
use crate::model::{TerminalTarget, ThreadId};
use crate::theme::{ActiveTokens as _, Tokens};

pub(crate) const MIN_TERMINAL_HEIGHT: f32 = 120.;
const DEFAULT_TERMINAL_HEIGHT: f32 = 280.;

/// The terminals of one thread.
#[derive(Default)]
pub(crate) struct ThreadTerminals {
    pub open: bool,
    pub panes: Vec<TerminalTab>,
    pub active: usize,
    /// Why no terminal is running (remote environment, spawn failure).
    pub notice: Option<String>,
    serial: usize,
}

pub(crate) struct TerminalTab {
    pub pane: Entity<TerminalPane>,
    pub label: String,
    _subscription: Subscription,
}

/// Where a terminal starts: `~` expanded, falling back to the home directory when the path
/// doesn't exist on this machine.
pub fn resolve_cwd(cwd: &str, home: Option<PathBuf>) -> Option<PathBuf> {
    let expanded = match cwd.strip_prefix("~") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            home.clone()?.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(cwd),
    };
    if expanded.is_dir() {
        Some(expanded)
    } else {
        home
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

impl Workspace {
    /// Program (and args) for new terminals; the login shell unless overridden (tests,
    /// screenshots).
    pub fn set_terminal_command(&mut self, program: impl Into<String>, args: Vec<String>) {
        self.terminal_command = Some((program.into(), args));
    }

    /// Opens the terminal drawer (screenshots, scripted setups).
    pub fn toggle_terminal_for_screenshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_terminal(&ToggleTerminal, window, cx);
    }

    pub fn terminal_open(&self) -> bool {
        self.state
            .selected()
            .and_then(|id| self.terminals.get(id))
            .is_some_and(|t| t.open)
    }

    /// Number of terminals of the selected thread.
    pub fn terminal_count(&self) -> usize {
        self.state
            .selected()
            .and_then(|id| self.terminals.get(id))
            .map_or(0, |t| t.panes.len())
    }

    /// The active terminal of the selected thread.
    pub fn active_terminal(&self) -> Option<Entity<TerminalPane>> {
        let t = self.terminals.get(self.state.selected()?)?;
        t.panes.get(t.active).map(|tab| tab.pane.clone())
    }

    pub(super) fn toggle_terminal(
        &mut self,
        _: &ToggleTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        let open = self.terminals.entry(thread.clone()).or_default().open;
        if open {
            self.terminals.get_mut(&thread).expect("entry").open = false;
            self.composer.focus_handle(cx).focus(window, cx);
        } else {
            self.terminals.get_mut(&thread).expect("entry").open = true;
            if self.terminals[&thread].panes.is_empty() {
                self.spawn_terminal(&thread, window, cx);
            } else {
                self.focus_active_terminal(window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn new_terminal(
        &mut self,
        _: &NewTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        self.terminals.entry(thread.clone()).or_default().open = true;
        self.spawn_terminal(&thread, window, cx);
        cx.notify();
    }

    fn focus_active_terminal(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pane) = self.active_terminal() {
            let focus = pane.read(cx).focus_handle().clone();
            focus.focus(window, cx);
        }
    }

    fn spawn_terminal(&mut self, thread: &ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.state.terminal_target(thread);
        let appearance = cx.tokens().appearance;
        let next_serial = self.terminals.entry(thread.clone()).or_default().serial + 1;
        let created = match target {
            TerminalTarget::Local { cwd } => {
                let mut options = match &self.terminal_command {
                    Some((program, args)) => {
                        let mut o = SpawnOptions::command(program.clone());
                        o.args = args.clone();
                        o
                    }
                    None => SpawnOptions::login_shell(),
                };
                options.cwd = resolve_cwd(&cwd, home_dir());
                TerminalPane::start(options, appearance)
                    .map(|started| cx.new(|cx| TerminalPane::new(started, appearance, window, cx)))
                    .map_err(|error| format!("Could not start a shell: {error}"))
            }
            // The shell runs on the thread's server. Ids count from `term-1` per thread, so
            // reopening the drawer (or the app) reattaches to the terminals still running there.
            TerminalTarget::Remote {
                environment_id,
                cwd,
            } => {
                self.backend
                    .open_terminal(TerminalRequest {
                        environment_id,
                        thread_id: thread.clone(),
                        terminal_id: format!("term-{next_serial}"),
                        cwd,
                        cols: 80,
                        rows: 24,
                    })
                    .ok_or_else(|| "This environment isn't connected.".to_owned())
                    .and_then(|link| {
                        let started = TerminalPane::start_remote(appearance)
                            .map_err(|error| format!("Could not start a terminal: {error}"))?;
                        Ok(cx.new(|cx| {
                            TerminalPane::new_remote(started, link, appearance, window, cx)
                        }))
                    })
            }
            TerminalTarget::Unsupported => Err("There is no terminal for this thread.".to_owned()),
        };
        let pane = match created {
            Ok(pane) => pane,
            Err(notice) => {
                self.terminals.entry(thread.clone()).or_default().notice = Some(notice);
                return;
            }
        };
        let subscription = cx.subscribe_in(&pane, window, {
            let thread = thread.clone();
            let pane = pane.downgrade();
            move |this, _, event: &PaneEvent, window, cx| match event {
                PaneEvent::TitleChanged => cx.notify(),
                PaneEvent::Exited { success: true } => {
                    if let Some(pane) = pane.upgrade() {
                        this.close_terminal_pane(&thread, &pane, window, cx);
                    }
                }
                PaneEvent::Exited { success: false } => cx.notify(),
                PaneEvent::AddToChat { text } => {
                    if let Some(pane) = pane.upgrade() {
                        this.add_terminal_to_chat(&thread, &pane, text, window, cx);
                    }
                }
            }
        });
        let entry = self.terminals.entry(thread.clone()).or_default();
        entry.serial += 1;
        entry.notice = None;
        entry.panes.push(TerminalTab {
            pane: pane.clone(),
            label: format!("Terminal {}", entry.serial),
            _subscription: subscription,
        });
        entry.active = entry.panes.len() - 1;
        let focus = pane.read(cx).focus_handle().clone();
        focus.focus(window, cx);
    }

    fn close_terminal_pane(
        &mut self,
        thread: &ThreadId,
        pane: &Entity<TerminalPane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        pane.read(cx).close_remote();
        let Some(entry) = self.terminals.get_mut(thread) else {
            return;
        };
        entry.panes.retain(|tab| &tab.pane != pane);
        entry.active = entry.active.min(entry.panes.len().saturating_sub(1));
        if entry.panes.is_empty() {
            entry.open = false;
            self.composer.focus_handle(cx).focus(window, cx);
        } else {
            self.focus_active_terminal(window, cx);
        }
        cx.notify();
    }

    pub(super) fn render_terminal_dock(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let tokens = *cx.tokens();
        let thread = self.state.selected()?.clone();
        let entry = self.terminals.get(&thread).filter(|t| t.open)?;
        let active = entry.active;
        let tabs: Vec<_> = entry
            .panes
            .iter()
            .enumerate()
            .map(|(ix, tab)| {
                let title = {
                    let t = tab.pane.read(cx).title();
                    if t.is_empty() {
                        tab.label.clone()
                    } else {
                        t.to_owned()
                    }
                };
                (ix, title, tab.pane.clone())
            })
            .collect();
        let notice = entry.notice.clone();
        let body = tabs.get(active).map(|(_, _, pane)| pane.clone());

        let tab_row = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(px(32.))
            .px_2()
            .border_b_1()
            .border_color(tokens.border)
            .child(
                Icon::new(IconName::SquareTerminal)
                    .small()
                    .text_color(tokens.muted_foreground),
            )
            .children(tabs.iter().map(|(ix, title, pane)| {
                let ix = *ix;
                let selected = ix == active;
                let close_thread = thread.clone();
                let pane = pane.clone();
                let select_thread = thread.clone();
                div()
                    .id(SharedString::from(format!("terminal-tab-{ix}")))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .h(px(24.))
                    .max_w(px(180.))
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .when(selected, |d| {
                        d.bg(tokens.accent).text_color(tokens.foreground)
                    })
                    .when(!selected, |d| d.text_color(tokens.muted_foreground))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(t) = this.terminals.get_mut(&select_thread) {
                            t.active = ix;
                        }
                        this.focus_active_terminal(window, cx);
                        cx.notify();
                    }))
                    .child(div().truncate().child(title.clone()))
                    .child(
                        div()
                            .id(SharedString::from(format!("terminal-close-{ix}")))
                            .cursor_pointer()
                            .rounded_sm()
                            .hover(|s| s.bg(tokens.border))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_terminal_pane(&close_thread, &pane, window, cx);
                            }))
                            .child(Icon::new(IconName::Close).size_3()),
                    )
            }))
            .child(
                div()
                    .id("terminal-new")
                    .cursor_pointer()
                    .p_1()
                    .rounded_md()
                    .text_color(tokens.muted_foreground)
                    .hover(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.new_terminal(&NewTerminal, window, cx)
                    }))
                    .child(Icon::new(IconName::Plus).small()),
            )
            .child(div().flex_1())
            .child(
                div()
                    .id("terminal-hide")
                    .cursor_pointer()
                    .p_1()
                    .rounded_md()
                    .text_color(tokens.muted_foreground)
                    .hover(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_terminal(&ToggleTerminal, window, cx)
                    }))
                    .child(Icon::new(IconName::ChevronDown).small()),
            );

        Some(
            div()
                .id("terminal-dock")
                .flex()
                .flex_col()
                .flex_none()
                .h(self.terminal_height)
                .border_t_1()
                .border_color(tokens.border)
                .bg(tokens.background)
                .child(
                    // Drag handle straddling the top border.
                    div()
                        .id("terminal-resize")
                        .h(px(5.))
                        .mt(px(-3.))
                        .w_full()
                        .flex_none()
                        .cursor_row_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.resizing_terminal = true;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        ),
                )
                .child(tab_row)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .p(px(6.))
                        .bg(terminal_background(&tokens))
                        .when_some(body, |d, pane| d.child(pane))
                        .when_some(notice, |d, text| d.child(notice_view(text, &tokens))),
                ),
        )
    }
}

fn terminal_background(tokens: &Tokens) -> Hsla {
    tokens.code_background
}

fn notice_view(text: String, tokens: &Tokens) -> impl IntoElement + use<> {
    div()
        .p_3()
        .text_sm()
        .text_color(tokens.muted_foreground)
        .child(text)
}

pub(crate) fn default_height() -> Pixels {
    px(DEFAULT_TERMINAL_HEIGHT)
}

#[cfg(test)]
mod tests {
    use super::resolve_cwd;

    #[test]
    fn tilde_expands_and_missing_directories_fall_back_to_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join("work/x")).unwrap();
        assert_eq!(
            resolve_cwd("~/work/x", Some(home.clone())),
            Some(home.join("work/x"))
        );
        assert_eq!(
            resolve_cwd(home.join("work").to_str().unwrap(), Some(home.clone())),
            Some(home.join("work"))
        );
        assert_eq!(
            resolve_cwd("/definitely/not/here", Some(home.clone())),
            Some(home)
        );
        assert_eq!(resolve_cwd("/definitely/not/here", None), None);
    }
}

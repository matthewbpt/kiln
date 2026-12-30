//! Terminal threads: the new-thread page's choice of Chat or Terminal, and the provider's own CLI
//! in the thread's main area, where the composer and conversation of a Chat thread are.
//!
//! The CLI runs on the thread's server, on this computer too, so it outlives the app: the pane
//! only attaches to the server's terminal ([`AGENT_TERMINAL_ID`]). One stays attached while its
//! thread or its terminal is out of sight.

use gpui_kit::accesskit::Toggled;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_protocol::terminal::AGENT_TERMINAL_ID;

use super::Workspace;
use super::linked::read_only_composer_bar;
use super::settings::{heading, hint};
use super::terminal_pane::{PaneEvent, TerminalPane};
use crate::backend::TerminalRequest;
use crate::model::{ProgramStatus, Surface, ThreadId};
use crate::theme::{ActiveTokens as _, Tokens};

/// A Terminal thread's CLI, as this window shows it.
pub(super) struct AgentTerminal {
    pane: Entity<TerminalPane>,
    _subscription: Subscription,
}

/// One of the options of [`choice`].
struct ChoiceOption {
    id: SharedString,
    label: &'static str,
    /// Its accessible name.
    name: SharedString,
    icon: IconName,
    selected: bool,
}

/// Two or more options side by side, one of them on. Each is a radio button to screen readers and
/// a tab stop.
fn choice(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    options: [ChoiceOption; 2],
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
    pick: impl Fn(&mut Workspace, usize, &mut Window, &mut Context<Workspace>) + Copy + 'static,
) -> AnyElement {
    let tokens = *tokens;
    div()
        .id(id.into())
        .test_support()
        .role(Role::RadioGroup)
        .aria_label(label.into())
        .flex()
        .flex_none()
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded_md()
        .bg(tokens.muted)
        .children(options.into_iter().enumerate().map(|(ix, option)| {
            div()
                .id(option.id)
                .test_support()
                .flex()
                .items_center()
                .gap_1()
                .h(px(22.))
                .px_2()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .border_1()
                .border_color(transparent_black())
                .map(|d| {
                    if option.selected {
                        d.bg(tokens.background)
                            .border_color(tokens.border)
                            .text_color(tokens.foreground)
                    } else {
                        d.text_color(tokens.muted_foreground)
                            .hover(|s| s.text_color(tokens.foreground))
                    }
                })
                .focus_visible(|s| s.border_color(tokens.primary))
                .role(Role::RadioButton)
                .aria_label(option.name)
                .aria_toggled(if option.selected {
                    Toggled::True
                } else {
                    Toggled::False
                })
                .tab_index(0)
                .on_click(cx.listener(move |this, _, window, cx| pick(this, ix, window, cx)))
                .child(Icon::new(option.icon).xsmall())
                .child(option.label)
        }))
        .into_any_element()
}

/// Chat or Terminal. `suffix` tells these options from others like them, to a screen reader.
fn surface_choice(
    id: &str,
    label: impl Into<SharedString>,
    suffix: &str,
    surface: Surface,
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
    pick: impl Fn(&mut Workspace, Surface, &mut Context<Workspace>) + Copy + 'static,
) -> AnyElement {
    let option = |of: Surface, slug: &str, label: &'static str, icon| ChoiceOption {
        id: format!("{id}-{slug}").into(),
        label,
        name: format!("{label}{suffix}").into(),
        icon,
        selected: surface == of,
    };
    choice(
        id.to_owned(),
        label,
        [
            option(Surface::Chat, "chat", "Chat", IconName::Bot),
            option(
                Surface::Terminal,
                "terminal",
                "Terminal",
                IconName::SquareTerminal,
            ),
        ],
        tokens,
        cx,
        move |this, ix, _, cx| pick(this, [Surface::Chat, Surface::Terminal][ix], cx),
    )
}

impl Workspace {
    /// Chat or Terminal, for the thread a draft will start. `None` where there is no choice.
    pub(super) fn render_draft_surface(
        &self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let surface = self.state.draft_surface()?;
        Some(surface_choice(
            "draft-surface",
            "Run the thread as",
            "",
            surface,
            tokens,
            cx,
            |this, surface, cx| {
                this.state.set_draft_surface(surface);
                cx.notify();
            },
        ))
    }

    /// Settings → Threads: Chat or Terminal for each provider's new threads. `None` where no
    /// machine of this app has Terminal threads.
    pub(super) fn render_default_surfaces(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tokens = *cx.tokens();
        let providers = self.state.terminal_providers();
        if providers.is_empty() {
            return None;
        }
        let rows = providers.into_iter().enumerate().map(|(ix, provider)| {
            let driver = provider.default_instance_id();
            let name = provider.label();
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .px_4()
                .py_3()
                .when(ix > 0, |row| row.border_t_1().border_color(tokens.border))
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(name))
                .child(surface_choice(
                    &format!("default-surface-{driver}"),
                    format!("Start new {name} threads as"),
                    &format!(" for {name}"),
                    self.state.default_surface(driver),
                    &tokens,
                    cx,
                    move |this, surface, cx| {
                        this.state.set_default_surface(driver, surface);
                        this.save_preferences(cx);
                        cx.notify();
                    },
                ))
        });
        let card = div()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.card)
            .children(rows);
        Some(
            div()
                .id("default-surfaces")
                .test_support()
                .flex()
                .flex_col()
                .gap_2()
                .pt_4()
                .child(heading("Start new threads as", &tokens))
                .child(hint(
                    "Terminal runs the provider's own CLI. You can still choose for each thread. \
                     This app remembers it and uses it on every machine that supports it. Threads \
                     started by agents, Telegram, scheduled tasks or other apps don't use it.",
                    &tokens,
                ))
                .child(card)
                .into_any_element(),
        )
    }

    /// The header's switch between a Terminal thread's terminal and its conversation.
    pub(super) fn render_thread_surface(
        &self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if !self.state.runs_in_terminal(thread) {
            return None;
        }
        let terminal = self.state.shows_terminal(thread);
        Some(choice(
            "thread-surface",
            "Show",
            [
                ChoiceOption {
                    id: "thread-surface-terminal".into(),
                    label: "Terminal",
                    name: "Terminal".into(),
                    icon: IconName::SquareTerminal,
                    selected: terminal,
                },
                ChoiceOption {
                    id: "thread-surface-conversation".into(),
                    label: "Conversation",
                    name: "Conversation".into(),
                    icon: IconName::BookOpen,
                    selected: !terminal,
                },
            ],
            tokens,
            cx,
            |this, ix, window, cx| this.show_conversation(ix == 1, window, cx),
        ))
    }

    /// Shows the open Terminal thread's conversation, or its terminal, which then takes the keys.
    pub(super) fn show_conversation(
        &mut self,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        self.state.show_conversation(&thread, on);
        self.activate_file_tab(&crate::model::TabId::Chat, cx);
        self.sync_agent_terminal(window, cx);
        self.focus_main(window, cx);
        cx.notify();
    }

    /// The open thread's CLI, once this window has attached to it.
    pub fn agent_terminal(&self) -> Option<Entity<TerminalPane>> {
        let agent = self.agents.get(self.state.selected()?)?;
        Some(agent.pane.clone())
    }

    /// Focuses where the open thread is typed to: its CLI, or its composer. A Terminal thread's
    /// conversation has neither, so the window keeps its shortcuts.
    pub(super) fn focus_main(&self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.state.selected();
        if !selected.is_some_and(|id| self.state.runs_in_terminal(id)) {
            self.composer.focus_handle(cx).focus(window, cx);
        } else if let Some(pane) = self
            .agent_terminal()
            .filter(|_| selected.is_some_and(|id| self.state.shows_terminal(id)))
        {
            let focus = pane.read(cx).focus_handle().clone();
            focus.focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
    }

    /// Before a frame: attaches to the CLI the open thread shows, and moves the keys along when
    /// what had them (the composer, a CLI) made way for something else.
    pub(super) fn sync_agent_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.state.selected().cloned();
        let shown = selected.filter(|id| self.state.shows_terminal(id));
        if let Some(thread) = &shown
            && !self.agents.contains_key(thread)
        {
            self.attach_agent(thread, window, cx);
        }
        let left = self.agents.iter().any(|(id, agent)| {
            Some(id) != shown.as_ref() && agent.pane.read(cx).focus_handle().is_focused(window)
        });
        let covered = self
            .state
            .selected()
            .is_some_and(|id| self.state.runs_in_terminal(id))
            && self.composer.focus_handle(cx).is_focused(window);
        if left || covered {
            self.focus_main(window, cx);
        }
    }

    fn attach_agent(&mut self, thread: &ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        // The server's, whether or not that is this computer: a local one would end with the app.
        let Some(environment_id) = self.state.thread_environment(thread) else {
            return;
        };
        let request = TerminalRequest {
            environment_id,
            thread_id: thread.clone(),
            terminal_id: AGENT_TERMINAL_ID.to_owned(),
            // Attaching never starts it, so there is no folder to name.
            cwd: String::new(),
            cols: 80,
            rows: 24,
        };
        let Some(link) = self.backend.open_terminal(request) else {
            return;
        };
        let appearance = cx.tokens().appearance;
        let started = match TerminalPane::start_remote(appearance) {
            Ok(started) => started,
            Err(error) => {
                self.notice = Some(format!("Could not show the terminal: {error}"));
                return;
            }
        };
        let pane = cx.new(|cx| {
            TerminalPane::new_remote(started, link, appearance, window, cx).without_add_to_chat()
        });
        // Ended or not, it stays: its last output and why it ended are worth reading.
        let id = thread.clone();
        let subscription = cx.subscribe(&pane, move |this, pane, _: &PaneEvent, cx| {
            if pane.read(cx).status() == ProgramStatus::Running {
                this.state.cli_runs(&id);
            }
            cx.notify();
        });
        self.agents.insert(
            thread.clone(),
            AgentTerminal {
                pane,
                _subscription: subscription,
            },
        );
    }

    /// The thread's CLI, filling the main area, with what is to be said of it underneath.
    pub(super) fn render_agent_terminal(
        &self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let agent = self.agents.get(thread);
        let status = agent.map_or_else(Default::default, |agent| agent.pane.read(cx).status());
        let notice = self.state.cli_notice(thread, status);
        let resume = self.state.can_resume_cli(thread, status);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("agent-terminal")
                    .test_support()
                    .role(Role::Terminal)
                    .aria_label(format!("{} terminal", self.state.cli_name(thread)))
                    // For a screen reader's Click; the pointer's press focuses the pane itself.
                    .on_click(cx.listener(|this, _, window, cx| this.focus_main(window, cx)))
                    .flex_1()
                    .min_h_0()
                    .p(px(6.))
                    .bg(tokens.code_background)
                    .children(agent.map(|agent| agent.pane.clone())),
            )
            .children(notice.map(|notice| {
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(tokens.border)
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(Icon::new(IconName::Info).small().flex_none())
                    .child(
                        div()
                            .id("cli-notice")
                            .test_support()
                            .role(Role::Status)
                            .aria_label(notice.clone())
                            .flex_1()
                            .min_w_0()
                            .child(notice),
                    )
                    .children(resume.then(|| {
                        Button::new("resume-cli")
                            .primary()
                            .small()
                            .label("Resume")
                            .accessibility_label("Resume")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.resume_cli(window, cx)),
                            )
                    }))
            }))
    }

    /// What the CLI asks, to be answered here as well as in its terminal, above `bar`.
    pub(super) fn with_cli_requests(
        &mut self,
        bar: Div,
        tokens: &Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let children = self.render_child_requests(tokens, window, cx);
        let question = self.render_question_card(window, cx);
        let approval = self.render_approval_card(tokens, window, cx);
        let cards: Vec<_> = children
            .into_iter()
            .chain(question)
            .chain(approval)
            .collect();
        let asked = (!cards.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .items_center()
                .w_full()
                .gap_2()
                .px_6()
                .pb_2()
                .children(cards)
        });
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .children(asked)
            .child(bar)
    }

    /// Starts the open thread's CLI again, which then takes the keys.
    fn resume_cli(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(thread) = self.state.selected().cloned() {
            let command = self.state.resume_cli(&thread);
            self.execute(command);
            self.focus_main(window, cx);
            cx.notify();
        }
    }

    /// Stands where the composer would under a Terminal thread's conversation.
    pub(super) fn terminal_thread_bar(
        &self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let text = format!("This thread runs in {}.", self.state.cli_name(thread));
        let running = self.state.composer_running();
        let stop = running.then(|| self.stop_button(cx).into_any_element());
        let parts = [
            Icon::new(IconName::SquareTerminal)
                .small()
                .text_color(tokens.muted_foreground)
                .into_any_element(),
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .child(text)
                .into_any_element(),
            Button::new("open-agent-terminal")
                .ghost()
                .small()
                .label("Open terminal")
                .accessibility_label("Open terminal")
                .on_click(
                    cx.listener(|this, _, window, cx| this.show_conversation(false, window, cx)),
                )
                .into_any_element(),
        ];
        read_only_composer_bar("terminal-thread-bar", tokens, parts.into_iter().chain(stop))
    }
}

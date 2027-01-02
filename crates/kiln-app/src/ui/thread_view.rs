//! Main pane: thread header, virtualized transcript, composer.

use std::sync::Arc;

use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::base::SelectableText;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{Icon, IconName, Sizable as _, spinner::Spinner};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::sidebar::TITLEBAR_HEIGHT;
use super::window_frame::claim_press;
use crate::model::path_links;
use crate::model::timeline::{self, TimelineRow};
use crate::model::{
    ApprovalDecision, ApprovalState, ItemKind, LinkCardStatus, NoticeTone, PlanStepStatus,
    QuestionState, SecretCardStatus, ThreadStatus, ToolStatus, TranscriptItem,
};
use crate::model::{ItemId, SubagentStatus, TaskCard, ThreadId};
use crate::theme::{ActiveTokens as _, Tokens};

/// Max width of transcript and composer content (T3's `--chat-content-max-width`).
pub(crate) const CONTENT_MAX_WIDTH: f32 = 736.;

/// Why the request above can't be answered in the app.
fn no_answer_here(why: &str, tokens: &Tokens) -> impl IntoElement + use<> {
    div()
        .id("no-answer-here")
        .test_support()
        .role(Role::Status)
        .aria_label(why.to_owned())
        .pl_5()
        .text_xs()
        .text_color(tokens.muted_foreground)
        .child(why.to_owned())
}

impl Workspace {
    pub(super) fn render_main(
        &mut self,
        task_counts: crate::model::TaskCounts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tokens = *cx.tokens();
        let main = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(tokens.background);

        if self.state.is_drafting() {
            return self.render_draft_page(window, cx);
        }
        self.draft_branch_input = None;
        let Some(thread) = self.state.selected_thread().cloned() else {
            let has_projects = self.state.has_projects();
            let key = if cfg!(target_os = "macos") {
                "⌘N"
            } else {
                "Ctrl+N"
            };
            let unreported = self
                .state
                .environments()
                .iter()
                .any(|env| !self.state.projects_loaded(&env.id));
            let (message, button) = if has_projects {
                (
                    format!("Select a thread, or press {key} to start one"),
                    "New thread",
                )
            } else if unreported {
                // The button and the shortcut both run `new_thread`, which opens the chooser
                // when a thread can start without a project, and otherwise adds a project.
                let (action, button) = if self.state.new_thread_choices().is_empty() {
                    ("add a folder", "Add project")
                } else {
                    ("start a thread", "New thread")
                };
                (
                    format!("Waiting for projects, or press {key} to {action}"),
                    button,
                )
            } else {
                (
                    format!("Add a project to get started, or press {key} to pick a folder"),
                    "Add project",
                )
            };
            return main.child(self.render_empty_header(&tokens, cx)).child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .text_color(tokens.muted_foreground)
                    .child(
                        div()
                            .id("empty-state-message")
                            .test_support()
                            .role(gpui::Role::Label)
                            .aria_label(message.clone())
                            .child(message),
                    )
                    .child(
                        Button::new("empty-state-action")
                            .primary()
                            .small()
                            .label(button)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.new_thread(&super::NewThread, window, cx)
                            })),
                    ),
            );
        };

        if self.state.is_linked(&thread.id) {
            return self.render_linked_main(&thread, cx);
        }

        let status = self
            .state
            .thread_status(&thread.id)
            .unwrap_or(ThreadStatus::Idle);
        let project = self
            .state
            .project(&thread.project_id)
            .map(|p| p.name.clone())
            .unwrap_or_default();

        let model = format!(
            "{} · {}",
            thread.model.provider.label(),
            self.state.thread_model_label(&thread)
        );
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .h(px(TITLEBAR_HEIGHT))
            .px_4()
            .border_b_1()
            .border_color(tokens.border)
            .children(
                self.back_to_parent(&thread.id, &tokens, cx)
                    .map(|back| claim_press(div().flex().flex_none().child(back))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .id("thread-title")
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(thread.title.clone()),
                    )
                    .child(div().flex_none().child(status_pill(status, &tokens))),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .children(
                        super::pull_requests::header_chip(
                            "thread-pull-request",
                            &thread.pull_requests,
                            &tokens,
                        )
                        .map(|chip| claim_press(div().flex().child(chip))),
                    )
                    .children(
                        super::issues::header_chip(
                            "thread-issue",
                            self.issue_rows(&thread),
                            &tokens,
                        )
                        .map(|chip| claim_press(div().flex().child(chip))),
                    )
                    .child(chip(IconName::Folder, project, &tokens))
                    .when_some(thread.branch.clone(), |d, b| {
                        d.child(chip(IconName::Network, b, &tokens))
                    })
                    .when_some(thread.worktree_path.clone(), |d, w| {
                        d.child(chip(IconName::FolderOpen, w, &tokens))
                    })
                    .child(
                        chip(IconName::Bot, model.clone(), &tokens)
                            .id("thread-model")
                            .test_support()
                            .role(gpui::Role::Label)
                            .aria_label(model),
                    ),
            )
            .child(
                claim_press(div().flex().flex_none().items_center().gap_3())
                    .children(self.render_thread_surface(&thread.id, &tokens, cx))
                    .children(self.editor_control(&thread.id, cx))
                    .children(self.git_actions_control(&thread.id, &tokens, cx))
                    .children(self.tasks_button(task_counts, &tokens, cx))
                    .child(
                        div()
                            .id("toggle-right-panel")
                            .test_support()
                            .flex_none()
                            .cursor_pointer()
                            .p_1()
                            .rounded_md()
                            .text_color(tokens.muted_foreground)
                            .hover(|s| s.bg(tokens.accent))
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new("Toggle side panel")
                                    .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_right_panel(cx)))
                            .child(Icon::new(IconName::PanelRight).small()),
                    )
                    .child(
                        div()
                            .id("toggle-terminal")
                            .flex_none()
                            .cursor_pointer()
                            .p_1()
                            .rounded_md()
                            .text_color(tokens.muted_foreground)
                            .hover(|s| s.bg(tokens.accent))
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new("Toggle terminal")
                                    .build(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_terminal(&super::ToggleTerminal, window, cx)
                            }))
                            .child(Icon::new(IconName::SquareTerminal).small()),
                    ),
            );
        let header = self.main_title_strip(header, cx);

        let list = list(
            self.transcript.clone(),
            cx.processor(|this, ix: usize, window, cx| this.render_item(ix, window, cx)),
        )
        .size_full();

        let git_strip = self.git_notice_strip(&thread.id, &tokens, cx);
        let tabs = self.render_file_tabs(cx);
        if let Some(file_view) = self.render_file_view(window, cx) {
            // A file tab is up: it takes the place of the chat (and its composer).
            return main
                .child(header)
                .children(git_strip)
                .children(tabs)
                .child(file_view)
                .children(self.render_terminal_dock(cx));
        }

        if self.state.shows_terminal(&thread.id) {
            return main
                .child(header)
                .children(git_strip)
                .children(tabs)
                .child(self.render_agent_terminal(&thread.id, &tokens, cx))
                .children(self.render_terminal_dock(cx));
        }
        let runs_in_terminal = self.state.runs_in_terminal(&thread.id);

        main.child(header)
            .children(git_strip)
            .children(tabs)
            .children(self.render_thread_find(&thread.id, &tokens, cx))
            .children(self.render_citation_notice(&tokens, cx))
            .children(self.render_cite_offer(&tokens, cx))
            .child(
                div()
                    .id("transcript")
                    .test_support()
                    .relative()
                    .text_size(px(14.))
                    .line_height(px(22.))
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(self.selection_pointer(cx))
                    .children(self.render_transcript_scrollbar(cx))
                    .children(self.state.find_target().map(|target| {
                        let query = target.query.clone();
                        div()
                            .id("find-pill")
                            .test_support()
                            .absolute()
                            .top_2()
                            .right_4()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pl_3()
                            .pr_1()
                            .py_1()
                            .rounded_full()
                            .border_1()
                            .border_color(tokens.border)
                            .bg(tokens.popover)
                            .shadow_md()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(format!("Found “{query}”"))
                            .child(
                                Button::new("find-dismiss")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Clear the highlight")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.clear_find_target();
                                        cx.notify();
                                    })),
                            )
                    }))
                    .when(
                        self.rows.is_empty()
                            && self.state.transcript(&thread.id).items().is_empty(),
                        |d| {
                            d.child(
                                div()
                                    .id("empty-transcript")
                                    .test_support()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(tokens.muted_foreground)
                                    .child(if runs_in_terminal {
                                        "Nothing recorded yet"
                                    } else {
                                        "Send a message to get started"
                                    }),
                            )
                        },
                    ),
            )
            .child(match self.state.subagent_bar(&thread.id) {
                // Its provider runs it: no composer (T3's `ProviderSubagentBar`).
                Some(bar) => self.subagent_bar(&bar, &tokens, cx),
                None if runs_in_terminal => {
                    let bar = self.terminal_thread_bar(&thread.id, &tokens, cx);
                    self.with_cli_requests(bar, &tokens, window, cx)
                }
                None => self.render_composer(window, cx),
            })
            .children(self.render_terminal_dock(cx))
    }

    /// The transcript's vertical scrollbar, on its right edge, while it is taller than its
    /// viewport. Dragging the thumb or clicking the track scrolls the list (gpui-component's
    /// `Scrollbar` over the list's state, so reaching the end sticks to new output again);
    /// screen readers see a scrollbar they can page and set.
    fn render_transcript_scrollbar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let fraction = self.transcript_scroll_fraction()?;
        let page = |down: bool, this: WeakEntity<Self>| {
            move |_: Option<&accesskit::ActionData>, _: &mut Window, cx: &mut App| {
                this.update(cx, |this, cx| this.page_transcript(down, cx))
                    .ok();
            }
        };
        let this = cx.entity().downgrade();
        let set_value = {
            let this = this.clone();
            move |data: Option<&accesskit::ActionData>, _: &mut Window, cx: &mut App| {
                let percent = match data {
                    Some(accesskit::ActionData::NumericValue(value)) => *value,
                    Some(accesskit::ActionData::Value(value)) => {
                        let Ok(value) = value.trim().trim_end_matches('%').parse() else {
                            return;
                        };
                        value
                    }
                    _ => return,
                };
                this.update(cx, |this, cx| {
                    this.scroll_transcript_to_fraction((percent / 100.) as f32, cx)
                })
                .ok();
            }
        };
        Some(
            div()
                .id("transcript-scrollbar")
                .test_support()
                .absolute()
                .top_0()
                .right_0()
                .bottom_0()
                .w(Scrollbar::width())
                .role(Role::ScrollBar)
                .aria_label("Conversation scroll position")
                .aria_orientation(Orientation::Vertical)
                .aria_min_numeric_value(0.)
                .aria_max_numeric_value(100.)
                .aria_numeric_value_step(1.)
                .aria_numeric_value((f64::from(fraction) * 100.).round())
                .on_a11y_action(AccessibleAction::Increment, page(true, this.clone()))
                .on_a11y_action(AccessibleAction::ScrollDown, page(true, this.clone()))
                .on_a11y_action(AccessibleAction::Decrement, page(false, this.clone()))
                .on_a11y_action(AccessibleAction::ScrollUp, page(false, this))
                .on_a11y_action(AccessibleAction::SetValue, set_value)
                // Shown whenever the conversation overflows, whatever the system's auto-hide
                // setting, so where you are in a long thread is always in view.
                .child(Scrollbar::vertical(&self.transcript).mode(ScrollbarMode::Always)),
        )
    }

    fn render_empty_header(&self, tokens: &Tokens, cx: &mut Context<Self>) -> Div {
        let header = div()
            .flex_none()
            .h(px(TITLEBAR_HEIGHT))
            .border_b_1()
            .border_color(tokens.border);
        self.main_title_strip(header, cx)
    }

    /// One row of the conversation (see [`TimelineRow`]).
    pub(super) fn render_item(
        &mut self,
        ix: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = *cx.tokens();
        let Some(thread) = self.list_thread.clone() else {
            return div().into_any_element();
        };
        let Some(row) = self.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        let first = ix == 0;
        let last = ix + 1 == self.rows.len();
        let pad = |body: AnyElement| {
            div()
                .w_full()
                .flex()
                .justify_center()
                .px_6()
                .pt(px(if first { 24. } else { 4. }))
                .pb(px(if last { 24. } else { 4. }))
                .child(div().w_full().max_w(px(CONTENT_MAX_WIDTH)).child(body))
                .into_any_element()
        };
        let items = self.state.transcript(&thread).items();
        let item = match &row {
            TimelineRow::Item(item) => items.get(*item).cloned(),
            TimelineRow::Thinking => return pad(reasoning_line("Thinking", true, &tokens)),
            TimelineRow::Reasoning { label, active, .. } => {
                return pad(reasoning_line(label, *active, &tokens));
            }
            TimelineRow::TurnFold {
                key,
                label,
                expanded,
            } => {
                return pad(self.render_turn_fold(&thread, key, label, *expanded, &tokens, cx));
            }
            TimelineRow::Tool(line) => {
                let Some(item) = items.get(line.ix).cloned() else {
                    return div().into_any_element();
                };
                return pad(self.render_tool_line(&item, &line.label, ix, &tokens, cx));
            }
            TimelineRow::WorkGroup {
                anchor,
                summary,
                lines,
                expanded,
                live,
                failed,
            } => {
                let lines: Vec<(Arc<TranscriptItem>, String)> = lines
                    .iter()
                    .filter_map(|line| Some((items.get(line.ix)?.clone(), line.label.clone())))
                    .collect();
                return pad(self.render_work_group(
                    anchor, summary, &lines, *expanded, *live, *failed, ix, &tokens, cx,
                ));
            }
        };
        let Some(item) = item else {
            return div().into_any_element();
        };
        let body = self.render_item_body(&item, &tokens, cx);
        let found_here = self.is_thread_find_hit(&thread, &item.id)
            || self
                .state
                .find_target()
                .is_some_and(|target| target.message_id.as_deref() == Some(item.id.as_str()));
        let body = if found_here {
            // The message a search opened: a soft band, so it stands out where the list landed.
            div()
                .id(SharedString::from(format!("found-{}", item.id.as_str())))
                .test_support()
                .px_3()
                .py_2()
                .rounded_lg()
                .border_l_2()
                .border_color(tokens.warning)
                .bg(tokens.warning.opacity(0.12))
                .child(body)
                .into_any_element()
        } else {
            body
        };
        pad(body)
    }

    /// "Worked for 23s ›": a finished turn's folded work; a click opens or closes it.
    fn render_turn_fold(
        &self,
        thread: &ThreadId,
        key: &str,
        label: &str,
        expanded: bool,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (thread, key_owned) = (thread.clone(), key.to_owned());
        div()
            .flex()
            .child(
                div()
                    .id(SharedString::from(format!("turn-fold-{key}")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .mx(px(-8.))
                    .rounded_md()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.accent).text_color(tokens.foreground))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.toggle_turn_expanded(&thread, &key_owned);
                        this.refresh_rows(&[]);
                        cx.notify();
                    }))
                    .child(label.to_owned())
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall(),
                    ),
            )
            .into_any_element()
    }

    /// The icon a tool call's line leads with, by what it did (T3's `workEntryIconName`).
    fn tool_icon(item: &TranscriptItem, tokens: &Tokens) -> AnyElement {
        let ItemKind::ToolCall { call, status, .. } = &item.kind else {
            return div().into_any_element();
        };
        let entry = timeline::tools::ToolEntry {
            call,
            status: *status,
        };
        if *status == ToolStatus::Running {
            return Spinner::new()
                .xsmall()
                .color(tokens.muted_foreground)
                .into_any_element();
        }
        if timeline::tools::failed(&entry) {
            return Icon::new(IconName::CircleX)
                .xsmall()
                .text_color(tokens.error)
                .into_any_element();
        }
        use timeline::tools::Action;
        let icon = match timeline::tools::action(call) {
            // The composer menu's icon for a skill.
            _ if timeline::tools::is_skill(call) => {
                return Icon::new(AssetIcon::Sparkles)
                    .xsmall()
                    .text_color(tokens.muted_foreground)
                    .into_any_element();
            }
            Action::Command => IconName::SquareTerminal,
            Action::Read => IconName::Eye,
            Action::Edit => IconName::FileText,
            Action::CodeSearch => IconName::Search,
            Action::Search => IconName::Globe,
            Action::T3("delegate" | "task-status" | "task-cancel") => IconName::Bot,
            Action::T3(_) => IconName::Asterisk,
            Action::Other => IconName::Settings,
        };
        Icon::new(icon)
            .xsmall()
            .text_color(tokens.muted_foreground)
            .into_any_element()
    }

    /// One tool call's line: what it did; a click shows its output.
    fn render_tool_line(
        &self,
        item: &TranscriptItem,
        label: &str,
        row: usize,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ItemKind::ToolCall { detail, call, .. } = &item.kind else {
            return div().into_any_element();
        };
        let root = self
            .list_thread
            .as_ref()
            .and_then(|t| self.state.file_root_of(t))
            .map(|r| r.cwd);
        let expanded = self.state.is_expanded(&item.id);
        let id = item.id.clone();
        // Output that only repeats the line (an edit's path) is not worth opening
        // (`buildToolCallExpandedBody`).
        let repeats = |text: &str| {
            text == label.trim()
                || matches!(call, crate::model::ToolCallKind::FileChange { path } if path.trim() == text)
        };
        let has_detail = !detail.trim().is_empty() && !repeats(detail.trim());
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .id(SharedString::from(format!("item-{}", item.id.as_str())))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_0p5()
                    .mx(px(-8.))
                    .rounded_md()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .when(has_detail, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(tokens.accent))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.toggle_item_expanded(&id);
                                this.transcript.remeasure_items(row..row + 1);
                                cx.notify();
                            }))
                    })
                    .child(div().flex_none().child(Self::tool_icon(item, tokens)))
                    .child(div().flex_1().min_w_0().truncate().child(label.to_owned())),
            )
            .when(expanded && has_detail, |d| {
                d.child(linked_code_block(
                    &item.id,
                    detail,
                    root.as_deref(),
                    tokens,
                    cx.entity().downgrade(),
                ))
            })
            .into_any_element()
    }

    /// Consecutive tool calls under one summary ("Ran 2 commands and read 1 thread"); open, a
    /// line per call.
    #[allow(clippy::too_many_arguments)]
    fn render_work_group(
        &self,
        anchor: &ItemId,
        summary: &str,
        lines: &[(Arc<TranscriptItem>, String)],
        expanded: bool,
        live: bool,
        failed: bool,
        row: usize,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let toggle = anchor.clone();
        let icon: AnyElement = if live {
            Spinner::new()
                .xsmall()
                .color(tokens.muted_foreground)
                .into_any_element()
        } else if failed {
            Icon::new(IconName::CircleX)
                .xsmall()
                .text_color(tokens.error)
                .into_any_element()
        } else {
            lines
                .last()
                .map(|(item, _)| Self::tool_icon(item, tokens))
                .unwrap_or_else(|| div().into_any_element())
        };
        div()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .id(SharedString::from(format!(
                        "work-group-{}",
                        anchor.as_str()
                    )))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_0p5()
                    .mx(px(-8.))
                    .rounded_md()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.accent).text_color(tokens.foreground))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.toggle_group_expanded(&toggle);
                        this.refresh_rows(&[]);
                        cx.notify();
                    }))
                    .child(div().flex_none().child(icon))
                    .child(div().min_w_0().truncate().child(summary.to_owned()))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .xsmall(),
                    ),
            )
            .when(expanded, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .ml(px(7.))
                        .pl_3()
                        .border_l_1()
                        .border_color(tokens.border)
                        .children(
                            lines
                                .iter()
                                .map(|(item, label)| {
                                    self.render_tool_line(item, label, row, tokens, cx)
                                })
                                .collect::<Vec<_>>(),
                        ),
                )
            })
            .into_any_element()
    }

    /// T3's inline task card: the task, its status dot and label, how long it ran; a click opens
    /// its thread.
    fn render_task_card(
        &self,
        card: &TaskCard,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dot = match card.status {
            SubagentStatus::Queued | SubagentStatus::Running | SubagentStatus::Waiting => {
                tokens.info
            }
            SubagentStatus::Completed => tokens.success,
            SubagentStatus::Failed => tokens.error,
            SubagentStatus::Idle | SubagentStatus::Stopped => tokens.muted_foreground,
        };
        let failed = card.status == SubagentStatus::Failed;
        let status = card.status.label();
        let elapsed = card.started_at.map(|start| {
            let end = if card.status.is_active() {
                chrono::Utc::now()
            } else {
                card.completed_at.unwrap_or(start)
            };
            timeline::format_elapsed((end - start).num_milliseconds())
        });
        let detail_color = if failed {
            tokens.error_foreground
        } else {
            tokens.muted_foreground
        };
        let child = card.child.clone();
        div()
            .id(SharedString::from(format!(
                "task-card-{}",
                card.subagent_id
            )))
            .test_support()
            .flex()
            .items_center()
            .gap_2p5()
            .px_2()
            .py_1p5()
            .mx(px(-8.))
            .rounded_md()
            .when_some(child, |d, child| {
                // T3's `Open <title>`: the card is a button to its thread.
                d.role(gpui::Role::Button)
                    .aria_label(format!("Open {}", card.title))
                    // A tab stop: Enter or Space on it is a click.
                    .tab_index(0)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_thread(&child, window, cx)
                    }))
            })
            .child(
                div()
                    .relative()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.))
                    .rounded_full()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.muted)
                    .child(
                        Icon::new(IconName::Bot)
                            .xsmall()
                            .text_color(tokens.muted_foreground),
                    )
                    .child(
                        div()
                            .absolute()
                            .right(px(-1.))
                            .bottom(px(-1.))
                            .size(px(8.))
                            .rounded_full()
                            .border_1()
                            .border_color(tokens.background)
                            .bg(dot),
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
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(tokens.foreground)
                            .child(card.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(detail_color)
                            .child(card.detail.clone().unwrap_or_else(|| status.to_owned())),
                    ),
            )
            .when(
                card.detail.is_some() && card.status != SubagentStatus::Completed,
                |d| {
                    d.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(detail_color)
                            .child(status),
                    )
                },
            )
            .children(elapsed.map(|elapsed| {
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(elapsed)
            }))
            .when(card.child.is_some(), |d| {
                d.child(
                    Icon::new(IconName::ChevronRight)
                        .xsmall()
                        .text_color(tokens.muted_foreground),
                )
            })
            .into_any_element()
    }

    /// A page the agent showed (`html_render`): its title, a picture of it drawn by headless
    /// Chrome at the reply column's width, and the live page in the browser. GPUI cannot run the
    /// page, so it is not interactive here.
    fn render_html_card(
        &mut self,
        item: &TranscriptItem,
        reference: &kiln_html::HtmlRenderReference,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let appearance = match tokens.appearance {
            crate::theme::Appearance::Dark => kiln_html::Appearance::Dark,
            crate::theme::Appearance::Light => kiln_html::Appearance::Light,
        };
        let thread = self.list_thread.clone();
        if let Some(thread) = &thread
            && let Some(load) = self
                .state
                .request_html_render(thread, reference, appearance)
        {
            self.backend.execute(load);
        }
        let key = crate::model::html_render_key(&reference.attachment_id, appearance);
        let preview = self
            .state
            .html_render_preview(&reference.attachment_id, appearance)
            .cloned();
        let column = kiln_html::reference::HTML_RENDER_COLUMN_WIDTH as f32;
        let body = match preview {
            Some(crate::model::Preview::Ready(bytes)) => {
                let (width, height) = png_size(&bytes).unwrap_or((2, 1));
                let image = self.image_for(&key, "image/png", &bytes);
                div()
                    .id(SharedString::from(format!(
                        "html-render-image-{}",
                        item.id.as_str()
                    )))
                    .test_support()
                    .w_full()
                    .max_w(px(column))
                    .aspect_ratio(width as f32 / height.max(1) as f32)
                    .child(
                        img(ImageSource::Image(image))
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    )
                    .into_any_element()
            }
            other => {
                let text = match other {
                    Some(crate::model::Preview::Failed(error)) => error,
                    _ => "Drawing the page…".to_owned(),
                };
                div()
                    .w_full()
                    .max_w(px(column))
                    .h(px(reference.height.min(400) as f32))
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_4()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(text)
                    .into_any_element()
            }
        };
        let open = {
            let attachment_id = reference.attachment_id.clone();
            let title = reference.title.clone();
            Button::new(SharedString::from(format!(
                "html-open-{}",
                item.id.as_str()
            )))
            .ghost()
            .xsmall()
            .label("Open in browser")
            .on_click(cx.listener(move |this, _, _, _| {
                if let Some(thread_id) = thread.clone() {
                    this.backend.execute(crate::model::Command::OpenHtmlRender {
                        thread_id,
                        attachment_id: attachment_id.clone(),
                        title: title.clone(),
                    });
                }
            }))
        };
        div()
            .id(SharedString::from(format!(
                "html-render-{}",
                item.id.as_str()
            )))
            .test_support()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(Icon::new(IconName::Globe).small())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(reference.title.clone()),
                    )
                    .child(open),
            )
            .child(body)
            .into_any_element()
    }

    fn render_item_body(
        &mut self,
        item: &TranscriptItem,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The words to light up when a search opened this message.
        let find: Option<String> = self
            .state
            .find_target()
            .filter(|target| target.message_id.as_deref() == Some(item.id.as_str()))
            .map(|target| target.query.clone());
        match &item.kind {
            ItemKind::UserMessage {
                text,
                attachments,
                context,
            } => {
                let attachments =
                    self.render_message_attachments(&item.id, attachments, tokens, cx);
                let excerpts = self.render_message_excerpts(&item.id, text, context, tokens, cx);
                let citations = self.render_message_citations(&item.id, text, tokens, cx);
                // "Edit from here": back to before this message (T3's pencil on a user message).
                let can_edit = self
                    .list_thread
                    .as_ref()
                    .is_some_and(|thread| self.state.revert_point(thread, &item.id).is_some());
                let message = item.id.clone();
                div()
                    .group("user-message")
                    .flex()
                    .items_start()
                    .justify_end()
                    .gap_1()
                    .when(can_edit, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .invisible()
                                .group_hover("user-message", |s| s.visible())
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "edit-from-{}",
                                        item.id.as_str()
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Undo2)
                                    .tooltip("Edit from here")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.begin_revert(&message, cx)
                                    })),
                                ),
                        )
                    })
                    .child(
                        // At most 80% of the row (T3's `max-w-[80%]`). The limit sits here, on
                        // the row's child, because a percentage on the bubble would be of this
                        // column, which shrinks to the bubble: "hi" then wrapped letter by letter.
                        div()
                            .max_w(relative(0.8))
                            .flex()
                            .flex_col()
                            .items_end()
                            .gap_2()
                            .min_w_0()
                            .when_some(attachments, |d, a| d.child(a))
                            .when_some(excerpts, |d, e| d.child(e))
                            .when_some(citations, |d, c| d.child(c))
                            .when(!text.is_empty(), |d| {
                                d.child(
                                    // The copy button sits under the bubble's right edge.
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_end()
                                        .gap_1()
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "user-text-{}",
                                                    item.id.as_str()
                                                )))
                                                .test_support()
                                                .px_4()
                                                .py_2p5()
                                                .rounded_xl()
                                                .bg(tokens.message_surface)
                                                .child(message_text(
                                                    &item.id,
                                                    text,
                                                    tokens,
                                                    find.as_deref(),
                                                )),
                                        )
                                        .child(copy_row(
                                            &item.id,
                                            text,
                                            "Copy message",
                                            "user-message",
                                        )),
                                )
                            }),
                    )
                    .into_any_element()
                    .into_any_element()
            }
            ItemKind::AssistantMessage {
                markdown,
                streaming,
            }
            | ItemKind::ProposedPlan {
                markdown,
                streaming,
            } => {
                let source = self.response_source(&item.id, markdown);
                let text = self.response_text(&item.id, &source, cx);
                // Images the message names by path, as far as they are fetched.
                let images: std::collections::HashMap<String, std::sync::Arc<Image>> =
                    match (self.list_thread.clone(), *streaming) {
                        (Some(thread), false) => {
                            crate::model::markdown_images::local_image_sources(markdown)
                                .into_iter()
                                .filter_map(|source| {
                                    let bytes = self.state.markdown_image(&thread, &source)?;
                                    let path = crate::model::markdown_images::media_path(&source);
                                    let mime = crate::model::image_mime(&path)?;
                                    let key = crate::model::markdown_image_key(&thread, &source);
                                    Some((source, self.image_for(&key, mime, &bytes)))
                                })
                                .collect()
                        }
                        _ => Default::default(),
                    };
                let entity = cx.entity().downgrade();
                div()
                    .id(SharedString::from(format!("message-{}", item.id.as_str())))
                    .test_support()
                    .group("assistant-message")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        TextView::new(&text)
                            // Only with images of its own: the default also decodes `data:` URLs.
                            .when(!images.is_empty(), |view| {
                                view.image_source(move |uri| match images.get(uri.as_ref()) {
                                    Some(image) => ImageSource::Image(image.clone()),
                                    None => uri.clone().into(),
                                })
                            })
                            .selectable(true)
                            .on_link_click(move |href, _, window, cx| {
                                let href = href.to_string();
                                entity
                                    .update(cx, |this, cx| {
                                        this.open_transcript_link(&href, window, cx)
                                    })
                                    .ok();
                            }),
                    )
                    .when(*streaming, |d| {
                        d.child(Spinner::new().xsmall().color(tokens.muted_foreground))
                    })
                    // Nothing to copy until the reply is whole.
                    .when(!*streaming, |d| {
                        d.child(copy_row(
                            &item.id,
                            markdown,
                            "Copy response",
                            "assistant-message",
                        ))
                    })
                    .into_any_element()
            }
            // Tool calls show as timeline rows (`render_tool_line`), never as bare items.
            ItemKind::ToolCall { .. } | ItemKind::Reasoning { .. } | ItemKind::Interrupted => {
                div().into_any_element()
            }
            ItemKind::Task(card) => self.render_task_card(card, tokens, cx),
            ItemKind::Approval {
                summary,
                state,
                unanswerable,
                ..
            } => {
                let (label, color) = match state {
                    ApprovalState::Pending => ("Waiting for approval", tokens.warning_foreground),
                    ApprovalState::Resolved(decision) if decision.is_approved() => {
                        ("Approved", tokens.success_foreground)
                    }
                    ApprovalState::Resolved(ApprovalDecision::Cancel) => {
                        ("Cancelled", tokens.muted_foreground)
                    }
                    ApprovalState::Resolved(_) => ("Denied", tokens.error_foreground),
                    ApprovalState::Answered => ("Answered", tokens.muted_foreground),
                };
                let why = unanswerable
                    .as_ref()
                    .filter(|_| *state == ApprovalState::Pending);
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .text_color(tokens.muted_foreground)
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .xsmall()
                                    .text_color(color),
                            )
                            .child(div().truncate().child(summary.clone()))
                            .child(div().text_xs().text_color(color).child(label)),
                    )
                    .children(why.map(|why| no_answer_here(why, tokens)))
                    .into_any_element()
            }
            ItemKind::Question {
                request_id,
                questions,
                state: QuestionState::Pending,
                by_message: true,
                ..
            } => self.render_message_question(request_id, questions, tokens, cx),
            ItemKind::Question {
                questions,
                state,
                answers,
                unanswerable,
                ..
            } => {
                let why = unanswerable
                    .as_ref()
                    .filter(|_| *state == QuestionState::Pending);
                let (label, color) = match state {
                    QuestionState::Pending => {
                        ("Waiting for your answer", tokens.warning_foreground)
                    }
                    QuestionState::Answered => ("Answered", tokens.success_foreground),
                    QuestionState::Dismissed => ("Dismissed", tokens.muted_foreground),
                };
                let title = questions
                    .first()
                    .map_or(String::new(), |q| q.question.clone());
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .text_color(tokens.muted_foreground)
                            .child(Icon::new(IconName::CircleAlert).xsmall().text_color(color))
                            .child(div().truncate().child(title))
                            .child(div().text_xs().text_color(color).child(label)),
                    )
                    .children(why.map(|why| no_answer_here(why, tokens)))
                    .children(answers.iter().map(|(header, answer)| {
                        div().pl_6().text_sm().child(
                            div()
                                .flex()
                                .gap_2()
                                .child(
                                    div()
                                        .text_color(tokens.muted_foreground)
                                        .child(format!("{header}:")),
                                )
                                .child(answer.clone()),
                        )
                    }))
                    .into_any_element()
            }
            ItemKind::Plan { steps } => div()
                .flex()
                .flex_col()
                .gap_1p5()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(tokens.border)
                .bg(tokens.card)
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.muted_foreground)
                        .child("PLAN"),
                )
                .children(steps.iter().map(|step| {
                    let (icon, color) = match step.status {
                        PlanStepStatus::Completed => (IconName::CircleCheck, tokens.success),
                        PlanStepStatus::InProgress => (IconName::LoaderCircle, tokens.info),
                        PlanStepStatus::Pending => (IconName::Dash, tokens.muted_foreground),
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .child(Icon::new(icon).small().text_color(color))
                        .child(
                            div()
                                .when(step.status == PlanStepStatus::Completed, |d| {
                                    d.line_through().text_color(tokens.muted_foreground)
                                })
                                .child(step.text.clone()),
                        )
                }))
                .into_any_element(),
            ItemKind::TurnChanges(changes) => {
                let turn = changes.turn;
                let more = changes
                    .total_files
                    .saturating_sub(changes.files.len() as u64);
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.card)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(format!(
                                        "Changed {} file{}",
                                        changes.total_files,
                                        if changes.total_files == 1 { "" } else { "s" }
                                    )),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(tokens.success_foreground)
                                    .child(format!("+{}", changes.additions)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(tokens.error_foreground)
                                    .child(format!("\u{2212}{}", changes.deletions)),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "diff-{}",
                                    item.id.as_str()
                                )))
                                .ghost()
                                .xsmall()
                                .label("View diff")
                                .on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.open_turn_diff(turn, cx)
                                    }),
                                ),
                            ),
                    )
                    .children(changes.files.iter().map(|file| {
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .font_family(mono_font())
                            .text_color(tokens.muted_foreground)
                            .child(div().flex_1().min_w_0().truncate().child(file.path.clone()))
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(tokens.success_foreground)
                                    .child(format!("+{}", file.additions)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(tokens.error_foreground)
                                    .child(format!("\u{2212}{}", file.deletions)),
                            )
                    }))
                    .when(more > 0, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(tokens.muted_foreground)
                                .child(format!("and {more} more")),
                        )
                    })
                    .into_any_element()
            }
            // A usage limit is a warning that says when to retry, without the provider's
            // message (T3's `TimelineWorkEntryRow`).
            ItemKind::Error {
                usage_limit: Some(limit),
                ..
            } => {
                let now = chrono::Utc::now();
                let zone = iana_time_zone::get_timezone().unwrap_or_else(|_| "local".to_owned());
                div()
                    .id(SharedString::from(format!(
                        "usage-limit-row-{}",
                        item.id.as_str()
                    )))
                    .test_support()
                    .flex()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.warning.opacity(0.3))
                    .bg(tokens.warning_surface)
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(tokens.warning_foreground)
                    .child(Icon::new(IconName::CircleAlert).small())
                    .child(
                        div()
                            .flex_1()
                            .child(crate::model::usage::usage_limit_row_label(
                                limit.reset_at,
                                now,
                                super::usage::local_offset(now),
                                &zone,
                            )),
                    )
                    .into_any_element()
            }
            ItemKind::Error { message, .. } => div()
                .id(SharedString::from(format!(
                    "error-row-{}",
                    item.id.as_str()
                )))
                .test_support()
                .flex()
                .items_start()
                .gap_2()
                .px_3()
                .py_2()
                .rounded_lg()
                .border_1()
                .border_color(tokens.error.opacity(0.3))
                .bg(tokens.error_surface)
                .text_sm()
                .text_color(tokens.error_foreground)
                .child(Icon::new(IconName::CircleAlert).small())
                .child(div().flex_1().child(message.clone()))
                .into_any_element(),
            ItemKind::McpSignIn(card) => self.render_mcp_sign_in_card(item, card, tokens, cx),
            ItemKind::HtmlRender(reference) => self.render_html_card(item, reference, tokens, cx),
            ItemKind::SecretRequest(card) => {
                let (status, color) = match card.status {
                    SecretCardStatus::Pending => ("waiting for you", tokens.primary),
                    SecretCardStatus::Saved => ("saved", tokens.success),
                    SecretCardStatus::Declined => ("declined", tokens.muted_foreground),
                    SecretCardStatus::Cancelled => ("closed", tokens.muted_foreground),
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.card)
                    .text_sm()
                    .child(Icon::new(IconName::EyeOff).small().text_color(color))
                    .child(div().flex_1().child(format!("Secret: {}", card.label)))
                    .child(div().text_xs().text_color(color).child(status))
                    .into_any_element()
            }
            ItemKind::LinkRequest(card) => {
                let color = match card.status {
                    LinkCardStatus::Pending => tokens.primary,
                    LinkCardStatus::Linked => tokens.success,
                    LinkCardStatus::Failed => tokens.error_foreground,
                    LinkCardStatus::Declined | LinkCardStatus::Cancelled => tokens.muted_foreground,
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.card)
                    .text_sm()
                    .child(Icon::new(IconName::Network).small().text_color(color))
                    .child(div().flex_1().child(card.outcome_line()))
                    .into_any_element()
            }
            ItemKind::Notice { text, tone, .. } => {
                let color = match tone {
                    NoticeTone::Info => tokens.muted_foreground,
                    NoticeTone::Error => tokens.error_foreground,
                };
                divider(text.clone(), color, tokens).into_any_element()
            }
            ItemKind::Fork { source } => {
                let open = self.state.thread(source).map(|_| {
                    let source = source.clone();
                    Button::new(SharedString::from(format!(
                        "fork-source-{}",
                        item.id.as_str()
                    )))
                    .ghost()
                    .xsmall()
                    .label("Open source conversation")
                    .tab_stop(true)
                    .accessibility_label("Open source conversation")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_thread(&source, window, cx)
                    }))
                });
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(
                        div()
                            .w_full()
                            .id(SharedString::from(format!("fork-{}", item.id.as_str())))
                            .test_support()
                            .role(Role::Status)
                            .aria_label("Forked from conversation")
                            .child(divider(
                                "Forked from conversation".to_owned(),
                                tokens.muted_foreground,
                                tokens,
                            )),
                    )
                    .children(open)
                    .into_any_element()
            }
            ItemKind::Handoff {
                title,
                endpoints,
                failed,
            } => {
                let color = if *failed {
                    tokens.error_foreground
                } else {
                    tokens.muted_foreground
                };
                let label = title.clone().unwrap_or_else(|| {
                    format!(
                        "Context handoff {}",
                        self.state.transcript_catalog().handoff_label(endpoints)
                    )
                });
                div()
                    .id(SharedString::from(format!("handoff-{}", item.id.as_str())))
                    .test_support()
                    .role(Role::Status)
                    .aria_label(label.clone())
                    .child(divider(label, color, tokens))
                    .into_any_element()
            }
        }
    }
}

/// A line of text between two rules (T3's `TimelineSystemDivider`).
pub(super) fn divider(text: String, color: Hsla, tokens: &Tokens) -> Div {
    let rule = || div().flex_1().h(px(1.)).bg(tokens.border);
    div()
        .flex()
        .items_center()
        .gap_2()
        .py_1()
        .text_xs()
        .text_color(color)
        .child(rule())
        .child(div().min_w_0().child(text))
        .child(rule())
}

pub(crate) use crate::theme::mono_font;

pub(crate) fn code_block(text: &str, tokens: &Tokens) -> Div {
    div()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.code_background)
        .font_family(mono_font())
        .text_xs()
        .text_color(tokens.foreground)
        .child(text.trim_end().to_string())
}

/// A tool call's output: like [`code_block`], with the file paths in it (`src/a.rs:42`) as links
/// that open the file at that line. Only paths inside the workspace `root` count.
fn linked_code_block(
    id: &ItemId,
    text: &str,
    root: Option<&str>,
    tokens: &Tokens,
    workspace: WeakEntity<Workspace>,
) -> Div {
    let text = text.trim_end().to_string();
    let spans = root
        .map(|root| path_links::path_spans(&text, root))
        .unwrap_or_default();
    let block = div()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.code_background)
        .font_family(mono_font())
        .text_xs()
        .text_color(tokens.foreground);
    if spans.is_empty() {
        return block.child(text);
    }
    let style = HighlightStyle {
        color: Some(tokens.info),
        underline: Some(UnderlineStyle {
            thickness: px(1.),
            color: None,
            wavy: false,
        }),
        ..Default::default()
    };
    let (ranges, links): (Vec<_>, Vec<_>) = spans.into_iter().unzip();
    let highlights: Vec<_> = ranges.iter().cloned().map(|r| (r, style)).collect();
    block.child(
        InteractiveText::new(
            SharedString::from(format!("tool-output-{}", id.as_str())),
            StyledText::new(text).with_highlights(highlights),
        )
        .on_click(ranges, move |ix, _, cx| {
            if let Some(link) = links.get(ix).cloned() {
                workspace
                    .update(cx, |this, cx| this.open_file_link(&link, cx))
                    .ok();
            }
        }),
    )
}

pub(super) fn chip(icon: IconName, label: impl Into<SharedString>, tokens: &Tokens) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .h(px(22.))
        .max_w(px(260.))
        .rounded_md()
        .border_1()
        .border_color(tokens.border)
        .child(Icon::new(icon).xsmall())
        .child(div().truncate().child(label.into()))
}

fn reasoning_line(label: &str, active: bool, tokens: &Tokens) -> AnyElement {
    let icon = if active {
        Spinner::new()
            .xsmall()
            .color(tokens.muted_foreground)
            .into_any_element()
    } else {
        Icon::new(AssetIcon::Brain)
            .xsmall()
            .text_color(tokens.muted_foreground)
            .into_any_element()
    };
    div()
        .flex()
        .items_center()
        .gap_2()
        .text_sm()
        .text_color(tokens.muted_foreground)
        .child(div().flex_none().child(icon))
        .child(div().min_w_0().truncate().child(label.to_owned()))
        .into_any_element()
}

pub(super) fn status_pill(status: ThreadStatus, tokens: &Tokens) -> impl IntoElement {
    let (label, color) = match status {
        ThreadStatus::Running => ("Working", tokens.info),
        ThreadStatus::Waiting => ("Needs approval", tokens.warning_foreground),
        ThreadStatus::Error => ("Error", tokens.error_foreground),
        ThreadStatus::Idle => return div().into_any_element(),
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .px_2()
        .h(px(20.))
        .rounded_full()
        .bg(color.opacity(0.12))
        .text_xs()
        .text_color(color)
        .child(div().size(px(6.)).rounded_full().bg(color))
        .child(label)
        .into_any_element()
}

/// A user message's text, with its file mentions shown as marked file names and, when the
/// message is the one a search opened, the words searched for lit up.
/// A copy button for a whole message, shown while the pointer is over the message (as T3 does).
/// It is only see-through otherwise, so it stays in the accessibility tree and can be pressed.
fn copy_row(id: &ItemId, text: &str, label: &'static str, group: &'static str) -> Div {
    div()
        .flex()
        .opacity(0.)
        .group_hover(group, |s| s.opacity(1.))
        .child(
            Clipboard::new(SharedString::from(format!("copy-message-{}", id.as_str())))
                .value(text.to_owned())
                .tooltip("Copy")
                .accessibility_label(label),
        )
}

/// A user message's text: selectable like a reply's, mentions marked and search hits lit.
fn message_text(id: &ItemId, text: &str, tokens: &Tokens, find: Option<&str>) -> AnyElement {
    let element_id = SharedString::from(format!("user-selectable-{}", id.as_str()));
    let (shown, marks) = crate::model::composer_menu::mentions_as_names(text);
    let found: Vec<std::ops::Range<usize>> = find
        .map(|query| {
            kiln_search::find_search_token_ranges(&shown, query)
                .into_iter()
                .map(|range| range.to_bytes(&shown))
                .collect()
        })
        .unwrap_or_default();
    let mention = HighlightStyle {
        background_color: Some(tokens.muted),
        font_weight: Some(FontWeight::MEDIUM),
        ..Default::default()
    };
    let hit = HighlightStyle {
        background_color: Some(tokens.warning.opacity(0.4)),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    // Highlights must not overlap: a found word wins over a mention mark it touches.
    let mut all: Vec<(std::ops::Range<usize>, HighlightStyle)> = marks
        .into_iter()
        .filter(|mark| {
            !found
                .iter()
                .any(|f| f.start < mark.end && mark.start < f.end)
        })
        .map(|mark| (mark, mention))
        .collect();
    all.extend(found.into_iter().map(|range| (range, hit)));
    all.sort_by_key(|(range, _)| range.start);
    SelectableText::new(element_id, shown)
        .highlights(all)
        .into_any_element()
}

/// A PNG's pixel size, from its header.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(b"\x89PNG") || bytes.len() < 24 {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

use gpui_kit::assets::IconName as Glyph;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::catalog::OptionDescriptor;
use crate::model::model_picker::{Row, visible};
use crate::model::{Command, OptionValue, ProviderKind};
use crate::theme::ActiveTokens as _;

pub(super) struct PickerState {
    input: Entity<InputState>,
    provider: Option<String>,
    expanded: bool,
    highlighted: Option<(String, String)>,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl Workspace {
    pub(super) fn render_model_picker(&self, label: String, cx: &Context<Self>) -> Popover {
        let entity = cx.entity().downgrade();
        let content = entity.clone();
        let popover = Popover::new("composer-model-popover")
            .anchor(Anchor::BottomLeft)
            .open(self.model_picker.is_some())
            .trigger(
                Button::new("model-picker")
                    .ghost()
                    .small()
                    .icon(Glyph::Bot)
                    .label(label)
                    .dropdown_caret(true),
            )
            .on_open_change(move |open, window, cx| {
                let _ = entity.update(cx, |this, cx| {
                    if *open {
                        this.open_model_picker(window, cx);
                    } else {
                        this.model_picker = None;
                        cx.notify();
                    }
                });
            })
            .content(move |_, _, cx| {
                content
                    .update(cx, |this, cx| this.render_model_picker_content(cx))
                    .unwrap_or_else(|_| div().into_any_element())
            });
        if let Some(picker) = &self.model_picker {
            popover.track_focus(&picker.input.focus_handle(cx))
        } else {
            popover
        }
    }

    pub(super) fn open_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.state.composer_model();
        let catalog = self.state.composer_catalog();
        let provider = if visible(catalog, None, "", false)
            .0
            .iter()
            .any(|row| row.provider.usable)
        {
            None
        } else {
            current
                .as_ref()
                .map(|model| model.instance_id.clone())
                .or_else(|| {
                    catalog
                        .instances()
                        .first()
                        .map(|entry| entry.instance_id.clone())
                })
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search models…"));
        let subscription =
            cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                InputEvent::Change => {
                    if let Some(picker) = &mut this.model_picker {
                        picker.highlighted = None;
                        picker.scroll.set_offset(point(px(0.), px(0.)));
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.choose_model_row(None, window, cx),
                _ => {}
            });
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.model_picker = Some(PickerState {
            input,
            provider,
            expanded: false,
            highlighted: current.map(|model| (model.instance_id, model.model)),
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        });
        cx.notify();
    }

    fn model_picker_rows(&self, cx: &App) -> (Vec<Row<'_>>, usize) {
        let Some(picker) = &self.model_picker else {
            return (Vec::new(), 0);
        };
        visible(
            self.state.composer_catalog(),
            picker.provider.as_deref(),
            &picker.input.read(cx).value(),
            picker.expanded,
        )
    }

    fn choose_model_row(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = &self.model_picker else {
            return;
        };
        let (rows, _) = self.model_picker_rows(cx);
        let row = if let Some(index) = index {
            rows.iter().filter(|row| row.provider.usable).nth(index)
        } else {
            highlighted_row(&rows, picker.highlighted.as_ref())
        };
        if let Some(row) = row {
            let (provider, model) = (row.provider.instance_id.clone(), row.model.slug.clone());
            self.choose_picker_model(&provider, &model, None, window, cx);
        }
    }

    fn choose_picker_model(
        &mut self,
        provider: &str,
        model: &str,
        option: Option<(&str, OptionValue)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .state
            .composer_model()
            .is_some_and(|current| current.instance_id == provider && current.model == model)
        {
            self.pick_composer_model(provider, model, cx);
        }
        if let Some((id, value)) = option {
            self.pick_composer_option(id, value, cx);
        }
        self.model_picker = None;
        self.composer.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn select_picker_provider(
        &mut self,
        provider: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(picker) = &mut self.model_picker {
            picker.provider = provider;
            picker.expanded = false;
            picker.highlighted = None;
            picker.scroll.set_offset(point(px(0.), px(0.)));
            picker
                .input
                .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            picker.input.read(cx).focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn step_picker_provider(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &self.model_picker else {
            return;
        };
        let providers: Vec<_> = std::iter::once(None)
            .chain(
                self.state
                    .composer_catalog()
                    .instances()
                    .iter()
                    .filter(|instance| instance.usable)
                    .map(|instance| Some(instance.instance_id.clone())),
            )
            .collect();
        let current = providers
            .iter()
            .position(|provider| *provider == picker.provider);
        let next = match (current, forward) {
            (Some(current), true) => (current + 1) % providers.len(),
            (Some(current), false) => (current + providers.len() - 1) % providers.len(),
            (None, true) => 0,
            (None, false) => providers.len() - 1,
        };
        self.select_picker_provider(providers[next].clone(), window, cx);
    }

    fn step_picker_model(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(picker) = &self.model_picker else {
            return;
        };
        let (rows, _) = self.model_picker_rows(cx);
        let Some(highlighted) = highlighted_row(&rows, picker.highlighted.as_ref()) else {
            return;
        };
        let rows: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.provider.usable)
            .collect();
        let current = rows
            .iter()
            .position(|(_, row)| std::ptr::eq(*row, highlighted))
            .unwrap_or_default();
        let next = if forward {
            (current + 1).min(rows.len() - 1)
        } else {
            current.saturating_sub(1)
        };
        let (index, row) = rows[next];
        let key = (row.provider.instance_id.clone(), row.model.slug.clone());
        if let Some(picker) = &mut self.model_picker {
            picker.highlighted = Some(key);
            picker.scroll.scroll_to_item(index);
            cx.notify();
        }
    }

    fn render_model_picker_content(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(picker) = &self.model_picker else {
            return div().into_any_element();
        };
        let tokens = *cx.tokens();
        let catalog = self.state.composer_catalog();
        let (rows, older) = self.model_picker_rows(cx);
        let highlighted = highlighted_row(&rows, picker.highlighted.as_ref());
        let current = self.state.composer_model();
        let sidebar = std::iter::once((None, "Favorites", Glyph::Star))
            .chain(catalog.instances().iter().map(|instance| {
                let icon = match instance.kind {
                    ProviderKind::Codex => Glyph::Code,
                    ProviderKind::ClaudeAgent => Glyph::Asterisk,
                    ProviderKind::Antigravity => Glyph::Sparkles,
                };
                (
                    Some(instance.instance_id.clone()),
                    instance.name.as_str(),
                    icon,
                )
            }))
            .enumerate()
            .map(|(index, (id, label, icon))| {
                Button::new(("model-provider", index))
                    .ghost()
                    .small()
                    .icon(icon)
                    .selected(picker.provider == id)
                    .tooltip(label.to_owned())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_picker_provider(id.clone(), window, cx);
                    }))
            });
        let mut shortcut = 0;
        let models = rows.iter().enumerate().map(|(index, row)| {
            let provider = &row.provider.instance_id;
            let model = &row.model.slug;
            let key = (provider.clone(), model.clone());
            let hovered = key.clone();
            let patch = catalog.preferences.toggle_patch(provider, model);
            let active = highlighted.is_some_and(|active| {
                active.model == row.model && active.provider.instance_id == *provider
            });
            let chosen = current
                .as_ref()
                .is_some_and(|current| current.instance_id == *provider && current.model == *model);
            let number = if row.provider.usable {
                shortcut += 1;
                shortcut
            } else {
                0
            };
            div()
                .flex()
                .flex_none()
                .items_center()
                .h(px(30.))
                .rounded_md()
                .when(active, |d| d.bg(tokens.accent))
                .child(
                    Button::new(("picker-model", index))
                        .ghost()
                        .small()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .label(row.model.name.clone())
                        .selected(chosen)
                        .disabled(!row.provider.usable)
                        .on_hover(cx.listener(move |this, hovered_now, _, cx| {
                            if *hovered_now && let Some(picker) = &mut this.model_picker {
                                picker.highlighted = Some(hovered.clone());
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose_picker_model(&key.0, &key.1, None, window, cx);
                        })),
                )
                .when((1..=9).contains(&number), |d| {
                    d.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(format!(
                                "{}{number}",
                                if cfg!(target_os = "macos") {
                                    "⌘"
                                } else {
                                    "Ctrl+"
                                }
                            )),
                    )
                })
                .child(
                    Button::new(("picker-favorite", index))
                        .ghost()
                        .small()
                        .flex_none()
                        .icon(Glyph::Star)
                        .selected(row.favorite)
                        .tooltip(if row.favorite {
                            "Remove from favorites"
                        } else {
                            "Add to favorites"
                        })
                        .disabled(self.state.composer_environment().is_none())
                        .on_click(cx.listener(move |this, _, _, _| {
                            if let Some(environment_id) = this.state.composer_environment().cloned()
                            {
                                this.execute(Some(Command::UpdateModelFavorites {
                                    environment_id,
                                    patch: patch.clone(),
                                }));
                            }
                        })),
                )
        });
        let option_panel = highlighted.and_then(|row| {
            let selection = current
                .clone()
                .filter(|m| m.instance_id == row.provider.instance_id && m.model == row.model.slug)
                .or_else(|| catalog.select_model(&row.provider.instance_id, &row.model.slug))?;
            let options = catalog.option_rows(&selection);
            if options.is_empty() {
                return None;
            }
            let mut panel = div()
                .id("picker-options")
                .flex()
                .flex_col()
                .w(px(150.))
                .h_full()
                .overflow_y_scroll()
                .border_l_1()
                .border_color(tokens.border)
                .p_2();
            for option in options {
                let (id, label, values) = match option.descriptor {
                    OptionDescriptor::Select { id, label, choices } => (
                        id,
                        label,
                        choices
                            .into_iter()
                            .map(|choice| (choice.label, OptionValue::Choice(choice.id)))
                            .collect::<Vec<_>>(),
                    ),
                    OptionDescriptor::Flag { id, label, .. } => (
                        id,
                        label,
                        vec![
                            ("Off".into(), OptionValue::Flag(false)),
                            ("On".into(), OptionValue::Flag(true)),
                        ],
                    ),
                };
                panel = panel.child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(label),
                );
                for (index, (label, value)) in values.into_iter().enumerate() {
                    let key = (
                        selection.instance_id.clone(),
                        selection.model.clone(),
                        id.clone(),
                    );
                    panel = panel.child(
                        Button::new(SharedString::from(format!("picker-option-{id}-{index}")))
                            .ghost()
                            .small()
                            .label(label)
                            .selected(value == option.current)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.choose_picker_model(
                                    &key.0,
                                    &key.1,
                                    Some((&key.2, value.clone())),
                                    window,
                                    cx,
                                );
                            })),
                    );
                }
            }
            Some(panel)
        });
        div()
            .id("model-picker-content")
            .test_support()
            .flex()
            .h(px(300.))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                let arrow = match key.key.as_str() {
                    "up" => Some(false),
                    "down" => Some(true),
                    _ => None,
                };
                if key.modifiers.secondary(cx) {
                    if key.modifiers.shift
                        && let Some(forward) = arrow
                    {
                        this.step_picker_provider(forward, window, cx);
                        cx.stop_propagation();
                    } else if let Ok(number @ 1..=9) = key.key.parse::<usize>() {
                        this.choose_model_row(Some(number - 1), window, cx);
                        cx.stop_propagation();
                    }
                } else if let Some(forward) = arrow {
                    this.step_picker_model(forward, cx);
                    cx.stop_propagation();
                }
            }))
            .when(picker.input.read(cx).value().trim().is_empty(), |d| {
                d.child(
                    div()
                        .id("model-picker-sidebar")
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_1()
                        .overflow_y_scroll()
                        .border_r_1()
                        .border_color(tokens.border)
                        .children(sidebar),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(275.))
                    .p_1()
                    .gap_1()
                    .child(Input::new(&picker.input).id("model-picker-search").small())
                    .child(
                        div()
                            .id("model-picker-results")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&picker.scroll)
                            .when(rows.is_empty(), |d| {
                                d.child(div().p_2().text_sm().child("No models found"))
                            })
                            .children(models)
                            .when(older > 0, |d| {
                                d.child(
                                    Button::new("picker-show-more")
                                        .ghost()
                                        .small()
                                        .label(if picker.expanded {
                                            "Show less"
                                        } else {
                                            "Show more"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(picker) = &mut this.model_picker {
                                                picker.expanded = !picker.expanded;
                                                cx.notify();
                                            }
                                        })),
                                )
                            }),
                    ),
            )
            .children(option_panel)
            .into_any_element()
    }
}

fn highlighted_row<'a, 'm>(
    rows: &'a [Row<'m>],
    key: Option<&(String, String)>,
) -> Option<&'a Row<'m>> {
    let mut usable = rows.iter().filter(|row| row.provider.usable);
    usable
        .clone()
        .find(|row| {
            key.is_some_and(|(provider, model)| {
                provider == &row.provider.instance_id && model == &row.model.slug
            })
        })
        .or_else(|| usable.next())
}

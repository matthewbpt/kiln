use gpui_kit::assets::IconName as Glyph;
use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::Icon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::assets::{ANTIGRAVITY, CLAUDE, FILLED_STAR, MISTRAL, OPENAI};
use crate::model::catalog::with_option;
use crate::model::catalog::{Catalog, OptionDescriptor, ProviderInstance};
use crate::model::model_picker::{Row, visible};
use crate::model::{Command, EnvironmentId, ModelSelection, OptionValue, ProjectId, ProviderKind};
use crate::theme::{ActiveTokens as _, Tokens};

/// What a model picker chooses for: the composer's next send, or a default new threads start
/// with.
#[derive(Clone, PartialEq)]
pub(super) enum PickerTarget {
    Composer,
    /// Settings → Threads → Default model.
    DefaultModel,
    /// Settings → Threads → Text generation model.
    TextGeneration,
    /// A project's default model (its settings dialog).
    ProjectDefault(ProjectId),
}

impl PickerTarget {
    fn trigger_id(&self) -> &'static str {
        match self {
            Self::Composer => "model-picker",
            Self::DefaultModel => "default-model",
            Self::TextGeneration => "text-generation-model",
            Self::ProjectDefault(_) => "project-default-model",
        }
    }

    /// Defaults may be unset ("use the last pick"); the composer always has a model.
    fn clearable(&self) -> bool {
        matches!(self, Self::DefaultModel | Self::ProjectDefault(_))
    }
}

pub(super) struct PickerState {
    target: PickerTarget,
    input: Entity<InputState>,
    provider: Option<String>,
    expanded: bool,
    highlighted: Option<(String, String)>,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl Workspace {
    pub(super) fn render_model_picker(&self, target: PickerTarget, cx: &Context<Self>) -> Popover {
        let entity = cx.entity().downgrade();
        let content = entity.clone();
        let catalog = self.picker_catalog(&target);
        let current = self.picker_current(&target);
        let provider = current
            .as_ref()
            .and_then(|model| catalog.instance(&model.instance_id));
        let label = current
            .as_ref()
            .map(|model| {
                format!(
                    "{} · {}",
                    catalog.provider_label(model),
                    catalog.model_label(model)
                )
            })
            .unwrap_or_else(|| {
                if target.clearable() {
                    NO_DEFAULT.into()
                } else {
                    "Model".into()
                }
            });
        let trigger = Button::new(target.trigger_id())
            .small()
            .accessibility_label(if target == PickerTarget::TextGeneration {
                format!("Choose text generation model, {label}")
            } else {
                format!("Choose model, {label}")
            })
            .on_click(|event, window, cx| {
                // GPUI sends AX presses through mouse down, which Popover already handles.
                // Forward keyboard clicks through the popover's existing Confirm action.
                if event.is_keyboard() {
                    window.dispatch_action(
                        Box::new(gpui_kit::base::actions::Confirm { secondary: false }),
                        cx,
                    );
                }
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(provider_icon(provider, px(14.), cx.tokens().foreground))
                    .child(div().min_w_0().text_ellipsis().child(label)),
            )
            .dropdown_caret(true);
        let (popover_id, anchor, trigger) = match target {
            PickerTarget::Composer => (
                "composer-model-popover",
                Anchor::BottomLeft,
                trigger.ghost(),
            ),
            PickerTarget::TextGeneration => (
                "text-generation-model-popover",
                Anchor::TopLeft,
                trigger.outline(),
            ),
            _ => ("default-model-popover", Anchor::TopLeft, trigger.outline()),
        };
        let open = self
            .model_picker
            .as_ref()
            .is_some_and(|picker| picker.target == target);
        let popover = Popover::new(popover_id)
            .anchor(anchor)
            .open(open)
            .trigger(trigger)
            .on_open_change(move |open, window, cx| {
                let _ = entity.update(cx, |this, cx| {
                    if *open {
                        this.open_model_picker(target.clone(), window, cx);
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
        match &self.model_picker {
            Some(picker) if open => popover.track_focus(&picker.input.focus_handle(cx)),
            _ => popover,
        }
    }

    /// The models `target` chooses among.
    fn picker_catalog(&self, target: &PickerTarget) -> &Catalog {
        match target {
            PickerTarget::Composer => self.state.composer_catalog(),
            PickerTarget::DefaultModel => self.state.settings_catalog(),
            PickerTarget::TextGeneration => self
                .state
                .text_generation
                .as_ref()
                .map(|settings| &settings.catalog)
                .unwrap_or_else(|| empty_catalog()),
            PickerTarget::ProjectDefault(project) => self.state.project_catalog(project),
        }
    }

    /// The model `target` has now (`None`: a default that is unset).
    fn picker_current(&self, target: &PickerTarget) -> Option<ModelSelection> {
        match target {
            PickerTarget::Composer => self.state.composer_model(),
            PickerTarget::DefaultModel => self.state.default_model().cloned(),
            PickerTarget::TextGeneration => self
                .state
                .text_generation
                .as_ref()
                .map(|settings| settings.selection.clone()),
            PickerTarget::ProjectDefault(project) => self
                .state
                .project(project)
                .and_then(|project| project.settings.default_model.clone()),
        }
    }

    /// The machine whose favourites `target`'s stars change.
    fn picker_environment(&self, target: &PickerTarget) -> Option<EnvironmentId> {
        match target {
            PickerTarget::Composer => self.state.composer_environment().cloned(),
            PickerTarget::DefaultModel => self.state.settings_environment().cloned(),
            PickerTarget::TextGeneration => self
                .state
                .text_generation
                .as_ref()
                .map(|settings| settings.environment.clone()),
            PickerTarget::ProjectDefault(project) => self
                .state
                .project(project)
                .map(|project| project.environment_id.clone()),
        }
    }

    pub(super) fn open_model_picker(
        &mut self,
        target: PickerTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.picker_current(&target);
        let catalog = self.picker_catalog(&target);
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
            target,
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
            self.picker_catalog(&picker.target),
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
        let Some(target) = self
            .model_picker
            .as_ref()
            .map(|picker| picker.target.clone())
        else {
            return;
        };
        if target == PickerTarget::Composer {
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
            return;
        }
        // A default keeps its options while the model stays; a new model starts from its own.
        let selection = self
            .picker_current(&target)
            .filter(|current| current.instance_id == provider && current.model == model)
            .or_else(|| self.picker_catalog(&target).select_model(provider, model));
        let selection = match (selection, option) {
            (Some(selection), Some((id, value))) => Some(with_option(&selection, id, value)),
            (selection, _) => selection,
        };
        if selection.is_some() {
            self.set_picker_default(&target, selection, cx);
        }
        self.model_picker = None;
        cx.notify();
    }

    fn set_picker_default(
        &mut self,
        target: &PickerTarget,
        selection: Option<ModelSelection>,
        cx: &mut Context<Self>,
    ) {
        match target {
            PickerTarget::Composer => {}
            PickerTarget::DefaultModel => self.set_default_model(selection, cx),
            PickerTarget::TextGeneration => {
                if self.state.text_generation.is_some() {
                    self.state.text_generation_error = None;
                    let selection =
                        selection.unwrap_or_else(crate::model::default_text_generation_model);
                    self.backend
                        .execute(Command::SetTextGenerationModel { selection });
                }
            }
            PickerTarget::ProjectDefault(project) => {
                self.set_project_default_model(project, selection, cx)
            }
        }
    }

    /// Clears a default: new threads use the project's last pick.
    fn clear_picker_default(&mut self, cx: &mut Context<Self>) {
        if let Some(picker) = self.model_picker.take() {
            self.set_picker_default(&picker.target, None, cx);
            cx.notify();
        }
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
                self.picker_catalog(&picker.target)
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
        let catalog = self.picker_catalog(&picker.target);
        let (rows, older) = self.model_picker_rows(cx);
        let highlighted = highlighted_row(&rows, picker.highlighted.as_ref());
        let current = self.picker_current(&picker.target);
        let environment = self.picker_environment(&picker.target);
        let searching = !picker.input.read(cx).value().trim().is_empty();
        let provider_heading = picker
            .provider
            .as_deref()
            .and_then(|id| catalog.instance(id));
        let sidebar = std::iter::once(None)
            .chain(catalog.instances().iter().map(Some))
            .enumerate()
            .map(|(index, instance)| {
                let id = instance.map(|provider| provider.instance_id.clone());
                let label = instance.map_or("Favorites", |provider| &provider.name);
                Button::new(("model-provider", index))
                    .ghost()
                    .small()
                    .size(px(30.))
                    .px_0()
                    .selected(picker.provider == id)
                    .accessibility_label(label.to_owned())
                    .tooltip(label.to_owned())
                    .child(match instance {
                        Some(provider) => sidebar_provider_icon(provider, catalog, &tokens),
                        None => svg()
                            .path(FILLED_STAR)
                            .size(px(16.))
                            .text_color(tokens.warning)
                            .into_any_element(),
                    })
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
            let favorite_label = if row.favorite {
                "Remove from favorites"
            } else {
                "Add to favorites"
            };
            let star = if row.favorite {
                FILLED_STAR
            } else {
                "icons/star.svg"
            };
            let row_label = match row.provider_label {
                Some(provider) => format!("{}, {provider}", row.model.name),
                None => row.model.name.clone(),
            };
            div()
                .group("picker-row")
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
                        .accessibility_label(row_label)
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(provider_icon(
                                    Some(row.provider),
                                    px(14.),
                                    tokens.foreground,
                                ))
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_ellipsis()
                                        .child(row.model.name.clone()),
                                )
                                .when_some(row.provider_label, |d, label| {
                                    let label = SharedString::from(label.to_owned());
                                    d.child(
                                        div()
                                            .min_w_0()
                                            .text_ellipsis()
                                            .text_xs()
                                            .text_color(tokens.muted_foreground)
                                            .child(label.clone())
                                            .test_text(label),
                                    )
                                }),
                        )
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
                        .size(px(24.))
                        .px_0()
                        .accessibility_label(favorite_label)
                        .tooltip(favorite_label)
                        .child(
                            svg()
                                .path(star)
                                .size(px(14.))
                                .text_color(if row.favorite {
                                    tokens.warning
                                } else {
                                    tokens.muted_foreground
                                })
                                .when(!row.favorite && !active, |icon| {
                                    icon.opacity(0.)
                                        .group_hover("picker-row", |style| style.opacity(1.))
                                })
                                .id((star, index))
                                .test_support(),
                        )
                        .disabled(environment.is_none())
                        .on_click({
                            let environment = environment.clone();
                            cx.listener(move |this, _, _, _| {
                                if let Some(environment_id) = environment.clone() {
                                    this.execute(Some(Command::UpdateModelFavorites {
                                        environment_id,
                                        patch: patch.clone(),
                                    }));
                                }
                            })
                        }),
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
            .key_context("NumberedPicker")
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
            .when(!searching, |d| {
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
                    .child(
                        Input::new(&picker.input)
                            .id("model-picker-search")
                            .aria_label("Search models")
                            .small(),
                    )
                    .when_some(provider_heading.filter(|_| !searching), |d, provider| {
                        let label = SharedString::from(provider.name.clone());
                        d.child(
                            div()
                                .id("model-provider-heading")
                                .px_2()
                                .flex_none()
                                .text_sm()
                                .text_ellipsis()
                                .text_color(tokens.muted_foreground)
                                .child(label.clone())
                                .test_text(label),
                        )
                    })
                    .child(
                        div()
                            .id("model-picker-results")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&picker.scroll)
                            .when(picker.target.clearable() && !searching, |d| {
                                d.child(
                                    Button::new("picker-model-none")
                                        .ghost()
                                        .small()
                                        .flex_none()
                                        .justify_start()
                                        .label(NO_DEFAULT)
                                        .selected(current.is_none())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_picker_default(cx)
                                        })),
                                )
                            })
                            .when(
                                picker.target == PickerTarget::TextGeneration && !searching,
                                |d| {
                                    d.child(
                                        Button::new("reset-text-generation-model")
                                            .ghost()
                                            .small()
                                            .flex_none()
                                            .justify_start()
                                            .accessibility_label(
                                                "Reset text generation model to default",
                                            )
                                            .label("Reset to default")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.clear_picker_default(cx)
                                            })),
                                    )
                                },
                            )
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

const NO_DEFAULT: &str = "None (use the last pick)";

/// `foreground` tints monochrome marks: GPUI draws `svg()` as a mask, invisible without a colour.
fn provider_icon(
    provider: Option<&ProviderInstance>,
    side: Pixels,
    foreground: Hsla,
) -> AnyElement {
    let kind = provider.and_then(|provider| match provider.driver.as_str() {
        "codex" => Some(ProviderKind::Codex),
        "claudeAgent" => Some(ProviderKind::ClaudeAgent),
        "antigravity" => Some(ProviderKind::Antigravity),
        "vibe" => Some(ProviderKind::Vibe),
        _ => None,
    });
    provider_mark(kind, side, foreground)
}

/// A provider's logo (a bot for a driver without one): the picker's and the sidebar rows'.
pub(super) fn provider_mark(
    kind: Option<ProviderKind>,
    side: Pixels,
    foreground: Hsla,
) -> AnyElement {
    match kind {
        Some(ProviderKind::Codex) => svg()
            .path(OPENAI)
            .size(side)
            .flex_none()
            .text_color(foreground)
            .into_any_element(),
        Some(ProviderKind::ClaudeAgent) => svg()
            .path(CLAUDE)
            .size(side)
            .flex_none()
            .text_color(rgb(0xd97757))
            .into_any_element(),
        // GPUI's SVG element is tinted as a mask. The image element retains the logo's colors.
        Some(ProviderKind::Antigravity) => {
            img(ANTIGRAVITY).size(side).flex_none().into_any_element()
        }
        // Monochrome: tinted with Mistral's orange, as Claude's mark is with its own.
        Some(ProviderKind::Vibe) => svg()
            .path(MISTRAL)
            .size(side)
            .flex_none()
            .text_color(rgb(0xfa520f))
            .into_any_element(),
        None => Icon::new(Glyph::Bot)
            .size(side)
            .flex_none()
            .into_any_element(),
    }
}

fn sidebar_provider_icon(
    provider: &ProviderInstance,
    catalog: &Catalog,
    tokens: &Tokens,
) -> AnyElement {
    let accent = provider.accent_color.as_deref().and_then(|color| {
        let hex = color.trim().strip_prefix('#')?;
        if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(hex, 16).ok().map(rgb)
    });
    let shared_driver = catalog
        .instances()
        .iter()
        .any(|other| other.instance_id != provider.instance_id && other.driver == provider.driver);
    div()
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .size(px(24.))
        .child(provider_icon(Some(provider), px(18.), tokens.foreground))
        .when(shared_driver || accent.is_some(), |d| {
            let initials = SharedString::from(provider_initials(&provider.name));
            let (background, foreground) =
                accent.map_or((tokens.background, tokens.muted_foreground), |color| {
                    let luminance = |channel: f32| {
                        if channel <= 0.04045 {
                            channel / 12.92
                        } else {
                            ((channel + 0.055) / 1.055).powf(2.4)
                        }
                    };
                    let lightness = 0.2126 * luminance(color.r)
                        + 0.7152 * luminance(color.g)
                        + 0.0722 * luminance(color.b);
                    let foreground = if lightness >= 0.179 { black() } else { white() };
                    (color.into(), foreground)
                });
            d.child(
                div()
                    .absolute()
                    .right(px(-2.))
                    .bottom(px(-2.))
                    .px(px(2.))
                    .rounded_full()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(background)
                    .text_color(foreground)
                    .text_size(px(8.))
                    .line_height(px(8.))
                    .child(initials.clone())
                    .test_text(initials),
            )
        })
        .into_any_element()
}

fn provider_initials(name: &str) -> String {
    let mut words = name
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty());
    let first = words.next().unwrap_or_default();
    let second_initial = words
        .next()
        .and_then(|word| word.chars().next())
        .or_else(|| {
            // Like T3, keep camel-case instance names distinct from a single-word name.
            first
                .chars()
                .zip(first.chars().skip(1))
                .find_map(|(left, right)| {
                    (left.is_lowercase() && right.is_uppercase()).then_some(right)
                })
        });
    match second_initial {
        Some(second) => first.chars().take(1).chain([second]).collect::<String>(),
        None => first.chars().take(2).collect::<String>(),
    }
    .to_uppercase()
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

fn empty_catalog() -> &'static Catalog {
    static EMPTY: std::sync::LazyLock<Catalog> = std::sync::LazyLock::new(Catalog::default);
    &EMPTY
}

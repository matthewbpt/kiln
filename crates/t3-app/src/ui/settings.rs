//! Settings: theme, default model, and the environments list (rename / reconnect / remove).

use std::path::PathBuf;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::{
    Command, ConnectionState, EnvironmentId, EnvironmentKind, ModelSelection, Preferences,
    ThemePreference,
};
use crate::theme::{self, ActiveTokens as _};

pub(super) struct RenameState {
    environment: EnvironmentId,
    input: Entity<InputState>,
    _subscription: Subscription,
}

impl Workspace {
    pub fn settings_open(&self) -> bool {
        self.settings_open
    }

    /// Loads saved preferences (theme, default and per-project models) and keeps saving them
    /// to `path` as they change.
    pub fn set_preferences_file(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prefs = Preferences::load(&path);
        self.preferences_path = Some(path);
        self.state.set_default_model(prefs.default_model);
        self.state.restore_last_models(
            prefs
                .last_models
                .into_iter()
                .map(|(project, model)| (crate::model::ProjectId::new(project), model))
                .collect(),
        );
        theme::set_preference(prefs.theme, window, cx);
        cx.notify();
    }

    pub(super) fn save_preferences(&self, cx: &App) {
        let Some(path) = &self.preferences_path else {
            return;
        };
        let prefs = Preferences {
            theme: theme::preference(cx),
            default_model: self.state.default_model().cloned(),
            last_models: self
                .state
                .last_models()
                .iter()
                .map(|(project, model)| (project.as_str().to_owned(), model.clone()))
                .collect(),
        };
        if let Err(error) = prefs.save(path) {
            tracing::warn!("saving preferences: {error}");
        }
    }

    pub fn set_theme_preference(
        &mut self,
        preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        theme::set_preference(preference, window, cx);
        self.save_preferences(cx);
        cx.notify();
    }

    pub fn set_default_model(&mut self, model: Option<ModelSelection>, cx: &mut Context<Self>) {
        self.state.set_default_model(model);
        self.save_preferences(cx);
        cx.notify();
    }

    pub(super) fn pick_composer_model(
        &mut self,
        instance_id: &str,
        slug: &str,
        cx: &mut Context<Self>,
    ) {
        self.state.select_composer_model(instance_id, slug);
        self.save_preferences(cx);
        cx.notify();
    }

    pub(super) fn pick_composer_option(
        &mut self,
        id: &str,
        value: crate::model::OptionValue,
        cx: &mut Context<Self>,
    ) {
        self.state.set_composer_option(id, value);
        self.save_preferences(cx);
        cx.notify();
    }

    pub fn open_settings(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = true;
        cx.notify();
    }

    pub(super) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = false;
        self.settings_rename = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn open_settings_action(
        &mut self,
        _: &super::OpenSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette = None;
        self.open_settings(window, cx);
    }

    fn start_rename(
        &mut self,
        id: &EnvironmentId,
        label: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(label.to_owned()));
        let environment = id.clone();
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let label = input.read(cx).value().trim().to_string();
                    if !label.is_empty() {
                        this.execute(Some(Command::RenameEnvironment {
                            environment_id: environment.clone(),
                            label,
                        }));
                    }
                    this.settings_rename = None;
                    cx.notify();
                }
            },
        );
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.settings_rename = Some(RenameState {
            environment: id.clone(),
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn render_settings(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let theme_pref = theme::preference(cx);
        let section = |title: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.muted_foreground)
                .child(title.to_uppercase())
        };

        // Theme: a segmented choice.
        let theme_row = div()
            .flex()
            .gap_1()
            .children(ThemePreference::ALL.into_iter().map(|option| {
                let selected = option == theme_pref;
                let button = Button::new(SharedString::from(format!("theme-{}", option.wire())))
                    .small()
                    .label(option.label())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_theme_preference(option, window, cx)
                    }));
                if selected {
                    button.primary()
                } else {
                    button.outline()
                }
            }));

        // Default model: pick from the local server's catalog.
        let catalog = self.state.settings_catalog().clone();
        let default_model = self.state.default_model().cloned();
        let default_label = default_model.as_ref().map_or_else(
            || "None (use the last pick)".to_owned(),
            |m| format!("{} · {}", catalog.provider_label(m), catalog.model_label(m)),
        );
        let groups = catalog.picker(default_model.as_ref());
        let entity = cx.entity().downgrade();
        let default_picker = Button::new("default-model")
            .outline()
            .small()
            .icon(IconName::Bot)
            .label(default_label)
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new("None (use the last pick)")
                            .checked(groups.iter().all(|g| g.models.iter().all(|m| !m.selected)))
                            .on_click(move |_, _, cx| {
                                let _ =
                                    entity.update(cx, |this, cx| this.set_default_model(None, cx));
                            }),
                    );
                }
                for group in &groups {
                    menu = menu.label(group.label.clone());
                    for model in &group.models {
                        let (instance_id, slug) = (group.instance_id.clone(), model.slug.clone());
                        let (entity, catalog) = (entity.clone(), catalog.clone());
                        menu = menu.item(
                            PopupMenuItem::new(model.name.clone())
                                .checked(model.selected)
                                .disabled(!group.usable)
                                .on_click(move |_, _, cx| {
                                    let selection = catalog.select_model(&instance_id, &slug);
                                    let _ = entity.update(cx, |this, cx| {
                                        this.set_default_model(selection, cx)
                                    });
                                }),
                        );
                    }
                }
                menu
            });

        // Environments.
        let mut environments = div().flex().flex_col().gap_1();
        for env in self.state.environments().to_vec() {
            let local = env.kind == EnvironmentKind::Local;
            let dot = match env.connection {
                ConnectionState::Connected => tokens.success,
                ConnectionState::Connecting | ConnectionState::Backoff => tokens.warning,
                ConnectionState::AuthFailed => tokens.error,
                ConnectionState::Disconnected => tokens.muted_foreground,
            };
            let renaming = self
                .settings_rename
                .as_ref()
                .filter(|r| r.environment == env.id)
                .map(|r| r.input.clone());
            let (rename_id, reconnect_id, remove_id) =
                (env.id.clone(), env.id.clone(), env.id.clone());
            let label = env.label.clone();
            let key = env.id.as_str().to_owned();
            environments = environments.child(
                div()
                    .id(SharedString::from(format!("settings-env-{key}")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .child(div().flex_none().size(px(8.)).rounded_full().bg(dot))
                    .child(match renaming {
                        Some(input) => div().flex_1().child(Input::new(&input)).into_any_element(),
                        None => div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(env.label.clone()))
                            .child(div().text_xs().text_color(tokens.muted_foreground).child(
                                format!(
                                    "{} · {}",
                                    if local { "This computer" } else { "Remote" },
                                    env.connection.label()
                                ),
                            ))
                            .into_any_element(),
                    })
                    .when(!local, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("rename-{key}")))
                                .ghost()
                                .small()
                                .label("Rename")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_rename(&rename_id, &label, window, cx)
                                })),
                        )
                    })
                    .when(!local, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("reconnect-{key}")))
                                .ghost()
                                .small()
                                .label("Reconnect")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.execute(Some(Command::ReconnectEnvironment {
                                        environment_id: reconnect_id.clone(),
                                    }));
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!local, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("remove-{key}")))
                                .ghost()
                                .small()
                                .danger()
                                .label("Remove")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_environment(&remove_id, cx);
                                })),
                        )
                    }),
            );
        }

        let card =
            div()
                .id("settings")
                .test_support()
                .key_context("Settings")
                .flex()
                .flex_col()
                .gap_4()
                .w(px(640.))
                .max_h(relative(0.85))
                .overflow_y_scroll()
                .p_5()
                .rounded_xl()
                .border_1()
                .border_color(tokens.border)
                .bg(tokens.popover)
                .shadow_lg()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Settings"),
                        )
                        .child(
                            div()
                                .id("settings-close")
                                .cursor_pointer()
                                .p_1()
                                .rounded_md()
                                .hover(|s| s.bg(tokens.accent))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_settings(window, cx)
                                }))
                                .child(Icon::new(IconName::Close).small()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(section("Appearance"))
                        .child(theme_row),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(section("Default model"))
                        .child(div().text_xs().text_color(tokens.muted_foreground).child(
                            "New threads start with this unless the project has a last pick.",
                        ))
                        .child(div().flex().child(default_picker)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(section("Environments"))
                        .child(environments)
                        .child(
                            div().flex().child(
                                Button::new("settings-add-environment")
                                    .outline()
                                    .small()
                                    .icon(IconName::Plus)
                                    .label("Add environment…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.settings_open = false;
                                        this.open_add_environment(window, cx);
                                    })),
                            ),
                        ),
                );

        div()
            .id("settings-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(72.))
            .bg(black().opacity(0.25))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_settings(window, cx)),
            )
            .child(card)
    }
}

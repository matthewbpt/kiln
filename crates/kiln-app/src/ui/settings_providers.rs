//! Settings → Providers, after T3's `ProviderSettingsPanel` and `ProviderInstanceCard`: the
//! provider list (status dot, name, version, status line, enable switch) beside the selected
//! instance's editor (Status, Display name, Runtime, Environment, Models), "Add provider", delete
//! for extra instances, and the refresh that checks the CLIs again. Every edit goes to this
//! computer's server at once as a `providerInstanceMutation` ([`crate::model::providers`]).

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::providers::{
    self, DRIVERS, ProviderMaintenance, ProviderRow, ProviderSettings, ProviderUpdateTarget,
    StatusKey, derive_instance_id, looks_secret, runtime_fields,
};
use crate::model::{Command, ConnectionState, Environment, EnvironmentKind};
use crate::theme::{self, ActiveTokens as _};

/// The page's own state: which instance is selected and the inputs of its editor.
pub(super) struct ProvidersUi {
    selected: Option<String>,
    /// The instance the inputs below were made for.
    inputs_for: Option<String>,
    display_name: Option<Entity<InputState>>,
    fields: Vec<(&'static str, Entity<InputState>)>,
    var_name: Option<Entity<InputState>>,
    var_value: Option<Entity<InputState>>,
    model_slug: Option<Entity<InputState>>,
    add: Option<AddForm>,
    confirm_delete: bool,
    error: Option<String>,
    refreshing: bool,
    updates: HashMap<ProviderUpdateTarget, ProviderUpdateRequest>,
    _subscriptions: Vec<Subscription>,
}

struct ProviderUpdateRequest {
    previous_state: serde_json::Value,
    error: Option<String>,
}

struct AddForm {
    driver: &'static str,
    label: Entity<InputState>,
    error: Option<String>,
    _subscription: Subscription,
}

impl ProvidersUi {
    pub(super) fn new() -> Self {
        ProvidersUi {
            selected: None,
            inputs_for: None,
            display_name: None,
            fields: Vec::new(),
            var_name: None,
            var_value: None,
            model_slug: None,
            add: None,
            confirm_delete: false,
            error: None,
            refreshing: false,
            updates: HashMap::new(),
            _subscriptions: Vec::new(),
        }
    }
}

fn dot_color(status: StatusKey, tokens: &theme::Tokens) -> Hsla {
    match status {
        StatusKey::Ready => tokens.success,
        StatusKey::Error => tokens.error,
        StatusKey::Warning => tokens.warning,
        StatusKey::Neutral => tokens.muted_foreground,
        StatusKey::Disabled => tokens.muted_foreground.opacity(0.5),
    }
}

/// "Checked 5m ago", as T3's `ProviderLastChecked`.
pub(super) fn checked_label(checked_at: Option<&str>) -> String {
    let Some(at) = checked_at.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()) else {
        return "Checked unavailable".into();
    };
    let seconds = (chrono::Utc::now() - at.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    match seconds {
        0..60 => "Checked just now".into(),
        60..3600 => format!("Checked {}m ago", seconds / 60),
        3600..86400 => format!("Checked {}h ago", seconds / 3600),
        _ => format!("Checked {}d ago", seconds / 86400),
    }
}

fn section_title(title: impl Into<SharedString>) -> Div {
    div()
        .text_sm()
        .font_weight(FontWeight::SEMIBOLD)
        .child(title.into())
}

fn card(tokens: &theme::Tokens) -> Div {
    div()
        .flex()
        .flex_col()
        .rounded_xl()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.card)
}

/// A settings row: title and description on the left, a control on the right (or below).
fn settings_row(
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    control: Option<AnyElement>,
    tokens: &theme::Tokens,
) -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_3()
        .px_4()
        .py_3()
        .border_t_1()
        .border_color(tokens.border)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(200.))
                .gap_1()
                .child(div().text_sm().child(title.into()))
                .children(
                    description
                        .map(|d| div().text_xs().text_color(tokens.muted_foreground).child(d)),
                ),
        )
        .children(control)
}

impl Workspace {
    fn providers_ui(&mut self) -> &mut ProvidersUi {
        self.providers_ui.get_or_insert_with(ProvidersUi::new)
    }

    fn provider_mutation(&mut self, mutation: serde_json::Value, cx: &mut Context<Self>) {
        self.backend
            .execute(Command::MutateProviderInstance { mutation });
        cx.notify();
    }

    /// The selected row's id: the one picked, else the first.
    fn selected_provider(&self, rows: &[ProviderRow]) -> Option<String> {
        let picked = self
            .providers_ui
            .as_ref()
            .and_then(|ui| ui.selected.clone());
        picked
            .filter(|id| rows.iter().any(|r| &r.instance_id == id))
            .or_else(|| rows.first().map(|r| r.instance_id.clone()))
    }

    pub(super) fn select_provider(&mut self, id: &str, cx: &mut Context<Self>) {
        let ui = self.providers_ui();
        ui.selected = Some(id.to_owned());
        ui.add = None;
        ui.confirm_delete = false;
        ui.error = None;
        cx.notify();
    }

    /// Makes the editor's inputs for `id` (once per selection), filled with what is saved.
    fn ensure_provider_inputs(
        &mut self,
        id: &str,
        settings: &ProviderSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.providers_ui().inputs_for.as_deref() == Some(id) {
            return;
        }
        let instance = settings.instance(id);
        let driver = instance["driver"].as_str().unwrap_or_default().to_owned();
        let mut subscriptions = Vec::new();
        let display_name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(providers::driver_label(&driver).unwrap_or("Instance label"))
                .default_value(
                    instance["displayName"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
        });
        subscriptions.push(cx.subscribe_in(&display_name, window, {
            let id = id.to_owned();
            move |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let value = input.read(cx).value().to_string();
                    this.commit_provider_text(&id, "displayName", &value, cx);
                }
            }
        }));
        let mut fields = Vec::new();
        for field in runtime_fields(&driver) {
            let key = field.key;
            let field_id = id.to_owned();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(field.placeholder)
                    .default_value(settings.config_field(id, key))
            });
            subscriptions.push(cx.subscribe_in(
                &input,
                window,
                move |this, input, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        let value = input.read(cx).value().to_string();
                        this.commit_provider_text(&field_id, key, &value, cx);
                    }
                },
            ));
            fields.push((key, input));
        }
        let var_name = cx.new(|cx| InputState::new(window, cx).placeholder("NAME"));
        let var_value = cx.new(|cx| InputState::new(window, cx).placeholder("Value"));
        // A name that looks secret masks its value as it is typed.
        let value_for_mask = var_value.clone();
        subscriptions.push(cx.subscribe_in(
            &var_name,
            window,
            move |_, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    let secret = looks_secret(&input.read(cx).value());
                    value_for_mask.update(cx, |value, cx| value.set_masked(secret, window, cx));
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &var_value,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.add_provider_variable(window, cx);
                }
            },
        ));
        let model_slug = cx.new(|cx| InputState::new(window, cx).placeholder("Model slug"));
        subscriptions.push(cx.subscribe_in(
            &model_slug,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.add_provider_model(window, cx);
                }
            },
        ));
        let ui = self.providers_ui();
        ui.inputs_for = Some(id.to_owned());
        ui.display_name = Some(display_name);
        ui.fields = fields;
        ui.var_name = Some(var_name);
        ui.var_value = Some(var_value);
        ui.model_slug = Some(model_slug);
        ui._subscriptions = subscriptions;
    }

    /// A text field left (Enter or blur): saved when it differs from what the server holds.
    fn commit_provider_text(
        &mut self,
        id: &str,
        key: &'static str,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self.state.provider_settings().cloned() else {
            return;
        };
        let mutation = if key == "displayName" {
            let saved = settings.instance(id)["displayName"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if saved == value.trim() {
                return;
            }
            settings.set_display_name(id, value)
        } else {
            if settings.config_field(id, key) == value.trim() {
                return;
            }
            settings.set_config_field(id, key, value)
        };
        self.provider_mutation(mutation, cx);
    }

    fn add_provider_variable(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(id), Some(name), Some(value)) = (
            self.providers_ui().inputs_for.clone(),
            self.providers_ui().var_name.clone(),
            self.providers_ui().var_value.clone(),
        ) else {
            return;
        };
        let Some(settings) = self.state.provider_settings().cloned() else {
            return;
        };
        let typed_name = name.read(cx).value().to_string();
        let typed_value = value.read(cx).value().to_string();
        match settings.set_variable(&id, &typed_name, &typed_value) {
            Ok(mutation) => {
                self.providers_ui().error = None;
                name.update(cx, |i, cx| i.set_value("", window, cx));
                value.update(cx, |i, cx| {
                    i.set_value("", window, cx);
                    i.set_masked(false, window, cx);
                });
                self.provider_mutation(mutation, cx);
            }
            Err(message) => {
                self.providers_ui().error = Some(message);
                cx.notify();
            }
        }
    }

    fn add_provider_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(id), Some(slug)) = (
            self.providers_ui().inputs_for.clone(),
            self.providers_ui().model_slug.clone(),
        ) else {
            return;
        };
        let Some(settings) = self.state.provider_settings().cloned() else {
            return;
        };
        let typed = slug.read(cx).value().to_string();
        match settings.add_custom_model(&id, &typed) {
            Ok(mutation) => {
                self.providers_ui().error = None;
                slug.update(cx, |i, cx| i.set_value("", window, cx));
                self.provider_mutation(mutation, cx);
            }
            Err(message) => {
                self.providers_ui().error = Some(message);
                cx.notify();
            }
        }
    }

    fn open_add_provider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let label = cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Work"));
        let subscription =
            cx.subscribe_in(
                &label,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::PressEnter { .. } => this.submit_add_provider(cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            );
        label.update(cx, |input, cx| input.focus(window, cx));
        let ui = self.providers_ui();
        ui.add = Some(AddForm {
            driver: DRIVERS[0].0,
            label,
            error: None,
            _subscription: subscription,
        });
        ui.confirm_delete = false;
        cx.notify();
    }

    fn submit_add_provider(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.state.provider_settings().cloned() else {
            return;
        };
        let Some(form) = self.providers_ui().add.as_ref() else {
            return;
        };
        let label = form.label.read(cx).value().to_string();
        match settings.create(form.driver, &label) {
            Ok((id, mutation)) => {
                let ui = self.providers_ui();
                ui.add = None;
                ui.selected = Some(id);
                self.provider_mutation(mutation, cx);
            }
            Err(error) => {
                if let Some(form) = self.providers_ui().add.as_mut() {
                    form.error = Some(error);
                }
                cx.notify();
            }
        }
    }

    /// Test hook: focuses one of the selected instance's inputs (`displayName`, a Runtime key,
    /// `varName`, `varValue`, `modelSlug`, `addLabel`).
    pub fn focus_provider_input(&mut self, which: &str, window: &mut Window, cx: &mut App) {
        let Some(ui) = self.providers_ui.as_ref() else {
            return;
        };
        let input = match which {
            "displayName" => ui.display_name.clone(),
            "varName" => ui.var_name.clone(),
            "varValue" => ui.var_value.clone(),
            "modelSlug" => ui.model_slug.clone(),
            "addLabel" => ui.add.as_ref().map(|a| a.label.clone()),
            key => ui
                .fields
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, i)| i.clone()),
        };
        if let Some(input) = input {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    pub(super) fn settings_providers(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = *cx.tokens();
        let environments = self.state.environments().to_vec();
        let mut page = div()
            .id("settings-providers")
            .test_support()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_title("Providers"))
                    .child(self.update_all_button(&tokens, cx)),
            );
        for environment in environments
            .iter()
            .filter(|e| e.kind == EnvironmentKind::Local)
        {
            page = page.child(self.render_local_providers(environment, window, cx));
        }
        for environment in environments
            .iter()
            .filter(|e| e.kind == EnvironmentKind::Remote)
        {
            page = page.child(self.render_linked_providers(environment, &tokens, cx));
        }
        if environments.is_empty() {
            page = page.child("No connected or saved environments.");
        }
        page.into_any_element()
    }

    fn update_all_button(
        &self,
        tokens: &theme::Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let eligible = !self.eligible_provider_updates().is_empty();
        gpui_kit::base::Button::new("providers-update-all")
            .accessibility_label("Update all")
            .disabled(!eligible)
            .rounded_md()
            .border_1()
            .border_color(tokens.border)
            .px_3()
            .py_1()
            .text_sm()
            .hover(|style| style.bg(tokens.accent))
            .styles(|styles| styles.disabled(|style| style.text_color(tokens.muted_foreground)))
            .on_click(cx.listener(|this, _, _, cx| this.request_all_provider_updates(cx)))
            .child("Update all")
    }

    fn eligible_provider_updates(&self) -> Vec<ProviderUpdateTarget> {
        let mut targets = Vec::new();
        for environment in self.state.environments() {
            if self.providers_ui.as_ref().is_some_and(|ui| {
                ui.updates.iter().any(|(target, request)| {
                    target.environment_id == environment.id && request.error.is_none()
                })
            }) {
                continue;
            }
            let Some(settings) = self.state.provider_settings_for(&environment.id) else {
                continue;
            };
            let access = self.provider_update_access(environment);
            targets.extend(settings.providers.iter().filter_map(|provider| {
                let driver = provider["driver"].as_str()?;
                let instance_id = provider["instanceId"].as_str()?;
                ProviderMaintenance::new(provider)
                    .update_blocker(environment.connection, access)
                    .is_none()
                    .then(|| ProviderUpdateTarget {
                        environment_id: environment.id.clone(),
                        driver: driver.into(),
                        instance_id: instance_id.into(),
                    })
            }));
        }
        targets
    }

    fn request_all_provider_updates(&mut self, cx: &mut Context<Self>) {
        let targets = self.eligible_provider_updates();
        if targets.is_empty() {
            return;
        }
        for target in &targets {
            let previous_state = self
                .state
                .provider_settings_for(&target.environment_id)
                .and_then(|settings| settings.provider(&target.instance_id))
                .map(|provider| ProviderMaintenance::new(provider).update_state().clone())
                .unwrap_or_default();
            self.providers_ui().updates.insert(
                target.clone(),
                ProviderUpdateRequest {
                    previous_state,
                    error: None,
                },
            );
        }
        self.backend.execute(Command::UpdateAllProviders(targets));
        cx.notify();
    }

    fn render_local_providers(
        &mut self,
        environment: &Environment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = *cx.tokens();
        let Some(settings) = self.state.provider_settings().cloned() else {
            return div()
                .text_sm()
                .text_color(tokens.muted_foreground)
                .flex()
                .flex_col()
                .child(section_title(environment.label.clone()))
                .child(provider_environment_status(environment, None))
                .into_any_element();
        };
        let rows = settings.rows();
        let selected = self.selected_provider(&rows);
        if let Some(id) = &selected {
            self.ensure_provider_inputs(id, &settings, window, cx);
        }
        let refreshing = self.providers_ui().refreshing;
        let adding = self.providers_ui().add.is_some();

        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .child(section_title(environment.label.clone()))
            .child(
                Button::new("providers-add-icon")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Plus)
                    .tooltip("Add provider")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_add_provider(window, cx)),
                    ),
            )
            .child(div().flex_1())
            .child(
                Button::new("providers-refresh")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Redo)
                    .tooltip("Refresh provider status")
                    .label(if refreshing {
                        "Refreshing providers".to_owned()
                    } else {
                        checked_label(settings.checked_at())
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.providers_ui().refreshing = true;
                        this.backend.execute(Command::RefreshProviders);
                        cx.notify();
                    })),
            );

        let mut list = div()
            .id("providers-list")
            .flex()
            .flex_col()
            .w(px(272.))
            .flex_none()
            .border_r_1()
            .border_color(tokens.border);
        for row in &rows {
            let maintenance = settings
                .provider(&row.instance_id)
                .map(ProviderMaintenance::new);
            let selected = !adding && selected.as_deref() == Some(&row.instance_id);
            let progress = (!selected)
                .then(|| {
                    match self.provider_update_request(environment, row, maintenance.as_ref()) {
                        Some(Some(error)) => Some(format!("Update request failed · {error}")),
                        request => maintenance
                            .as_ref()
                            .and_then(ProviderMaintenance::update_status)
                            .or_else(|| request.map(|_| "Requesting update".to_owned())),
                    }
                })
                .flatten();
            list = list.child(self.render_provider_row(
                row,
                maintenance.as_ref().and_then(ProviderMaintenance::latest),
                progress,
                selected,
                &tokens,
                cx,
            ));
        }
        list = list.child(
            div()
                .id("providers-add")
                .test_support()
                .flex()
                .items_center()
                .gap_3()
                .px_4()
                .py_3()
                .cursor_pointer()
                .text_sm()
                .text_color(tokens.muted_foreground)
                .hover(|d| d.text_color(tokens.foreground))
                .on_click(cx.listener(|this, _, window, cx| this.open_add_provider(window, cx)))
                .child(Icon::new(IconName::Plus).small())
                .child("Add provider"),
        );

        let detail = if adding {
            self.render_add_provider(&settings, &tokens, cx)
                .into_any_element()
        } else if let Some(id) = &selected {
            let row = rows
                .iter()
                .find(|row| row.instance_id == *id)
                .expect("selected provider");
            div()
                .children(settings.provider(id).map(|provider| {
                    self.render_provider_maintenance(environment, row, provider, &tokens, cx)
                        .px_4()
                        .pt_3()
                }))
                .child(self.render_provider_editor(id, &settings, &rows, &tokens, cx))
                .into_any_element()
        } else {
            div()
                .p_6()
                .text_sm()
                .text_color(tokens.muted_foreground)
                .child("No providers.")
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(header)
            .when(environment.connection != ConnectionState::Connected, |d| {
                d.child(provider_environment_status(environment, Some(&settings)))
            })
            .child(
                card(&tokens)
                    .flex_row()
                    .overflow_hidden()
                    .child(list)
                    .child(div().flex_1().min_w_0().child(detail)),
            )
            .into_any_element()
    }

    fn render_linked_providers(
        &self,
        environment: &Environment,
        tokens: &theme::Tokens,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let settings = self.state.provider_settings_for(&environment.id);
        let mut group = card(tokens)
            .id(SharedString::from(format!(
                "provider-environment-{}",
                environment.id.as_str()
            )))
            .role(Role::Group)
            .aria_label(format!("Providers on {}", environment.label))
            .child(
                div()
                    .px_4()
                    .py_2()
                    .child(section_title(environment.label.clone())),
            );
        if environment.connection != ConnectionState::Connected
            || settings.is_none_or(|s| s.providers.is_empty())
        {
            group = group.child(
                div()
                    .px_4()
                    .pb_2()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(provider_environment_status(environment, settings)),
            );
        }
        if let Some(settings) = settings {
            for row in settings.rows() {
                let version = row.version_label.as_deref().unwrap_or("Version unknown");
                let info = format!("{} · {version} · {}", row.name, row.headline);
                group = group.child(
                    div()
                        .border_t_1()
                        .border_color(tokens.border)
                        .px_4()
                        .py_2()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "provider-info-{}-{}",
                                    environment.id.as_str(),
                                    row.instance_id
                                )))
                                .min_w_0()
                                .role(Role::Group)
                                .aria_label(info.clone())
                                .child(div().text_sm().test_text(info.clone()).child(info))
                                .children(row.detail.clone().map(|detail| {
                                    div()
                                        .text_xs()
                                        .text_color(tokens.muted_foreground)
                                        .child(detail)
                                })),
                        )
                        .children(settings.provider(&row.instance_id).map(|provider| {
                            self.render_provider_maintenance(
                                environment,
                                &row,
                                provider,
                                tokens,
                                cx,
                            )
                        })),
                );
            }
        }
        group
    }

    fn render_provider_maintenance(
        &self,
        environment: &Environment,
        row: &ProviderRow,
        provider: &serde_json::Value,
        tokens: &theme::Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let target = ProviderUpdateTarget {
            environment_id: environment.id.clone(),
            driver: row.driver.clone(),
            instance_id: row.instance_id.clone(),
        };
        let maintenance = ProviderMaintenance::new(provider);
        let request = self.provider_update_request(environment, row, Some(&maintenance));
        let pending = request.is_some_and(Option::is_none);
        let blocker = maintenance.individual_update_blocker(
            environment.connection,
            self.provider_update_access(environment),
        );
        let status = maintenance.update_status();
        let latest = maintenance.latest();
        let id = format!(
            "provider-update-{}-{}",
            environment.id.as_str(),
            row.instance_id
        );
        let mut controls = div()
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .text_color(tokens.muted_foreground);
        let updating = maintenance.is_active();
        if let Some(message) = latest.map(|v| format!("Available version {v}")) {
            controls = controls.child(maintenance_text("available", &id, message));
        }
        if let Some(message) = status {
            controls = controls.child(maintenance_text("outcome", &id, message));
        }
        if let Some(Some(error)) = request {
            let message = format!("Update request failed · {error}");
            controls = controls.child(div().text_color(tokens.error).child(maintenance_text(
                "request-error",
                &id,
                message,
            )));
        }
        if pending {
            controls = controls.when(!updating, |d| {
                d.child(maintenance_text("requesting", &id, "Requesting update"))
            });
        } else if let Some(reason) = blocker {
            if !updating {
                controls = controls.child(maintenance_text("unavailable", &id, reason));
            }
        } else {
            let label = format!("Update {} on {}", row.name, environment.label);
            let pointer_target = target.clone();
            // The accessibility action needs this button's laid-out bounds to reveal it.
            let position = Rc::new(Cell::new(None::<Bounds<Pixels>>));
            let scroll = self.settings_scroll.clone();
            controls = controls.child(
                div().child(
                    div()
                        .id(SharedString::from(id))
                        .test_support()
                        .role(Role::Button)
                        .aria_label(label)
                        .tab_index(0)
                        .relative()
                        .cursor_pointer()
                        .rounded_md()
                        .border_1()
                        .border_color(tokens.border)
                        .px_2()
                        .py_1()
                        .text_color(tokens.foreground)
                        .hover(|style| style.bg(tokens.accent))
                        .focus_visible(|style| style.border_color(tokens.primary))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.request_provider_update(pointer_target.clone(), cx)
                        }))
                        // A provider below the scroll viewport still has a named action.
                        .on_a11y_action(AccessibleAction::Click, {
                            let activate = cx.listener(move |this, _: &(), _, cx| {
                                this.request_provider_update(target.clone(), cx)
                            });
                            move |_, window, cx| activate(&(), window, cx)
                        })
                        .on_a11y_action(AccessibleAction::ScrollIntoView, {
                            let position = position.clone();
                            move |_, window, _| {
                                let Some(button) = position.get() else {
                                    return;
                                };
                                let viewport = scroll.bounds();
                                let mut offset = scroll.offset();
                                offset.y = (offset.y + viewport.center().y - button.center().y)
                                    .clamp(-scroll.max_offset().y, px(0.));
                                scroll.set_offset(offset);
                                window.refresh();
                            }
                        })
                        .child("Update")
                        .child(
                            canvas(
                                move |bounds, _, _| position.set(Some(bounds)),
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        ),
                ),
            );
        }
        controls
    }

    fn provider_update_request(
        &self,
        environment: &Environment,
        row: &ProviderRow,
        maintenance: Option<&ProviderMaintenance<'_>>,
    ) -> Option<&Option<String>> {
        let request = self
            .providers_ui
            .as_ref()?
            .updates
            .get(&ProviderUpdateTarget {
                environment_id: environment.id.clone(),
                driver: row.driver.clone(),
                instance_id: row.instance_id.clone(),
            })?;
        // A newer server state can arrive even if the request socket was lost.
        if request.error.is_some()
            && maintenance.is_some_and(|maintenance| {
                maintenance.update_status().is_some()
                    && maintenance.update_state() != &request.previous_state
            })
        {
            return None;
        }
        Some(&request.error)
    }

    fn provider_update_access(&self, environment: &Environment) -> Option<bool> {
        self.state
            .environment_access(environment.id.as_str())?
            .can_manage_providers()
    }

    fn request_provider_update(&mut self, target: ProviderUpdateTarget, cx: &mut Context<Self>) {
        let Some(environment) = self
            .state
            .environments()
            .iter()
            .find(|e| e.id == target.environment_id)
        else {
            return;
        };
        let Some(provider) = self
            .state
            .provider_settings_for(&environment.id)
            .and_then(|settings| settings.provider(&target.instance_id))
        else {
            return;
        };
        let maintenance = ProviderMaintenance::new(provider);
        if provider["driver"] != target.driver
            || maintenance
                .individual_update_blocker(
                    environment.connection,
                    self.provider_update_access(environment),
                )
                .is_some()
        {
            return;
        }
        let previous_state = maintenance.update_state().clone();
        let updates = &mut self.providers_ui().updates;
        if updates
            .get(&target)
            .is_some_and(|request| request.error.is_none())
        {
            return;
        }
        updates.insert(
            target.clone(),
            ProviderUpdateRequest {
                previous_state,
                error: None,
            },
        );
        self.backend.execute(Command::UpdateProvider(target));
        cx.notify();
    }

    pub(super) fn provider_update_finished(
        &mut self,
        target: ProviderUpdateTarget,
        error: Option<String>,
    ) {
        if let Some(ui) = self.providers_ui.as_mut() {
            if let Some(error) = error {
                if let Some(request) = ui.updates.get_mut(&target) {
                    request.error = Some(error);
                }
            } else {
                ui.updates.remove(&target);
            }
        }
    }

    fn render_provider_row(
        &self,
        row: &ProviderRow,
        latest: Option<String>,
        progress: Option<String>,
        selected: bool,
        tokens: &theme::Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = row.instance_id.clone();
        let switch_id = row.instance_id.clone();
        let accessible_id = row.instance_id.clone();
        let needs_attention = matches!(row.status, StatusKey::Error | StatusKey::Warning);
        let status_line = match (&row.detail, needs_attention) {
            (Some(detail), true) => format!("{} · {detail}", row.headline),
            _ => row.headline.clone(),
        };
        div()
            .id(SharedString::from(format!(
                "provider-row-{}",
                row.instance_id
            )))
            .test_support()
            .flex()
            .items_start()
            .gap_3()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(tokens.border)
            .cursor_pointer()
            .when(selected, |d| d.bg(tokens.muted))
            .when(!selected, |d| d.hover(|d| d.bg(tokens.muted.opacity(0.5))))
            .on_click(cx.listener(move |this, _, _, cx| this.select_provider(&id, cx)))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "provider-select-{}",
                        row.instance_id
                    )))
                    .role(Role::Button)
                    .aria_label(format!("Select {}", row.name))
                    .tab_index(0)
                    .on_a11y_action(AccessibleAction::Click, {
                        let select = cx.listener(move |this, _: &(), _, cx| {
                            this.select_provider(&accessible_id, cx)
                        });
                        move |_, window, cx| select(&(), window, cx)
                    })
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .when(!row.enabled && !selected, |d| d.opacity(0.6))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(row.name.clone()),
                            )
                            .children(row.version_label.clone().map(|v| {
                                div()
                                    .text_xs()
                                    .font_family("monospace")
                                    .text_color(tokens.muted_foreground)
                                    .child(v)
                            })),
                    )
                    .children(latest.map(|version| {
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(format!("{version} available"))
                    }))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap_1p5()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(
                                div()
                                    .mt(px(5.))
                                    .size(px(6.))
                                    .flex_none()
                                    .rounded_full()
                                    .bg(dot_color(row.status, tokens)),
                            )
                            .child(div().line_clamp(2).child(status_line)),
                    )
                    .children(progress.map(|progress| {
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(maintenance_text("list-outcome", &row.instance_id, progress))
                    })),
            )
            .when(row.supported, |d| {
                d.child(
                    Switch::new(SharedString::from(format!("provider-enable-{switch_id}")))
                        .checked(row.enabled)
                        .tooltip(format!("Enable {}", row.name))
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            if let Some(settings) = this.state.provider_settings() {
                                let mutation = settings.set_enabled(&switch_id, *on);
                                this.provider_mutation(mutation, cx);
                            }
                        })),
                )
            })
    }

    fn render_provider_editor(
        &self,
        id: &str,
        settings: &ProviderSettings,
        rows: &[ProviderRow],
        tokens: &theme::Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = self
            .providers_ui
            .as_ref()
            .expect("made by settings_providers");
        let row = rows
            .iter()
            .find(|r| r.instance_id == id)
            .expect("the selected row exists");
        let provider = settings.provider(id);

        // Header: name, version, delete.
        let delete_id = id.to_owned();
        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_3()
            .child(section_title(row.name.clone()))
            .child(div().flex_1())
            .children(row.version_label.clone().map(|v| {
                div()
                    .text_xs()
                    .font_family("monospace")
                    .text_color(tokens.muted_foreground)
                    .child(v)
            }))
            .when(row.removable, |d| {
                d.child(
                    Button::new("provider-delete")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Delete)
                        .tooltip(format!("Delete instance {id}"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.providers_ui().confirm_delete = true;
                            cx.notify();
                        })),
                )
            });
        let confirm = ui.confirm_delete.then(|| {
            div()
                .id("provider-delete-confirm")
                .test_support()
                .flex()
                .flex_col()
                .gap_2()
                .mx_4()
                .mb_3()
                .p_3()
                .rounded_lg()
                .bg(tokens.error_surface)
                .text_sm()
                .child(format!("Delete instance '{}'?", id))
                .child(div().text_xs().child(
                    "Its saved settings, including any custom binary path, will be removed.",
                ))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("provider-delete-yes")
                                .danger()
                                .small()
                                .label("Delete")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let ui = this.providers_ui();
                                    ui.confirm_delete = false;
                                    ui.selected = None;
                                    this.provider_mutation(
                                        ProviderSettings::remove(&delete_id),
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("provider-delete-no")
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.providers_ui().confirm_delete = false;
                                    cx.notify();
                                })),
                        ),
                )
        });

        // Status and display name.
        let mut status = div().flex().flex_col().gap_1().child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .text_sm()
                .child(
                    div()
                        .size(px(6.))
                        .rounded_full()
                        .bg(dot_color(row.status, tokens)),
                )
                .child(row.headline.clone()),
        );
        if let Some(detail) = &row.detail {
            status = status.child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(detail.clone()),
            );
        }
        if let Some(email) = provider.and_then(|p| p["auth"]["email"].as_str()) {
            status = status.child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(format!("Signed in as {email}")),
            );
        }
        let identity = card(tokens)
            .border_0()
            .child(row_with_status(status, tokens))
            .when_some(ui.display_name.clone(), |d, input| {
                d.child(settings_row(
                    "Display name",
                    None,
                    Some(
                        div()
                            .id("provider-display-name")
                            .test_support()
                            .w(px(224.))
                            .child(Input::new(&input).small())
                            .into_any_element(),
                    ),
                    tokens,
                ))
            });

        let mut runtime = div().flex().flex_col();
        if row.supported {
            for field in runtime_fields(&row.driver) {
                if let Some((_, input)) = ui.fields.iter().find(|(k, _)| *k == field.key) {
                    runtime = runtime.child(settings_row(
                        field.title,
                        Some(field.description.into()),
                        Some(
                            div()
                                .id(SharedString::from(format!("provider-field-{}", field.key)))
                                .test_support()
                                .w(px(260.))
                                .child(Input::new(input).small())
                                .into_any_element(),
                        ),
                        tokens,
                    ));
                }
            }
        } else {
            runtime = runtime.child(settings_row(
                "Driver",
                Some(
                    format!(
                        "This instance uses {}, which is not available in this build. Its configuration is preserved.",
                        row.driver
                    )
                    .into(),
                ),
                None,
                tokens,
            ));
        }

        // Environment.
        let mut variables = div().flex().flex_col();
        for variable in settings.environment(id) {
            let remove_id = id.to_owned();
            let toggle_id = id.to_owned();
            let name = variable.name.clone();
            let toggle_name = variable.name.clone();
            let sensitive = variable.sensitive;
            let shown = if variable.sensitive {
                if variable.saved {
                    "••••••".to_owned()
                } else {
                    "Not set".to_owned()
                }
            } else {
                variable.value.clone()
            };
            variables = variables.child(
                div()
                    .id(SharedString::from(format!(
                        "provider-env-{}",
                        variable.name
                    )))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(tokens.border)
                    .text_sm()
                    .child(
                        div()
                            .font_family("monospace")
                            .w(px(200.))
                            .truncate()
                            .child(variable.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family("monospace")
                            .text_color(tokens.muted_foreground)
                            .child(shown),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "provider-env-sensitive-{}",
                            variable.name
                        )))
                        .ghost()
                        .xsmall()
                        .label(if sensitive {
                            "Sensitive, stored separately"
                        } else {
                            "Plain text"
                        })
                        .tooltip(format!(
                            "Mark environment variable {} as sensitive",
                            variable.name
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(settings) = this.state.provider_settings() {
                                let mutation = settings.set_variable_sensitive(
                                    &toggle_id,
                                    &toggle_name,
                                    !sensitive,
                                );
                                this.provider_mutation(mutation, cx);
                            }
                        })),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "provider-env-remove-{}",
                            variable.name
                        )))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .tooltip(format!("Remove environment variable {}", variable.name))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(settings) = this.state.provider_settings() {
                                let mutation = settings.remove_variable(&remove_id, &name);
                                this.provider_mutation(mutation, cx);
                            }
                        })),
                    ),
            );
        }
        let add_variable = match (ui.var_name.clone(), ui.var_value.clone()) {
            (Some(name), Some(value)) => Some(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(tokens.border)
                    .child(div().w(px(200.)).child(Input::new(&name).small()))
                    .child(div().flex_1().child(Input::new(&value).small()))
                    .child(
                        Button::new("provider-env-add")
                            .small()
                            .outline()
                            .label("Add variable")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_provider_variable(window, cx)
                            })),
                    ),
            ),
            _ => None,
        };
        let environment = card(tokens)
            .border_0()
            .child(
                div()
                    .px_4()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().child("Variables"))
                    .child(div().text_xs().text_color(tokens.muted_foreground).child(
                        "Sensitive values are stored separately and never returned to the app.",
                    )),
            )
            .child(variables)
            .children(add_variable);

        // Models.
        let custom: Vec<String> = settings
            .custom_models(id)
            .into_iter()
            .map(|(slug, _)| slug)
            .collect();
        let mut models = div().flex().flex_col();
        for model in provider
            .and_then(|p| p["models"].as_array())
            .into_iter()
            .flatten()
        {
            let slug = model["slug"].as_str().unwrap_or_default().to_owned();
            let is_custom = custom.contains(&slug);
            let remove_id = id.to_owned();
            let remove_slug = slug.clone();
            models = models.child(
                div()
                    .id(SharedString::from(format!("provider-model-{slug}")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(tokens.border)
                    .text_sm()
                    .child(model["name"].as_str().unwrap_or(&slug).to_owned())
                    .child(
                        div()
                            .text_xs()
                            .font_family("monospace")
                            .text_color(tokens.muted_foreground)
                            .child(slug.clone()),
                    )
                    .when(is_custom, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .px_1()
                                .rounded_sm()
                                .bg(tokens.muted)
                                .child("custom"),
                        )
                    })
                    .child(div().flex_1())
                    .when(is_custom, |d| {
                        d.child(
                            Button::new(SharedString::from(format!(
                                "provider-model-remove-{slug}"
                            )))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Remove custom model")
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Some(settings) = this.state.provider_settings() {
                                        let mutation =
                                            settings.remove_custom_model(&remove_id, &remove_slug);
                                        this.provider_mutation(mutation, cx);
                                    }
                                },
                            )),
                        )
                    }),
            );
        }
        let models_card = card(tokens)
            .border_0()
            .child(
                div()
                    .px_4()
                    .py_3()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child("Model preferences and custom models are saved on the selected environment and shared across connected devices."),
            )
            .child(models)
            .when_some(ui.model_slug.clone(), |d, slug| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_4()
                        .py_2()
                        .border_t_1()
                        .border_color(tokens.border)
                        .child(div().flex_1().child(Input::new(&slug).small()))
                        .child(
                            Button::new("provider-model-add")
                                .small()
                                .outline()
                                .label("Add custom model")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_provider_model(window, cx)
                                })),
                        ),
                )
            });

        div()
            .id("provider-editor")
            .test_support()
            .flex()
            .flex_col()
            .gap_4()
            .pb_4()
            .child(header)
            .children(confirm)
            .children(ui.error.clone().map(|error| {
                div()
                    .id("provider-error")
                    .test_support()
                    .mx_4()
                    .text_xs()
                    .text_color(tokens.error)
                    .child(error)
            }))
            .child(identity)
            .child(div().px_4().child(section_title("Runtime")))
            .child(card(tokens).border_0().child(runtime))
            .child(div().px_4().child(section_title("Environment")))
            .child(environment)
            .when(row.supported, |d| {
                d.child(div().px_4().child(section_title("Models")))
                    .child(models_card)
            })
    }

    fn render_add_provider(
        &self,
        settings: &ProviderSettings,
        tokens: &theme::Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let form = self
            .providers_ui
            .as_ref()
            .and_then(|ui| ui.add.as_ref())
            .expect("adding");
        let label = form.label.read(cx).value().to_string();
        let ids = settings.ids();
        let preview = derive_instance_id(form.driver, &label, ids.iter().map(String::as_str));
        let mut drivers = div().flex().gap_2();
        for (driver, driver_label) in DRIVERS {
            let button = Button::new(SharedString::from(format!("provider-add-driver-{driver}")))
                .small()
                .label(driver_label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = this.providers_ui().add.as_mut() {
                        form.driver = driver;
                    }
                    cx.notify();
                }));
            drivers = drivers.child(if driver == form.driver {
                button.primary()
            } else {
                button.outline()
            });
        }
        div()
            .id("provider-add-form")
            .test_support()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(section_title("Add provider"))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().child("Provider"))
                    .child(drivers),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().child("Label"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child("Shown in the provider list."),
                    )
                    .child(div().w(px(260.)).child(Input::new(&form.label).small())),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().child("Instance ID"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child("Letters, digits, '-', or '_'."),
                    )
                    .child(
                        div()
                            .id("provider-add-instance-id")
                            .test_support()
                            .text_sm()
                            .font_family("monospace")
                            .child(preview),
                    ),
            )
            .children(form.error.clone().map(|error| {
                div()
                    .id("provider-add-error")
                    .test_support()
                    .text_xs()
                    .text_color(tokens.error)
                    .child(error)
            }))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("provider-add-cancel")
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.providers_ui().add = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("provider-add-submit")
                            .small()
                            .primary()
                            .label("Add instance")
                            .on_click(cx.listener(|this, _, _, cx| this.submit_add_provider(cx))),
                    ),
            )
    }

    /// The refresh finished (its answer arrived): the label shows the time again.
    pub(super) fn providers_refreshed(&mut self) {
        if let Some(ui) = self.providers_ui.as_mut() {
            ui.refreshing = false;
        }
    }
}

/// The Status row: T3 gives it its own row with the status as the control.
fn row_with_status(status: Div, tokens: &theme::Tokens) -> Div {
    div()
        .flex()
        .gap_3()
        .px_4()
        .py_3()
        .border_t_1()
        .border_color(tokens.border)
        .child(div().w(px(120.)).text_sm().child("Status"))
        .child(div().flex_1().min_w_0().child(status))
}

fn provider_environment_status(
    environment: &Environment,
    settings: Option<&ProviderSettings>,
) -> impl IntoElement {
    let label = if environment.connection != ConnectionState::Connected {
        environment.connection.label()
    } else if settings.is_none() {
        "Waiting for provider status…"
    } else {
        "No providers reported"
    };
    maintenance_text("environment-status", environment.id.as_str(), label)
}

fn maintenance_text(kind: &str, id: &str, message: impl Into<SharedString>) -> impl IntoElement {
    let message = message.into();
    div()
        .id(SharedString::from(format!("{id}-{kind}")))
        .role(Role::Group)
        .aria_label(message.clone())
        .test_text(message.clone())
        .child(message)
}

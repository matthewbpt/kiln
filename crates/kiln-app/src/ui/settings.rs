//! Settings: a large dialog as T3's (`AppRouteModal` with `SettingsSidebarNav`), a nav of
//! sections on the left and the selected section on the right, scrolling on its own. The
//! sections, their names and order are T3's (see [`crate::model::settings_nav`]).

use std::path::PathBuf;

use gpui_kit::assets::IconName as Glyph;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::backdrop::backdrop;
use super::{
    SettingsSectionFirst, SettingsSectionLast, SettingsSectionNext, SettingsSectionPrevious,
    Workspace,
};
use crate::model::LimitRecoverySetting;
use crate::model::settings_nav::{NAV_GROUPS, NavKey, SettingsSection};
use crate::model::{
    Command, ConnectionState, EnvironmentId, EnvironmentKind, LinkAccess, LinkStatus,
    LinkedEnvironment, ModelSelection, Preferences, SidebarListMode, ThemePreference,
};
use crate::theme::{self, ActiveTokens as _};

pub(super) struct RenameState {
    environment: EnvironmentId,
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// The "Link an environment" form of Settings.
pub(super) struct LinkForm {
    target: Entity<InputState>,
    code: Entity<InputState>,
    access: LinkAccess,
    /// "Link both ways" (Kiln-only): the access that machine's link back here gets, if asked.
    link_back: Option<LinkAccess>,
    error: Option<String>,
    busy: bool,
    _subscriptions: Vec<Subscription>,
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
        self.state.set_list_mode(prefs.sidebar_mode);
        self.state.set_confirmations(prefs.confirmations);
        self.state.set_notification_settings(prefs.notifications);
        self.state.set_follow_up(prefs.follow_up);
        // Watching starts from how the threads stand at launch.
        self.process_notifications(chrono::Utc::now());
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
        if let Err(error) = self.current_preferences(cx).save(path) {
            tracing::warn!("saving preferences: {error}");
        }
    }

    /// The preferences as they stand.
    pub(super) fn current_preferences(&self, cx: &App) -> Preferences {
        Preferences {
            theme: theme::preference(cx),
            sidebar_mode: self.state.list_mode(),
            confirmations: self.state.confirmations(),
            notifications: self.state.notification_settings(),
            follow_up: self.state.follow_up(),
            default_model: self.state.default_model().cloned(),
            last_models: self
                .state
                .last_models()
                .iter()
                .map(|(project, model)| (project.as_str().to_owned(), model.clone()))
                .collect(),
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

    /// Opens Settings at the section it was left on.
    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_with(None, window, cx);
    }

    /// Opens Settings at `section` (an entry point that names where it leads).
    pub fn open_settings_at(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings_with(Some(section), window, cx);
    }

    /// The section Settings shows (or will show when opened).
    pub fn settings_section(&self) -> SettingsSection {
        self.settings_nav.selected()
    }

    fn open_settings_with(
        &mut self,
        section: Option<SettingsSection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_nav.open(section);
        self.settings_open = true;
        // The nav takes the arrow keys.
        self.settings_focus.focus(window, cx);
        if self.settings_link.is_none() {
            self.settings_link = Some(self.new_link_form(window, cx));
        }
        // The links may have changed since the list was last read (they expire, or answer).
        self.backend.execute(Command::RefreshLinks);
        self.backend.execute(Command::RefreshNetworkAccess);
        self.backend.execute(Command::MeasureBuildCache);
        self.refresh_archived();
        cx.notify();
    }

    fn select_settings_section(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_nav.select(section);
        self.settings_rename = None;
        self.settings_focus.focus(window, cx);
        cx.notify();
    }

    fn settings_nav_key(&mut self, key: NavKey, _: &mut Window, cx: &mut Context<Self>) {
        self.settings_nav.key(key);
        self.settings_rename = None;
        cx.notify();
    }

    fn new_link_form(&mut self, window: &mut Window, cx: &mut Context<Self>) -> LinkForm {
        let target = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Link URL, or host (100.64.0.5:3774)")
        });
        let code =
            cx.new(|cx| InputState::new(window, cx).placeholder("Link code (optional with a URL)"));
        let subscriptions = [&target, &code]
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_link_environment(cx);
                    }
                })
            })
            .into();
        LinkForm {
            target,
            code,
            access: LinkAccess::default(),
            link_back: None,
            error: None,
            busy: false,
            _subscriptions: subscriptions,
        }
    }

    fn submit_link_environment(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.settings_link else {
            return;
        };
        let (target, code) = (
            form.target.read(cx).value().to_string(),
            form.code.read(cx).value().to_string(),
        );
        let Some(command) =
            self.state
                .link_environment(&target, &code, form.access, form.link_back)
        else {
            return;
        };
        if form.busy {
            return;
        }
        form.busy = true;
        form.error = None;
        self.backend.execute(command);
        cx.notify();
    }

    /// The link form's address input, for a picked machine's address.
    pub(super) fn settings_link_target(&self) -> Option<Entity<InputState>> {
        self.settings_link.as_ref().map(|form| form.target.clone())
    }

    /// The access the link form is set to: what an access request asks for.
    pub(super) fn settings_link_access(&self) -> LinkAccess {
        self.settings_link
            .as_ref()
            .map_or_else(LinkAccess::default, |form| form.access)
    }

    /// The backend's answer to [`Command::LinkEnvironment`].
    pub(super) fn finish_link_environment(&mut self, result: Result<Option<String>, String>) {
        let Some(form) = &mut self.settings_link else {
            return;
        };
        form.busy = false;
        match result {
            Ok(notice) => {
                // The next open starts with an empty form.
                self.settings_link = None;
                self.settings_link_notice = notice;
            }
            Err(message) => form.error = Some(message),
        }
    }

    fn unlink_environment(&mut self, id: &str, cx: &mut Context<Self>) {
        let command = self.state.unlink_environment(id);
        self.backend.execute(command);
        cx.notify();
    }

    pub(super) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = false;
        self.settings_rename = None;
        self.settings_link_notice = None;
        // A pairing link is a credential: it does not linger behind a closed card.
        self.state.clear_created_pairing();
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let selected = self.settings_nav.selected();
        let content = match selected {
            SettingsSection::General => self.settings_general(cx),
            SettingsSection::Appearance => self.settings_appearance(cx),
            SettingsSection::Chat => self.render_follow_up_setting(cx).into_any_element(),
            SettingsSection::Providers => self.settings_providers(window, cx),
            SettingsSection::Threads => self.settings_threads(cx),
            SettingsSection::ScheduledTasks => self.render_scheduled_section(cx).into_any_element(),
            SettingsSection::Environments => self.settings_environments(cx),
            SettingsSection::Access => self.settings_access(cx),
            SettingsSection::Labs => self.settings_labs(cx),
            SettingsSection::Archive => self.render_archived_threads(cx).into_any_element(),
        };

        // The left nav: T3's settings sidebar, its groups set apart by space or a heading.
        let mut nav = div()
            .id("settings-nav")
            .test_support()
            .flex_none()
            .w(px(240.))
            .h_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_2()
            .pt_3()
            .border_r_1()
            .border_color(tokens.border)
            .bg(tokens.sidebar)
            .text_color(tokens.sidebar_foreground)
            .overflow_y_scroll();
        for group in NAV_GROUPS {
            let mut items = div().flex().flex_col().gap(px(2.));
            if !group.heading_hidden {
                items = items.child(
                    div()
                        .px_2()
                        .pb_1()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(tokens.sidebar_muted_foreground)
                        .child(group.heading),
                );
            }
            for &section in group.sections {
                let active = section == selected;
                items = items.child(
                    div()
                        .id(SharedString::from(format!(
                            "settings-nav-{}",
                            section.slug()
                        )))
                        .test_support()
                        .flex()
                        .items_center()
                        .gap_2()
                        .h(px(32.))
                        .px_2()
                        .rounded_md()
                        .cursor_pointer()
                        .text_sm()
                        .when(active, |d| {
                            d.bg(tokens.sidebar_row_selected)
                                .font_weight(FontWeight::MEDIUM)
                        })
                        .when(!active, |d| d.hover(|s| s.bg(tokens.sidebar_row_hover)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_settings_section(section, window, cx)
                        }))
                        .child(
                            Icon::new(section_icon(section))
                                .small()
                                .text_color(tokens.sidebar_muted_foreground),
                        )
                        .child(div().truncate().child(section.label())),
                );
            }
            nav = nav.child(items);
        }

        // The header: where this is (T3's breadcrumb) and the way out.
        let header = div()
            .flex_none()
            .h(px(48.))
            .flex()
            .items_center()
            .gap_2()
            .pl_5()
            .pr_2()
            .border_b_1()
            .border_color(tokens.border)
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child("Settings"),
            )
            .child(
                Icon::new(IconName::ChevronRight)
                    .small()
                    .text_color(tokens.muted_foreground),
            )
            .child(
                div()
                    .id("settings-title")
                    .test_support()
                    .flex_1()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(selected.label()),
            )
            .child(
                div()
                    .id("settings-close")
                    .cursor_pointer()
                    .p_1()
                    .rounded_md()
                    .hover(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(|this, _, window, cx| this.close_settings(window, cx)))
                    .child(Icon::new(IconName::Close).small()),
            );

        let pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(header)
            .child(
                div()
                    .id("settings-content")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_6()
                            .w_full()
                            .max_w(px(768.))
                            .mx_auto()
                            .px_6()
                            .py_6()
                            .child(content),
                    ),
            );

        let card = div()
            .id("settings")
            .test_support()
            .key_context("Settings")
            .track_focus(&self.settings_focus)
            .on_action(cx.listener(|this, _: &SettingsSectionNext, window, cx| {
                this.settings_nav_key(NavKey::Down, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &SettingsSectionPrevious, window, cx| {
                    this.settings_nav_key(NavKey::Up, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &SettingsSectionFirst, window, cx| {
                this.settings_nav_key(NavKey::Home, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SettingsSectionLast, window, cx| {
                this.settings_nav_key(NavKey::End, window, cx)
            }))
            .flex()
            .w(relative(0.92))
            .max_w(px(1280.))
            .h(relative(0.9))
            .max_h(px(960.))
            .overflow_hidden()
            .rounded_2xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.background)
            .text_color(tokens.foreground)
            .shadow_2xl()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(nav)
            .child(pane);

        backdrop(
            "settings-backdrop",
            px(40.),
            card,
            cx.listener(|this, _, window, cx| this.close_settings(window, cx)),
        )
    }

    /// General: the thread list, notifications, and which actions ask first (T3's General).
    fn settings_general(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let list_mode = self.state.list_mode();
        let list_mode_row = div()
            .flex()
            .gap_1()
            .children(SidebarListMode::ALL.into_iter().map(|option| {
                let button =
                    Button::new(SharedString::from(format!("list-mode-{}", option.wire())))
                        .small()
                        .label(option.label())
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.set_list_mode(option, cx)),
                        );
                if option == list_mode {
                    button.primary()
                } else {
                    button.outline()
                }
            }));
        div()
            .flex()
            .flex_col()
            .gap_6()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(heading("Thread list", &tokens))
                    .child(hint(
                        "Merged shows every thread in one list; the others group it by machine or by project.",
                        &tokens,
                    ))
                    .child(list_mode_row),
            )
            .child(self.render_notification_settings(cx))
            .child(self.render_confirmation_settings(cx))
            .into_any_element()
    }

    /// Appearance: the theme, a segmented choice.
    fn settings_appearance(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let theme_pref = theme::preference(cx);
        let theme_row = div()
            .flex()
            .gap_1()
            .children(ThemePreference::ALL.into_iter().map(|option| {
                let button = Button::new(SharedString::from(format!("theme-{}", option.wire())))
                    .small()
                    .label(option.label())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_theme_preference(option, window, cx)
                    }));
                if option == theme_pref {
                    button.primary()
                } else {
                    button.outline()
                }
            }));
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(heading("Theme", &tokens))
            .child(theme_row)
            .into_any_element()
    }

    /// Threads: the model new threads start with (T3's Threads → Default model).
    fn settings_threads(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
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
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(heading("Default model", &tokens))
            .child(hint(
                "New threads start with this unless the project has a last pick.",
                &tokens,
            ))
            .child(div().flex().child(default_picker))
            .child(self.render_usage_limit_settings(cx))
            .child(self.render_build_folder_settings(cx))
            .into_any_element()
    }

    /// Kiln's Threads → Build folder: worktrees of a repository share one Rust build folder
    /// (`sharedBuildFolderEnabled` on this computer's server), and a button clears it.
    fn render_build_folder_settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let enabled = self.state.shared_build_folder();
        let bytes = self.state.build_cache_bytes();
        let label = self
            .state
            .build_cache_label()
            .unwrap_or_else(|| "Clear build cache".to_owned());
        let row = div()
            .id("settings-shared-build-folder")
            .test_support()
            .flex()
            .items_start()
            .gap_4()
            .px_4()
            .py_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Shared build folder"),
                    )
                    .child(hint(
                        "Agents, terminals and scripts in a worktree build Rust into one folder per repository (CARGO_TARGET_DIR) instead of a target folder in each worktree. A target dir you already set wins.",
                        &tokens,
                    )),
            )
            .child(
                Switch::new("settings-shared-build-folder-switch")
                    .checked(enabled.unwrap_or(false))
                    .disabled(enabled.is_none())
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let command = this.state.set_shared_build_folder(*on);
                        this.backend.execute(command);
                        cx.notify();
                    })),
            );
        let clear = div()
            .flex()
            .items_center()
            .gap_4()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(tokens.border)
            .child(div().flex_1().min_w_0().child(hint(
                "Deletes the shared build folders. The next build in a worktree starts from scratch.",
                &tokens,
            )))
            .child(
                Button::new("settings-clear-build-cache")
                    .outline()
                    .small()
                    .label(label)
                    .disabled(bytes == Some(0))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.backend.execute(Command::ClearBuildCache);
                        cx.notify();
                    })),
            );
        div()
            .flex()
            .flex_col()
            .gap_2()
            .pt_4()
            .child(heading("Build folder", &tokens))
            .child(
                div()
                    .rounded_xl()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.card)
                    .child(row)
                    .child(clear),
            )
            .into_any_element()
    }

    /// T3's Threads → Usage limits: resume and snooze threads a usage limit stopped, both
    /// settings of this computer's server.
    fn render_usage_limit_settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let settings = self.state.limit_recovery_settings();
        let rows = [
            (
                LimitRecoverySetting::AutoResume,
                "settings-auto-resume-limited-threads",
                "Automatically resume threads when their usage limits reset. You can cancel auto-resume in each thread.",
                settings.map(|s| s.auto_resume),
            ),
            (
                LimitRecoverySetting::Snooze,
                "settings-snooze-limited-threads",
                "Snooze threads until their usage limits reset. Enable auto-resume to continue the agent after the reset.",
                settings.map(|s| s.snooze),
            ),
        ];
        let mut card = div()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.card);
        for (index, (setting, id, description, checked)) in rows.into_iter().enumerate() {
            card = card.child(
                div()
                    .id(id)
                    .test_support()
                    .flex()
                    .items_start()
                    .gap_4()
                    .px_4()
                    .py_3()
                    .when(index > 0, |row| {
                        row.border_t_1().border_color(tokens.border)
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(setting.label()),
                            )
                            .child(hint(description, &tokens)),
                    )
                    .child(
                        Switch::new(format!("{id}-switch"))
                            .checked(checked.unwrap_or(false))
                            .disabled(checked.is_none())
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                let command = this.state.set_limit_recovery_setting(setting, *on);
                                this.backend.execute(command);
                                cx.notify();
                            })),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_2()
            .pt_4()
            .child(heading("Usage limits", &tokens))
            .when(settings.is_none(), |d| {
                d.child(hint("Waiting for this computer's server…", &tokens))
            })
            .child(card)
            .into_any_element()
    }

    /// Environments (T3's Connections page): the machines this app connects to, adding and
    /// importing them, and the links this computer's server holds to others.
    fn settings_environments(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let mut environments = div().flex().flex_col().gap_1();
        for env in self.state.environments().to_vec() {
            environments = environments.child(self.render_environment_row(&env, cx));
        }

        let mut links = div().flex().flex_col().gap_1();
        for link in self.state.linked_environments().to_vec() {
            links = links.child(self.render_link_row(&link, cx));
        }
        if self.state.linked_environments().is_empty() {
            links = links.child(hint(
                "No linked environments. Link one so agents here can work on another machine.",
                &tokens,
            ));
        }
        // Off, nothing links: say where it is turned on.
        let off_notice = (self.state.linked_environments_enabled() == Some(false)).then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(3.5))
                .p_2()
                .rounded_md()
                .text_xs()
                .bg(tokens.warning_surface)
                .text_color(tokens.warning_foreground)
                .child("Linked environments is off on this computer. Turn it on in")
                .child(
                    div()
                        .flex()
                        .child(link_text(
                            "linked-environments-off-open-labs",
                            "Labs",
                            &tokens,
                            cx.listener(|this, _, window, cx| {
                                this.select_settings_section(SettingsSection::Labs, window, cx)
                            }),
                        ))
                        .child("."),
                )
        });
        let available = self
            .settings_link
            .is_some()
            .then(|| self.render_available(super::available::PickInto::LinkForm, cx));
        let link_form = self.settings_link.as_ref().map(|form| {
            let link_back = form.link_back;
            let back_toggle = Button::new("settings-link-back")
                .small()
                .icon(if link_back.is_some() {
                    IconName::Check
                } else {
                    IconName::Plus
                })
                .label("Link both ways")
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(form) = &mut this.settings_link {
                        form.link_back = match form.link_back {
                            Some(_) => None,
                            None => Some(LinkAccess::default()),
                        };
                    }
                    cx.notify();
                }));
            let back_toggle = if link_back.is_some() {
                back_toggle.primary()
            } else {
                back_toggle.outline()
            };
            let link_back_row = div()
                .id("settings-link-back-row")
                .test_support()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().flex().child(back_toggle))
                .when_some(link_back, |d, back| {
                    d.child(hint(
                        "Once linked, that machine links back to this one, so its agents can work here too. What its agents may do here:",
                        &tokens,
                    ))
                    .child(div().flex().flex_wrap().gap_1().children(
                        LinkAccess::ALL.into_iter().map(|access| {
                            let button = Button::new(SharedString::from(format!(
                                "link-back-access-{}",
                                access.wire()
                            )))
                            .small()
                            .label(access.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(form) = &mut this.settings_link {
                                    form.link_back = Some(access);
                                }
                                cx.notify();
                            }));
                            if access == back {
                                button.primary()
                            } else {
                                button.outline()
                            }
                        }),
                    ))
                    .when(form.access != LinkAccess::FullAccess, |d| {
                        d.child(hint(
                            "Linking back needs Full access this way: the other machine only changes its links for a Full access link.",
                            &tokens,
                        ))
                    })
                });
            let access_row = div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(LinkAccess::ALL.into_iter().map(|access| {
                    let button =
                        Button::new(SharedString::from(format!("link-access-{}", access.wire())))
                            .small()
                            .label(access.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(form) = &mut this.settings_link {
                                    form.access = access;
                                }
                                cx.notify();
                            }));
                    if access == form.access {
                        button.primary()
                    } else {
                        button.outline()
                    }
                }));
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(hint(
                    "Link another machine: paste the link code from its Sharing & access (or `kiln-server environment link-code`), and choose what its agents may do here.",
                    &tokens,
                ))
                .child(
                    div()
                        .id("settings-link-target")
                        .test_support()
                        .child(Input::new(&form.target)),
                )
                .child(
                    div()
                        .id("settings-link-code")
                        .test_support()
                        .child(Input::new(&form.code)),
                )
                .child(access_row)
                .child(link_back_row)
                .children(available)
                .when_some(form.error.clone(), |d, error| {
                    d.child(
                        div()
                            .p_2()
                            .rounded_md()
                            .text_sm()
                            .bg(tokens.error_surface)
                            .text_color(tokens.error_foreground)
                            .child(error),
                    )
                })
                .child(
                    div().flex().child(
                        Button::new("settings-link-environment")
                            .primary()
                            .small()
                            .icon(IconName::Plus)
                            .label(if form.busy { "Linking…" } else { "Link" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.submit_link_environment(cx)
                            })),
                    ),
                )
        });

        div()
            .flex()
            .flex_col()
            .gap_6()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(heading("Environments", &tokens))
                    .child(environments)
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new("settings-add-environment")
                                    .outline()
                                    .small()
                                    .icon(IconName::Plus)
                                    .label("Add environment…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.settings_open = false;
                                        this.open_add_environment(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("settings-import")
                                    .outline()
                                    .small()
                                    .icon(IconName::ArrowDown)
                                    .label("Import from T3 Code…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.settings_open = false;
                                        this.open_import_wizard(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("settings-linked-environments")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(heading("Linked environments", &tokens))
                    .children(off_notice)
                    .child(links)
                    .children(self.settings_link_notice.clone().map(|notice| {
                        div()
                            .id("settings-link-notice")
                            .test_support()
                            .p_2()
                            .rounded_md()
                            .text_sm()
                            .bg(tokens.muted)
                            .child(notice)
                    }))
                    .children(link_form),
            )
            .into_any_element()
    }

    /// Sharing & access: this computer's server on the network, pairing and paired devices.
    fn settings_access(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let network = self.render_network_section(cx).unwrap_or_else(|| {
            hint("Waiting for this computer's server…", &tokens).into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .gap_6()
            .child(network)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(heading("Access requests", &tokens))
                    .child(self.render_access_requests_section(cx)),
            )
            .into_any_element()
    }

    /// Labs: T3's Beta switches that Kiln has the feature for.
    fn settings_labs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let enabled = self.state.linked_environments_enabled();
        let description = paragraph_with_link(
            "Let agents here work on your other machines, and theirs here. Turn it on for each machine, then link them in",
            link_text(
                "labs-open-connections",
                "Connections",
                &tokens,
                cx.listener(|this, _, window, cx| {
                    this.select_settings_section(SettingsSection::Environments, window, cx)
                }),
            ),
            ". While off, nothing new starts over a link; running tasks finish.",
            &tokens,
        );
        let row = div()
            .id("labs-linked-environments")
            .test_support()
            .flex()
            .items_start()
            .gap_4()
            .px_4()
            .py_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Linked environments"),
                    )
                    .child(description)
                    .when(enabled.is_none(), |d| {
                        d.child(hint("Waiting for this computer's server…", &tokens))
                    }),
            )
            .child(
                Switch::new("labs-linked-environments-switch")
                    .checked(enabled.unwrap_or(false))
                    .disabled(enabled.is_none())
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        let command = this.state.set_linked_environments(*on);
                        this.backend.execute(command);
                        cx.notify();
                    })),
            );
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Beta"),
            )
            .child(
                div()
                    .rounded_xl()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.card)
                    .child(row),
            )
            .into_any_element()
    }

    /// One environment: its status dot, name, and (when remote) rename / reconnect / remove.
    fn render_environment_row(
        &self,
        env: &crate::model::Environment,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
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
        let (rename_id, reconnect_id, remove_id) = (env.id.clone(), env.id.clone(), env.id.clone());
        let label = env.label.clone();
        let key = env.id.as_str().to_owned();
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
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(format!(
                                "{} · {}",
                                if local { "This computer" } else { "Remote" },
                                env.connection.label()
                            )),
                    )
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
                .child(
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
                .child(
                    Button::new(SharedString::from(format!("remove-{key}")))
                        .ghost()
                        .small()
                        .danger()
                        .label("Remove")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_environment(&remove_id, cx);
                        })),
                )
            })
    }
}

/// A section's small uppercase heading.
fn heading(title: &'static str, tokens: &theme::Tokens) -> Div {
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tokens.muted_foreground)
        .child(title.to_uppercase())
}

fn hint(text: &'static str, tokens: &theme::Tokens) -> Div {
    div()
        .text_xs()
        .text_color(tokens.muted_foreground)
        .child(text)
}

/// An underlined word that does something, set in running text.
fn link_text(
    id: &'static str,
    label: &'static str,
    tokens: &theme::Tokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .test_support()
        .cursor_pointer()
        .underline()
        .text_color(tokens.foreground)
        .on_click(on_click)
        .child(label)
}

/// `before`, `link`, `after` as one wrapping paragraph: each word is laid out on its own so the
/// link sits inline, as T3's description with its `<Link>`.
fn paragraph_with_link(
    before: &'static str,
    link: impl IntoElement,
    after: &'static str,
    tokens: &theme::Tokens,
) -> Div {
    let words = |text: &'static str| text.split_whitespace().map(|w| div().child(w));
    let mut after_words = after.split_whitespace();
    // The punctuation right after the link stays with it.
    let first_after = after
        .starts_with(|c: char| !c.is_whitespace())
        .then(|| after_words.next())
        .flatten();
    div()
        .flex()
        .flex_wrap()
        .gap_x(px(3.5))
        .text_xs()
        .text_color(tokens.muted_foreground)
        .children(words(before))
        .child(
            div()
                .flex()
                .child(link)
                .children(first_after.map(|p| div().child(p))),
        )
        .children(after_words.map(|w| div().child(w)))
}

fn section_icon(section: SettingsSection) -> Glyph {
    match section {
        SettingsSection::General => Glyph::Settings2,
        SettingsSection::Appearance => Glyph::Palette,
        SettingsSection::Chat => Glyph::MessageSquareText,
        SettingsSection::Providers => Glyph::Bot,
        SettingsSection::Threads => Glyph::MessagesSquare,
        SettingsSection::ScheduledTasks => Glyph::CalendarClock,
        SettingsSection::Environments => Glyph::Server,
        SettingsSection::Access => Glyph::ShieldCheck,
        SettingsSection::Labs => Glyph::FlaskConical,
        SettingsSection::Archive => Glyph::Archive,
    }
}

impl Workspace {
    /// One link: its status dot, name, what it may do and how it answers, and Unlink.
    fn render_link_row(
        &self,
        link: &LinkedEnvironment,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let dot = match link.status {
            LinkStatus::Reachable => tokens.success,
            LinkStatus::Unreachable => tokens.warning,
            LinkStatus::Expired => tokens.error,
        };
        let id = link.environment_id.clone();
        div()
            .id(SharedString::from(format!("settings-link-{id}")))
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
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().child(link.label.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(link.detail()),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("unlink-{id}")))
                    .ghost()
                    .small()
                    .danger()
                    .label("Unlink")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.unlink_environment(&id, cx);
                    })),
            )
    }
}

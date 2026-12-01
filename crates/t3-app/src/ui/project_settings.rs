//! A project's settings, as T3's project settings page has them (the parts this server
//! supports): its name, the model and starting place new threads get, auto pull, and the
//! scripts threads can run. Every change is saved at once, as in T3.

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::{ModelSelection, ProjectChange, ProjectId, ProjectScript, ThreadEnvMode};
use crate::theme::ActiveTokens as _;

pub(super) struct ProjectSettingsDialog {
    project: ProjectId,
    name: Entity<InputState>,
    script_name: Entity<InputState>,
    script_command: Entity<InputState>,
    script_on_worktree_create: bool,
    /// The script the form is editing (else it adds one).
    editing_script: Option<String>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// An id for a script named `name` that no other script has (T3's `nextProjectScriptId`).
pub(crate) fn script_id(name: &str, taken: &[ProjectScript]) -> String {
    let mut slug: String = name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    slug = slug
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        slug = "script".into();
    }
    let exists = |id: &str| taken.iter().any(|s| s.id == id);
    if !exists(&slug) {
        return slug;
    }
    (2..)
        .map(|n| format!("{slug}-{n}"))
        .find(|id| !exists(id))
        .expect("an unused suffix exists")
}

impl Workspace {
    pub fn open_project_settings(
        &mut self,
        id: &ProjectId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.state.project(id) else {
            return;
        };
        let title = project.name.clone();
        self.palette = None;
        self.confirm = None;
        let name = cx.new(|cx| InputState::new(window, cx).default_value(title));
        let script_name = cx.new(|cx| InputState::new(window, cx).placeholder("Name (Run tests)"));
        let script_command =
            cx.new(|cx| InputState::new(window, cx).placeholder("Command (cargo test)"));
        let subscriptions = vec![
            cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_project_name(cx);
                }
            }),
            cx.subscribe_in(
                &script_command,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_script(window, cx);
                    }
                },
            ),
        ];
        self.project_settings = Some(ProjectSettingsDialog {
            project: id.clone(),
            name,
            script_name,
            script_command,
            script_on_worktree_create: false,
            editing_script: None,
            error: None,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    pub(super) fn close_project_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.project_settings = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn project_settings_error(&mut self, message: Option<String>, cx: &mut Context<Self>) {
        if let Some(dialog) = &mut self.project_settings {
            dialog.error = message;
        }
        cx.notify();
    }

    fn send_project_change(&mut self, change: ProjectChange, cx: &mut Context<Self>) {
        let Some(project) = self.project_settings.as_ref().map(|d| d.project.clone()) else {
            return;
        };
        let command = self.state.update_project(&project, change);
        self.execute(command);
        cx.notify();
    }

    fn save_project_name(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &self.project_settings else {
            return;
        };
        let text = dialog.name.read(cx).value().to_string();
        match self.state.rename_project(&dialog.project, &text) {
            Ok(command) => {
                self.execute(command);
                self.project_settings_error(None, cx);
            }
            Err(message) => self.project_settings_error(Some(message), cx),
        }
    }

    fn set_project_default_model(&mut self, model: Option<ModelSelection>, cx: &mut Context<Self>) {
        self.send_project_change(ProjectChange::DefaultModel(model), cx);
    }

    /// Adds the script in the form, or saves the edit to the one it is editing.
    fn save_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &self.project_settings else {
            return;
        };
        let name = dialog.script_name.read(cx).value().trim().to_owned();
        let command = dialog.script_command.read(cx).value().trim().to_owned();
        if name.is_empty() || command.is_empty() {
            self.project_settings_error(Some("A script needs a name and a command.".into()), cx);
            return;
        }
        let Some(project) = self.state.project(&dialog.project) else {
            return;
        };
        let mut scripts = project.settings.scripts.clone();
        match dialog
            .editing_script
            .as_ref()
            .and_then(|id| scripts.iter_mut().find(|s| &s.id == id))
        {
            Some(script) => {
                script.name = name;
                script.command = command;
                script.run_on_worktree_create = dialog.script_on_worktree_create;
            }
            None => scripts.push(ProjectScript {
                id: script_id(&name, &scripts),
                name,
                command,
                icon: "play".into(),
                run_on_worktree_create: dialog.script_on_worktree_create,
                extra: Default::default(),
            }),
        }
        self.send_project_change(ProjectChange::Scripts(scripts), cx);
        self.clear_script_form(window, cx);
    }

    fn clear_script_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.project_settings else {
            return;
        };
        dialog.editing_script = None;
        dialog.script_on_worktree_create = false;
        dialog.error = None;
        dialog
            .script_name
            .update(cx, |input, cx| input.set_value("", window, cx));
        dialog
            .script_command
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    fn edit_script(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.project_settings else {
            return;
        };
        let Some(script) = self
            .state
            .project(&dialog.project)
            .and_then(|p| p.settings.scripts.iter().find(|s| s.id == id))
            .cloned()
        else {
            return;
        };
        dialog.editing_script = Some(script.id.clone());
        dialog.script_on_worktree_create = script.run_on_worktree_create;
        dialog.script_name.update(cx, |input, cx| {
            input.set_value(script.name.clone(), window, cx)
        });
        dialog.script_command.update(cx, |input, cx| {
            input.set_value(script.command.clone(), window, cx)
        });
        cx.notify();
    }

    fn delete_script(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(dialog) = &self.project_settings else {
            return;
        };
        let Some(project) = self.state.project(&dialog.project) else {
            return;
        };
        let scripts: Vec<ProjectScript> = project
            .settings
            .scripts
            .iter()
            .filter(|s| s.id != id)
            .cloned()
            .collect();
        self.send_project_change(ProjectChange::Scripts(scripts), cx);
    }

    pub(super) fn render_project_settings(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let dialog = self.project_settings.as_ref().expect("dialog is open");
        let Some(project) = self.state.project(&dialog.project).cloned() else {
            // The project is gone (removed elsewhere): nothing to edit.
            return div().id("project-settings-gone").into_any_element();
        };
        let section = |title: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tokens.muted_foreground)
                .child(title.to_uppercase())
        };
        let hint = |text: &'static str| {
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(text)
        };

        // Default model.
        let catalog = self.state.project_catalog(&project.id).clone();
        let default_model = project.settings.default_model.clone();
        let label = default_model.as_ref().map_or_else(
            || "None (use the last pick)".to_owned(),
            |m| format!("{} · {}", catalog.provider_label(m), catalog.model_label(m)),
        );
        let groups = catalog.picker(default_model.as_ref());
        let entity = cx.entity().downgrade();
        let model_picker = Button::new("project-default-model")
            .outline()
            .small()
            .icon(IconName::Bot)
            .label(label)
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                {
                    let entity = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new("None (use the last pick)")
                            .checked(groups.iter().all(|g| g.models.iter().all(|m| !m.selected)))
                            .on_click(move |_, _, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    this.set_project_default_model(None, cx)
                                });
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
                                        this.set_project_default_model(selection, cx)
                                    });
                                }),
                        );
                    }
                }
                menu
            });

        // Where new threads start.
        let mode = project.settings.default_thread_env_mode;
        let mode_row = div().flex().gap_1().children(
            [
                ("default", "Follow the default", None),
                (
                    "local",
                    ThreadEnvMode::Local.label(),
                    Some(ThreadEnvMode::Local),
                ),
                (
                    "worktree",
                    ThreadEnvMode::Worktree.label(),
                    Some(ThreadEnvMode::Worktree),
                ),
            ]
            .into_iter()
            .map(|(key, label, value)| {
                let button = Button::new(SharedString::from(format!("project-env-{key}")))
                    .small()
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send_project_change(ProjectChange::DefaultThreadEnvMode(value), cx)
                    }));
                if mode == value {
                    button.primary()
                } else {
                    button.outline()
                }
            }),
        );

        // Scripts.
        let scripts =
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(project.settings.scripts.iter().map(|script| {
                    let (edit_id, delete_id) = (script.id.clone(), script.id.clone());
                    div()
                        .id(SharedString::from(format!("project-script-{}", script.id)))
                        .test_support()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(tokens.border)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(div().truncate().child(script.name.clone()))
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .text_color(tokens.muted_foreground)
                                        .child(format!(
                                            "{}{}",
                                            script.command,
                                            if script.run_on_worktree_create {
                                                "  ·  runs when a worktree is created"
                                            } else {
                                                ""
                                            }
                                        )),
                                ),
                        )
                        .child(
                            Button::new(SharedString::from(format!("edit-script-{}", script.id)))
                                .ghost()
                                .small()
                                .label("Edit")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.edit_script(&edit_id, window, cx)
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("delete-script-{}", script.id)))
                                .ghost()
                                .small()
                                .danger()
                                .label("Delete")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_script(&delete_id, cx)
                                })),
                        )
                }));
        let editing = dialog.editing_script.is_some();
        let script_form = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(Input::new(&dialog.script_name))
            .child(Input::new(&dialog.script_command))
            .child(
                Switch::new("script-on-worktree-create")
                    .label("Run when a worktree is created")
                    .checked(dialog.script_on_worktree_create)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if let Some(dialog) = &mut this.project_settings {
                            dialog.script_on_worktree_create = *checked;
                        }
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("save-script")
                            .primary()
                            .small()
                            .icon(IconName::Plus)
                            .label(if editing { "Save script" } else { "Add script" })
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_script(window, cx)),
                            ),
                    )
                    .when(editing, |d| {
                        d.child(
                            Button::new("cancel-script")
                                .outline()
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_script_form(window, cx)
                                })),
                        )
                    }),
            );

        let card = div()
            .id("project-settings")
            .test_support()
            .key_context("ProjectSettings")
            .flex()
            .flex_col()
            .gap_4()
            .w(px(560.))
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
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Project settings"),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(tokens.muted_foreground)
                                    .child(project.workspace_root.clone()),
                            ),
                    )
                    .child(
                        div()
                            .id("project-settings-close")
                            .cursor_pointer()
                            .p_1()
                            .rounded_md()
                            .hover(|s| s.bg(tokens.accent))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_project_settings(window, cx)
                            }))
                            .child(Icon::new(IconName::Close).small()),
                    ),
            )
            .when_some(dialog.error.clone(), |d, error| {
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
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section("Name"))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&dialog.name)))
                            .child(
                                Button::new("project-save-name")
                                    .outline()
                                    .small()
                                    .label("Rename")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_project_name(cx)
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section("Default model"))
                    .child(hint("New threads in this project start with this model."))
                    .child(div().flex().child(model_picker)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section("New threads start in"))
                    .child(hint(
                        "The project's own folder, or a fresh git worktree.",
                    ))
                    .child(mode_row),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section("Automatic pull"))
                    .child(
                        Switch::new("project-auto-pull")
                            .label("Fast-forward the default branch from its upstream when it is clean")
                            .checked(project.settings.auto_pull)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.send_project_change(ProjectChange::AutoPull(*checked), cx)
                            })),
                    ),
            )
            .child(
                div()
                    .id("project-scripts")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(section("Scripts"))
                    .child(hint("Commands this project's threads can run from the terminal."))
                    .child(scripts)
                    .child(script_form),
            );
        backdrop_card(
            "project-settings-backdrop",
            card,
            cx.listener(|this, _, window, cx| this.close_project_settings(window, cx)),
        )
        .into_any_element()
    }
}

/// A dimmed full-window backdrop with `card` near the top; clicking the backdrop closes it.
fn backdrop_card(
    id: &'static str,
    card: impl IntoElement,
    close: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(72.))
        .bg(black().opacity(0.25))
        .on_mouse_down(MouseButton::Left, close)
        .child(card)
}

#[cfg(test)]
mod tests {
    use super::script_id;
    use crate::model::ProjectScript;

    fn script(id: &str) -> ProjectScript {
        ProjectScript {
            id: id.into(),
            name: id.into(),
            command: "true".into(),
            icon: "play".into(),
            run_on_worktree_create: false,
            extra: Default::default(),
        }
    }

    #[test]
    fn script_ids_are_slugs_that_never_collide() {
        assert_eq!(script_id("Run tests", &[]), "run-tests");
        assert_eq!(script_id("  Build & Deploy!  ", &[]), "build-deploy");
        assert_eq!(script_id("日本", &[]), "日本");
        assert_eq!(script_id("???", &[]), "script");
        let taken = [script("test"), script("test-2")];
        assert_eq!(script_id("Test", &taken), "test-3");
    }
}

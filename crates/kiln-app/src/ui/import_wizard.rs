//! "Import from T3 Code": the wizard over [`crate::model::import::ImportWizard`] (IMP1).
//! Reached from Settings, the command palette, and on first run when `~/.t3/userdata` exists.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_client::import::plan::ProjectTarget;
use kiln_protocol::ids::ProjectId as WireProjectId;

use super::Workspace;
use crate::model::Command;
use crate::model::import::{ImportEvent, ImportWizard, Step, SummaryLine, client_settings};
use crate::theme::ActiveTokens as _;

pub(super) struct ImportWizardView {
    pub(super) model: ImportWizard,
    path: Entity<InputState>,
    target: Entity<InputState>,
    code: Entity<InputState>,
}

/// The data folder offered first: the live install's, when there is one.
fn default_folder() -> String {
    kiln_server::import::local::default_install()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "~/.t3/userdata".into())
}

impl Workspace {
    pub fn open_import_wizard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        let folder = default_folder();
        let path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("T3 Code data folder")
                .default_value(folder)
        });
        let target = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Pairing link, or host (192.168.1.5:3773)")
        });
        let code = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Pairing code (optional with a link)")
        });
        self.import_wizard = Some(ImportWizardView {
            model: ImportWizard::new(false),
            path,
            target,
            code,
        });
        cx.notify();
    }

    /// Opens the wizard once, on the first run of an app that finds a T3 Code install.
    pub fn offer_import_on_first_run(
        &mut self,
        marker: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if marker.exists() || kiln_server::import::local::default_install().is_none() {
            return;
        }
        if let Err(error) = std::fs::write(&marker, "") {
            tracing::warn!("recording that import was offered: {error}");
        }
        self.open_import_wizard(window, cx);
    }

    pub(super) fn close_import_wizard(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &self.import_wizard
            && view.model.step == Step::Running
        {
            self.backend
                .execute(Command::Import(crate::model::import::ImportRequest::Cancel));
        }
        self.import_wizard = None;
        cx.notify();
    }

    /// The backend's answers; the client settings an import brought are applied here.
    pub(super) fn apply_import_event(&mut self, event: ImportEvent, cx: &App) {
        let Some(view) = &mut self.import_wizard else {
            return;
        };
        let finished = match &event {
            ImportEvent::Finished(finished) => Some(finished.clone()),
            _ => None,
        };
        view.model.apply(event);
        let Some(finished) = finished else { return };
        if finished.client_settings.is_none() && finished.default_model.is_none() {
            return;
        }
        let current = self.current_preferences(cx);
        let (prefs, _) = client_settings(
            &current,
            finished.client_settings.as_ref(),
            finished.default_model.as_ref(),
        );
        self.state.set_default_model(prefs.default_model);
        self.state.set_list_mode(prefs.sidebar_mode);
        self.state.set_confirmations(prefs.confirmations);
        self.state.set_notification_settings(prefs.notifications);
        self.state.set_follow_up(prefs.follow_up);
        self.save_preferences(cx);
    }

    fn import_send(&mut self, request: Option<crate::model::import::ImportRequest>) {
        if let Some(request) = request {
            self.backend.execute(Command::Import(request));
        }
    }

    fn import_continue(&mut self, cx: &mut Context<Self>) {
        let Some(view) = &mut self.import_wizard else {
            return;
        };
        let request = match view.model.step {
            Step::Source => {
                let path = view.path.read(cx).value().to_string();
                let target = view.target.read(cx).value().to_string();
                let code = view.code.read(cx).value().to_string();
                view.model.load(&path, &target, &code)
            }
            Step::Done => {
                self.import_wizard = None;
                cx.notify();
                return;
            }
            _ => view.model.advance(),
        };
        self.import_send(request);
        cx.notify();
    }

    fn import_update(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut ImportWizard)) {
        if let Some(view) = &mut self.import_wizard {
            f(&mut view.model);
            cx.notify();
        }
    }

    fn import_pick_folder(
        &mut self,
        project: Option<WireProjectId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.first().map(|p| p.display().to_string()) else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(view) = &mut this.import_wizard else {
                    return;
                };
                match &project {
                    Some(project) => view.model.set_target(
                        project,
                        ProjectTarget::Create {
                            workspace_root: path,
                        },
                    ),
                    None => view
                        .path
                        .update(cx, |input, cx| input.set_value(path, window, cx)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_import_wizard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        // A copy: the step renderers below borrow the workspace.
        let model = &self
            .import_wizard
            .as_ref()
            .expect("the wizard is open")
            .model
            .clone();
        let step = model.step;
        let muted = |text: String| {
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(text)
        };
        let body = match step {
            Step::Source => self.render_import_source(window, cx).into_any_element(),
            Step::Loading => muted(if model.remote {
                "Pairing and reading the environment…".into()
            } else {
                "Reading a copy of the data folder…".into()
            })
            .into_any_element(),
            Step::Choose => self.render_import_choose(cx).into_any_element(),
            Step::Map => self.render_import_map(cx).into_any_element(),
            Step::Review => {
                let current = self.current_preferences(cx);
                summary(&model.summary(&current), tokens).into_any_element()
            }
            Step::Running => {
                let (done, total, title) =
                    model.progress.clone().unwrap_or((0, 0, "Starting…".into()));
                let fraction = if total == 0 {
                    0.0
                } else {
                    done as f32 / total as f32
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_sm().child(format!("{done} of {total}: {title}")))
                    .child(
                        div()
                            .h(px(6.))
                            .w_full()
                            .rounded_full()
                            .bg(tokens.muted)
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(tokens.primary)
                                    .w(relative(fraction)),
                            ),
                    )
                    .into_any_element()
            }
            Step::Done => summary(&model.result_lines(), tokens).into_any_element(),
        };
        let blocked = model.blocked();
        let continue_label = match step {
            Step::Review => "Import",
            Step::Done => "Close",
            _ => "Continue",
        };
        let card = div()
            .id("import-wizard")
            .test_support()
            .flex()
            .flex_col()
            .gap_3()
            .w(px(640.))
            .max_h(relative(0.8))
            .p_4()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Import from T3 Code"),
                    )
                    .child(muted(format!(
                        "Step {} of 7 · {}",
                        step.number(),
                        step.title()
                    ))),
            )
            .child(
                div()
                    .id("import-wizard-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .when_some(model.error.clone().or(blocked.clone()), |d, error| {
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
                    .justify_end()
                    .gap_2()
                    .when(
                        matches!(step, Step::Choose | Step::Map | Step::Review),
                        |d| {
                            d.child(
                                Button::new("import-back")
                                    .outline()
                                    .small()
                                    .label("Back")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.import_update(cx, ImportWizard::back)
                                    })),
                            )
                        },
                    )
                    .when(step != Step::Done, |d| {
                        d.child(
                            Button::new("import-cancel")
                                .outline()
                                .small()
                                .label(if step == Step::Running {
                                    "Stop"
                                } else {
                                    "Cancel"
                                })
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.close_import_wizard(cx)),
                                ),
                        )
                    })
                    .when(!matches!(step, Step::Loading | Step::Running), |d| {
                        d.child(
                            Button::new("import-continue")
                                .primary()
                                .small()
                                .label(continue_label)
                                .disabled(blocked.is_some())
                                .on_click(cx.listener(|this, _, _, cx| this.import_continue(cx))),
                        )
                    }),
            );
        div()
            .id("import-wizard-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(80.))
            .bg(black().opacity(0.25))
            .child(card)
    }

    fn render_import_source(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let view = self.import_wizard.as_ref().expect("the wizard is open");
        let remote = view.model.remote;
        let label = |text: &'static str| {
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(text)
        };
        let choice =
            |id: &'static str, text: &'static str, selected: bool, remote: bool| {
                let button = Button::new(id).small().label(text).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.import_update(cx, |m| {
                            m.remote = remote;
                            m.error = None;
                        })
                    },
                ));
                if selected {
                    button.primary()
                } else {
                    button.outline()
                }
            };
        let mut column = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child("Copies projects, threads (with their transcripts) and settings into this app. The source is only read; pairing secrets are never copied."),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(choice("import-source-local", "This computer", !remote, false))
                    .child(choice("import-source-remote", "Another machine", remote, true)),
            );
        if remote {
            column = column
                .child(label("Pairing link or host"))
                .child(Input::new(&view.target))
                .child(label("Pairing code"))
                .child(Input::new(&view.code))
                .child(label(
                    "The environment is added to this app as with Add environment; remove it in Settings afterwards if you like.",
                ));
        } else {
            let other_machine = view.model.other_machine;
            column = column
                .child(label(
                    "T3 Code data folder (its userdata, or the base folder above it)",
                ))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&view.path)))
                        .child(
                            Button::new("import-browse")
                                .outline()
                                .small()
                                .label("Browse…")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.import_pick_folder(None, window, cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .child("This folder was copied from another computer"),
                        )
                        .child(
                            Switch::new("import-other-machine")
                                .checked(other_machine)
                                .on_click(cx.listener(|this, on: &bool, _, cx| {
                                    let on = *on;
                                    this.import_update(cx, |m| m.other_machine = on)
                                })),
                        ),
                )
                .child(label(
                    "A running T3 Code is fine: its database is copied and the copy is read.",
                ));
        }
        column
    }

    fn render_import_choose(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let model = &self
            .import_wizard
            .as_ref()
            .expect("the wizard is open")
            .model;
        let Some(loaded) = &model.loaded else {
            return div();
        };
        let toggle =
            |id: SharedString, text: String, on: bool, set: fn(&mut ImportWizard, bool)| {
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().child(text))
                    .child(Switch::new(id).checked(on).on_click(cx.listener(
                        move |this, on: &bool, _, cx| {
                            let on = *on;
                            this.import_update(cx, |m| set(m, on))
                        },
                    )))
            };
        let mut column = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(format!(
                        "From {}: {} project(s).",
                        loaded.catalog.label,
                        loaded.catalog.projects.len()
                    )),
            )
            .child(toggle(
                "import-archived".into(),
                "Include archived threads".into(),
                model.include_archived,
                ImportWizard::set_include_archived,
            ))
            .child(toggle(
                "import-settings".into(),
                "Import settings".into(),
                model.import_settings,
                |m, on| m.import_settings = on,
            ));
        for project in &loaded.catalog.projects {
            let id = project.id.clone();
            let included = model.is_included(&id);
            let listed: Vec<_> = project
                .threads
                .iter()
                .filter(|t| !t.is_child && (model.include_archived || !t.archived))
                .collect();
            let archived = project
                .threads
                .iter()
                .filter(|t| t.archived && !t.is_child)
                .count();
            let picked = listed
                .iter()
                .filter(|t| model.is_thread_picked(&id, &t.id))
                .count();
            let mut rows = div().flex().flex_col().pl_6().gap_0p5();
            if included {
                for thread in listed {
                    let (project_id, thread_id) = (id.clone(), thread.id.clone());
                    let on = model.is_thread_picked(&id, &thread.id);
                    let existing = loaded.existing_threads.contains(&thread.id);
                    rows = rows.child(
                        div()
                            .id(SharedString::from(format!("import-thread-{}", thread.id)))
                            .flex()
                            .gap_2()
                            .text_sm()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let (p, t) = (project_id.clone(), thread_id.clone());
                                this.import_update(cx, move |m| m.toggle_thread(&p, &t))
                            }))
                            .child(div().w(px(14.)).child(if on { "✓" } else { "" }))
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .when(!on, |d| d.text_color(tokens.muted_foreground))
                                    .child(thread.title.clone()),
                            )
                            .when(thread.archived, |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(tokens.muted_foreground)
                                        .child("archived"),
                                )
                            })
                            .when(existing, |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(tokens.muted_foreground)
                                        .child("already here"),
                                )
                            }),
                    );
                }
            }
            column = column.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .pt_2()
                    .border_t_1()
                    .border_color(tokens.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Switch::new(SharedString::from(format!("import-project-{id}")))
                                    .checked(included)
                                    .on_click(cx.listener(move |this, _: &bool, _, cx| {
                                        let id = id.clone();
                                        this.import_update(cx, move |m| m.toggle_project(&id))
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(project.title.clone()),
                            )
                            .child(div().text_xs().text_color(tokens.muted_foreground).child(
                                format!(
                                    "{picked} of {} threads · {archived} archived",
                                    project.threads.iter().filter(|t| !t.is_child).count()
                                ),
                            )),
                    )
                    .child(
                        div()
                            .pl_6()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(project.workspace_root.clone()),
                    )
                    .child(rows),
            );
        }
        column
    }

    fn render_import_map(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let entity = cx.entity();
        let model = &self
            .import_wizard
            .as_ref()
            .expect("the wizard is open")
            .model;
        let Some(loaded) = &model.loaded else {
            return div();
        };
        let mut column = div().flex().flex_col().gap_3().child(
            div()
                .text_sm()
                .text_color(tokens.muted_foreground)
                .child("Each project needs a folder on this computer. A project here on the same repository or folder is picked for you."),
        );
        for id in model.chosen_projects() {
            let Some(project) = loaded.catalog.projects.iter().find(|p| p.id == id) else {
                continue;
            };
            let target = model
                .target(&id)
                .cloned()
                .unwrap_or(ProjectTarget::Unmapped);
            let label = match &target {
                ProjectTarget::Existing(local) => loaded
                    .local_projects
                    .iter()
                    .find(|p| &p.id == local)
                    .map_or_else(|| local.to_string(), |p| format!("Into \"{}\"", p.title)),
                ProjectTarget::Create { workspace_root } => {
                    format!("New project at {workspace_root}")
                }
                ProjectTarget::Unmapped => "Choose…".into(),
                ProjectTarget::Skip => "Skip this project".into(),
            };
            let locals = loaded.local_projects.clone();
            let source_root = project.workspace_root.clone();
            let source_exists = loaded.existing_folders.contains(&source_root);
            let (entity, menu_id) = (entity.clone(), id.clone());
            column = column.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(project.title.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .truncate()
                                    .text_color(tokens.muted_foreground)
                                    .child(source_root.clone()),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!("import-map-{id}")))
                            .outline()
                            .small()
                            .label(label)
                            .dropdown_caret(true)
                            .dropdown_menu(move |mut menu, _, _| {
                                let set = |target: ProjectTarget| {
                                    let (entity, id) = (entity.clone(), menu_id.clone());
                                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                        let (id, target) = (id.clone(), target.clone());
                                        entity.update(cx, |this, cx| {
                                            this.import_update(cx, move |m| {
                                                m.set_target(&id, target)
                                            })
                                        });
                                    }
                                };
                                for local in &locals {
                                    menu = menu.item(
                                        PopupMenuItem::new(format!("Into \"{}\"", local.title))
                                            .on_click(set(ProjectTarget::Existing(
                                                local.id.clone(),
                                            ))),
                                    );
                                }
                                if source_exists {
                                    menu = menu.item(
                                        PopupMenuItem::new(format!("New project at {source_root}"))
                                            .on_click(set(ProjectTarget::Create {
                                                workspace_root: source_root.clone(),
                                            })),
                                    );
                                }
                                let (entity_pick, id_pick) = (entity.clone(), menu_id.clone());
                                menu = menu.item(
                                    PopupMenuItem::new("New project at a folder…").on_click(
                                        move |_, window, cx| {
                                            let id = id_pick.clone();
                                            entity_pick.update(cx, |this, cx| {
                                                this.import_pick_folder(Some(id), window, cx)
                                            });
                                        },
                                    ),
                                );
                                menu.item(
                                    PopupMenuItem::new("Skip this project")
                                        .on_click(set(ProjectTarget::Skip)),
                                )
                            }),
                    ),
            );
        }
        column
    }
}

fn summary(lines: &[SummaryLine], tokens: crate::theme::Tokens) -> Div {
    let mut column = div().flex().flex_col().gap_2();
    for line in lines {
        column = column.child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(line.title.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(line.detail.clone()),
                ),
        );
    }
    column
}

/// Driving the wizard from `examples/screenshot.rs`.
impl Workspace {
    pub fn import_for_screenshot(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_import_wizard(window, cx);
        if let Some(view) = &self.import_wizard
            && !path.is_empty()
        {
            let path = path.to_owned();
            view.path
                .update(cx, |input, cx| input.set_value(path, window, cx));
        }
    }

    /// Presses "Continue".
    pub fn import_continue_for_screenshot(&mut self, cx: &mut Context<Self>) {
        self.import_continue(cx);
    }
}

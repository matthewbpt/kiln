//! "Add project": a native folder picker for this computer, and for any other environment a
//! path field that completes folders from the server (`filesystem.browse`), like T3's web
//! picker.

use chrono::Utc;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::{
    AddProject, Command, DirectoryListing, EnvironmentId, EnvironmentKind, ProjectId,
};
use crate::theme::ActiveTokens as _;

/// Folder suggestions shown under the path field.
const MAX_SUGGESTIONS: usize = 8;

pub(super) struct AddProjectDialog {
    environment_id: EnvironmentId,
    environment_label: String,
    input: Entity<InputState>,
    /// The folders the server last listed, and the text they were listed for.
    listing: Option<(String, DirectoryListing)>,
    error: Option<String>,
    /// A create is in flight: the dialog closes when the project arrives.
    busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    /// Starts "Add project" on `environment` (else the first connected one): the native folder
    /// picker on this computer, the path dialog on any other machine.
    pub fn open_add_project(
        &mut self,
        environment: Option<EnvironmentId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette = None;
        if self.picking_project_folder {
            return;
        }
        let Some(environment_id) = environment.or_else(|| self.state.add_project_target()) else {
            self.notice = Some("Connect to an environment first, then add a project.".into());
            cx.notify();
            return;
        };
        self.notice = None;
        let local = self
            .state
            .environments()
            .iter()
            .any(|e| e.id == environment_id && e.kind == EnvironmentKind::Local);
        if local {
            self.pick_project_folder(environment_id, window, cx);
        } else {
            self.open_add_project_dialog(environment_id, "", window, cx);
        }
    }

    fn pick_project_folder(
        &mut self,
        environment_id: EnvironmentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picking_project_folder = true;
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add project".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = picked.await;
            this.update_in(cx, |this, window, cx| {
                this.picking_project_folder = false;
                match outcome {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            this.submit_project_path(
                                &environment_id,
                                &path.to_string_lossy(),
                                window,
                                cx,
                            );
                        }
                    }
                    // Cancelled.
                    Ok(Ok(None)) => {}
                    // No native picker here (e.g. no desktop portal on Linux): type the path instead.
                    Ok(Err(_)) | Err(_) => {
                        this.open_add_project_dialog(environment_id, "", window, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_add_project_dialog(
        &mut self,
        environment_id: EnvironmentId,
        initial: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let environment_label = self
            .state
            .environments()
            .iter()
            .find(|e| e.id == environment_id)
            .map(|e| e.label.clone())
            .unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("~/code/my-project"));
        let initial = if initial.is_empty() { "~/" } else { initial }.to_owned();
        input.update(cx, |input, cx| input.set_value(initial.clone(), window, cx));
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.submit_add_project(window, cx),
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.request_directory_listing(&text, cx);
                }
                _ => {}
            },
        );
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.add_project = Some(AddProjectDialog {
            environment_id,
            environment_label,
            input,
            listing: None,
            error: None,
            busy: false,
            _subscriptions: vec![subscription],
        });
        self.request_directory_listing(&initial, cx);
        cx.notify();
    }

    fn request_directory_listing(&mut self, text: &str, cx: &mut Context<Self>) {
        let Some(dialog) = &self.add_project else {
            return;
        };
        let text = text.trim();
        if text.is_empty() || dialog.busy {
            return;
        }
        self.backend.execute(Command::BrowseDirectory {
            environment_id: dialog.environment_id.clone(),
            partial_path: text.to_owned(),
        });
        cx.notify();
    }

    pub(super) fn submit_add_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &self.add_project else {
            return;
        };
        if dialog.busy {
            return;
        }
        let environment_id = dialog.environment_id.clone();
        let text = dialog.input.read(cx).value().to_string();
        self.submit_project_path(&environment_id, &text, window, cx);
    }

    /// Adds the folder `path` on `environment_id` (from the picker or the dialog's field).
    pub(super) fn submit_project_path(
        &mut self,
        environment_id: &EnvironmentId,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.state.add_project(environment_id, path, Utc::now()) {
            Ok(AddProject::Existing { unarchive, command }) => {
                self.add_project = None;
                self.execute(unarchive);
                self.thread_created(command, window, cx);
            }
            Ok(AddProject::Creating(command)) => {
                self.notice = None;
                if let Some(dialog) = &mut self.add_project {
                    dialog.busy = true;
                    dialog.error = None;
                }
                self.backend.execute(command);
            }
            Err(message) => self.show_add_project_error(message),
        }
        cx.notify();
    }

    fn show_add_project_error(&mut self, message: String) {
        match &mut self.add_project {
            Some(dialog) => {
                dialog.busy = false;
                dialog.error = Some(message);
            }
            None => self.notice = Some(message),
        }
    }

    /// Closes the dialog; a create still in flight is no longer opened when it lands.
    pub(super) fn close_add_project(&mut self, cx: &mut Context<Self>) {
        self.add_project = None;
        self.state.forget_pending_project();
        cx.notify();
    }

    /// The backend refused to create the project.
    pub(super) fn finish_add_project_error(&mut self, message: String) {
        self.show_add_project_error(format!("Failed to add project: {message}"));
    }

    /// The project we asked for has arrived: show it with a fresh thread.
    pub(super) fn open_added_project(
        &mut self,
        project: &ProjectId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_project = None;
        self.new_thread_in(project, window, cx);
    }

    /// A `filesystem.browse` answer: kept when it is for what the field still says.
    pub(super) fn finish_directory_listing(
        &mut self,
        environment_id: &EnvironmentId,
        partial_path: String,
        result: Result<DirectoryListing, String>,
        cx: &App,
    ) {
        let Some(dialog) = &mut self.add_project else {
            return;
        };
        if &dialog.environment_id != environment_id
            || dialog.input.read(cx).value().trim() != partial_path
        {
            return;
        }
        match result {
            Ok(listing) => dialog.listing = Some((partial_path, listing)),
            Err(_) => dialog.listing = None,
        }
    }

    fn pick_suggestion(&mut self, full_path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &self.add_project else {
            return;
        };
        let text = format!("{}/", full_path.trim_end_matches('/'));
        // Setting the value programmatically raises no change event: ask for the folders here.
        dialog
            .input
            .update(cx, |input, cx| input.set_value(text.clone(), window, cx));
        self.request_directory_listing(&text, cx);
        cx.notify();
    }

    /// The folders suggested under the field (tests, scripted use).
    pub fn add_project_suggestions(&self) -> Vec<String> {
        self.add_project
            .as_ref()
            .and_then(|d| d.listing.as_ref())
            .map(|(_, listing)| {
                listing
                    .entries
                    .iter()
                    .map(|e| e.full_path.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn render_add_project(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let dialog = self.add_project.as_ref().expect("dialog is open");
        let suggestions: Vec<(String, String)> = dialog
            .listing
            .as_ref()
            .map(|(_, listing)| {
                listing
                    .entries
                    .iter()
                    .take(MAX_SUGGESTIONS)
                    .map(|e| (e.name.clone(), e.full_path.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let hidden = dialog
            .listing
            .as_ref()
            .map_or(0, |(_, l)| l.entries.len().saturating_sub(MAX_SUGGESTIONS));

        let card = div()
            .id("add-project")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(460.))
            .p_4()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Add project"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(format!(
                        "Enter the path of a folder on {}. It becomes a project with its own threads.",
                        dialog.environment_label
                    )),
            )
            .child(Input::new(&dialog.input))
            .when(!suggestions.is_empty(), |d| {
                d.child(
                    div()
                        .id("add-project-suggestions")
                        .flex()
                        .flex_col()
                        .rounded_md()
                        .border_1()
                        .border_color(tokens.border)
                        .p_1()
                        .children(suggestions.into_iter().enumerate().map(
                            |(ix, (name, full_path))| {
                                let target = full_path.clone();
                                div()
                                    .id(SharedString::from(format!("add-project-suggestion-{ix}")))
                                    .test_support()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px_2()
                                    .h(px(28.))
                                    .rounded_sm()
                                    .text_sm()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(tokens.accent))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.pick_suggestion(&target, window, cx)
                                    }))
                                    .child(
                                        gpui_kit::component::Icon::new(
                                            gpui_kit::component::IconName::FolderClosed,
                                        )
                                        .xsmall()
                                        .text_color(tokens.muted_foreground),
                                    )
                                    .child(div().flex_1().min_w_0().truncate().child(name))
                            },
                        ))
                        .when(hidden > 0, |d| {
                            d.child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .text_xs()
                                    .text_color(tokens.muted_foreground)
                                    .child(format!("…and {hidden} more. Keep typing to narrow it.")),
                            )
                        }),
                )
            })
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
                    .justify_end()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("add-project-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.close_add_project(cx))),
                    )
                    .child(
                        Button::new("add-project-submit")
                            .primary()
                            .small()
                            .label(if dialog.busy { "Adding…" } else { "Add project" })
                            .disabled(dialog.busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_add_project(window, cx)
                            })),
                    ),
            );

        div()
            .id("add-project-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(120.))
            .bg(black().opacity(0.25))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close_add_project(cx)),
            )
            .child(card)
    }
}

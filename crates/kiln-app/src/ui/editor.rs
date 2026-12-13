use gpui_kit::component::button::Button;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, IconName, Sizable as _};
use gpui_kit::*;

use super::{OpenEditor, Workspace};
use crate::model::{ThreadId, editor::EditorControl};

/// Width for the split button, header padding, and the back button on a tight thread pane.
pub(super) const EDITOR_HEADER_WIDTH: f32 = 236.;

impl Workspace {
    pub(super) fn open_preferred_editor(
        &mut self,
        _: &OpenEditor,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread) = self.state.selected().cloned() {
            self.open_editor_for(&thread, cx);
        }
    }

    fn open_editor_for(&mut self, thread: &ThreadId, cx: &mut Context<Self>) {
        if let Some(command) = self.state.open_editor(thread) {
            self.notice = None;
            self.backend.execute(command);
            cx.notify();
        }
    }

    pub(super) fn editor_control(
        &self,
        thread: &ThreadId,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (editors, preferred, hint) = match self.state.editor_control(thread) {
            EditorControl::Hidden => return None,
            EditorControl::Unavailable(reason) => (Vec::new(), None, Some(reason.message())),
            EditorControl::Ready {
                editors,
                preferred,
                ssh_hint,
            } => (editors, Some(preferred), ssh_hint),
        };
        let editor = preferred.and_then(|editor| editor.supported());
        let label = editor.map_or("Open in editor", |editor| editor.label);
        let name = editor.map_or_else(
            || label.to_owned(),
            |editor| format!("Open in {}", editor.label),
        );
        let tooltip = if editor.is_none() {
            hint.clone().unwrap_or_else(|| name.clone())
        } else {
            name.clone()
        };
        let id = thread.clone();
        let main = Button::new("editor-open")
            .outline()
            .small()
            .compact()
            .label(label)
            .tab_stop(true)
            .accessibility_label(name)
            .tooltip(tooltip)
            .disabled(editor.is_none())
            .on_click(cx.listener(move |this, _, _, cx| this.open_editor_for(&id, cx)));
        let entity = cx.entity().downgrade();
        let id = thread.clone();
        let menu = Button::new("editor-choose")
            .outline()
            .small()
            .compact()
            .icon(IconName::ChevronDown)
            .tab_stop(true)
            .accessibility_label("Choose editor")
            .tooltip("Choose editor")
            .on_click(|event, window, cx| {
                // Register Click for accessibility. GPUI delivers it through the same mouse
                // press as the popover. Keyboard clicks use the popover's Confirm action.
                if event.is_keyboard() {
                    window.dispatch_action(
                        Box::new(gpui_kit::base::actions::Confirm { secondary: false }),
                        cx,
                    );
                }
            })
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                for &editor in &editors {
                    let Some(definition) = editor.supported() else {
                        continue;
                    };
                    let entity = entity.clone();
                    let id = id.clone();
                    menu = menu.item(
                        PopupMenuItem::new(definition.label)
                            .checked(preferred == Some(editor))
                            .on_click(move |_, _, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    if this.state.choose_editor(&id, editor) {
                                        this.save_preferences(cx);
                                        cx.notify();
                                    }
                                });
                            }),
                    );
                }
                if let Some(hint) = &hint {
                    menu = menu.item(PopupMenuItem::new(hint.clone()).disabled(true));
                }
                menu
            });
        Some(
            div()
                .flex()
                .flex_none()
                .child(main)
                .child(menu)
                .into_any_element(),
        )
    }
}

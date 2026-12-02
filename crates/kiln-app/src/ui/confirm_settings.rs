//! Settings → Confirmations: which thread actions ask first. The names and defaults are T3's
//! (`confirmThreadUnpin`, `confirmThreadArchive`, `confirmThreadDelete`; only delete asks until
//! changed). These are device preferences, kept in the UI preferences file.

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::Confirmations;
use crate::theme::ActiveTokens as _;

/// One toggle of the section.
#[derive(Clone, Copy)]
struct Toggle {
    id: &'static str,
    title: &'static str,
    description: &'static str,
    get: fn(&Confirmations) -> bool,
    set: fn(&mut Confirmations, bool),
}

const TOGGLES: [Toggle; 3] = [
    Toggle {
        id: "unpin",
        title: "Unpin confirmation",
        description: "Ask before unpinning a thread from the pinned section.",
        get: |c| c.thread_unpin,
        set: |c, on| c.thread_unpin = on,
    },
    Toggle {
        id: "archive",
        title: "Archive confirmation",
        description: "Ask before archiving a thread.",
        get: |c| c.thread_archive,
        set: |c, on| c.thread_archive = on,
    },
    Toggle {
        id: "delete",
        title: "Delete confirmation",
        description: "Ask before deleting a thread and its chat history.",
        get: |c| c.thread_delete,
        set: |c, on| c.thread_delete = on,
    },
];

impl Workspace {
    pub(super) fn set_confirmation(&mut self, toggle: usize, on: bool, cx: &mut Context<Self>) {
        let mut confirmations = self.state.confirmations();
        (TOGGLES[toggle].set)(&mut confirmations, on);
        self.state.set_confirmations(confirmations);
        self.save_preferences(cx);
        cx.notify();
    }

    /// The *Confirmations* section of Settings.
    pub(super) fn render_confirmation_settings(
        &mut self,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let confirmations = self.state.confirmations();
        let defaults = Confirmations::default();
        div()
            .id("settings-confirmations")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.muted_foreground)
                    .child("CONFIRMATIONS"),
            )
            .children(TOGGLES.into_iter().enumerate().map(|(ix, toggle)| {
                let on = (toggle.get)(&confirmations);
                let changed = on != (toggle.get)(&defaults);
                div()
                    .id(SharedString::from(format!("confirm-setting-{}", toggle.id)))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().child(toggle.title))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(tokens.muted_foreground)
                                    .child(toggle.description),
                            ),
                    )
                    .when(changed, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("confirm-reset-{}", toggle.id)))
                                .ghost()
                                .small()
                                .label("Reset")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_confirmation(ix, (toggle.get)(&defaults), cx)
                                })),
                        )
                    })
                    .child(
                        Switch::new(SharedString::from(format!("confirm-switch-{}", toggle.id)))
                            .checked(on)
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                this.set_confirmation(ix, *checked, cx)
                            })),
                    )
            }))
    }
}

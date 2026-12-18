//! The pull request badge in a sidebar row and the chip in the thread header. Both are coloured
//! by the pull request's state as T3 colours them (open green, draft grey, closed red, merged
//! violet), and a click opens the pull request in the browser.

use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::model::{BadgeKind, PullRequestState, ThreadPullRequests};
use crate::theme::{Appearance, Tokens};

// The lucide glyphs T3 draws (`PullRequestGlyph`); the stock icon set has none of them.
pub(crate) use gpui_kit::assets::IconName as GlyphName;

/// How many pull requests a tooltip lists before it says how many more there are
/// (`LINKED_ITEMS_PREVIEW_LIMIT`).
const TOOLTIP_LIST_LIMIT: usize = 8;

/// The state's colour (`PULL_REQUEST_STATE_PRESENTATION.toneClassName`).
pub(crate) fn state_color(state: PullRequestState, tokens: &Tokens) -> Hsla {
    match state {
        PullRequestState::Open => tokens.success_foreground,
        PullRequestState::Draft => tokens.muted_foreground,
        PullRequestState::Closed => tokens.error_foreground,
        // violet-600 on light, violet-300 on dark.
        PullRequestState::Merged => match tokens.appearance {
            Appearance::Light => rgb(0x7c3aed).into(),
            Appearance::Dark => rgb(0xc4b5fd).into(),
        },
    }
}

pub(crate) fn state_glyph(state: PullRequestState) -> GlyphName {
    match state {
        PullRequestState::Open => GlyphName::GitPullRequestArrow,
        PullRequestState::Draft => GlyphName::GitPullRequestDraft,
        PullRequestState::Closed => GlyphName::GitPullRequestClosed,
        PullRequestState::Merged => GlyphName::GitMerge,
    }
}

/// The tooltip: what the badge says, then each pull request (`#7 · Add things · Open`).
pub(crate) fn tooltip_text(prs: &ThreadPullRequests) -> Option<String> {
    let mut text = prs.badge_tooltip()?;
    if prs.links.len() > 1 {
        for link in prs.links.iter().take(TOOLTIP_LIST_LIMIT) {
            text.push_str(&format!(
                "\n#{} · {} · {}",
                link.number,
                link.title.as_deref().unwrap_or("(not read yet)"),
                link.display_state().label()
            ));
        }
        if prs.links.len() > TOOLTIP_LIST_LIMIT {
            text.push_str(&format!(
                "\n…and {} more",
                prs.links.len() - TOOLTIP_LIST_LIMIT
            ));
        }
    }
    Some(text)
}

/// The badge in a sidebar row: state glyph and number (`+N` for several, the layer count for a
/// stack). `None` when the thread has no pull request.
pub(crate) fn row_badge(
    id: impl Into<SharedString>,
    prs: &ThreadPullRequests,
    tokens: &Tokens,
) -> Option<impl IntoElement> {
    let text = prs.badge_text()?;
    let (glyph, color) = match prs.badge {
        Some(badge) => (
            match badge.kind {
                BadgeKind::Stack { .. } => GlyphName::Layers,
                BadgeKind::PullRequest { .. } => state_glyph(badge.state),
            },
            state_color(badge.state, tokens),
        ),
        // A branch's pull request nobody linked has not been read: plain.
        None => (
            GlyphName::GitPullRequestArrow,
            tokens.sidebar_muted_foreground,
        ),
    };
    let tooltip = tooltip_text(prs);
    let url = prs.badge_url().map(str::to_owned);
    Some(
        div()
            .id(id.into())
            .test_support()
            .flex()
            .flex_none()
            .items_center()
            .gap_0p5()
            .text_xs()
            .text_color(color)
            .when(url.is_some(), |d| {
                d.cursor_pointer().hover(|s| s.opacity(0.7))
            })
            .on_click(move |_, _, cx| {
                // The row is clickable too; this click is about the pull request.
                cx.stop_propagation();
                if let Some(url) = &url {
                    cx.open_url(url);
                }
            })
            .when_some(tooltip, |d, text| {
                d.tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(text.clone()).build(window, cx)
                })
            })
            .child(Icon::new(glyph).xsmall())
            .child(text),
    )
}

/// The chip in the thread header: `PR #7 · Open`, coloured by state, opening the pull request.
pub(crate) fn header_chip(
    id: impl Into<SharedString>,
    prs: &ThreadPullRequests,
    tokens: &Tokens,
) -> Option<impl IntoElement> {
    let (state, label, url) = prs.chip()?;
    let url = url.map(str::to_owned);
    let watching = prs.watching_tooltip();
    let tooltip = tooltip_text(prs)
        .map(|text| match &url {
            Some(url) => format!("{text}\n{url}"),
            None => text,
        })
        .map(|text| match &watching {
            Some(watching) => format!("{text}\n{watching}"),
            None => text,
        });
    let name = prs.chip_accessible_name()?;
    Some(
        div()
            .id(id.into())
            .test_support()
            .role(gpui::Role::Button)
            .aria_label(name)
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .h(px(22.))
            .max_w(px(260.))
            .rounded_md()
            .border_1()
            .border_color(tokens.border)
            .text_color(state_color(state, tokens))
            .when(url.is_some(), |d| {
                d.cursor_pointer().hover(|s| s.bg(tokens.accent))
            })
            .on_click(move |_, _, cx| {
                if let Some(url) = &url {
                    cx.open_url(url);
                }
            })
            .when_some(tooltip, |d, text| {
                d.tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(text.clone()).build(window, cx)
                })
            })
            .child(Icon::new(state_glyph(state)).xsmall())
            .child(div().truncate().child(label))
            // The agent wakes when a watched pull request changes (T3's eye in its panel).
            .when(watching.is_some(), |d| {
                d.child(
                    Icon::new(gpui_kit::component::IconName::Eye)
                        .xsmall()
                        .text_color(tokens.muted_foreground),
                )
            }),
    )
}

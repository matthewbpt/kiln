//! The linked-issue badge in a sidebar row and the chip in the thread header (T3's
//! `ThreadStatusIndicators`/`SidebarThreadRow` badge and `IssueLinkPreview` hover card). Open
//! issues are green, completed ones violet, and ones that stopped any other way grey, as the
//! pull request states are; a click opens the issue in the browser.

use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::model::{IssueRef, IssueStatus, IssueTone, ThreadIssues};
use crate::theme::{Appearance, Tokens};

pub(crate) use gpui_kit::assets::IconName as GlyphName;

impl super::Workspace {
    /// The thread's linked issues with what their last read said.
    pub(super) fn issue_rows(&self, thread: &crate::model::ThreadShell) -> Vec<IssueRow> {
        thread
            .issues
            .links
            .iter()
            .map(|link| IssueRow {
                link: link.clone(),
                status: self.state.issue_status(link).cloned(),
            })
            .collect()
    }
}

/// How many issues a card lists before it says how many more there are.
const CARD_LIST_LIMIT: usize = 8;

/// One linked issue and what the last read of it said.
pub(crate) struct IssueRow {
    pub link: IssueRef,
    pub status: Option<IssueStatus>,
}

pub(crate) fn tone_color(tone: Option<IssueTone>, tokens: &Tokens) -> Hsla {
    match tone {
        Some(IssueTone::Open) => tokens.success_foreground,
        // The merged violet, as pull requests use it.
        Some(IssueTone::Completed) => match tokens.appearance {
            Appearance::Light => rgb(0x7c3aed).into(),
            Appearance::Dark => rgb(0xc4b5fd).into(),
        },
        Some(IssueTone::Stopped) | None => tokens.muted_foreground,
    }
}

pub(crate) fn tone_glyph(tone: Option<IssueTone>) -> GlyphName {
    match tone {
        Some(IssueTone::Completed) => GlyphName::CircleCheck,
        Some(IssueTone::Stopped) => GlyphName::CircleSlash,
        Some(IssueTone::Open) | None => GlyphName::CircleDot,
    }
}

/// `#12 · Crash on start · Open`, one line of the tooltip and the card.
fn line(row: &IssueRow) -> String {
    let title = row
        .status
        .as_ref()
        .map_or(row.link.title.as_str(), |s| s.title.as_str());
    match &row.status {
        Some(status) => format!("{} · {} · {}", row.link.display_key, title, status.state),
        None => format!("{} · {}", row.link.display_key, title),
    }
}

/// The tooltip of a row badge: the label, then each issue when there are several.
fn tooltip_text(label: &str, rows: &[IssueRow]) -> String {
    let mut text = label.to_owned();
    if rows.len() > 1 {
        for row in rows.iter().take(CARD_LIST_LIMIT) {
            text.push('\n');
            text.push_str(&line(row));
        }
        if rows.len() > CARD_LIST_LIMIT {
            text.push_str(&format!("\n…and {} more", rows.len() - CARD_LIST_LIMIT));
        }
    }
    text
}

/// The badge in a sidebar row: the issue glyph (coloured once the state is known) and the issue
/// number, or how many issues the thread links. A click opens a lone issue.
pub(crate) fn row_badge(
    id: impl Into<SharedString>,
    issues: &ThreadIssues,
    label: Option<String>,
    rows: &[IssueRow],
    aggregate: Option<&IssueStatus>,
    tokens: &Tokens,
) -> Option<impl IntoElement> {
    let text = issues.badge_text()?;
    let tone = aggregate.map(|s| s.tone);
    let color = match tone {
        Some(tone) => tone_color(Some(tone), tokens),
        None => tokens.sidebar_muted_foreground,
    };
    let tooltip = tooltip_text(&label.unwrap_or_default(), rows);
    let url = issues.badge_url().map(str::to_owned);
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
                // The row is clickable too; this click is about the issue.
                cx.stop_propagation();
                if let Some(url) = &url {
                    cx.open_url(url);
                }
            })
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx)
            })
            .child(Icon::new(tone_glyph(tone)).xsmall())
            .child(text),
    )
}

/// The hover card: scope, key and state, the title, who opened it and when. Several issues
/// are listed one to a line.
fn card(rows: &[IssueRow], tokens: &Tokens) -> Div {
    let list = div().flex().flex_col().gap_2().max_w(px(320.));
    if let [only] = rows {
        return list.child(card_entry(only, tokens));
    }
    let mut list = list;
    for row in rows.iter().take(CARD_LIST_LIMIT) {
        list = list.child(card_entry(row, tokens));
    }
    if rows.len() > CARD_LIST_LIMIT {
        list = list.child(
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(format!("…and {} more", rows.len() - CARD_LIST_LIMIT)),
        );
    }
    list
}

fn card_entry(row: &IssueRow, tokens: &Tokens) -> Div {
    let tone = row.status.as_ref().map(|s| s.tone);
    let title = row
        .status
        .as_ref()
        .map_or(row.link.title.clone(), |s| s.title.clone());
    let heading = div()
        .flex()
        .items_center()
        .gap_1p5()
        .text_xs()
        .text_color(tokens.muted_foreground)
        .child(div().truncate().child(row.link.scope.clone()))
        .child(row.link.display_key.clone())
        .children(row.status.as_ref().map(|status| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .text_color(tone_color(tone, tokens))
                .child(Icon::new(tone_glyph(tone)).xsmall())
                .child(status.state.clone())
        }));
    let who = row.status.as_ref().map(|status| {
        let author = status.author.clone().unwrap_or_else(|| "ghost".into());
        let opened = status.created_at.get(..10).unwrap_or(&status.created_at);
        let comments = match status.comment_count {
            0 => String::new(),
            1 => " · 1 comment".to_owned(),
            n => format!(" · {n} comments"),
        };
        div()
            .text_xs()
            .text_color(tokens.muted_foreground)
            .child(format!("{author} · opened {opened}{comments}"))
    });
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(heading)
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
        .children(who)
}

/// The chip in the thread header: `#12 · Open`, coloured by state, with how many more issues the
/// thread links; it opens the (first) issue and shows the card on hover.
pub(crate) fn header_chip(
    id: impl Into<SharedString>,
    rows: Vec<IssueRow>,
    tokens: &Tokens,
) -> Option<impl IntoElement> {
    let first = rows.first()?;
    let tone = first.status.as_ref().map(|s| s.tone);
    let mut label = match &first.status {
        Some(status) => format!("{} · {}", first.link.display_key, status.state),
        None => first.link.display_key.clone(),
    };
    if rows.len() > 1 {
        label.push_str(&format!(" +{}", rows.len() - 1));
    }
    let url = first.link.url.clone();
    let card_tokens = *tokens;
    Some(
        div()
            .id(id.into())
            .test_support()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .h(px(22.))
            .max_w(px(260.))
            .rounded_md()
            .border_1()
            .border_color(tokens.border)
            .text_color(tone_color(tone, tokens))
            .cursor_pointer()
            .hover(|s| s.bg(tokens.accent))
            .on_click(move |_, _, cx| cx.open_url(&url))
            .tooltip(move |window, cx| {
                let (rows, tokens) = (
                    rows.iter()
                        .map(|r| IssueRow {
                            link: r.link.clone(),
                            status: r.status.clone(),
                        })
                        .collect::<Vec<_>>(),
                    card_tokens,
                );
                gpui_kit::component::tooltip::Tooltip::element(move |_, _| card(&rows, &tokens))
                    .build(window, cx)
            })
            .child(Icon::new(tone_glyph(tone)).xsmall())
            .child(div().truncate().child(label)),
    )
}

#[cfg(test)]
mod tests {
    use super::{CARD_LIST_LIMIT, IssueRow, line, tooltip_text};
    use crate::model::ProjectId;
    use crate::model::issues::issue_id;
    use crate::model::{IssueRef, IssueStatus, IssueTone};

    fn row(key: &str, state: Option<&str>) -> IssueRow {
        IssueRow {
            link: IssueRef {
                id: issue_id("github", "github.com", "acme/app", key),
                tracker: "github".into(),
                host: "github.com".into(),
                scope: "acme/app".into(),
                key: key.into(),
                project_id: ProjectId::new("p"),
                url: format!("https://github.com/acme/app/issues/{key}"),
                display_key: format!("#{key}"),
                title: format!("Title {key}"),
            },
            status: state.map(|state| IssueStatus {
                state: state.into(),
                tone: IssueTone::Open,
                title: format!("Live title {key}"),
                author: None,
                comment_count: 0,
                created_at: "2026-12-01T10:00:00Z".into(),
                scope: "acme/app".into(),
            }),
        }
    }

    #[test]
    fn a_line_prefers_the_live_title_and_names_the_state() {
        assert_eq!(line(&row("12", Some("Open"))), "#12 · Live title 12 · Open");
        assert_eq!(line(&row("12", None)), "#12 · Title 12");
    }

    #[test]
    fn a_tooltip_lists_several_issues_and_caps_the_list() {
        assert_eq!(
            tooltip_text("Issue #12: Title 12", &[row("12", None)]),
            "Issue #12: Title 12"
        );
        let many: Vec<IssueRow> = (1..=10)
            .map(|n| row(&n.to_string(), Some("Open")))
            .collect();
        let text = tooltip_text("10 linked issues", &many);
        assert_eq!(text.lines().count(), 1 + CARD_LIST_LIMIT + 1);
        assert!(text.ends_with("…and 2 more"));
    }
}

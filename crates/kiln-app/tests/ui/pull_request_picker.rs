//! Which pull request the tab shows: the picker in its toolbar, and **Show checks and comments**
//! in the thread menu.

use kiln_app::model::{BadgeKind, PullRequestBadge, PullRequestRef};

use super::*;

const PICKER: &str = "pull-request-picker";

fn link(number: u64, title: &str, state: Option<PullRequestState>) -> PullRequestRef {
    PullRequestRef {
        number,
        host: "github.com".into(),
        repository: "pingdotgg/t3code".into(),
        url: format!("https://github.com/pingdotgg/t3code/pull/{number}"),
        title: Some(title.into()),
        state,
        watching: false,
        snapshot: None,
    }
}

/// Three links, of which T3's rule makes the middle one current.
fn three() -> ThreadPullRequests {
    linked(
        vec![
            link(480, "Add the relay", Some(PullRequestState::Merged)),
            link(482, "Fix the sidebar", Some(PullRequestState::Open)),
            link(485, "Speed up search", Some(PullRequestState::Draft)),
        ],
        1,
    )
}

fn linked(links: Vec<PullRequestRef>, current: usize) -> ThreadPullRequests {
    ThreadPullRequests {
        current: Some(current),
        badge: Some(PullRequestBadge {
            state: PullRequestState::Open,
            kind: BadgeKind::PullRequest {
                others: links.len() - 1,
            },
        }),
        links,
        branch: None,
    }
}

impl Panel {
    fn link(&self, thread: &str, pull_requests: ThreadPullRequests, cx: &mut TestAppContext) {
        let mut shell = self.shell(thread, cx);
        shell.pull_requests = pull_requests;
        self.push(Update::ThreadUpserted(shell), cx);
    }

    /// The tab open on [`three`] linked pull requests, the first read asked for.
    fn with_three(cx: &mut TestAppContext) -> Self {
        let panel = Self::closed(cx);
        panel.link("t-sidebar", three(), cx);
        panel.show(PanelView::PullRequest, cx);
        panel
    }

    fn has_picker(&self, cx: &mut TestAppContext) -> bool {
        cx.update_window(self.window.into(), |_, window, _| {
            window.try_find(PICKER).is_some()
        })
        .unwrap()
    }

    fn choose(&self, item: &str, cx: &mut TestAppContext) {
        self.click(PICKER, cx);
        self.click_item(item, cx);
    }

    fn click_item(&self, item: &str, cx: &mut TestAppContext) {
        step_in(cx, self.window, &|window, cx| {
            click_workspace_menu_item(window, item, cx)
        });
        self.settle(cx);
    }

    fn press(&self, key: &str, cx: &mut TestAppContext) {
        step_in(cx, self.window, &|window, cx| window.press(key, cx));
        self.settle(cx);
    }

    /// Opens a thread's menu at its Pull requests submenu.
    fn thread_submenu(&self, row: &'static str, cx: &mut TestAppContext) {
        step_in(cx, self.window, &|window, cx| window.right_click(row, cx));
        self.settle(cx);
        step_in(cx, self.window, &|window, cx| {
            use gpui_kit::test::TestEventExt as _;
            let submenu = window.find_by_label("Pull requests").bounds().center();
            window.pointer_move(submenu, None, cx);
        });
        self.settle(cx);
    }
}

#[gpui_kit::test]
fn the_picker_names_each_pull_request_and_starts_on_the_current_one(cx: &mut TestAppContext) {
    let panel = Panel::with_three(cx);
    assert_eq!(panel.only_read().number(), 482);
    panel.expect("#482 Fix the sidebar, choose a pull request", cx);
    panel.click(PICKER, cx);
    step_in(cx, panel.window, &|window, _| {
        assert_eq!(window.find(PICKER).role(), Some(gpui::Role::Button));
        for (name, checked) in [
            ("#480 Add the relay · Merged", false),
            ("#482 Fix the sidebar · Open", true),
            ("#485 Speed up search · Draft", false),
        ] {
            let item = window.find_by_label(name);
            assert_eq!(item.role(), Some(gpui::Role::MenuItem), "{name}");
            assert_eq!(item.checked() == Some(true), checked, "{name}");
        }
    });
}

#[gpui_kit::test]
fn choosing_another_reads_it_at_once_and_shows_its_items(cx: &mut TestAppContext) {
    let panel = Panel::with_three(cx);
    let first = panel.only_read();
    panel.detail(
        &first,
        detail("open", None, vec![check("Linux", "failure")]),
        cx,
    );
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 1"));
    panel.reads();

    panel.choose("#485 Speed up search · Draft", cx);
    let read = panel.only_read();
    assert_eq!(read.number(), 485);
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request"));
    assert!(!panel.has("Check Linux: Failed", cx));
    let mut answer = detail(
        "open",
        None,
        vec![check("macOS", "failure"), check("Lint", "failure")],
    );
    answer.facts.title = "Speed up search".into();
    panel.detail(&read, answer, cx);
    panel.expect("Check macOS: Failed", cx);
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request · 2"));
    panel.expect("#485 Speed up search, choose a pull request", cx);
    panel.expect("Open pull request #485 on GitHub", cx);
    panel.reads();
    panel.click("pull-request-refresh", cx);
    assert_eq!(panel.only_read().number(), 485);

    // The choice is this thread's, and is kept while another is looked at.
    panel.click("thread-t-relay", cx);
    panel.reads();
    panel.click("thread-t-sidebar", cx);
    assert_eq!(panel.only_read().number(), 485);

    // The header chip still names the current one and opens the browser.
    panel.click("right-panel-close", cx);
    panel.click("thread-pull-request", cx);
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/pingdotgg/t3code/pull/482")
    );
}

#[gpui_kit::test]
fn one_pull_request_has_no_picker(cx: &mut TestAppContext) {
    let panel = Panel::open(cx);
    assert!(!panel.has_picker(cx));
    panel.expect("#482 Pull request 482", cx);
    panel.link("t-sidebar", three(), cx);
    assert!(panel.has_picker(cx));
}

#[gpui_kit::test]
fn unlinking_the_chosen_one_goes_back_to_the_current_one(cx: &mut TestAppContext) {
    let panel = Panel::with_three(cx);
    panel.choose("#485 Speed up search · Draft", cx);
    panel.reads();
    // News of the thread leaves the choice alone, even when another becomes current.
    let mut news = three();
    news.current = Some(0);
    panel.link("t-sidebar", news, cx);
    assert!(panel.reads().is_empty());
    panel.expect("#485 Speed up search, choose a pull request", cx);

    let mut left = three();
    left.links.pop();
    panel.link("t-sidebar", left, cx);
    assert_eq!(panel.only_read().number(), 482);
    panel.expect("#482 Fix the sidebar, choose a pull request", cx);
    // Linked again, it isn't chosen again.
    panel.link("t-sidebar", three(), cx);
    assert!(panel.reads().is_empty());
    panel.expect("#482 Fix the sidebar, choose a pull request", cx);

    // With none left the tab goes.
    panel.choose("#480 Add the relay · Merged", cx);
    panel.link("t-sidebar", ThreadPullRequests::default(), cx);
    assert_eq!(panel.tab(cx), None);
    assert!(
        panel
            .workspace
            .read_with(cx, |ws, _| ws.state().right_panel().shows_changes())
    );
}

#[gpui_kit::test]
fn the_picker_works_from_the_keyboard(cx: &mut TestAppContext) {
    let panel = Panel::with_three(cx);
    panel.reads();
    step_in(cx, panel.window, &|window, cx| {
        for _ in 0..400 {
            if window.find(PICKER).focused() == Some(true) {
                return;
            }
            window.press("tab", cx);
            window.render_frame(cx);
        }
        panic!("Tab never reached the picker");
    });
    panel.press("enter", cx);
    for _ in 0..3 {
        panel.press("down", cx);
    }
    panel.press("enter", cx);
    assert_eq!(panel.only_read().number(), 485);
}

#[gpui_kit::test]
fn a_long_title_leaves_the_controls_beside_the_picker_in_view(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    let long = "Keep the sidebar in step with the server ".repeat(8);
    let mut prs = three();
    prs.links[1].title = Some(long.trim().into());
    panel.link("t-sidebar", prs, cx);
    panel.show(PanelView::PullRequest, cx);
    step_in(cx, panel.window, &|window, _| {
        let edge = window.find("right-panel").bounds().right();
        let open = window.find("pull-request-open").bounds();
        assert!(window.find(PICKER).bounds().right() <= open.left());
        assert!(open.right() <= edge);
        assert!(window.find("pull-request-refresh").bounds().right() <= edge);
    });
    // The menu cuts the title, never the number or the state.
    panel.click(PICKER, cx);
    let names = panel.names(cx);
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("#482 Keep the sidebar") && n.ends_with("… · Open")),
        "{names:#?}"
    );
}

#[gpui_kit::test]
fn the_same_number_in_two_repositories_is_told_apart(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    let mut prs = three();
    prs.links[2].number = 482;
    prs.links[2].repository = "acme/app".into();
    prs.links[2].url = "https://github.com/acme/app/pull/482".into();
    panel.link("t-sidebar", prs, cx);
    panel.show(PanelView::PullRequest, cx);
    panel.reads();
    panel.choose("acme/app#482 Speed up search · Draft", cx);
    assert_eq!(
        panel.only_read().target.reference.repository,
        "acme/app".to_owned()
    );
    panel.thread_submenu("thread-t-sidebar", cx);
    panel.expect("Show checks and comments for pingdotgg/t3code#482", cx);
    panel.expect("Show checks and comments for acme/app#482", cx);
}

#[gpui_kit::test]
fn the_thread_menu_opens_the_tab_at_a_pull_request(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    panel.link("t-relay", three(), cx);
    assert!(panel.reads().is_empty());
    // The panel is closed, and another thread is selected.
    panel.thread_submenu("thread-t-relay", cx);
    for number in [480, 482, 485] {
        panel.expect(&format!("Show checks and comments for #{number}"), cx);
    }
    panel.click_item("Show checks and comments for #485", cx);
    assert_eq!(panel.only_read().number(), 485);
    panel.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.state().selected(), Some(&ThreadId::new("t-relay")));
        assert!(ws.right_panel_open());
    });
    assert_eq!(panel.tab(cx).as_deref(), Some("Pull request"));
    panel.expect("#485 Speed up search, choose a pull request", cx);

    // Again on the open tab, for another one.
    panel.thread_submenu("thread-t-relay", cx);
    panel.click_item("Show checks and comments for #480", cx);
    assert_eq!(panel.only_read().number(), 480);
}

#[gpui_kit::test]
fn the_thread_menu_shows_a_pull_request_from_the_keyboard(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    panel.link("t-relay", three(), cx);
    panel.thread_submenu("thread-t-relay", cx);
    // Into the submenu, past its three Open items, to the first Show.
    for key in ["right", "down", "down", "down", "enter"] {
        panel.press(key, cx);
    }
    assert_eq!(cx.opened_url(), None);
    assert_eq!(panel.only_read().number(), 480);
}

#[gpui_kit::test]
fn a_branchs_pull_request_can_be_shown_but_not_unlinked(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    let prs = ThreadPullRequests {
        branch: Some(BranchPullRequest {
            number: 12,
            host: "github.com".into(),
            repository: "acme/app".into(),
            url: "https://github.com/acme/app/pull/12".into(),
        }),
        ..Default::default()
    };
    panel.link("t-relay", prs, cx);
    panel.thread_submenu("thread-t-relay", cx);
    let names = panel.names(cx);
    for absent in ["Unlink #12", "Watch #12 for changes"] {
        assert!(!names.iter().any(|n| n == absent), "{absent}");
    }
    panel.click_item("Show checks and comments for #12", cx);
    assert_eq!(panel.only_read().number(), 12);
    assert!(!panel.has_picker(cx));
}

#[gpui_kit::test]
fn every_one_of_many_pull_requests_can_be_shown(cx: &mut TestAppContext) {
    let panel = Panel::closed(cx);
    let links = (1..=12)
        .map(|n| link(n, "One of many", Some(PullRequestState::Open)))
        .collect();
    panel.link("t-sidebar", linked(links, 0), cx);
    panel.thread_submenu("thread-t-sidebar", cx);
    for n in 1..=12 {
        panel.expect(&format!("Show checks and comments for #{n}"), cx);
    }
    // The menu is taller than the window's half, so it scrolls instead of running off it.
    step_in(cx, panel.window, &|window, _| {
        let last = window.find_by_label("Unlink #8").bounds();
        let menu = window
            .elements()
            .iter()
            .filter(|e| e.role() == Some(gpui::Role::Menu))
            .map(|e| e.bounds())
            .next_back()
            .unwrap();
        assert!(menu.bottom() <= window.viewport_size().height);
        assert!(last.top() >= menu.bottom(), "the rest is scrolled to");
    });
}

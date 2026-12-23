//! The file viewer: the project tree in the right panel, the tab bar over the main view and the
//! viewers (rendered markdown, a read-only code editor, placeholders). What is open and expanded
//! lives in [`crate::model::files`]; files are listed and read through the thread's own server.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as FileIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, Position};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{Icon, IconName, Sizable as _, spinner::Spinner};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::diff_panel::icon_button;
use super::right_panel::TOOLBAR_HEIGHT;
use super::{CloseFileTab, FindInFile, NextFileTab, PreviousFileTab, Workspace};
use crate::model::files::{
    self as model, FileRef, IconKind, RowKind, TabId, TabInfo, TreeRow, ViewMode,
};
use crate::model::path_links::{self, FileLink};
use crate::model::{Command, FileBody};
use crate::theme::{ActiveTokens as _, Tokens, mono_font};

const TREE_ROW_HEIGHT: f32 = 26.;
const TREE_INDENT: f32 = 14.;
const TAB_BAR_HEIGHT: f32 = 36.;

/// What the main view shows for one open file once its text is in: the text for the preview and
/// the editor that shows it (made when the file is first shown as text).
pub(super) struct FileViewer {
    /// The [`FileDoc`](crate::model::FileDoc) revision `text`, `editor` and `image` hold.
    revision: u64,
    text: SharedString,
    editor: Option<Entity<EditorState>>,
    /// The picture of an image file, made once per revision so frames do not decode again.
    image: Option<Arc<Image>>,
}

impl FileViewer {
    pub(super) fn editor(&self) -> Option<&Entity<EditorState>> {
        self.editor.as_ref()
    }
}

impl Workspace {
    // ---- intents ---------------------------------------------------------------------------

    pub(super) fn run(&self, commands: Vec<Command>) {
        for command in commands {
            self.execute(Some(command));
        }
    }

    /// Opens `path` (relative to the selected thread's folder) in a tab.
    pub fn open_file(&mut self, path: &str, cx: &mut Context<Self>) {
        let commands = self.state.open_file(path);
        self.run(commands);
        cx.notify();
    }

    /// Opens or closes a folder of the tree (scripted setups, screenshots).
    pub fn toggle_file_dir_for_screenshot(&mut self, dir: &str, cx: &mut Context<Self>) {
        self.toggle_file_dir(dir, cx);
    }

    /// Brings up the `n`th tab, the chat being 0 (scripted setups, screenshots).
    pub fn activate_nth_tab_for_screenshot(&mut self, n: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.state.file_tabs().get(n).map(|t| t.id.clone()) {
            self.activate_file_tab(&tab, cx);
        }
    }

    pub(super) fn toggle_file_dir(&mut self, dir: &str, cx: &mut Context<Self>) {
        let commands = self.state.toggle_file_dir(dir);
        self.run(commands);
        cx.notify();
    }

    pub(super) fn refresh_file_tree(&mut self, cx: &mut Context<Self>) {
        let commands = self.state.refresh_file_tree();
        self.run(commands);
        cx.notify();
    }

    pub fn activate_file_tab(&mut self, tab: &TabId, cx: &mut Context<Self>) {
        let commands = self.state.activate_tab(tab);
        self.run(commands);
        cx.notify();
    }

    pub fn close_file_tab(&mut self, file: &FileRef, cx: &mut Context<Self>) {
        let commands = self.state.close_file_tab(file);
        self.run(commands);
        cx.notify();
    }

    /// Reads the file in view again.
    pub fn reload_file(&mut self, cx: &mut Context<Self>) {
        if let Some(thread) = self.state.selected().cloned() {
            let commands = self.state.files_mut().reload_active(&thread);
            self.run(commands);
            cx.notify();
        }
    }

    fn close_other_file_tabs(&mut self, keep: &FileRef, cx: &mut Context<Self>) {
        if let Some(thread) = self.state.selected().cloned() {
            self.state.files_mut().close_others(&thread, keep);
            let commands = self.state.files_mut().reload_active(&thread);
            self.run(commands);
            cx.notify();
        }
    }

    /// ⌘W: closes the file tab that is up. Does nothing on the chat.
    pub(super) fn close_file_tab_action(
        &mut self,
        _: &CloseFileTab,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(commands) = self.state.close_active_file_tab() {
            self.run(commands);
            cx.notify();
        }
    }

    pub(super) fn next_file_tab(
        &mut self,
        _: &NextFileTab,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.step_file_tab(1, cx);
    }

    pub(super) fn previous_file_tab(
        &mut self,
        _: &PreviousFileTab,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.step_file_tab(-1, cx);
    }

    fn step_file_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(thread) = self.state.selected().cloned() {
            let commands = self.state.files_mut().activate_adjacent(&thread, delta);
            self.run(commands);
            cx.notify();
        }
    }

    pub(super) fn find_in_file(
        &mut self,
        _: &FindInFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.is_drafting() || self.has_dialog_open() || self.palette.is_some() {
            return;
        }
        let Some(file) = self.state.active_file().cloned() else {
            self.open_thread_find(window, cx);
            return;
        };
        if !matches!(
            self.state
                .files()
                .doc(&file)
                .and_then(|doc| doc.body.as_ref()),
            Some(FileBody::Text { .. })
        ) {
            return;
        }
        if model::is_markdown(&file.path)
            && self
                .state
                .selected()
                .is_some_and(|thread| self.state.files().mode(thread, &file) == ViewMode::Preview)
        {
            self.set_file_mode(ViewMode::Source, cx);
            self.sync_file_viewer(window, cx);
        }
        let Some(editor) = self
            .file_viewers
            .get(&file)
            .and_then(|v| v.editor().cloned())
        else {
            return;
        };
        editor.update(cx, |editor, cx| {
            editor.focus(window, cx);
            editor.open_search(false, cx);
        });
    }

    /// Shows `file` in the right panel's tree: its folders open, scrolled to it.
    pub fn reveal_in_tree(&mut self, file: &FileRef, cx: &mut Context<Self>) {
        let commands = self.state.reveal_file(file);
        self.run(commands);
        self.tree_reveal = Some(file.path.clone());
        cx.notify();
    }

    /// Reads again the file in view and the open folders (the agent changed things).
    pub(super) fn refresh_files_after_turn(&mut self, thread: &crate::model::ThreadId) {
        let commands = self.state.refresh_files_after_turn(thread);
        self.run(commands);
    }

    pub fn set_file_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if let (Some(thread), Some(file)) = (
            self.state.selected().cloned(),
            self.state.active_file().cloned(),
        ) {
            self.state.files_mut().set_mode(&thread, &file, mode);
            cx.notify();
        }
    }

    /// A link in a rendered markdown file: another file of the workspace opens in a tab, a web
    /// link in the browser.
    fn open_markdown_link(&mut self, from: &str, href: &str, cx: &mut Context<Self>) {
        match model::resolve_link(from, href) {
            Some(path) => self.open_file(&path, cx),
            None if ["http://", "https://", "mailto:"]
                .iter()
                .any(|scheme| href.starts_with(scheme)) =>
            {
                cx.open_url(href)
            }
            None => {}
        }
    }

    /// Opens the file a path of the transcript names in a tab, scrolled to its line.
    pub(super) fn open_file_link(&mut self, link: &FileLink, cx: &mut Context<Self>) {
        self.open_file(&link.path, cx);
        let Some(line) = link.line else { return };
        let (Some(thread), Some(root)) = (
            self.state.selected().cloned(),
            self.state.selected_file_root(),
        ) else {
            return;
        };
        let file = FileRef::new(&root, link.path.clone());
        if model::image_mime(&file.path).is_some() {
            return;
        }
        // A line of a markdown file is in its text, not its rendering.
        if model::is_markdown(&file.path) {
            self.state
                .files_mut()
                .set_mode(&thread, &file, ViewMode::Source);
        }
        self.reveal_line = Some((file, line));
        cx.notify();
    }

    /// A link clicked in the transcript: a `t3-thread://` link opens its thread, a file of the
    /// thread's workspace opens in a tab (at its line), a web link in the browser. Paths outside
    /// the workspace do nothing.
    pub(super) fn open_transcript_link(
        &mut self,
        href: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(from) = self.list_thread.clone()
            && let Some(thread) = self.state.thread_link_target(&from, href)
        {
            self.select_thread(&thread, window, cx);
            cx.notify();
            return;
        }
        let link = self
            .state
            .selected_file_root()
            .and_then(|root| path_links::resolve_href(href, &root.cwd));
        match link {
            Some(link) => self.open_file_link(&link, cx),
            None if ["http://", "https://", "mailto:"]
                .iter()
                .any(|scheme| href.starts_with(scheme)) =>
            {
                cx.open_url(href)
            }
            None => {}
        }
    }

    /// Clicks a transcript link (scripted setups, screenshots).
    pub fn open_link_for_screenshot(
        &mut self,
        href: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_transcript_link(href, window, cx);
    }

    /// Opens every folded turn, tool group and tool call of the selected thread (screenshots).
    pub fn expand_tools_for_screenshot(&mut self, cx: &mut Context<Self>) {
        if let Some(thread) = self.state.selected().cloned() {
            let ids: Vec<_> = self
                .state
                .transcript(&thread)
                .items()
                .iter()
                .filter(|i| matches!(i.kind, crate::model::ItemKind::ToolCall { .. }))
                .map(|i| i.id.clone())
                .collect();
            for id in ids {
                if !self.state.is_expanded(&id) {
                    self.state.toggle_item_expanded(&id);
                }
            }
            // Folded turns and tool groups open too.
            use crate::model::timeline::TimelineRow;
            for row in self.state.timeline_rows(&thread) {
                if let TimelineRow::TurnFold {
                    key,
                    expanded: false,
                    ..
                } = row
                {
                    self.state.toggle_turn_expanded(&thread, &key);
                }
            }
            for row in self.state.timeline_rows(&thread) {
                if let TimelineRow::WorkGroup {
                    anchor,
                    expanded: false,
                    ..
                } = row
                {
                    self.state.toggle_group_expanded(&anchor);
                }
            }
            self.refresh_rows(&[]);
            self.transcript.remeasure();
            cx.notify();
        }
    }

    /// `markdown` with the file paths in its inline code made links, kept for the next frame.
    pub(super) fn linkified_markdown(
        &mut self,
        item_id: &str,
        markdown: &str,
        root: &str,
    ) -> SharedString {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (markdown, root).hash(&mut hasher);
        let key = hasher.finish();
        if let Some((hash, linked)) = self.linkified.get(item_id)
            && *hash == key
        {
            return linked.clone();
        }
        let linked = SharedString::from(path_links::linkify(markdown, root));
        // Messages of threads long closed would pile up: start over when it gets big.
        if self.linkified.len() >= 2_000 {
            self.linkified.clear();
        }
        self.linkified
            .insert(item_id.to_owned(), (key, linked.clone()));
        linked
    }

    // ---- viewers -----------------------------------------------------------------------------

    /// Brings the viewer of the file in view up to date with what was read (and makes it).
    fn sync_file_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Viewers of files that are no longer open go.
        let files = self.state.files();
        self.file_viewers
            .retain(|file, _| files.doc(file).is_some());

        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        let Some(file) = self.state.active_file().cloned() else {
            return;
        };
        let Some(doc) = self.state.files().doc(&file) else {
            return;
        };
        let revision = doc.revision;
        if let Some(FileBody::Image { bytes, mime }) = &doc.body {
            let current = self.file_viewers.get(&file).map(|v| v.revision);
            if current != Some(revision)
                || self
                    .file_viewers
                    .get(&file)
                    .is_some_and(|v| v.image.is_none())
            {
                let format = match *mime {
                    "image/jpeg" => ImageFormat::Jpeg,
                    "image/gif" => ImageFormat::Gif,
                    "image/webp" => ImageFormat::Webp,
                    "image/svg+xml" => ImageFormat::Svg,
                    "image/bmp" => ImageFormat::Bmp,
                    "image/x-icon" => ImageFormat::Ico,
                    _ => ImageFormat::Png,
                };
                let image = Arc::new(Image::from_bytes(format, bytes.to_vec()));
                self.file_viewers.insert(
                    file,
                    FileViewer {
                        revision,
                        text: SharedString::default(),
                        editor: None,
                        image: Some(image),
                    },
                );
            }
            return;
        }
        let Some(FileBody::Text { contents, .. }) = &doc.body else {
            return;
        };
        let current = self.file_viewers.get(&file).map(|v| v.revision);
        let text = if current == Some(revision) {
            None
        } else {
            Some(SharedString::from(contents.clone()))
        };
        let wants_editor = !(model::is_markdown(&file.path)
            && self.state.files().mode(&thread, &file) == ViewMode::Preview);
        let viewer = self
            .file_viewers
            .entry(file.clone())
            .or_insert_with(|| FileViewer {
                revision,
                text: SharedString::default(),
                editor: None,
                image: None,
            });
        let mut refill = false;
        if let Some(text) = text {
            viewer.text = text;
            viewer.revision = revision;
            refill = true;
        }
        if wants_editor && viewer.editor.is_none() {
            let language = model::language_of(&file.path);
            // Prose wraps; code scrolls sideways.
            let wrap = model::is_markdown(&file.path) || language.is_none();
            let editor = cx.new(|cx| {
                let mut state = EditorState::new(window, cx);
                if let Some(language) = language {
                    state = state.language(language);
                }
                state
            });
            editor.update(cx, |editor, cx| editor.set_soft_wrap(wrap, window, cx));
            viewer.editor = Some(editor);
            refill = true;
        }
        if refill && let Some(editor) = &viewer.editor {
            let text = viewer.text.clone();
            editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        }
        // A line asked for (a path clicked in the transcript), now the text is in.
        if let Some((_, line)) = self.reveal_line.take_if(|(target, _)| *target == file)
            && let Some(editor) = viewer.editor.clone()
        {
            editor.update(cx, |editor, cx| {
                editor.set_cursor_position(Position::new(line.saturating_sub(1), 0), window, cx)
            });
        }
    }

    // ---- right panel -------------------------------------------------------------------------

    /// The project tree: the selected thread's worktree (else its project's folder) on its own
    /// machine, folders listed as they are opened.
    pub(super) fn render_files_view(
        &mut self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement) {
        let Some(root) = self.state.selected_file_root() else {
            return (
                None,
                div()
                    .id("file-tree-empty")
                    .test_support()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child("Select a thread to browse its files.")
                    .into_any_element(),
            );
        };
        let machine = (self.state.environments().len() > 1)
            .then(|| {
                self.state
                    .environments()
                    .iter()
                    .find(|e| e.id == root.environment_id)
                    .map(|e| e.label.clone())
            })
            .flatten();
        let rows = self
            .state
            .files()
            .tree(&root)
            .map(|tree| tree.rows())
            .unwrap_or_default();
        if let Some(path) = self.tree_reveal.clone()
            && let Some(ix) = rows.iter().position(|r| {
                r.path == path && !matches!(r.kind, RowKind::Loading | RowKind::Empty)
            })
        {
            self.tree_scroll.scroll_to_item(ix, ScrollStrategy::Center);
            self.tree_reveal = None;
        }
        let active = self
            .state
            .active_file()
            .filter(|f| f.root == root)
            .map(|f| f.path.clone());
        let count = rows.len();
        self.tree_rows = Rc::new(rows);
        self.tree_active = active;

        let list = uniform_list(
            "file-tree",
            count,
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                let tokens = *cx.tokens();
                let rows = this.tree_rows.clone();
                let active = this.tree_active.clone();
                range
                    .filter_map(|ix| {
                        let row = rows.get(ix)?;
                        let is_active = active.as_deref() == Some(row.path.as_str())
                            && matches!(row.kind, RowKind::File);
                        Some(tree_row(row, is_active, &tokens, cx))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.tree_scroll)
        .size_full();

        let toolbar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1p5()
            .h(px(TOOLBAR_HEIGHT))
            .px_3()
            .border_b_1()
            .border_color(tokens.border)
            .text_xs()
            .text_color(tokens.muted_foreground)
            .child(Icon::new(IconName::FolderOpen).xsmall())
            .child(
                div()
                    .id("file-tree-root")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(tokens.foreground)
                    .child(root.name().to_owned()),
            )
            .when_some(machine, |d, machine| {
                d.child(div().flex_none().child(machine))
            })
            .child(
                icon_button("refresh-file-tree", IconName::RefreshCw, tokens)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_file_tree(cx))),
            );
        let body = div()
            .id("file-tree-list")
            .test_support()
            .flex_1()
            .min_h_0()
            .px_2()
            .py_1()
            .child(list)
            .into_any_element();
        (Some(toolbar), body)
    }

    // ---- main view ---------------------------------------------------------------------------

    /// The tab bar: the chat first, then a tab per open file. `None` while no file is open.
    pub(super) fn render_file_tabs(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Viewers of files that are no longer open go, whatever is on screen.
        let files = self.state.files();
        self.file_viewers
            .retain(|file, _| files.doc(file).is_some());
        let tabs = self.state.file_tabs();
        if tabs.is_empty() {
            return None;
        }
        let tokens = *cx.tokens();
        let mut bar = div()
            .id("file-tabs")
            .test_support()
            .flex()
            .flex_none()
            .items_end()
            .h(px(TAB_BAR_HEIGHT))
            .overflow_x_scroll()
            .bg(tokens.accent)
            .border_b_1()
            .border_color(tokens.border);
        for tab in tabs {
            bar = bar.child(self.file_tab(&tab, &tokens, cx));
        }
        Some(bar.into_any_element())
    }

    fn file_tab(&self, tab: &TabInfo, tokens: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let (key, icon, file) = match &tab.id {
            TabId::Chat => (
                String::new(),
                Icon::new(IconName::SquareTerminal).xsmall(),
                None,
            ),
            TabId::File(file) => (
                file.path.clone(),
                file_icon(model::icon_kind(&file.path), false, tokens).0,
                Some(file.clone()),
            ),
        };
        let id = tab.id.clone();
        let active = tab.active;
        let element = div()
            .id(match &tab.id {
                TabId::Chat => SharedString::from("chat-tab"),
                TabId::File(_) => SharedString::from(format!("file-tab-{key}")),
            })
            .test_support()
            .group("file-tab")
            .flex()
            .flex_none()
            .items_center()
            .gap_1p5()
            .h_full()
            .max_w(px(240.))
            .pl_3()
            .pr_1p5()
            .relative()
            .border_r_1()
            .border_color(tokens.border)
            .text_sm()
            .cursor_pointer()
            .when(active, |d| {
                d.bg(tokens.background)
                    .text_color(tokens.foreground)
                    // The highlight along the top edge.
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .h(px(2.))
                            .bg(tokens.primary),
                    )
            })
            .when(!active, |d| {
                d.text_color(tokens.muted_foreground)
                    .hover(|s| s.bg(tokens.sidebar_row_hover).text_color(tokens.foreground))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.activate_file_tab(&id, cx);
                this.focus.focus(window, cx);
            }))
            .child(div().flex_none().child(icon))
            .child(div().truncate().child(tab.label.clone()))
            .when_some(tab.detail.clone(), |d, detail| {
                d.child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(detail),
                )
            });
        let Some(file) = file else {
            return element.into_any_element();
        };
        let close_target = file.clone();
        let middle_target = file.clone();
        let entity = cx.entity();
        let menu_file = file.clone();
        element
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(move |this, _, _, cx| this.close_file_tab(&middle_target, cx)),
            )
            .child(
                div()
                    .id(SharedString::from(format!("close-file-tab-{key}")))
                    .test_support()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(18.))
                    .rounded_sm()
                    .text_color(tokens.muted_foreground)
                    .hover(|s| s.bg(tokens.accent).text_color(tokens.foreground))
                    .when(!active, |d| {
                        d.invisible().group_hover("file-tab", |s| s.visible())
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_file_tab(&close_target, cx)
                    }))
                    .child(Icon::new(IconName::Close).size(px(12.))),
            )
            .context_menu(move |menu, _, _| {
                let item = |label: &'static str,
                            file: FileRef,
                            run: fn(&mut Workspace, &FileRef, &mut Context<Workspace>)| {
                    let entity = entity.clone();
                    PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        let file = file.clone();
                        entity.update(cx, |this, cx| run(this, &file, cx));
                    })
                };
                menu.item(item("Close", menu_file.clone(), |this, f, cx| {
                    this.close_file_tab(f, cx)
                }))
                .item(item("Close others", menu_file.clone(), |this, f, cx| {
                    this.close_other_file_tabs(f, cx)
                }))
                .separator()
                .item(item(
                    "Reveal in file tree",
                    menu_file.clone(),
                    |this, f, cx| this.reveal_in_tree(f, cx),
                ))
                .item(item("Copy path", menu_file.clone(), |this, f, cx| {
                    let path = f.path.clone();
                    this.copy_text(&path, "Path copied", cx)
                }))
            })
            .into_any_element()
    }

    /// What the main view shows while a file tab is up (the transcript and composer give way).
    pub(super) fn render_file_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let thread = self.state.selected().cloned()?;
        let file = self.state.active_file().cloned()?;
        self.sync_file_viewer(window, cx);
        let tokens = *cx.tokens();
        let mode = self.state.files().mode(&thread, &file);
        let markdown = model::is_markdown(&file.path);

        // What the file is, copied out so the view can be built with `self` free again.
        enum Shown {
            Text { size: u64, truncated: bool },
            Binary(Option<u64>),
            Image { size: u64 },
            TooLarge(u64),
            Failed(String),
            Loading,
        }
        let shown = match self.state.files().doc(&file) {
            Some(doc) => match (&doc.body, &doc.error) {
                (
                    Some(FileBody::Text {
                        byte_length,
                        truncated,
                        ..
                    }),
                    _,
                ) => Shown::Text {
                    size: *byte_length,
                    truncated: *truncated,
                },
                (Some(FileBody::Binary { byte_length }), _) => Shown::Binary(*byte_length),
                (Some(FileBody::Image { bytes, .. }), _) => Shown::Image {
                    size: bytes.len() as u64,
                },
                (Some(FileBody::TooLarge { byte_length }), _) => Shown::TooLarge(*byte_length),
                (None, Some(error)) => Shown::Failed(error.clone()),
                (None, None) => Shown::Loading,
            },
            None => Shown::Loading,
        };
        let (body, truncated) = match shown {
            Shown::Text { size, truncated } => (
                self.render_text_body(&file, markdown && mode == ViewMode::Preview, &tokens, cx),
                truncated.then_some(size),
            ),
            Shown::Binary(size) => (
                placeholder(
                    "binary-file",
                    Icon::new(FileIcon::File).size(px(28.)),
                    "Can't show this file",
                    match size {
                        Some(size) => format!("Binary file · {}", model::format_bytes(size)),
                        None => "Binary file".to_owned(),
                    },
                    None,
                    &tokens,
                ),
                None,
            ),
            Shown::TooLarge(size) => (
                placeholder(
                    "file-too-large",
                    Icon::new(FileIcon::File).size(px(28.)),
                    "Can't show this file",
                    format!(
                        "This file is too large to preview · {}",
                        model::format_bytes(size)
                    ),
                    None,
                    &tokens,
                ),
                None,
            ),
            Shown::Image { size } => (self.render_image_body(&file, size, &tokens), None),
            Shown::Failed(error) => (
                placeholder(
                    "file-error",
                    Icon::new(IconName::TriangleAlert).size(px(28.)),
                    "Can't open this file",
                    error,
                    Some(
                        Button::new("retry-file")
                            .small()
                            .label("Try again")
                            .on_click(cx.listener(|this, _, _, cx| this.reload_file(cx)))
                            .into_any_element(),
                    ),
                    &tokens,
                ),
                None,
            ),
            Shown::Loading => (
                div()
                    .id("file-loading")
                    .test_support()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(Spinner::new().xsmall())
                    .child("Loading…")
                    .into_any_element(),
                None,
            ),
        };

        let toggle = |label: &'static str, id: &'static str, to: ViewMode| {
            let on = mode == to;
            div()
                .id(id)
                .test_support()
                .px_2()
                .h(px(22.))
                .flex()
                .items_center()
                .rounded(px(4.))
                .text_xs()
                .cursor_pointer()
                .when(on, |d| {
                    d.bg(tokens.background)
                        .shadow_xs()
                        .text_color(tokens.foreground)
                })
                .when(!on, |d| d.text_color(tokens.muted_foreground))
                .on_click(cx.listener(move |this, _, _, cx| this.set_file_mode(to, cx)))
                .child(label)
        };
        let reveal_target = file.clone();
        let path_label = file.path.replace('/', " / ");
        let bar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(px(32.))
            .px_4()
            .border_b_1()
            .border_color(tokens.border)
            .text_xs()
            .text_color(tokens.muted_foreground)
            .child(
                div()
                    .id("file-path")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(path_label),
            )
            .when(markdown, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_none()
                        .gap_0p5()
                        .p_0p5()
                        .rounded_md()
                        .bg(tokens.accent)
                        .child(toggle("Preview", "file-mode-preview", ViewMode::Preview))
                        .child(toggle("Source", "file-mode-source", ViewMode::Source)),
                )
            })
            .child(
                Button::new("reveal-file")
                    .ghost()
                    .xsmall()
                    .icon(IconName::PanelLeftOpen)
                    .tooltip("Show in file tree")
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.reveal_in_tree(&reveal_target, cx)),
                    ),
            )
            .child(
                Button::new("reload-file")
                    .ghost()
                    .xsmall()
                    .icon(IconName::RefreshCw)
                    .tooltip("Reload file")
                    .on_click(cx.listener(|this, _, _, cx| this.reload_file(cx))),
            );

        Some(
            div()
                .id("file-view")
                .test_support()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(bar)
                .when_some(truncated, |d, size| {
                    d.child(
                        div()
                            .id("file-truncated")
                            .test_support()
                            .flex_none()
                            .px_4()
                            .py_1()
                            .text_xs()
                            .bg(tokens.warning_surface)
                            .text_color(tokens.warning_foreground)
                            .child(format!(
                                "Large file: showing the first part of {}.",
                                model::format_bytes(size)
                            )),
                    )
                })
                .child(body)
                .into_any_element(),
        )
    }

    /// The picture of an image file, fitted to the space, with its type and size under it.
    fn render_image_body(&self, file: &FileRef, size: u64, tokens: &Tokens) -> AnyElement {
        let Some(image) = self.file_viewers.get(file).and_then(|v| v.image.clone()) else {
            return div().flex_1().into_any_element();
        };
        let kind = model::image_mime(&file.path)
            .and_then(|mime| mime.strip_prefix("image/"))
            .map(|kind| kind.trim_end_matches("+xml").trim_start_matches("x-"))
            .unwrap_or("image")
            .to_uppercase();
        div()
            .id("file-image")
            .test_support()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .bg(tokens.code_background)
            .child(
                div().flex_1().min_h_0().p_4().child(
                    img(ImageSource::Image(image))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                ),
            )
            .child(
                div()
                    .id("file-image-info")
                    .test_support()
                    .flex_none()
                    .px_4()
                    .py_1()
                    .border_t_1()
                    .border_color(tokens.border)
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(format!("{kind} · {}", model::format_bytes(size))),
            )
            .into_any_element()
    }

    /// The text of the file in view: its markdown rendered, or the read-only code editor.
    fn render_text_body(
        &mut self,
        file: &FileRef,
        preview: bool,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(viewer) = self.file_viewers.get(file) else {
            return div().flex_1().into_any_element();
        };
        if preview {
            let from = file.path.clone();
            let entity = cx.entity().downgrade();
            return div()
                .id("markdown-preview")
                .test_support()
                .flex()
                .flex_1()
                .min_h_0()
                .justify_center()
                .child(
                    div().w_full().max_w(px(820.)).h_full().px_6().py_4().child(
                        TextView::markdown(
                            SharedString::from(format!("preview-{}-{}", file.root.cwd, file.path)),
                            viewer.text.clone(),
                        )
                        .selectable(true)
                        .scrollable(true)
                        .on_link_click(move |href, _, _, cx| {
                            let (from, href) = (from.clone(), href.to_string());
                            entity
                                .update(cx, |this, cx| this.open_markdown_link(&from, &href, cx))
                                .ok();
                        })
                        .size_full(),
                    ),
                )
                .into_any_element();
        }
        let Some(editor) = viewer.editor.clone() else {
            return div().flex_1().into_any_element();
        };
        div()
            .id("file-editor")
            .test_support()
            .flex_1()
            .min_h_0()
            .bg(tokens.code_background)
            .child(
                Editor::new(&editor)
                    .readonly(true)
                    .appearance(false)
                    .bordered(false)
                    .font_family(mono_font())
                    .text_size(px(13.))
                    .size_full(),
            )
            .into_any_element()
    }
}

/// One row of the tree.
fn tree_row(
    row: &TreeRow,
    active: bool,
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let indent = px(6. + row.depth as f32 * TREE_INDENT);
    let base = |id: String| {
        div()
            .id(SharedString::from(id))
            .test_support()
            .flex()
            .items_center()
            .gap_1()
            .h(px(TREE_ROW_HEIGHT))
            .pl(indent)
            .pr_2()
            .rounded_md()
            .text_sm()
    };
    let path = row.path.clone();
    match &row.kind {
        RowKind::Directory { expanded } => {
            let (icon, color) = file_icon(IconKind::Folder, *expanded, tokens);
            base(format!("tree-row-{path}"))
                .cursor_pointer()
                .text_color(tokens.foreground)
                .hover(|s| s.bg(tokens.accent))
                .when(row.ignored, |d| d.opacity(0.5))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_file_dir(&path, cx);
                    this.focus.focus(window, cx);
                }))
                .child(
                    Icon::new(if *expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(px(12.))
                    .text_color(tokens.muted_foreground),
                )
                .child(div().flex_none().text_color(color).child(icon))
                .child(div().truncate().child(row.name.clone()))
                .context_menu(add_to_chat_menu(cx.entity(), row.path.clone()))
                .into_any_element()
        }
        RowKind::File => {
            let (icon, color) = file_icon(model::icon_kind(&row.path), false, tokens);
            base(format!("tree-row-{path}"))
                .cursor_pointer()
                .when(active, |d| {
                    d.bg(tokens.border)
                        .shadow_xs()
                        .text_color(tokens.foreground)
                })
                .when(!active, |d| {
                    d.text_color(tokens.foreground.opacity(0.9))
                        .hover(|s| s.bg(tokens.accent))
                })
                .when(row.ignored, |d| d.opacity(0.5))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_file(&path, cx);
                    this.focus.focus(window, cx);
                }))
                // The chevron's width, so names line up with their folder's.
                .child(div().flex_none().w(px(12.)))
                .child(div().flex_none().text_color(color).child(icon))
                .child(div().truncate().child(row.name.clone()))
                .context_menu(add_to_chat_menu(cx.entity(), row.path.clone()))
                .into_any_element()
        }
        RowKind::Loading => base(format!("tree-loading-{path}"))
            .text_xs()
            .text_color(tokens.muted_foreground)
            .child(Spinner::new().xsmall().color(tokens.muted_foreground))
            .child("Loading…")
            .into_any_element(),
        RowKind::Empty => base(format!("tree-empty-{path}"))
            .text_xs()
            .text_color(tokens.muted_foreground)
            .child("Empty")
            .into_any_element(),
        RowKind::Failed(message) => base(format!("tree-failed-{path}"))
            .text_xs()
            .h_auto()
            .min_h(px(TREE_ROW_HEIGHT))
            .text_color(tokens.error_foreground)
            .child(message.clone())
            .into_any_element(),
    }
}

/// A tree row's context menu: "Add to chat" appends a mention of the row's path to the composer.
fn add_to_chat_menu(
    entity: Entity<Workspace>,
    path: String,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let entity = entity.clone();
        let path = path.clone();
        menu.item(
            PopupMenuItem::new("Add to chat").on_click(move |_, window, cx| {
                let path = path.clone();
                entity.update(cx, |this, cx| this.add_path_to_chat(&path, window, cx));
            }),
        )
    }
}

/// The icon and its color for a kind of file or folder.
pub(super) fn file_icon(kind: IconKind, open: bool, tokens: &Tokens) -> (Icon, Hsla) {
    let muted = tokens.muted_foreground;
    let (icon, color): (Icon, Hsla) = match kind {
        IconKind::Folder => (
            Icon::new(if open {
                IconName::FolderOpen
            } else {
                IconName::Folder
            }),
            tokens.info,
        ),
        IconKind::Markdown => (Icon::new(IconName::FileText), tokens.info),
        IconKind::Image => (Icon::new(FileIcon::FileImage), tokens.success),
        IconKind::Config => (Icon::new(FileIcon::FileCog), tokens.warning_foreground),
        IconKind::Shell => (Icon::new(FileIcon::FileTerminal), tokens.success_foreground),
        IconKind::Code => (Icon::new(FileIcon::FileCode), tokens.primary),
        IconKind::Text => (Icon::new(FileIcon::FileText), muted),
        IconKind::Other => (Icon::new(IconName::File), muted),
    };
    (icon.xsmall(), color)
}

/// A message in the middle of the file view (not text, can't be read, …).
fn placeholder(
    id: &'static str,
    icon: Icon,
    title: &'static str,
    detail: String,
    action: Option<AnyElement>,
    tokens: &Tokens,
) -> AnyElement {
    div()
        .id(id)
        .test_support()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap_2()
        .px_8()
        .text_center()
        .text_color(tokens.muted_foreground)
        .child(icon)
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(tokens.foreground)
                .child(title),
        )
        .child(div().text_xs().child(detail))
        .children(action)
        .into_any_element()
}

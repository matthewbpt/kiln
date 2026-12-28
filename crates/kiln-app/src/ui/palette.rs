//! Command palette: fuzzy search over actions, threads and projects.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::backdrop::backdrop;
use super::workspaces::SwitchWorkspace;
use super::{
    NewThread, PaletteNext, PalettePrevious, ToggleDiff, ToggleFiles, ToggleSettled,
    ToggleTerminal, Workspace,
};
use crate::model::palette::{
    PaletteAction, PaletteGroup, PaletteItem, PaletteTarget, Ranked, search,
};
use crate::model::{Command, DraftTarget, EntryKind, FileEntry, WorkspaceRoot};
use crate::theme::ActiveTokens as _;

static NEXT_FILE_SEARCH: AtomicU64 = AtomicU64::new(1);

const FILE_SEARCH_DELAY: Duration = Duration::from_millis(90);
const VISIBLE_ROWS: f32 = 9.;
const ROW_HEIGHT: f32 = 34.;

/// What the palette lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PaletteMode {
    /// Actions, threads and projects.
    Commands,
    /// The project chooser behind "New thread".
    NewThread,
    Files,
}

pub(super) struct PaletteState {
    mode: PaletteMode,
    input: Entity<InputState>,
    selected: usize,
    scroll: ScrollHandle,
    _subscription: Subscription,
    files: Option<FileSearch>,
}

struct FileSearch {
    root: WorkspaceRoot,
    request_id: u64,
    result: Option<Result<Vec<FileEntry>, String>>,
    _debounce: Option<Task<()>>,
}

/// `⌘N` on macOS, `Ctrl+N` elsewhere; a key written `⌥N` adds Option/Alt (`⌥⌘N`, `Ctrl+Alt+N`) and `⇧N` Shift
/// (`⇧⌘N`, `Ctrl+Shift+N`).
pub(crate) fn shortcut_label(key: &str) -> String {
    let (mut shift, mut alt, mut key) = (false, false, key);
    while let Some(rest) = key.strip_prefix('⌥').or_else(|| key.strip_prefix('⇧')) {
        if key.starts_with('⌥') {
            alt = true;
        } else {
            shift = true;
        }
        key = rest;
    }
    if cfg!(target_os = "macos") {
        format!(
            "{}{}⌘{key}",
            if alt { "⌥" } else { "" },
            if shift { "⇧" } else { "" }
        )
    } else {
        format!(
            "Ctrl+{}{}{key}",
            if alt { "Alt+" } else { "" },
            if shift { "Shift+" } else { "" }
        )
    }
}

/// `You: …snippet` with the searched words in bold, as T3's message rows show a match.
fn snippet_line(
    row: &crate::model::search::MessageRow,
    tokens: &crate::theme::Tokens,
) -> StyledText {
    let who = if row.from_user { "You: " } else { "Agent: " };
    let text = format!("{who}{}", row.snippet);
    let offset = who.len();
    let style = HighlightStyle {
        color: Some(tokens.foreground),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let who_style = HighlightStyle {
        color: Some(if row.from_user {
            tokens.info
        } else {
            tokens.success
        }),
        ..Default::default()
    };
    let mut highlights = vec![(0..offset - 1, who_style)];
    highlights.extend(
        kiln_search::find_search_token_ranges(&row.snippet, &row.query)
            .into_iter()
            .map(|range| {
                let bytes = range.to_bytes(&row.snippet);
                (bytes.start + offset..bytes.end + offset, style)
            }),
    );
    StyledText::new(text).with_highlights(highlights)
}

/// Char indices → merged byte ranges of `text`.
fn byte_ranges(text: &str, chars: &[usize]) -> Vec<Range<usize>> {
    let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let mut out: Vec<Range<usize>> = Vec::new();
    for &c in chars {
        let Some(&start) = offsets.get(c) else {
            continue;
        };
        let end = offsets.get(c + 1).copied().unwrap_or(text.len());
        match out.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => out.push(start..end),
        }
    }
    out
}

impl Workspace {
    pub fn palette_open(&self) -> bool {
        self.palette.is_some()
    }

    pub(super) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette_in(PaletteMode::Commands, window, cx);
    }

    /// The project chooser behind "New thread".
    pub(super) fn open_new_thread_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette_in(PaletteMode::NewThread, window, cx);
    }

    pub(super) fn open_file_palette(
        &mut self,
        _: &super::OpenFilePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_dialog_open() || self.state.is_drafting() {
            return;
        }
        if let Some(palette) = self
            .palette
            .as_ref()
            .filter(|p| p.mode == PaletteMode::Files)
        {
            palette.input.read(cx).focus_handle(cx).focus(window, cx);
            self.refresh_file_palette(cx);
        } else if self.state.selected_file_root().is_some() {
            self.open_palette_in(PaletteMode::Files, window, cx);
        }
    }

    fn open_palette_in(&mut self, mode: PaletteMode, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = match mode {
            PaletteMode::Commands => "Search threads, projects and commands…",
            PaletteMode::NewThread => "Search projects…",
            PaletteMode::Files => "Search files…",
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if let Some(palette) = &mut this.palette {
                        palette.selected = 0;
                    }
                    this.search_messages_for_palette(cx);
                    this.search_palette_files(false, cx);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.run_selected_palette_item(window, cx),
                _ => {}
            },
        );
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.palette = Some(PaletteState {
            mode,
            input,
            selected: 0,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
            files: None,
        });
        self.search_palette_files(true, cx);
        cx.notify();
    }

    /// Opens the palette with `query` typed in (scripted setups, screenshots).
    pub fn show_palette(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette(window, cx);
        if let Some(palette) = &self.palette {
            palette.input.update(cx, |input, cx| {
                input.set_value(query.to_owned(), window, cx)
            });
        }
        // Setting the value from code is not a keystroke, so ask for the messages here.
        self.search_messages_for_palette(cx);
    }

    /// Runs the palette's highlighted row once its answers are in (scripted screenshots).
    pub fn run_palette_selection_for_screenshot(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (items, ranked) = self.palette_results(cx);
        // The first message row, if any, else the first row.
        let message = ranked
            .iter()
            .position(|r| items[r.index].group == PaletteGroup::Message);
        if let (Some(palette), Some(ix)) = (&mut self.palette, message) {
            palette.selected = ix;
        }
        self.run_selected_palette_item(window, cx);
    }

    pub(super) fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.take().is_some() {
            // Hand focus back so shortcuts keep working.
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn toggle_palette(
        &mut self,
        _: &super::ToggleCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette.is_some() {
            self.close_palette(window, cx);
        } else {
            self.open_palette(window, cx);
        }
    }

    /// Asks every environment which threads' messages match what the palette holds.
    fn search_messages_for_palette(&mut self, cx: &App) {
        let Some(palette) = &self.palette else {
            return;
        };
        if palette.mode != PaletteMode::Commands {
            return;
        }
        let query = palette.input.read(cx).value().to_string();
        let command = self.state.start_thread_search(&query);
        self.execute(command);
    }

    pub(super) fn refresh_file_palette(&mut self, cx: &mut Context<Self>) {
        if let Some(palette) = self
            .palette
            .as_ref()
            .filter(|p| p.mode == PaletteMode::Files)
            && palette.files.as_ref().map(|search| &search.root)
                != self.state.selected_file_root().as_ref()
        {
            self.search_palette_files(true, cx);
        }
    }

    fn search_palette_files(&mut self, immediate: bool, cx: &mut Context<Self>) {
        let Some(palette) = self
            .palette
            .as_mut()
            .filter(|p| p.mode == PaletteMode::Files)
        else {
            return;
        };
        let Some(root) = self.state.selected_file_root() else {
            palette.files = None;
            return;
        };
        palette.selected = 0;
        let query = palette.input.read(cx).value().trim().to_owned();
        let request_id = NEXT_FILE_SEARCH.fetch_add(1, Ordering::Relaxed);
        let command = Command::SearchPaletteFiles {
            request_id,
            root: root.clone(),
            query,
        };
        let debounce = if immediate {
            self.backend.execute(command);
            None
        } else {
            Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(FILE_SEARCH_DELAY).await;
                this.update(cx, |this, _| this.backend.execute(command))
                    .ok();
            }))
        };
        palette.files = Some(FileSearch {
            root,
            request_id,
            result: None,
            _debounce: debounce,
        });
    }

    pub(super) fn apply_palette_files(
        &mut self,
        request_id: u64,
        result: Result<Vec<FileEntry>, String>,
    ) {
        if let Some(search) = self.palette.as_mut().and_then(|p| p.files.as_mut())
            && search.request_id == request_id
        {
            search.result = Some(result);
        }
    }

    /// The items and their ranking for the palette's current query.
    fn palette_results(&self, cx: &App) -> (Vec<PaletteItem>, Vec<Ranked>) {
        let query = self
            .palette
            .as_ref()
            .map(|p| p.input.read(cx).value().to_string())
            .unwrap_or_default();
        let items = match self.palette.as_ref().map(|p| p.mode) {
            Some(PaletteMode::Files) => {
                let root = self.state.selected_file_root();
                let items: Vec<_> = self
                    .palette
                    .as_ref()
                    .and_then(|p| p.files.as_ref())
                    .filter(|files| Some(&files.root) == root.as_ref())
                    .and_then(|files| {
                        Some((files.request_id, files.result.as_ref()?.as_ref().ok()?))
                    })
                    .into_iter()
                    .flat_map(|(request_id, entries)| {
                        entries.iter().map(move |entry| (request_id, entry))
                    })
                    .filter(|(_, entry)| entry.kind == EntryKind::File)
                    .map(|(request_id, entry)| {
                        let (parent, name) =
                            entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
                        PaletteItem {
                            group: PaletteGroup::File,
                            title: name.to_owned(),
                            subtitle: parent.to_owned(),
                            hint: String::new(),
                            target: PaletteTarget::File {
                                path: entry.path.clone(),
                                request_id,
                            },
                        }
                    })
                    .collect();
                let ranked = (0..items.len())
                    .map(|index| Ranked {
                        index,
                        score: 0,
                        title_matches: Vec::new(),
                    })
                    .collect();
                return (items, ranked);
            }
            Some(PaletteMode::NewThread) => self.state.new_thread_palette_items(&shortcut_label),
            _ => self.state.palette_items(&shortcut_label),
        };
        let mut items = items;
        let mut ranked = search(&items, &query);
        // Threads whose messages match come after everything the titles matched.
        if self.palette.as_ref().map(|p| p.mode) != Some(PaletteMode::NewThread)
            && !query.trim().is_empty()
        {
            for row in self.state.message_rows(&query, chrono::Utc::now()) {
                ranked.push(Ranked {
                    index: items.len(),
                    score: 0,
                    title_matches: Vec::new(),
                });
                items.push(PaletteItem {
                    group: PaletteGroup::Message,
                    title: row.title.clone(),
                    subtitle: row.subtitle.clone(),
                    hint: String::new(),
                    target: PaletteTarget::Message(Box::new(row)),
                });
            }
        }
        (items, ranked)
    }

    /// Items matching the palette's query, best first (tests, scripted use).
    pub fn palette_titles(&self, cx: &App) -> Vec<String> {
        let (items, ranked) = self.palette_results(cx);
        ranked
            .iter()
            .map(|r| items[r.index].title.clone())
            .collect()
    }

    pub(super) fn palette_next(&mut self, _: &PaletteNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_palette_selection(1, cx);
    }

    pub(super) fn palette_previous(
        &mut self,
        _: &PalettePrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_palette_selection(-1, cx);
    }

    fn move_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.state.draft_worktrees_open() {
            self.move_worktree_selection(delta, cx);
            return;
        }
        // The base-branch picker shares the palette's up / down keys.
        if self.branch_picker.is_some() {
            self.move_branch_selection(delta, cx);
            return;
        }
        let (_, ranked) = self.palette_results(cx);
        let Some(palette) = &mut self.palette else {
            return;
        };
        if ranked.is_empty() {
            return;
        }
        let last = ranked.len() - 1;
        palette.selected = (palette.selected as isize + delta).clamp(0, last as isize) as usize;
        palette.scroll.scroll_to_item(palette.selected);
        cx.notify();
    }

    /// ⌘1…⌘9 in the project chooser pick the numbered project.
    fn palette_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let in_chooser = self
            .palette
            .as_ref()
            .is_some_and(|p| p.mode == PaletteMode::NewThread);
        let keystroke = &event.keystroke;
        if !in_chooser || !keystroke.modifiers.secondary(cx) || keystroke.modifiers.alt {
            return;
        }
        let Some(number) = keystroke
            .key
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=9).contains(n))
        else {
            return;
        };
        let choices = self.state.new_thread_choices();
        let items = self.state.new_thread_palette_items(&shortcut_label);
        let picked = choices
            .iter()
            .zip(items)
            .find(|(choice, _)| choice.number == Some(number));
        if let Some((_, item)) = picked {
            cx.stop_propagation();
            self.run_palette_target(item.target, window, cx);
        }
    }

    pub(super) fn run_selected_palette_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (items, ranked) = self.palette_results(cx);
        let Some(selected) = self.palette.as_ref().map(|p| p.selected) else {
            return;
        };
        if let Some(ranked) = ranked.get(selected) {
            let target = items[ranked.index].target.clone();
            self.run_palette_target(target, window, cx);
        }
    }

    pub(super) fn run_palette_target(
        &mut self,
        target: PaletteTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let PaletteTarget::File { request_id, .. } = &target
            && !self
                .palette
                .as_ref()
                .and_then(|p| p.files.as_ref())
                .is_some_and(|files| {
                    files.request_id == *request_id
                        && self.state.selected_file_root().as_ref() == Some(&files.root)
                })
        {
            return;
        }
        self.close_palette(window, cx);
        match target {
            PaletteTarget::File { path, .. } => self.open_file(&path, cx),
            PaletteTarget::Workspace(id) => self.switch_workspace(id.as_deref(), cx),
            PaletteTarget::Thread(id) => self.select_thread(&id, window, cx),
            PaletteTarget::Message(row) => {
                self.state.open_message_hit(&row);
                self.selection_changed(window, cx);
            }
            PaletteTarget::NewThreadIn(project) => self.new_thread_in(&project, window, cx),
            PaletteTarget::NewThreadWithoutProject(environment) => {
                self.start_draft_for(DraftTarget::NoProject(environment), window, cx)
            }
            PaletteTarget::AddProjectIn(environment) => {
                self.open_add_project(Some(environment), window, cx)
            }
            PaletteTarget::Action(action) => match action {
                PaletteAction::NewThread => self.new_thread(&NewThread, window, cx),
                PaletteAction::ToggleTerminal => self.toggle_terminal(&ToggleTerminal, window, cx),
                PaletteAction::ToggleConversation => {
                    let terminal = self
                        .state
                        .selected()
                        .is_some_and(|id| self.state.shows_terminal(id));
                    self.show_conversation(terminal, window, cx)
                }
                PaletteAction::ToggleDiff => self.toggle_diff(&ToggleDiff, window, cx),
                PaletteAction::OpenEditor => {
                    self.open_preferred_editor(&super::OpenEditor, window, cx)
                }
                PaletteAction::ToggleFiles => self.toggle_files(&ToggleFiles, window, cx),
                PaletteAction::AddProject => self.open_add_project(None, window, cx),
                PaletteAction::AddEnvironment => self.open_add_environment(window, cx),
                PaletteAction::ImportFromT3 => self.open_import_wizard(window, cx),
                PaletteAction::ArchiveThread => {
                    if let Some(id) = self.state.selected().cloned() {
                        if self.state.cli_is_working(&id) {
                            self.request_archive_thread(&id, window, cx);
                        } else {
                            self.archive_thread(&id, window, cx);
                        }
                    }
                }
                PaletteAction::UnarchiveThread => {
                    if let Some(id) = self.state.selected().cloned() {
                        self.unarchive_thread(&id, window, cx);
                    }
                }
                PaletteAction::RenameThread => self.rename_selected_thread(window, cx),
                PaletteAction::ToggleSettled => self.toggle_settled(&ToggleSettled, window, cx),
                PaletteAction::ToggleArchived => {
                    self.state.toggle_show_archived();
                    cx.notify();
                }
                PaletteAction::SwitchTheme => {
                    let next = crate::theme::preference(cx).next();
                    self.set_theme_preference(next, window, cx);
                }
                PaletteAction::OpenSettings => self.open_settings(window, cx),
                PaletteAction::OpenScheduledTasks => self.open_scheduled_tasks(window, cx),
                PaletteAction::QuitAndStopServer => self.quit_and_stop_server(window, cx),
                PaletteAction::OpenUsage => self.open_settings_at(
                    crate::model::settings_nav::SettingsSection::Usage,
                    window,
                    cx,
                ),
            },
        }
    }

    pub(super) fn render_palette(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let (items, ranked) = self.palette_results(cx);
        let palette = self.palette.as_ref().expect("palette is open");
        let selected = palette.selected;
        let mode = palette.mode;
        let empty_message = match palette.files.as_ref().map(|files| &files.result) {
            Some(None) => "Searching…",
            Some(Some(Err(error))) => error,
            _ => "No matches",
        };

        let rows =
            ranked.iter().enumerate().map(|(ix, hit)| {
                let item = &items[hit.index];
                let is_selected = ix == selected;
                let target = item.target.clone();
                let highlights = byte_ranges(&item.title, &hit.title_matches)
                    .into_iter()
                    .map(|range| {
                        (
                            range,
                            HighlightStyle {
                                color: Some(tokens.primary),
                                font_weight: Some(FontWeight::BOLD),
                                ..Default::default()
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                let icon = match item.group {
                    PaletteGroup::Action => IconName::Asterisk,
                    PaletteGroup::Thread | PaletteGroup::File => IconName::FileText,
                    PaletteGroup::Project => IconName::Folder,
                    PaletteGroup::Message => IconName::Search,
                };
                // A message row shows who wrote it and the snippet, matches in bold.
                let snippet = match &item.target {
                    PaletteTarget::Message(row) => Some(snippet_line(row, &tokens)),
                    _ => None,
                };
                let shortcut = if let PaletteTarget::Workspace(id) = &item.target {
                    let slot = match id {
                        Some(id) => self
                            .state
                            .workspaces()
                            .iter()
                            .position(|workspace| &workspace.id == id)
                            .map(|index| index + 1),
                        None => Some(0),
                    };
                    slot.and_then(|slot| {
                        Kbd::binding_for_action(&SwitchWorkspace(slot), Some("Workspace"), window)
                    })
                } else {
                    None
                };
                div()
                    .id(SharedString::from(format!("palette-row-{ix}")))
                    .test_support()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(ROW_HEIGHT))
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(is_selected, |d| d.bg(tokens.accent))
                    .hover(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run_palette_target(target.clone(), window, cx)
                    }))
                    .child(Icon::new(icon).small().text_color(tokens.muted_foreground))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_baseline()
                            .gap_2()
                            .child(div().flex_none().max_w(relative(0.7)).truncate().child(
                                StyledText::new(item.title.clone()).with_highlights(highlights),
                            ))
                            .child(match snippet {
                                Some(line) => div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(tokens.muted_foreground)
                                    .child(line),
                                None => div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(tokens.muted_foreground)
                                    .child(item.subtitle.clone()),
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .map(|d| {
                                if let Some(shortcut) = shortcut {
                                    d.child(shortcut.appearance(false))
                                } else if item.hint.is_empty() && mode == PaletteMode::Commands {
                                    d.child(match item.group {
                                        PaletteGroup::Message => "Message".to_owned(),
                                        group => group.label().trim_end_matches('s').to_owned(),
                                    })
                                } else {
                                    d.child(item.hint.clone())
                                }
                            }),
                    )
            });

        let card = div()
            .id("command-palette")
            .test_support()
            .key_context(if mode == PaletteMode::NewThread {
                "Palette NumberedPicker"
            } else {
                "Palette"
            })
            .flex()
            .flex_col()
            .w(px(600.))
            .p_2()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(
                cx.listener(|this, event, window, cx| this.palette_key_down(event, window, cx)),
            )
            .child(Input::new(&palette.input).appearance(false).bordered(false))
            .child(div().h(px(1.)).my_1().bg(tokens.border))
            .child(
                div()
                    .id("palette-list")
                    .flex()
                    .flex_col()
                    .max_h(px(VISIBLE_ROWS * ROW_HEIGHT))
                    .overflow_y_scroll()
                    .track_scroll(&palette.scroll)
                    .children(rows)
                    .when(ranked.is_empty(), |d| {
                        d.child(
                            div()
                                .p_4()
                                .text_sm()
                                .text_color(tokens.muted_foreground)
                                .child(empty_message.to_owned()),
                        )
                    }),
            );

        backdrop(
            "palette-backdrop",
            px(96.),
            card,
            cx.listener(|this, _, window, cx| this.close_palette(window, cx)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{byte_ranges, shortcut_label};

    #[test]
    fn matched_chars_become_merged_byte_ranges_even_with_multibyte_text() {
        assert_eq!(byte_ranges("New thread", &[0, 4, 5]), vec![0..1, 4..6]);
        // "é" is two bytes; index 1 is the char after it.
        assert_eq!(byte_ranges("éa", &[0, 1]), vec![0..3]);
        assert_eq!(
            byte_ranges("abc", &[7]),
            Vec::<std::ops::Range<usize>>::new()
        );
    }

    #[test]
    fn shortcut_labels_spell_shift_and_alt() {
        let (plain, shift, both) = if cfg!(target_os = "macos") {
            ("⌘N", "⇧⌘E", "⌥⇧⌘E")
        } else {
            ("Ctrl+N", "Ctrl+Shift+E", "Ctrl+Alt+Shift+E")
        };
        assert_eq!(shortcut_label("N"), plain);
        assert_eq!(shortcut_label("⇧E"), shift);
        assert_eq!(shortcut_label("⌥⇧E"), both);
    }
}

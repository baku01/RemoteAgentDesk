//! The middle pane: remote file viewer (with syntax highlighting, multi-line mouse/keyboard
//! text selection, Cmd/Ctrl+A, Cmd/Ctrl+C, Find-in-File Cmd/Ctrl+F, and copy actions) plus the
//! interactive remote terminal.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    actions, div, point, prelude::*, px, size, uniform_list, App, Bounds, Context, CursorStyle, DispatchPhase, Element, ElementId, Entity,
    Focusable, FontWeight, GlobalElementId, HighlightStyle, Hitbox, HitboxBehavior, KeyBinding, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, ScrollStrategy, SharedString, Style, TextRun, UniformListScrollHandle, WeakEntity, Window,
};
use rcd_core::protocol::Op;

use crate::highlight::{highlight_text, HighlightedLine, Lang};
use crate::icons::{icon, Icon};
use crate::selectable_text::compute_runs;
use crate::text_field::{clamp_boundary, word_range_at, TextField, TextFieldEvent};
use crate::theme::{self, color};
use crate::ui::{icon_button, shortcut, spinner, tooltip, Ellipsis as _};
use crate::workspace::{bar, button, Workspace};

actions!(
    editor,
    [
        EditorSelectAll,
        EditorCopy,
        EditorFind,
        EditorCloseFind,
        EditorCloseTab,
        FindNext,
        FindPrevious,
        FindCase,
    ]
);

const CONTEXT: &str = "Editor";

pub(crate) fn bindings() -> Vec<KeyBinding> {
    let mut bindings = vec![
        KeyBinding::new("cmd-a", EditorSelectAll, Some(CONTEXT)),
        KeyBinding::new("ctrl-a", EditorSelectAll, Some(CONTEXT)),
        KeyBinding::new("cmd-c", EditorCopy, Some(CONTEXT)),
        KeyBinding::new("ctrl-c", EditorCopy, Some(CONTEXT)),
        KeyBinding::new("escape", EditorCloseFind, Some("Workspace")),
        KeyBinding::new("f3", FindNext, Some("FindBar")),
        KeyBinding::new("shift-f3", FindPrevious, Some("FindBar")),
        KeyBinding::new("alt-c", FindCase, Some("FindBar")),
    ];
    if cfg!(target_os = "macos") {
        bindings.extend([
            KeyBinding::new("cmd-f", EditorFind, Some("Workspace")),
            KeyBinding::new("cmd-w", EditorCloseTab, Some("Workspace")),
        ]);
    } else {
        bindings.extend([
            // The remote shell uses both keys.
            KeyBinding::new("ctrl-f", EditorFind, Some("Workspace && !Terminal")),
            KeyBinding::new("ctrl-w", EditorCloseTab, Some("Workspace && !Terminal")),
        ]);
    }
    bindings
}

type Lines = Arc<Vec<HighlightedLine>>;
type Matches = Arc<Vec<(usize, Range<usize>)>>;

#[derive(Default)]
struct Revision {
    token: Option<Rc<()>>,
    /// Hash of the content on display, so it stays valid whatever happens to the file.
    version: Option<String>,
    loading: bool,
    /// The file may have changed since the last load started.
    stale: bool,
}

impl Revision {
    /// One load at a time: a change seen during it (`changed`) waits for `finish`.
    fn start(&mut self, changed: bool) -> Option<Rc<()>> {
        if self.loading {
            self.stale |= changed;
            return None;
        }
        let token = Rc::new(());
        self.token = Some(token.clone());
        self.loading = true;
        self.stale = false;
        Some(token)
    }

    /// Ends the load. Whether to load once more, because the file may have changed meanwhile.
    fn finish(&mut self) -> bool {
        self.loading = false;
        self.stale
    }

    /// Whether to check again on its own. A host without versions would send the whole file
    /// after every command, so there the pane only says that it may have changed.
    fn recheck(&self) -> bool {
        self.stale && self.version.is_some()
    }

    fn current(&self, token: &Rc<()>) -> bool {
        self.token.as_ref().is_some_and(|current| Rc::ptr_eq(current, token))
    }

    fn confirms(&self, version: Option<&str>) -> bool {
        self.version.is_some() && self.version.as_deref() == version
    }
}

/// Room kept after the end of the longest line.
const EDGE: Pixels = px(8.);

#[derive(Default)]
struct Horizontal {
    width: Cell<Pixels>,
    viewport: Cell<Pixels>,
    offset: Cell<Pixels>,
    reveal: Cell<Option<(usize, usize, usize)>>,
}

impl Horizontal {
    /// How far a wheel event moves the text sideways; `None` leaves the event to the list.
    fn wheel(&self, delta: gpui::Point<Pixels>, shift: bool) -> Option<Pixels> {
        let (dx, dy) = if shift && delta.x == px(0.) {
            (delta.y, px(0.))
        } else {
            (delta.x, delta.y)
        };
        let overflows = self.width.get() - EDGE > self.viewport.get();
        (overflows && dx.abs() > dy.abs()).then_some(dx)
    }

    fn scroll(&self, offset: Pixels, viewport: Pixels) {
        let max = (self.width.get() - viewport).max(Pixels::ZERO);
        self.offset.set(offset.clamp(Pixels::ZERO, max));
    }

    fn measure(&self, width: Pixels, viewport: Pixels, target: Option<Range<Pixels>>) {
        self.viewport.set(viewport);
        self.width.set(self.width.get().max(width + EDGE));
        let mut offset = self.offset.get();
        if let Some(range) = target {
            if range.start < offset || range.end > offset + viewport {
                offset = (range.end + EDGE - viewport).min(range.start);
            }
        }
        self.scroll(offset, viewport);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CodePos {
    pub line: usize,
    pub col: usize,
}

pub struct Tab {
    /// Absolute path on the host (empty for the terminal).
    pub path: String,
    pub title: String,
    kind: TabKind,
}

enum TabKind {
    File(Box<FileView>),
    Terminal,
}

pub struct FileView {
    lines: Lines,
    raw_text: Arc<String>,
    revision: Revision,
    horizontal: Rc<Horizontal>,
    error: Option<String>,
    pub active_line: Option<usize>,
    pub active_col: usize,
    selection: Option<(CodePos, CodePos)>,
    dragging: bool,
    drag_granularity: u8,
    drag_anchor: Option<(CodePos, CodePos)>,
    scroll: UniformListScrollHandle,
}

impl FileView {
    fn ordered_selection(&self) -> Option<(CodePos, CodePos)> {
        let (a, b) = self.selection?;
        if a == b {
            return None;
        }
        if a <= b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.ordered_selection()?;
        if self.lines.is_empty() {
            return None;
        }
        let mut out = String::new();
        for ix in start.line..=end.line.min(self.lines.len().saturating_sub(1)) {
            if ix > start.line {
                out.push('\n');
            }
            let text = &self.lines[ix].0;
            let s = if ix == start.line { clamp_boundary(text, start.col) } else { 0 };
            let e = if ix == end.line {
                clamp_boundary(text, end.col).max(s)
            } else {
                text.len()
            };
            out.push_str(&text[s..e]);
        }
        (!out.is_empty()).then_some(out)
    }
}

/// The results of a search and the current one.
#[derive(Default)]
struct Hits {
    matches: Matches,
    /// As last chosen. It may be past the end of a shorter list: see `position`.
    current: usize,
    /// The query changed and its results did not arrive yet.
    restart: bool,
}

impl Hits {
    /// Drops the results for a new search. Only a new query starts over at the first one.
    fn search(&mut self, new_query: bool) {
        self.matches = Matches::default();
        self.restart |= new_query;
    }

    /// Takes the results. Whether to scroll to the current one.
    fn receive(&mut self, matches: Vec<(usize, Range<usize>)>) -> bool {
        self.matches = Arc::new(matches);
        let restart = std::mem::take(&mut self.restart);
        if restart {
            self.current = 0;
        }
        restart
    }

    fn position(&self) -> usize {
        self.current.min(self.matches.len().saturating_sub(1))
    }

    fn step(&mut self, delta: isize) -> bool {
        let len = self.matches.len();
        if len == 0 {
            return false;
        }
        self.current = (self.position() as isize + delta).rem_euclid(len as isize) as usize;
        true
    }
}

pub struct FindState {
    pub open: bool,
    pub field: Entity<TextField>,
    pub case_sensitive: bool,
    hits: Hits,
    _search: Option<gpui::Task<()>>,
    searching: bool,
}

impl FindState {
    /// Forgets the results and the position in them.
    pub(crate) fn clear(&mut self) {
        self.search(false);
        self.hits = Hits::default();
    }

    fn search(&mut self, new_query: bool) {
        self.hits.search(new_query);
        self._search = None;
        self.searching = false;
    }

    pub fn new(window: &mut Window, cx: &mut Context<Workspace>) -> (Self, gpui::Subscription) {
        let field = cx.new(|cx| TextField::new("Buscar no arquivo…", false, cx));
        let sub = cx.subscribe_in(&field, window, |this: &mut Workspace, _, ev, _, cx| match ev {
            TextFieldEvent::Changed => this.recompute_find_matches(true, cx),
            TextFieldEvent::Submit => this.find_step(1, cx),
            _ => {}
        });
        (
            Self {
                open: false,
                field,
                case_sensitive: false,
                hits: Hits::default(),
                _search: None,
                searching: false,
            },
            sub,
        )
    }
}

impl Tab {
    pub fn terminal() -> Self {
        Self {
            path: String::new(),
            title: "Terminal".into(),
            kind: TabKind::Terminal,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self.kind, TabKind::Terminal)
    }

    pub(crate) fn differs_from_read(&self, output: &str) -> bool {
        let TabKind::File(file) = &self.kind else { return false };
        !file.revision.loading && file.error.is_none() && read_differs(&file.lines, output)
    }

    fn file(path: String) -> Self {
        let title = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string();
        Self {
            path,
            title,
            kind: TabKind::File(Box::new(FileView {
                lines: Arc::new(Vec::new()),
                raw_text: Arc::new(String::new()),
                revision: Revision::default(),
                horizontal: Rc::default(),
                error: None,
                active_line: None,
                active_col: 0,
                selection: None,
                dragging: false,
                drag_granularity: 1,
                drag_anchor: None,
                scroll: UniformListScrollHandle::new(),
            })),
        }
    }
}

/// Finds or adds the tab of `path` and, unless in the `background`, displays it. Whether the tab
/// on display changed.
fn open_tab(tabs: &mut Vec<Tab>, active: &mut Option<usize>, path: &str, background: bool) -> bool {
    let ix = tabs.iter().position(|t| t.path == path).unwrap_or_else(|| {
        tabs.push(Tab::file(path.to_string()));
        tabs.len() - 1
    });
    let changed = !background && *active != Some(ix);
    if changed {
        *active = Some(ix);
    }
    changed
}

impl Workspace {
    /// Opens (or refreshes) a remote file in a tab, reveals the editor pane, and makes it active.
    pub fn open_file(&mut self, path: &str, cx: &mut Context<Self>) {
        self.show_file(path, true, false, cx);
    }

    /// In the `background`, the tab on display stays, with the focus it may have.
    pub(crate) fn show_file(&mut self, path: &str, force: bool, background: bool, cx: &mut Context<Self>) {
        if !background && !self.panels.editor {
            self.panels.editor = true;
            self.panels.editor_shown += 1;
        }
        let Some(remote) = self.remote_mut() else { return };
        let abs = remote.tree.absolute(path);
        let changed = open_tab(&mut remote.tabs, &mut remote.active_tab, &abs, background);
        if !background {
            remote.tree.selected = Some(abs.clone());
        }
        self.load_file(abs, force, cx);
        if changed && self.find.open {
            self.recompute_find_matches(false, cx);
        }
        cx.notify();
    }

    /// Any open file may have changed: a command ran, or a transfer ended.
    pub(crate) fn invalidate_files(&mut self, cx: &mut Context<Self>) {
        let Some(remote) = self.remote_mut() else { return };
        for tab in &mut remote.tabs {
            if let TabKind::File(file) = &mut tab.kind {
                file.revision.stale = true;
            }
        }
        self.recheck_file(cx);
    }

    /// Checks the file on display if it may have changed; the others wait until they are shown.
    pub(crate) fn recheck_file(&mut self, cx: &mut Context<Self>) {
        let live = self.remote().is_some_and(|r| r.closed.is_none());
        if live && self.file_visible() && self.active_file().is_some_and(|f| f.revision.recheck()) {
            self.reload_active(cx);
        }
    }

    fn finish_load(&mut self, path: String, cx: &mut Context<Self>) {
        if self.file_mut(&path).is_some_and(|file| file.revision.finish()) {
            self.load_file(path, false, cx);
        }
    }

    fn load_file(&mut self, path: String, changed: bool, cx: &mut Context<Self>) {
        let connection = self.connection;
        let Some(file) = self.file_mut(&path) else { return };
        let Some(token) = file.revision.start(changed) else { return };
        let if_version = file.revision.version.clone();
        let target = path.clone();
        self.call_remote(Op::ReadRaw { path, if_version }, cx, move |this, reply, cx| {
            let Some(file) = this.file_mut(&target) else { return };
            if !file.revision.current(&token) {
                return;
            }
            let outcome = reply.outcome;
            if !outcome.ok {
                file.error = Some(outcome.output);
                this.finish_load(target, cx);
                return;
            }
            if reply.unchanged == Some(true) {
                if file.revision.confirms(reply.version.as_deref()) && outcome.output.is_empty() {
                    file.error = None;
                } else {
                    file.revision.version = None;
                    file.error = Some("O host não confirmou a versão solicitada do arquivo.".into());
                }
                this.finish_load(target, cx);
                return;
            }
            let lang = Lang::from_path(&target);
            let version = reply.version;
            let raw = Arc::new(outcome.output);
            let text = raw.clone();
            let highlighting = cx.background_spawn(async move { highlight_text(lang, &text) });
            cx.spawn(async move |this, cx| {
                let lines = Arc::new(highlighting.await);
                let _ = this.update(cx, |this, cx| {
                    if this.connection != connection {
                        return;
                    }
                    let Some(file) = this.file_mut(&target) else { return };
                    if !file.revision.current(&token) {
                        return;
                    }
                    file.lines = lines;
                    file.raw_text = raw;
                    file.revision.version = version;
                    file.error = None;
                    file.selection = None;
                    file.horizontal = Rc::default();
                    if this.find.open && this.active_file().is_some_and(|f| f.revision.current(&token)) {
                        this.recompute_find_matches(false, cx);
                    }
                    this.finish_load(target, cx);
                    cx.notify();
                });
            })
            .detach();
        });
    }

    fn file_mut(&mut self, path: &str) -> Option<&mut FileView> {
        let tab = self.remote_mut()?.tabs.iter_mut().find(|t| t.path == path)?;
        match &mut tab.kind {
            TabKind::File(view) => Some(view),
            TabKind::Terminal => None,
        }
    }

    pub(crate) fn file_visible(&self) -> bool {
        self.panels.editor && self.active_file().is_some()
    }

    fn active_file(&self) -> Option<&FileView> {
        let remote = self.remote()?;
        let ix = remote.active_tab?;
        match remote.tabs.get(ix)? {
            Tab {
                kind: TabKind::File(view), ..
            } => Some(view),
            _ => None,
        }
    }

    fn active_file_mut(&mut self) -> Option<&mut FileView> {
        let remote = self.remote_mut()?;
        let ix = remote.active_tab?;
        match remote.tabs.get_mut(ix)? {
            Tab {
                kind: TabKind::File(view), ..
            } => Some(view),
            _ => None,
        }
    }

    pub fn active_editor_cursor(&self) -> Option<(usize, usize)> {
        let f = self.active_file()?;
        Some((f.active_line? + 1, f.active_col + 1))
    }

    fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            remote.active_tab = Some(ix);
            if let Some(tab) = remote.tabs.get(ix) {
                if tab.is_terminal() {
                    if let Some(t) = remote.terminal.clone() {
                        let focus = t.read(cx).focus_handle(cx);
                        window.focus(&focus);
                    }
                } else {
                    remote.tree.selected = Some(tab.path.clone());
                }
            }
        }
        if self.find.open {
            self.recompute_find_matches(false, cx);
        }
        self.recheck_file(cx);
        cx.notify();
    }

    pub fn close_active_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(ix) = self.remote().and_then(|r| r.active_tab) {
            self.close_tab(ix, cx);
        }
    }

    fn close_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            if ix < remote.tabs.len() {
                remote.tabs.remove(ix);
                remote.active_tab = match remote.active_tab {
                    _ if remote.tabs.is_empty() => None,
                    Some(a) if a > ix => Some(a - 1),
                    Some(a) => Some(a.min(remote.tabs.len() - 1)),
                    None => None,
                };
            }
        }
        if self.find.open {
            self.recompute_find_matches(false, cx);
        }
        self.recheck_file(cx);
        cx.notify();
    }

    fn reload_active(&mut self, cx: &mut Context<Self>) {
        let path = self
            .remote()
            .and_then(|r| r.active_tab.and_then(|i| r.tabs.get(i)))
            .filter(|t| !t.is_terminal())
            .map(|t| t.path.clone());
        if let Some(path) = path {
            self.load_file(path, true, cx);
        }
    }

    // ---------------------------------------------------------------------------------------
    // Find in file

    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_file().is_none() {
            return;
        }
        if !self.panels.editor {
            self.panels.editor = true;
            self.panels.editor_shown += 1;
        }
        self.find.open = true;
        self.recompute_find_matches(false, cx);
        self.recheck_file(cx);
        self.find.field.update(cx, |f, cx| {
            f.focus(window);
            f.select_all_text(cx);
        });
        cx.notify();
    }

    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.open {
            self.find.open = false;
            self.find.search(false);
            if let Some(file) = self.active_file() {
                file.horizontal.reveal.set(None);
            }
            window.focus(&self.editor_focus);
            cx.notify();
        }
    }

    pub fn toggle_find_case(&mut self, cx: &mut Context<Self>) {
        self.find.case_sensitive = !self.find.case_sensitive;
        self.recompute_find_matches(true, cx);
    }

    /// Searches the active file again. `new_query` is for a change of text or case, which goes to
    /// the first result; anything else keeps the position and the scroll.
    fn recompute_find_matches(&mut self, new_query: bool, cx: &mut Context<Self>) {
        let query = self.find.field.read(cx).text().to_string();
        let case = self.find.case_sensitive;
        self.find.search(new_query);
        let Some(file) = self.active_file().filter(|_| !query.is_empty()) else {
            cx.notify();
            return;
        };
        if file.raw_text.len() < 128 * 1024 {
            let matches = find_in_lines(&file.lines, &query, case);
            self.apply_matches(matches, cx);
        } else {
            let connection = self.connection;
            let lines = file.lines.clone();
            self.find.searching = true;
            self.find._search = Some(cx.spawn(async move |this: WeakEntity<Self>, cx| {
                cx.background_executor().timer(std::time::Duration::from_millis(80)).await;
                let source = lines.clone();
                let search = cx.background_spawn(async move { find_in_lines(&source, &query, case) });
                let matches = search.await;
                let _ = this.update(cx, |this, cx| {
                    let same_file = this.active_file().is_some_and(|f| Arc::ptr_eq(&f.lines, &lines));
                    if this.connection == connection && this.find.open && same_file {
                        this.apply_matches(matches, cx);
                    }
                });
            }));
            cx.notify();
        }
    }

    fn apply_matches(&mut self, matches: Vec<(usize, Range<usize>)>, cx: &mut Context<Self>) {
        self.find.searching = false;
        if self.find.hits.receive(matches) {
            self.scroll_to_current_match();
        }
        cx.notify();
    }

    pub fn find_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.find.hits.step(delta) {
            self.scroll_to_current_match();
            cx.notify();
        }
    }

    fn scroll_to_current_match(&mut self) {
        let Some(&(line_ix, ref range)) = self.find.hits.matches.get(self.find.hits.position()) else {
            return;
        };
        let range = range.clone();
        if let Some(file) = self.active_file_mut() {
            file.active_line = Some(line_ix);
            file.active_col = range.start;
            file.horizontal.reveal.set(Some((line_ix, range.start, range.end)));
            file.scroll.scroll_to_item(line_ix, ScrollStrategy::Center);
        }
    }

    // ---------------------------------------------------------------------------------------
    // Editor selection & clipboard

    pub fn editor_select_all(&mut self, cx: &mut Context<Self>) {
        if let Some(file) = self.active_file_mut() {
            if let Some((last_text, _)) = file.lines.last() {
                let last_line = file.lines.len() - 1;
                file.selection = Some((
                    CodePos { line: 0, col: 0 },
                    CodePos {
                        line: last_line,
                        col: last_text.len(),
                    },
                ));
                cx.notify();
            }
        }
    }

    pub fn editor_copy(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.active_file().and_then(|f| f.selected_text()) {
            self.copy_with_toast(text, "Seleção copiada", cx);
        }
    }

    fn editor_mouse_down(&mut self, pos: CodePos, click_count: usize, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.editor_focus);
        if let Some(file) = self.active_file_mut() {
            let line_text = file.lines.get(pos.line).map(|(s, _)| s.as_str()).unwrap_or("");
            let col = clamp_boundary(line_text, pos.col);
            let pos = CodePos { line: pos.line, col };
            file.active_line = Some(pos.line);
            file.active_col = pos.col;
            file.dragging = true;

            match click_count {
                0 | 1 => {
                    file.drag_granularity = 1;
                    file.drag_anchor = None;
                    if shift {
                        let anchor = file.selection.map_or(pos, |(a, _)| a);
                        file.selection = Some((anchor, pos));
                    } else {
                        file.selection = Some((pos, pos));
                    }
                }
                2 => {
                    let wr = word_range_at(line_text, col);
                    let a = CodePos {
                        line: pos.line,
                        col: wr.start,
                    };
                    let b = CodePos {
                        line: pos.line,
                        col: wr.end,
                    };
                    file.drag_granularity = 2;
                    file.drag_anchor = Some((a, b));
                    file.selection = Some((a, b));
                }
                _ => {
                    let a = CodePos { line: pos.line, col: 0 };
                    let b = CodePos {
                        line: pos.line,
                        col: line_text.len(),
                    };
                    file.drag_granularity = 3;
                    file.drag_anchor = Some((a, b));
                    file.selection = Some((a, b));
                }
            }
            cx.notify();
        }
    }

    fn editor_mouse_move(&mut self, pos: CodePos, cx: &mut Context<Self>) {
        if let Some(file) = self.active_file_mut() {
            if !file.dragging {
                return;
            }
            let line_text = file.lines.get(pos.line).map(|(s, _)| s.as_str()).unwrap_or("");
            let col = clamp_boundary(line_text, pos.col);
            let pos = CodePos { line: pos.line, col };
            file.active_line = Some(pos.line);
            file.active_col = pos.col;

            match file.drag_granularity {
                2 => {
                    if let Some((a0, a1)) = file.drag_anchor {
                        let wr = word_range_at(line_text, col);
                        let w0 = CodePos {
                            line: pos.line,
                            col: wr.start,
                        };
                        let w1 = CodePos {
                            line: pos.line,
                            col: wr.end,
                        };
                        file.selection = Some((a0.min(w0), a1.max(w1)));
                    }
                }
                3 => {
                    if let Some((a0, a1)) = file.drag_anchor {
                        let l0 = CodePos { line: pos.line, col: 0 };
                        let l1 = CodePos {
                            line: pos.line,
                            col: line_text.len(),
                        };
                        file.selection = Some((a0.min(l0), a1.max(l1)));
                    }
                }
                _ => {
                    let anchor = file.selection.map_or(pos, |(a, _)| a);
                    file.selection = Some((anchor, pos));
                }
            }
            cx.notify();
        }
    }

    fn editor_mouse_up(&mut self) {
        if let Some(file) = self.active_file_mut() {
            file.dragging = false;
            file.drag_anchor = None;
            file.drag_granularity = 1;
        }
    }

    // ---------------------------------------------------------------------------------------
    // Rendering

    pub fn render_editor_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = div()
            .id("editor-pane-root")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(color(theme::BG));
        let Some(remote) = self.remote() else { return pane };
        let active = remote.active_tab;

        let tabs = remote.tabs.iter().enumerate().map(|(ix, tab)| {
            let is_active = Some(ix) == active;
            let tip = if tab.is_terminal() {
                "Terminal interativo remoto".to_string()
            } else {
                tab.path.clone()
            };
            div()
                .id(("tab", ix))
                .group("tab")
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .h_full()
                .pl(px(12.))
                .pr(px(6.))
                .border_r_1()
                .border_color(color(theme::BORDER))
                .cursor_pointer()
                .tooltip(tooltip(tip))
                .when(is_active, |d| {
                    d.bg(color(theme::BG))
                        .text_color(color(theme::TEXT_BRIGHT))
                        .child(div().absolute().top_0().left_0().right_0().h(px(2.)).bg(color(theme::ACCENT)))
                })
                .when(!is_active, |d| {
                    d.text_color(color(theme::MUTED))
                        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT)))
                })
                .child(
                    icon(
                        if tab.is_terminal() { Icon::Terminal } else { Icon::File },
                        color(if is_active { theme::ACCENT } else { theme::MUTED }),
                    )
                    .size(px(13.)),
                )
                .child(div().max_w(px(180.)).ellipsis().child(tab.title.clone()))
                .child(
                    div()
                        .id(("close-tab", ix))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(18.))
                        .rounded(px(4.))
                        .when(!is_active, |d| d.invisible().group_hover("tab", |s| s.visible()))
                        .hover(|s| s.bg(color(theme::HOVER_STRONG)))
                        .child(icon(Icon::Close, color(theme::MUTED)).size(px(11.)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_tab(ix, cx);
                        })),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_tab(ix, cx);
                    }),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.activate_tab(ix, window, cx)))
        });

        let tab_bar = bar().child(
            div()
                .id("tabs-scroll")
                .flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_x_scroll()
                .children(tabs),
        );

        let tab = active.and_then(|ix| remote.tabs.get(ix));
        let terminal = remote.terminal.as_ref().filter(|_| tab.is_some_and(Tab::is_terminal));
        let tab_bar = tab_bar.when_some(terminal, |d, term| {
            let enabled = term.read(cx).high_contrast;
            let term = term.clone();
            d.child(
                icon_button("terminal-contrast", Icon::Bulb, enabled)
                    .tooltip(tooltip("Alternar alto contraste do terminal"))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        term.update(cx, |t, cx| {
                            t.high_contrast = !t.high_contrast;
                            cx.notify();
                        });
                        cx.notify();
                    })),
            )
        });

        let body = match tab {
            None => self.render_editor_empty(cx).into_any_element(),
            Some(Tab {
                kind: TabKind::Terminal, ..
            }) => match &remote.terminal {
                Some(t) => div().flex_1().min_h_0().child(t.clone()).into_any_element(),
                None => self.render_editor_empty(cx).into_any_element(),
            },
            Some(
                tab @ Tab {
                    kind: TabKind::File(view), ..
                },
            ) => {
                let relative = remote.tree.relative(&tab.path);
                let full_path = tab.path.clone();
                let copy_content = view.raw_text.clone();
                let line_count = view.lines.len();
                let loading = view.revision.loading;
                let stale = view.revision.stale;
                let find_open = self.find.open;
                let find_matches = self.find.hits.matches.clone();
                let find_current = self.find.hits.position();

                div()
                    .id("editor-file")
                    .key_context(CONTEXT)
                    .track_focus(&self.editor_focus)
                    .on_action(cx.listener(|this, _: &EditorSelectAll, _, cx| this.editor_select_all(cx)))
                    .on_action(cx.listener(|this, _: &EditorCopy, _, cx| this.editor_copy(cx)))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(theme::BAR_HEIGHT)
                            .px(px(12.))
                            .gap(px(6.))
                            .border_b_1()
                            .border_color(color(theme::BORDER))
                            .text_size(theme::UI_SMALL)
                            .text_color(color(theme::MUTED))
                            .child(
                                div()
                                    .id("breadcrumb-path")
                                    .flex_1()
                                    .min_w_0()
                                    .ellipsis()
                                    .font_family(theme::code_family())
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(color(theme::TEXT_BRIGHT)))
                                    .tooltip(tooltip(format!("Copiar caminho: {full_path}")))
                                    .child(relative)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_with_toast(full_path.clone(), "Caminho copiado", cx);
                                    })),
                            )
                            .when(loading, |d| {
                                d.child(spinner("file-loading", px(12.), theme::ACCENT))
                                    .child(div().text_color(color(theme::DIM)).child("carregando…"))
                            })
                            .when(stale && !loading, |d| {
                                d.child(div().flex_none().text_color(color(theme::YELLOW)).child("pode ter mudado"))
                            })
                            .when(!loading && line_count > 0, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .text_color(color(theme::DIM))
                                        .child(crate::ui::line_count_label(line_count)),
                                )
                            })
                            .child(
                                icon_button("editor-copy-all", Icon::Copy, false)
                                    .tooltip(tooltip("Copiar arquivo inteiro"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_with_toast((*copy_content).clone(), "Arquivo copiado", cx);
                                    })),
                            )
                            .child(
                                icon_button("editor-find", Icon::Search, find_open)
                                    .tooltip(tooltip(format!(
                                        "Buscar no arquivo  {}",
                                        if cfg!(target_os = "macos") { "⌘F" } else { "Ctrl+F" }
                                    )))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if this.find.open {
                                            this.close_find(window, cx);
                                        } else {
                                            this.open_find(window, cx);
                                        }
                                    })),
                            )
                            .child(
                                icon_button("editor-reload", Icon::Refresh, false)
                                    .tooltip(tooltip("Recarregar da máquina remota"))
                                    .on_click(cx.listener(|this, _, _, cx| this.reload_active(cx))),
                            ),
                    )
                    .when(find_open, |d| d.child(self.render_find_bar(window, cx)))
                    .child(match &view.error {
                        Some(e) => empty_box("Não foi possível abrir o arquivo", e).into_any_element(),
                        None => code_view(view, find_matches, find_current, cx).into_any_element(),
                    })
                    .into_any_element()
            }
        };
        pane.child(tab_bar).child(body)
    }

    fn render_find_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let total = self.find.hits.matches.len();
        let query_empty = self.find.field.read(cx).text().is_empty();
        let no_results = total == 0 && !self.find.searching;
        let counter = if query_empty {
            String::new()
        } else if self.find.searching {
            "Buscando…".to_string()
        } else if total == 0 {
            "Sem resultados".to_string()
        } else {
            format!("{} de {}", self.find.hits.position() + 1, total)
        };
        let focused = self.find.field.focus_handle(cx).is_focused(window);
        let case = self.find.case_sensitive;

        div()
            .flex()
            .flex_none()
            .items_center()
            .key_context("FindBar")
            .on_action(cx.listener(|this, _: &FindNext, _, cx| this.find_step(1, cx)))
            .on_action(cx.listener(|this, _: &FindPrevious, _, cx| this.find_step(-1, cx)))
            .on_action(cx.listener(|this, _: &FindCase, _, cx| this.toggle_find_case(cx)))
            .flex_wrap()
            .gap(px(4.))
            .py(px(5.))
            .px(px(8.))
            .bg(color(theme::BAR))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(
                div()
                    .id("find-input-box")
                    .flex()
                    .flex_1()
                    .items_center()
                    .gap(px(6.))
                    .min_w(px(100.))
                    .max_w(px(260.))
                    .overflow_hidden()
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(5.))
                    .bg(color(theme::BG))
                    .border_1()
                    .border_color(color(if focused { theme::FOCUS_BORDER } else { theme::BORDER_STRONG }))
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.find.field.update(cx, |f, _| f.focus(window))))
                    .child(icon(Icon::Search, color(theme::DIM)).size(px(12.)))
                    .child(div().flex_1().min_w_0().overflow_hidden().child(self.find.field.clone())),
            )
            .child(
                div()
                    .id("find-case")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .h(px(24.))
                    .px(px(6.))
                    .rounded(px(5.))
                    .border_1()
                    .cursor_pointer()
                    .font_family(theme::code_family())
                    .text_size(px(11.5))
                    .when(case, |d| {
                        d.bg(color(theme::HOVER_STRONG))
                            .border_color(color(theme::ACCENT))
                            .text_color(color(theme::ACCENT))
                    })
                    .when(!case, |d| {
                        d.border_color(color(theme::BORDER))
                            .text_color(color(theme::MUTED))
                            .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT)))
                    })
                    .active(|s| s.bg(color(theme::SELECTED)))
                    .tooltip(tooltip("Diferenciar maiúsculas/minúsculas (Alt+C)"))
                    .child("Aa")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_find_case(cx))),
            )
            .when(!counter.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .px(px(4.))
                        .text_size(px(12.))
                        .text_color(color(if no_results { theme::RED } else { theme::MUTED }))
                        .child(counter),
                )
            })
            .child(
                icon_button("find-prev", Icon::ChevronUp, false)
                    .tooltip(tooltip("Ocorrência anterior (Shift+F3)"))
                    .on_click(cx.listener(|this, _, _, cx| this.find_step(-1, cx))),
            )
            .child(
                icon_button("find-next", Icon::ChevronDown, false)
                    .tooltip(tooltip("Próxima ocorrência (Enter ou F3)"))
                    .on_click(cx.listener(|this, _, _, cx| this.find_step(1, cx))),
            )
            .child(div().flex_1().min_w_0())
            .child(
                icon_button("find-close", Icon::Close, false)
                    .tooltip(tooltip("Fechar busca (Esc)"))
                    .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
            )
    }

    fn render_editor_empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let closed = self.remote().is_some_and(|r| r.closed.is_some());
        div()
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .px(px(32.))
            .child(icon(Icon::Code, color(theme::DIM)).size(px(28.)))
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color(theme::TEXT))
                    .child("Nenhum arquivo aberto"),
            )
            .child(
                div()
                    .max_w(px(340.))
                    .text_center()
                    .text_size(theme::UI_SMALL)
                    .line_height(px(18.))
                    .text_color(color(theme::MUTED))
                    .child("Os arquivos que o Claude ler ou editar aparecem aqui automaticamente. Você também pode abrir qualquer arquivo pela árvore à direita."),
            )
            .when(!closed, |d| {
                d.child(
                    div().pt(px(4.)).child(
                        button("empty-open-terminal", "Abrir terminal remoto", false)
                            .on_click(cx.listener(|this, _, window, cx| this.open_terminal(window, cx))),
                    ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .pt(px(8.))
                    .text_size(px(11.5))
                    .text_color(color(theme::DIM))
                    .child(format!("Editor {}", shortcut("e")))
                    .child("·")
                    .child(format!("Arquivos {}", shortcut("b")))
                    .child("·")
                    .child(format!(
                        "Buscar {}",
                        if cfg!(target_os = "macos") { "⌘F" } else { "Ctrl+F" }
                    )),
            )
    }
}

// -------------------------------------------------------------------------------------------
// Custom selectable code line element inside `uniform_list`

struct CodeLineElement {
    line_ix: usize,
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    selection: Option<Range<usize>>,
    select_to_end_bg: bool,
    horizontal: Rc<Horizontal>,
    ws: WeakEntity<Workspace>,
}

struct CodeLinePrepaint {
    shaped: gpui::ShapedLine,
    hitbox: Hitbox,
    sel: Option<Range<Pixels>>,
}

impl IntoElement for CodeLineElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for CodeLineElement {
    type RequestLayoutState = ();
    type PrepaintState = CodeLinePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = theme::CODE_LINE.into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        let text_style = window.text_style();
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let runs: Vec<TextRun> = if self.text.is_empty() {
            Vec::new()
        } else {
            compute_runs(&self.text, &text_style, &self.highlights)
        };
        let shaped = window.text_system().shape_line(self.text.clone(), font_size, &runs, None);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

        let target = self.horizontal.reveal.get().and_then(|(ix, start, end)| {
            if self.line_ix != ix {
                return None;
            }
            self.horizontal.reveal.set(None);
            Some(shaped.x_for_index(start)..shaped.x_for_index(end))
        });
        let width = shaped.x_for_index(self.text.len());
        self.horizontal.measure(width, bounds.size.width, target);

        let sel = self.selection.as_ref().map(|r| {
            let x0 = shaped.x_for_index(r.start);
            let mut x1 = shaped.x_for_index(r.end);
            if self.select_to_end_bg {
                x1 = (x1 + px(8.)).max(x0 + px(8.));
            }
            x0..x1
        });

        CodeLinePrepaint { shaped, hitbox, sel }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let hitbox = prepaint.hitbox.clone();
        window.set_cursor_style(CursorStyle::IBeam, &hitbox);

        let shaped = std::mem::take(&mut prepaint.shaped);
        let origin = bounds.origin - point(self.horizontal.offset.get(), px(0.));
        let _ = shaped.paint_background(origin, theme::CODE_LINE, window, cx);
        if let Some(range) = prepaint.sel.take().filter(|r| !r.is_empty()) {
            let start = origin + point(range.start, px(0.));
            let bounds = Bounds::new(start, size(range.end - range.start, theme::CODE_LINE));
            for quad in crate::text_field::selection_quads(bounds) {
                window.paint_quad(quad);
            }
        }
        let _ = shaped.paint(origin, theme::CODE_LINE, window, cx);

        let line_ix = self.line_ix;
        let shaped = Rc::new(shaped);
        {
            let ws = self.ws.clone();
            let hitbox = hitbox.clone();
            let shaped = shaped.clone();
            window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left && hitbox.is_hovered(window) {
                    let col = shaped.closest_index_for_x((ev.position.x - origin.x).max(Pixels::ZERO));
                    let _ = ws.update(cx, |w, cx| {
                        w.editor_mouse_down(CodePos { line: line_ix, col }, ev.click_count, ev.modifiers.shift, window, cx);
                    });
                    cx.stop_propagation();
                }
            });
        }
        {
            let ws = self.ws.clone();
            let hitbox = hitbox.clone();
            let shaped = shaped.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    let col = shaped.closest_index_for_x((ev.position.x - origin.x).max(Pixels::ZERO));
                    let _ = ws.update(cx, |w, cx| {
                        w.editor_mouse_move(CodePos { line: line_ix, col }, cx);
                    });
                }
            });
        }
        {
            let ws = self.ws.clone();
            window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left {
                    let _ = ws.update(cx, |w, _| w.editor_mouse_up());
                }
            });
        }
    }
}

fn code_view(view: &FileView, find_matches: Matches, find_current: usize, cx: &mut Context<Workspace>) -> impl IntoElement {
    let lines = view.lines.clone();
    let active = view.active_line;
    let selection = view.ordered_selection();
    let this = cx.entity().downgrade();
    let digits = lines.len().max(1).to_string().len().max(2);
    let gutter = theme::GUTTER.max(px(18. + 8.5 * digits as f32));

    let current_match = find_matches.get(find_current).cloned();
    let horizontal = view.horizontal.clone();

    uniform_list("code", lines.len(), move |range, _, _| {
        range
            .map(|ix| {
                let (text, spans) = &lines[ix];
                let is_active = active == Some(ix);
                let line_sel = selection.and_then(|(s, e)| {
                    if ix < s.line || ix > e.line {
                        return None;
                    }
                    let cs = if ix == s.line { s.col.min(text.len()) } else { 0 };
                    let ce = if ix == e.line { e.col.min(text.len()) } else { text.len() };
                    Some(cs..ce)
                });
                let select_to_end_bg = selection.is_some_and(|(s, e)| ix >= s.line && ix < e.line);

                let highlights = merge_line_highlights(
                    text.len(),
                    spans,
                    &find_matches,
                    ix,
                    current_match.as_ref().filter(|(l, _)| *l == ix).map(|(_, r)| r),
                );

                let this_gutter = this.clone();
                let scroll = horizontal.clone();
                let ws = this.clone();
                div()
                    .id(ix)
                    .flex()
                    .w_full()
                    .h(theme::CODE_LINE)
                    .items_center()
                    .when(is_active, |d| d.bg(color(theme::ACTIVE_LINE)))
                    .on_scroll_wheel(move |event, _, cx| {
                        let delta = event.delta.pixel_delta(theme::CODE_LINE);
                        if let Some(dx) = scroll.wheel(delta, event.modifiers.shift) {
                            scroll.scroll(scroll.offset.get() - dx, scroll.viewport.get());
                            let _ = ws.update(cx, |_, cx| cx.notify());
                            cx.stop_propagation();
                        }
                    })
                    .child(
                        div()
                            .id(("gutter", ix))
                            .flex_none()
                            .w(gutter)
                            .h_full()
                            .pr(px(12.))
                            .flex()
                            .items_center()
                            .justify_end()
                            .cursor_pointer()
                            .text_color(color(if is_active { theme::LINE_NUMBER_ACTIVE } else { theme::LINE_NUMBER }))
                            .child(SharedString::from((ix + 1).to_string()))
                            .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                                // Clicking the line number selects the full line.
                                let _ = this_gutter.update(cx, |w, cx| {
                                    w.editor_mouse_down(CodePos { line: ix, col: 0 }, 3, ev.modifiers.shift, window, cx);
                                });
                            }),
                    )
                    .child(div().flex_1().min_w_0().overflow_hidden().child(CodeLineElement {
                        line_ix: ix,
                        text: SharedString::from(text.clone()),
                        highlights,
                        selection: line_sel,
                        select_to_end_bg,
                        horizontal: horizontal.clone(),
                        ws: this.clone(),
                    }))
            })
            .collect()
    })
    .track_scroll(view.scroll.clone())
    .flex_1()
    .min_h_0()
    .font_family(theme::code_family())
    .text_size(theme::CODE_TEXT)
    .line_height(theme::CODE_LINE)
    .text_color(color(theme::TEXT))
}

// Protocol 5 has no file version. Compare the numbered excerpt the agent already received.
fn read_differs(lines: &[HighlightedLine], output: &str) -> bool {
    let Some((_, content)) = output.split_once("<type>file</type>\n<content>\n") else {
        return false;
    };
    // Every row starts with its number, so the first empty line ends them.
    let (mut rows, rest) = content.split_once("\n\n").unwrap_or((content, ""));
    // `limit_result` cut the middle out, usually halfway through a row.
    if rest.trim_start_matches('\n').starts_with("[... ") {
        rows = rows.rsplit_once('\n').map_or("", |(whole, _)| whole);
    }
    for row in rows.lines() {
        let Some((number, shown)) = row.split_once(": ") else { break };
        let Some(ix) = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else {
            break;
        };
        let Some((line, _)) = lines.get(ix) else { return true };
        if line == shown {
            continue;
        }
        let expanded = shown.replace('\t', "    ");
        if line != &expanded && (!line.starts_with(&expanded) || shown.chars().count() < 2000) {
            return true;
        }
    }
    false
}

fn find_in_lines(lines: &[HighlightedLine], query: &str, case_sensitive: bool) -> Vec<(usize, Range<usize>)> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if case_sensitive {
        for (ix, (line, _)) in lines.iter().enumerate() {
            for (pos, m) in line.match_indices(query) {
                out.push((ix, pos..pos + m.len()));
            }
        }
    } else {
        let needle = query.to_lowercase();
        for (ix, (line, _)) in lines.iter().enumerate() {
            let hay = line.to_lowercase();
            // Only map byte ranges safely when case folding preserved length.
            if hay.len() == line.len() {
                for (pos, m) in hay.match_indices(&needle) {
                    if line.is_char_boundary(pos) && line.is_char_boundary(pos + m.len()) {
                        out.push((ix, pos..pos + m.len()));
                    }
                }
            } else {
                // Unicode fallback: char-by-char sliding match.
                let needle_chars: Vec<char> = needle.chars().collect();
                let line_chars: Vec<(usize, char)> = line.char_indices().collect();
                if needle_chars.len() <= line_chars.len() {
                    let mut i = 0;
                    while i + needle_chars.len() <= line_chars.len() {
                        let ok = line_chars[i..i + needle_chars.len()]
                            .iter()
                            .zip(needle_chars.iter())
                            .all(|((_, lc), nc)| lc.to_lowercase().eq(std::iter::once(*nc)));
                        if ok {
                            let start = line_chars[i].0;
                            let end = line_chars.get(i + needle_chars.len()).map_or(line.len(), |(p, _)| *p);
                            out.push((ix, start..end));
                            i += needle_chars.len();
                        } else {
                            i += 1;
                        }
                    }
                }
            }
        }
    }
    out
}

/// Merges syntax-color spans with find-in-file match background highlights into sorted,
/// non-overlapping `(Range<usize>, HighlightStyle)` spans.
fn merge_line_highlights(
    line_len: usize,
    syntax: &[(Range<usize>, u32)],
    all_matches: &[(usize, Range<usize>)],
    line_ix: usize,
    active_match: Option<&Range<usize>>,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let first = all_matches.partition_point(|(ix, _)| *ix < line_ix);
    let end = all_matches.partition_point(|(ix, _)| *ix <= line_ix);
    let mut matches = &all_matches[first..end];
    let mut syntax = syntax;
    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut pos = 0;
    while pos < line_len {
        while syntax.first().is_some_and(|(r, _)| r.end <= pos) {
            syntax = &syntax[1..];
        }
        while matches.first().is_some_and(|(_, r)| r.end <= pos) {
            matches = &matches[1..];
        }
        let mut next = line_len;
        let mut style = HighlightStyle::default();
        if let Some((range, fg)) = syntax.first() {
            if range.start <= pos {
                style.color = Some(color(*fg));
                next = next.min(range.end);
            } else {
                next = next.min(range.start);
            }
        }
        if let Some((_, range)) = matches.first() {
            if range.start <= pos {
                let active = active_match == Some(range);
                style.background_color = Some(color(if active { theme::MATCH_ACTIVE_BG } else { theme::MATCH_BG }));
                next = next.min(range.end);
            } else {
                next = next.min(range.start);
            }
        }
        if style.color.is_some() || style.background_color.is_some() {
            if let Some((last, previous)) = out.last_mut().filter(|(r, _)| r.end == pos) {
                if style.color == previous.color && style.background_color == previous.background_color {
                    last.end = next;
                    pos = next;
                    continue;
                }
            }
            out.push((pos..next, style));
        }
        pos = next;
    }
    out
}

fn empty_box(title: &str, hint: &str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .px(px(30.))
        .child(
            div()
                .max_w(px(420.))
                .text_center()
                .text_size(px(14.))
                .text_color(color(theme::MUTED))
                .child(title.to_string()),
        )
        .child(
            div()
                .max_w(px(420.))
                .text_center()
                .text_size(px(12.))
                .line_height(px(17.))
                .text_color(color(theme::DIM))
                .child(hint.to_string()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_opened_in_the_background_leaves_the_terminal_on_display() {
        let mut tabs = vec![Tab::file("/a".into()), Tab::terminal()];
        let mut active = Some(1);
        for path in ["/b", "/b", "/a"] {
            assert!(!open_tab(&mut tabs, &mut active, path, true));
            assert!(active.is_some_and(|ix| tabs[ix].is_terminal()));
        }
        let paths: Vec<_> = tabs.iter().map(|t| t.path.as_str()).collect();
        assert_eq!(paths, ["/a", "", "/b"]);
        // The person opening it does switch.
        assert!(open_tab(&mut tabs, &mut active, "/b", false));
        assert_eq!(active, Some(2));
        assert!(!open_tab(&mut tabs, &mut active, "/b", false));
        assert_eq!(tabs.len(), 3);
    }

    #[test]
    fn changes_during_a_load_share_one_reload_that_keeps_the_version() {
        let mut revision = Revision::default();
        let first = revision.start(false).unwrap();
        // Reading it again is not a change.
        assert!(revision.start(false).is_none());
        assert!(!revision.finish());

        revision.version = Some("v1".into());
        let second = revision.start(true).unwrap();
        assert!(!revision.current(&first));
        assert!(revision.current(&second));
        for _ in 0..10 {
            revision.stale = true; // what a command does to every tab
            assert!(revision.start(true).is_none());
        }
        assert!(revision.current(&second));
        assert!(revision.finish());
        let last = revision.start(false).unwrap();
        assert!(!revision.current(&second));
        assert!(revision.current(&last));
        assert!(!revision.finish());
        assert!(revision.confirms(Some("v1")));
        assert!(!revision.confirms(Some("v2")));
        assert!(!revision.confirms(None));
        assert!(!Revision::default().confirms(None));
        assert!(!Revision::default().current(&last));
    }

    #[test]
    fn a_stale_file_is_rechecked_alone_only_when_the_host_has_versions() {
        let mut revision = Revision::default();
        revision.start(false).unwrap();
        revision.finish();
        assert!(!revision.recheck());
        revision.stale = true;
        assert!(!revision.recheck());
        revision.version = Some("v1".into());
        assert!(revision.recheck());
        // The next load clears the mark, whoever asked for it.
        revision.start(false).unwrap();
        assert!(!revision.recheck());
    }

    #[test]
    fn a_read_differs_only_in_rows_it_shows_whole() {
        let lines = highlight_text(Lang::Plain, "um\ndois\ttrês\nquatro");
        let excerpt = |rows: &str| format!("<path>a</path>\n<type>file</type>\n<content>\n{rows}");
        let whole = "2: dois\ttrês\n3: quatro\n\n(End of file - total 3 lines)\n</content>\n";
        assert!(!read_differs(&lines, &excerpt(whole)));
        assert!(read_differs(&lines, &excerpt(&whole.replace("dois", "cinco"))));
        assert!(read_differs(&lines, &excerpt(&whole.replace("quatro", "qua"))));
        let marker = "\n\n[... 90 characters omitted ...]\n\n9: resto\n";
        for cut in ["1: um\n2: do", "1: um\n2: ", "1: um\n2", "1: um\n", "1: u", ""] {
            assert!(!read_differs(&lines, &excerpt(&format!("{cut}{marker}"))), "{cut:?}");
        }
        assert!(read_differs(&lines, &excerpt(&format!("1: outro\n2: do{marker}"))));
    }

    #[test]
    fn only_a_new_query_returns_to_the_first_result() {
        let results = |n: usize| (0..n).map(|line| (line, 0..1)).collect::<Vec<_>>();
        let mut hits = Hits::default();
        hits.search(true);
        assert!(hits.receive(results(40)));
        for _ in 0..14 {
            assert!(hits.step(1));
        }
        assert_eq!(hits.position(), 14);
        // A reload, another tab, or the search opened again.
        hits.search(false);
        assert!(!hits.receive(results(40)));
        assert_eq!(hits.position(), 14);
        // A tab with fewer results, one with none, and back.
        for (total, position) in [(3, 2), (0, 0), (40, 14)] {
            hits.search(false);
            assert!(!hits.receive(results(total)));
            assert_eq!(hits.position(), position);
        }
        // Steps count from the result on display.
        hits.search(false);
        hits.receive(results(3));
        assert!(hits.step(1));
        assert_eq!(hits.position(), 0);
        assert!(hits.step(-1));
        assert_eq!(hits.position(), 2);
        // A reload before the results of a new query must not cancel its return to the first.
        hits.search(true);
        hits.search(false);
        assert!(hits.receive(results(40)));
        assert_eq!(hits.position(), 0);
        hits.receive(Vec::new());
        assert!(!hits.step(1));
    }

    #[test]
    fn only_a_mostly_horizontal_wheel_over_a_long_line_scrolls_sideways() {
        let scroll = Horizontal::default();
        let wheel = |x: f32, y: f32, shift: bool| scroll.wheel(point(px(x), px(y)), shift);
        // Lines that fit, even with the room after them past the edge.
        scroll.measure(px(195.), px(200.), None);
        assert_eq!(wheel(30., 0., false), None);
        assert_eq!(wheel(0., 30., true), None);
        scroll.measure(px(900.), px(200.), None);
        assert_eq!(wheel(0.5, 30., false), None);
        assert_eq!(wheel(30., 30., false), None);
        assert_eq!(wheel(0., 30., false), None);
        assert_eq!(wheel(0., 0., true), None);
        assert_eq!(wheel(-30., 4., false), Some(px(-30.)));
        // Shift turns a vertical wheel; macOS already reports it as horizontal.
        assert_eq!(wheel(0., 30., true), Some(px(30.)));
        assert_eq!(wheel(30., 0., true), Some(px(30.)));
    }

    #[test]
    fn horizontal_reveal_keeps_the_hit_inside_the_text_viewport() {
        let scroll = Horizontal::default();
        for scale in [1., 1.25, 1.5, 2.] {
            let hit = px(4000. * scale)..px(4040. * scale);
            let viewport = px(220. * scale);
            scroll.measure(hit.end, viewport, Some(hit.clone()));
            assert!(scroll.offset.get() <= hit.start);
            assert!(scroll.offset.get() + viewport >= hit.end);
            scroll.measure(px(40.), viewport, Some(px(0.)..px(20.)));
            assert_eq!(scroll.offset.get(), px(0.));
        }
    }

    #[test]
    fn syntax_and_matches_intersect_at_unicode_byte_boundaries() {
        let lines = highlight_text(Lang::Plain, "é\naé é\né");
        let hits = find_in_lines(&lines, "é", true);
        let spans = [(0..3, theme::GREEN), (4..6, theme::RED)];
        let merged = merge_line_highlights(6, &spans, &hits, 1, Some(&(4..6)));
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].0, 0..1);
        assert_eq!(merged[0].1.background_color, None);
        assert_eq!(merged[1].0, 1..3);
        assert_eq!(merged[1].1.background_color, Some(color(theme::MATCH_BG)));
        assert_eq!(merged[1].1.color, Some(color(theme::GREEN)));
        assert_eq!(merged[2].0, 4..6);
        assert_eq!(merged[2].1.background_color, Some(color(theme::MATCH_ACTIVE_BG)));
        assert_eq!(merged[2].1.color, Some(color(theme::RED)));
        let moved = merge_line_highlights(6, &spans, &hits, 1, Some(&(1..3)));
        assert_eq!(moved[1].1.background_color, merged[2].1.background_color);
        assert_eq!(moved[2].1.background_color, merged[1].1.background_color);
    }

    #[test]
    fn dense_search_coalesces_adjacent_runs_around_the_active_match() {
        for len in [10_000, 20_000] {
            let hits = Arc::new(find_in_lines(&[("a".repeat(len), vec![])], "a", true));
            let mid = len / 2;
            let merged = merge_line_highlights(len, &[], &hits, 0, Some(&hits[mid].1));
            assert_eq!(merged.len(), 3);
            assert_eq!(merged[0].0, 0..mid);
            assert_eq!(merged[1].0, mid..mid + 1);
            assert_eq!(merged[2].0, mid + 1..len);
        }
    }

    #[test]
    fn find_in_lines_supports_case_insensitive_and_sensitive() {
        let lines = vec![("Hello World hello".into(), vec![]), ("Olá café CAFÉ".into(), vec![])];
        assert_eq!(find_in_lines(&lines, "hello", false), vec![(0, 0..5), (0, 12..17)]);
        assert_eq!(find_in_lines(&lines, "hello", true), vec![(0, 12..17)]);
        assert_eq!(find_in_lines(&lines, "café", false).len(), 2);
    }
}

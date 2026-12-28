//! The right pane: the remote file tree, loaded one directory at a time, with live search
//! filtering, folder disclosure chevrons, loading indicators, and collapse-all. Its rows also
//! download and upload (see `transfers`): a button on hover, and files dropped on a folder.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, uniform_list, Context, Focusable, FontWeight, KeyDownEvent, ScrollStrategy, SharedString, UniformListScrollHandle,
    Window,
};
use rcd_core::protocol::Op;
use rcd_core::tools::{DirEntry, Outcome};

use crate::icons::{icon, Icon};
use crate::theme::{self, color};
use crate::ui::{icon_button, spinner, tab_stop, tooltip, Ellipsis as _};
use crate::workspace::{bar, Workspace};

pub struct Tree {
    pub root: String,
    windows: bool,
    children: HashMap<String, Result<Vec<DirEntry>, String>>,
    dirty: HashSet<String>,
    cached: Option<(String, Rc<Vec<RowKind>>)>,
    expanded: HashSet<String>,
    loading: HashSet<String>,
    pub selected: Option<String>,
    /// The row (see `RowKind::id`) the arrow keys are on: the one with `Workspace::tree_focus`.
    focused: Option<SharedString>,
    scroll: UniformListScrollHandle,
}

#[derive(Clone)]
enum RowKind {
    Entry {
        path: SharedString,
        name: SharedString,
        depth: usize,
        dir: bool,
        open: bool,
        loading: bool,
    },
    Failed {
        parent: String,
        error: String,
        depth: usize,
    },
    Empty {
        parent: String,
        depth: usize,
    },
}

impl RowKind {
    /// Also the ID of its element.
    fn id(&self) -> SharedString {
        match self {
            Self::Entry { path, .. } => path.clone(),
            Self::Failed { parent, .. } => format!("retry:{parent}").into(),
            Self::Empty { parent, .. } => format!("empty:{parent}").into(),
        }
    }
}

/// The row an arrow key goes to from row `ix`. "(pasta vazia)" is only a note.
fn next_row(rows: &[RowKind], ix: usize, back: bool) -> Option<usize> {
    let stop = |&i: &usize| !matches!(rows[i], RowKind::Empty { .. });
    if back {
        (0..ix.min(rows.len())).rev().find(stop)
    } else {
        (ix + 1..rows.len()).find(stop)
    }
}

impl Tree {
    pub fn new(root: String, windows: bool) -> Self {
        let mut expanded = HashSet::new();
        expanded.insert(root.clone());
        Self {
            root,
            windows,
            children: HashMap::new(),
            dirty: HashSet::new(),
            cached: None,
            expanded,
            loading: HashSet::new(),
            selected: None,
            focused: None,
            scroll: UniformListScrollHandle::new(),
        }
    }

    fn sep(&self) -> char {
        if self.windows {
            '\\'
        } else {
            '/'
        }
    }

    pub fn join(&self, dir: &str, name: &str) -> String {
        let sep = self.sep();
        if dir.ends_with(sep) {
            format!("{dir}{name}")
        } else {
            format!("{dir}{sep}{name}")
        }
    }

    /// A path as Claude wrote it (relative to the root, or absolute) as an absolute host path.
    pub fn absolute(&self, path: &str) -> String {
        let path = path.trim();
        let is_abs = path.starts_with('/') || path.starts_with('\\') || path.starts_with('~') || path.as_bytes().get(1) == Some(&b':');
        let joined = if is_abs {
            path.to_string()
        } else {
            self.join(&self.root, path.trim_start_matches("./").trim_start_matches(".\\"))
        };
        if self.windows {
            joined.replace('/', "\\")
        } else {
            joined
        }
    }

    /// For the breadcrumb: relative to the root when inside it.
    pub fn relative(&self, path: &str) -> String {
        let rel = path
            .strip_prefix(&self.root)
            .map(|r| r.trim_start_matches(['/', '\\']))
            .filter(|r| !r.is_empty());
        rel.unwrap_or(path).replace('\\', "/")
    }

    /// Opens `dir`; whether it still has to be loaded.
    pub fn expand(&mut self, dir: &str) -> bool {
        let opened = self.expanded.insert(dir.to_string());
        self.cached = None;
        opened || !matches!(self.children.get(dir), Some(Ok(_)))
    }

    /// The folder `path` is in (the root for anything at its top).
    pub fn parent_of(&self, path: &str) -> String {
        match path.trim_end_matches(['/', '\\']).rfind(['/', '\\']) {
            Some(0) => path[..1].to_string(),
            Some(i) if path[..i].ends_with(':') => path[..=i].to_string(),
            Some(i) => path[..i].to_string(),
            None => self.root.clone(),
        }
    }

    pub(crate) fn refresh_parent(&self, path: &str) -> String {
        let mut dir = self.parent_of(&self.absolute(path));
        while dir.starts_with(&self.root) && dir != self.root {
            if self.children.contains_key(&dir) || self.loading.contains(&dir) {
                return dir;
            }
            let parent = self.parent_of(&dir);
            if parent == dir {
                break;
            }
            dir = parent;
        }
        self.root.clone()
    }

    pub fn collapse_all(&mut self) {
        self.cached = None;
        self.expanded.clear();
        self.expanded.insert(self.root.clone());
    }

    fn visible(&self, dir: &str) -> bool {
        let mut path = dir;
        while self.expanded.contains(path) {
            if path == self.root {
                return true;
            }
            let split = path.rsplit_once(self.sep());
            let Some((prefix, name)) = split else { return false };
            let parent = if prefix == self.root.trim_end_matches(self.sep()) {
                self.root.as_str()
            } else {
                prefix
            };
            let Some(Ok(entries)) = self.children.get(parent) else {
                return false;
            };
            if parent == path || !entries.iter().any(|entry| entry.dir && entry.name == name) {
                return false;
            }
            path = parent;
        }
        false
    }

    fn ready(&mut self, shown: bool) -> Vec<String> {
        if !shown {
            return Vec::new();
        }
        let dirs: Vec<_> = self
            .dirty
            .iter()
            .filter(|dir| !self.loading.contains(*dir) && self.visible(dir))
            .cloned()
            .collect();
        for dir in &dirs {
            self.dirty.remove(dir);
            self.loading.insert(dir.clone());
            self.cached = None;
        }
        dirs
    }

    fn finish(&mut self, dir: String, outcome: Outcome) {
        self.loading.remove(&dir);
        self.cached = None;
        let entries = if outcome.ok {
            serde_json::from_str(&outcome.output).map_err(|e| format!("Resposta inválida ao listar a pasta: {e}"))
        } else {
            Err(outcome.output)
        };
        self.children.insert(dir, entries);
    }

    fn rows(&mut self, filter: &str) -> Rc<Vec<RowKind>> {
        if let Some((previous, rows)) = &self.cached {
            if previous == filter {
                return rows.clone();
            }
        }
        let mut out = Vec::new();
        self.push_rows(&self.root, 0, &filter.trim().to_lowercase(), &mut out);
        let rows = Rc::new(out);
        self.cached = Some((filter.to_string(), rows.clone()));
        rows
    }

    fn push_rows(&self, dir: &str, depth: usize, needle: &str, out: &mut Vec<RowKind>) {
        let filtered = !needle.is_empty();
        let entries = match self.children.get(dir) {
            Some(Ok(entries)) => entries,
            Some(Err(error)) if !self.loading.contains(dir) && self.visible(dir) => {
                out.push(RowKind::Failed {
                    parent: dir.to_string(),
                    error: error.clone(),
                    depth,
                });
                return;
            }
            _ => return,
        };
        if entries.is_empty() && !filtered && !self.loading.contains(dir) {
            out.push(RowKind::Empty {
                parent: dir.to_string(),
                depth,
            });
        }
        for e in entries {
            let path: SharedString = self.join(dir, &e.name).into();
            let open = e.dir && self.expanded.contains::<str>(&path);
            if !filtered || e.name.to_lowercase().contains(needle) {
                let name = if filtered { self.relative(&path) } else { e.name.clone() };
                out.push(RowKind::Entry {
                    path: path.clone(),
                    name: name.into(),
                    depth,
                    dir: e.dir,
                    open,
                    loading: e.dir && self.loading.contains::<str>(&path),
                });
            }
            if open || (filtered && e.dir) {
                self.push_rows(&path, if filtered { 0 } else { depth + 1 }, needle, out);
            }
        }
    }
}

fn file_icon_color(name: &str) -> u32 {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => theme::NUMBER,
        Some("js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs") => theme::YELLOW,
        Some("py" | "rb") => theme::GREEN,
        Some("json" | "toml" | "yml" | "yaml") => theme::PURPLE,
        Some("md" | "txt") => theme::ACCENT,
        Some("sh" | "bash" | "zsh" | "ps1") => theme::TYPE,
        _ => theme::MUTED,
    }
}

impl Workspace {
    pub fn load_dir(&mut self, dir: String, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            remote.tree.dirty.insert(dir);
        }
        self.flush_tree(cx);
    }

    pub(crate) fn flush_tree(&mut self, cx: &mut Context<Self>) {
        let shown = self.panels.files;
        let Some(remote) = self.remote_mut() else { return };
        let dirs = remote.tree.ready(shown);
        for path in dirs {
            let target = path.clone();
            self.call_remote(Op::ListEntries { path }, cx, move |this, reply, cx| {
                if let Some(remote) = this.remote_mut() {
                    remote.tree.finish(target, reply.outcome);
                    this.flush_tree(cx);
                }
            });
        }
    }

    pub fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let Some(remote) = self.remote_mut() else { return };
        let tree = &mut remote.tree;
        tree.dirty.extend(tree.children.keys().cloned());
        tree.dirty.extend(tree.expanded.iter().cloned());
        self.flush_tree(cx);
    }

    fn collapse_tree(&mut self, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            remote.tree.collapse_all();
        }
        cx.notify();
    }

    fn click_row(&mut self, path: String, dir: bool, cx: &mut Context<Self>) {
        let Some(remote) = self.remote_mut() else { return };
        if dir {
            let tree = &mut remote.tree;
            tree.cached = None;
            if !tree.expanded.remove(&path) {
                tree.expanded.insert(path.clone());
                if !matches!(tree.children.get(&path), Some(Ok(_))) && !tree.loading.contains(&path) {
                    tree.dirty.insert(path);
                }
                self.flush_tree(cx);
            }
            cx.notify();
        } else {
            self.open_file(&path, cx);
        }
    }

    /// Up and Down on row `ix`. Tab only reaches the rows on screen; this scrolls to the others.
    fn row_key(&mut self, ix: usize, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (back, strategy) = match event.keystroke.key.as_str() {
            "up" => (true, ScrollStrategy::Top),
            "down" => (false, ScrollStrategy::Bottom),
            _ => return,
        };
        if event.keystroke.modifiers.modified() {
            return;
        }
        let filter = self.tree_filter.read(cx).text().to_string();
        let Some(remote) = self.remote_mut() else { return };
        let rows = remote.tree.rows(&filter);
        if let Some(next) = next_row(&rows, ix, back) {
            remote.tree.focused = Some(rows[next].id());
            remote.tree.scroll.scroll_to_item(next, strategy);
            window.focus(&self.tree_focus);
            cx.notify();
        }
    }

    pub fn render_tree_pane(&mut self, width: gpui::Pixels, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = div().flex().flex_col().flex_none().w(width).h_full().bg(color(theme::BG));
        let filter_text = self.tree_filter.read(cx).text().to_string();
        let focused = self.tree_filter.focus_handle(cx).is_focused(window);
        let Some(remote) = self.remote_mut() else { return pane };
        let rows = remote.tree.rows(&filter_text);
        let root_loading = remote.tree.loading.contains(&remote.tree.root);

        let tree = &remote.tree;
        let root_name = tree
            .root
            .rsplit(['/', '\\'])
            .find(|s| !s.is_empty())
            .unwrap_or(&tree.root)
            .to_string();
        let root_path = tree.root.clone();
        let scroll = tree.scroll.clone();

        let no_matches = !filter_text.trim().is_empty() && rows.is_empty() && tree.loading.is_empty();

        let header = bar()
            .pl(px(12.))
            .pr(px(6.))
            .gap(px(2.))
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color(theme::TEXT_BRIGHT))
                    .child("Arquivos"),
            )
            .child(
                tab_stop(icon_button("upload-tree", Icon::Upload, false))
                    .tooltip(tooltip("Enviar arquivos para a pasta da sessão (ou arraste-os para uma pasta)"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(root) = this.remote().map(|r| r.tree.root.clone()) {
                            this.pick_upload(root, cx);
                        }
                    })),
            )
            .child(
                tab_stop(icon_button("collapse-tree", Icon::CollapseAll, false))
                    .tooltip(tooltip("Recolher todas as pastas"))
                    .on_click(cx.listener(|this, _, _, cx| this.collapse_tree(cx))),
            )
            .child(
                tab_stop(icon_button("refresh-tree", Icon::Refresh, false))
                    .tooltip(tooltip("Recarregar arquivos"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_tree(cx))),
            );

        let filter_bar = div()
            .flex()
            .flex_none()
            .items_center()
            .px(px(8.))
            .py(px(6.))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(
                div()
                    .id("tree-filter-box")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .w_full()
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(5.))
                    .bg(color(theme::ELEVATED))
                    .border_1()
                    .border_color(color(if focused { theme::FOCUS_BORDER } else { theme::BORDER_STRONG }))
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.tree_filter.update(cx, |f, _| f.focus(window))))
                    .child(icon(Icon::Search, color(theme::DIM)).size(px(12.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_size(theme::UI_SMALL)
                            .child(self.tree_filter.clone()),
                    )
                    .when(!filter_text.is_empty(), |d| {
                        d.child(
                            div()
                                .id("clear-tree-filter")
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(18.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .hover(|s| s.bg(color(theme::HOVER_STRONG)))
                                .active(|s| s.bg(color(theme::SELECTED)))
                                .tooltip(tooltip("Limpar filtro"))
                                .child(icon(Icon::Close, color(theme::MUTED)).size(px(11.)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.tree_filter.update(cx, |f, cx| f.set_text("", cx));
                                })),
                        )
                    }),
            );

        let transfers = self.render_transfers(cx);
        let drop_root = root_path.clone();
        let ws = cx.entity().downgrade();
        let list = uniform_list("tree-rows", rows.len(), move |range, _, cx| {
            ws.update(cx, |this, cx| {
                range.map(|ix| this.render_tree_row(ix, rows[ix].clone(), cx)).collect()
            })
            .unwrap_or_default()
        })
        .track_scroll(scroll)
        .flex_1()
        .min_h_0();

        pane.child(header)
            .child(filter_bar)
            .child(
                div()
                    .id("tree")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .py(px(4.))
                    .text_size(theme::UI_TEXT)
                    // Dropped anywhere else in the tree: into the session folder.
                    .drag_over::<gpui::ExternalPaths>(|style, _, _, _| {
                        style.bg(color(theme::HOVER)).border_1().border_color(color(theme::ACCENT))
                    })
                    .on_drop(cx.listener(move |this, paths: &gpui::ExternalPaths, _, cx| {
                        this.upload_to(drop_root.clone(), paths.paths().to_vec(), cx);
                    }))
                    .child(
                        div()
                            .id("tree-root")
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(theme::TREE_ROW)
                            .px(px(10.))
                            .tooltip(tooltip(root_path))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child(icon(Icon::FolderOpen, color(theme::ACCENT)).size(px(13.)))
                            .child(div().flex_1().min_w_0().ellipsis().child(root_name))
                            .when(root_loading, |d| d.child(spinner("root-load", px(11.), theme::ACCENT))),
                    )
                    .when(!no_matches, |d| d.child(list))
                    .when(no_matches, |d| {
                        d.child(
                            div()
                                .px(px(12.))
                                .py(px(12.))
                                .text_size(theme::UI_SMALL)
                                .text_color(color(theme::DIM))
                                .child("Nenhum arquivo carregado corresponde ao filtro."),
                        )
                    }),
            )
            .when_some(transfers, |pane, list| pane.child(list))
    }

    fn render_tree_row(&self, row_ix: usize, row: RowKind, cx: &mut Context<Self>) -> gpui::AnyElement {
        let id = row.id();
        let focused = self.remote().is_some_and(|r| r.tree.focused.as_ref() == Some(&id));
        let on_key = cx.listener(move |this, event: &KeyDownEvent, window, cx| this.row_key(row_ix, event, window, cx));
        match row {
            RowKind::Entry {
                path,
                name,
                depth,
                dir,
                open,
                loading,
            } => {
                let full_path: &str = &path;
                let selected = self.remote().and_then(|r| r.tree.selected.as_deref()) == Some(full_path);
                let click_path = path.clone();
                let tip_path = path.clone();
                let download_path = path.clone();
                // Dropped files go into the folder, or next to the file.
                let drop_path = path.clone();
                let upload_dir = path;
                let glyph = match (dir, open) {
                    (true, true) => Icon::FolderOpen,
                    (true, false) => Icon::Folder,
                    _ => Icon::File,
                };
                let icon_col = if dir {
                    if open {
                        theme::ACCENT
                    } else {
                        theme::MUTED
                    }
                } else {
                    file_icon_color(&name)
                };
                tab_stop(div().id(id))
                    .when(focused, |d| d.track_focus(&self.tree_focus))
                    .on_key_down(on_key)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(5.))
                    .h(theme::TREE_ROW)
                    .pl(px(8. + theme::TREE_INDENT * depth as f32))
                    .pr(px(8.))
                    .cursor_pointer()
                    .tooltip(tooltip(tip_path))
                    .when(selected, |d| {
                        d.bg(color(theme::SELECTED))
                            .text_color(color(theme::TEXT_BRIGHT))
                            .border_l_2()
                            .border_color(color(theme::ACCENT))
                    })
                    .when(!selected, |d| d.hover(|s| s.bg(color(theme::HOVER))))
                    .child(if dir {
                        if loading {
                            spinner(SharedString::from(format!("dir-load:{click_path}")), px(11.), theme::ACCENT).into_any_element()
                        } else {
                            icon(if open { Icon::ChevronDown } else { Icon::ChevronRight }, color(theme::DIM))
                                .size(px(11.))
                                .into_any_element()
                        }
                    } else {
                        div().w(px(11.)).flex_none().into_any_element()
                    })
                    .child(icon(glyph, color(icon_col)).size(px(13.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .ellipsis()
                            .text_color(color(if selected { theme::TEXT_BRIGHT } else { theme::TEXT }))
                            .child(name),
                    )
                    .group("tree-row")
                    .when(dir, |d| {
                        d.child(
                            row_action(("upload-row", row_ix), Icon::Upload)
                                .tooltip(tooltip("Enviar arquivos para esta pasta"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.pick_upload(upload_dir.to_string(), cx);
                                })),
                        )
                    })
                    .child(
                        row_action(("download-row", row_ix), Icon::Download)
                            .tooltip(tooltip(if dir {
                                "Baixar a pasta para Downloads"
                            } else {
                                "Baixar para Downloads"
                            }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.download_remote(download_path.to_string(), cx);
                            })),
                    )
                    .drag_over::<gpui::ExternalPaths>(|style, _, _, _| {
                        style.bg(color(theme::SELECTED)).border_1().border_color(color(theme::ACCENT))
                    })
                    .on_drop(cx.listener(move |this, paths: &gpui::ExternalPaths, _, cx| {
                        if let Some(remote) = this.remote() {
                            let target = if dir {
                                drop_path.to_string()
                            } else {
                                remote.tree.parent_of(&drop_path)
                            };
                            this.upload_to(target, paths.paths().to_vec(), cx);
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.click_row(click_path.to_string(), dir, cx)))
                    .into_any_element()
            }
            RowKind::Empty { depth, .. } => div()
                .id(id)
                .flex()
                .flex_none()
                .items_center()
                .h(theme::TREE_ROW)
                .pl(px(24. + theme::TREE_INDENT * depth as f32))
                .text_size(px(11.5))
                .italic()
                .text_color(color(theme::DIM))
                .child("(pasta vazia)")
                .into_any_element(),
            RowKind::Failed { parent, error, depth } => tab_stop(div().id(id))
                .when(focused, |d| d.track_focus(&self.tree_focus))
                .on_key_down(on_key)
                .flex()
                .items_center()
                .gap(px(5.))
                .h(theme::TREE_ROW)
                .pl(px(8. + theme::TREE_INDENT * depth as f32))
                .text_size(px(11.5))
                .text_color(color(theme::YELLOW))
                .cursor_pointer()
                .tooltip(tooltip(format!("{parent} — {error}")))
                .child(icon(Icon::Refresh, color(theme::YELLOW)).size(px(12.)))
                .child(div().flex_1().min_w_0().ellipsis().child(format!("Tentar de novo · {error}")))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(remote) = this.remote_mut() {
                        remote.tree.expand(&parent);
                    }
                    this.load_dir(parent.clone(), cx);
                    cx.notify();
                }))
                .into_any_element(),
        }
    }
}

/// A small button at the end of a row, shown while the row is hovered or the button focused.
/// Transparent and not `invisible`, which would take it out of the Tab order.
fn row_action(id: (&'static str, usize), glyph: Icon) -> gpui::Stateful<gpui::Div> {
    tab_stop(div().id(id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(20.))
        .rounded(px(4.))
        .cursor_pointer()
        .opacity(0.)
        .group_hover("tree-row", |s| s.opacity(1.))
        .hover(|s| s.bg(color(theme::HOVER_STRONG)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .child(icon(glyph, color(theme::MUTED)).size(px(12.)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_errors_are_retryable_and_distinct_from_empty() {
        let mut tree = Tree::new("/".into(), false);
        for failure in [Outcome::err("sem acesso"), Outcome::ok("inválido")] {
            tree.finish("/".into(), failure);
            assert!(matches!(tree.rows("").as_slice(), [RowKind::Failed { .. }]));
            assert!(matches!(tree.rows("filtro").as_slice(), [RowKind::Failed { .. }]));
            assert!(tree.expand("/"));
        }
        tree.finish("/".into(), Outcome::ok("[]"));
        assert!(matches!(tree.rows("").as_slice(), [RowKind::Empty { .. }]));
        tree.finish("/".into(), Outcome::ok(r#"[{"name":"src","dir":true}]"#));
        tree.expand("/src");
        tree.finish("/src".into(), Outcome::err("sem acesso"));
        assert!(matches!(tree.rows("")[1], RowKind::Failed { .. }));
        tree.collapse_all();
        assert!(tree.expand("/src"));
        tree.finish("/src".into(), Outcome::ok("[]"));
        assert!(matches!(tree.rows("")[1], RowKind::Empty { .. }));
    }

    #[test]
    fn refresh_waits_for_visibility_and_coalesces_in_flight_changes() {
        let mut tree = Tree::new("/".into(), false);
        tree.finish("/".into(), Outcome::ok(r#"[{"name":"src","dir":true}]"#));
        tree.expand("/src");
        assert_eq!(tree.refresh_parent("src/novo/arquivo"), "/");
        tree.dirty.insert("/src".into());
        assert!(tree.ready(false).is_empty());
        assert_eq!(tree.ready(true), ["/src"]);
        assert_eq!(tree.refresh_parent("src/novo/arquivo"), "/src");
        for _ in 0..10 {
            tree.dirty.insert("/src".into());
            assert!(tree.ready(true).is_empty());
        }
        tree.collapse_all();
        tree.finish("/src".into(), Outcome::ok("[]"));
        assert!(tree.ready(true).is_empty());
        tree.expand("/src");
        assert_eq!(tree.ready(true), ["/src"]);
        tree.finish("/src".into(), Outcome::ok("[]"));
        assert!(tree.ready(true).is_empty());
        tree.finish("/".into(), Outcome::ok("[]"));
        tree.dirty.insert("/src".into());
        assert!(tree.ready(true).is_empty());
    }

    #[test]
    fn rows_are_shared_until_structure_or_filter_changes() {
        let mut tree = Tree::new("/".into(), false);
        let entry = |name: String, dir: bool| DirEntry { name, dir };
        let dirs: Vec<_> = (0..20).map(|i| entry(i.to_string(), true)).collect();
        tree.finish("/".into(), Outcome::ok(serde_json::to_string(&dirs).unwrap()));
        let files: Vec<_> = (0..500).map(|i| entry(format!("f{i}"), false)).collect();
        let listing = serde_json::to_string(&files).unwrap();
        for i in 0..20 {
            let dir = format!("/{i}");
            tree.expand(&dir);
            tree.finish(dir, Outcome::ok(listing.clone()));
        }
        let rows = tree.rows("");
        assert_eq!(rows.len(), 10_020);
        assert!(Rc::ptr_eq(&rows, &tree.rows("")));
        tree.collapse_all();
        assert_eq!(tree.rows("").len(), 20);
        assert_eq!(tree.rows("F499").len(), 20);
        assert!(tree.rows("missing").is_empty());
    }

    #[test]
    fn arrows_reach_every_row_but_the_notes_in_both_directions() {
        let mut tree = Tree::new("/".into(), false);
        let dirs = r#"[{"name":"cheia","dir":true},{"name":"falha","dir":true},{"name":"vazia","dir":true},{"name":"z","dir":false}]"#;
        tree.finish("/".into(), Outcome::ok(dirs));
        for dir in ["/cheia", "/falha", "/vazia"] {
            tree.expand(dir);
        }
        let files: Vec<_> = (0..500).map(|i| format!(r#"{{"name":"f{i}","dir":false}}"#)).collect();
        tree.finish("/cheia".into(), Outcome::ok(format!("[{}]", files.join(","))));
        tree.finish("/falha".into(), Outcome::err("sem acesso"));
        tree.finish("/vazia".into(), Outcome::ok("[]"));
        let rows = tree.rows("");
        assert!(matches!(rows[504], RowKind::Empty { .. }));

        let down: Vec<_> = std::iter::successors(Some(0), |&ix| next_row(&rows, ix, false)).collect();
        assert_eq!(down, (0..rows.len()).filter(|&ix| ix != 504).collect::<Vec<_>>());
        let last = rows.len() - 1;
        let mut up: Vec<_> = std::iter::successors(Some(last), |&ix| next_row(&rows, ix, true)).collect();
        up.reverse();
        assert_eq!(up, down);
        // The folder and its error are different rows.
        let ids: HashSet<_> = rows.iter().map(|row| row.id().to_string()).collect();
        assert_eq!(ids.len(), rows.len());
        // The list may have shrunk since the row was drawn.
        assert_eq!(next_row(&rows[..2], 9, false), None);
        assert_eq!(next_row(&rows[..2], 9, true), Some(1));
        assert_eq!(next_row(&[], 0, false), None);
    }

    #[test]
    fn parents_of_paths_on_either_os() {
        let unix = Tree::new("/home/u/proj".into(), false);
        assert_eq!(unix.parent_of("/home/u/proj/src/main.rs"), "/home/u/proj/src");
        assert_eq!(unix.parent_of("/etc"), "/");
        let windows = Tree::new("C:\\work".into(), true);
        assert_eq!(windows.parent_of("C:\\work\\a.txt"), "C:\\work");
        assert_eq!(windows.parent_of("C:\\a.txt"), "C:\\");
        assert_eq!(windows.parent_of("a.txt"), "C:\\work");
    }
}

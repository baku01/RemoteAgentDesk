//! Saved conversations (`rcd_core::history`) in the window: the list on the home screen,
//! reading one there, and continuing it on its computer. Also the images attached to a prompt
//! (pasted, dropped or picked), prepared by `rcd_core::images` before they are shown.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, PathPromptOptions, SharedString, WeakEntity, Window};
use rcd_core::agent::models;
use rcd_core::history::snapshot::{self, Conversation};
use rcd_core::history::{self, SessionMeta};
use rcd_core::images;
use rcd_core::protocol::Image;

use crate::icons::{icon, Icon};
use crate::theme::{self, color};
use crate::thread::{author_label, render_item, Thread, ThreadItem};
use crate::ui::{action_button, icon_button, spinner, tooltip, ButtonVariant, Ellipsis as _};
use crate::workspace::{bar, header_button, ConnectState, Workspace};

/// As many as Claude Desktop takes in one message; more and the API's per-image limits tighten.
const MAX_ATTACHMENTS: usize = 20;
/// Saved conversations listed before "Mostrar todas".
const SESSIONS_SHOWN: usize = 6;
/// The saved conversation's column, for lines short enough to read.
const HISTORY_MAX_WIDTH: f32 = 880.;
/// Space on each side of that column.
const HISTORY_GUTTER: f32 = 18.;

/// A saved conversation open for reading on the home screen.
pub struct HistoryView {
    pub meta: SessionMeta,
    pub thread: Thread,
}

/// An image attached to the next prompt.
#[derive(Clone)]
pub struct Attachment {
    pub name: String,
    /// What the model gets.
    pub image: Image,
    /// What the composer and the thread show (the same bytes).
    pub preview: Arc<gpui::Image>,
    /// `PNG, 1920x1080`, and how it was sent if that changed.
    pub summary: String,
}

/// An API image as GPUI shows it; `None` for a format GPUI cannot draw.
pub fn preview(image: &Image) -> Option<Arc<gpui::Image>> {
    let format = gpui::ImageFormat::from_mime_type(&image.media_type)?;
    Some(Arc::new(gpui::Image::from_bytes(format, image.bytes()?)))
}

struct Transcript {
    /// With who answered in that part of the conversation.
    entries: Vec<(SharedString, history::Entry)>,
    pictures: Vec<(usize, Vec<Arc<gpui::Image>>)>,
}

impl Transcript {
    fn prepare(conversation: &Conversation) -> Self {
        let mut entries = Vec::new();
        for (author, stretch) in conversation.stretches() {
            let author = author_label(author.backend, &models::name(&author.model));
            entries.extend(stretch.into_iter().map(|entry| (author.clone(), entry)));
        }
        let mut pictures = Vec::new();
        for (ix, (_, entry)) in entries.iter_mut().enumerate() {
            let images: Vec<_> = match entry {
                history::Entry::User { images, .. } => images.drain(..).filter_map(|image| preview(&image)).collect(),
                history::Entry::Tool { result: Some(result), .. } => {
                    let image = result.image.take();
                    image.as_ref().and_then(preview).into_iter().collect()
                }
                _ => continue,
            };
            if !images.is_empty() {
                pictures.push((ix, images));
            }
        }
        Self { entries, pictures }
    }

    fn into_thread(self) -> Thread {
        // ListState belongs to the window. The heavy image decoding is already done.
        let mut thread = Thread::from_transcript(self.entries);
        for (ix, mut pictures) in self.pictures {
            thread.update(ix, |item| match item {
                ThreadItem::User { images, .. } => *images = pictures,
                ThreadItem::Tool { image, .. } => *image = pictures.pop(),
                _ => {}
            });
        }
        thread
    }
}

enum Source {
    File(PathBuf),
    Bytes(Vec<u8>),
}

impl Workspace {
    // -----------------------------------------------------------------------------------------
    // Attachments

    pub fn attach_clipboard_image(&mut self, image: gpui::Image, cx: &mut Context<Self>) {
        self.prepare_attachments(vec![("Imagem colada".into(), Source::Bytes(image.bytes))], cx);
    }

    pub fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let items = paths
            .into_iter()
            .filter(|p| !p.is_dir())
            .map(|p| {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "imagem".into());
                (name, Source::File(p))
            })
            .collect();
        self.prepare_attachments(items, cx);
    }

    pub fn pick_attachments(&mut self, cx: &mut Context<Self>) {
        let connection = self.connection;
        let conversation = self.conversation;
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Anexar".into()),
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                let _ = this.update(cx, |this, cx| {
                    if this.connection == connection && this.conversation == conversation {
                        this.attach_paths(paths, cx);
                    }
                });
            }
        })
        .detach();
    }

    pub fn remove_attachment(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.attachments.len() {
            self.attachments.remove(ix);
        }
        cx.notify();
    }

    /// Decodes, scales and encodes off the window's thread; a large photo takes a moment.
    fn prepare_attachments(&mut self, mut items: Vec<(String, Source)>, cx: &mut Context<Self>) {
        if items.is_empty() || self.remote().is_none_or(|r| r.closed.is_some()) {
            return;
        }
        let room = MAX_ATTACHMENTS.saturating_sub(self.attachments.len() + self.attaching);
        if items.len() > room {
            self.show_toast(format!("No máximo {MAX_ATTACHMENTS} imagens por mensagem"), theme::YELLOW, cx);
            items.truncate(room);
            if items.is_empty() {
                return;
            }
        }
        let count = items.len();
        let connection = self.connection;
        let conversation = self.conversation;
        self.attaching += count;
        let work = self.rt.spawn_blocking(move || {
            items
                .into_iter()
                .map(|(name, source)| -> Result<(String, Image, String), String> {
                    let bytes = match source {
                        Source::Bytes(bytes) => bytes,
                        Source::File(path) => read_image_file(&path)?,
                    };
                    let prepared = images::prepare(&bytes).map_err(|e| format!("{name}: {e:#}"))?;
                    let mut summary = format!("{}, {}x{}", prepared.source_format, prepared.original.0, prepared.original.1);
                    if prepared.sent != prepared.original {
                        summary.push_str(&format!(" → {}x{}", prepared.sent.0, prepared.sent.1));
                    }
                    Ok((name, prepared.image, summary))
                })
                .collect::<Vec<Result<(String, Image, String), String>>>()
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let results = work.await.unwrap_or_else(|e| vec![Err(e.to_string())]);
            let _ = this.update(cx, |this, cx| {
                if this.connection != connection || this.conversation != conversation {
                    return;
                }
                this.attaching = this.attaching.saturating_sub(count);
                let mut failed = None;
                for result in results {
                    match result.and_then(|(name, image, summary)| {
                        let preview = preview(&image).ok_or_else(|| format!("{name}: formato que não dá para mostrar"))?;
                        Ok(Attachment {
                            name,
                            image,
                            preview,
                            summary,
                        })
                    }) {
                        Ok(attachment) => this.attachments.push(attachment),
                        Err(e) => failed = Some(e),
                    }
                }
                if let Some(e) = failed {
                    this.show_toast(format!("Não foi possível anexar {e}"), theme::RED, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The attached images over the message box, each with a button to take it off.
    pub fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() && self.attaching == 0 {
            return None;
        }
        let chips = self.attachments.iter().enumerate().map(|(ix, a)| {
            let picture = a.preview.clone();
            let caption: SharedString = format!("{} · {}", a.name, a.summary).into();
            div()
                .id(("attachment", ix))
                .flex()
                .items_center()
                .gap(px(8.))
                .max_w(px(260.))
                .pl(px(4.))
                .pr(px(2.))
                .py(px(4.))
                .rounded(px(7.))
                .bg(color(theme::BG))
                .border_1()
                .border_color(color(theme::BORDER))
                .child(
                    div()
                        .id(("attachment-thumb", ix))
                        .flex_none()
                        .size(px(40.))
                        .rounded(px(5.))
                        .overflow_hidden()
                        .cursor_pointer()
                        .tooltip(tooltip("Clique para ampliar"))
                        .on_click(cx.listener({
                            let picture = picture.clone();
                            let caption = caption.clone();
                            move |this, _, _, cx| this.open_lightbox(picture.clone(), caption.clone(), cx)
                        }))
                        .child(gpui::img(picture).size_full().object_fit(gpui::ObjectFit::Cover)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .ellipsis()
                                .text_size(px(12.))
                                .text_color(color(theme::TEXT_BRIGHT))
                                .child(a.name.clone()),
                        )
                        .child(
                            div()
                                .ellipsis()
                                .text_size(px(11.))
                                .text_color(color(theme::DIM))
                                .child(a.summary.clone()),
                        ),
                )
                .child(
                    icon_button(("remove-attachment", ix), Icon::Close, false)
                        .tooltip(tooltip("Remover"))
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_attachment(ix, cx))),
                )
        });
        Some(
            div()
                .id("composer-attachments")
                .flex()
                .flex_wrap()
                .gap(px(6.))
                .max_h(px(116.))
                .overflow_y_scroll()
                .children(chips)
                .when(self.attaching > 0, |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(10.))
                            .h(px(50.))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(color(theme::BORDER))
                            .text_size(px(12.))
                            .text_color(color(theme::MUTED))
                            .child(spinner("attaching", px(12.), theme::ACCENT))
                            .child("Preparando imagem…"),
                    )
                })
                .into_any_element(),
        )
    }

    // -----------------------------------------------------------------------------------------
    // Saved conversations

    pub(crate) fn list_saved_sessions(&mut self, cx: &mut Context<Self>) {
        let listing = self.rt.spawn_blocking(history::list);
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            if let Ok(mut sessions) = listing.await {
                let _ = this.update(cx, |this, cx| {
                    sessions.retain(|m| !this.saved_sessions.iter().any(|saved| saved.id == m.id));
                    this.saved_sessions.extend(sessions);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn on_saved(&mut self, title: &str, result: Result<SessionMeta, String>, current: bool, cx: &mut Context<Self>) {
        match result {
            Ok(meta) => {
                if current {
                    if let Some(remote) = self.remote_mut() {
                        remote.session_id = Some(meta.id.clone());
                    }
                }
                self.saved_sessions.retain(|m| m.id != meta.id);
                self.saved_sessions.insert(0, meta);
            }
            Err(e) => self.show_toast(format!("Não foi possível salvar a conversa “{title}”: {e}"), theme::RED, cx),
        }
    }

    pub fn open_saved_session(&mut self, id: &str, cx: &mut Context<Self>) {
        self.load_conversation(id, None, cx);
    }

    pub(crate) fn restore_session(&mut self, host_id: &str, id: &str, cx: &mut Context<Self>) {
        let Some(remote) = self.remote_mut() else { return };
        if remote.info.id != host_id {
            return;
        }
        remote.restoring = true;
        remote.running = true;
        self.load_conversation(id, Some(host_id.to_string()), cx);
    }

    fn load_conversation(&mut self, id: &str, host: Option<String>, cx: &mut Context<Self>) {
        let id = id.to_string();
        let request = self.history_request.advance();
        let connection = self.connection;
        let conversation = self.conversation;
        let resume = host.is_some();
        let load = self.rt.spawn_blocking(move || {
            let conversation = snapshot::open_in(&history::dir()?, &id)?;
            let meta = conversation.index.meta.clone();
            if meta.id != id || host.is_some_and(|host| host != meta.host_id) {
                anyhow::bail!("a conversa não corresponde ao pedido");
            }
            let transcript = Transcript::prepare(&conversation);
            Ok::<_, anyhow::Error>((meta, transcript, resume.then(|| Box::new(conversation))))
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let loaded = load.await.map_err(anyhow::Error::from).and_then(|result| result);
            let _ = this.update(cx, |this, cx| {
                if this.history_request != request || this.connection != connection || this.conversation != conversation {
                    return;
                }
                if resume && this.remote().is_none_or(|r| !r.restoring || r.closed.is_some()) {
                    return;
                }
                match loaded {
                    Ok((_, transcript, Some(saved))) => this.restore_agent(saved, transcript.into_thread(), cx),
                    Ok((meta, transcript, None)) => {
                        if !this.saved_sessions.iter().any(|m| m.id == meta.id) {
                            return;
                        }
                        this.history_view = Some(HistoryView {
                            meta,
                            thread: transcript.into_thread(),
                        });
                    }
                    Err(e) => {
                        if let Some(remote) = this.remote_mut() {
                            remote.restoring = false;
                            remote.running = false;
                        }
                        this.show_toast(format!("Não foi possível abrir a conversa: {e:#}"), theme::RED, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn close_saved_session(&mut self, cx: &mut Context<Self>) {
        self.history_request.advance();
        self.history_view = None;
        self.selection.update(cx, |s, cx| s.clear(cx));
        cx.notify();
    }

    pub fn delete_saved_session(&mut self, id: &str, cx: &mut Context<Self>) {
        self.history_request.advance();
        let id = id.to_string();
        let connection = self.connection;
        let delete = self.rt.spawn_blocking(move || history::delete(&id).map(|()| id));
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = delete.await.map_err(anyhow::Error::from).and_then(|result| result);
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(id) => {
                        this.saved_sessions.retain(|m| m.id != id);
                        if this.connection == connection {
                            if this.history_view.as_ref().is_some_and(|v| v.meta.id == id) {
                                this.history_view = None;
                            }
                            this.show_toast("Conversa apagada", theme::ACCENT, cx);
                        }
                    }
                    Err(e) if this.connection == connection => {
                        this.show_toast(format!("Não foi possível apagar a conversa: {e:#}"), theme::RED, cx);
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Connects to the conversation's computer; once accepted, the conversation continues there
    /// (`Workspace::restore_session`).
    pub fn resume_saved_session(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host_id) = self.saved_sessions.iter().find(|m| m.id == id).map(|m| m.host_id.clone()) else {
            return;
        };
        // Back on the home screen, which shows the connection's progress, its verification code
        // and any error.
        self.history_view = None;
        self.connect_to_id(&host_id, window, cx);
        // Only if that started a connection (not when the ID was refused).
        if matches!(self.connect, ConnectState::Connecting { .. }) {
            self.resume_after_connect = Some((host_id, id.to_string()));
        }
        cx.notify();
    }

    /// The home screen's list of saved conversations.
    pub fn render_saved_sessions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connecting = matches!(self.connect, ConnectState::Connecting { .. });
        let now = history::now();
        let total = self.saved_sessions.len();
        let shown = if self.show_all_sessions { total } else { total.min(SESSIONS_SHOWN) };
        let rows = self.saved_sessions.iter().take(shown).enumerate().map(|(i, meta)| {
            let open_id = meta.id.clone();
            let resume_id = meta.id.clone();
            let delete_id = meta.id.clone();
            let turns = match meta.turns {
                1 => "1 mensagem".to_string(),
                n => format!("{n} mensagens"),
            };
            div()
                .id(("saved-session", i))
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(7.))
                .bg(color(theme::BG))
                .border_1()
                .border_color(color(theme::BORDER))
                .cursor_pointer()
                .hover(|s| s.bg(color(theme::HOVER)).border_color(color(theme::BORDER_STRONG)))
                .active(|s| s.bg(color(theme::SELECTED)))
                .tooltip(tooltip("Ver a conversa"))
                .on_click(cx.listener(move |this, _, _, cx| this.open_saved_session(&open_id, cx)))
                .child(icon(Icon::History, color(theme::ACCENT)).size(px(15.)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .ellipsis()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(color(theme::TEXT_BRIGHT))
                                .child(meta.title.clone()),
                        )
                        .child(div().ellipsis().text_size(px(11.)).text_color(color(theme::DIM)).child(format!(
                            "{} · {turns} · {}{}",
                            meta.host_name,
                            when_label(meta.updated_at, now),
                            model_label(meta)
                        ))),
                )
                .when(!connecting, |d| {
                    d.child(
                        icon_button(("resume-session", i), Icon::Plug, false)
                            .tooltip(tooltip("Retomar: conecta ao computador e continua esta conversa"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.resume_saved_session(&resume_id, window, cx);
                            })),
                    )
                })
                .child(
                    icon_button(("delete-session", i), Icon::Trash, false)
                        .tooltip(tooltip("Apagar esta conversa"))
                        .hover(|s| s.bg(color(theme::REMOVED_BG)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.delete_saved_session(&delete_id, cx);
                        })),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(18.))
            .rounded(px(10.))
            .bg(color(theme::BAR))
            .border_1()
            .border_color(color(theme::BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(icon(Icon::History, color(theme::MUTED)).size(px(14.)))
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child("Conversas salvas"),
                    )
                    .child(
                        div()
                            .ml(px(2.))
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(color(theme::BG))
                            .text_size(px(11.))
                            .text_color(color(theme::MUTED))
                            .child(total.to_string()),
                    ),
            )
            .child(div().flex().flex_col().gap(px(6.)).children(rows))
            .when(total > SESSIONS_SHOWN, |d| {
                let all = self.show_all_sessions;
                d.child(
                    action_button(
                        "toggle-all-sessions",
                        Some(if all { Icon::ChevronUp } else { Icon::ChevronDown }),
                        if all {
                            "Mostrar menos".to_string()
                        } else {
                            format!("Mostrar todas ({total})")
                        },
                        ButtonVariant::Secondary,
                    )
                    .w_full()
                    .h(px(28.))
                    .bg(color(theme::BG))
                    .border_color(color(theme::BORDER))
                    .text_size(theme::UI_SMALL)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_all_sessions = !this.show_all_sessions;
                        cx.notify();
                    })),
                )
            })
    }

    /// A saved conversation, read only, in place of the home screen; "Retomar" continues it.
    pub fn render_history_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(view) = &self.history_view else {
            return div().into_any_element();
        };
        let connecting = matches!(self.connect, ConnectState::Connecting { .. });
        let meta = &view.meta;
        let id = meta.id.clone();
        let subtitle = format!(
            "{} ({}) · {} · {}{}",
            meta.host_name,
            meta.host_os,
            rcd_core::identity::format_id(&meta.host_id),
            when_label(meta.updated_at, history::now()),
            model_label(meta)
        );
        // Lined up with the conversation's column below it.
        let header_row = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .w_full()
            .max_w(px(HISTORY_MAX_WIDTH + 2. * HISTORY_GUTTER))
            .child(
                header_button("history-back", Icon::ChevronLeft, "Voltar")
                    .tooltip(tooltip("Voltar para a tela inicial"))
                    .on_click(cx.listener(|this, _, _, cx| this.close_saved_session(cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .ellipsis()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child(meta.title.clone()),
                    )
                    .child(div().ellipsis().text_size(px(11.)).text_color(color(theme::DIM)).child(subtitle)),
            )
            .child(if connecting {
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(12.))
                    .text_color(color(theme::MUTED))
                    .child(spinner("history-connecting", px(12.), theme::ACCENT))
                    .child("Conectando…")
                    .into_any_element()
            } else {
                action_button("history-resume", Some(Icon::Plug), "Retomar", ButtonVariant::Primary)
                    .tooltip(tooltip("Conectar a este computador e continuar a conversa"))
                    .on_click(cx.listener(move |this, _, window, cx| this.resume_saved_session(&id, window, cx)))
                    .into_any_element()
            });
        let header = bar().h(px(52.)).justify_center().px(px(12.)).child(header_row);

        let this = cx.entity().downgrade();
        let selection = self.selection.clone();
        let items = gpui::list(view.thread.list_state(), move |ix, _, cx| {
            let Some(workspace) = this.upgrade() else {
                return div().into_any_element();
            };
            let ws = workspace.read(cx);
            match ws.history_view.as_ref().and_then(|v| v.thread.item(ix)) {
                // A readable column, centered, instead of lines as wide as the window.
                // Block layout on purpose: a list item's root fills the list's width only as a
                // block (as a flex row GPUI sizes it to its content), and auto margins then
                // center the capped column.
                Some(item) => div()
                    .px(px(HISTORY_GUTTER))
                    .pt(px(if ix == 0 { 16. } else { 6. }))
                    .pb(px(8.))
                    .child(
                        div()
                            .max_w(px(HISTORY_MAX_WIDTH))
                            .mx_auto()
                            .child(render_item(ix, item, &this, &selection)),
                    )
                    .into_any_element(),
                None => div().into_any_element(),
            }
        })
        .size_full();

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .bg(color(theme::BG))
            .child(header)
            .child(div().flex_1().min_h_0().child(items))
            .into_any_element()
    }
}

/// An image file to attach, or why not.
fn read_image_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let size = std::fs::metadata(path).map_err(|e| format!("{name}: {e}"))?.len();
    if size > images::MAX_FILE_BYTES {
        return Err(format!(
            "{name}: grande demais ({}; o limite é {})",
            images::size_label(size as usize),
            images::size_label(images::MAX_FILE_BYTES as usize)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{name}: {e}"))?;
    if images::sniff(&bytes).is_none() {
        return Err(format!("{name}: não é uma imagem (PNG, JPEG, GIF, WebP, BMP ou TIFF)"));
    }
    Ok(bytes)
}

/// ` · Opus 5.5`: tells a conversation from its copy with another service.
fn model_label(meta: &SessionMeta) -> String {
    match meta.model.as_str() {
        "" => String::new(),
        model => format!(" · {}", models::name(model)),
    }
}

/// `agora`, `há 5 min`, `há 3 h`, `ontem`, `há 4 dias`, `há 2 semanas`, `há 3 meses`.
fn when_label(then: u64, now: u64) -> String {
    let secs = now.saturating_sub(then);
    let (min, hour, day) = (60, 3600, 86_400);
    match secs {
        s if s < min => "agora".into(),
        s if s < hour => format!("há {} min", s / min),
        s if s < day => format!("há {} h", s / hour),
        s if s < 2 * day => "ontem".into(),
        s if s < 14 * day => format!("há {} dias", s / day),
        s if s < 60 * day => format!("há {} semanas", s / (7 * day)),
        s if s < 365 * day => format!("há {} meses", s / (30 * day)),
        s => match s / (365 * day) {
            1 => "há 1 ano".into(),
            n => format!("há {n} anos"),
        },
    }
}

#[cfg(test)]
mod tests {
    use rcd_core::agent::Backend;
    use rcd_core::history::snapshot::Index;

    use super::*;

    #[test]
    fn transcript_prepares_images_before_building_the_list() {
        let host = rcd_core::protocol::HostInfo {
            id: "123456789".into(),
            name: "pc".into(),
            os: "Windows".into(),
            root: "C:\\".into(),
            shell: "powershell".into(),
            screen: false,
        };
        let messages = vec![
            serde_json::json!({"role":"user","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"YWJj"}},
                {"type":"text","text":"olá"}
            ]}),
            serde_json::json!({"role":"assistant","content":"resposta"}),
            serde_json::json!({"role":"assistant","content":[{"type":"tool_use","id":"a","name":"read","input":{}}]}),
            serde_json::json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":"a","content":[
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":"ZGVm"}}
                ]}
            ]}),
        ];
        let mut index = Index::new(SessionMeta::new(&host, "olá", 1, "m"), Backend::Anthropic, None);
        index.answered_by(0, Backend::Anthropic, "claude-opus-5-5");
        let transcript = Transcript::prepare(&Conversation {
            index,
            messages,
            native: None,
            recovered: false,
        });
        assert_eq!(transcript.pictures[0].1[0].bytes.as_slice(), b"abc");
        assert_eq!(transcript.pictures[1].1[0].bytes.as_slice(), b"def");
        let (_, first) = &transcript.entries[0];
        assert!(matches!(first, history::Entry::User { images, .. } if images.is_empty()));
        let thread = transcript.into_thread();
        assert!(matches!(thread.item(0), Some(ThreadItem::User { images, .. }) if images.len() == 1));
        let Some(ThreadItem::Assistant { text, author }) = thread.item(1) else {
            panic!("no answer");
        };
        assert_eq!((text.as_str(), author.as_ref()), ("resposta", "Claude · Opus 5.5"));
        assert!(matches!(thread.item(2), Some(ThreadItem::Tool { image: Some(_), .. })));
    }

    #[test]
    fn dates_read_relative_to_now() {
        let now = 100_000_000;
        assert_eq!(when_label(now, now), "agora");
        assert_eq!(when_label(now - 5 * 60, now), "há 5 min");
        assert_eq!(when_label(now - 3 * 3600, now), "há 3 h");
        assert_eq!(when_label(now - 30 * 3600, now), "ontem");
        assert_eq!(when_label(now - 4 * 86_400, now), "há 4 dias");
        assert_eq!(when_label(now - 15 * 86_400, now), "há 2 semanas");
        assert_eq!(when_label(now - 95 * 86_400, now), "há 3 meses");
        assert_eq!(when_label(now - 400 * 86_400, now), "há 1 ano");
        // A clock that went backwards is "now", not a panic.
        assert_eq!(when_label(now + 50, now), "agora");
    }
}

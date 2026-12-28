//! The window: thread pane (the conversation, or the home dashboard), editor pane (remote files and the
//! terminal), and the remote file tree, with resizable split panes. This module owns the state
//! and the bridge between the Tokio side (host, session, agent) and GPUI.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    actions, div, prelude::*, px, Animation, AnimationExt as _, App, AsyncWindowContext, ClipboardItem, Context, CursorStyle, Entity,
    FocusHandle, Focusable, FontWeight, MouseButton, MouseMoveEvent, Pixels, SharedString, Subscription, Task, WeakEntity, Window,
};
use rcd_core::agent::codex::Account;
use rcd_core::agent::models::{self, ModelInfo};
use rcd_core::agent::secrets::{OpenAiKey, SystemVault, Vault, VaultError};
use rcd_core::agent::{self, AgentConfig, AgentEvent, Backend, ClaudeSettings, Target, Usage};
use rcd_core::chat::Chat;
use rcd_core::controller::{self, ConnectStatus, RemoteSession, SessionEvent};
use rcd_core::history::snapshot::{Conversation, Resume};
use rcd_core::history::{self, SessionMeta};
use rcd_core::host::{self, Activity, ConnectionRequest, HostConfig, HostEvent, HostHandle};
use rcd_core::identity::{self, recent_hosts, Identity};
use rcd_core::net::{NetConfig, NetStatus, Node, PathKind};
use rcd_core::protocol::{Access, HostInfo, Image, Op, DEFAULT_PORT, DISCOVERY_PORT};
use rcd_core::tools::{Outcome, Reply};
use tokio::sync::{mpsc, watch};

use crate::codex::{sentence, CodexLogin};
use crate::editor::{EditorCloseFind, EditorCloseTab, EditorFind, FindState, Tab};
use crate::icons::{icon, Icon};
use crate::menus::{ToggleEditor, ToggleFiles};
use crate::selectable_text::TextSelection;
use crate::sessions::Attachment;
use crate::terminal_view::TerminalView;
use crate::text_field::{TextField, TextFieldEvent};
use crate::theme::{self, color};
use crate::thread::{Thread, ThreadItem, ToolState};
use crate::tree::Tree;
use crate::ui::{action_button, enter, icon_button, toast, tooltip, ButtonVariant, Ellipsis as _, ENTER};

actions!(workspace, [OpenTerminal]);

pub enum UpdateState {
    None,
    Available(rcd_core::update::Release),
    Installing(String),
    /// Installed; takes effect after a restart.
    Ready(String),
    Failed(String),
}

const UPDATE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// `models` with `id` among them.
fn with_model(mut models: Vec<ModelInfo>, id: &str) -> Vec<ModelInfo> {
    if !models.iter().any(|m| m.id == id) {
        models.insert(0, ModelInfo::unlisted(id));
    }
    models
}

/// Told when a saved conversation is taken up again, before anything is sent.
fn restored_notice(saved: &Conversation, backend: Backend, host: &HostInfo) -> String {
    let mut text = format!("Conversa retomada: {}", saved.index.meta.title);
    if saved.recovered {
        text.push_str(". A última parte salva não pôde ser lida: ela continua do trecho anterior.");
    }
    match saved.resume(backend, host) {
        Resume::Copy { clean: true } => text
            .push_str(". A pasta de trabalho do computador remoto mudou: a próxima mensagem começa uma conversa nova, sem este histórico."),
        Resume::Copy { clean: false } => {
            text.push_str(&format!(". A próxima mensagem continua n{}, em uma cópia.", backend.service()));
        }
        Resume::Continue { .. } | Resume::Reconstruct { .. } | Resume::ConfirmLegacy => {}
    }
    text
}

const HOST_LOG_LIMIT: usize = 500;
const PROMPT_HISTORY_LIMIT: usize = 60;
/// How long a toast stays on screen, if its message is short (see `toast_time`).
const TOAST_TIME: Duration = Duration::from_millis(2100);
/// How long quitting waits for the turn under way to stop and be saved. The Codex CLI's processes
/// have a limit of their own after that (see `codex::quit`).
const SAVE_WAIT: Duration = Duration::from_secs(3);
/// Enter and Space decide nothing, and Tab chooses nothing, this soon after a request shows up or a
/// key is typed: they were probably meant for the field the person was typing in.
const APPROVAL_GUARD: Duration = Duration::from_secs(1);
/// What accepting allows. The click is the only thing asked of the person, so it says everything.
const APPROVAL_TERMS: &str = "Se você aceitar, essa pessoa e a IA poderão ver e alterar arquivos, executar comandos, ver a tela \
                              e usar o mouse e o teclado, até a sessão ser encerrada. Você pode encerrar quando quiser.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResizeTarget {
    ThreadEditor,
    EditorTree,
}

struct ResizeDrag {
    target: ResizeTarget,
    start_x: Pixels,
    start_value: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Approval {
    #[default]
    Reject,
    Accept,
}

impl Approval {
    /// What `event` decides at `now`, or the button it chooses. The guard counts from `since`: when
    /// the request appeared or, if later, the last key typed. Whoever types is not answering, so
    /// typing also goes back to Reject; a Tab held down counts as typing. The arrows do nothing.
    fn press(&mut self, event: &gpui::KeyDownEvent, since: &mut Instant, now: Instant) -> Option<Self> {
        let idle = now.saturating_duration_since(*since);
        let decided = self.activation(event, idle);
        if decided.is_some() {
            return decided;
        }
        let mods = &event.keystroke.modifiers;
        let chooses = !event.is_held && !mods.control && !mods.platform && !mods.alt;
        match event.keystroke.key.as_str() {
            "tab" if chooses && idle >= APPROVAL_GUARD => *self = self.other(),
            "tab" if chooses => {}
            "up" | "down" | "left" | "right" => {}
            _ => {
                *self = Self::Reject;
                *since = now;
            }
        }
        None
    }

    /// What `event` decides, `idle` after the guard started.
    fn activation(self, event: &gpui::KeyDownEvent, idle: Duration) -> Option<Self> {
        let key = &event.keystroke;
        let mods = &key.modifiers;
        if event.is_held {
            return None;
        }
        match key.key.as_str() {
            "escape" => Some(Self::Reject),
            "enter" | "space" if idle < APPROVAL_GUARD => None,
            "enter" | "space" if !mods.control && !mods.platform && !mods.alt && !mods.shift => Some(self),
            _ => None,
        }
    }

    /// The other button: with two, Tab and Shift+Tab lead to the same one.
    fn other(self) -> Self {
        match self {
            Self::Reject => Self::Accept,
            Self::Accept => Self::Reject,
        }
    }
}

pub enum ConnectState {
    Idle {
        error: Option<String>,
    },
    Connecting {
        status: String,
        verification_code: Option<String>,
        /// The attempt on Tokio; aborting it closes the socket, which withdraws the request.
        attempt: tokio::task::AbortHandle,
        _task: Task<()>,
    },
    Connected(Box<Remote>),
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Generation(u64);

impl Generation {
    pub(crate) fn advance(&mut self) -> Self {
        self.0 += 1;
        *self
    }

    fn receive<T>(self, origin: Self, value: T) -> Option<T> {
        (self == origin).then_some(value)
    }
}

/// An accepted session with a remote host.
pub struct Remote {
    pub session: RemoteSession,
    _events: Task<()>,
    pub(crate) restoring: bool,
    pub info: HostInfo,
    agent: mpsc::UnboundedSender<AgentCommand>,
    pub running: bool,
    pub thread: Thread,
    /// Who answers the turn running now (see `thread::author_label`).
    author: SharedString,
    /// The service that has the conversation, once one does.
    service: Option<Backend>,
    pub tree: Tree,
    pub tabs: Vec<Tab>,
    pub active_tab: Option<usize>,
    pub terminal: Option<Entity<TerminalView>>,
    /// Set when the host ended the session; the thread stays readable.
    pub closed: Option<String>,
    /// Tokens of the turn running now and of the whole conversation, from each request's
    /// `usage`; shown at the end of every turn.
    pub turn_usage: Usage,
    pub turn_requests: u32,
    pub conversation_usage: Usage,
    /// How many prompts were sent: the number of the last one.
    prompts: u64,
    /// The last prompt, until its turn is saved.
    draft: Option<Draft>,
    /// The saved conversation this one is (see `history`), once its first turn ended.
    pub session_id: Option<String>,
    /// Downloads and uploads from the file tree (see `transfers`); they stop with the session.
    pub transfers: Vec<crate::transfers::TransferView>,
}

impl Remote {
    /// Whether the next prompt, with `backend`, leaves the conversation where it is and goes on
    /// in a copy (see `Chat::prepare`).
    fn goes_to_a_copy(&self, backend: Backend) -> bool {
        self.thread.has_conversation() && self.service.is_some_and(|service| service != backend)
    }
}

/// What was in the composer, for when it is not sent after all (see `Update::Unsent`).
struct Draft {
    /// See `Remote::prompts`.
    prompt: u64,
    /// Where the thread shows it.
    item: usize,
    text: String,
    attachments: Vec<Attachment>,
}

impl Draft {
    /// Takes the one of this prompt. A newer one stays: it can be sent while the turn before it is
    /// still being saved.
    fn take(draft: &mut Option<Self>, prompt: u64) -> Option<Self> {
        draft.take_if(|draft| draft.prompt == prompt)
    }

    /// Marks it in the thread. What it had goes back to the composer, if that is `free`.
    fn give_back(self, thread: &mut Thread, free: bool) -> Option<(String, Vec<Attachment>)> {
        thread.update(self.item, |item| {
            if let ThreadItem::User { unsent, .. } = item {
                *unsent = true;
            }
        });
        free.then_some((self.text, self.attachments))
    }
}

/// Whether a check of `checked` waits for the turn running with `service`. Another process of the
/// Codex CLI could renew the same login at the same time.
fn holds_check(checked: Backend, running: bool, service: Option<Backend>) -> bool {
    running && checked == Backend::CodexCli && service == Some(Backend::CodexCli)
}

enum AgentCommand {
    Prompt {
        conversation: Generation,
        /// See `Remote::prompts`.
        prompt: u64,
        text: String,
        /// Attached to the prompt, ready for the API (see `rcd_core::images`).
        images: Vec<Image>,
        /// The service it goes to, and no other. Boxed: it makes this the largest variant.
        config: Box<AgentConfig>,
    },
    Cancel,
    Reset,
    /// Someone signed in to a service (see `Chat::renew`).
    Renew,
    /// Continue a saved conversation.
    Restore {
        conversation: Generation,
        saved: Box<Conversation>,
    },
}

/// Everything the Tokio side reports to the window.
enum Update {
    Host(HostEvent),
    Net(NetStatus),
    /// A turn begins, in a conversation that has spent this so far. With what the user should
    /// know when it does not simply go on (see `Chat::prepare`).
    Started(Generation, Usage, Option<String>),
    Agent(Generation, AgentEvent),
    TurnDone(Generation, Option<String>),
    Restored(Generation),
    /// The conversation with this title was saved after the turn of this prompt, or could not be.
    /// Boxed: the largest variant.
    Saved(Generation, u64, String, Box<Result<SessionMeta, String>>),
    /// This prompt was not sent, so the conversation is still with this service, if with any.
    Unsent(Generation, u64, Option<Backend>),
}

pub struct Workspace {
    pub rt: tokio::runtime::Handle,
    pub my_id: String,
    identity: Identity,
    node: Option<Node>,
    pub net: NetStatus,
    pub permission_issues: Vec<rcd_core::permissions::Issue>,
    host: Option<HostHandle>,
    pub incoming: Option<ConnectionRequest>,
    approval: Approval,
    approval_request: Generation,
    /// Where `APPROVAL_GUARD` counts from (see `Approval::press`).
    approval_since: Instant,
    modal_focus: FocusHandle,
    previous_focus: Option<FocusHandle>,
    /// What had the focus when Enter or Space went down.
    pressed: Option<FocusHandle>,
    pub hosting: Option<String>,
    /// The current session may see and use this computer's screen.
    pub hosting_screen: bool,
    pub host_log: Vec<Activity>,
    pub host_error: Option<String>,
    pub recent_hosts: Vec<recent_hosts::RecentHost>,
    /// The AI service and the Anthropic API key, as saved in `claude.json`.
    pub claude: ClaudeSettings,
    /// The OpenAI API key; `None` until the credential store was asked for it, which is only
    /// done when that service is chosen.
    pub openai_key: Option<OpenAiKey>,
    /// The credential store is working on something, or waiting for the user.
    pub vault_busy: bool,
    /// Whether that service answered the last check; `None` while checking.
    pub service_online: Option<bool>,
    /// The CLI's version, when the last check found it.
    pub service_version: Option<String>,
    /// The ChatGPT account the Codex CLI is signed in with, when the last check found one.
    pub service_account: Option<Account>,
    /// Why the last check says the service cannot be used.
    pub service_error: Option<anyhow::Error>,
    pub codex_login: CodexLogin,
    /// Ignores a sign-in that ends after it was given up.
    pub(crate) login_attempt: Generation,
    /// Ignores a check that finishes after the settings changed.
    service_check: u64,
    /// The turn running now holds the check (see `holds_check`).
    pub(crate) check_after_turn: bool,
    pub api_key_field: Entity<TextField>,
    /// The key field is open although a key is saved ("Trocar").
    pub editing_api_key: bool,

    pub id_field: Entity<TextField>,
    pub composer: Entity<TextField>,
    pub tree_filter: Entity<TextField>,
    pub selection: Entity<TextSelection>,
    pub editor_focus: FocusHandle,
    /// Every session's terminal uses it, so it still tells who had the focus once that is gone.
    terminal_focus: FocusHandle,
    /// The tree row the arrow keys are on (see `Tree::focused`).
    pub(crate) tree_focus: FocusHandle,
    pub find: FindState,
    pub connect: ConnectState,
    pub(crate) connection: Generation,
    pub(crate) conversation: Generation,
    pub(crate) history_request: Generation,
    /// The models to choose from: what the service listed, or a fallback until it does.
    pub models: Vec<ModelInfo>,
    /// Why the service's list could not be had.
    pub models_error: Option<SharedString>,
    /// The chosen model's ID.
    pub model: String,
    /// The chosen effort, `None` for the default; `effort` is the one in use.
    pub chosen_effort: Option<String>,
    /// What the AI may do on the host (the access menu). A choice lasts while the app is open,
    /// across connections too; the title bar shows a narrower mode.
    pub access: Access,
    pub id_copied: bool,
    pub _id_copied_reset: Option<Task<()>>,
    pub title_bar_pressed: bool,
    pub update: UpdateState,
    pub panels: crate::menus::Panels,
    pub menu: Option<crate::menus::OpenMenu>,
    pub menus: crate::menus::MenuState,

    // Resizable split panes
    thread_ratio: f32,
    tree_width: f32,
    resize: Option<ResizeDrag>,

    // Composer prompt history
    prompt_history: Vec<String>,
    prompt_history_ix: Option<usize>,
    prompt_draft: String,

    // Micro-feedback toast & screenshot zoom lightbox
    pub toast: Option<(usize, SharedString, u32)>,
    toast_seq: usize,
    toast_timer: Option<Task<()>>,
    pub lightbox: Option<(Arc<gpui::Image>, SharedString)>,

    // Saved conversations (see `sessions`)
    pub saved_sessions: Vec<SessionMeta>,
    pub show_all_sessions: bool,
    /// A saved conversation open for reading on the home screen.
    pub history_view: Option<crate::sessions::HistoryView>,
    /// (host ID, conversation) to continue once connected to that host.
    pub resume_after_connect: Option<(String, String)>,
    /// Images attached to the next prompt.
    pub attachments: Vec<Attachment>,
    pub attaching: usize,

    // File transfers (see `transfers`)
    pub transfer_seq: u64,
    pub transfer_ticking: bool,

    saves: Saves,
    /// Set, the app starts again once it has quit.
    restart: Rc<Cell<Option<rcd_core::update::Restart>>>,
    _update_checks: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(rt: tokio::runtime::Handle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let id_field = cx.new(|cx| {
            TextField::new("000 000 000", false, cx)
                .mono()
                .only(|c| c.is_ascii_digit() || c == ' ' || c == '-')
        });
        let composer = cx.new(|cx| TextField::new("Peça algo à IA na máquina remota…", true, cx).accepts_images());
        let tree_filter = cx.new(|cx| TextField::new("Filtrar arquivos…", false, cx));
        let api_key_field = cx.new(|cx| TextField::new("sk-ant-…", false, cx).mono().masked());
        let selection = cx.new(TextSelection::new);
        let (find, find_sub) = FindState::new(window, cx);

        let subscriptions = vec![
            find_sub,
            cx.observe(&selection, |_, _, cx| cx.notify()),
            // Shortcuts need a focus, and the focused row or button may leave the screen.
            cx.on_focus_lost(window, |this, window, cx| {
                if this.modal() {
                    return;
                }
                if this.terminal_focus.is_focused(window) {
                    // Whoever was typing there may still be: no text field may get the rest.
                    let neutral = this.selection.focus_handle(cx);
                    window.focus(&neutral);
                } else {
                    this.focus_field(window, cx);
                }
            }),
            cx.subscribe_in(&id_field, window, |this, _, ev, window, cx| {
                if matches!(ev, TextFieldEvent::Submit) {
                    this.start_connect(window, cx);
                }
            }),
            cx.subscribe_in(&composer, window, |this, _, ev, window, cx| match ev {
                TextFieldEvent::Submit => this.send_prompt(window, cx),
                TextFieldEvent::HistoryPrev => this.composer_history(-1, cx),
                TextFieldEvent::HistoryNext => this.composer_history(1, cx),
                TextFieldEvent::Changed => {
                    this.prompt_history_ix = None;
                    cx.notify();
                }
                TextFieldEvent::PasteImage(image) => this.attach_clipboard_image(image.clone(), cx),
            }),
            cx.subscribe_in(&api_key_field, window, |this, _, ev, _, cx| match ev {
                TextFieldEvent::Submit => this.save_api_key(cx),
                TextFieldEvent::Changed => cx.notify(),
                _ => {}
            }),
            cx.subscribe_in(&tree_filter, window, |_, _, ev, _, cx| {
                if matches!(ev, TextFieldEvent::Changed) {
                    cx.notify();
                }
            }),
        ];

        let identity = identity::load_or_create().unwrap_or_else(|_| Identity::generate());
        let my_id = identity.id.clone();
        let claude = ClaudeSettings::load();
        let config = AgentConfig::from_settings(&claude, &OpenAiKey::default());
        let menus = crate::menus::MenuState::new(window, cx);

        let mut this = Self {
            rt,
            my_id,
            identity,
            node: None,
            net: NetStatus::default(),
            permission_issues: Vec::new(),
            host: None,
            incoming: None,
            approval: Approval::default(),
            approval_request: Generation::default(),
            approval_since: Instant::now(),
            modal_focus: cx.focus_handle(),
            previous_focus: None,
            pressed: None,
            hosting: None,
            hosting_screen: false,
            host_log: Vec::new(),
            host_error: None,
            recent_hosts: Vec::new(),
            claude,
            openai_key: None,
            vault_busy: false,
            service_online: None,
            service_version: None,
            service_account: None,
            service_error: None,
            codex_login: CodexLogin::Idle,
            login_attempt: Generation::default(),
            service_check: 0,
            check_after_turn: false,
            api_key_field,
            editing_api_key: false,
            id_field,
            composer,
            tree_filter,
            selection,
            editor_focus: cx.focus_handle(),
            terminal_focus: cx.focus_handle(),
            tree_focus: cx.focus_handle().tab_stop(true),
            find,
            connect: ConnectState::Idle { error: None },
            connection: Generation::default(),
            conversation: Generation::default(),
            history_request: Generation::default(),
            models: with_model(models::fallback(config.backend), &config.model),
            models_error: None,
            model: config.model,
            chosen_effort: config.effort,
            access: Access::default(),
            id_copied: false,
            _id_copied_reset: None,
            title_bar_pressed: false,
            update: UpdateState::None,
            panels: Default::default(),
            menu: None,
            menus,
            thread_ratio: 0.48,
            tree_width: f32::from(theme::TREE_WIDTH),
            resize: None,
            prompt_history: Vec::new(),
            prompt_history_ix: None,
            prompt_draft: String::new(),
            toast: None,
            toast_seq: 0,
            toast_timer: None,
            lightbox: None,
            saved_sessions: Vec::new(),
            show_all_sessions: false,
            history_view: None,
            resume_after_connect: None,
            attachments: Vec::new(),
            attaching: 0,
            transfer_seq: 0,
            transfer_ticking: false,
            saves: Saves::default(),
            restart: Rc::default(),
            _update_checks: None,
            _subscriptions: subscriptions,
        };
        // Every way out of the app passes here, some after the window and this entity are gone.
        let (saves, restart) = (this.saves.clone(), this.restart.clone());
        App::on_app_quit(cx, move |_| {
            saves.quit(SAVE_WAIT);
            rcd_core::agent::codex::quit();
            // Last: until then this one uses what the new one needs.
            if let Some(restart) = restart.take() {
                // `restart_for_update` checked it. There is no one left to tell.
                let _ = restart.start();
            }
            async {}
        })
        .detach();
        this.list_saved_sessions(cx);
        this.list_recent_hosts(cx);
        this.start_host(window, cx);
        this.check_permissions(None, cx);
        this.check_service(cx);
        this.start_update_checks(cx);
        this.id_field.update(cx, |f, _| f.focus(window));
        this
    }

    // ---------------------------------------------------------------------------------------
    // Tokio -> window

    fn pump(&self, mut rx: mpsc::UnboundedReceiver<Update>, origin: Option<Generation>, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
            let mut pending = None;
            loop {
                let update = match pending.take() {
                    Some(update) => update,
                    None => match rx.recv().await {
                        Some(update) => update,
                        None => break,
                    },
                };
                let update = delta_batch(update, &mut pending, || rx.try_recv().ok());
                let result = this.update_in(cx, |this, window, cx| this.apply(update, origin, window, cx));
                if result.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply(&mut self, update: Update, origin: Option<Generation>, window: &mut Window, cx: &mut Context<Self>) {
        let connection = self.connection;
        let conversation = self.conversation;
        let current = |id| origin == Some(connection) && id == conversation;
        match update {
            Update::Host(ev) => self.on_host_event(ev, window, cx),
            Update::Net(status) => self.net = status,
            Update::Started(id, usage, notice) if current(id) => {
                if let Some(remote) = self.remote_mut() {
                    remote.conversation_usage = usage;
                    if let Some(text) = notice {
                        remote.thread.push(ThreadItem::Notice { text, error: false });
                    }
                }
            }
            Update::Agent(id, ev) if current(id) => self.on_agent_event(ev, window, cx),
            Update::Restored(id) if current(id) => {
                if let Some(remote) = self.remote_mut() {
                    remote.restoring = false;
                    remote.running = false;
                }
            }
            Update::TurnDone(id, error) if current(id) => {
                if error.is_some() {
                    // A command cut short never reports its end, but may have changed files.
                    self.invalidate_files(cx);
                }
                if let ConnectState::Connected(remote) = &mut self.connect {
                    remote.running = false;
                    // Close any thinking block that was interrupted mid-stream.
                    if let Some(ix) = remote
                        .thread
                        .rposition(|i| matches!(i, ThreadItem::Thinking { finished: false, .. }))
                    {
                        remote.thread.update(ix, |item| {
                            if let ThreadItem::Thinking {
                                finished,
                                started_at,
                                duration,
                                ..
                            } = item
                            {
                                *finished = true;
                                *duration = Some(started_at.elapsed());
                            }
                        });
                    }
                    if let Some(e) = error {
                        remote.thread.push(ThreadItem::Notice { text: e, error: true });
                    }
                    if remote.turn_requests > 0 {
                        let line = crate::thread::usage_line(&remote.turn_usage, remote.turn_requests, &remote.conversation_usage);
                        remote.thread.push(ThreadItem::Usage(line));
                        remote.turn_requests = 0;
                    }
                }
                self.check_if_held(cx);
            }
            Update::Saved(id, prompt, title, result) => {
                if let Some(remote) = self.remote_mut().filter(|_| current(id)) {
                    Draft::take(&mut remote.draft, prompt);
                }
                self.on_saved(&title, *result, current(id), cx);
            }
            Update::Unsent(id, prompt, service) if current(id) => {
                if let Some(remote) = self.remote_mut().filter(|remote| remote.prompts == prompt) {
                    remote.service = service;
                }
                self.give_back(prompt, cx);
                // Something changed since the last check, such as the login.
                self.check_service(cx);
            }
            _ => return,
        }
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // AI service, permissions & self-update

    /// The settings in effect: the saved ones, with environment overrides (`RCD_BACKEND`...).
    pub fn agent_config(&self) -> AgentConfig {
        let Some(key) = &self.openai_key else {
            let mut config = AgentConfig::from_settings(&self.claude, &OpenAiKey::default());
            if config.backend == Backend::OpenAi {
                config.target = Target::Blocked("Ainda estou lendo a chave da OpenAI salva neste computador.".into());
            }
            return config;
        };
        AgentConfig::from_settings(&self.claude, key)
    }

    /// The OpenAI service is in use, and its key is not known yet.
    pub fn reading_key(&self) -> bool {
        self.openai_key.is_none() && self.agent_config().backend == Backend::OpenAi
    }

    /// What the next prompt goes out with: one service, its model and effort.
    pub fn prompt_config(&self) -> AgentConfig {
        AgentConfig {
            model: self.model.clone(),
            effort: self.effort().map(String::from),
            ..self.agent_config()
        }
    }

    /// A fresh list from the service. The chosen model stays, unless the service does not have
    /// it; one asked for by `RCD_MODEL` stays anyway.
    fn set_models(&mut self, listed: anyhow::Result<Vec<ModelInfo>>) {
        match listed {
            Ok(mut listed) => {
                let env = std::env::var("RCD_MODEL").is_ok_and(|m| m == self.model);
                if env {
                    listed = with_model(listed, &self.model);
                } else if !listed.iter().any(|m| m.id == self.model) {
                    if let Some(model) = models::preferred(self.agent_config().backend, &listed) {
                        self.model.clone_from(&model.id);
                    }
                }
                self.models = listed;
                self.models_error = None;
            }
            Err(e) => self.models_error = Some(format!("{e:#}").into()),
        }
    }

    pub fn model_name(&self) -> SharedString {
        let known = self.models.iter().find(|m| m.id == self.model);
        known.map_or(&self.model, |m| &m.name).clone().into()
    }

    fn chosen_model(&self) -> ModelInfo {
        let known = self.models.iter().find(|m| m.id == self.model);
        known.cloned().unwrap_or_else(|| ModelInfo::unlisted(&self.model))
    }

    /// The efforts to choose from, the default first (see `models::efforts`).
    pub fn efforts(&self) -> Vec<Option<&'static str>> {
        models::efforts(self.agent_config().backend, &self.chosen_model())
    }

    /// The effort in use: the chosen one, or the nearest that the model accepts.
    pub fn effort(&self) -> Option<&'static str> {
        let backend = self.agent_config().backend;
        models::effort(backend, &self.chosen_model(), self.chosen_effort.as_deref())
    }

    /// Looks for the CLI (and asks its version and, of Codex, its account), or checks the API key
    /// against the API (free), and refreshes the list of models.
    pub fn check_service(&mut self, cx: &mut Context<Self>) {
        self.service_online = None;
        self.service_account = None;
        self.service_error = None;
        self.service_check += 1;
        let seq = self.service_check;
        let mut config = self.agent_config();
        let codex = config.backend == Backend::CodexCli;
        if codex && config.blocked().is_none() {
            // Searched for again: it may have been installed or updated since.
            config.target = Target::Codex(None);
        }
        self.check_after_turn = self.turn_holds_check(config.backend);
        if self.check_after_turn {
            cx.notify();
            return;
        }
        let openai = config.backend == Backend::OpenAi;
        let placeholder = if openai { "sk-…" } else { "sk-ant-…" };
        self.api_key_field.update(cx, |f, cx| f.set_placeholder(placeholder, cx));
        if openai && self.openai_key.is_none() {
            // With the key at hand, or without one, it comes back here.
            self.use_vault(|vault| Ok(OpenAiKey::read(vault)), None, cx);
            return;
        }
        let check = self.rt.spawn(async move { agent::check(&config).await });
        // Codex tells its models in the check, from the same process.
        if !codex {
            let config = self.agent_config();
            let listing = self.rt.spawn(async move { models::list(&config).await });
            cx.spawn(async move |this: WeakEntity<Self>, cx| {
                let Ok(listed) = listing.await else { return };
                let _ = this.update(cx, |this, cx| {
                    if this.service_check == seq {
                        this.set_models(listed);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let found = check.await.unwrap_or_else(|e| Err(e.into()));
            let _ = this.update(cx, |this, cx| {
                if this.service_check != seq {
                    return;
                }
                this.service_online = Some(found.is_ok());
                match found {
                    Ok(ready) => {
                        this.service_version = ready.version;
                        this.service_account = ready.account;
                        if codex {
                            this.set_models(Ok(ready.models));
                        }
                    }
                    Err(e) => {
                        this.service_version = None;
                        if codex {
                            this.models_error = Some(sentence(&format!("{e:#}")).into());
                        }
                        this.service_error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The same, when the user asks for it: an OpenAI key that is not at hand is looked for in the
    /// store again. The automatic checks do not, since the system may ask something each time.
    pub fn recheck_service(&mut self, cx: &mut Context<Self>) {
        let openai = self.agent_config().backend == Backend::OpenAi;
        if openai && !self.vault_busy && self.openai_key.as_ref().is_some_and(OpenAiKey::is_missing) {
            self.openai_key = None;
        }
        self.check_service(cx);
    }

    /// See `holds_check`.
    pub(crate) fn turn_holds_check(&self, checked: Backend) -> bool {
        let turn = self.remote().map(|remote| (remote.running && !remote.restoring, remote.service));
        turn.is_some_and(|(running, service)| holds_check(checked, running, service))
    }

    /// No turn is running anymore: checks now, if a check was waiting for that.
    fn check_if_held(&mut self, cx: &mut Context<Self>) {
        if self.check_after_turn {
            self.check_service(cx);
        }
    }

    /// A sign-in to a service ended. The next prompt goes with the account in use now; the turn under
    /// way, if any, ends with its own.
    pub(crate) fn login_ended(&self) {
        if let Some(remote) = self.remote() {
            let _ = remote.agent.send(AgentCommand::Renew);
        }
    }

    /// This prompt was not sent: see `Draft`.
    fn give_back(&mut self, prompt: u64, cx: &mut Context<Self>) {
        let written = !self.composer.read(cx).text().trim().is_empty();
        let free = !written && self.attachments.is_empty() && self.attaching == 0;
        let Some(remote) = self.remote_mut() else { return };
        let Some(draft) = Draft::take(&mut remote.draft, prompt) else {
            return;
        };
        if let Some((text, attachments)) = draft.give_back(&mut remote.thread, free) {
            self.attachments = attachments;
            self.composer.update(cx, |f, cx| f.set_text(text, cx));
        }
    }

    /// Applies to the next prompt. A conversation under way goes on in a copy (see `Chat`).
    pub fn set_backend(&mut self, backend: Backend, cx: &mut Context<Self>) {
        if self.claude.backend == backend {
            return;
        }
        let before = self.agent_config().backend;
        self.claude.backend = backend;
        self.editing_api_key = false;
        self.cancel_codex_login(cx);
        // One typed for the other service.
        self.api_key_field.update(cx, |f, cx| f.set_text("", cx));
        let config = self.agent_config();
        let claude = |backend| matches!(backend, Backend::ClaudeCode | Backend::Anthropic);
        if config.backend != before && !(claude(before) && claude(config.backend)) {
            // The models and efforts are other ones.
            self.models = with_model(models::fallback(config.backend), &config.model);
            self.models_error = None;
            self.model = config.model;
            self.chosen_effort = config.effort;
        }
        let service = backend.service();
        let feedback = if config.backend != backend {
            ("A variável RCD_BACKEND prevalece sobre esta escolha".into(), theme::YELLOW)
        } else if self.remote().is_some_and(|r| r.goes_to_a_copy(backend)) {
            (format!("A próxima mensagem continua n{service}, em uma cópia"), theme::ACCENT)
        } else {
            (format!("Usando {service}"), theme::ACCENT)
        };
        self.save_settings(Some(feedback), cx);
    }

    pub fn save_api_key(&mut self, cx: &mut Context<Self>) {
        let key = self.api_key_field.read(cx).text().trim().to_string();
        if key.is_empty() {
            return;
        }
        if self.agent_config().backend == Backend::OpenAi {
            let feedback = ("Chave da OpenAI salva", "A chave vale só até fechar o app");
            self.use_vault(move |vault| OpenAiKey::save(vault, &key), Some(feedback), cx);
            return;
        }
        self.claude.api_key = Some(key);
        self.editing_api_key = false;
        self.api_key_field.update(cx, |f, cx| f.set_text("", cx));
        self.save_settings(Some(("Chave da API salva".into(), theme::GREEN)), cx);
    }

    pub fn remove_api_key(&mut self, cx: &mut Context<Self>) {
        if self.agent_config().backend == Backend::OpenAi {
            let feedback = ("Chave da OpenAI removida", "A chave saiu do app, mas pode continuar salva");
            self.use_vault(|vault| Ok(OpenAiKey::remove(vault)), Some(feedback), cx);
            return;
        }
        self.claude.api_key = None;
        self.editing_api_key = false;
        self.save_settings(Some(("Chave da API removida".into(), theme::YELLOW)), cx);
    }

    /// Reads or changes the OpenAI key, one operation at a time and off the window's thread: the
    /// system may ask the user something first. `feedback` is for when the store did it, and
    /// for when it failed.
    fn use_vault(
        &mut self,
        work: impl FnOnce(&dyn Vault) -> Result<OpenAiKey, VaultError> + Send + 'static,
        feedback: Option<(&'static str, &'static str)>,
        cx: &mut Context<Self>,
    ) {
        if self.vault_busy {
            return;
        }
        self.vault_busy = true;
        let work = self.rt.spawn_blocking(move || work(&SystemVault));
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.vault_busy = false;
                match result {
                    Ok(Ok(key)) => {
                        if let Some((done, failed)) = feedback {
                            // The field may be for the Anthropic key by now.
                            if this.agent_config().backend == Backend::OpenAi {
                                this.editing_api_key = false;
                                this.api_key_field.update(cx, |f, cx| f.set_text("", cx));
                            }
                            match key.failure() {
                                Some(e) => this.show_toast(format!("{failed}: {e}"), theme::YELLOW, cx),
                                None => this.show_toast(done, theme::GREEN, cx),
                            }
                        }
                        this.openai_key = Some(key);
                        this.check_service(cx);
                    }
                    // What was typed is no key: it stays in the field.
                    Ok(Err(e)) => this.show_toast(e.to_string(), theme::RED, cx),
                    Err(e) => {
                        // Not asked again and again.
                        if this.openai_key.is_none() {
                            this.openai_key = Some(OpenAiKey::default());
                        }
                        this.show_toast(format!("Falha ao usar a chave da OpenAI. {e}"), theme::RED, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn edit_api_key(&mut self, editing: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_api_key = editing;
        self.api_key_field.update(cx, |f, cx| f.set_text("", cx));
        if editing {
            self.api_key_field.update(cx, |f, _| f.focus(window));
        }
        cx.notify();
    }

    fn save_settings(&mut self, feedback: Option<(String, u32)>, cx: &mut Context<Self>) {
        if let Err(e) = self.claude.save() {
            self.show_toast(format!("Não foi possível salvar: {e:#}"), theme::RED, cx);
        } else if let Some((msg, accent)) = feedback {
            self.show_toast(msg, accent, cx);
        }
        self.check_service(cx);
    }

    pub fn check_permissions(&mut self, action: Option<rcd_core::permissions::Action>, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = rt
                .spawn_blocking(move || {
                    let error = action.and_then(|action| rcd_core::permissions::run(action).err());
                    (rcd_core::permissions::request_at_startup(), error)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((issues, error)) => {
                        this.permission_issues = issues;
                        if let Some(error) = error {
                            this.show_toast(error.to_string(), theme::RED, cx);
                        }
                    }
                    Err(e) => this.show_toast(format!("Falha ao verificar permissões. {e}"), theme::RED, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_update_checks(&mut self, cx: &mut Context<Self>) {
        if cfg!(debug_assertions) || std::env::var_os("RCD_NO_UPDATE").is_some() {
            return;
        }
        let rt = self.rt.clone();
        self._update_checks = Some(cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let mut delay = std::time::Duration::from_secs(5);
            loop {
                cx.background_executor().timer(delay).await;
                delay = UPDATE_INTERVAL;
                let found = match rt.spawn(rcd_core::update::check()).await {
                    Ok(Ok(found)) => found,
                    _ => continue,
                };
                let Some(release) = found else { continue };
                let keep_going = this
                    .update(cx, |this, cx| {
                        if matches!(this.update, UpdateState::None | UpdateState::Failed(_)) {
                            this.update = UpdateState::Available(release);
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        }));
    }

    pub fn install_update(&mut self, cx: &mut Context<Self>) {
        let UpdateState::Available(release) = &self.update else { return };
        let release = release.clone();
        self.update = UpdateState::Installing(release.version.clone());
        let install = self
            .rt
            .spawn(async move { rcd_core::update::install(&release).await.map(|_| release.version) });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = install.await;
            let _ = this.update(cx, |this, cx| {
                this.update = match result {
                    Ok(Ok(version)) => UpdateState::Ready(version),
                    Ok(Err(e)) => UpdateState::Failed(format!("{e:#}")),
                    Err(e) => UpdateState::Failed(e.to_string()),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn saving(&self) -> bool {
        self.saves.pending()
    }

    pub fn restart_for_update(&mut self, cx: &mut Context<Self>) {
        match rcd_core::update::restart() {
            Ok(restart) => {
                self.restart.set(Some(restart));
                cx.quit();
            }
            Err(e) => {
                self.update = UpdateState::Failed(format!("reinício: {e:#}"));
                cx.notify();
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // Host side

    fn start_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let port = std::env::var("RCD_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
        let _guard = self.rt.enter();
        let node = match Node::start(self.identity.clone(), NetConfig::public(port, DISCOVERY_PORT)) {
            Ok(node) => node,
            Err(e) => {
                self.host_error = Some(format!("A rede não pôde iniciar: {e:#}"));
                return;
            }
        };
        let config = HostConfig {
            name: identity::machine_name(),
            root: directories_home(),
        };
        let (handle, mut events) = host::start(config, node.clone());
        let mut status = node.status();
        let (tx, rx) = mpsc::unbounded_channel();
        let net_tx = tx.clone();
        self.rt.spawn(async move {
            while let Some(ev) = events.recv().await {
                if tx.send(Update::Host(ev)).is_err() {
                    break;
                }
            }
        });
        self.rt.spawn(async move {
            loop {
                let current = status.borrow_and_update().clone();
                if net_tx.send(Update::Net(current)).is_err() || status.changed().await.is_err() {
                    break;
                }
            }
        });
        self.pump(rx, None, window, cx);
        self.host = Some(handle);
        self.node = Some(node);
    }

    fn on_host_event(&mut self, ev: HostEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            HostEvent::Incoming(req) => {
                if let Some(old) = self.incoming.replace(req) {
                    old.reject();
                }
                self.approval_request.advance();
                self.approval_since = Instant::now();
                self.approval = Approval::default();
                self.focus_modal(window, cx);
                window.activate_window();
            }
            HostEvent::RequestWithdrawn { reason } => {
                self.incoming = None;
                self.restore_focus(window);
                self.log_host(reason);
            }
            HostEvent::SessionStarted {
                client_name,
                peer,
                path,
                screen,
            } => {
                self.hosting = Some(format!("{client_name} ({})", path.label()));
                self.hosting_screen = screen;
                self.log_host(format!("{client_name} conectou de {} ({})", peer.ip().to_canonical(), path.label()));
                if screen {
                    self.log_host("a IA pode ver a tela e usar o mouse e o teclado".into());
                }
            }
            HostEvent::ScreenStopped => self.hosting_screen = false,
            HostEvent::Activity(a) => {
                if let Some(existing) = self.host_log.iter_mut().rev().find(|x| x.id == a.id) {
                    *existing = a;
                } else {
                    self.host_log.push(a);
                    if self.host_log.len() > HOST_LOG_LIMIT {
                        self.host_log.remove(0);
                    }
                }
            }
            HostEvent::SessionEnded { reason } => {
                self.hosting = None;
                self.hosting_screen = false;
                self.log_host(reason);
            }
            HostEvent::Error(e) => self.host_error = Some(e),
        }
    }

    fn log_host(&mut self, text: String) {
        let id = self.host_log.last().map_or(0, |a| a.id) + 1_000_000;
        self.host_log.push(Activity {
            id,
            text,
            state: host::ActivityState::Info,
        });
    }

    pub fn clear_host_log(&mut self, cx: &mut Context<Self>) {
        self.host_log.clear();
        self.show_toast("Registro de atividade limpo", theme::ACCENT, cx);
    }

    pub fn show_toast(&mut self, message: impl Into<SharedString>, accent: u32, cx: &mut Context<Self>) {
        self.toast_seq += 1;
        self.toast = Some((self.toast_seq, message.into(), accent));
        self.toast_timer = None;
        cx.notify();
    }

    /// A dialog hides the toast, so its time only runs while it is on screen.
    fn time_toast(&mut self, visible: bool, cx: &mut Context<Self>) {
        if !visible {
            self.toast_timer = None;
        } else if let (Some((_, message, _)), None) = (&self.toast, &self.toast_timer) {
            let time = toast_time(message);
            self.toast_timer = Some(cx.spawn(async move |this: WeakEntity<Self>, cx| {
                cx.background_executor().timer(time).await;
                let _ = this.update(cx, |this, cx| {
                    this.toast = None;
                    cx.notify();
                });
            }));
        }
    }

    pub fn copy_with_toast(&mut self, text: String, label: impl Into<SharedString>, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_toast(label, theme::GREEN, cx);
    }

    pub fn open_lightbox(&mut self, image: Arc<gpui::Image>, caption: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.lightbox = Some((image, caption.into()));
        cx.notify();
    }

    fn modal(&self) -> bool {
        self.incoming.is_some() || self.lightbox.is_some()
    }

    fn focus_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.resize = None;
        self.close_menu(window, cx);
        if !self.modal_focus.is_focused(window) {
            self.previous_focus = window.focused(cx);
            window.focus(&self.modal_focus);
        }
    }

    fn restore_focus(&mut self, window: &mut Window) {
        if !self.modal() && self.modal_focus.is_focused(window) {
            if let Some(previous) = self.previous_focus.take() {
                window.focus(&previous);
            } else {
                window.blur();
            }
        }
    }

    fn modal_key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if !self.modal_focus.is_focused(window) {
            return;
        }
        let decided = self.approval.press(event, &mut self.approval_since, Instant::now());
        if self.incoming.is_none() {
            if !event.is_held && matches!(event.keystroke.key.as_str(), "escape" | "enter" | "space") {
                self.close_lightbox(window, cx);
            }
            return;
        }
        if let Some(target) = decided {
            self.decide_incoming(target == Approval::Accept, window, cx);
        }
        cx.notify();
    }

    /// Tab and Shift+Tab, when nothing with the focus used them (the terminal does).
    fn move_focus(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mods = &event.keystroke.modifiers;
        if event.keystroke.key != "tab" || mods.control || mods.alt || mods.platform {
            return;
        }
        self.close_menu(window, cx);
        if mods.shift {
            window.focus_prev();
        } else {
            window.focus_next();
        }
        cx.stop_propagation();
    }

    /// GPUI clicks the focused button when Enter or Space goes up. If the key went down
    /// elsewhere, as in a menu or dialog that closed and gave the focus back, it is not a click.
    fn key_pressed(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !event.is_held && matches!(event.keystroke.key.as_str(), "enter" | "space") {
            self.pressed = window.focused(cx);
        }
    }

    fn key_released(&mut self, event: &gpui::KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(event.keystroke.key.as_str(), "enter" | "space") && self.pressed.take() != window.focused(cx) {
            window.prevent_default();
        }
    }

    fn close_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.lightbox.take().is_some() {
            self.restore_focus(window);
            cx.notify();
        }
    }

    fn decide_incoming(&mut self, accept: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(req) = self.incoming.take() {
            self.restore_focus(window);
            if accept {
                // The screen too. What Claude may do is chosen by whoever controls it.
                req.accept(true)
            } else {
                self.log_host(format!("pedido de {} recusado", req.client_name));
                req.reject()
            }
        }
        cx.notify();
    }

    /// Takes the screen back from the AI for the rest of the session.
    pub fn stop_screen_control(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.stop_screen();
        }
        self.show_toast("Controle da tela retirado", theme::YELLOW, cx);
    }

    pub fn end_hosting(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.end_session();
        }
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // Controller side

    pub fn connect_to_id(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.id_field.update(cx, |f, cx| f.set_text(identity::format_id(id), cx));
        self.start_connect(window, cx);
    }

    fn list_recent_hosts(&self, cx: &mut Context<Self>) {
        let connection = self.connection;
        let hosts = self.rt.spawn_blocking(recent_hosts::load);
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            if let Ok(hosts) = hosts.await {
                let _ = this.update(cx, |this, cx| {
                    if this.connection == connection {
                        this.recent_hosts = hosts;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub fn remove_recent_host(&mut self, id: &str, cx: &mut Context<Self>) {
        recent_hosts::remove(id);
        self.recent_hosts.retain(|h| h.id != id);
        cx.notify();
    }

    pub fn start_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal() || matches!(self.connect, ConnectState::Connecting { .. } | ConnectState::Connected(_)) {
            return;
        }
        // Set again by `resume_saved_session` right after this, for its own connection only.
        self.resume_after_connect = None;
        let id = identity::normalize_id(self.id_field.read(cx).text());
        if !identity::is_valid_id(&id) {
            self.connect = ConnectState::Idle {
                error: Some("Digite o ID de 9 dígitos mostrado no outro computador.".into()),
            };
            cx.notify();
            return;
        }
        if id == self.my_id {
            self.connect = ConnectState::Idle {
                error: Some("Esse é o ID deste computador.".into()),
            };
            cx.notify();
            return;
        }
        let Some(node) = self.node.clone() else {
            self.connect = ConnectState::Idle {
                error: self
                    .host_error
                    .clone()
                    .or_else(|| Some("A rede deste computador não iniciou.".into())),
            };
            cx.notify();
            return;
        };
        let (status_tx, mut status_rx) = mpsc::unbounded_channel::<(String, Option<String>)>();
        let connection = self.connection.advance();
        self.history_request.advance();
        let target = id.clone();
        let connecting = self.rt.spawn(async move {
            controller::connect(&node, &target, |s| {
                let msg = match s {
                    ConnectStatus::Searching => (
                        format!("Procurando {} na rede local e na internet…", identity::format_id(&target)),
                        None,
                    ),
                    ConnectStatus::Found { lan: true } => ("Encontrado na rede local. Conectando…".into(), None),
                    ConnectStatus::Found { lan: false } => ("Encontrado pela internet. Abrindo caminho direto…".into(), None),
                    ConnectStatus::Connecting(addr) => {
                        let path = PathKind::of(addr, false).label();
                        (format!("Tentando conexão segura via {path}…"), None)
                    }
                    ConnectStatus::WaitingForApproval { code } => ("Aguardando a outra pessoa aceitar o pedido…".into(), Some(code)),
                };
                let _ = status_tx.send(msg);
            })
            .await
        });
        let attempt = connecting.abort_handle();
        let task = cx.spawn_in(window, async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
            let status_pump = {
                let this = this.clone();
                let mut cx = cx.clone();
                async move {
                    while let Some((status, code)) = status_rx.recv().await {
                        let _ = this.update(&mut cx, |this, cx| {
                            if this.connection != connection {
                                return;
                            }
                            if let ConnectState::Connecting {
                                status: s,
                                verification_code,
                                ..
                            } = &mut this.connect
                            {
                                *s = status;
                                *verification_code = code;
                                cx.notify();
                            }
                        });
                    }
                }
            };
            let (result, _) = join(connecting, status_pump).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.connection != connection {
                    return;
                }
                match result {
                    Ok(Ok((session, info, events))) => this.connected(session, info, events, window, cx),
                    Ok(Err(e)) => {
                        this.connect = ConnectState::Idle {
                            error: Some(format!("{e:#}")),
                        }
                    }
                    Err(e) => {
                        this.connect = ConnectState::Idle {
                            error: Some(e.to_string()),
                        }
                    }
                }
                cx.notify();
            });
        });
        self.connect = ConnectState::Connecting {
            status: "Procurando…".into(),
            verification_code: None,
            attempt,
            _task: task,
        };
        cx.notify();
    }

    pub fn cancel_connect(&mut self, cx: &mut Context<Self>) {
        if let ConnectState::Connecting { attempt, .. } = &self.connect {
            attempt.abort();
            self.connection.advance();
        }
        self.resume_after_connect = None;
        self.connect = ConnectState::Idle { error: None };
        cx.notify();
    }

    fn connected(
        &mut self,
        session: RemoteSession,
        info: HostInfo,
        mut events: mpsc::Receiver<SessionEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let connection = self.connection;
        self.conversation.advance();
        let event_task = cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let mut pending = None;
            loop {
                let event = match pending.take() {
                    Some(event) => event,
                    None => match events.recv().await {
                        Some(event) => event,
                        None => break,
                    },
                };
                let event = terminal_batch(event, &mut pending, || events.try_recv().ok());
                let output = matches!(event, SessionEvent::PtyOutput(_));
                let applied = this.update(cx, |this, cx| {
                    let Some(event) = this.connection.receive(connection, event) else {
                        return false;
                    };
                    this.on_session_event(event, cx);
                    true
                });
                if !matches!(applied, Ok(true)) {
                    break;
                }
                if output && matches!(pending, None | Some(SessionEvent::PtyOutput(_))) {
                    cx.background_executor().timer(Duration::from_millis(1)).await;
                }
            }
        });
        session.set_access(self.access);
        let (agent_tx, agent_rx) = mpsc::unbounded_channel();
        let chat = Chat::new(info.clone());
        self.rt.spawn(agent_loop(chat, session.clone(), self.saves.clone(), agent_rx, tx));
        self.pump(rx, Some(connection), window, cx);

        let remote = Box::new(Remote {
            session,
            _events: event_task,
            restoring: false,
            tree: Tree::new(info.root.clone(), info.os == "Windows"),
            info,
            agent: agent_tx,
            running: false,
            thread: Thread::default(),
            author: SharedString::default(),
            service: None,
            tabs: Vec::new(),
            active_tab: None,
            terminal: None,
            closed: None,
            turn_usage: Usage::default(),
            turn_requests: 0,
            conversation_usage: Usage::default(),
            prompts: 0,
            draft: None,
            session_id: None,
            transfers: Vec::new(),
        });
        let root = remote.info.root.clone();
        self.connect = ConnectState::Connected(remote);
        self.history_request.advance();
        self.history_view = None;
        if let Some((host_id, session)) = self.resume_after_connect.take() {
            self.restore_session(&host_id, &session, cx);
        }
        self.tree_filter.update(cx, |f, cx| f.set_text("", cx));
        self.find.open = false;
        self.find.clear();
        self.load_dir(root, cx);
        self.check_service(cx);
        if self.modal() {
            self.previous_focus = Some(self.composer.focus_handle(cx));
        } else {
            self.composer.update(cx, |f, _| f.focus(window));
        }
    }

    pub(crate) fn restore_agent(&mut self, saved: Box<Conversation>, thread: Thread, cx: &mut Context<Self>) {
        let conversation = self.conversation;
        let backend = self.agent_config().backend;
        let Some(remote) = self.remote_mut() else { return };
        let text = restored_notice(&saved, backend, &remote.info);
        let meta = &saved.index.meta;
        let service = saved.index.backend.unwrap_or(Backend::ClaudeCode);
        let usage = meta.usage;
        let id = meta.id.clone();
        let command = AgentCommand::Restore { conversation, saved };
        if remote.agent.send(command).is_err() {
            remote.running = false;
            remote.restoring = false;
            self.show_toast("Não foi possível retomar a conversa.", theme::RED, cx);
            return;
        }
        remote.thread = thread;
        remote.service = Some(service);
        remote.conversation_usage = usage;
        remote.session_id = Some(id);
        remote.thread.push(ThreadItem::Notice { text, error: false });
        remote.thread.scroll_to_end();
        self.show_toast("Conversa retomada", theme::GREEN, cx);
    }

    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.connection.advance();
        self.conversation.advance();
        self.attaching = 0;
        self.attachments.clear();
        if let ConnectState::Connected(remote) = &self.connect {
            let _ = remote.agent.send(AgentCommand::Cancel);
            remote.session.close();
        }
        self.find.open = false;
        self.find.clear();
        self.selection.update(cx, |s, cx| s.clear(cx));
        self.connect = ConnectState::Idle { error: None };
        self.check_if_held(cx);
        self.list_recent_hosts(cx);
        cx.notify();
    }

    pub fn new_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.conversation.advance();
        self.attaching = 0;
        self.attachments.clear();
        let Some(remote) = self.remote_mut() else { return };
        if remote.running {
            let _ = remote.agent.send(AgentCommand::Cancel);
            remote.running = false;
        }
        let _ = remote.agent.send(AgentCommand::Reset);
        remote.restoring = false;
        remote.thread.clear();
        remote.conversation_usage = Usage::default();
        remote.draft = None;
        remote.session_id = None;
        self.check_if_held(cx);
        self.selection.update(cx, |s, cx| s.clear(cx));
        self.composer.update(cx, |f, _| f.focus(window));
        self.show_toast("Nova conversa iniciada", theme::ACCENT, cx);
    }

    pub fn remote(&self) -> Option<&Remote> {
        match &self.connect {
            ConnectState::Connected(r) => Some(r),
            _ => None,
        }
    }

    pub fn remote_mut(&mut self) -> Option<&mut Remote> {
        match &mut self.connect {
            ConnectState::Connected(r) => Some(r),
            _ => None,
        }
    }

    pub fn call_remote(&self, op: Op, cx: &mut Context<Self>, done: impl FnOnce(&mut Self, Reply, &mut Context<Self>) + 'static) {
        let Some(remote) = self.remote() else { return };
        let session = remote.session.clone();
        let connection = self.connection;
        let call = self.rt.spawn(async move { session.call_with_version(op).await });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let reply = match call.await {
                Ok(Ok(reply)) => reply,
                Ok(Err(e)) => Outcome::err(format!("{e:#}")).into(),
                Err(e) => Outcome::err(e.to_string()).into(),
            };
            let _ = this.update(cx, |this, cx| {
                let Some(reply) = this.connection.receive(connection, reply) else {
                    return;
                };
                done(this, reply, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn composer_history(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.prompt_history.is_empty() {
            return;
        }
        let len = self.prompt_history.len();
        let next = match (self.prompt_history_ix, delta) {
            (None, -1) => {
                self.prompt_draft = self.composer.read(cx).text().to_string();
                Some(len - 1)
            }
            (None, _) => return,
            (Some(ix), -1) => Some(ix.saturating_sub(1)),
            (Some(ix), 1) if ix + 1 < len => Some(ix + 1),
            (Some(_), 1) => None,
            (cur, _) => cur,
        };
        let text = match next {
            Some(ix) => self.prompt_history[ix].clone(),
            None => self.prompt_draft.clone(),
        };
        self.composer.update(cx, |f, cx| f.set_text(text, cx));
        // Restore index after set_text emitted Changed.
        self.prompt_history_ix = next;
        cx.notify();
    }

    pub fn send_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal() {
            return;
        }
        let text = self.composer.read(cx).text().trim().to_string();
        // Not while an attachment is still being prepared: it would go with the next prompt.
        let attaching = self.attaching > 0;
        let has_images = !self.attachments.is_empty();
        let Some(remote) = self.remote_mut() else { return };
        if (text.is_empty() && !has_images) || attaching || remote.running || remote.closed.is_some() {
            return;
        }
        let config = self.prompt_config();
        if let Some(problem) = config.problem() {
            // The message stays in its box, for when this is solved.
            self.show_toast(problem, theme::RED, cx);
            return;
        }
        if let Some(refusal) = self.codex_refusal().filter(|_| config.backend == Backend::CodexCli) {
            // The same here. In case it was solved outside the app, it is checked again.
            let problem = sentence(&refusal.to_string());
            self.show_toast(problem, theme::RED, cx);
            self.check_service(cx);
            return;
        }
        // The Codex CLI may not have told its models yet.
        let model = if self.model.is_empty() { "".into() } else { self.model_name() };
        let author = crate::thread::author_label(Some(config.backend), &model);
        let conversation = self.conversation;
        let attachments = std::mem::take(&mut self.attachments);
        let Some(remote) = self.remote_mut() else { return };
        remote.author = author;
        remote.service = Some(config.backend);
        remote.prompts += 1;
        let prompt = remote.prompts;
        let item = remote.thread.len();
        remote.thread.push(ThreadItem::User {
            text: text.clone(),
            images: attachments.iter().map(|a| a.preview.clone()).collect(),
            unsent: false,
        });
        remote.thread.scroll_to_end();
        remote.running = true;
        remote.turn_usage = Usage::default();
        remote.turn_requests = 0;
        let _ = remote.agent.send(AgentCommand::Prompt {
            conversation,
            prompt,
            text: text.clone(),
            images: attachments.iter().map(|a| a.image.clone()).collect(),
            config: Box::new(config),
        });
        remote.draft = Some(Draft {
            prompt,
            item,
            text: text.clone(),
            attachments,
        });
        if text.is_empty() {
            self.composer.update(cx, |f, _| f.focus(window));
            cx.notify();
            return;
        }
        if self.prompt_history.last().map(String::as_str) != Some(text.as_str()) {
            self.prompt_history.push(text);
            if self.prompt_history.len() > PROMPT_HISTORY_LIMIT {
                self.prompt_history.remove(0);
            }
        }
        self.prompt_history_ix = None;
        self.prompt_draft.clear();
        self.composer.update(cx, |f, cx| f.set_text("", cx));
        self.composer.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if self.remote().is_some_and(|r| r.restoring) {
            self.conversation.advance();
            self.attaching = 0;
            if let Some(remote) = self.remote_mut() {
                remote.restoring = false;
                remote.running = false;
                let _ = remote.agent.send(AgentCommand::Reset);
                remote.thread.clear();
                remote.session_id = None;
                remote.conversation_usage = Usage::default();
            }
        } else if let Some(remote) = self.remote() {
            if remote.running {
                let _ = remote.agent.send(AgentCommand::Cancel);
            }
        }
        cx.notify();
    }

    /// Whether the person is typing in the terminal, or will be once the dialog closes.
    fn terminal_in_use(&self, window: &Window) -> bool {
        let covered = self.modal() && self.previous_focus.as_ref() == Some(&self.terminal_focus);
        covered || self.terminal_focus.is_focused(window)
    }

    fn on_agent_event(&mut self, ev: AgentEvent, window: &Window, cx: &mut Context<Self>) {
        let mut open: Option<String> = None;
        let mut refresh_tree = false;
        let Some(remote) = self.remote_mut() else { return };
        match ev {
            AgentEvent::ThinkingStarted => {
                remote.thread.push(ThreadItem::Thinking {
                    text: String::new(),
                    finished: false,
                    collapsed: false,
                    started_at: Instant::now(),
                    duration: None,
                });
            }
            AgentEvent::ThinkingDelta(delta) => match remote.thread.last() {
                Some(ThreadItem::Thinking { finished: false, .. }) => {
                    let last = remote.thread.len() - 1;
                    remote.thread.update(last, |item| {
                        if let ThreadItem::Thinking { text, .. } = item {
                            text.push_str(&delta);
                        }
                    });
                }
                _ => {
                    remote.thread.push(ThreadItem::Thinking {
                        text: delta,
                        finished: false,
                        collapsed: false,
                        started_at: Instant::now(),
                        duration: None,
                    });
                }
            },
            AgentEvent::ThinkingFinished => {
                if let Some(ix) = remote
                    .thread
                    .rposition(|i| matches!(i, ThreadItem::Thinking { finished: false, .. }))
                {
                    remote.thread.update(ix, |item| {
                        if let ThreadItem::Thinking {
                            finished,
                            started_at,
                            duration,
                            ..
                        } = item
                        {
                            *finished = true;
                            *duration = Some(started_at.elapsed());
                        }
                    });
                }
            }
            AgentEvent::TextDelta(text) => match remote.thread.last() {
                Some(ThreadItem::Assistant { .. }) => {
                    let last = remote.thread.len() - 1;
                    remote.thread.update(last, |item| {
                        if let ThreadItem::Assistant { text: shown, .. } = item {
                            shown.push_str(&text);
                        }
                    });
                }
                _ => {
                    let author = remote.author.clone();
                    remote.thread.push(ThreadItem::Assistant { text, author });
                }
            },
            AgentEvent::ToolStarted { id, name, input } => {
                if name == "read" {
                    // Images show in the tool card, not as text in the editor.
                    let image = |p: &str| {
                        let ext = p.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
                        ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"].contains(&ext.as_str())
                    };
                    open = input["path"]
                        .as_str()
                        .filter(|p| !p.contains(".claude-code-proxy") && !image(p))
                        .map(String::from);
                }
                remote.thread.push(ThreadItem::Tool {
                    id,
                    name,
                    input,
                    state: ToolState::Running,
                    output: String::new(),
                    image: None,
                    expanded: false,
                });
            }
            AgentEvent::Notice(text) => remote.thread.push(ThreadItem::Notice { text, error: false }),
            AgentEvent::Usage(usage) => {
                remote.turn_usage.add(&usage);
                remote.conversation_usage.add(&usage);
                remote.turn_requests += 1;
            }
            AgentEvent::ToolFinished { id, ok, output, image } => {
                // Decoded once here, not on every frame.
                let picture = image.as_ref().and_then(crate::sessions::preview);
                let found = remote.thread.rposition(|t| matches!(t, ThreadItem::Tool { id: i, .. } if *i == id));
                let mut missing = None;
                if let Some(ix) = found {
                    if let Some(ThreadItem::Tool { name, input, .. }) = remote.thread.item(ix) {
                        if remote.info.os == "macOS" && name.starts_with("screen") {
                            missing = missing_mac_permission(&output);
                        }
                        if ok && name == "read" {
                            if let Some(path) = input["path"].as_str() {
                                let path = remote.tree.absolute(path);
                                if remote.tabs.iter().any(|tab| tab.path == path && tab.differs_from_read(&output)) {
                                    open = Some(path);
                                    refresh_tree = true;
                                }
                            }
                        }
                    }
                    remote.thread.update(ix, |item| {
                        if let ThreadItem::Tool {
                            name,
                            input,
                            state,
                            output: out,
                            image: shown,
                            ..
                        } = item
                        {
                            *state = if ok { ToolState::Done } else { ToolState::Failed };
                            *out = output;
                            *shown = picture;
                            if ok && (name == "edit" || name == "write") {
                                open = input["path"].as_str().map(String::from);
                                refresh_tree = true;
                            }
                            if name == "bash" {
                                refresh_tree = true;
                            }
                        }
                    });
                }
                if let Some(permission) = missing {
                    let text = format!(
                        "Falta a permissão de {permission} no Mac remoto. O macOS a exige para ver e controlar a tela; arquivos e \
                         comandos funcionam sem ela. Para liberar, alguém nesse Mac precisa clicar em Permitir na tela inicial \
                         do RemoteAgentDesk, ativar o app nos Ajustes e, se o macOS pedir, reabrir o app."
                    );
                    // Once is enough: Claude may try again several times.
                    let shown = |item: &ThreadItem| matches!(item, ThreadItem::Notice { text: t, .. } if *t == text);
                    if remote.thread.rposition(shown).is_none() {
                        remote.thread.push(ThreadItem::Notice { text, error: true });
                    }
                }
            }
        }
        if let Some(path) = open {
            if refresh_tree {
                let parent = remote.tree.refresh_parent(&path);
                self.load_dir(parent, cx);
            }
            let background = self.terminal_in_use(window);
            self.show_file(&path, refresh_tree, background, cx);
        } else if refresh_tree {
            self.invalidate_files(cx);
            self.refresh_tree(cx);
        }
    }

    fn on_session_event(&mut self, ev: SessionEvent, cx: &mut Context<Self>) {
        let Some(remote) = self.remote_mut() else { return };
        match ev {
            SessionEvent::ScreenRevoked => {
                remote.info.screen = false;
                cx.notify();
            }
            SessionEvent::PtyOutput(data) => {
                if let Some(t) = &remote.terminal {
                    t.update(cx, |t, cx| t.feed(&data, cx));
                }
                // Return every credit after feed, or discard the batch if the tab was closed.
                drop(data);
            }
            SessionEvent::PtyExit(code) => {
                if let Some(t) = &remote.terminal {
                    t.update(cx, |t, cx| t.exited(code, cx));
                }
            }
            SessionEvent::Closed(reason) => {
                let _ = remote.agent.send(AgentCommand::Cancel);
                remote.info.screen = false;
                remote.running = false;
                remote.restoring = false;
                cx.notify();
                remote.thread.push(ThreadItem::Notice {
                    text: format!("Sessão encerrada: {reason}"),
                    error: true,
                });
                remote.closed = Some(reason);
            }
        }
    }

    pub fn open_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.panels.editor {
            self.panels.editor = true;
            self.panels.editor_shown += 1;
        }
        let focus = self.terminal_focus.clone();
        let Some(remote) = self.remote_mut() else { return };
        if remote.closed.is_some() {
            return;
        }
        let terminal = match &remote.terminal {
            Some(t) => t.clone(),
            None => {
                let session = remote.session.clone();
                let t = cx.new(|_| TerminalView::new(session, focus));
                remote.terminal = Some(t.clone());
                t
            }
        };
        let ix = match remote.tabs.iter().position(|t| t.is_terminal()) {
            Some(ix) => ix,
            None => {
                remote.tabs.push(Tab::terminal());
                remote.tabs.len() - 1
            }
        };
        remote.active_tab = Some(ix);
        let focus = terminal.read(cx).focus_handle(cx);
        window.focus(&focus);
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // Resizable split panes

    fn on_resize_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = &self.resize else { return };
        let dx = f32::from(ev.position.x - drag.start_x);
        let viewport_w = f32::from(window.viewport_size().width);
        match drag.target {
            ResizeTarget::ThreadEditor => {
                let (_, avail) = pane_widths(viewport_w, self.tree_width, true, self.panels.files);
                self.thread_ratio = (drag.start_value + dx / avail).clamp(0.25, 0.78);
            }
            ResizeTarget::EditorTree => {
                self.tree_width = (drag.start_value - dx).clamp(f32::from(theme::TREE_MIN_WIDTH), f32::from(theme::TREE_MAX_WIDTH));
            }
        }
        cx.notify();
    }
}

const DIVIDER: f32 = 5.;
const MIN_THREAD: f32 = 280.;
const MIN_EDITOR: f32 = 300.;

fn pane_widths(viewport: f32, tree: f32, editor: bool, files: bool) -> (f32, f32) {
    let usable = viewport - DIVIDER * (editor as u8 + files as u8) as f32;
    let min_main = MIN_THREAD + if editor { MIN_EDITOR } else { 0. };
    let max_tree = (usable - min_main).max(0.);
    let tree = if files { tree.min(max_tree) } else { 0. };
    (tree, (usable - tree).max(min_main))
}

/// The macOS permission that `output`, from a screen tool, says the host lacks. It is recognized by
/// the words hosts use (`screen::macos`, `screen::input`, `screen::capture`), older ones included,
/// so showing it needs nothing new in the protocol.
fn missing_mac_permission(output: &str) -> Option<&'static str> {
    if output.contains("Accessibility permission (System Settings") {
        Some("Acessibilidade")
    } else if output.contains("Screen Recording permission (System Settings") {
        Some("Gravação de Tela")
    } else {
        None
    }
}

fn directories_home() -> std::path::PathBuf {
    std::env::var_os("RCD_ROOT")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(std::path::PathBuf::from))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

async fn join<A: std::future::Future, B: std::future::Future>(a: A, b: B) -> (A::Output, B::Output) {
    use std::pin::pin;
    use std::task::Poll;
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut ra = None;
    let mut rb = None;
    std::future::poll_fn(|cx| {
        if ra.is_none() {
            if let Poll::Ready(v) = a.as_mut().poll(cx) {
                ra = Some(v);
            }
        }
        if rb.is_none() {
            if let Poll::Ready(v) = b.as_mut().poll(cx) {
                rb = Some(v);
            }
        }
        if ra.is_some() && rb.is_some() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    (ra.unwrap(), rb.unwrap())
}

/// Each pump belongs to one connection. Keep conversation and event boundaries within it.
fn delta_batch(mut update: Update, pending: &mut Option<Update>, mut next: impl FnMut() -> Option<Update>) -> Update {
    let (id, buf, thinking) = match &mut update {
        Update::Agent(id, AgentEvent::TextDelta(buf)) => (*id, buf, false),
        Update::Agent(id, AgentEvent::ThinkingDelta(buf)) => (*id, buf, true),
        _ => return update,
    };
    for _ in 1..64 {
        let Some(other) = next() else { break };
        match &other {
            Update::Agent(origin, AgentEvent::TextDelta(delta)) if !thinking && *origin == id => buf.push_str(delta),
            Update::Agent(origin, AgentEvent::ThinkingDelta(delta)) if thinking && *origin == id => buf.push_str(delta),
            _ => {
                *pending = Some(other);
                break;
            }
        }
    }
    update
}

const TERMINAL_BATCH_BYTES: usize = 64 * 1024;

fn terminal_batch(ev: SessionEvent, pending: &mut Option<SessionEvent>, mut next: impl FnMut() -> Option<SessionEvent>) -> SessionEvent {
    let SessionEvent::PtyOutput(mut data) = ev else { return ev };
    for _ in 1..64 {
        if data.len() >= TERMINAL_BATCH_BYTES {
            break;
        }
        match next() {
            Some(SessionEvent::PtyOutput(bytes)) if data.len() + bytes.len() <= TERMINAL_BATCH_BYTES => data.append(bytes),
            other => {
                *pending = other;
                break;
            }
        }
    }
    SessionEvent::PtyOutput(data)
}

/// Time to read the message too, when it is long.
fn toast_time(message: &str) -> Duration {
    let long = message.chars().count().saturating_sub(40).min(100);
    TOAST_TIME + Duration::from_millis(60) * long as u32
}

/// Counts the turns until each is saved, so that quitting can stop them and wait for that.
#[derive(Clone, Default)]
struct Saves {
    state: Arc<(Mutex<usize>, Condvar)>,
    quitting: watch::Sender<bool>,
}

/// One turn, or its save, under way; it ends when this drops.
struct Saving(Saves);

impl Saves {
    fn begin(&self) -> Saving {
        *self.state.0.lock().unwrap() += 1;
        Saving(self.clone())
    }

    fn pending(&self) -> bool {
        *self.state.0.lock().unwrap() > 0
    }

    /// Stops every turn, and blocks until they are saved, for `limit` at most. Whether they all were.
    /// No other starts.
    fn quit(&self, limit: Duration) -> bool {
        self.quitting.send_replace(true);
        self.wait(limit)
    }

    fn leaving(&self) -> bool {
        *self.quitting.borrow()
    }

    /// Returns only when the app quits.
    async fn until_quit(&self) {
        let _ = self.quitting.subscribe().wait_for(|quitting| *quitting).await;
    }

    /// Blocks until every save ends, for `limit` at most. Whether they all did.
    fn wait(&self, limit: Duration) -> bool {
        let (count, ended) = &*self.state;
        let (count, _) = ended.wait_timeout_while(count.lock().unwrap(), limit, |n| *n > 0).unwrap();
        *count == 0
    }
}

impl Drop for Saving {
    fn drop(&mut self) {
        let (count, ended) = &*self.0.state;
        *count.lock().unwrap() -= 1;
        ended.notify_all();
    }
}

/// Follows a turn until it ends, or until the user or quitting the app stops it, which drops it.
/// Returns why it did not end well, if so, and whether the conversation starts over.
async fn follow(
    turn: impl std::future::Future<Output = anyhow::Result<()>>,
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    saves: &Saves,
) -> (Option<String>, bool) {
    let stopped = async {
        loop {
            match commands.recv().await {
                Some(AgentCommand::Cancel) | None => return false,
                Some(AgentCommand::Reset) => return true,
                Some(_) => {}
            }
        }
    };
    let reset = tokio::select! {
        result = turn => return (result.err().map(|e| format!("{e:#}")), false),
        reset = stopped => reset,
        _ = saves.until_quit() => false,
    };
    (Some("Interrompido.".into()), reset)
}

/// Runs the conversations of one remote session, and saves after every turn, whatever way the
/// turn ended.
async fn agent_loop(
    mut chat: Chat,
    session: RemoteSession,
    saves: Saves,
    mut commands: mpsc::UnboundedReceiver<AgentCommand>,
    updates: mpsc::UnboundedSender<Update>,
) {
    while let Some(command) = commands.recv().await {
        match command {
            AgentCommand::Reset => chat.clear(),
            AgentCommand::Renew => chat.renew(),
            AgentCommand::Restore { conversation, saved } => {
                chat.open(*saved);
                let _ = updates.send(Update::Restored(conversation));
            }
            AgentCommand::Cancel => {}
            AgentCommand::Prompt {
                conversation,
                prompt,
                text,
                images,
                config,
            } => {
                // From here on, so that quitting waits for what the turn did to be saved.
                let saving = saves.begin();
                if saves.leaving() {
                    break;
                }
                let started = match chat.prepare(*config, &text, images.len()) {
                    Ok(notice) => {
                        let spent = chat.meta().map(|meta| meta.usage).unwrap_or_default();
                        Update::Started(conversation, spent, notice)
                    }
                    Err(e) => {
                        let _ = updates.send(Update::TurnDone(conversation, Some(format!("{e:#}"))));
                        continue;
                    }
                };
                let _ = updates.send(started);
                let (tx, mut rx) = mpsc::unbounded_channel();
                let forward = {
                    let updates = updates.clone();
                    tokio::spawn(async move {
                        let mut usage = Usage::default();
                        while let Some(ev) = rx.recv().await {
                            if let AgentEvent::Usage(u) = &ev {
                                usage.add(u);
                            }
                            let _ = updates.send(Update::Agent(conversation, ev));
                        }
                        usage
                    })
                };
                let turn = chat.run_turn(&text, &images, &session, &tx);
                let (error, reset_after) = follow(turn, &mut commands, &saves).await;
                drop(tx);
                let usage = forward.await.unwrap_or_default();
                let completed = error.is_none();
                // Let the UI finish the turn now. Keep saves ordered before the next command.
                let closed = updates.send(Update::TurnDone(conversation, error)).is_err();
                let saved = match history::dir() {
                    Ok(root) => chat.save(&root, &usage, completed).await,
                    Err(e) => Err(e),
                };
                drop(saving);
                let saved = saved.map_err(|e| format!("{e:#}")).transpose();
                let _ = updates.send(match saved {
                    Some(saved) => {
                        let title = chat.meta().map(|meta| meta.title.clone()).unwrap_or_default();
                        Update::Saved(conversation, prompt, title, Box::new(saved))
                    }
                    None => Update::Unsent(conversation, prompt, chat.backend()),
                });
                if reset_after {
                    chat.clear();
                }
                if closed {
                    break;
                }
            }
        }
    }
}

// -------------------------------------------------------------------------------------------
// Shared chrome

pub fn bar() -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(theme::BAR_HEIGHT)
        .bg(color(theme::BAR))
        .border_b_1()
        .border_color(color(theme::BORDER))
        .text_size(theme::UI_TEXT)
}

pub fn header_button(id: &'static str, glyph: Icon, label: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .px(px(7.))
        .h(px(24.))
        .rounded(px(5.))
        .whitespace_nowrap()
        .text_color(color(theme::MUTED))
        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT_BRIGHT)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .cursor_pointer()
        .child(icon(glyph, color(theme::MUTED)))
        .child(label.into())
}

pub fn button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>, primary: bool) -> gpui::Stateful<gpui::Div> {
    action_button(
        id,
        None,
        label,
        if primary {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Secondary
        },
    )
    .px(px(14.))
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let modal = self.modal();
        if modal {
            self.focus_modal(window, cx);
        }
        self.time_toast(!modal, cx);
        let title_bar = self.render_title_bar(window, cx);
        let body = if self.remote().is_some() {
            self.render_session(window, cx).into_any_element()
        } else {
            self.render_home(window, cx).into_any_element()
        };
        let status_bar = self.render_status_bar(cx);
        let resizing = self.resize.is_some();

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .capture_key_down(cx.listener(Self::key_pressed))
            .capture_key_up(cx.listener(Self::key_released))
            .when(!modal, |d| {
                d.key_context("Workspace")
                    .on_key_down(cx.listener(Self::move_focus))
                    .on_action(cx.listener(|this, _: &ToggleEditor, _, cx| this.toggle_editor(cx)))
                    .on_action(cx.listener(|this, _: &ToggleFiles, _, cx| this.toggle_files(cx)))
                    .on_action(cx.listener(|this, _: &OpenTerminal, window, cx| this.open_terminal(window, cx)))
                    .on_action(cx.listener(|this, _: &EditorFind, window, cx| this.open_find(window, cx)))
                    .on_action(cx.listener(|this, _: &EditorCloseFind, window, cx| {
                        if this.menu.is_some() {
                            this.close_menu(window, cx);
                        } else if this.find.open && this.file_visible() {
                            this.close_find(window, cx);
                        } else {
                            cx.propagate();
                        }
                    }))
                    .on_action(cx.listener(|this, _: &EditorCloseTab, _, cx| this.close_active_tab(cx)))
            })
            .when(resizing, |d| {
                d.cursor(CursorStyle::ResizeLeftRight)
                    .on_mouse_move(cx.listener(Self::on_resize_move))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.resize = None;
                            cx.notify();
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.resize = None;
                            cx.notify();
                        }),
                    )
            })
            .bg(color(theme::BG))
            .text_color(color(theme::TEXT))
            .font_family(theme::ui_font())
            .text_size(theme::UI_TEXT)
            .child(self.selection.clone())
            .child(title_bar)
            .child(body)
            .child(status_bar)
            .when_some(self.lightbox.as_ref(), |d, (img, cap)| {
                d.child(self.render_lightbox(img.clone(), cap.clone(), window, cx))
            })
            .when_some(self.incoming.as_ref(), |d, req| d.child(self.render_approval(req, cx)))
            .when_some(self.toast.as_ref().filter(|_| !modal), |d, (id, msg, accent)| {
                d.child(
                    div()
                        .absolute()
                        .bottom(px(40.))
                        .right(px(16.))
                        .child(toast(*id, msg.clone(), *accent)),
                )
            })
    }
}

impl Workspace {
    fn render_resize_handle(&self, id: &'static str, target: ResizeTarget, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.resize.as_ref().is_some_and(|r| r.target == target);
        div()
            .id(id)
            .w(px(DIVIDER))
            .h_full()
            .flex()
            .flex_none()
            .justify_center()
            .cursor(CursorStyle::ResizeLeftRight)
            .group("split")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                    let start_value = match target {
                        ResizeTarget::ThreadEditor => this.thread_ratio,
                        ResizeTarget::EditorTree => {
                            let width = f32::from(window.viewport_size().width);
                            pane_widths(width, this.tree_width, this.panels.editor, true).0
                        }
                    };
                    this.resize = Some(ResizeDrag {
                        target,
                        start_x: ev.position.x,
                        start_value,
                    });
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(if active { 2. } else { 1. }))
                    .h_full()
                    .bg(color(if active { theme::ACCENT } else { theme::BORDER }))
                    .group_hover("split", |s| s.w(px(2.)).bg(color(theme::ACCENT))),
            )
    }

    /// A session: resizable thread, editor, and file tree panes.
    fn render_session(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (show_editor, show_files) = (self.panels.editor, self.panels.files);
        let viewport_w = f32::from(window.viewport_size().width).max(600.);
        let (tree_w, main_w) = pane_widths(viewport_w, self.tree_width, show_editor, show_files);
        let thread_w = show_editor.then(|| px((main_w * self.thread_ratio).clamp(MIN_THREAD, main_w - MIN_EDITOR)));

        let thread_pane = div()
            .flex()
            .h_full()
            .min_w_0()
            .map(|d| match thread_w {
                Some(w) => d.flex_none().w(w),
                None => d.flex_1(),
            })
            .child(self.render_thread_pane(window, cx));

        let tree_width = px(tree_w);
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(thread_pane)
            .when(show_editor, |d| {
                let editor = div().flex().flex_1().min_w_0().h_full().child(self.render_editor_pane(window, cx));
                d.child(self.render_resize_handle("split-thread-editor", ResizeTarget::ThreadEditor, cx))
                    .child(enter(editor, ("editor-pane", self.panels.editor_shown), 0.))
            })
            .when(show_files, |d| {
                let tree = div()
                    .flex()
                    .flex_none()
                    .h_full()
                    .overflow_hidden()
                    .child(self.render_tree_pane(tree_width, window, cx));
                let tree = tree.with_animation(
                    ("files-pane", self.panels.files_shown),
                    Animation::new(ENTER).with_easing(gpui::ease_out_quint()),
                    move |d, t| d.w(tree_width * t),
                );
                d.child(self.render_resize_handle("split-editor-tree", ResizeTarget::EditorTree, cx))
                    .child(tree)
            })
    }

    fn render_lightbox(&self, image: Arc<gpui::Image>, caption: SharedString, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let img_h = (window.viewport_size().height - px(140.)).clamp(px(200.), px(720.));
        div()
            .id("screenshot-lightbox")
            .when(self.incoming.is_none(), |d| {
                d.track_focus(&self.modal_focus).on_key_down(cx.listener(Self::modal_key))
            })
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p(px(24.))
            .bg(gpui::hsla(0., 0., 0., 0.78))
            .occlude()
            .on_click(cx.listener(|this, _, window, cx| this.close_lightbox(window, cx)))
            .child(enter(
                div()
                    .id("lightbox-card")
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(px(1200.))
                    .max_h_full()
                    .rounded(px(10.))
                    .bg(color(theme::ELEVATED))
                    .border_1()
                    .border_color(color(theme::BORDER_SUBTLE))
                    .shadow_lg()
                    .overflow_hidden()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .h(px(38.))
                            .px(px(14.))
                            .bg(color(theme::BAR))
                            .border_b_1()
                            .border_color(color(theme::BORDER))
                            .child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .items_center()
                                    .gap(px(8.))
                                    .min_w_0()
                                    .child(icon(Icon::Camera, color(theme::ACCENT)).size(px(14.)))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .ellipsis()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(color(theme::TEXT_BRIGHT))
                                            .child(caption),
                                    ),
                            )
                            .child(
                                icon_button("close-lightbox", Icon::Close, false)
                                    .tooltip(tooltip("Fechar visualização (Esc)"))
                                    .on_click(cx.listener(|this, _, window, cx| this.close_lightbox(window, cx))),
                            ),
                    )
                    .child(
                        div()
                            .p(px(12.))
                            .bg(color(0x16181d))
                            .child(gpui::img(image).w_full().h(img_h).object_fit(gpui::ObjectFit::Contain)),
                    ),
                "lightbox-enter",
                8.,
            ))
    }

    fn render_approval(&self, req: &ConnectionRequest, cx: &mut Context<Self>) -> impl IntoElement {
        let who = format!(
            "{} ({}, {}) quer acessar este computador com uma IA.",
            req.client_name,
            req.client_os,
            req.path.label()
        );
        // The body scrolls when the window is short; the decision buttons stay in a fixed
        // footer so they are always in view. A fixed width (not `w_full`) keeps every text
        // measured at its real width, so the card is as tall as its wrapped text.
        let body = div()
            .id("approval-body")
            .flex()
            .flex_col()
            .gap(px(14.))
            .min_h_0()
            .overflow_y_scroll()
            .px(px(22.))
            .pt(px(22.))
            .pb(px(16.))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .child(icon(Icon::Shield, color(theme::YELLOW)).size(px(18.)))
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child("Pedido de acesso remoto"),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(14.))
                    .line_height(px(21.))
                    .text_color(color(theme::TEXT_BRIGHT))
                    .child(who),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(14.))
                    .line_height(px(21.))
                    .text_color(color(theme::TEXT))
                    .child(APPROVAL_TERMS),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .text_size(theme::UI_SMALL)
                    .text_color(color(theme::MUTED))
                    .child("Código desta conexão:")
                    .child(
                        div()
                            .whitespace_nowrap()
                            .font_family(theme::code_family())
                            .text_color(color(theme::TEXT))
                            .child(req.code.clone()),
                    ),
            );
        let request = self.approval_request;
        let footer = div()
            .flex()
            .flex_none()
            .justify_end()
            .gap(px(8.))
            .px(px(22.))
            .py(px(14.))
            .border_t_1()
            .border_color(color(theme::BORDER))
            .child(
                button("reject", "Recusar (Esc)", false)
                    .when(self.approval == Approval::Reject, |d| {
                        d.border_2().border_color(color(theme::TEXT_BRIGHT))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.approval_request == request {
                            this.decide_incoming(false, window, cx);
                        }
                    })),
            )
            .child(
                button("accept", "Aceitar", true)
                    .when(self.approval == Approval::Accept, |d| {
                        d.border_2().border_color(color(theme::TEXT_BRIGHT))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.approval_request == request {
                            this.decide_incoming(true, window, cx);
                        }
                    })),
            );
        div()
            .id(("approval-backdrop", self.approval_request.0 as usize))
            .track_focus(&self.modal_focus)
            .on_key_down(cx.listener(Self::modal_key))
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(20.))
            .bg(gpui::hsla(0., 0., 0., 0.6))
            .occlude()
            .child(enter(
                div()
                    .id("approval-card")
                    .w(px(476.))
                    .max_w_full()
                    .max_h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(px(12.))
                    .bg(color(theme::ELEVATED))
                    .border_1()
                    .border_color(color(theme::BORDER_SUBTLE))
                    .shadow_lg()
                    .child(body)
                    .child(footer),
                ("approval", req.peer.port() as usize),
                10.,
            ))
    }
}

#[cfg(test)]
mod tests {
    use rcd_core::history::snapshot::{Index, Native};

    use super::*;

    #[test]
    fn a_restored_conversation_says_where_the_next_prompt_goes() {
        let host = HostInfo {
            id: "123456789".into(),
            name: "pc".into(),
            os: "Windows".into(),
            root: "C:\\work".into(),
            shell: "powershell".into(),
            screen: false,
        };
        let saved = Conversation {
            index: Index::new(SessionMeta::new(&host, "oi", 0, "m"), Backend::Anthropic, None),
            messages: Vec::new(),
            native: Some(Native::Anthropic),
            recovered: false,
        };
        assert_eq!(restored_notice(&saved, Backend::Anthropic, &host), "Conversa retomada: oi");
        let copied = restored_notice(&saved, Backend::OpenAi, &host);
        assert!(copied.ends_with("continua na API da OpenAI, em uma cópia."), "{copied}");
        // Another folder: nothing goes along, with any service.
        let moved = HostInfo {
            root: "D:\\outra".into(),
            ..host
        };
        for backend in [Backend::Anthropic, Backend::OpenAi] {
            let new = restored_notice(&saved, backend, &moved);
            assert!(new.ends_with("começa uma conversa nova, sem este histórico."), "{new}");
        }
    }

    #[test]
    fn old_replies_and_close_events_expire_even_for_the_same_host_and_root() {
        let mut connection = Generation::default();
        let a = connection.advance();
        let listing = ("/src", "arquivo de A");
        let closed = SessionEvent::Closed("fim de A".into());
        connection.advance();
        assert!(connection.receive(a, listing).is_none());
        let b = connection.advance();
        assert_eq!(connection.receive(b, ("/src", "B")), Some(("/src", "B")));
        assert!(connection.receive(a, listing).is_none());
        assert!(connection.receive(a, closed).is_none());
        assert!(connection.receive(a, SessionEvent::PtyOutput(vec![1].into())).is_none());
        assert_eq!(connection.receive(b, "resposta"), Some("resposta"));
    }

    #[test]
    fn approval_keys_decide_only_after_the_guard_and_on_a_plain_new_press() {
        use Approval::*;
        let press = |key: &str, is_held| gpui::KeyDownEvent {
            keystroke: gpui::Keystroke::parse(key).unwrap(),
            is_held,
        };
        let early = APPROVAL_GUARD - Duration::from_millis(1);
        for target in [Reject, Accept] {
            for key in ["enter", "space"] {
                for shown in [Duration::ZERO, early] {
                    assert_eq!(target.activation(&press(key, false), shown), None);
                }
                assert_eq!(target.activation(&press(key, false), APPROVAL_GUARD), Some(target));
                assert_eq!(target.activation(&press(key, true), APPROVAL_GUARD), None);
            }
            assert_eq!(target.activation(&press("ctrl-enter", false), APPROVAL_GUARD), None);
            assert_eq!(target.activation(&press("a", false), APPROVAL_GUARD), None);
            assert_eq!(target.activation(&press("escape", false), Duration::ZERO), Some(Reject));
        }
    }

    #[test]
    fn accepting_by_keyboard_takes_a_pause_a_tab_and_a_new_press() {
        // Each key with its time in milliseconds since the request; `*` is a key held down.
        let decided = |keys: &str| {
            let start = Instant::now();
            let (mut approval, mut since, mut decided) = (Approval::default(), start, None);
            for press in keys.split(' ') {
                let (key, at) = press.split_once('@').unwrap();
                let event = gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke::parse(key.trim_end_matches('*')).unwrap(),
                    is_held: key.ends_with('*'),
                };
                decided = approval.press(&event, &mut since, start + Duration::from_millis(at.parse().unwrap()));
            }
            decided
        };
        for keys in [
            "tab@1000 enter@1001",
            "shift-tab@1000 space@1001",
            "a@500 tab@1500 enter@1501",
            "tab@1000 tab@1100 tab@1200 enter@1300",
            "tab@1000 left@1100 up@1200 enter@1201",
        ] {
            assert_eq!(decided(keys), Some(Approval::Accept), "{keys}");
        }
        for keys in [
            "enter@1000",
            "escape@0",
            "tab@1000 escape@1001",
            // A form filled in without looking, with a pause before Enter.
            "1@100 0@200 tab@300 2@400 0@500 enter@1600",
            "a@100 tab@1200 b@1300 enter@2400",
            "tab@1000 backspace@1100 enter@2200",
            "tab@1000 ctrl-tab@1100 enter@2200",
            // Too soon to choose.
            "tab@999 enter@1000",
            "a@500 tab@1499 enter@1500",
            // A Tab held down never stays on Accept.
            "tab@1000 tab*@1500 tab*@1530 enter@2600",
            "tab@1000 tab*@1500 tab*@1530 tab*@1560 enter@2600",
        ] {
            assert_eq!(decided(keys), Some(Approval::Reject), "{keys}");
        }
        for keys in [
            "a@900 space@1800 b@2700 space@3600 enter@4500",
            "b*@1000 space@1900",
            "tab@1000 tab*@1500 enter@1600",
        ] {
            assert_eq!(decided(keys), None, "{keys}");
        }
    }

    #[test]
    fn approval_starts_on_reject_and_tab_switches_between_the_two_buttons() {
        use Approval::*;
        assert_eq!(Approval::default(), Reject);
        assert_eq!(Reject.other(), Accept);
        assert_eq!(Accept.other(), Reject);
    }

    #[test]
    fn a_permission_missing_on_the_remote_mac_is_recognized_in_what_hosts_say() {
        let read = "Could not read the elements of Notas: this Mac has not given RemoteAgentDesk the Accessibility permission \
                    (System Settings → Privacy & Security → Accessibility); without it windows cannot be read or controlled";
        let act = "cannot control the mouse and keyboard (x). On macOS the app needs Accessibility permission \
                   (System Settings → Privacy & Security).";
        let shot = "could not capture the screen (x). On macOS the app needs Screen Recording permission \
                    (System Settings → Privacy & Security), and the remote user must restart it after granting it.";
        assert_eq!(missing_mac_permission(read), Some("Acessibilidade"));
        assert_eq!(missing_mac_permission(act), Some("Acessibilidade"));
        assert_eq!(missing_mac_permission(shot), Some("Gravação de Tela"));
        assert_eq!(missing_mac_permission("[3] botão \"Accessibility\""), None);
    }

    #[test]
    fn quitting_waits_for_every_save_but_not_forever() {
        let saves = Saves::default();
        assert!(saves.wait(Duration::ZERO));
        let (first, second) = (saves.begin(), saves.begin());
        assert!(!saves.wait(Duration::from_millis(1)));
        drop(first);
        assert!(saves.pending());
        let saver = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(second);
        });
        assert!(saves.wait(Duration::from_secs(30)));
        assert!(!saves.pending());
        saver.join().unwrap();
    }

    #[test]
    fn quitting_stops_the_turn_and_waits_for_its_save() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let saves = Saves::default();
        let (_commands, mut received) = mpsc::unbounded_channel();
        let (started, running) = std::sync::mpsc::channel();
        let turns = saves.clone();
        let turn = runtime.spawn(async move {
            let saving = turns.begin();
            let turn = async move {
                started.send(()).unwrap();
                std::future::pending().await
            };
            let ended = follow(turn, &mut received, &turns).await;
            // The save.
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(saving);
            ended
        });
        running.recv().unwrap();
        assert!(!saves.wait(Duration::from_millis(1)), "waiting alone stops nothing");
        assert!(saves.quit(Duration::from_secs(30)));
        assert!(saves.leaving());
        assert_eq!(runtime.block_on(turn).unwrap(), (Some("Interrompido.".into()), false));
    }

    #[test]
    fn a_long_toast_stays_longer() {
        assert_eq!(toast_time("Conversa retomada"), TOAST_TIME);
        let two_sentences = toast_time("Conta ChatGPT conectada. A resposta em andamento termina na conta anterior.");
        assert!(two_sentences > Duration::from_secs(4));
        assert!(toast_time(&"a".repeat(1000)) < Duration::from_secs(9));
    }

    #[test]
    fn a_turn_ends_by_itself_or_by_the_user() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let saves = Saves::default();
        let stopped = Some("Interrompido.".to_string());
        for (command, reset) in [(AgentCommand::Cancel, false), (AgentCommand::Reset, true)] {
            let (commands, mut received) = mpsc::unbounded_channel();
            // Signing in stops nothing.
            for command in [AgentCommand::Renew, command] {
                assert!(commands.send(command).is_ok());
            }
            let ended = runtime.block_on(follow(std::future::pending(), &mut received, &saves));
            assert_eq!(ended, (stopped.clone(), reset));
        }
        let (_commands, mut received) = mpsc::unbounded_channel();
        let failed = std::future::ready(Err(anyhow::anyhow!("sem rede")));
        let ended = runtime.block_on(follow(failed, &mut received, &saves));
        assert_eq!(ended, (Some("sem rede".into()), false));
    }

    #[test]
    fn a_prompt_that_was_not_sent_goes_back_to_an_empty_composer() {
        let image = Image {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        };
        let preview = Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, image.bytes().unwrap()));
        let attachment = Attachment {
            name: "tela.png".into(),
            image,
            preview: preview.clone(),
            summary: "PNG, 1x1".into(),
        };
        for free in [true, false] {
            let mut thread = Thread::default();
            for text in ["antes", "agora"] {
                thread.push(ThreadItem::User {
                    text: text.into(),
                    images: vec![preview.clone()],
                    unsent: false,
                });
            }
            let text = "falta entrar na conta".to_string();
            thread.push(ThreadItem::Notice { text, error: true });
            let mut draft = Some(Draft {
                prompt: 2,
                item: 1,
                text: "agora".into(),
                attachments: vec![attachment.clone()],
            });
            // The turn before it was saved only now.
            assert!(Draft::take(&mut draft, 1).is_none());
            let draft = Draft::take(&mut draft, 2).unwrap();
            let back = draft.give_back(&mut thread, free);
            let back = back.map(|(text, attachments)| (text, attachments[0].name.clone()));
            assert_eq!(back, free.then(|| ("agora".into(), "tela.png".into())));
            assert!(matches!(thread.item(0), Some(ThreadItem::User { unsent: false, .. })));
            assert!(matches!(thread.item(1), Some(ThreadItem::User { unsent: true, .. })));
        }
    }

    #[test]
    fn only_a_codex_turn_holds_a_check_of_codex() {
        let codex = Some(Backend::CodexCli);
        assert!(holds_check(Backend::CodexCli, true, codex));
        assert!(!holds_check(Backend::CodexCli, false, codex));
        assert!(!holds_check(Backend::CodexCli, true, Some(Backend::ClaudeCode)));
        assert!(!holds_check(Backend::OpenAi, true, codex));
    }

    #[test]
    fn delta_batches_stop_at_transitions_conversations_and_the_limit() {
        use AgentEvent::{TextDelta, ThinkingDelta};
        let a = Generation(1);
        let b = Generation(2);
        let mut queue = [
            Update::Agent(a, ThinkingDelta("á".into())),
            Update::Agent(a, TextDelta("b".into())),
            Update::Agent(b, TextDelta("c".into())),
            Update::TurnDone(b, None),
        ]
        .into_iter();
        let mut pending = None;
        let first = Update::Agent(a, ThinkingDelta("ol".into()));
        let batch = delta_batch(first, &mut pending, || queue.next());
        assert!(matches!(batch, Update::Agent(_, ThinkingDelta(s)) if s == "olá"));
        let batch = delta_batch(pending.take().unwrap(), &mut pending, || queue.next());
        assert!(matches!(batch, Update::Agent(id, TextDelta(s)) if id == a && s == "b"));
        let batch = delta_batch(pending.take().unwrap(), &mut pending, || queue.next());
        assert!(matches!(batch, Update::Agent(id, TextDelta(s)) if id == b && s == "c"));
        assert!(matches!(pending.take(), Some(Update::TurnDone(_, None))));
        let delta = || Update::Agent(a, TextDelta("x".into()));
        let batch = delta_batch(delta(), &mut pending, || Some(delta()));
        assert!(matches!(batch, Update::Agent(_, TextDelta(s)) if s.len() == 64));
    }

    #[test]
    fn terminal_batches_respect_byte_limit_and_event_order() {
        use SessionEvent::*;
        let mut queue = [
            PtyOutput(vec![2, 3].into()),
            PtyOutput(vec![4; TERMINAL_BATCH_BYTES - 2].into()),
            ScreenRevoked,
            PtyExit(Some(0)),
            Closed("fim".into()),
        ]
        .into_iter();
        let mut pending = None;
        let batch = terminal_batch(PtyOutput(vec![1].into()), &mut pending, || queue.next());
        assert_eq!(batch, PtyOutput(vec![1, 2, 3].into()));
        let batch = terminal_batch(pending.take().unwrap(), &mut pending, || queue.next());
        assert_eq!(batch, PtyOutput(vec![4; TERMINAL_BATCH_BYTES - 2].into()));
        let revoked = terminal_batch(pending.take().unwrap(), &mut pending, || queue.next());
        assert_eq!(revoked, ScreenRevoked);
        assert_eq!(queue.next(), Some(PtyExit(Some(0))));
        assert_eq!(queue.next(), Some(Closed("fim".into())));
    }

    #[test]
    fn narrow_panes_reserve_both_dividers_and_the_editor() {
        for requested in [180., 252., 440.] {
            let (tree, main) = pane_widths(900., requested, true, true);
            assert_eq!(tree + main + 2. * DIVIDER, 900.);
            assert!(tree <= requested);
            assert!(main - MIN_THREAD >= MIN_EDITOR);
        }
        assert_eq!(pane_widths(900., 440., false, true), (440., 455.));
        assert_eq!(pane_widths(900., 440., true, false), (0., 895.));
    }

    #[test]
    fn a_model_asked_for_is_always_listed() {
        let fallback = || models::fallback(Backend::ClaudeCode);
        let listed = with_model(fallback(), agent::DEFAULT_MODEL);
        assert_eq!(listed, fallback());
        let listed = with_model(listed, "claude-novo");
        assert_eq!(listed[0], ModelInfo::unlisted("claude-novo"));
    }
}

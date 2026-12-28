//! The host side: the machine being accessed. It listens for controllers, asks its user to
//! accept or reject each connection, and only then runs tool calls and the terminal.
//!
//! Nothing runs before the person on the host clicks "Aceitar": until then the only
//! messages answered are `Hello` (with `Pending`) and the rejection.
//!
//! Connections arrive through `net::Node` (QUIC, already authenticated with the controller's
//! key); this module only decides what happens on them.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use futures_util::{Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::{JoinError, JoinHandle};

use crate::net::{self, Node, PathKind};
use crate::protocol::{read_frame, write_frame, HostInfo, Message, PROTOCOL_VERSION};
use crate::pty::{Pty, PTY_CHUNK, PTY_WINDOW};
use crate::screen::Screen;
use crate::tools::Outcome;
use crate::{identity, tools, transfer};

/// How long a connection request waits for the host's user before it is rejected.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest name of a controller, or of its system, shown to the host's user.
const MAX_NAME: usize = 40;
const UNNAMED: &str = "Computador sem nome";
const UNKNOWN_SYSTEM: &str = "sistema desconhecido";
/// Characters that draw nothing or change the direction of the text around them.
const INVISIBLE: [std::ops::RangeInclusive<char>; 17] = [
    '\u{ad}'..='\u{ad}',
    '\u{34f}'..='\u{34f}',
    '\u{61c}'..='\u{61c}',
    '\u{115f}'..='\u{1160}',
    '\u{17b4}'..='\u{17b5}',
    '\u{180b}'..='\u{180f}',
    '\u{200b}'..='\u{200f}',
    '\u{202a}'..='\u{202e}',
    '\u{2060}'..='\u{206f}',
    '\u{2800}'..='\u{2800}',
    '\u{3164}'..='\u{3164}',
    '\u{fe00}'..='\u{fe0f}',
    '\u{feff}'..='\u{feff}',
    '\u{ffa0}'..='\u{ffa0}',
    '\u{fff0}'..='\u{fffb}',
    '\u{1d173}'..='\u{1d17a}',
    '\u{e0000}'..='\u{e0fff}',
];

/// `raw`, which the controller chose, as one short line. It appears in the approval dialog, where
/// it must not push the terms out of view or pass for the app's own text.
fn shown_name(raw: &str, fallback: &str) -> String {
    let visible: String = raw
        .chars()
        .filter(|c| !INVISIBLE.iter().any(|range| range.contains(c)))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let name = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return fallback.into();
    }
    if name.chars().count() <= MAX_NAME {
        return name;
    }
    let start: String = name.chars().take(MAX_NAME - 1).collect();
    format!("{}…", start.trim_end())
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub name: String,
    /// Where relative paths and commands start.
    pub root: PathBuf,
}

#[derive(Debug)]
pub enum HostEvent {
    /// Someone asked to connect; the UI must call `accept` or `reject`.
    Incoming(ConnectionRequest),
    /// The pending request went away (controller gave up, or the approval timed out).
    RequestWithdrawn {
        reason: String,
    },
    SessionStarted {
        client_name: String,
        peer: SocketAddr,
        path: PathKind,
        /// The user allowed Claude to see and use the screen.
        screen: bool,
    },
    /// Screen control was switched off during the session (`HostHandle::stop_screen`).
    ScreenStopped,
    Activity(Activity),
    SessionEnded {
        reason: String,
    },
    /// The host stopped serving. A connection that fails on its own is an `Activity`.
    Error(String),
}

#[derive(Debug, Clone)]
pub struct Activity {
    /// Same id for the start and the end of one operation.
    pub id: u64,
    pub text: String,
    pub state: ActivityState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityState {
    Running,
    Done,
    Failed,
    Info,
}

#[derive(Debug)]
pub struct ConnectionRequest {
    /// Chosen by the controller; already one short line (`shown_name`), like `client_os`.
    pub client_name: String,
    pub client_os: String,
    pub peer: SocketAddr,
    pub path: PathKind,
    /// The same as on the controller's screen; a different one means someone is in the middle.
    /// Shown for whoever wants to compare: accepting does not depend on it.
    pub code: String,
    decision: oneshot::Sender<Decision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Reject,
    Accept { screen: bool },
}

impl ConnectionRequest {
    /// `screen`: also let Claude see the screen and use the mouse and keyboard. The app's
    /// dialog always does; `HostHandle::stop_screen` takes it back.
    pub fn accept(self, screen: bool) {
        let _ = self.decision.send(Decision::Accept { screen });
    }
    pub fn reject(self) {
        let _ = self.decision.send(Decision::Reject);
    }
}

enum HostCommand {
    EndSession,
    StopScreen,
}

/// Controls a running host. Dropping it stops listening and ends any session.
pub struct HostHandle {
    commands: mpsc::UnboundedSender<HostCommand>,
    task: JoinHandle<()>,
}

impl HostHandle {
    pub fn end_session(&self) {
        let _ = self.commands.send(HostCommand::EndSession);
    }

    /// Takes back the screen for the rest of the session; a running batch of actions stops
    /// before its next step.
    pub fn stop_screen(&self) {
        let _ = self.commands.send(HostCommand::StopScreen);
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts serving `node`'s incoming connections on the current Tokio runtime.
pub fn start(config: HostConfig, node: Node) -> (HostHandle, mpsc::UnboundedReceiver<HostEvent>) {
    let (events, events_rx) = mpsc::unbounded_channel();
    let (commands, commands_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        if let Err(e) = run(config, node, events.clone(), commands_rx).await {
            let _ = events.send(HostEvent::Error(format!("{e:#}")));
        }
    });
    (HostHandle { commands, task }, events_rx)
}

/// The aborted host task drops these, which aborts the tasks it spawned.
struct AbortOnDrop(JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An accepted QUIC connection and its one stream, after the handshake.
struct Peer {
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    key: [u8; 32],
}

impl Peer {
    async fn accept(incoming: quinn::Incoming) -> Result<Self> {
        let conn = tokio::time::timeout(HELLO_TIMEOUT, incoming)
            .await
            .context("handshake timed out")??;
        let key = net::tls::peer_key(&conn).context("the controller presented no key")?;
        let (send, recv) = tokio::time::timeout(HELLO_TIMEOUT, conn.accept_bi()).await.context("no stream")??;
        Ok(Self { conn, send, recv, key })
    }

    /// Lets the last messages reach the controller before the connection goes away (dropping
    /// a QUIC connection discards unsent data).
    async fn finish(mut self) {
        let _ = self.send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.conn.closed()).await;
    }
}

async fn run(
    config: HostConfig,
    node: Node,
    events: mpsc::UnboundedSender<HostEvent>,
    mut commands: mpsc::UnboundedReceiver<HostCommand>,
) -> Result<()> {
    let mut incoming = node.take_incoming().ok_or_else(|| anyhow!("the host is already running"))?;
    let id = node.identity().id.clone();
    let host_key = node.identity().public_key();

    let activity_ids = Arc::new(AtomicU64::new(1));
    // The connection being approved or in session, and where its commands go.
    let mut current: Option<(AbortOnDrop, mpsc::UnboundedSender<HostCommand>)> = None;
    let busy = Arc::new(Mutex::new(false));
    // A controller tries several paths at once and says hello on one, so a connection only counts
    // (and makes the host busy) once its stream opens; the others go away quietly.
    let (ready_tx, mut ready) = mpsc::unbounded_channel::<Peer>();
    let mut handshakes = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            next = incoming.recv() => {
                let Some(next) = next else { return Ok(()) };
                let (node, ready_tx) = (node.clone(), ready_tx.clone());
                handshakes.spawn(async move {
                    let from = next.remote_address();
                    match Peer::accept(next).await {
                        Ok(peer) => drop(ready_tx.send(peer)),
                        Err(e) => node.log(format_args!("incoming connection from {from} not used: {e:#}")),
                    }
                });
                while handshakes.try_join_next().is_some() {}
            }
            Some(next) = ready.recv() => {
                let mut is_busy = busy.lock().unwrap();
                if *is_busy {
                    drop(is_busy);
                    tokio::spawn(refuse(next, "o computador remoto já está em outra sessão".into()));
                    continue;
                }
                *is_busy = true;
                drop(is_busy);
                let (end_tx, end_rx) = mpsc::unbounded_channel();
                let (config, events, ids, busy, id) =
                    (config.clone(), events.clone(), activity_ids.clone(), busy.clone(), id.clone());
                let task = tokio::spawn(async move {
                    let peer = next.conn.remote_address();
                    if let Err(e) = handle_connection(next, &id, host_key, &config, &events, end_rx, ids.clone()).await {
                        let _ = events.send(HostEvent::Activity(Activity {
                            id: ids.fetch_add(1, Ordering::Relaxed),
                            text: format!("falha na conexão de {}: {e:#}", peer.ip().to_canonical()),
                            state: ActivityState::Failed,
                        }));
                    }
                    *busy.lock().unwrap() = false;
                });
                current = Some((AbortOnDrop(task), end_tx));
            }
            command = commands.recv() => match command {
                Some(command) => {
                    if let Some((_, session)) = &current {
                        let _ = session.send(command);
                    }
                }
                None => return Ok(()),
            },
        }
    }
}

async fn refuse(mut peer: Peer, reason: String) {
    let _ = tokio::time::timeout(HELLO_TIMEOUT, async {
        let _ = read_frame(&mut peer.recv).await;
        let _ = write_frame(&mut peer.send, &Message::Rejected { reason }).await;
    })
    .await;
    peer.finish().await;
}

async fn handle_connection(
    peer: Peer,
    id: &str,
    host_key: [u8; 32],
    config: &HostConfig,
    events: &mpsc::UnboundedSender<HostEvent>,
    end: mpsc::UnboundedReceiver<HostCommand>,
    activity_ids: Arc<AtomicU64>,
) -> Result<()> {
    let Peer { conn, send, recv, key } = peer;
    let result = session(&conn, send, recv, key, id, host_key, config, events, end, activity_ids).await;
    // The streams are finished (dropped); give the last messages time to arrive.
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn session(
    conn: &quinn::Connection,
    mut wr: quinn::SendStream,
    mut rd: quinn::RecvStream,
    controller_key: [u8; 32],
    id: &str,
    host_key: [u8; 32],
    config: &HostConfig,
    events: &mpsc::UnboundedSender<HostEvent>,
    mut end: mpsc::UnboundedReceiver<HostCommand>,
    activity_ids: Arc<AtomicU64>,
) -> Result<()> {
    let peer = conn.remote_address();
    let path = PathKind::of(peer, false);
    let hello = match tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut rd)).await {
        Ok(Ok(Some(m))) => m,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!("no hello within {} s", HELLO_TIMEOUT.as_secs()),
    };
    let Message::Hello {
        version,
        target_id,
        client_name,
        client_os,
        screen_revoked,
        pty_credit,
    } = hello
    else {
        bail!("expected hello");
    };
    let refusal = if version != PROTOCOL_VERSION {
        Some(format!("versão de protocolo incompatível ({version}, host usa {PROTOCOL_VERSION})"))
    } else if identity::normalize_id(&target_id) != id {
        Some("o ID não corresponde a este computador".to_string())
    } else {
        None
    };
    if let Some(reason) = refusal {
        write_frame(&mut wr, &Message::Rejected { reason }).await?;
        return Ok(());
    }

    let client_name = shown_name(&client_name, UNNAMED);
    let client_os = shown_name(&client_os, UNKNOWN_SYSTEM);
    write_frame(&mut wr, &Message::Pending).await?;
    let (decision_tx, decision_rx) = oneshot::channel();
    let _ = events.send(HostEvent::Incoming(ConnectionRequest {
        client_name: client_name.clone(),
        client_os,
        peer,
        path,
        code: identity::verification_code(&host_key, &controller_key),
        decision: decision_tx,
    }));
    let decision = tokio::select! {
        d = decision_rx => d.unwrap_or(Decision::Reject),
        // The controller sends nothing while waiting; anything here means it left.
        _ = read_frame(&mut rd) => {
            let _ = events.send(HostEvent::RequestWithdrawn { reason: format!("{client_name} cancelou o pedido") });
            return Ok(());
        }
        // Only `EndSession` exists while asking: the stop-screen button belongs to a session.
        _ = end.recv() => Decision::Reject,
        _ = tokio::time::sleep(APPROVAL_TIMEOUT) => {
            let _ = events.send(HostEvent::RequestWithdrawn { reason: "o pedido expirou sem resposta".into() });
            let _ = write_frame(&mut wr, &Message::Rejected { reason: "o pedido expirou sem resposta".into() }).await;
            return Ok(());
        }
    };
    let Decision::Accept { screen } = decision else {
        write_frame(
            &mut wr,
            &Message::Rejected {
                reason: "o usuário remoto recusou a conexão".into(),
            },
        )
        .await?;
        return Ok(());
    };

    let host = HostInfo {
        id: id.to_string(),
        name: config.name.clone(),
        os: identity::os_name(),
        root: config.root.display().to_string(),
        shell: tools::shell_name(),
        screen,
    };
    write_frame(
        &mut wr,
        &Message::Accepted {
            host,
            cancel: true,
            screen_revoked,
            pty_credit,
        },
    )
    .await?;
    let _ = events.send(HostEvent::SessionStarted {
        client_name,
        peer,
        path,
        screen,
    });
    // Cleared by `HostHandle::stop_screen`; the screen thread checks it before every step.
    let screen_allowed = Arc::new(AtomicBool::new(screen));
    let screen = screen.then(|| Screen::start(screen_allowed.clone()));

    let mut running = SessionWork {
        allowed: screen_allowed.clone(),
        calls: HashMap::new(),
    };
    let mut tasks = tokio::task::JoinSet::<tools::Reply>::new();
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let (terminal, terminal_rx) = mpsc::channel(PTY_WINDOW / PTY_CHUNK);
    let credits = pty_credit.then(|| Arc::new(Semaphore::new(PTY_WINDOW / PTY_CHUNK)));
    let write = write_messages(wr, out_rx, terminal_rx, credits.clone());
    let mut writer = AbortOnDrop(tokio::spawn(write));

    let mut pty: Option<Pty> = None;
    // File transfers, each on a stream the controller opens (see `transfer`); aborted when the
    // session ends, so nothing keeps arriving or leaving after "Encerrar".
    let mut transfers = tokio::task::JoinSet::new();
    let mut accepting = true;
    let activity = |id: u64, text: String, state: ActivityState| {
        let _ = events.send(HostEvent::Activity(Activity { id, text, state }));
    };
    let incoming = frames(rd);
    tokio::pin!(incoming);
    let reason = loop {
        tokio::select! {
            frame = incoming.next() => match frame {
                Some(Ok(Message::Request { id, op, access })) => {
                    if running.calls.contains_key(&id) {
                        break "identificador de operação repetido".into();
                    }
                    let activity_id = activity_ids.fetch_add(1, Ordering::Relaxed);
                    let summary = op.summary();
                    activity(activity_id, summary.clone(), ActivityState::Running);
                    let root = config.root.clone();
                    let screen = screen.clone();
                    let cancelled = Arc::new(AtomicBool::new(false));
                    let task = tasks.spawn(tools::CANCELLED.scope(cancelled.clone(), async move {
                        if op.is_screen() {
                            let outcome = match crate::access::check(&op, access, &root) {
                                Err(refusal) => Outcome::err(refusal),
                                Ok(()) => match screen {
                                    Some(s) => s.run(op).await,
                                    None => Outcome::err("the remote user did not allow screen control in this session"),
                                },
                            };
                            outcome.into()
                        } else {
                            tools::execute_request(op, &root, access).await
                        }
                    }));
                    running.calls.insert(id, Call { task, cancelled, activity_id, summary });
                }
                Some(Ok(Message::Cancel { id })) => {
                    if let Some(call) = running.calls.remove(&id) {
                        let activity_id = call.activity_id;
                        drop(call);
                        activity(activity_id, "cancelamento solicitado".into(), ActivityState::Failed);
                    }
                }
                Some(Ok(Message::PtyConsumed)) => {
                    if let Some(credits) = &credits {
                        if credits.available_permits() < PTY_WINDOW / PTY_CHUNK {
                            credits.add_permits(1);
                        }
                    }
                }
                Some(Ok(Message::PtyOpen { cols, rows })) => {
                    // Replace any previous (possibly exited) shell so the user can restart it.
                    pty = None;
                    match Pty::spawn(cols, rows, &config.root, terminal.clone()) {
                        Ok(p) => {
                            pty = Some(p);
                            activity(
                                activity_ids.fetch_add(1, Ordering::Relaxed),
                                "terminal interativo aberto".into(),
                                ActivityState::Info,
                            );
                        }
                        Err(e) => {
                            let terminal = terminal.clone();
                            transfers.spawn(async move {
                                let mut data = format!("\r\n[{e:#}]\r\n").into_bytes();
                                data.truncate(PTY_CHUNK);
                                let _ = terminal.send(Message::PtyOutput { data }).await;
                                let _ = terminal.send(Message::PtyExit { code: None }).await;
                            });
                        }
                    }
                }
                Some(Ok(Message::PtyInput { data })) => {
                    if let Some(p) = &pty { p.write(data) }
                }
                Some(Ok(Message::PtyResize { cols, rows })) => {
                    if let Some(p) = &pty { p.resize(cols, rows) }
                }
                Some(Ok(_)) => {}
                None => break "o controlador desconectou".to_string(),
                Some(Err(e)) => break format!("conexão perdida: {e:#}"),
            },
            Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                if let Some((id, call, reply)) = running.finish(result) {
                    let outcome = reply.outcome;
                    let state = if outcome.ok { ActivityState::Done } else { ActivityState::Failed };
                    activity(call.activity_id, call.summary.clone(), state);
                    let _ = out_tx.send(Message::Response {
                        id,
                        ok: outcome.ok,
                        output: outcome.output,
                        image: outcome.image,
                        version: reply.version,
                        unchanged: reply.unchanged,
                    });
                }
            },
            _ = out_tx.closed() => break "conexão perdida ao enviar dados".into(),
            stream = conn.accept_bi(), if accepting => match stream {
                Ok((send, recv)) => {
                    while transfers.try_join_next().is_some() {}
                    transfers.spawn(transfer_stream(send, recv, config.root.clone(), events.clone(), activity_ids.clone()));
                }
                // The connection is going away; the session stream reports why.
                Err(_) => accepting = false,
            },
            command = end.recv() => match command {
                Some(HostCommand::StopScreen) => {
                    if screen_allowed.swap(false, Ordering::SeqCst) {
                        if screen_revoked {
                            let _ = out_tx.send(Message::ScreenRevoked);
                        }
                        let _ = events.send(HostEvent::ScreenStopped);
                        activity(
                            activity_ids.fetch_add(1, Ordering::Relaxed),
                            "controle da tela retirado".into(),
                            ActivityState::Info,
                        );
                    }
                }
                Some(HostCommand::EndSession) | None => {
                    let _ = out_tx.send(Message::Closed { reason: "o usuário remoto encerrou a sessão".into() });
                    break "sessão encerrada por você".to_string();
                }
            }
        }
    };
    drop(running);
    transfers.abort_all();
    drop(pty); // kills the shell
    tasks.shutdown().await;
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), &mut writer.0).await;
    let _ = events.send(HostEvent::SessionEnded { reason });
    Ok(())
}

struct Call {
    task: tokio::task::AbortHandle,
    cancelled: Arc<AtomicBool>,
    activity_id: u64,
    summary: String,
}

impl Drop for Call {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.task.abort();
    }
}

struct SessionWork {
    allowed: Arc<AtomicBool>,
    calls: HashMap<u64, Call>,
}

impl SessionWork {
    /// The call a task ran, with its reply: an error if the task panicked, which must not end the
    /// session. `None` for a cancelled call, which nobody waits for any more.
    fn finish(&mut self, result: Result<(tokio::task::Id, tools::Reply), JoinError>) -> Option<(u64, Call, tools::Reply)> {
        let (task, reply) = match result {
            Ok(done) => done,
            Err(e) => (e.id(), Outcome::err(format!("the operation failed: {e}")).into()),
        };
        let id = *self.calls.iter().find(|(_, call)| call.task.id() == task)?.0;
        Some((id, self.calls.remove(&id)?, reply))
    }
}

impl Drop for SessionWork {
    fn drop(&mut self) {
        self.allowed.store(false, Ordering::SeqCst);
        self.calls.clear();
    }
}

/// The stream owns the partial read even when another branch wins the session select.
fn frames<R: AsyncRead + Unpin>(reader: R) -> impl Stream<Item = Result<Message>> {
    futures_util::stream::unfold(reader, |mut reader| async move {
        let frame = read_frame(&mut reader).await.transpose()?;
        Some((frame, reader))
    })
}

/// Sends the session's messages, control ones first. Terminal output already waiting goes out in
/// one frame of up to `PTY_CHUNK`: a credit pays for a frame, and shells print in small pieces.
async fn write_messages(
    mut wr: impl AsyncWrite + Unpin,
    mut control: mpsc::UnboundedReceiver<Message>,
    mut terminal: mpsc::Receiver<Message>,
    credits: Option<Arc<Semaphore>>,
) {
    // Received but not sent: it waits for a credit, or did not fit in the frame before it.
    let mut held = None;
    loop {
        let next = async {
            if held.is_none() {
                held = Some(terminal.recv().await?);
            }
            if let (Some(Message::PtyOutput { .. }), Some(credits)) = (&held, &credits) {
                credits.acquire().await.expect("credits stay open").forget();
            }
            let mut msg = held.take()?;
            if let Message::PtyOutput { data } = &mut msg {
                while let Ok(more) = terminal.try_recv() {
                    match more {
                        Message::PtyOutput { data: more } if data.len() + more.len() <= PTY_CHUNK => data.extend(more),
                        other => {
                            held = Some(other);
                            break;
                        }
                    }
                }
            }
            Some(msg)
        };
        let msg = tokio::select! {
            biased;
            control = control.recv() => control,
            output = next => output,
        };
        let Some(msg) = msg else { break };
        if write_frame(&mut wr, &msg).await.is_err() || matches!(msg, Message::Closed { .. }) {
            break;
        }
    }
}

/// One transfer stream: its request, answered and shown in the activity log.
async fn transfer_stream(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    root: PathBuf,
    events: mpsc::UnboundedSender<HostEvent>,
    activity_ids: Arc<AtomicU64>,
) {
    let Ok(Ok(request)) = tokio::time::timeout(HELLO_TIMEOUT, transfer::read_request(&mut recv)).await else {
        return;
    };
    let id = activity_ids.fetch_add(1, Ordering::Relaxed);
    let text = request.summary();
    let _ = events.send(HostEvent::Activity(Activity {
        id,
        text: text.clone(),
        state: ActivityState::Running,
    }));
    let result = transfer::serve(request, &mut recv, &mut send, &root).await;
    let _ = send.finish();
    let state = if result.is_ok() {
        ActivityState::Done
    } else {
        ActivityState::Failed
    };
    let _ = events.send(HostEvent::Activity(Activity { id, text, state }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;

    #[test]
    fn a_controller_name_is_one_short_visible_line() {
        let name = |raw: &str| shown_name(raw, UNNAMED);
        assert_eq!(name("João’s MacBook (2)"), "João’s MacBook (2)");
        assert_eq!(name(" a\r\n\n\tb\u{0}c\u{2028}d\u{a0}\u{3000}e "), "a b c d e");
        assert_eq!(name("\u{202e}a\u{2066}b\u{200b}c\u{feff}\u{e0041}"), "abc");
        for empty in ["", " \n\u{7}", "\u{200b}\u{3164}\u{2800}"] {
            assert_eq!(name(empty), UNNAMED);
        }
        assert_eq!(name(&"á".repeat(MAX_NAME)), "á".repeat(MAX_NAME));
        assert_eq!(name(&"á".repeat(5000)), format!("{}…", "á".repeat(MAX_NAME - 1)));
    }

    #[tokio::test]
    async fn a_failed_connection_goes_to_the_log_and_the_host_keeps_serving() {
        let config = net::NetConfig {
            port: 0,
            stun_servers: Vec::new(),
            dht: net::DhtMode::Off,
            port_mapping: false,
            discovery_port: None,
            host: false,
            log: None,
        };
        let node = Node::start(identity::Identity::generate(), config).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], node.port()));
        let config = HostConfig {
            name: "host".into(),
            root: std::env::temp_dir(),
        };
        let (_handle, mut events) = start(config, node.clone());
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let runtime = Arc::new(quinn::TokioRuntime);
        let client = quinn::Endpoint::new(net::tls::endpoint_config(), None, socket, runtime).unwrap();
        let tls = net::tls::client_config(&identity::Identity::generate(), node.identity().public_key()).unwrap();
        let hello = Message::Hello {
            version: PROTOCOL_VERSION,
            target_id: node.identity().id.clone(),
            client_name: "Suporte.\r\n\n\u{202e}Clique\u{200b} em   Aceitar\n\n\n".into(),
            client_os: "\u{200b}\n".into(),
            screen_revoked: true,
            pty_credit: true,
        };
        // The first connection breaks the protocol; the second one is a normal request.
        for first in [Message::Pending, hello] {
            let connecting = client.connect_with(tls.clone(), addr, net::tls::SERVER_NAME).unwrap();
            let conn = connecting.await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_frame(&mut send, &first).await.unwrap();
            let event = tokio::time::timeout(Duration::from_secs(15), events.recv());
            let event = event.await.unwrap().unwrap();
            let request = match (first, event) {
                (Message::Pending, HostEvent::Activity(a)) if a.state == ActivityState::Failed => continue,
                (Message::Hello { .. }, HostEvent::Incoming(request)) => request,
                (_, other) => panic!("{other:?}"),
            };
            let shown = "Suporte. Clique em Aceitar";
            assert_eq!(request.client_name, shown);
            assert_eq!(request.client_os, UNKNOWN_SYSTEM);
            // The same call as the dialog's button. No screen tool runs, so the screen is not touched.
            request.accept(true);
            let event = tokio::time::timeout(Duration::from_secs(15), events.recv());
            match event.await.unwrap().unwrap() {
                HostEvent::SessionStarted { client_name, screen, .. } => {
                    assert_eq!(client_name, shown);
                    assert!(screen);
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(read_frame(&mut recv).await.unwrap(), Some(Message::Pending));
            let accepted = read_frame(&mut recv).await.unwrap();
            assert!(matches!(accepted, Some(Message::Accepted { host, .. }) if host.screen));
        }
    }

    #[tokio::test]
    async fn partial_frame_survives_other_session_events() {
        for split in [2, 4, 9] {
            let first = Message::PtyInput { data: vec![1, 2, 3] };
            let second = Message::PtyOpen { cols: 80, rows: 24 };
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &first).await.unwrap();
            write_frame(&mut bytes, &second).await.unwrap();
            let (mut tx, rd) = tokio::io::duplex(bytes.len());
            let stream = frames(rd);
            tokio::pin!(stream);
            tx.write_all(&bytes[..split]).await.unwrap();
            for _ in 0..2 {
                tokio::select! {
                    biased;
                    _ = stream.next() => panic!("incomplete frame"),
                    _ = std::future::ready(()) => {}
                }
            }
            tx.write_all(&bytes[split..]).await.unwrap();
            drop(tx);
            assert_eq!(stream.next().await.unwrap().unwrap(), first);
            assert_eq!(stream.next().await.unwrap().unwrap(), second);
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn full_terminal_window_never_blocks_control() {
        let (wr, mut rd) = tokio::io::duplex(64);
        let (control, messages) = mpsc::unbounded_channel();
        let slots = PTY_WINDOW / PTY_CHUNK;
        let (terminal, output) = mpsc::channel(slots);
        let credits = Arc::new(Semaphore::new(0));
        for i in 0..slots {
            let data = vec![i as u8; PTY_CHUNK];
            terminal.try_send(Message::PtyOutput { data }).unwrap();
        }
        assert!(terminal.try_send(Message::PtyExit { code: None }).is_err());
        let task = tokio::spawn(write_messages(wr, messages, output, Some(credits.clone())));
        let reply = Message::Response {
            id: 3,
            ok: true,
            output: "ok".into(),
            image: None,
            version: None,
            unchanged: None,
        };
        let closed = Message::Closed { reason: "fim".into() };
        tokio::time::timeout(Duration::from_secs(5), async {
            control.send(reply.clone()).unwrap();
            assert_eq!(read_frame(&mut rd).await.unwrap(), Some(reply));
            for i in 0..2 {
                credits.add_permits(1);
                let data = vec![i; PTY_CHUNK];
                let expected = Message::PtyOutput { data };
                assert_eq!(read_frame(&mut rd).await.unwrap(), Some(expected));
            }
            control.send(closed.clone()).unwrap();
            assert_eq!(read_frame(&mut rd).await.unwrap(), Some(closed));
            task.await.unwrap();
        })
        .await
        .unwrap();
        assert!(terminal.is_closed());
    }

    #[tokio::test]
    async fn waiting_output_shares_a_frame_and_a_credit() {
        for credits in [None, Some(Arc::new(Semaphore::new(3)))] {
            let (wr, mut rd) = tokio::io::duplex(4 * PTY_CHUNK);
            let (control, messages) = mpsc::unbounded_channel();
            let (terminal, output) = mpsc::channel(PTY_WINDOW / PTY_CHUNK);
            let out = |byte: u8, len: usize| Message::PtyOutput { data: vec![byte; len] };
            let half = PTY_CHUNK / 2;
            let exit = Message::PtyExit { code: Some(0) };
            for msg in [out(1, half), out(1, half), out(2, 5), exit.clone(), out(3, 1), out(3, 2)] {
                terminal.try_send(msg).unwrap();
            }
            let task = tokio::spawn(write_messages(wr, messages, output, credits.clone()));
            tokio::time::timeout(Duration::from_secs(5), async {
                // In order, never over the limit, and never across a shell's exit.
                for expected in [out(1, PTY_CHUNK), out(2, 5), exit, out(3, 3)] {
                    assert_eq!(read_frame(&mut rd).await.unwrap(), Some(expected));
                }
                drop(control);
                task.await.unwrap();
            })
            .await
            .unwrap();
            assert!(credits.is_none_or(|c| c.available_permits() == 0));
        }
    }

    #[tokio::test]
    async fn a_panic_answers_its_own_call_and_no_other() {
        let mut tasks = tokio::task::JoinSet::<tools::Reply>::new();
        let mut work = SessionWork {
            allowed: Arc::new(AtomicBool::new(true)),
            calls: HashMap::new(),
        };
        for id in 1..=3 {
            let task = tasks.spawn(async move {
                match id {
                    1 => panic!("broken file"),
                    2 => Outcome::ok("fine").into(),
                    _ => std::future::pending().await,
                }
            });
            let call = Call {
                task,
                cancelled: Arc::default(),
                activity_id: id,
                summary: "test".into(),
            };
            work.calls.insert(id, call);
        }
        drop(work.calls.remove(&3)); // cancelled
        let mut answers = HashMap::new();
        while let Some(result) = tasks.join_next_with_id().await {
            if let Some((id, call, reply)) = work.finish(result) {
                assert_eq!(call.activity_id, id);
                answers.insert(id, reply.outcome);
            }
        }
        assert_eq!(answers.len(), 2);
        assert!(!answers[&1].ok && answers[&1].output.contains("broken file"));
        assert_eq!(answers[&2], Outcome::ok("fine"));
        assert!(work.calls.is_empty() && work.allowed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dropping_session_work_revokes_and_aborts_every_call() {
        let allowed = Arc::new(AtomicBool::new(true));
        let cancelled = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(std::future::pending::<()>());
        let call = Call {
            task: task.abort_handle(),
            cancelled: cancelled.clone(),
            activity_id: 1,
            summary: "test".into(),
        };
        drop(SessionWork {
            allowed: allowed.clone(),
            calls: HashMap::from([(1, call)]),
        });
        assert!(!allowed.load(Ordering::SeqCst));
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(task.await.unwrap_err().is_cancelled());
    }
}

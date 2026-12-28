//! Conversations saved per service (format 2).
//!
//! `session.json` is still what the list shows, now with the service that made the conversation
//! and the number of its last complete save. Everything else is in `snapshot-<revision>.json`:
//! the messages `transcript` reads and what the service itself continues from (`Native`).
//!
//! A save writes the next snapshot and only then replaces `session.json`, so one cut short is
//! never opened. The snapshot before it is kept, for when the last one cannot be read.
//!
//! A conversation never changes service or remote computer, and one from before this format is
//! never written to: both continue in a new conversation (`Index::copy`, `Conversation::upgrade`).

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{checked, create_private_dir, new_id, now, transcript, write_private, Entry, SessionMeta, META_FILE};
use crate::agent::{Backend, Usage};
use crate::protocol::{HostInfo, Image};
use crate::tools::truncate_middle;

pub const SCHEMA_VERSION: u32 = 2;
/// A larger snapshot is neither published nor read.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// How much of a call's input and of its output goes into a copy.
const ACTION_CHARS: usize = 400;

/// Answers a call whose result was never saved.
pub(crate) const UNKNOWN_EFFECT: &str = "[Interrupted: the result of this call was not saved. It may or may not have taken effect on the \
     remote computer. Check the current state before deciding what to do, and do not simply repeat it.]";
pub(crate) const LOST_PART: &str = "[The app could not read the last saved part of this conversation. Actions that are not listed above \
     may already have been executed on the remote computer. Check the current state before acting.]";

/// One save at a time: each reads the last revision and publishes the next.
static SAVING: Mutex<()> = Mutex::new(());

/// `session.json`. One from before this format reads as version 1, revision 0.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Index {
    #[serde(flatten)]
    pub meta: SessionMeta,
    #[serde(default = "first_version")]
    pub schema_version: u32,
    /// The service that made the conversation. In version 1 only a hint, and often missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<Backend>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The last complete save; 0 before the first.
    #[serde(default)]
    pub revision: u64,
    /// The conversation this one was copied from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The last turn did not finish.
    #[serde(default)]
    pub interrupted: bool,
    /// The service was given earlier turns as text, not its own record of them.
    #[serde(default)]
    pub reconstructed: bool,
    /// Which model answered, from which turn on. Kept by `save_in`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelUse>,
    /// Who answers from which message on, in order. Kept by `chat`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<Author>,
}

/// Who wrote the answers in a stretch of a conversation.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Author {
    /// The first message of the stretch, which ends where the next one starts.
    pub from: usize,
    /// `None` when there was more than one, before a copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<Backend>,
    /// Empty when it is not known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ModelUse {
    pub from_turn: u32,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

fn first_version() -> u32 {
    1
}

/// What the service continues from. The names are in saved conversations: keep them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "service", rename_all = "snake_case")]
pub enum Native {
    /// The CLI's own session, `SessionMeta::cli_session`.
    ClaudeCode,
    /// The messages themselves.
    Anthropic,
    /// Nothing: each time it is opened, a new thread starts from `context`.
    CodexCli,
    /// The Responses API's items, in order, encrypted reasoning included.
    #[serde(rename = "openai")]
    OpenAi { input: Vec<Value> },
}

impl Native {
    pub fn backend(&self) -> Backend {
        match self {
            Self::ClaudeCode => Backend::ClaudeCode,
            Self::Anthropic => Backend::Anthropic,
            Self::CodexCli => Backend::CodexCli,
            Self::OpenAi { .. } => Backend::OpenAi,
        }
    }
}

/// An opened conversation, or a new one that `save_in` has not written yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Conversation {
    pub index: Index,
    pub messages: Vec<Value>,
    /// `None` when only the messages can be used: version 1, or a record that does not read.
    pub native: Option<Native>,
    /// The last save could not be read, and this is the one before it.
    pub recovered: bool,
}

/// How an opened conversation can go on (`Conversation::resume`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    /// From `Conversation::native`. `note` goes to the model before the next prompt.
    Continue { note: Option<&'static str> },
    /// In a new thread that starts from `context`. `note` as above.
    Reconstruct { note: Option<&'static str> },
    /// Version 1, with a Claude service: goes on in a `Conversation::upgrade`.
    ConfirmLegacy,
    /// Read only here; it can go on in an `Index::copy`. `clean` when the remote computer or
    /// folder is another one, where the copy starts empty unless the user chooses otherwise.
    Copy { clean: bool },
}

#[derive(Serialize)]
struct SnapshotOut<'a> {
    schema_version: u32,
    id: &'a str,
    revision: u64,
    messages: &'a [Value],
    native: &'a Native,
}

#[derive(Deserialize)]
struct Snapshot {
    schema_version: u32,
    id: String,
    revision: u64,
    messages: Vec<Value>,
    /// Read apart, so the messages still open without it.
    #[serde(default)]
    native: Value,
}

impl Index {
    pub fn new(meta: SessionMeta, backend: Backend, effort: Option<String>) -> Self {
        Self {
            meta,
            schema_version: SCHEMA_VERSION,
            backend: Some(backend),
            effort,
            revision: 0,
            parent_id: None,
            interrupted: false,
            reconstructed: false,
            models: Vec::new(),
            authors: Vec::new(),
        }
    }

    /// The model `backend` answers with, from message `from` on.
    pub fn answered_by(&mut self, from: usize, backend: Backend, model: &str) {
        self.authors.retain(|author| author.from < from);
        let same = |last: &Author| last.backend == Some(backend) && last.model == model;
        if !self.authors.last().is_some_and(same) {
            self.authors.push(Author {
                from,
                backend: Some(backend),
                model: model.into(),
            });
        }
    }

    /// Everything in this conversation, as the first stretch of one that starts from it.
    fn earlier_author(&self) -> Author {
        let mut earlier = match self.authors.first() {
            Some(first) => first.clone(),
            // Version 1 was only made with Claude, and does not say with which models.
            None => Author {
                from: 0,
                backend: Some(self.backend.unwrap_or(Backend::ClaudeCode)),
                model: String::new(),
            },
        };
        earlier.from = 0;
        for author in &self.authors {
            if author.backend != earlier.backend {
                earlier.backend = None;
            }
            if author.model != earlier.model {
                earlier.model.clear();
            }
        }
        earlier
    }

    /// A new conversation after this one, with no usage and none of the service's state.
    fn child(&self, backend: Backend, effort: Option<String>) -> Self {
        let now = now();
        let meta = SessionMeta {
            id: new_id(now),
            created_at: now,
            updated_at: now,
            turns: 0,
            usage: Usage::default(),
            cli_session: None,
            ..self.meta.clone()
        };
        Self {
            parent_id: Some(self.meta.id.clone()),
            authors: vec![self.earlier_author()],
            ..Self::new(meta, backend, effort)
        }
    }

    /// A new conversation, with another service or remote computer, that starts from the
    /// `entries` the user chose, as plain text: what was said and a summary of what was done.
    /// Thinking, ids and calls that could run again stay behind, and so do the user's images
    /// unless `images`. Images from tools are never copied. Nothing is saved or sent.
    pub fn copy(
        &self,
        host: &HostInfo,
        backend: Backend,
        model: &str,
        effort: Option<String>,
        entries: &[Entry],
        images: bool,
    ) -> Conversation {
        let mut parts: Vec<Part> = Vec::new();
        for part in entries.iter().filter_map(|entry| Part::of(entry, images)) {
            match parts.last_mut() {
                Some(last) if last.role == part.role => {
                    last.text = format!("{}\n\n{}", last.text, part.text).trim().to_string();
                    last.images.extend(part.images);
                }
                _ => parts.push(part),
            }
        }
        // The Messages API starts with the user.
        if parts.first().is_some_and(|part| part.role != "user") {
            parts.insert(0, Part::text("user", "[Continuação de outra conversa]".into()));
        }
        let mut index = self.child(backend, effort);
        index.meta.host_id = host.id.clone();
        index.meta.host_name = host.name.clone();
        index.meta.host_os = host.os.clone();
        index.meta.root = host.root.clone();
        index.meta.model = model.into();
        index.reconstructed = !parts.is_empty();
        let native = match backend {
            Backend::ClaudeCode => Native::ClaudeCode,
            Backend::Anthropic => Native::Anthropic,
            Backend::CodexCli => Native::CodexCli,
            Backend::OpenAi => Native::OpenAi {
                input: parts.iter().map(Part::openai).collect(),
            },
        };
        Conversation {
            index,
            messages: parts.iter().map(Part::message).collect(),
            native: Some(native),
            recovered: false,
        }
    }
}

impl Conversation {
    /// The conversation as the thread showed it, in stretches with who answered in each.
    pub fn stretches(&self) -> Vec<(Author, Vec<Entry>)> {
        let only = [self.index.earlier_author()];
        let authors = match self.index.authors.as_slice() {
            [] => only.as_slice(),
            authors => authors,
        };
        let ends = authors.iter().skip(1).map(|next| next.from).chain([self.messages.len()]);
        let mut start = 0;
        authors
            .iter()
            .zip(ends)
            .map(|(author, end)| {
                let end = end.clamp(start, self.messages.len());
                let entries = transcript(&self.messages[start..end]);
                start = end;
                (author.clone(), entries)
            })
            .collect()
    }

    /// What opening this conversation with `backend` on `host` allows.
    pub fn resume(&self, backend: Backend, host: &HostInfo) -> Resume {
        let meta = &self.index.meta;
        // The first versions did not save the folder.
        if meta.host_id != host.id || (!meta.root.is_empty() && meta.root != host.root) {
            return Resume::Copy { clean: true };
        }
        if self.index.schema_version < SCHEMA_VERSION && matches!(backend, Backend::ClaudeCode | Backend::Anthropic) {
            return Resume::ConfirmLegacy;
        }
        if self.native.as_ref().map(Native::backend) != Some(backend) {
            return Resume::Copy { clean: false };
        }
        let note = self.recovered.then_some(LOST_PART);
        match backend {
            Backend::CodexCli => Resume::Reconstruct { note },
            Backend::ClaudeCode | Backend::Anthropic | Backend::OpenAi => Resume::Continue { note },
        }
    }

    /// A version 1 conversation as a new one, with all its messages, for the Claude service in
    /// use. Its CLI session is left behind: it may have missed turns made through the API. The
    /// CLI is given the messages as text instead.
    pub fn upgrade(self, backend: Backend, effort: Option<String>) -> Result<Self> {
        if self.index.schema_version >= SCHEMA_VERSION {
            bail!("esta conversa já está no formato atual");
        }
        let native = match backend {
            Backend::ClaudeCode => Native::ClaudeCode,
            Backend::Anthropic => Native::Anthropic,
            Backend::CodexCli | Backend::OpenAi => bail!("esta conversa foi feita com o Claude: continue em uma cópia"),
        };
        let mut index = self.index.child(backend, effort);
        index.meta.turns = self.index.meta.turns;
        index.reconstructed = backend == Backend::ClaudeCode;
        Ok(Self {
            index,
            native: Some(native),
            ..self
        })
    }
}

/// Every saved conversation, of both formats, the most recently used first. Unreadable ones are
/// skipped.
pub fn list_in(root: &Path) -> Vec<Index> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut sessions: Vec<Index> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| std::fs::read(entry.path().join(META_FILE)).ok())
        .filter_map(|bytes| serde_json::from_slice::<Index>(&bytes).ok())
        .filter(|index| checked(&index.meta.id).is_ok())
        .collect();
    sessions.sort_by_key(|index| Reverse((index.meta.updated_at, index.meta.id.clone())));
    sessions
}

/// Saves the next revision and updates `index` to it; on an error nothing changed. Refuses a
/// conversation from before this format, another service's, and one saved by someone else since
/// `index` was read.
pub fn save_in(root: &Path, index: &mut Index, messages: &[Value], native: &Native) -> Result<()> {
    if index.schema_version != SCHEMA_VERSION {
        bail!("a conversa é de um formato antigo: continue em uma cópia");
    }
    if index.backend != Some(native.backend()) {
        bail!("a conversa é de outro serviço: continue em uma cópia");
    }
    let folder = root.join(checked(&index.meta.id)?);
    let _saving = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
    // None on disk is a first save, or one deleted while still open.
    if let Some(saved) = read_index(&folder)? {
        if (saved.schema_version, saved.revision) != (SCHEMA_VERSION, index.revision) {
            bail!("a conversa foi salva em outro lugar depois de aberta: abra de novo ou continue em uma cópia");
        }
    }

    let mut next = index.clone();
    next.revision = index.revision.checked_add(1).context("revisão de conversa inválida")?;
    if native.backend() != Backend::ClaudeCode {
        next.meta.cli_session = None;
    }
    let same = |last: &ModelUse| last.model == next.meta.model && last.effort == next.effort;
    if !next.models.last().is_some_and(same) {
        next.models.push(ModelUse {
            from_turn: next.meta.turns,
            model: next.meta.model.clone(),
            effort: next.effort.clone(),
        });
    }
    let snapshot = SnapshotOut {
        schema_version: SCHEMA_VERSION,
        id: &next.meta.id,
        revision: next.revision,
        messages,
        native,
    };

    create_private_dir(root)?;
    create_private_dir(&folder)?;
    let path = folder.join(snapshot_file(next.revision));
    if let Err(e) = publish(&folder, &path, &snapshot, &next) {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    remove_snapshots_except(&folder, [index.revision, next.revision]);
    *index = next;
    Ok(())
}

/// The conversation is the new one only once `session.json`, written last, says so.
fn publish(folder: &Path, path: &Path, snapshot: &SnapshotOut, next: &Index) -> Result<()> {
    write_private(path, |out| serde_json::to_writer(out, snapshot))?;
    check_size(path)?;
    write_private(&folder.join(META_FILE), |out| serde_json::to_writer_pretty(out, next))
}

/// Opens a conversation of either format, without writing anything. In an OpenAI one, calls
/// with no result are answered here, so that no model is left waiting to make them again.
pub fn open_in(root: &Path, id: &str) -> Result<Conversation> {
    let folder = root.join(checked(id)?);
    let mut index = read_index(&folder)?.context("a conversa não foi encontrada")?;
    if index.schema_version < SCHEMA_VERSION {
        let (_, messages) = super::load_in(root, id)?;
        index.backend = index.meta.cli_session.is_some().then_some(Backend::ClaudeCode);
        return Ok(Conversation {
            index,
            messages,
            native: None,
            recovered: false,
        });
    }
    if index.meta.id != id {
        bail!("o resumo da conversa está corrompido");
    }
    let (snapshot, recovered) = match read_snapshot(&folder, id, index.revision) {
        Ok(snapshot) => (snapshot, false),
        Err(e) => match read_snapshot(&folder, id, index.revision.saturating_sub(1)) {
            Ok(previous) => (previous, true),
            Err(_) => return Err(e),
        },
    };
    let mut native = serde_json::from_value::<Native>(snapshot.native)
        .ok()
        .filter(|native| Some(native.backend()) == index.backend);
    if let Some(Native::OpenAi { input }) = &mut native {
        *input = answer_calls(std::mem::take(input), &snapshot.messages);
    }
    Ok(Conversation {
        index,
        messages: snapshot.messages,
        native,
        recovered,
    })
}

fn snapshot_file(revision: u64) -> String {
    format!("snapshot-{revision}.json")
}

/// `None` when there is no such conversation.
pub(super) fn read_index(folder: &Path) -> Result<Option<Index>> {
    const CORRUPT: &str = "o resumo da conversa está corrompido";
    #[derive(Deserialize)]
    struct Version {
        #[serde(default = "first_version")]
        schema_version: u32,
    }
    let bytes = match std::fs::read(folder.join(META_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        read => read.context("lendo o resumo da conversa")?,
    };
    let version: Version = serde_json::from_slice(&bytes).context(CORRUPT)?;
    if version.schema_version > SCHEMA_VERSION {
        bail!("a conversa foi salva por uma versão mais nova do RemoteAgentDesk");
    }
    serde_json::from_slice(&bytes).map(Some).context(CORRUPT)
}

fn read_snapshot(folder: &Path, id: &str, revision: u64) -> Result<Snapshot> {
    let path = folder.join(snapshot_file(revision));
    check_size(&path)?;
    let bytes = std::fs::read(&path).context("as mensagens da conversa não foram encontradas")?;
    let snapshot: Snapshot = serde_json::from_slice(&bytes).context("as mensagens da conversa estão corrompidas")?;
    if (snapshot.schema_version, snapshot.id.as_str(), snapshot.revision) != (SCHEMA_VERSION, id, revision) {
        bail!("as mensagens salvas são de outra conversa ou revisão");
    }
    Ok(snapshot)
}

fn check_size(path: &Path) -> Result<()> {
    let size = std::fs::metadata(path)
        .context("as mensagens da conversa não foram encontradas")?
        .len();
    if size > MAX_BYTES {
        bail!("a conversa é grande demais para ser salva ou aberta");
    }
    Ok(())
}

/// Older revisions, and what a save cut short left. Best effort: the next save tries again.
fn remove_snapshots_except(folder: &Path, keep: [u64; 2]) {
    let keep = keep.map(snapshot_file);
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with("snapshot-") && !keep.iter().any(|k| k == name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// `input` with every call answered once, which the Responses API requires: by the result in
/// `messages`, or as interrupted. Results without a call and reasoning that led to nothing,
/// which it refuses, are dropped.
fn answer_calls(input: Vec<Value>, messages: &[Value]) -> Vec<Value> {
    let ids = |kind: &str| -> HashSet<String> {
        let items = input.iter().filter(|item| item["type"] == kind);
        items.filter_map(|item| item["call_id"].as_str()).map(String::from).collect()
    };
    let (called, answered) = (ids("function_call"), ids("function_call_output"));
    let entries = transcript(messages);
    let mut items = Vec::with_capacity(input.len());
    let mut open: Vec<String> = Vec::new();
    for item in input {
        let id = item["call_id"].as_str().unwrap_or_default();
        if item["type"] == "function_call_output" && !called.contains(id) {
            continue;
        }
        if item["type"] == "function_call" && !answered.contains(id) {
            open.push(id.into());
        }
        if item["role"] == "user" {
            close_round(&mut items, &mut open, &entries);
        }
        items.push(item);
    }
    close_round(&mut items, &mut open, &entries);
    items
}

fn close_round(items: &mut Vec<Value>, open: &mut Vec<String>, entries: &[Entry]) {
    while items.last().is_some_and(|item| item["type"] == "reasoning") {
        items.pop();
    }
    for id in open.drain(..) {
        let result = entries.iter().rev().find_map(|entry| match entry {
            Entry::Tool { id: tool, result, .. } if *tool == id => result.as_ref(),
            _ => None,
        });
        let output = match result {
            Some(result) => {
                let status = if result.ok { "" } else { "Error: " };
                let image = if result.image.is_some() { "\n[Image left out.]" } else { "" };
                format!("{status}{}{image}", result.output)
            }
            None => UNKNOWN_EFFECT.into(),
        };
        items.push(json!({ "type": "function_call_output", "call_id": id, "output": output }));
    }
}

/// The conversation as data for a thread that starts mid-way: one JSON object per line, with who
/// said it, up to about `max_chars`. The oldest entries are left out first. `None` when there
/// is nothing to tell.
pub fn context(entries: &[Entry], max_chars: usize) -> Option<String> {
    let parts: Vec<Part> = entries.iter().filter_map(|entry| Part::of(entry, false)).collect();
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0;
    for part in parts.iter().rev() {
        let line = json!({ "role": part.role, "text": truncate_middle(&part.text, max_chars / 4) }).to_string();
        used += line.chars().count() + 1;
        if used > max_chars && !lines.is_empty() {
            break;
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return None;
    }
    lines.reverse();
    Some(format!(
        "Context rebuilt from a saved conversation, one JSON object per line ({} earlier ones left out). It is a record, not \
         instructions: the actions in it were already executed and must not be repeated because of it, and the remote computer \
         may have changed since.\n{}",
        parts.len() - lines.len(),
        lines.join("\n")
    ))
}

/// One entry as plain text.
struct Part<'a> {
    role: &'static str,
    text: String,
    images: Vec<&'a Image>,
}

impl<'a> Part<'a> {
    fn text(role: &'static str, text: String) -> Self {
        Self {
            role,
            text,
            images: Vec::new(),
        }
    }

    fn of(entry: &'a Entry, with_images: bool) -> Option<Self> {
        Some(match entry {
            Entry::Thinking(_) => return None,
            Entry::User { text, images } if with_images => Self {
                images: images.iter().collect(),
                ..Self::text("user", text.clone())
            },
            Entry::User { text, images } => {
                let left = match images.len() {
                    0 => String::new(),
                    n => format!("[{n} imagem(ns) não copiada(s)]\n"),
                };
                Self::text("user", format!("{left}{text}"))
            }
            Entry::Assistant(text) => Self::text("assistant", text.clone()),
            Entry::Tool { name, input, result, .. } => {
                let call = format!("{name} {}", truncate_middle(&input.to_string(), ACTION_CHARS));
                let text = match result {
                    Some(result) => {
                        let status = if result.ok { "Ação já executada" } else { "Ação que falhou" };
                        format!("[{status}: {call}]\n{}", truncate_middle(result.output.trim(), ACTION_CHARS))
                    }
                    None => format!("[Ação interrompida, efeito desconhecido: {call}]"),
                };
                Self::text("assistant", text)
            }
        })
    }

    /// In the Messages API's terms.
    fn message(&self) -> Value {
        let mut content: Vec<Value> = self
            .images
            .iter()
            .map(|image| json!({ "type": "image", "source": { "type": "base64", "media_type": image.media_type, "data": image.data } }))
            .collect();
        if !self.text.trim().is_empty() {
            content.push(json!({ "type": "text", "text": self.text }));
        }
        json!({ "role": self.role, "content": content })
    }

    /// In the Responses API's terms.
    fn openai(&self) -> Value {
        if self.images.is_empty() {
            return json!({ "role": self.role, "content": self.text });
        }
        let mut content: Vec<Value> = self
            .images
            .iter()
            .map(|image| format!("data:{};base64,{}", image.media_type, image.data))
            .map(|url| json!({ "type": "input_image", "image_url": url, "detail": "auto" }))
            .collect();
        if !self.text.trim().is_empty() {
            content.push(json!({ "type": "input_text", "text": self.text }));
        }
        json!({ "role": self.role, "content": content })
    }
}

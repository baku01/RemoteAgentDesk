//! Conversations saved per service (format 2).
//!
//! `session.json` is still what the list shows, now with the service that made the conversation
//! and the number of its last complete save. Everything else is in `snapshot-<revision>.json`:
//! the messages `transcript` reads and what the service itself continues from (`Native`). For
//! the OpenAI API that is the whole conversation too, so the messages are left out of the file
//! and made again from it.
//!
//! A save writes the next snapshot and only then replaces `session.json`, so one cut short is
//! never opened. The snapshot before it is kept, for when the last one cannot be read.
//!
//! A conversation never changes service or remote computer, and one from before this format is
//! never written to: both continue in a new conversation, with all the messages between the
//! Claude services (`Conversation::upgrade`) and as text otherwise (`Index::copy`).

use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{checked, create_private_dir, new_id, now, transcript, write_private, Entry, SessionMeta, META_FILE};
use crate::agent::{openai, Backend, Usage};
use crate::protocol::{HostInfo, Image};
use crate::tools::truncate_middle;

pub const SCHEMA_VERSION: u32 = 2;
/// A larger snapshot is not read, so one is saved without the oldest images from tools.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const TOO_LARGE: &str = "a conversa é grande demais para ser salva ou aberta";
/// In the place of each image that a snapshot leaves out.
const IMAGE_LEFT_OUT: &str = "[Older image left out: the conversation was too large to be saved with it.]";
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
    /// `SessionMeta::cli_session` is still the one of the conversation this was made from: the
    /// next turn goes on in a fork of it, and never in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fork_session: bool,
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
    OpenAi {
        #[serde(with = "shared")]
        input: Arc<Vec<Value>>,
    },
}

/// Serde takes an `Arc` only with a feature of its own.
mod shared {
    use super::*;

    pub fn serialize<S: serde::Serializer>(items: &Arc<Vec<Value>>, serializer: S) -> Result<S::Ok, S::Error> {
        items.as_slice().serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Arc<Vec<Value>>, D::Error> {
        Vec::deserialize(deserializer).map(Arc::new)
    }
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
    /// Read only here; it can go on in an `Index::copy`, or with all its messages in an `upgrade`
    /// (see `Conversation::keeps_messages_in`). `clean` when the remote computer or folder is
    /// another one, where the copy starts empty unless the user chooses otherwise.
    Copy { clean: bool },
}

#[derive(Serialize)]
struct SnapshotOut<'a> {
    schema_version: u32,
    id: &'a str,
    revision: u64,
    messages: &'a [Value],
    native: NativeOut<'a>,
}

/// `Native` as it is written, by reference.
#[derive(Serialize)]
struct NativeOut<'a> {
    service: Backend,
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<&'a [Value]>,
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
            fork_session: false,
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
                input: Arc::new(parts.iter().map(Part::openai).collect()),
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

    /// Whether `upgrade` can take it to `backend`: the Claude services have the same messages.
    pub fn keeps_messages_in(&self, backend: Backend) -> bool {
        let claude = |backend| matches!(backend, Backend::ClaudeCode | Backend::Anthropic);
        // Version 1 was only made with Claude.
        claude(backend) && self.index.backend.is_none_or(claude)
    }

    /// A version 1 conversation, or one of the other Claude service, as a new one with all its
    /// messages. The CLI does not take them, only a session of its own: it goes on from a fork
    /// of the one this had, or else is given the messages as text (`Index::reconstructed`).
    pub fn upgrade(self, backend: Backend, effort: Option<String>) -> Result<Self> {
        if self.native.as_ref().map(Native::backend) == Some(backend) {
            bail!("esta conversa já está no formato atual");
        }
        if !self.keeps_messages_in(backend) {
            bail!("esta conversa só continua com outro serviço em uma cópia");
        }
        let mut index = self.index.child(backend, effort);
        index.meta.turns = self.index.meta.turns;
        let native = if backend == Backend::ClaudeCode {
            index.meta.cli_session.clone_from(&self.index.meta.cli_session);
            index.fork_session = index.meta.cli_session.is_some();
            index.reconstructed = !index.fork_session;
            Native::ClaudeCode
        } else {
            Native::Anthropic
        };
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
/// `index` was read. `messages` are not used for the OpenAI API, whose items are enough.
pub fn save_in(root: &Path, index: &mut Index, messages: &[Value], native: &Native) -> Result<()> {
    save_within(MAX_BYTES, root, index, messages, native)
}

fn save_within(limit: u64, root: &Path, index: &mut Index, messages: &[Value], native: &Native) -> Result<()> {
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
        next.fork_session = false;
    }
    let same = |last: &ModelUse| last.model == next.meta.model && last.effort == next.effort;
    if !next.models.last().is_some_and(same) {
        next.models.push(ModelUse {
            from_turn: next.meta.turns,
            model: next.meta.model.clone(),
            effort: next.effort.clone(),
        });
    }
    let (id, revision) = (next.meta.id.as_str(), next.revision);
    let items = match native {
        Native::OpenAi { input } => input.as_slice(),
        Native::ClaudeCode | Native::Anthropic | Native::CodexCli => messages,
    };
    let mut snapshot = SnapshotOut::new(id, revision, native.backend(), items);
    let excess = written_size(&snapshot)?.saturating_sub(limit);
    let lighter;
    if excess > 0 {
        lighter = without_oldest_images(items, excess);
        snapshot = SnapshotOut::new(id, revision, native.backend(), &lighter);
        if written_size(&snapshot)? > limit {
            bail!(TOO_LARGE);
        }
    }

    create_private_dir(root)?;
    create_private_dir(&folder)?;
    let path = folder.join(snapshot_file(revision));
    if let Err(e) = publish(&folder, &path, &snapshot, &next) {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    remove_snapshots_except(&folder, [index.revision, revision]);
    *index = next;
    Ok(())
}

impl<'a> SnapshotOut<'a> {
    /// `items` are in the service's own terms.
    fn new(id: &'a str, revision: u64, service: Backend, items: &'a [Value]) -> Self {
        let own = service == Backend::OpenAi;
        Self {
            schema_version: SCHEMA_VERSION,
            id,
            revision,
            messages: if own { &[] } else { items },
            native: NativeOut {
                service,
                input: own.then_some(items),
            },
        }
    }
}

/// How large the file will be.
fn written_size(snapshot: &SnapshotOut) -> Result<u64> {
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, snapshot)?;
    Ok(count.0)
}

/// The items, of either API, with notes in place of the oldest images from tools: as many as it
/// takes to write `excess` fewer bytes, if there are that many.
fn without_oldest_images(items: &[Value], mut excess: u64) -> Vec<Value> {
    let mut items = items.to_vec();
    for part in items.iter_mut().flat_map(tool_parts) {
        if excess == 0 {
            break;
        }
        let kind = match part["type"].as_str() {
            Some("image") => "text",
            Some("input_image") => "input_text",
            _ => continue,
        };
        let note = json!({ "type": kind, "text": IMAGE_LEFT_OUT });
        let freed = part.to_string().len().saturating_sub(note.to_string().len());
        *part = note;
        excess = excess.saturating_sub(freed as u64);
    }
    items
}

/// What the tools answered in an item of either API.
fn tool_parts(item: &mut Value) -> Vec<&mut Value> {
    if item["type"] == "function_call_output" {
        return item.get_mut("output").and_then(Value::as_array_mut).into_iter().flatten().collect();
    }
    let blocks = item.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten();
    let results = blocks.filter(|block| block["type"] == "tool_result");
    results
        .filter_map(|result| result.get_mut("content")?.as_array_mut())
        .flatten()
        .collect()
}

/// The conversation is the new one only once `session.json`, written last, says so.
fn publish(folder: &Path, path: &Path, snapshot: &SnapshotOut, next: &Index) -> Result<()> {
    write_private(path, |out| serde_json::to_writer(out, snapshot))?;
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
        let items = Arc::unwrap_or_clone(std::mem::take(input));
        *input = Arc::new(answer_calls(items, &snapshot.messages));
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
    const CORRUPT: &str = "as mensagens da conversa estão corrompidas";
    let path = folder.join(snapshot_file(revision));
    let missing = "as mensagens da conversa não foram encontradas";
    if std::fs::metadata(&path).context(missing)?.len() > MAX_BYTES {
        bail!(TOO_LARGE);
    }
    let bytes = std::fs::read(&path).context(missing)?;
    let mut snapshot: Snapshot = serde_json::from_slice(&bytes).context(CORRUPT)?;
    if (snapshot.schema_version, snapshot.id.as_str(), snapshot.revision) != (SCHEMA_VERSION, id, revision) {
        bail!("as mensagens salvas são de outra conversa ou revisão");
    }
    // The first saves of this format had both.
    if snapshot.messages.is_empty() && snapshot.native["service"] == "openai" {
        snapshot.messages = openai::messages(snapshot.native["input"].as_array().context(CORRUPT)?);
    }
    Ok(snapshot)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::ToolResult;

    const LIMIT: u64 = 20_000;

    fn host() -> HostInfo {
        HostInfo {
            id: "123456789".into(),
            name: "pc".into(),
            os: "Windows".into(),
            root: "C:\\work".into(),
            shell: "powershell".into(),
            screen: true,
        }
    }

    /// A round that ended with a screenshot, in each API's terms.
    fn round(n: usize) -> [Vec<Value>; 2] {
        let (id, data) = (format!("call_{n}"), "A".repeat(4000));
        let image = json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": data } });
        let result = json!({ "type": "tool_result", "tool_use_id": id, "content": [{ "type": "text", "text": "tela" }, image] });
        let claude = vec![
            json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": "screenshot", "input": {} }] }),
            json!({ "role": "user", "content": [result] }),
        ];
        let image = json!({ "type": "input_image", "image_url": format!("data:image/png;base64,{data}"), "detail": "auto" });
        let openai = vec![
            json!({ "type": "function_call", "call_id": id, "name": "screenshot", "arguments": "{}" }),
            json!({ "type": "function_call_output", "call_id": id, "output": [{ "type": "input_text", "text": "tela" }, image] }),
        ];
        [claude, openai]
    }

    #[test]
    fn a_conversation_too_large_is_saved_without_its_oldest_screenshots() {
        let root = tempfile::tempdir().unwrap();
        // The user's own image is not one of them.
        let attached = json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "B".repeat(4000) } });
        for backend in [Backend::ClaudeCode, Backend::Anthropic, Backend::OpenAi] {
            let own = backend == Backend::OpenAi;
            let first = if own {
                json!({ "role": "user", "content": [{ "type": "input_image", "image_url": "data:image/png;base64,BBBB" }] })
            } else {
                json!({ "role": "user", "content": [attached] })
            };
            let rounds = (0..6).flat_map(|n| round(n)[usize::from(own)].clone());
            let items: Vec<Value> = [first].into_iter().chain(rounds).collect();
            let native = match backend {
                Backend::ClaudeCode => Native::ClaudeCode,
                Backend::Anthropic => Native::Anthropic,
                _ => Native::OpenAi {
                    input: Arc::new(items.clone()),
                },
            };
            let messages: &[Value] = if own { &[] } else { &items };
            let mut index = Index::new(SessionMeta::new(&host(), "oi", 0, "m"), backend, None);
            save_within(LIMIT, root.path(), &mut index, messages, &native).unwrap();
            let folder = root.path().join(&index.meta.id);
            let size = std::fs::metadata(folder.join("snapshot-1.json")).unwrap().len();
            assert!(size <= LIMIT && size > LIMIT - 6000, "{backend:?}: {size}, no more than it takes");

            let opened = open_in(root.path(), &index.meta.id).unwrap();
            let entries = transcript(&opened.messages);
            assert!(matches!(&entries[0], Entry::User { images, .. } if images.len() == 1));
            let mut kept = Vec::new();
            for entry in &entries[1..] {
                let Entry::Tool { result: Some(result), .. } = entry else {
                    panic!("{entry:?}");
                };
                let ToolResult { ok, output, image } = result;
                assert!(*ok && output.starts_with("tela"));
                assert_eq!(image.is_none(), output.contains(IMAGE_LEFT_OUT));
                kept.push(image.is_some());
            }
            assert_eq!(kept.len(), 6);
            assert!(!kept[0] && kept[5] && kept.is_sorted(), "the oldest go first: {kept:?}");

            // Nothing left to take out: the save fails, and the one before it stays.
            let long = [json!({ "role": "user", "content": "x".repeat(LIMIT as usize) })];
            let native = match native {
                Native::OpenAi { .. } => Native::OpenAi {
                    input: Arc::new(long.to_vec()),
                },
                native => native,
            };
            let error = save_within(LIMIT, root.path(), &mut index, &long, &native).unwrap_err();
            assert!(error.to_string().contains("grande demais"), "{error}");
            assert_eq!(index.revision, 1);
            assert_eq!(open_in(root.path(), &index.meta.id).unwrap(), opened);
        }
    }

    #[test]
    fn images_of_an_openai_conversation_are_written_once() {
        let root = tempfile::tempdir().unwrap();
        let [_, items] = round(0);
        let messages = openai::messages(&items);
        let native = Native::OpenAi { input: Arc::new(items) };
        let mut index = Index::new(SessionMeta::new(&host(), "oi", 0, "m"), Backend::OpenAi, None);
        save_in(root.path(), &mut index, &messages, &native).unwrap();
        let path = root.path().join(&index.meta.id).join("snapshot-1.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(&"A".repeat(4000)).count(), 1);
        let opened = open_in(root.path(), &index.meta.id).unwrap();
        assert_eq!((&opened.messages, &opened.native), (&messages, &Some(native)));

        // As it was saved at first, with both.
        let mut both: Value = serde_json::from_str(&text).unwrap();
        both["messages"] = json!([{ "role": "user", "content": "as salvas" }]);
        std::fs::write(&path, both.to_string()).unwrap();
        let opened = open_in(root.path(), &index.meta.id).unwrap();
        assert_eq!(opened.messages, both["messages"].as_array().unwrap()[..]);
        // Without either there is no conversation to show.
        both["messages"] = json!([]);
        both["native"] = json!({ "service": "openai" });
        std::fs::write(&path, both.to_string()).unwrap();
        assert!(open_in(root.path(), &index.meta.id).is_err());
    }
}

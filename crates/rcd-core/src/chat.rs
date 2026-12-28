//! One conversation with a remote computer, as the app keeps it: the `Agent` that runs it and its
//! record in `history::snapshot`.
//!
//! Every prompt brings the service it goes to, and goes to no other. When that is not the one
//! the conversation was with, it goes on in a copy there, made here without asking: the original
//! stays as it was, and the user is told in one line.

use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Result};
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::{has_note, Agent, AgentConfig, AgentEvent, Backend, ToolRunner, Usage, SENT_AS_TEXT};
use crate::history::snapshot::{self, Conversation, Index, Resume};
use crate::history::{now, title_from, transcript, SessionMeta};
use crate::protocol::{HostInfo, Image};

pub struct Chat {
    host: HostInfo,
    /// `None` until the first prompt says which service runs it.
    agent: Option<Agent>,
    /// The record of what `agent` has; `None` until there is an agent.
    index: Option<Index>,
    /// A saved conversation that the next prompt continues.
    opened: Option<Conversation>,
    /// The conversation as it was before the last `prepare` took it up again, for when its
    /// prompt is not sent after all (see `Agent::unsent`).
    left: Option<Conversation>,
    /// The record before the last `prepare`, for the same case.
    before: Option<Index>,
}

impl Chat {
    pub fn new(host: HostInfo) -> Self {
        Self {
            host,
            agent: None,
            index: None,
            opened: None,
            left: None,
            before: None,
        }
    }

    /// Starts over with the same computer.
    pub fn clear(&mut self) {
        *self = Self::new(self.host.clone());
    }

    /// Between turns, after someone signed in to a service (see `Agent::renew`).
    pub fn renew(&mut self) {
        if let Some(agent) = &mut self.agent {
            agent.renew();
        }
    }

    /// Goes on with a saved conversation. Nothing is sent or saved until the next prompt.
    pub fn open(&mut self, conversation: Conversation) {
        self.clear();
        self.opened = Some(conversation);
    }

    /// The record of the conversation, once it has one.
    pub fn meta(&self) -> Option<&SessionMeta> {
        self.index.as_ref().map(|index| &index.meta)
    }

    /// The service that has the conversation, if one does.
    pub fn backend(&self) -> Option<Backend> {
        let opened = self.opened.as_ref().map(|opened| &opened.index);
        // Before there was more than one, it was Claude.
        self.index
            .as_ref()
            .or(opened)
            .map(|index| index.backend.unwrap_or(Backend::ClaudeCode))
    }

    /// Readies the conversation for a prompt with this service. Returns what the user should
    /// know when it does not simply go on. A service known not to work is refused before anything
    /// changes.
    pub fn prepare(&mut self, config: AgentConfig, prompt: &str, images: usize) -> Result<Option<String>> {
        if let Some(problem) = config.problem() {
            bail!("{problem}");
        }
        let mut notice = None;
        self.left = None;
        self.before = self.index.clone();
        if let Some(current) = self.leave(config.backend) {
            let lost = current.index.lost_part.then_some(snapshot::LOST_PART);
            self.left = (config.backend == Backend::CodexCli).then(|| current.clone());
            let (next, note) = match current.resume(config.backend, &self.host) {
                Resume::Continue { note } | Resume::Reconstruct { note } => (current, note),
                Resume::Copy { clean } if clean || !current.keeps_messages_in(config.backend) => {
                    let (copy, told) = self.copy(&current, &config, clean, title_from(prompt, images));
                    notice = Some(told);
                    (copy, lost.filter(|_| !clean))
                }
                Resume::ConfirmLegacy | Resume::Copy { .. } => {
                    let legacy = current.index.schema_version < snapshot::SCHEMA_VERSION;
                    // Whole messages have the note already, unless the gap is a new one.
                    let noted = !current.recovered && current.messages.iter().any(has_note);
                    let next = current.upgrade(config.backend, config.effort.clone())?;
                    notice = told_of_upgrade(&next.index, config.backend, legacy);
                    (next, lost.filter(|_| !noted))
                }
            };
            let index = next.index.clone();
            let mut agent = Agent::new(config.clone(), &self.host);
            agent.resume(next, note)?;
            self.agent = Some(agent);
            self.index = Some(index);
        }
        let agent = match &mut self.agent {
            Some(agent) => {
                agent.set_config(config.clone())?;
                agent
            }
            none => none.insert(Agent::new(config.clone(), &self.host)),
        };
        let AgentConfig { backend, effort, .. } = config;
        let model = agent.model().to_string();
        let index = self.index.get_or_insert_with(|| {
            let meta = SessionMeta::new(&self.host, prompt, images, &model);
            Index::new(meta, backend, effort.clone())
        });
        index.answered_by(agent.message_count(), backend, &model);
        index.meta.model = model;
        index.effort = effort;
        Ok(notice)
    }

    /// The conversation, if it must be taken up again to go on with `backend`: it was just
    /// opened, or another service had it.
    fn leave(&mut self, backend: Backend) -> Option<Conversation> {
        if let Some(opened) = self.opened.take() {
            return Some(opened);
        }
        if self.agent.as_ref()?.config().backend == backend {
            return None;
        }
        let (messages, native) = self.agent.take()?.conversation();
        let index = self.index.take()?;
        // One that never got to say anything is no conversation to continue.
        (!messages.is_empty()).then(|| Conversation {
            index,
            messages: Arc::unwrap_or_clone(messages),
            native: Some(native),
            recovered: false,
        })
    }

    /// The copy that goes on in place of `current`, and what the user is told of it.
    fn copy(&self, current: &Conversation, config: &AgentConfig, clean: bool, title: String) -> (Conversation, String) {
        let entries = if clean { Vec::new() } else { transcript(&current.messages) };
        let effort = config.effort.clone();
        let index = &current.index;
        let mut copy = index.copy(&self.host, config.backend, &config.model, effort, &entries, false);
        if clean {
            copy.index.meta.title = title;
            let told = "A pasta de trabalho do computador remoto mudou: a conversa anterior ficou como estava e esta começa do zero.";
            return (copy, told.into());
        }
        let service = config.backend.service();
        let told = format!("A conversa continua em uma cópia n{service}, que recebe o texto anterior.");
        (copy, told)
    }

    /// One prompt through every tool round, after `prepare`. Dropping the future interrupts it.
    /// Either way, `save` comes next.
    pub async fn run_turn(
        &mut self,
        prompt: &str,
        images: &[Image],
        runner: &dyn ToolRunner,
        events: &UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        match &mut self.agent {
            Some(agent) => agent.run_turn(prompt, images, runner, events).await,
            None => bail!("a conversa não foi preparada"),
        }
    }

    /// Ends the turn, `completed` or not, which spent `usage`, and saves the conversation with
    /// the service's own state. `None` when there is nothing to save yet, or nothing new: a prompt
    /// that was not sent leaves the conversation as it was, with the service it was with.
    pub async fn save(&mut self, root: &Path, usage: &Usage, completed: bool) -> Result<Option<SessionMeta>> {
        if self.agent.as_ref().is_some_and(Agent::unsent) {
            self.take_back();
            return Ok(None);
        }
        let (Some(agent), Some(index)) = (&self.agent, &mut self.index) else {
            return Ok(None);
        };
        if agent.message_count() == 0 {
            return Ok(None);
        }
        if index.meta.model.is_empty() {
            // It was left to the service, which has chosen by now.
            index.meta.model = agent.model().into();
            if let Some(author) = index.authors.last_mut() {
                author.model.clone_from(&index.meta.model);
            }
        }
        let (messages, native) = (agent.shared_messages(), agent.native());
        index.meta.turns += 1;
        index.meta.usage.add(usage);
        index.meta.updated_at = now();
        index.meta.cli_session = agent.cli_session().map(String::from);
        index.account = agent.account().cloned();
        index.fork_session = agent.forks_session();
        index.interrupted = !completed;
        // Off the async threads: a conversation with images is megabytes of JSON.
        let (mut next, root) = (index.clone(), root.to_path_buf());
        let saving = tokio::task::spawn_blocking(move || {
            snapshot::save_in(&root, &mut next, &messages, &native)?;
            anyhow::Ok(next)
        });
        *index = saving.await??;
        Ok(Some(index.meta.clone()))
    }

    /// Undoes `prepare`.
    fn take_back(&mut self) {
        if let Some(left) = self.left.take() {
            self.open(left);
        } else if self.agent.as_ref().is_some_and(|agent| agent.messages().is_empty()) {
            self.clear();
        } else {
            self.index = self.before.take();
        }
    }
}

/// What the user is told of a `Conversation::upgrade`. One from an earlier version simply goes
/// on, unless something stayed behind.
fn told_of_upgrade(next: &Index, backend: Backend, legacy: bool) -> Option<String> {
    let service = backend.service();
    match (legacy, next.reconstructed) {
        (true, true) => Some(SENT_AS_TEXT.into()),
        (true, false) => None,
        (false, true) => Some(format!(
            "A conversa continua em uma cópia n{service}, que recebe em texto só a parte mais recente: sem imagens e com resultados \
             longos cortados."
        )),
        (false, false) => Some(format!(
            "A conversa continua em uma cópia n{service}, com todas as mensagens anteriores."
        )),
    }
}

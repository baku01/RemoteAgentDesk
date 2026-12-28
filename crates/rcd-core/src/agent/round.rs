//! The tool loop shared by the HTTP APIs. An API answers one request at a time, and this loop
//! repeats it while the answer asks for tools. The CLIs run their own loop (see `cli`) and only
//! share the executor (`dispatch`).

use anyhow::Result;
use futures_util::future::BoxFuture;
use tokio::sync::mpsc::UnboundedSender;

use super::dispatch::{self, ToolCall};
use super::{AgentEvent, ToolRunner};
use crate::tools::Outcome;

/// An API holding a conversation in its own format, prompt included.
pub(super) trait Round: Send {
    /// One request. Streams its text, thinking and usage to `events`, keeps the answer in the
    /// conversation and returns the calls to run, in order; none ends the turn. Fails without
    /// returning calls when the answer is incomplete, so no partial action runs.
    fn request<'a>(&'a mut self, events: &'a UnboundedSender<AgentEvent>) -> BoxFuture<'a, Result<Vec<ToolCall>>>;

    /// Keeps the result of one of those calls for the next request. Called once for each, in
    /// order, unless the turn is cancelled first.
    fn record(&mut self, id: &str, outcome: Outcome);
}

/// Requests and tools, until an answer asks for none. Dropping the future cancels whatever is
/// running; the conversation must then be repairable by its owner.
pub(super) async fn run(
    api: &mut dyn Round,
    max_result_chars: usize,
    runner: &dyn ToolRunner,
    events: &UnboundedSender<AgentEvent>,
) -> Result<()> {
    loop {
        let calls = api.request(events).await?;
        if calls.is_empty() {
            return Ok(());
        }
        let mut results = Vec::with_capacity(calls.len());
        for call in calls {
            let id = call.id.clone();
            let outcome = dispatch::start(call, runner, events).await;
            let outcome = dispatch::finish(&id, outcome, max_result_chars, events);
            results.push((id, outcome));
        }
        for (id, outcome) in results {
            api.record(&id, outcome);
        }
    }
}

/// Splits a byte stream into server-sent events. Bytes are buffered until a blank line, so a
/// UTF-8 sequence split across chunks is never decoded in halves.
#[derive(Default)]
pub(super) struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<(String, String)> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((end, sep)) = find_blank_line(&self.buf) {
            let raw: Vec<u8> = self.buf.drain(..end + sep).collect();
            let text = String::from_utf8_lossy(&raw[..end]);
            let mut event = String::new();
            let mut data = Vec::new();
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("event:") {
                    event = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("data:") {
                    data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
                }
                // ":" comments are keepalives
            }
            if !event.is_empty() || !data.is_empty() {
                out.push((event, data.join("\n")));
            }
        }
        out
    }
}

fn find_blank_line(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        if buf[i..].starts_with(b"\n\n") {
            return Some((i, 2));
        }
        if buf[i..].starts_with(b"\r\n\r\n") {
            return Some((i, 4));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_split_chunks_and_keepalives() {
        let mut p = SseParser::default();
        let all =
            "event: ping\ndata: {\"type\":\"ping\"}\n\n: keepalive\n\nevent: content_block_delta\ndata: {\"text\":\"olá\"}\n\n".as_bytes();
        let mut got = Vec::new();
        for chunk in all.chunks(5) {
            got.extend(p.push(chunk));
        }
        assert_eq!(
            got,
            vec![
                ("ping".to_string(), "{\"type\":\"ping\"}".to_string()),
                ("content_block_delta".to_string(), "{\"text\":\"olá\"}".to_string()),
            ]
        );
    }

    #[test]
    fn sse_parser_accepts_data_alone_many_lines_and_crlf() {
        let all = "data: {\"a\":\ndata: \"olá\"}\n\nevent: x\r\ndata: 1\r\ndata:2\r\n\r\n: keepalive\r\n\r\ndata: [DONE]\n\n";
        let expected = [("", "{\"a\":\n\"olá\"}"), ("x", "1\n2"), ("", "[DONE]")];
        for size in [1, 2, 7, all.len()] {
            let mut p = SseParser::default();
            let mut got = Vec::new();
            for chunk in all.as_bytes().chunks(size) {
                got.extend(p.push(chunk));
            }
            assert_eq!(got, expected.map(|(e, d)| (e.to_string(), d.to_string())), "chunks of {size}");
        }
    }
}

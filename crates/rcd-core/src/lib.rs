//! RemoteAgentDesk core: everything except the window.
//! Keep the `RCD_` environment variables so existing launchers and CI settings still work.
//!
//! - `host`: the machine being accessed (shows the ID, approves connections, runs tools).
//! - `controller`: the machine that runs the AI (connects by ID, holds the session).
//! - `agent`: the harness between the AI (the Claude Code CLI, or an API) and the remote session.
//! - `chat`: a conversation from its first prompt to disk and back, across services.
//! - `net`: finding a computer by ID and connecting to it directly (LAN, IPv6, hole punching).

pub mod access;
pub mod agent;
pub mod chat;
pub mod controller;
pub mod discovery;
pub mod history;
pub mod host;
pub mod identity;
pub mod images;
pub mod net;
pub mod office;
pub mod permissions;
pub mod powershell;
pub mod protocol;
pub mod pty;
pub mod screen;
pub mod search;
pub mod text;
pub mod tools;
pub mod transfer;
pub mod update;

//! Read what coding agents are doing, live, from the files they already write.
//!
//! `exepert-lanes` finds the coding-agent sessions on this machine and turns
//! each into one stream of [`transcript::SessionEvent`]s: prompts, tool calls,
//! file edits, shell commands, background tasks, plans and to-dos, token use,
//! and stops. It only reads; it never writes to an agent's files and never
//! opens their credential files.
//!
//! Supported agents ([`plan::AgentKind`]):
//! - Claude Code ([`claude_code`])
//! - Codex ([`codex`])
//! - ILMUcode, an opencode-style SQLite store ([`ilmucode`])
//!
//! Start with [`lanes::LanesWorker`] to follow every live session, or with
//! [`lanes::discover`] and [`lanes::open`] to drive the reading yourself.
//!
//! ```no_run
//! use exepert_lanes::{LaneCommand, LaneReport, LanesWorker, SessionEvent};
//! use std::time::Duration;
//!
//! let worker = LanesWorker::spawn()?;
//! worker.send(LaneCommand::Active(true));
//! while let Some(report) = worker.recv_timeout(Duration::from_secs(60)) {
//!     if let LaneReport::Events { key, events } = report {
//!         for event in events {
//!             if let SessionEvent::Edit(edit) = event {
//!                 println!(
//!                     "{:?} edited {} (+{} -{})",
//!                     key.agent(),
//!                     edit.path,
//!                     edit.added(),
//!                     edit.removed()
//!                 );
//!             }
//!         }
//!     }
//! }
//! # Ok::<(), std::io::Error>(())
//! ```

pub mod claude_code;
pub mod codex;
pub mod dashboard;
pub mod ilmucode;
pub mod json;
pub mod lanes;
pub mod plan;
pub mod plan_records;
pub mod stats;
pub mod transcript;
#[cfg(feature = "tui")]
pub mod tui;

pub use lanes::{LaneCommand, LaneKey, LaneMeta, LaneReport, LanesWorker};
pub use plan::AgentKind;
pub use transcript::SessionEvent;

//! Widget <-> Agent IPC contracts for Pingy (plan Phase 2).
//!
//! Two things live here and nothing else:
//!
//! * [`mod@messages`] — the serde record types the two processes exchange
//!   ([`ClientMessage`], [`ServerMessage`], [`Snapshot`], …) and the
//!   [`PROTOCOL_VERSION`] they handshake on.
//! * [`mod@frame`] — length-prefixed JSON [`write_message`] / [`read_message`]
//!   helpers over any `std::io` [`Read`](std::io::Read)/[`Write`](std::io::Write).
//!
//! It is transport- and runtime-agnostic on purpose: no named-pipe code, no
//! async runtime, no GUI. The agent (Phase 3) supplies the pipe and the tokio
//! wiring; the widget (Phase 4) supplies the other end. Keeping this crate to
//! `serde` + `serde_json` + `pingy-core` keeps the air-gap vendored tree
//! small (plan §5), the same discipline that keeps `pingy-core` GUI-free.

pub mod frame;
pub mod messages;

/// Well-known name of the agent's named pipe. Part of the contract (both
/// processes must agree on it); the transport code that opens/serves it lives
/// in the agent and widget, not here.
pub const PIPE_NAME: &str = r"\\.\pipe\pingy-agent";

pub use frame::{
    read_message, try_read_message, write_message, write_message_flush, MAX_FRAME_LEN,
};
pub use messages::{
    ClientMessage, ErrorKind, ServerMessage, Snapshot, TargetStatus, PROTOCOL_VERSION,
};

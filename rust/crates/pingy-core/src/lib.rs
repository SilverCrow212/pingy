//! Pure domain core for Pingy — the Rust port of C# `Pingy.Core`.
//!
//! Discipline carried over from the C# solution: this crate must stay free of
//! GUI and OS-service dependencies so both the widget and the agent can share
//! it unchanged (see `.kris/docs/architecture/rust-port-plan.md` §2).

pub mod config;
pub mod health;
pub mod models;
pub mod probing;
pub mod util;

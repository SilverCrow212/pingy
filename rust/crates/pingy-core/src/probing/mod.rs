//! Probe implementations — Rust port of `Pingy.Core.Probing`.

#[cfg(windows)]
pub mod icmp;

#[cfg(windows)]
pub use icmp::Pinger;

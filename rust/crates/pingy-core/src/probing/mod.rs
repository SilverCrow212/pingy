//! Probe implementations — Rust port of `Pingy.Core.Probing`.

#[cfg(windows)]
pub mod icmp;
pub mod tcp;

#[cfg(windows)]
pub use icmp::Pinger;
pub use tcp::TcpPortProbe;

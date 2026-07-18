//! Agent library surface — split from `main.rs` so the integration tests can
//! drive a real in-process server over a real named pipe.

#[cfg(windows)]
pub mod pipe;
#[cfg(windows)]
pub mod server;
#[cfg(windows)]
pub mod service;

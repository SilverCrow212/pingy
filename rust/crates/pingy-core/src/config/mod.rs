//! Config persistence — Rust port of `Pingy.Core.Config`.

mod lenient;

pub mod json_target_loader;

pub use json_target_loader::{ConfigError, JsonTargetLoader};

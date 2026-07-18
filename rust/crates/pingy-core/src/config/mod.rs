//! Config persistence — Rust port of `Pingy.Core.Config`.

mod lenient;

pub mod json_target_loader;
pub mod settings_store;

pub use json_target_loader::{ConfigError, JsonTargetLoader};
pub use settings_store::{AppSettings, CloseBehavior, SettingsStore};

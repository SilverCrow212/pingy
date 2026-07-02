//! Config persistence — Rust port of C# `JsonTargetLoader`.
//!
//! Behaviors carried over (acceptance surface, plan §1):
//! - **Portable layout**: default path is `config/targets.json` next to the
//!   executable (`AppContext.BaseDirectory` ⇒ `current_exe().parent()`), so
//!   the whole folder can be copied/moved and still find its own data.
//! - **One-time migration** from the legacy `%LOCALAPPDATA%\Pingy\targets.json`
//!   when the portable config doesn't exist yet.
//! - **Seed defaults** on first run when there's nothing to migrate.
//! - **Lenient read**: comments and trailing commas tolerated (see `lenient`).
//! - **Atomic save**: write to `.tmp`, then rename over the target — on
//!   Windows `std::fs::rename` maps to `MoveFileEx(MOVEFILE_REPLACE_EXISTING)`,
//!   the same guarantee C#'s `File.Replace` gave.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::lenient;
use crate::models::{Target, TargetsConfig};

/// Load/save failure. C# let `IOException`/`JsonException` propagate; this is
/// the typed equivalent.
#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Json(serde_json::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "config I/O error: {e}"),
            ConfigError::Json(e) => write!(f, "config JSON error: {e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
    fn from(e: std::io::Error) -> Self {
        ConfigError::Io(e)
    }
}

impl From<serde_json::Error> for ConfigError {
    fn from(e: serde_json::Error) -> Self {
        ConfigError::Json(e)
    }
}

/// JSON-file-backed target config store (C# `JsonTargetLoader : ITargetLoader`).
#[derive(Debug)]
pub struct JsonTargetLoader {
    config_path: PathBuf,
    legacy_path: Option<PathBuf>,
}

impl JsonTargetLoader {
    /// Standard constructor: optional path override, default legacy location.
    pub fn new(override_path: Option<PathBuf>) -> Self {
        Self {
            config_path: override_path.unwrap_or_else(Self::default_path),
            legacy_path: Self::default_legacy_path(),
        }
    }

    /// Fully explicit paths — used by tests to exercise the migration branch
    /// without touching the real `%LOCALAPPDATA%`.
    pub fn with_paths(config_path: PathBuf, legacy_path: Option<PathBuf>) -> Self {
        Self {
            config_path,
            legacy_path,
        }
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// `<exe dir>/config/targets.json` — falls back to the working directory
    /// if the exe path can't be resolved (mirrors AppContext.BaseDirectory
    /// always resolving in .NET).
    pub fn default_path() -> PathBuf {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        exe_dir.join("config").join("targets.json")
    }

    fn default_legacy_path() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA")
            .map(|local| PathBuf::from(local).join("Pingy").join("targets.json"))
    }

    /// Load the config, seeding/migrating first if the file doesn't exist.
    pub fn load(&self) -> Result<TargetsConfig, ConfigError> {
        self.ensure_seeded()?;
        let raw = fs::read_to_string(&self.config_path)?;
        let config: TargetsConfig = serde_json::from_str(&lenient::strip(&raw))?;
        Ok(config)
    }

    /// Persist atomically: serialize to `<path>.tmp`, rename over the target.
    pub fn save(&self, config: &TargetsConfig) -> Result<(), ConfigError> {
        if let Some(dir) = self.config_path.parent() {
            fs::create_dir_all(dir)?;
        }

        let tmp = self.config_path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(config)?)?;
        fs::rename(&tmp, &self.config_path)?;
        Ok(())
    }

    fn ensure_seeded(&self) -> Result<(), ConfigError> {
        if self.config_path.exists() {
            return Ok(());
        }

        if let Some(dir) = self.config_path.parent() {
            fs::create_dir_all(dir)?;
        }

        // Migration: copy the legacy %LOCALAPPDATA% config (one-time) so
        // existing users keep their target list. Copy failure falls through
        // to seeding defaults, like the C# catch-and-continue.
        if let Some(legacy) = &self.legacy_path {
            if legacy.exists() && fs::copy(legacy, &self.config_path).is_ok() {
                return Ok(());
            }
        }

        self.save(&Self::seed_config())
    }

    /// First-run defaults — identical to the C# seed.
    fn seed_config() -> TargetsConfig {
        let host = |id: &str, host: &str, label: &str| Target {
            id: id.to_string(),
            host: host.to_string(),
            kind: "server".to_string(),
            label: Some(label.to_string()),
            tags: Some(vec!["server".to_string()]),
            ports: None,
            owner: None,
        };
        TargetsConfig {
            version: 1,
            interval_seconds: 5,
            targets: vec![
                host("host-a", "192.168.7.41", "Host A"),
                host("host-b", "192.168.7.124", "Host B"),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// Unique scratch dir per test; best-effort cleanup on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "pingy-core-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn first_load_seeds_defaults() {
        let tmp = TempDir::new();
        let loader = JsonTargetLoader::with_paths(tmp.path("config/targets.json"), None);

        let cfg = loader.load().unwrap();

        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.interval_seconds, 5);
        assert_eq!(cfg.targets.len(), 2);
        assert_eq!(cfg.targets[0].id, "host-a");
        assert!(loader.config_path().exists(), "seed file must be written");
    }

    #[test]
    fn save_then_load_round_trips() {
        let tmp = TempDir::new();
        let loader = JsonTargetLoader::with_paths(tmp.path("targets.json"), None);

        let mut cfg = loader.load().unwrap();
        cfg.interval_seconds = 30;
        cfg.targets.retain(|t| t.id == "host-a");
        loader.save(&cfg).unwrap();

        let back = loader.load().unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn save_replaces_existing_file_atomically() {
        let tmp = TempDir::new();
        let loader = JsonTargetLoader::with_paths(tmp.path("targets.json"), None);

        let cfg = loader.load().unwrap(); // seeds
        loader.save(&cfg).unwrap(); // must rename over the existing file
        loader.save(&cfg).unwrap();

        assert!(
            !tmp.path("targets.json.tmp").exists(),
            "tmp must not linger"
        );
        assert_eq!(loader.load().unwrap(), cfg);
    }

    #[test]
    fn comments_and_trailing_commas_are_tolerated() {
        let tmp = TempDir::new();
        let path = tmp.path("targets.json");
        fs::write(
            &path,
            r#"{
  // probe cadence
  "version": 1,
  "interval_seconds": 9, /* seconds */
  "targets": [
    { "id": "a", "host": "http://192.168.0.1/x", "kind": "host", },
  ],
}"#,
        )
        .unwrap();

        let cfg = JsonTargetLoader::with_paths(path, None).load().unwrap();
        assert_eq!(cfg.interval_seconds, 9);
        // The comment-like "//" inside the host string must survive.
        assert_eq!(cfg.targets[0].host, "http://192.168.0.1/x");
    }

    #[test]
    fn legacy_config_is_migrated_once() {
        let tmp = TempDir::new();
        let legacy = tmp.path("legacy/targets.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(
            &legacy,
            r#"{ "version": 1, "interval_seconds": 42,
                 "targets": [ { "id": "mine", "host": "10.1.1.1", "kind": "host" } ] }"#,
        )
        .unwrap();

        let loader =
            JsonTargetLoader::with_paths(tmp.path("config/targets.json"), Some(legacy.clone()));
        let cfg = loader.load().unwrap();

        // Migrated content, not the seed defaults.
        assert_eq!(cfg.interval_seconds, 42);
        assert_eq!(cfg.targets[0].id, "mine");

        // Migration is a copy, not a move — the legacy file stays put (C# File.Copy).
        assert!(legacy.exists());
    }

    #[test]
    fn corrupt_config_is_an_error_not_a_panic() {
        let tmp = TempDir::new();
        let path = tmp.path("targets.json");
        fs::write(&path, "{ not json").unwrap();

        let result = JsonTargetLoader::with_paths(path, None).load();
        assert!(matches!(result, Err(ConfigError::Json(_))));
    }
}

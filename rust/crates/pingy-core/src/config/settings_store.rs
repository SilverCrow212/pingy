//! Widget settings persistence — Rust port of C# `SettingsStore` /
//! `AppSettings` (`Pingy.Widget/Settings/`).
//!
//! Behaviors carried over (acceptance surface, plan §1):
//! - `config/settings.json` next to the exe — same portable layout as
//!   `targets.json`, same lenient read (comments + trailing commas) and
//!   atomic `.tmp` + rename save.
//! - snake_case keys and snake_case **string** enums (`"minimize_to_tray"`).
//! - Missing keys fall to that field's default, so adding a field is safe.
//! - Out-of-range numerics — including the `0` an older file deserializes
//!   to — sanitize back to defaults rather than producing an invisible
//!   window (Opacity 0.3–1.0, Zoom 0.6–2.0).
//! - **Load never fails**: missing/corrupt/unreadable file → defaults. The
//!   widget must never crash over a settings file. Save returns its error
//!   (C# logged and swallowed; callers that want that behavior can ignore
//!   the `Result`).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::json_target_loader::ConfigError;
use crate::config::lenient;

/// What the close button does (C# `CloseBehavior`). `Ask` = not yet decided —
/// the widget prompts on first close and persists the pick if the user opts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseBehavior {
    #[default]
    Ask,
    MinimizeToTray,
    Exit,
}

/// Persisted widget preferences, separate from `targets.json` (C# `AppSettings`
/// record). Container-level `#[serde(default)]` reproduces the C# constructor-
/// parameter defaults: keys absent from the file take the [`Default`] values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub version: i32,
    pub close_behavior: CloseBehavior,
    pub opacity: f64,
    pub zoom: f64,
    pub animations_enabled: bool,
    pub always_on_top: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            version: 2,
            close_behavior: CloseBehavior::Ask,
            opacity: 0.95,
            zoom: 1.0,
            animations_enabled: true,
            always_on_top: true,
        }
    }
}

impl AppSettings {
    /// Clamp numeric prefs into their valid UI ranges (C# `Sanitize`): an
    /// out-of-range value falls back to the default, it is not clamped to the
    /// nearest bound — identical to the C# rule.
    pub fn sanitized(self) -> Self {
        Self {
            opacity: if (0.3..=1.0).contains(&self.opacity) {
                self.opacity
            } else {
                0.95
            },
            zoom: if (0.6..=2.0).contains(&self.zoom) {
                self.zoom
            } else {
                1.0
            },
            ..self
        }
    }
}

/// JSON-file-backed settings store (C# `SettingsStore`).
#[derive(Debug)]
pub struct SettingsStore {
    file_path: PathBuf,
}

impl SettingsStore {
    pub fn new(override_path: Option<PathBuf>) -> Self {
        Self {
            file_path: override_path.unwrap_or_else(Self::default_path),
        }
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    /// `<exe dir>/config/settings.json` — same resolution as
    /// [`JsonTargetLoader::default_path`](crate::config::JsonTargetLoader::default_path).
    pub fn default_path() -> PathBuf {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        exe_dir.join("config").join("settings.json")
    }

    /// Load, degrading to defaults on any failure — this cannot error.
    pub fn load(&self) -> AppSettings {
        if !self.file_path.exists() {
            return AppSettings::default();
        }
        let Ok(raw) = fs::read_to_string(&self.file_path) else {
            return AppSettings::default();
        };
        match serde_json::from_str::<AppSettings>(&lenient::strip(&raw)) {
            Ok(s) => s.sanitized(),
            Err(_) => AppSettings::default(),
        }
    }

    /// Persist atomically: serialize to `<path>.tmp`, rename over the target.
    /// C# swallowed save errors after logging; callers wanting that parity can
    /// `let _ =` the result.
    pub fn save(&self, settings: &AppSettings) -> Result<(), ConfigError> {
        if let Some(dir) = self.file_path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.file_path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(settings)?)?;
        fs::rename(&tmp, &self.file_path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "pingy-settings-test-{}-{}",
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

    fn store_at(tmp: &TempDir) -> SettingsStore {
        SettingsStore::new(Some(tmp.path("config/settings.json")))
    }

    #[test]
    fn missing_file_loads_defaults() {
        let tmp = TempDir::new();
        assert_eq!(store_at(&tmp).load(), AppSettings::default());
    }

    #[test]
    fn defaults_match_csharp() {
        let d = AppSettings::default();
        assert_eq!(d.version, 2);
        assert_eq!(d.close_behavior, CloseBehavior::Ask);
        assert_eq!(d.opacity, 0.95);
        assert_eq!(d.zoom, 1.0);
        assert!(d.animations_enabled);
        assert!(d.always_on_top);
    }

    #[test]
    fn save_then_load_round_trips() {
        let tmp = TempDir::new();
        let store = store_at(&tmp);
        let s = AppSettings {
            close_behavior: CloseBehavior::MinimizeToTray,
            opacity: 0.8,
            zoom: 1.5,
            animations_enabled: false,
            always_on_top: false,
            ..Default::default()
        };
        store.save(&s).unwrap();
        assert_eq!(store.load(), s);
        assert!(
            !tmp.path("config/settings.json.tmp").exists(),
            "tmp must not linger"
        );
    }

    #[test]
    fn enums_are_snake_case_strings_like_csharp() {
        let s = AppSettings {
            close_behavior: CloseBehavior::MinimizeToTray,
            ..Default::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""close_behavior":"minimize_to_tray""#));
        let back: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.close_behavior, CloseBehavior::MinimizeToTray);
    }

    #[test]
    fn csharp_written_file_parses() {
        // As System.Text.Json writes it: indented, snake_case, whole doubles
        // rendered without a decimal point ("zoom": 1) — plus the comments and
        // trailing commas the C# reader tolerated.
        let tmp = TempDir::new();
        let path = tmp.path("settings.json");
        fs::write(
            &path,
            r#"{
  // written by the C# widget
  "version": 2,
  "close_behavior": "exit",
  "opacity": 0.95,
  "zoom": 1,
  "animations_enabled": true,
  "always_on_top": false,
}"#,
        )
        .unwrap();
        let s = SettingsStore::new(Some(path)).load();
        assert_eq!(s.close_behavior, CloseBehavior::Exit);
        assert_eq!(s.zoom, 1.0);
        assert!(!s.always_on_top);
    }

    #[test]
    fn missing_keys_fall_to_defaults() {
        // A minimal / pre-v2 file: absent fields take the constructor defaults.
        let s: AppSettings = serde_json::from_str(r#"{ "version": 1 }"#).unwrap();
        assert_eq!(s.version, 1);
        assert_eq!(s.close_behavior, CloseBehavior::Ask);
        assert_eq!(s.opacity, 0.95);
        assert_eq!(s.zoom, 1.0);
    }

    #[test]
    fn out_of_range_numerics_sanitize_to_defaults_not_bounds() {
        // 0 is what a pre-v2 file deserializes to — must not go invisible.
        let cases: &[(f64, f64, f64, f64)] = &[
            // (opacity in, zoom in, opacity out, zoom out)
            (0.0, 0.0, 0.95, 1.0),
            (0.29, 0.59, 0.95, 1.0),
            (1.01, 2.01, 0.95, 1.0),
            (-1.0, 99.0, 0.95, 1.0),
            (0.3, 0.6, 0.3, 0.6),   // lower bounds are valid
            (1.0, 2.0, 1.0, 2.0),   // upper bounds are valid
            (0.5, 1.25, 0.5, 1.25), // in-range passes through
        ];
        for (op_in, zm_in, op_out, zm_out) in cases {
            let s = AppSettings {
                opacity: *op_in,
                zoom: *zm_in,
                ..Default::default()
            }
            .sanitized();
            assert_eq!(s.opacity, *op_out, "opacity {op_in}");
            assert_eq!(s.zoom, *zm_out, "zoom {zm_in}");
        }
    }

    #[test]
    fn load_sanitizes_what_it_reads() {
        let tmp = TempDir::new();
        let path = tmp.path("settings.json");
        fs::write(&path, r#"{ "opacity": 0.05, "zoom": 9.0 }"#).unwrap();
        let s = SettingsStore::new(Some(path)).load();
        assert_eq!(s.opacity, 0.95);
        assert_eq!(s.zoom, 1.0);
    }

    #[test]
    fn corrupt_or_unknown_enum_degrades_to_defaults_never_errors() {
        let tmp = TempDir::new();

        let corrupt = tmp.path("corrupt.json");
        fs::write(&corrupt, "{ not json").unwrap();
        assert_eq!(
            SettingsStore::new(Some(corrupt)).load(),
            AppSettings::default()
        );

        // C# threw on an unknown enum string, caught, and returned defaults.
        let bad_enum = tmp.path("bad_enum.json");
        fs::write(&bad_enum, r#"{ "close_behavior": "explode" }"#).unwrap();
        assert_eq!(
            SettingsStore::new(Some(bad_enum)).load(),
            AppSettings::default()
        );
    }
}

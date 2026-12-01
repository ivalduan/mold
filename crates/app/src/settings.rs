//! The user's settings: one small TOML file per user, GPUI-free and tested headless.
//!
//! ```toml
//! theme = "dark"   # "dark", "light" or "system"
//! installs_allowed = ["<lock hash>"]   # worker environments the user agreed to install
//! ```
//!
//! It lives at `$MOLD_SETTINGS` if set, else `%APPDATA%\Mold\settings.toml` on
//! Windows and `$XDG_CONFIG_HOME/mold/settings.toml` (or `~/.config/mold/…`)
//! elsewhere. A missing file means the defaults; a file that does not parse means the
//! defaults and a warning, so a bad setting never stops the app from opening.
//! Settings are about the user's machine, not the recipe: nothing here goes into a
//! recipe, and nothing here changes what a graph computes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::document::write_atomically;

/// Overrides where the settings file is.
pub const SETTINGS_VAR: &str = "MOLD_SETTINGS";

/// The app's colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// The default: the 3D view and the canvas were designed on dark.
    #[default]
    Dark,
    Light,
    /// Follow the operating system's light/dark setting, live.
    System,
}

impl Theme {
    pub const ALL: [Theme; 3] = [Theme::Dark, Theme::Light, Theme::System];

    /// The menu label.
    pub fn label(self) -> &'static str {
        match self {
            Theme::Dark => "Dark",
            Theme::Light => "Light",
            Theme::System => "Follow system",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    /// The `uv` worker environments (by lock hash, ADR-0015 §4) the user agreed to
    /// install: asked once per environment, so a reinstall after a cleanup is not
    /// asked again. A new lock is a new hash, and a new question.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub installs_allowed: BTreeSet<String>,
}

impl Settings {
    /// Where the settings file is for this user, if there is anywhere to put it.
    pub fn path() -> Option<PathBuf> {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        if let Some(path) = var(SETTINGS_VAR) {
            return Some(PathBuf::from(path));
        }
        let dir = if cfg!(windows) {
            PathBuf::from(var("APPDATA")?).join("Mold")
        } else if let Some(config) = var("XDG_CONFIG_HOME") {
            PathBuf::from(config).join("mold")
        } else {
            PathBuf::from(var("HOME")?).join(".config").join("mold")
        };
        Some(dir.join("settings.toml"))
    }

    /// Read `path`. No file → the defaults. A file that cannot be read or parsed →
    /// the defaults and a warning saying so.
    pub fn load(path: &Path) -> (Settings, Option<String>) {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (Settings::default(), None);
            }
            Err(e) => return (Settings::default(), Some(ignoring(path, &e))),
        };
        match toml::from_str(&text) {
            Ok(settings) => (settings, None),
            Err(e) => (Settings::default(), Some(ignoring(path, &e))),
        }
    }

    /// Write to `path` atomically, creating its directory.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let text = toml::to_string(self).map_err(|e| e.to_string())?;
        write_atomically(path, &text).map_err(|e| e.message)
    }
}

fn ignoring(path: &Path, error: &dyn std::fmt::Display) -> String {
    let error = error.to_string();
    format!(
        "ignoring the settings in {}: {}",
        path.display(),
        error.trim_end()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Scratch;

    #[test]
    fn no_file_means_defaults_quietly() {
        let dir = Scratch::new("settings-none");
        let (settings, warning) = Settings::load(&dir.0.join("settings.toml"));
        assert_eq!(settings, Settings::default());
        assert_eq!(settings.theme, Theme::Dark);
        assert_eq!(warning, None);
    }

    #[test]
    fn every_theme_saves_and_loads_back() {
        let dir = Scratch::new("settings-roundtrip");
        // A directory that does not exist yet, as on first use.
        let path = dir.0.join("Mold").join("settings.toml");
        for theme in Theme::ALL {
            let settings = Settings {
                theme,
                ..Settings::default()
            };
            settings.save(&path).unwrap();
            assert_eq!(Settings::load(&path), (settings, None));
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "theme = \"system\"\n");
        assert!(!dir.0.join("Mold").join("settings.toml.saving").exists());
    }

    /// A key from a newer Mold, or one this build dropped, is not an error.
    #[test]
    fn unknown_keys_are_ignored() {
        let dir = Scratch::new("settings-unknown");
        let path = dir.0.join("settings.toml");
        std::fs::write(&path, "theme = \"light\"\nfont_size = 14\n").unwrap();
        assert_eq!(
            Settings::load(&path),
            (
                Settings {
                    theme: Theme::Light,
                    ..Settings::default()
                },
                None
            )
        );
    }

    #[test]
    fn allowed_installs_save_and_load_back() {
        let dir = Scratch::new("settings-installs");
        let path = dir.0.join("settings.toml");
        let mut settings = Settings::default();
        settings.installs_allowed.insert("ab".repeat(32));
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path), (settings, None));
    }

    #[test]
    fn a_bad_file_means_defaults_and_a_warning() {
        let dir = Scratch::new("settings-bad");
        let path = dir.0.join("settings.toml");
        std::fs::write(&path, "theme = \"blue\"\n").unwrap();
        let (settings, warning) = Settings::load(&path);
        assert_eq!(settings, Settings::default());
        let warning = warning.unwrap();
        assert!(warning.contains("settings.toml"), "{warning}");
        assert!(warning.contains("blue"), "{warning}");
    }
}

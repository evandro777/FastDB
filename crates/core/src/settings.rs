//! User settings in one TOML file under the XDG data dir (`~/.local/share/FastDB`).
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::db::ConnConfig;
use crate::files::{read_or_backup, write_atomic};

/// Folder name under the XDG data dir; `prepare.sh` rewrites it.
pub const APP_DIR: &str = "FastDB";
pub const MIN_SIZE: (u32, u32) = (400, 300);
/// Upper bound for a hand-edited size; a huge value would fail at window creation.
pub const MAX_SIZE: u32 = 8192;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)] // older files keep loading when a field is added
pub struct Settings {
    /// "" follows the system locale; otherwise a gettext code such as "pt_BR".
    pub language: String,
    /// "" follows the system light/dark mode; otherwise "light" or "dark".
    pub theme: String,
    pub width: u32,
    pub height: u32,
    /// Top-left of the normal (not maximized) window; `None` lets the window manager choose.
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// Closed while maximized: `width` and `height` then hold the last normal size, which a restore goes back to.
    pub maximized: bool,
    /// Spaces per indent level in the editor (Tab) and in Format SQL: 2 or 4.
    pub indent: u8,
    /// Saved connections, without passwords (those are in the keyring).
    pub connections: Vec<ConnConfig>,
    /// The connection the sidebar showed last (its id): it is the one shown on the next start.
    pub last_connection: String,
    /// Width of the sidebar in logical pixels, set by dragging its edge.
    pub sidebar_width: f32,
    /// Query tabs with text or a custom title, open at the last exit; they reopen on the next start.
    pub tabs: Vec<SavedTab>,
}

#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Debug)]
#[serde(default)]
pub struct SavedTab {
    /// The connection id.
    pub conn: String,
    pub db: String,
    pub title: Option<String>,
    pub text: String,
}

/// Narrowest sidebar that still holds the connection selector and its buttons.
pub const MIN_SIDEBAR: f32 = 220.0;
/// What is left for the editor and the grid is never less than this.
pub const MIN_MAIN: f32 = 400.0;

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: String::new(),
            theme: String::new(),
            width: 1100,
            height: 700,
            x: None,
            y: None,
            maximized: false,
            indent: 4,
            connections: Vec::new(),
            last_connection: String::new(),
            sidebar_width: 280.0,
            tabs: Vec::new(),
        }
    }
}

fn parse(text: &str) -> Result<Settings, toml::de::Error> {
    toml::from_str(text)
}

/// `None` without `XDG_DATA_HOME` or `HOME`: better no settings than a folder dropped in the current directory.
fn data_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join(APP_DIR))
}

impl Settings {
    pub fn load() -> Self {
        data_dir().map_or_else(Self::default, |dir| Self::load_from(&dir))
    }

    fn load_from(dir: &Path) -> Self {
        // The file is hand-edited; a bad one is moved aside so the next save() must not overwrite what the user wrote.
        let mut s = read_or_backup(&dir.join("settings.toml"), |t| parse(t).map_err(|e| e.to_string())).0;
        s.normalize();
        s
    }

    fn normalize(&mut self) {
        if !matches!(self.theme.as_str(), "light" | "dark") {
            self.theme.clear();
        }
        if !matches!(self.indent, 2 | 4) {
            self.indent = Self::default().indent;
        }
        self.width = self.width.clamp(MIN_SIZE.0, MAX_SIZE);
        self.height = self.height.clamp(MIN_SIZE.1, MAX_SIZE);
        // A hand-edited NaN or a huge value must not collapse the editor or push it off the window.
        self.sidebar_width = if self.sidebar_width.is_finite() {
            self.sidebar_width.clamp(MIN_SIDEBAR, MAX_SIZE as f32 - MIN_MAIN)
        } else {
            Self::default().sidebar_width
        };
    }

    /// Sets `field` to `value` and returns true only when it differs, so callers save on a real change and the
    /// start-up notification of the UI never rewrites the file.
    pub fn change(field: &mut String, value: &str) -> bool {
        let differs = field != value;
        if differs {
            *field = value.into();
        }
        differs
    }

    /// Atomic write so a crash can never leave a half-written file. Failures are reported on stderr;
    /// the app keeps working with the in-memory settings.
    pub fn save(&self) {
        let Some(dir) = data_dir() else { return };
        if let Err(e) = self.save_to(&dir) {
            eprintln!("cannot save settings to {}: {e}", dir.display());
        }
    }

    fn save_to(&self, dir: &Path) -> std::io::Result<()> {
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        write_atomic(&dir.join("settings.toml"), text)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn old_files_still_load() {
        let parsed: Settings = toml::from_str("width = 700").unwrap();
        assert_eq!((parsed.width, parsed.language.as_str()), (700, ""));
        assert!(parsed.connections.is_empty() && parsed.tabs.is_empty());
        assert_eq!((parsed.sidebar_width, parsed.last_connection.as_str()), (280.0, ""));
    }

    #[test]
    fn a_silly_sidebar_width_is_brought_back_into_range() {
        for (text, want) in [
            ("10", MIN_SIDEBAR),
            ("99999", MAX_SIZE as f32 - MIN_MAIN),
            ("nan", 280.0),
        ] {
            let mut s = parse(&format!("sidebar_width = {text}")).unwrap();
            s.normalize();
            assert_eq!(s.sidebar_width, want, "{text}");
        }
    }

    #[test]
    fn connections_round_trip_without_a_password_field() {
        let mut s = Settings::default();
        s.connections.push(ConnConfig {
            id: "a".into(),
            name: "local".into(),
            host: "127.0.0.1".into(),
            ..Default::default()
        });
        let text = toml::to_string(&s).unwrap();
        assert!(!text.contains("password"));
        assert_eq!(parse(&text).unwrap().connections, s.connections);
    }

    #[test]
    fn tabs_round_trip_with_odd_text() {
        let mut s = Settings::default();
        s.tabs.push(SavedTab {
            conn: "a".into(),
            db: "main".into(),
            title: Some("notes".into()),
            text: "SELECT 'it''s'\n\"x\" \\ ;".into(),
        });
        assert_eq!(parse(&toml::to_string(&s).unwrap()).unwrap().tabs, s.tabs);
    }

    #[test]
    fn invalid_file_is_an_error_not_defaults() {
        assert!(parse("width = \"wide\"").is_err());
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fastdb-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = temp_dir("roundtrip");
        let s = Settings {
            language: "pt_BR".into(),
            theme: "dark".into(),
            width: 700,
            height: 500,
            x: None,
            y: None,
            ..Settings::default()
        };
        s.save_to(&dir).unwrap();
        let loaded = Settings::load_from(&dir);
        assert_eq!(
            (
                loaded.language.as_str(),
                loaded.theme.as_str(),
                loaded.width,
                loaded.height
            ),
            ("pt_BR", "dark", 700, 500)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_file_is_kept_as_bad_and_defaults_are_used() {
        let dir = temp_dir("bad");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.toml"), "width = \"wide\"").unwrap();
        assert_eq!(Settings::load_from(&dir).width, Settings::default().width);
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("settings.toml.bad."))
        );
        assert!(!dir.join("settings.toml").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_defaults_to_system_and_unknown_values_are_reset() {
        let mut old: Settings = toml::from_str("width = 700").unwrap();
        old.normalize();
        assert_eq!(old.theme, "");
        let mut odd: Settings = toml::from_str("theme = \"blue\"").unwrap();
        odd.normalize();
        assert_eq!(odd.theme, "");
        let mut dark: Settings = toml::from_str("theme = \"dark\"").unwrap();
        dark.normalize();
        assert_eq!(dark.theme, "dark");
    }

    #[test]
    fn change_reports_only_a_real_difference() {
        let mut theme = String::from("dark");
        assert!(!Settings::change(&mut theme, "dark"), "same value: nothing to save");
        assert!(Settings::change(&mut theme, ""));
        assert_eq!(theme, "");
    }

    #[test]
    fn indent_defaults_to_four_and_only_two_or_four_are_kept() {
        let mut s: Settings = toml::from_str("width = 900").unwrap();
        assert_eq!(s.indent, 4);
        for (text, want) in [
            ("indent = 2", 2),
            ("indent = 4", 4),
            ("indent = 3", 4),
            ("indent = 0", 4),
        ] {
            s = toml::from_str(text).unwrap();
            s.normalize();
            assert_eq!(s.indent, want, "{text}");
        }
    }

    #[test]
    fn maximized_defaults_to_false_for_old_files() {
        let s: Settings = toml::from_str("width = 900").unwrap();
        assert!(!s.maximized);
        let s: Settings = toml::from_str("maximized = true").unwrap();
        assert!(s.maximized);
    }

    #[test]
    fn window_size_is_clamped_both_ways() {
        let mut s: Settings = toml::from_str("width = 4000000000\nheight = 1").unwrap();
        s.normalize();
        assert_eq!((s.width, s.height), (MAX_SIZE, MIN_SIZE.1));
    }
}

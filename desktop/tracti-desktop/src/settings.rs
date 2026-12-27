//! The app's own preferences (appearance, start range, refresh timer),
//! kept in `desktop.toml` beside tracti's `config.toml`.
//! Data settings (peers, meters) stay in `config.toml`. The jobs
//! orchestrator's address is kept here; its credential never is.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tracti_view::nav::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];

    pub fn title(self) -> &'static str {
        match self {
            Appearance::System => "System",
            Appearance::Light => "Light",
            Appearance::Dark => "Dark",
        }
    }

    /// A forced appearance, or `None` to follow the system.
    pub fn dark(self) -> Option<bool> {
        match self {
            Appearance::System => None,
            Appearance::Light => Some(false),
            Appearance::Dark => Some(true),
        }
    }

    pub fn scheme(self) -> rune::ColorScheme {
        match self {
            Appearance::System => rune::ColorScheme::System,
            Appearance::Light => rune::ColorScheme::Light,
            Appearance::Dark => rune::ColorScheme::Dark,
        }
    }
}

/// Refresh choices, in seconds (`0`: only on demand).
pub const REFRESH_CHOICES: [(u64, &str); 4] =
    [(0, "Off"), (30, "30s"), (60, "1 min"), (300, "5 min")];

/// The ranges a window can open on.
pub const RANGES: [Range; 4] = [Range::Day, Range::Week, Range::Month, Range::All];

/// The range's long name (`Last 7 days`).
pub fn range_title(r: Range) -> &'static str {
    match r {
        Range::Day => "24 hours",
        Range::Week => "7 days",
        Range::Month => "30 days",
        Range::All => "All time",
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    /// The range the window opens on (`24h`, `7d`, `30d`, `all`).
    pub range: String,
    /// Rescan and reload this often, in seconds; 0 turns the timer off.
    pub refresh_secs: u64,
    pub auto_update: bool,
    pub channel: tracti_model::UpdateChannel,
    // An existing desktop-only opt-in must not silently gain CLI writes.
    pub include_cli: Option<bool>,
    /// The Jobs view's orchestrator (`https://host:7879`); empty: none.
    pub jobs_orchestrator: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            appearance: Appearance::System,
            range: Range::Week.label().into(),
            refresh_secs: 60,
            auto_update: false,
            channel: tracti_model::UpdateChannel::Stable,
            include_cli: None,
            jobs_orchestrator: String::new(),
        }
    }
}

impl Settings {
    pub fn include_cli(&self) -> bool {
        self.include_cli.unwrap_or(!self.auto_update)
    }

    pub fn range(&self) -> Range {
        RANGES
            .into_iter()
            .find(|r| r.label() == self.range)
            .unwrap_or(Range::Week)
    }

    /// `desktop.toml` next to tracti's default `config.toml`.
    pub fn default_path() -> Option<PathBuf> {
        Some(
            tracti_engine::config::default_config_path()?
                .parent()?
                .join("desktop.toml"),
        )
    }

    /// The saved settings; defaults when the file is missing or unreadable.
    pub fn load(path: &Path) -> Settings {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string(self)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_a_missing_or_partial_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tracti").join("desktop.toml");
        assert_eq!(Settings::load(&path), Settings::default());
        let s = Settings {
            appearance: Appearance::Dark,
            range: "30d".into(),
            refresh_secs: 300,
            auto_update: true,
            channel: tracti_model::UpdateChannel::Development,
            include_cli: Some(true),
            jobs_orchestrator: "https://antpc:7879".into(),
        };
        s.save(&path).expect("save");
        assert_eq!(Settings::load(&path), s);
        assert_eq!(s.range(), Range::Month);
        std::fs::write(&path, "appearance = \"light\"\n").expect("write");
        let partial = Settings::load(&path);
        assert_eq!(partial.appearance, Appearance::Light);
        assert_eq!(partial.refresh_secs, 60);
        assert!(!partial.auto_update);
        assert!(partial.jobs_orchestrator.is_empty());
        assert!(partial.include_cli());
        std::fs::write(&path, "auto_update = true\n").unwrap();
        assert!(!Settings::load(&path).include_cli());
    }
}

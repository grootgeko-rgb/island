//! The few preferences that outlive a run, in one small JSON file:
//! `%LOCALAPPDATA%\island\settings.json`.
//!
//! There was no general settings store before 3.6 (per-recording offsets are
//! lyric data, in `lyrics\offsets.txt`), so this is the minimal one: a flat
//! object, parsed by the app's own `json` module, with unknown keys ignored and
//! anything unreadable falling back to the defaults. It is never load-bearing
//! for playback.

use crate::json;
use crate::timing::TimingMode;
use std::path::PathBuf;

/// Persisted preferences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub timing_mode: TimingMode,
    /// Index into [`crate::themes::THEMES`].
    pub theme: usize,
}

/// Where the settings live, next to the lyric cache and the offsets file.
pub fn path() -> PathBuf {
    match std::env::var("LOCALAPPDATA") {
        Ok(base) if !base.is_empty() => PathBuf::from(base).join("island").join("settings.json"),
        _ => std::env::temp_dir().join("island-settings.json"),
    }
}

/// Parse a settings document. Missing or invalid fields keep their defaults;
/// this is a preference file, not an input to be validated.
pub fn parse(text: &str) -> Settings {
    let mut settings = Settings::default();
    let Ok(value) = json::parse(text) else {
        return settings;
    };
    if let Some(json::Value::Str(mode)) = value.get("timing_mode") {
        if let Some(mode) = TimingMode::parse(mode) {
            settings.timing_mode = mode;
        }
    }
    if let Some(json::Value::Num(theme)) = value.get("theme") {
        if theme.is_finite() && *theme >= 0.0 {
            settings.theme = *theme as usize;
        }
    }
    settings
}

/// The canonical document: two keys, stable order, no whitespace.
pub fn encode(settings: &Settings) -> String {
    json::Value::Obj(vec![
        (
            "timing_mode".to_string(),
            json::Value::Str(settings.timing_mode.key().to_string()),
        ),
        ("theme".to_string(), json::Value::Num(settings.theme as f64)),
    ])
    .encode()
}

/// Read the settings, or the defaults when the file does not exist yet.
pub fn load() -> Settings {
    std::fs::read_to_string(path())
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// Write the settings. Best effort: a read-only profile must not break the app.
pub fn save(settings: &Settings) {
    let path = path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, encode(settings).as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_auto_and_the_first_theme() {
        let s = Settings::default();
        assert_eq!(s.timing_mode, TimingMode::Auto);
        assert_eq!(s.theme, 0);
        assert_eq!(parse(""), s);
        assert_eq!(parse("not json"), s);
    }

    #[test]
    fn a_settings_document_round_trips() {
        let s = Settings {
            timing_mode: TimingMode::Line,
            theme: 2,
        };
        assert_eq!(encode(&s), r#"{"timing_mode":"line","theme":2}"#);
        assert_eq!(parse(&encode(&s)), s);
    }

    #[test]
    fn unknown_keys_are_ignored_and_bad_values_keep_defaults() {
        let text = r#"{"timing_mode":"nonsense","theme":-4,"future":true}"#;
        assert_eq!(parse(text), Settings::default());
        let text = r#"{"timing_mode":"forced_words","theme":1,"future":true}"#;
        assert_eq!(
            parse(text),
            Settings {
                timing_mode: TimingMode::ForcedWords,
                theme: 1,
            }
        );
    }

    #[test]
    fn the_path_sits_under_the_island_profile_directory() {
        let path = path();
        let name = path.file_name().unwrap().to_string_lossy();
        assert_eq!(name, "settings.json");
        if std::env::var("LOCALAPPDATA").is_ok() {
            assert!(path.to_string_lossy().contains("island"));
        }
    }
}

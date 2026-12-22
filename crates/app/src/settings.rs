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
use std::path::{Path, PathBuf};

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
            // The theme list is dense but it shrank when two looks were
            // removed: an index past the end can only be a pre-removal value
            // (the old list had more themes). Clamp it to the last remaining
            // theme - never panic, never keep a removed theme selectable.
            // In-range indices are kept as-is: without a version marker in the
            // document an old index cannot be told apart from a current one,
            // and every in-range index names a remaining theme.
            settings.theme = (*theme as usize).min(crate::themes::THEMES.len() - 1);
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

/// Read the settings at `path`, or the defaults when the file does not exist.
pub fn load_from(path: &Path) -> Settings {
    std::fs::read_to_string(path)
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// Write the settings at `path`. Best effort: a read-only profile must not
/// break the app.
pub fn save_to(path: &Path, settings: &Settings) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, encode(settings).as_bytes());
}

/// Read the settings, or the defaults when the file does not exist yet.
pub fn load() -> Settings {
    load_from(&path())
}

/// Write the settings. Best effort: a read-only profile must not break the app.
pub fn save(settings: &Settings) {
    save_to(&path(), settings)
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

    /// An existing profile survives: a forced preference stays forced (the
    /// reading projection must not silently coerce it), and an older document
    /// without a timing key reads as Auto.
    #[test]
    fn an_existing_profile_keeps_its_preference() {
        let forced = parse(r#"{"timing_mode":"forced_words","theme":2}"#);
        assert_eq!(forced.timing_mode, TimingMode::ForcedWords);
        assert_eq!(forced.theme, 2);
        // Before timing_mode existed: the theme reads, timing is Auto.
        let old = parse(r#"{"theme":1}"#);
        assert_eq!(old.timing_mode, TimingMode::Auto);
        assert_eq!(old.theme, 1);
        // A clean Auto profile is Auto, not forced.
        assert_eq!(
            parse(r#"{"timing_mode":"auto","theme":0}"#),
            Settings::default()
        );
    }

    /// The theme list shrank when Mist and Tokyo were removed. A saved index
    /// past the end is clamped to the last remaining theme; every in-range
    /// index is kept and names a remaining theme. Nothing panics.
    #[test]
    fn a_saved_theme_index_is_clamped_to_the_remaining_list() {
        let last = crate::themes::THEMES.len() - 1;
        for stale in [last + 1, last + 2, 1_000, usize::MAX] {
            let s = parse(&format!(r#"{{"theme":{stale}}}"#));
            assert_eq!(s.theme, last, "saved {stale}");
        }
        for live in [0, 1, 5, last] {
            let s = parse(&format!(r#"{{"theme":{live}}}"#));
            assert_eq!(s.theme, live, "saved {live}");
        }
        // The default is the first remaining theme, not a removed one.
        assert_eq!(Settings::default().theme, 0);
    }

    /// The file seam round-trips on disk, so load/save agree with parse/encode.
    #[test]
    fn a_settings_file_round_trips_on_disk() {
        let path =
            std::env::temp_dir().join(format!("island-settings-test-{}.json", std::process::id()));
        let settings = Settings {
            timing_mode: TimingMode::ForcedWords,
            theme: 1,
        };
        save_to(&path, &settings);
        assert_eq!(load_from(&path), settings);
        // A missing file is the defaults, not an error.
        let _ = std::fs::remove_file(&path);
        assert_eq!(load_from(&path), Settings::default());
    }
}

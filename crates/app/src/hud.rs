//! The offset HUD pill: its lifetime, its clamp and its label, as pure
//! functions shared by the D3D presenter and the GDI painter.
//!
//! Sign convention: the per-track offset is *added* to the playback position
//! before the lyric line is chosen (`at_ms = position + lyric_offset +
//! track_offset`). A POSITIVE offset advances the lyric clock, so the line
//! appears EARLIER than the audio. The pill prints the stored value (the same
//! number as `offsets.txt` and the tray's reset label) with the on-screen
//! direction spelled out, never a bare sign.

/// One `[` / `]` step.
pub const NUDGE_MS: f64 = 25.0;
/// The nudge is a fine correction; the tray keeps its coarser ±30 s range.
pub const NUDGE_LIMIT_MS: f64 = 2000.0;
/// The pill is fully opaque this long after a keypress...
pub const HOLD_MS: u64 = 1200;
/// ...then fades out over this long.
pub const FADE_MS: u64 = 300;
/// Press to gone.
pub const TOTAL_MS: u64 = HOLD_MS + FADE_MS;

/// Opacity with `remaining_ms` left before the pill disappears: opaque for the
/// hold, then linear out. A pure function of the deadline so both painters
/// agree, and so the 144 Hz presenter can fade without repainting any layer.
pub fn alpha(remaining_ms: u64) -> f32 {
    (remaining_ms as f32 / FADE_MS as f32).clamp(0.0, 1.0)
}

/// The stored offset nudged by `delta`, kept within ±[`NUDGE_LIMIT_MS`].
///
/// A value already outside the limit (set from the tray) is never jumped: the
/// bounds widen to include it, so a nudge can bring it back but not push it
/// further out.
pub fn nudged(current: f64, delta: f64) -> f64 {
    let lo = current.min(-NUDGE_LIMIT_MS);
    let hi = current.max(NUDGE_LIMIT_MS);
    (current + delta).clamp(lo, hi)
}

/// The position the lyric clock is read at: the one place the offset sign is
/// defined. Never negative: a clock that has not started reads as zero.
pub fn effective_ms(position_ms: f64, lyric_offset: f64, track_offset: f64) -> u64 {
    (position_ms + lyric_offset + track_offset).max(0.0) as u64
}

/// The stored-offset delta for a tray lyric command, or `None` for any other
/// command. The one mapping: the offset is added to the lyric clock, so
/// "earlier" is a positive delta. The tray labels and the HUD pill both read
/// this convention, and a test pins it so a sign cannot silently invert again.
pub fn tray_delta(command: usize) -> Option<f64> {
    match command {
        crate::tray::CMD_LYRIC_EARLIER => Some(100.0),
        crate::tray::CMD_LYRIC_LATER => Some(-100.0),
        _ => None,
    }
}

/// Pill text. The number is the stored offset; the word is what the viewer
/// sees, so a bare "+25" can never be read as "later".
pub fn label(offset_ms: f64) -> String {
    let ms = offset_ms.round() as i64;
    match ms {
        0 => "Offset: 0 ms".to_string(),
        ms if ms > 0 => format!("Offset: +{ms} ms (earlier)"),
        ms => format!("Offset: {ms} ms (later)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nudge_steps_by_25_and_clamps() {
        assert_eq!(nudged(0.0, NUDGE_MS), 25.0);
        assert_eq!(nudged(0.0, -NUDGE_MS), -25.0);
        assert_eq!(nudged(1990.0, NUDGE_MS), NUDGE_LIMIT_MS);
        assert_eq!(nudged(-1990.0, -NUDGE_MS), -NUDGE_LIMIT_MS);
        // Already beyond the nudge limit (set from the tray): no jump inward.
        assert_eq!(nudged(5000.0, NUDGE_MS), 5000.0);
        assert_eq!(nudged(5000.0, -NUDGE_MS), 4975.0);
        assert_eq!(nudged(-5000.0, -NUDGE_MS), -5000.0);
        assert_eq!(nudged(-5000.0, NUDGE_MS), -4975.0);
    }

    #[test]
    fn positive_offset_shows_the_lyric_earlier() {
        // at_ms = position + offsets, and the shown line is the latest one at
        // or before at_ms: a larger at_ms means the line arrives sooner.
        let base = effective_ms(1000.0, 0.0, 0.0);
        assert_eq!(base, 1000);
        assert_eq!(effective_ms(1000.0, 0.0, 25.0), 1025);
        assert!(effective_ms(1000.0, 0.0, 25.0) > base);
        assert!(effective_ms(1000.0, 0.0, -25.0) < base);
        // The label follows the same direction: + is earlier, - is later.
        assert_eq!(label(25.0), "Offset: +25 ms (earlier)");
        assert_eq!(label(-25.0), "Offset: -25 ms (later)");
        assert_eq!(label(0.0), "Offset: 0 ms");
        // A position that has not started never wraps below zero.
        assert_eq!(effective_ms(-40.0, 0.0, 0.0), 0);
        // Global and per-track offsets add: the same sign on both.
        assert_eq!(effective_ms(100.0, 50.0, 25.0), 175);
    }

    #[test]
    fn hud_alpha_holds_then_fades() {
        assert_eq!(alpha(TOTAL_MS), 1.0); // just pressed
        assert_eq!(alpha(HOLD_MS), 1.0); // the fade starts after the hold
        assert!((alpha(FADE_MS / 2) - 0.5).abs() < 0.01); // halfway out
        assert_eq!(alpha(0), 0.0);
        assert_eq!(alpha(u64::MAX), 1.0);
    }

    #[test]
    fn tray_offset_commands_map_to_their_stored_deltas() {
        use crate::tray::{CMD_LYRIC_EARLIER, CMD_LYRIC_LATER};
        assert_eq!(tray_delta(CMD_LYRIC_EARLIER), Some(100.0));
        assert_eq!(tray_delta(CMD_LYRIC_LATER), Some(-100.0));
        assert_eq!(tray_delta(0), None);
        assert_eq!(tray_delta(crate::tray::CMD_LYRIC_RESET), None);
        // The direction the HUD promises: a positive delta advances the lyric
        // clock (earlier), a negative one delays it (later).
        let at = effective_ms(1_000.0, 0.0, 0.0);
        assert!(effective_ms(1_000.0, 0.0, tray_delta(CMD_LYRIC_EARLIER).unwrap()) > at);
        assert!(effective_ms(1_000.0, 0.0, tray_delta(CMD_LYRIC_LATER).unwrap()) < at);
    }
}

//! The fullscreen control bar: when it is visible, where its buttons are, and
//! which one a click hits.
//!
//! Pure, like `hud`: the GDI painter, the D2D renderer and the window
//! procedure all ask this module, so the button that is drawn is the button
//! that is clicked. Nothing here allocates a window or reads a clock.

use island_core::geometry::Rect;

/// How long the bar stays up after the last input.
pub const HIDE_MS: u64 = 2_000;

/// Visibility state, on the process clock (milliseconds since start).
///
/// The deadline is absolute, so the D3D render thread can let the bar expire by
/// comparing against its own `t` without a wakeup or a republish: no timer, no
/// new thread, and nothing at all while fullscreen is closed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BarState {
    /// Explicitly hidden with H: mouse movement does not bring it back.
    pub hidden: bool,
    /// When it disappears; 0 when it was never shown.
    pub until_ms: u64,
}

impl BarState {
    pub fn visible(&self, now_ms: u64) -> bool {
        !self.hidden && self.until_ms > now_ms
    }

    /// Fullscreen just opened: show briefly, and clear an old explicit hide.
    pub fn open(&mut self, now_ms: u64) {
        self.hidden = false;
        self.until_ms = now_ms + HIDE_MS;
    }

    /// Mouse movement or a key press: extend, unless explicitly hidden.
    pub fn touch(&mut self, now_ms: u64) {
        if !self.hidden {
            self.until_ms = now_ms + HIDE_MS;
        }
    }

    /// H: hide for real, or bring it back.
    pub fn toggle_hidden(&mut self, now_ms: u64) {
        self.hidden = !self.hidden;
        if !self.hidden {
            self.until_ms = now_ms + HIDE_MS;
        }
    }

    /// Closing fullscreen: forget everything about this session.
    pub fn close(&mut self) {
        *self = Self::default();
    }
}

/// What a button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    CycleTheme,
    ToggleTiming,
    ToggleHidden,
}

impl Action {
    /// Whether the button has anything to do right now.
    ///
    /// The timing button is only offered when a timing choice exists, and it
    /// is inert when the choice cannot switch planes (a word-timed or plain
    /// document, or no forced-word synthesis). Theme and hide always respond.
    /// The bar has no disabled *look* yet; this is the pure gate the click and
    /// key paths consult, so a disabled button never acts even while it is
    /// still drawn.
    pub fn enabled(self, timing_available: bool) -> bool {
        match self {
            Action::ToggleTiming => timing_available,
            Action::CycleTheme | Action::ToggleHidden => true,
        }
    }
}

/// The most labels a bar ever shows: theme, timing, hide.
pub const MAX_LABELS: usize = 3;

/// The bar's labels for one document, left to right: the named theme, the
/// timing choice when there is one (word-timed documents have none), and the
/// hide toggle.
///
/// Reused across frames: `update` clears each `String` instead of rebuilding
/// the list, so a steady bar allocates nothing after its first paint. Both the
/// GDI painter and the D3D renderer keep one of these.
pub struct Labels {
    actions: [Action; MAX_LABELS],
    texts: [String; MAX_LABELS],
    len: usize,
}

impl Default for Labels {
    fn default() -> Self {
        Self {
            actions: [Action::CycleTheme; MAX_LABELS],
            texts: Default::default(),
            len: 0,
        }
    }
}

impl Labels {
    fn push(&mut self, action: Action, text: &str) -> &mut String {
        let index = self.len;
        let slot = &mut self.texts[index];
        slot.clear();
        slot.push_str(text);
        self.actions[index] = action;
        self.len += 1;
        slot
    }

    /// Refill for one document.
    pub fn update(&mut self, theme_name: &str, timing: Option<&str>) {
        self.len = 0;
        self.push(Action::CycleTheme, "Theme: ")
            .push_str(theme_name);
        if let Some(timing) = timing {
            self.push(Action::ToggleTiming, timing);
        }
        self.push(Action::ToggleHidden, "Hide (H)");
    }

    fn get(&self, index: usize) -> (Action, &str) {
        (self.actions[index], self.texts[index].as_str())
    }

    /// The labels as the borrowed pairs `layout` takes, on the stack: the
    /// returned array is valid for `len` entries.
    pub fn refs(&self) -> ([(Action, &str); MAX_LABELS], usize) {
        let mut out = [(Action::CycleTheme, ""); MAX_LABELS];
        for (slot, index) in out.iter_mut().zip(0..self.len) {
            *slot = self.get(index);
        }
        (out, self.len)
    }
}

/// Bar type size for a screen height: one step below the chrome line so the
/// bar reads as controls, not as another lyric.
pub fn font_px(screen_h: i32) -> i32 {
    (screen_h / 64).clamp(11, 28)
}

/// Height of a button: text plus breathing room.
pub fn bar_height(screen_h: i32) -> f32 {
    font_px(screen_h) as f32 * 2.2
}

/// Horizontal padding inside a button.
fn pad_x(px: i32) -> f32 {
    px as f32 * 0.9
}

/// The gap between buttons.
fn gap(px: i32) -> f32 {
    (px as f32 * 0.6).max(6.0)
}

/// Lay the bar out for this surface: a bottom-centred row of pills sitting
/// above the track title / Esc line. `labels` is `(action, text)` left to
/// right; text is measured by `measure(text, px)`.
///
/// Returns one rect per label, in the same order. The row is centred as a
/// whole, and a row wider than the screen is still laid out (it clips at the
/// edges rather than reflowing).
pub fn layout(
    screen_w: i32,
    screen_h: i32,
    labels: &[(Action, &str)],
    measure: &mut dyn FnMut(&str, i32) -> f32,
) -> Vec<(Action, Rect)> {
    if labels.is_empty() {
        return Vec::new();
    }
    let px = font_px(screen_h);
    let h = bar_height(screen_h);
    let gap = gap(px);
    let widths: Vec<f32> = labels
        .iter()
        .map(|(_, text)| measure(text, px) + pad_x(px) * 2.0)
        .collect();
    let total: f32 = widths.iter().sum::<f32>() + gap * (labels.len() - 1) as f32;
    let chrome = (screen_h / 60).clamp(12, 36) as f32;
    let y = screen_h as f32 - 30.0 - chrome - 12.0 - h;
    let mut x = (screen_w as f32 - total) * 0.5;
    labels
        .iter()
        .zip(widths)
        .map(|((action, _), w)| {
            let rect = Rect::new(x, y, w, h);
            x += w + gap;
            (*action, rect)
        })
        .collect()
}

/// The button under a point, with a few pixels of slop: a pill is a bigger
/// target than its glyphs.
pub fn hit(buttons: &[(Action, Rect)], x: f32, y: f32) -> Option<Action> {
    buttons
        .iter()
        .find(|(_, rect)| rect.inset(-4.0).contains(x, y))
        .map(|(action, _)| *action)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(text: &str, px: i32) -> f32 {
        text.chars().count() as f32 * px as f32 * 0.6
    }

    const LABELS: [(Action, &str); 3] = [
        (Action::CycleTheme, "Theme: Prismatic Silk"),
        (Action::ToggleTiming, "Timing: Forced words"),
        (Action::ToggleHidden, "Hide (H)"),
    ];

    #[test]
    fn the_bar_shows_briefly_and_auto_hides() {
        let mut bar = BarState::default();
        assert!(!bar.visible(0), "nothing is shown before fullscreen opens");
        bar.open(1_000);
        assert!(bar.visible(1_000));
        assert!(bar.visible(2_999));
        assert!(!bar.visible(3_000), "two seconds after the last input");
        // A mouse move extends the deadline.
        bar.touch(2_500);
        assert!(bar.visible(4_499));
        assert!(!bar.visible(4_500));
    }

    #[test]
    fn hiding_is_explicit_and_survives_mouse_movement() {
        let mut bar = BarState::default();
        bar.open(0);
        bar.toggle_hidden(100);
        assert!(bar.hidden);
        assert!(!bar.visible(100));
        // Mouse movement does not re-show an explicitly hidden bar...
        bar.touch(500);
        assert!(!bar.visible(500));
        // ...until H is pressed again.
        bar.toggle_hidden(900);
        assert!(!bar.hidden);
        assert!(bar.visible(900));
        // Closing the session forgets both.
        bar.close();
        assert_eq!(bar, BarState::default());
    }

    #[test]
    fn the_row_is_bottom_centred_and_ordered() {
        let mut m = measure;
        let buttons = layout(1920, 1080, &LABELS, &mut m);
        assert_eq!(buttons.len(), 3);
        assert_eq!(
            buttons.iter().map(|(a, _)| *a).collect::<Vec<_>>(),
            LABELS.map(|(a, _)| a)
        );
        let first = buttons[0].1;
        let last = buttons[2].1;
        let row_w = last.right() - first.x;
        let left = first.x;
        let right = 1920.0 - last.right();
        assert!((left - right).abs() < 1.0, "not centred: {left} vs {right}");
        assert!(row_w > 0.0);
        // Sits above the title / Esc line (h - 30) with room to spare.
        assert!(first.bottom() < 1080.0 - 30.0);
        // Buttons do not overlap and share one baseline.
        assert!(buttons[0].1.right() < buttons[1].1.x);
        assert!(buttons[1].1.right() < buttons[2].1.x);
        for (_, rect) in buttons {
            assert_eq!(rect.y, first.y);
            assert_eq!(rect.h, first.h);
        }
    }

    #[test]
    fn the_bar_scales_with_the_screen_and_never_leaves_it() {
        for h in [480, 720, 1080, 1440, 2160] {
            let mut m = measure;
            let buttons = layout(1920, h, &LABELS, &mut m);
            let first = buttons[0].1;
            assert!(
                first.y > h as f32 * 0.5,
                "the bar belongs at the bottom: {h}"
            );
            assert!(first.bottom() <= h as f32, "off screen at {h}");
            assert!(font_px(h) >= 11);
        }
    }

    #[test]
    fn a_click_hits_the_button_it_is_on() {
        let mut m = measure;
        let buttons = layout(1920, 1080, &LABELS, &mut m);
        for &(action, rect) in &buttons {
            assert_eq!(hit(&buttons, rect.mid_x(), rect.mid_y()), Some(action));
        }
        assert_eq!(hit(&buttons, 4.0, 4.0), None);
        // The pill's edge plus slop still hits; well outside does not.
        let (_, rect) = buttons[1];
        assert_eq!(
            hit(&buttons, rect.x - 3.0, rect.mid_y()),
            Some(Action::ToggleTiming)
        );
        assert_eq!(hit(&buttons, buttons[0].1.x - 20.0, rect.mid_y()), None);
    }

    #[test]
    fn a_word_synced_track_simply_has_one_fewer_button() {
        let mut m = measure;
        let labels = [
            (Action::CycleTheme, "Theme: Mist · Lilac Orbs"),
            (Action::ToggleHidden, "Hide (H)"),
        ];
        let buttons = layout(1920, 1080, &labels, &mut m);
        assert_eq!(buttons.len(), 2);
        assert_eq!(
            buttons.iter().map(|(a, _)| *a).collect::<Vec<_>>(),
            [Action::CycleTheme, Action::ToggleHidden]
        );
    }

    #[test]
    fn a_timing_button_without_a_choice_is_disabled() {
        assert!(Action::CycleTheme.enabled(false));
        assert!(Action::ToggleHidden.enabled(false));
        assert!(
            !Action::ToggleTiming.enabled(false),
            "no timing choice means the timing button must not respond"
        );
        assert!(Action::ToggleTiming.enabled(true));
    }

    #[test]
    fn labels_follow_the_theme_and_the_timing_choice() {
        let mut labels = Labels::default();
        labels.update("ASCII · Night", Some("Timing: Line"));
        let (both, len) = labels.refs();
        assert_eq!(
            both[..len],
            [
                (Action::CycleTheme, "Theme: ASCII · Night"),
                (Action::ToggleTiming, "Timing: Line"),
                (Action::ToggleHidden, "Hide (H)"),
            ]
        );
        labels.update("Nordic Aurora Veil", None);
        let (word, len) = labels.refs();
        assert_eq!(len, 2, "no timing choice for word-timed lyrics");
        assert_eq!(word[0].1, "Theme: Nordic Aurora Veil");
        assert_eq!(word[1].0, Action::ToggleHidden);
        // A second update reuses the buffers instead of growing the list.
        assert_eq!(len, 2);
    }
}

//! Named fullscreen themes.
//!
//! Each theme provides a four-stop gradient, ink, accent, overlay,
//! ghost/neighbor alpha, and HUD colours. Values are literals pinned by
//! tests; only album-art-derived liquid accents are WCAG-clamped
//! (`palette.rs`).

/// One named fullscreen look.
///
/// A few fields are inventory rather than inputs to the current renderer
/// (`overlay` is the theme's full-screen tint, `ghost`/`neighbor` are the
/// same numbers the shared motion formulas already use). They are kept as real
/// tokens so the mapping is complete and testable, hence the allow.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NamedTheme {
    pub name: &'static str,
    /// Shader gradient stops, dark to light, exactly as `palettes[k]`.
    /// `gradient[0]` is the base background.
    pub gradient: [[u8; 3]; 4],
    /// Base text colour (`ink[k]`).
    pub text: [u8; 3],
    /// Karaoke fill / accent: the third gradient stop.
    pub accent: [u8; 3],
    /// The theme's full-screen tint over the shader (`RGBA`).
    pub overlay: [u8; 4],
    /// Ghost alpha of the unit being left: at settle 0 and at settle 1.
    pub ghost: (f32, f32),
    /// Alpha of every other neighbour.
    pub neighbor: f32,
    pub hud_bg: [u8; 3],
    pub hud_border: [u8; 3],
    pub hud_text: [u8; 3],
    pub hud_secondary: [u8; 3],
}

impl NamedTheme {
    /// The opaque backdrop behind the lyrics.
    pub fn base(&self) -> [u8; 3] {
        self.gradient[0]
    }

    /// The light trail is the ink itself, stroked in the theme's ink colour.
    pub fn trail(&self) -> [u8; 3] {
        self.text
    }

    /// The four gradient stops as core colours, dark to light.
    pub fn stops(&self) -> [island_core::geometry::Color; 4] {
        self.gradient
            .map(|c| island_core::geometry::Color::rgb8(c[0], c[1], c[2]))
    }

    /// The island-surface theme for this look: the compact pill and the band
    /// take the named theme's gradient, ink and accent, exactly as the
    /// fullscreen surface does.
    ///
    /// Reduced motion keeps the same tokens but flattens the body to stop 0:
    /// a static fill, no gradient. The secondary and control alphas are
    /// derived from the ink rather than being new colours, so the named values
    /// stay exact.
    pub fn island_theme(&self, reduced: bool) -> island_core::theme::Theme {
        use island_core::geometry::Color;
        let ink = Color::rgb8(self.text[0], self.text[1], self.text[2]);
        let base = Color::rgb8(
            self.gradient[0][0],
            self.gradient[0][1],
            self.gradient[0][2],
        );
        island_core::theme::Theme {
            surface: base,
            backdrop: (!reduced).then(|| self.stops()),
            surface_edge: ink.with_alpha(0.16),
            shadow: Color::BLACK.with_alpha(0.30),
            text_primary: ink,
            text_secondary: ink.with_alpha(0.72),
            accent: Color::rgb8(self.accent[0], self.accent[1], self.accent[2]),
            unsung: ink.with_alpha(0.22),
            scrub: ink.with_alpha(0.28),
            meter: ink.with_alpha(0.55),
        }
    }
}

/// The three looks, in list order.
pub const THEMES: [NamedTheme; 3] = [
    NamedTheme {
        name: "Mist · Lilac Orbs",
        gradient: [
            [0x0b, 0x0c, 0x10],
            [0x49, 0x48, 0x78],
            [0xa7, 0x8a, 0xcb],
            [0xd8, 0xc2, 0xf3],
        ],
        text: [0xff, 0xfa, 0xff],
        accent: [0xa7, 0x8a, 0xcb],
        overlay: [0x0b, 0x0c, 0x10, 0x5a],
        ghost: (0.13, 0.71),
        neighbor: 0.09,
        hud_bg: [0x1b, 0x1b, 0x20],
        hud_border: [0x36, 0x36, 0x3d],
        hud_text: [0xfa, 0xfa, 0xfa],
        hud_secondary: [0xaa, 0xaa, 0xb5],
    },
    NamedTheme {
        name: "Blurry · Riso Halftone",
        gradient: [
            [0x3a, 0x5b, 0xff],
            [0xff, 0x4f, 0x7b],
            [0xff, 0xb8, 0x00],
            [0xf6, 0xf1, 0xe7],
        ],
        text: [0x10, 0x12, 0x22],
        accent: [0xff, 0xb8, 0x00],
        overlay: [0xf6, 0xf1, 0xe7, 0x42],
        ghost: (0.13, 0.71),
        neighbor: 0.09,
        hud_bg: [0x1b, 0x1b, 0x20],
        hud_border: [0x36, 0x36, 0x3d],
        hud_text: [0xfa, 0xfa, 0xfa],
        hud_secondary: [0xaa, 0xaa, 0xb5],
    },
    NamedTheme {
        name: "ASCII · Night",
        gradient: [
            [0x08, 0x09, 0x0c],
            [0x1f, 0x3f, 0xff],
            [0x47, 0xc6, 0xff],
            [0xd9, 0xfb, 0xff],
        ],
        text: [0xd9, 0xfb, 0xff],
        accent: [0x47, 0xc6, 0xff],
        overlay: [0x08, 0x09, 0x0c, 0x44],
        ghost: (0.13, 0.71),
        neighbor: 0.09,
        hud_bg: [0x1b, 0x1b, 0x20],
        hud_border: [0x36, 0x36, 0x3d],
        hud_text: [0xfa, 0xfa, 0xfa],
        hud_secondary: [0xaa, 0xaa, 0xb5],
    },
];

/// The theme at `index`, wrapped so a corrupt settings value is harmless.
pub fn theme(index: usize) -> &'static NamedTheme {
    &THEMES[index % THEMES.len()]
}

/// The next theme in list order.
pub fn next(index: usize) -> usize {
    (index + 1) % THEMES.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact hex for the default look, stop by stop.
    #[test]
    fn the_mist_theme_has_the_expected_hex() {
        let mist = theme(0);
        assert_eq!(mist.name, "Mist · Lilac Orbs");
        assert_eq!(
            mist.gradient,
            [
                [0x0b, 0x0c, 0x10],
                [0x49, 0x48, 0x78],
                [0xa7, 0x8a, 0xcb],
                [0xd8, 0xc2, 0xf3]
            ]
        );
        assert_eq!(mist.text, [0xff, 0xfa, 0xff]);
        assert_eq!(mist.accent, mist.gradient[2]);
        assert_eq!(mist.overlay, [0x0b, 0x0c, 0x10, 0x5a]);
        assert_eq!(mist.hud_bg, [0x1b, 0x1b, 0x20]);
        assert_eq!(mist.hud_border, [0x36, 0x36, 0x3d]);
        assert_eq!(mist.hud_secondary, [0xaa, 0xaa, 0xb5]);
        assert_eq!(mist.base(), [0x0b, 0x0c, 0x10]);
        assert_eq!(mist.trail(), mist.text);
    }

    /// Each named look maps to its four gradient stops: the theme is the
    /// whole background gradient, not just its darkest stop.
    #[test]
    fn every_theme_maps_to_its_four_stops() {
        let expected: [[[u8; 3]; 4]; 3] = [
            [
                [0x0b, 0x0c, 0x10],
                [0x49, 0x48, 0x78],
                [0xa7, 0x8a, 0xcb],
                [0xd8, 0xc2, 0xf3],
            ],
            [
                [0x3a, 0x5b, 0xff],
                [0xff, 0x4f, 0x7b],
                [0xff, 0xb8, 0x00],
                [0xf6, 0xf1, 0xe7],
            ],
            [
                [0x08, 0x09, 0x0c],
                [0x1f, 0x3f, 0xff],
                [0x47, 0xc6, 0xff],
                [0xd9, 0xfb, 0xff],
            ],
        ];
        for (t, want) in THEMES.iter().zip(expected) {
            assert_eq!(t.gradient, want, "{}", t.name);
        }
    }

    /// The compact island takes the named look exactly: gradient body, ink and
    /// accent. Reduced motion flattens the body to stop 0.
    #[test]
    fn the_compact_island_takes_the_named_theme() {
        use island_core::geometry::Color;
        for t in THEMES {
            let island = t.island_theme(false);
            assert_eq!(island.backdrop, Some(t.stops()), "{}", t.name);
            assert_eq!(
                island.accent,
                Color::rgb8(t.accent[0], t.accent[1], t.accent[2])
            );
            assert_eq!(
                island.text_primary,
                Color::rgb8(t.text[0], t.text[1], t.text[2])
            );
            assert_eq!(
                island.surface,
                Color::rgb8(t.gradient[0][0], t.gradient[0][1], t.gradient[0][2])
            );
            let reduced = t.island_theme(true);
            assert_eq!(reduced.backdrop, None, "reduced motion is stop 0 flat");
            assert_eq!(reduced.surface, island.surface);
            assert_eq!(reduced.text_primary, island.text_primary);
        }
        // Default = the first theme.
        assert_eq!(
            THEMES[0].island_theme(false).backdrop,
            Some(THEMES[0].stops())
        );
    }

    #[test]
    fn all_three_looks_are_present_and_cycle_in_order() {
        assert_eq!(THEMES.len(), 3);
        assert_eq!(
            THEMES.map(|t| t.name),
            [
                "Mist · Lilac Orbs",
                "Blurry · Riso Halftone",
                "ASCII · Night"
            ]
        );
        assert_eq!(theme(1).gradient[0], [0x3a, 0x5b, 0xff]);
        assert_eq!(theme(2).gradient[0], [0x08, 0x09, 0x0c]);
        assert_eq!(theme(2).text, [0xd9, 0xfb, 0xff]);
        let mut i = 0;
        for _ in 0..3 {
            i = next(i);
        }
        assert_eq!(i, 0, "three steps come back around");
        assert_eq!(next(2), 0);
    }

    /// The ghost formula is the shared motion one, not a second copy: the
    /// theme's numbers are the ones `previous_alpha` already interpolates.
    #[test]
    fn ghost_and_neighbor_alphas_match_the_motion_formula() {
        for t in THEMES {
            assert_eq!(t.ghost.0, island_core::motion::previous_alpha(1.0));
            assert_eq!(t.ghost.1, island_core::motion::previous_alpha(0.0));
            assert_eq!(t.neighbor, 0.09);
        }
        // The next-line hint keeps the island's documented 0.08.
        assert_ne!(THEMES[0].neighbor, 0.08);
    }

    /// Named themes are used exactly; this is the report's contrast table.
    /// Nothing is clamped, so a failing pairing is visible rather than fixed
    /// behind the designer's back.
    #[test]
    fn contrast_is_reported_not_clamped() {
        fn channel(v: u8) -> f32 {
            let s = v as f32 / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        fn luminance(c: [u8; 3]) -> f32 {
            0.2126 * channel(c[0]) + 0.7152 * channel(c[1]) + 0.0722 * channel(c[2])
        }
        fn ratio(a: [u8; 3], b: [u8; 3]) -> f32 {
            let (la, lb) = (luminance(a), luminance(b));
            let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
            (hi + 0.05) / (lo + 0.05)
        }
        let text = THEMES.map(|t| ratio(t.text, t.base()));
        let accent = THEMES.map(|t| ratio(t.accent, t.base()));
        println!("text/base: {text:?} accent/base: {accent:?}");
        // The theme text is meant to be read: flag, don't clamp.
        assert!(text[0] > 7.0, "Mist text fails: {}", text[0]);
        assert!(text[2] > 7.0, "ASCII text fails: {}", text[2]);
        // Riso is dark ink on a saturated blue: measured, and below 7:1.
        assert!(text[1] < 4.5, "Riso text unexpectedly passes: {}", text[1]);
        // The HUD is the same chrome in every look and always legible.
        for t in THEMES {
            assert!(ratio(t.hud_text, t.hud_bg) > 12.0);
        }
    }
}

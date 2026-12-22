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
    /// The flat base is selected for ink contrast.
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
        // Dark ink needs paper behind it, including the flat fallback.
        if self.text[0] < 128 {
            self.gradient[3]
        } else {
            self.gradient[0]
        }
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
    /// Reduced motion keeps the same tokens but flattens the body to its base:
    /// a static fill, no gradient. The secondary and control alphas are
    /// derived from the ink rather than being new colours, so the named values
    /// stay exact.
    pub fn island_theme(&self, reduced: bool) -> island_core::theme::Theme {
        use island_core::geometry::Color;
        let ink = Color::rgb8(self.text[0], self.text[1], self.text[2]);
        let [r, g, b] = self.base();
        let base = Color::rgb8(r, g, b);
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

/// Named indices into [`THEMES`]. The list is dense: `Mist · Lilac Orbs` and
/// `Tokyo Neon` were removed, so every look after them moved down and these
/// constants are the single source of truth for the shader dispatch.
pub const RISO: usize = 0;
pub const ASCII_NIGHT: usize = 1;
pub const TIDE: usize = 2;
pub const SPEAKER: usize = 3;
pub const SMOKE: usize = 4;

/// The preview themes, in order.
pub const ASCII_HORIZON: usize = 5;
pub const PRISMATIC_SILK: usize = 6;
pub const CAESAR_BURGUNDY: usize = 7;
pub const PAINTED_SKY: usize = 8;
pub const ALBUM_ART: usize = 9;
pub const LANTERN_MIST: usize = 10;
pub const NORDIC_AURORA: usize = 11;

const fn reactive(name: &'static str, gradient: [[u8; 3]; 4]) -> NamedTheme {
    NamedTheme {
        name,
        gradient,
        text: [255, 250, 255],
        accent: gradient[2],
        overlay: [8, 5, 15, 80],
        ghost: (0.13, 0.71),
        neighbor: 0.09,
        hud_bg: [27, 27, 32],
        hud_border: [54, 54, 61],
        hud_text: [250, 250, 250],
        hud_secondary: [170, 170, 181],
    }
}

pub const THEMES: [NamedTheme; 12] = [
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
    NamedTheme {
        name: "Tide · Liquid Beats",
        gradient: [[5, 9, 26], [72, 75, 255], [24, 235, 214], [255, 78, 124]],
        text: [244, 255, 255],
        accent: [24, 235, 214],
        overlay: [5, 9, 26, 90],
        ghost: (0.13, 0.71),
        neighbor: 0.09,
        hud_bg: [27, 27, 32],
        hud_border: [54, 54, 61],
        hud_text: [250, 250, 250],
        hud_secondary: [170, 170, 181],
    },
    reactive(
        "Speaker Liquid",
        [[3, 4, 6], [13, 184, 242], [217, 46, 166], [221, 245, 255]],
    ),
    reactive(
        "Smoke Ring",
        [[10, 6, 8], [82, 44, 56], [166, 122, 100], [198, 187, 182]],
    ),
    // The preview's seven looks, in its order, with its exact stops.
    reactive(
        "Chromatic ASCII · Velvet Horizon",
        [[10, 8, 17], [93, 56, 130], [212, 105, 125], [224, 172, 110]],
    ),
    reactive(
        "Prismatic Silk",
        [[3, 3, 4], [58, 38, 66], [235, 194, 128], [168, 214, 248]],
    ),
    reactive(
        "Caesar Burgundy Silk",
        [[4, 2, 3], [109, 0, 26], [173, 18, 51], [214, 201, 207]],
    ),
    reactive(
        "Painted Sky · Starlight Clouds",
        [[20, 13, 18], [4, 72, 92], [157, 100, 97], [237, 205, 166]],
    ),
    reactive(
        "Album Art · Liquid Prism",
        [[12, 10, 18], [76, 42, 96], [184, 50, 106], [242, 161, 84]],
    ),
    reactive(
        "Drifting Lantern Mist",
        [[10, 13, 25], [28, 41, 71], [82, 56, 79], [224, 148, 82]],
    ),
    reactive(
        "Nordic Aurora Veil",
        [[6, 10, 18], [23, 87, 107], [71, 179, 148], [133, 102, 184]],
    ),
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

    /// Each named look maps to its four gradient stops: the theme is the
    /// whole background gradient, not just its darkest stop.
    #[test]
    fn every_theme_maps_to_its_four_stops() {
        let expected: [[[u8; 3]; 4]; 3] = [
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
            [[5, 9, 26], [72, 75, 255], [24, 235, 214], [255, 78, 124]],
        ];
        for (t, want) in THEMES.iter().zip(expected) {
            assert_eq!(t.gradient, want, "{}", t.name);
        }
    }

    /// The compact island takes the named look exactly: gradient body, ink and
    /// accent. Reduced motion flattens the body to its base.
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
                Color::rgb8(t.base()[0], t.base()[1], t.base()[2])
            );
            let reduced = t.island_theme(true);
            assert_eq!(reduced.backdrop, None, "reduced motion is flat");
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
    fn every_theme_is_present_and_cycles_in_order() {
        assert_eq!(THEMES.len(), 12);
        assert_eq!(
            THEMES.map(|t| t.name),
            [
                "Blurry · Riso Halftone",
                "ASCII · Night",
                "Tide · Liquid Beats",
                "Speaker Liquid",
                "Smoke Ring",
                "Chromatic ASCII · Velvet Horizon",
                "Prismatic Silk",
                "Caesar Burgundy Silk",
                "Painted Sky · Starlight Clouds",
                "Album Art · Liquid Prism",
                "Drifting Lantern Mist",
                "Nordic Aurora Veil"
            ]
        );
        assert_eq!(theme(0).gradient[0], [0x3a, 0x5b, 0xff]);
        assert_eq!(theme(1).gradient[0], [0x08, 0x09, 0x0c]);
        assert_eq!(theme(1).text, [0xd9, 0xfb, 0xff]);
        let mut i = 0;
        for _ in 0..THEMES.len() {
            i = next(i);
        }
        assert_eq!(i, 0, "a full cycle comes back around");
        assert_eq!(next(ASCII_NIGHT), TIDE);
        assert_eq!(next(TIDE), SPEAKER);
        assert_eq!(next(SMOKE), ASCII_HORIZON);
        assert_eq!(next(PAINTED_SKY), ALBUM_ART);
        assert_eq!(next(ALBUM_ART), LANTERN_MIST);
        assert_eq!(next(NORDIC_AURORA), 0);
    }

    /// The two retired looks are gone from the table and the cycle: the `T`
    /// key can never land on them, and every index it can reach is live.
    #[test]
    fn cycling_never_lands_on_a_removed_theme() {
        const REMOVED: [&str; 2] = ["Mist · Lilac Orbs", "Tokyo Neon"];
        for removed in REMOVED {
            assert!(
                THEMES.iter().all(|t| t.name != removed),
                "{removed} is back"
            );
        }
        let mut i = 0;
        for _ in 0..THEMES.len() {
            i = next(i);
            assert!(i < THEMES.len(), "cycle left the table at {i}");
            assert!(
                !REMOVED.contains(&THEMES[i].name),
                "landed on {}",
                THEMES[i].name
            );
        }
        assert_eq!(i, 0);
        // A stale settings index wraps instead of panicking.
        assert_eq!(
            theme(usize::MAX).name,
            THEMES[usize::MAX % THEMES.len()].name
        );
    }

    /// The preview themes keep its exact stop arrays, in its order.
    #[test]
    fn the_preview_themes_keep_their_exact_stops() {
        let expected: [[[u8; 3]; 4]; 7] = [
            [[10, 8, 17], [93, 56, 130], [212, 105, 125], [224, 172, 110]],
            [[3, 3, 4], [58, 38, 66], [235, 194, 128], [168, 214, 248]],
            [[4, 2, 3], [109, 0, 26], [173, 18, 51], [214, 201, 207]],
            [[20, 13, 18], [4, 72, 92], [157, 100, 97], [237, 205, 166]],
            [[12, 10, 18], [76, 42, 96], [184, 50, 106], [242, 161, 84]],
            [[10, 13, 25], [28, 41, 71], [82, 56, 79], [224, 148, 82]],
            [[6, 10, 18], [23, 87, 107], [71, 179, 148], [133, 102, 184]],
        ];
        for (offset, want) in expected.into_iter().enumerate() {
            let index = ASCII_HORIZON + offset;
            assert_eq!(THEMES[index].gradient, want, "theme {index}");
            assert_eq!(THEMES[index].accent, want[2], "theme {index} accent");
        }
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
        assert!(text[RISO] > 7.0, "Riso text fails: {}", text[RISO]);
        assert!(
            text[ASCII_NIGHT] > 7.0,
            "Night text fails: {}",
            text[ASCII_NIGHT]
        );
        assert!(text[TIDE] > 7.0, "Tide text fails: {}", text[TIDE]);
        // The HUD is the same chrome in every look and always legible.
        for t in THEMES {
            assert!(ratio(t.hud_text, t.hud_bg) > 12.0);
        }
    }
}

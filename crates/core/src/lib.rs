//! `island-core` — everything that can be decided without a window, a GPU or a
//! network: geometry, springs, theme tokens, layout and lyric timing.
//!
//! The split matters for a 25 MB budget: this crate is pure functions over
//! plain data, so it is unit-testable headless and it never allocates per frame.
//! Layout runs on state change; the renderer only re-evaluates animation
//! transforms between state changes.

pub mod anim;
pub mod geometry;
pub mod layout;
pub mod lrc;
pub mod lyricsfile;
pub mod motion;
pub mod playback;
pub mod theme;

pub use geometry::{lerp, smoothstep, Color, Radii, Rect};
pub use lyricsfile::LyricsFile;
pub use playback::Artwork;
pub use theme::Theme;

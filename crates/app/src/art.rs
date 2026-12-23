//! Cover art: SMTC thumbnail → decoded pixels.
//!
//! Windows already has the artwork — SMTC exposes a thumbnail for the current
//! session — so nothing is downloaded and there is no second API to
//! authenticate against. `Windows.Graphics.Imaging` decodes it, which avoids
//! hand-rolling a WIC pipeline; the cost is one blocking round trip per track,
//! done on the poll tick rather than per frame.

use island_core::Artwork;
use windows::core::Interface;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, SoftwareBitmap,
};
use windows::Storage::Streams::{Buffer, IRandomAccessStreamReference};
use windows::Win32::System::WinRT::IBufferByteAccess;

/// Covers are shown at ~112 logical px; 320 keeps them crisp at any DPI without
/// carrying a 1000 px JPEG around.
const MAX_EDGE: u32 = 320;

/// Stable fingerprint of decoded cover pixels.
///
/// A track's metadata can change before its thumbnail is ready: the same
/// title and artist first carry a placeholder (or the browser's icon) and
/// later the real cover. Comparing hashes is how that replacement is noticed
/// without keeping a second copy of the pixels.
pub fn hash(art: &Artwork) -> u64 {
    // FNV-1a: tiny, order-sensitive, and good enough for "did the bytes move".
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for word in [art.width, art.height]
        .into_iter()
        .chain(art.pixels.iter().copied())
    {
        for byte in word.to_le_bytes() {
            h ^= byte as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

/// Fetch and decode a thumbnail reference.
///
/// Taking the reference rather than the media properties lets the caller hold
/// it from the metadata read and run the decode later, off the critical path
/// that starts a lyric lookup.
pub fn fetch(thumb: &IRandomAccessStreamReference) -> Option<Artwork> {
    // `Thumbnail` is absent for plenty of browser sessions; that is normal, not
    // an error worth reporting - the caller has already checked for a reference.
    let stream = thumb.OpenReadAsync().ok()?.join().ok()?;
    let decoder = BitmapDecoder::CreateAsync(&stream).ok()?.join().ok()?;

    let mut bitmap = decoder.GetSoftwareBitmapAsync().ok()?.join().ok()?;
    if bitmap.BitmapPixelFormat().ok()? != BitmapPixelFormat::Bgra8 {
        bitmap = SoftwareBitmap::Convert(&bitmap, BitmapPixelFormat::Bgra8).ok()?;
    }

    let (w, h) = (
        bitmap.PixelWidth().ok()? as u32,
        bitmap.PixelHeight().ok()? as u32,
    );
    if w == 0 || h == 0 {
        return None;
    }
    let alpha_mode = bitmap.BitmapAlphaMode().ok()?;
    let mut pixels = read_pixels(&bitmap, w, h)?;
    // The compositor blends premultiplied pixels directly, so normalise here
    // rather than in the inner drawing loop.
    match alpha_mode {
        BitmapAlphaMode::Premultiplied => {}
        BitmapAlphaMode::Straight => pixels.iter_mut().for_each(|p| *p = premultiply(*p)),
        // JPEGs report Ignore with an undefined alpha byte: forcing it opaque
        // is the difference between a cover and an invisible cover.
        _ => pixels.iter_mut().for_each(|p| *p |= 0xFF00_0000),
    }
    Some(downscale(Artwork {
        width: w,
        height: h,
        pixels,
    }))
}

/// Copy the bitmap's bytes out through `IBufferByteAccess`.
fn read_pixels(bitmap: &SoftwareBitmap, w: u32, h: u32) -> Option<Vec<u32>> {
    let len = w.checked_mul(h)?.checked_mul(4)?;
    let buffer = Buffer::Create(len).ok()?;
    bitmap.CopyToBuffer(&buffer).ok()?;

    let access: IBufferByteAccess = buffer.cast().ok()?;
    // SAFETY: `Buffer` owns a `len`-byte allocation that `CopyToBuffer` just
    // filled, and it outlives this borrow.
    let ptr = unsafe { access.Buffer().ok()? };
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };

    // Source bytes are B, G, R, A; reading them little-endian yields exactly
    // the 0xAARRGGBB words the canvas uses.
    Some(
        bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
    )
}

/// Alpha-multiply a straight-alpha `0xAARRGGBB` word.
fn premultiply(p: u32) -> u32 {
    let a = (p >> 24) & 0xFF;
    match a {
        0xFF => p,
        0x00 => 0,
        _ => {
            let c = |v: u32| ((((v & 0xFF) * a) + 127) / 255) & 0xFF;
            (a << 24) | (c(p >> 16) << 16) | (c(p >> 8) << 8) | c(p)
        }
    }
}

/// Box-filter down to `MAX_EDGE`. Cheap, and it is what makes the bilinear
/// sample in the renderer look clean rather than noisy.
fn downscale(src: Artwork) -> Artwork {
    let (sw, sh) = (src.width, src.height);
    let longest = sw.max(sh);
    if longest <= MAX_EDGE {
        return src;
    }
    let scale = MAX_EDGE as f32 / longest as f32;
    let dw = ((sw as f32 * scale) as u32).max(1);
    let dh = ((sh as f32 * scale) as u32).max(1);

    let mut pixels = Vec::with_capacity((dw * dh) as usize);
    for dy in 0..dh {
        let y0 = dy * sh / dh;
        let y1 = (((dy + 1) * sh / dh).max(y0 + 1)).min(sh);
        for dx in 0..dw {
            let x0 = dx * sw / dw;
            let x1 = (((dx + 1) * sw / dw).max(x0 + 1)).min(sw);
            let mut acc = [0u32; 4];
            let mut n = 0u32;
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = src.pixels[(y * sw + x) as usize];
                    for (i, a) in acc.iter_mut().enumerate() {
                        *a += (p >> (i * 8)) & 0xFF;
                    }
                    n += 1;
                }
            }
            let n = n.max(1);
            let mut out = 0u32;
            for (i, a) in acc.iter().enumerate() {
                out |= ((a / n) & 0xFF) << (i * 8);
            }
            pixels.push(out);
        }
    }
    Artwork {
        width: dw,
        height: dh,
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, px: u32) -> Artwork {
        Artwork {
            width: w,
            height: h,
            pixels: vec![px; (w * h) as usize],
        }
    }

    #[test]
    fn downscale_preserves_colour_and_aspect() {
        let big = solid(640, 320, 0xFF00_8040);
        let small = downscale(big);
        assert_eq!(small.width, MAX_EDGE);
        assert_eq!(small.height, MAX_EDGE / 2);
        assert!(small.pixels.iter().all(|p| *p == 0xFF00_8040));
    }

    #[test]
    fn small_covers_are_left_alone() {
        let art = solid(100, 100, 0xFF11_2233);
        let same = downscale(art.clone());
        assert_eq!(same.width, 100);
        assert_eq!(same.pixels, art.pixels);
    }

    #[test]
    fn bilinear_sampling_interpolates_and_clamps() {
        // 2×2 so the bilinear path is taken rather than the nearest fallback:
        // black on the left, white on the right, identical rows.
        let art = Artwork {
            width: 2,
            height: 2,
            pixels: vec![0xFF00_0000, 0xFFFF_FFFF, 0xFF00_0000, 0xFFFF_FFFF],
        };
        assert_eq!(
            art.sample_bilinear(0.0, 0.5) >> 24,
            0xFF,
            "left stays opaque"
        );
        let mid = art.sample_bilinear(0.5, 0.5);
        let r = (mid >> 16) & 0xFF;
        assert!(
            (100..=155).contains(&r),
            "midpoint should be grey-ish, got {r}"
        );
        // Out-of-range coordinates clamp instead of wrapping.
        assert_eq!(art.sample_bilinear(-5.0, 9.0) >> 16 & 0xFF, 0x00);
        assert_eq!(art.sample_bilinear(5.0, -9.0) >> 16 & 0xFF, 0xFF);
    }

    /// The fingerprint notices a replaced thumbnail, and is stable for the
    /// same pixels: that is what lets a placeholder be swapped for the cover.
    #[test]
    fn the_hash_changes_only_when_the_pixels_do() {
        let a = solid(8, 8, 0xFFFF_0000);
        let b = solid(8, 8, 0xFF00_00FF);
        assert_eq!(hash(&a), hash(&a.clone()));
        assert_ne!(hash(&a), hash(&b));
        let mut moved = a.clone();
        moved.pixels[3] = 0xFF00_FF00;
        assert_ne!(hash(&a), hash(&moved));
    }

    #[test]
    fn empty_artwork_samples_transparent() {
        let empty = Artwork {
            width: 0,
            height: 0,
            pixels: Vec::new(),
        };
        assert_eq!(empty.sample(0.5, 0.5), 0);
        assert_eq!(empty.sample_bilinear(0.5, 0.5), 0);
    }
}

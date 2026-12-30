//! Bounds-checked reading of the few JPEG markers we care about, and EXIF
//! orientation.

use super::{DecodeError, Image, zeroed};
use crate::par;

/// Marker segments before the first scan, as (marker, payload).
fn segments(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut pos = 2;
    std::iter::from_fn(move || {
        // Fill bytes may precede a marker.
        while data.get(pos..pos + 2)? == [0xff, 0xff] {
            pos += 1;
        }
        let head = data.get(pos..pos + 4)?;
        let len = usize::from(u16::from_be_bytes([head[2], head[3]]));
        // 0xDA starts the entropy-coded data, 0xD9 ends the image.
        if head[0] != 0xff || matches!(head[1], 0xd9 | 0xda) || len < 2 {
            return None;
        }
        let payload = data.get(pos + 4..pos + 2 + len)?;
        pos += 2 + len;
        Some((head[1], payload))
    })
}

pub(super) fn has_adobe_marker(data: &[u8]) -> bool {
    segments(data).any(|(marker, p)| marker == 0xee && p.starts_with(b"Adobe"))
}

/// The EXIF orientation, 1 (upright) if absent or invalid.
pub(super) fn orientation(data: &[u8]) -> u8 {
    segments(data)
        .filter(|&(marker, _)| marker == 0xe1)
        .find_map(|(_, p)| p.strip_prefix(b"Exif\0\0"))
        .and_then(tiff_orientation)
        .filter(|o| (1..=8).contains(o))
        .map_or(1, |o| o as u8)
}

fn tiff_orientation(tiff: &[u8]) -> Option<u16> {
    let big = match tiff.get(..2)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let u16_at = |at: usize| {
        let b = tiff.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if big {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        })
    };
    let u32_at = |at: usize| {
        let b = tiff.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if big {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        })
    };
    if u16_at(2)? != 42 {
        return None;
    }
    let ifd = usize::try_from(u32_at(4)?).ok()?;
    let entries = u16_at(ifd)?;
    for i in 0..usize::from(entries) {
        let at = ifd.checked_add(2 + i * 12)?;
        if u16_at(at)? == 0x0112 {
            // Type 3 is SHORT, stored left-aligned in the value field.
            return (u16_at(at + 2)? == 3).then(|| u16_at(at + 8))?;
        }
    }
    None
}

/// Rotates and mirrors the stored image so that it is upright. `parallel`
/// allows the render threads to be used for large images.
pub(super) fn orient(image: Image, orientation: u8, parallel: bool) -> Result<Image, DecodeError> {
    if !(2..=8).contains(&orientation) {
        return Ok(image);
    }
    let (w, h) = (image.width as isize, image.height as isize);
    // Source index of output (x, y) is base + x * dx + y * dy.
    let (base, dx, dy) = match orientation {
        2 => (w - 1, -1, w),
        3 => (w * h - 1, -1, -w),
        4 => (w * (h - 1), 1, -w),
        5 => (0, w, 1),
        6 => (w * (h - 1), -w, 1),
        7 => (w * h - 1, -w, -1),
        _ => (w - 1, w, -1),
    };
    let (width, height) = if orientation >= 5 {
        (image.height, image.width)
    } else {
        (image.width, image.height)
    };
    let src = &image.pixels;
    let mut pixels = zeroed(src.len())?;
    let out_w = width as usize;
    let parallel = parallel && src.len() > 1 << 18;
    par::for_rows(&mut pixels, out_w, parallel, |rows, band| {
        // In tiles, because a rotation walks the source column by column.
        const TILE: usize = 32;
        for y0 in (0..rows.len()).step_by(TILE) {
            for x0 in (0..out_w).step_by(TILE) {
                for y in y0..(y0 + TILE).min(rows.len()) {
                    let row = base + (rows.start + y) as isize * dy;
                    for x in x0..(x0 + TILE).min(out_w) {
                        band[y * out_w + x] = src[(row + x as isize * dx) as usize];
                    }
                }
            }
        }
    });
    Ok(Image {
        width,
        height,
        pixels,
        opaque: image.opaque,
    })
}

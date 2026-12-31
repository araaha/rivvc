//! Drawing the gallery's cells into an XRGB8888 buffer.

use std::sync::Arc;

use super::Rect;
use crate::bar::Color;
use crate::decode::Image;
use crate::text::Canvas;
use crate::{par, render};

/// Sizes in logical pixels.
pub const PADDING: u32 = 4;
pub const BORDER: u32 = 2;
/// Side of the square that marks a cell, and of its outline.
const BADGE: u32 = 14;
/// Below this many pixels a frame is not worth splitting up.
const PARALLEL: usize = 1 << 18;

/// The sizes `thumb-larger` and `thumb-smaller` step through.
pub const SIZES: [u32; 5] = [32, 64, 96, 128, 160];

/// The next of `SIZES` from `size`, which need not be one of them.
pub fn step_size(size: u32, larger: bool) -> u32 {
    let next = if larger {
        SIZES.into_iter().find(|&s| s > size)
    } else {
        SIZES.into_iter().rev().find(|&s| s < size)
    };
    next.unwrap_or(size)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub background: Color,
    /// Behind the image of the cell with the cursor, and around it.
    pub selected: Color,
    pub border: Color,
    pub mark: Color,
    pub placeholder: Color,
    /// The placeholder of a file that cannot be decoded.
    pub failed: Color,
}

#[derive(Debug, Clone)]
pub enum Thumb {
    Loading,
    Failed,
    /// Only made when asked for.
    OnDemand,
    /// Already of the size it is shown at.
    Image(Arc<Image>),
}

impl PartialEq for Thumb {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Loading, Self::Loading)
            | (Self::Failed, Self::Failed)
            | (Self::OnDemand, Self::OnDemand) => true,
            (Self::Image(a), Self::Image(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub rect: Rect,
    pub thumb: Thumb,
    pub selected: bool,
    pub marked: bool,
}

/// Side of the square an image is fitted into, in a cell of side `cell`.
pub fn image_side(cell: u32, scale: f64) -> u32 {
    cell.saturating_sub(2 * px(BORDER, scale)).max(1)
}

/// The size to show a `width` x `height` thumbnail at. Never enlarged.
pub fn shown_size((width, height): (u32, u32), side: u32) -> (u32, u32) {
    if width.max(height) <= side {
        return (width, height);
    }
    let fit = render::fit_rect(width, height, side, side);
    (fit.width.max(1), fit.height.max(1))
}

/// Shrinks each thumbnail to the size given with it, in parallel.
pub fn shrink_all(jobs: &[(Arc<Image>, (u32, u32))]) -> Vec<Arc<Image>> {
    let mut out: Vec<Option<Arc<Image>>> = vec![None; jobs.len()];
    par::for_rows(&mut out, 1, jobs.len() > 1, |range, band| {
        for (slot, (image, (width, height))) in band.iter_mut().zip(&jobs[range]) {
            *slot = Some(if (image.width, image.height) == (*width, *height) {
                image.clone()
            } else {
                Arc::new(render::downscale(image, *width, *height))
            });
        }
    });
    out.into_iter().flatten().collect()
}

/// Draws the whole grid area, `width` pixels wide, over what was there.
pub fn paint(buf: &mut [u32], width: u32, tiles: &[Tile], style: &Style, scale: f64) {
    let stride = width as usize;
    let parallel = buf.len() >= PARALLEL;
    par::for_rows(buf, stride, parallel, |rows, band| {
        band.fill(style.background | 0xff00_0000);
        let (first, end) = (rows.start as i64, rows.end as i64);
        for tile in tiles {
            if tile.rect.y < end && tile.rect.y + i64::from(tile.rect.h) > first {
                draw(band, width, first, tile, style, scale);
            }
        }
    });
}

/// Draws one cell over what was there.
pub fn paint_tile(buf: &mut [u32], width: u32, tile: &Tile, style: &Style, scale: f64) {
    draw(buf, width, 0, tile, style, scale);
}

fn px(logical: u32, scale: f64) -> u32 {
    (f64::from(logical) * scale).round().clamp(0.0, 4096.0) as u32
}

/// `band` holds the rows of the area from `first` on.
fn draw(band: &mut [u32], width: u32, first: i64, tile: &Tile, style: &Style, scale: f64) {
    let rows = u32::try_from(band.len() / (width as usize).max(1)).unwrap_or(u32::MAX);
    let (x, y) = (tile.rect.x, tile.rect.y - first);
    let (w, h) = (i64::from(tile.rect.w), i64::from(tile.rect.h));
    let border = i64::from(px(BORDER, scale));
    let background = style.background | 0xff00_0000;
    let mut canvas = Canvas::new(band, width, rows, width);
    canvas.fill(x, y, w, h, background);
    if tile.selected {
        canvas.fill(x, y, w, h, style.selected);
    }
    let edge = match (tile.selected, tile.marked) {
        (true, _) => Some(style.border),
        (false, true) => Some(style.mark),
        (false, false) => None,
    };
    if let Some(color) = edge {
        canvas.fill(x, y, w, border, color);
        canvas.fill(x, y + h - border, w, border, color);
        canvas.fill(x, y + border, border, h - 2 * border, color);
        canvas.fill(x + w - border, y + border, border, h - 2 * border, color);
    }
    let side = w - 2 * border;
    match &tile.thumb {
        Thumb::Image(image) => {
            let left = x + (w - i64::from(image.width)) / 2;
            let top = y + (h - i64::from(image.height)) / 2;
            blit(band, width, rows, (left, top), image);
            canvas = Canvas::new(band, width, rows, width);
        }
        Thumb::Loading => {
            let inner = side / 2;
            let offset = (w - inner) / 2;
            canvas.fill(x + offset, y + offset, inner, inner, style.placeholder);
        }
        Thumb::OnDemand | Thumb::Failed => {
            // A square, with a cross through it for a failure.
            let failed = tile.thumb == Thumb::Failed;
            let color = if failed {
                style.failed
            } else {
                style.placeholder
            };
            let inner = side / 2;
            let offset = (w - inner) / 2;
            let (left, top) = (x + offset, y + offset);
            let line = border.max(1);
            canvas.fill(left, top, inner, line, color);
            canvas.fill(left, top + inner - line, inner, line, color);
            canvas.fill(left, top, line, inner, color);
            canvas.fill(left + inner - line, top, line, inner, color);
            for i in 0..if failed { inner } else { 0 } {
                let row = top + i.min(inner - line);
                canvas.fill(left + i.min(inner - line), row, line, 1, color);
                canvas.fill(left + (inner - line - i).max(0), row, line, 1, color);
            }
        }
    }
    if tile.marked {
        let badge = i64::from(px(BADGE, scale)).min(side);
        let (left, top) = (x + w - border - badge, y + border);
        canvas.fill(left, top, badge, badge, background);
        let inner = badge - 2 * border;
        canvas.fill(left + border, top + border, inner, inner, style.mark);
    }
}

/// Composites `image`, which is premultiplied, with its corner at `at`.
fn blit(band: &mut [u32], width: u32, rows: u32, at: (i64, i64), image: &Image) {
    let (x, y) = at;
    let (iw, ih) = (i64::from(image.width), i64::from(image.height));
    let (left, right) = (x.max(0), (x + iw).min(width.into()));
    let (top, bottom) = (y.max(0), (y + ih).min(rows.into()));
    if left >= right || top >= bottom {
        return;
    }
    let n = (right - left) as usize;
    for row in top..bottom {
        let from = ((row - y) * iw + (left - x)) as usize;
        let to = row as usize * width as usize + left as usize;
        let (Some(src), Some(dst)) = (image.pixels.get(from..from + n), band.get_mut(to..to + n))
        else {
            return;
        };
        if image.opaque {
            dst.copy_from_slice(src);
        } else {
            for (d, &s) in dst.iter_mut().zip(src) {
                *d = over(s, *d);
            }
        }
    }
}

/// Premultiplied `src` over opaque `dst`.
fn over(src: u32, dst: u32) -> u32 {
    let rest = 255 - (src >> 24);
    let channel = |shift: u32| {
        let t = ((dst >> shift) & 0xff) * rest + 128;
        let c = ((src >> shift) & 0xff) + ((t + (t >> 8)) >> 8);
        c.min(255) << shift
    };
    0xff00_0000 | channel(16) | channel(8) | channel(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLE: Style = Style {
        background: 0xff00_0001,
        selected: 0xff00_0002,
        border: 0xff00_0003,
        mark: 0xff00_0004,
        placeholder: 0xff00_0005,
        failed: 0xff00_0006,
    };

    fn image(width: u32, height: u32, pixel: u32) -> Arc<Image> {
        Arc::new(Image {
            width,
            height,
            pixels: vec![pixel; (width * height) as usize],
            opaque: pixel >> 24 == 255,
        })
    }

    fn tile(x: i64, y: i64, thumb: Thumb) -> Tile {
        Tile {
            rect: Rect { x, y, w: 20, h: 20 },
            thumb,
            selected: false,
            marked: false,
        }
    }

    #[test]
    fn steps_through_the_sizes() {
        assert_eq!(step_size(128, true), 160);
        assert_eq!(step_size(160, true), 160);
        assert_eq!(step_size(100, false), 96);
        assert_eq!(step_size(100, true), 128);
        assert_eq!(step_size(32, false), 32);
        assert_eq!(step_size(512, true), 512);
        assert_eq!(step_size(512, false), 160);
    }

    #[test]
    fn fits_without_enlarging() {
        assert_eq!(shown_size((320, 160), 64), (64, 32));
        assert_eq!(shown_size((10, 20), 64), (10, 20));
        assert_eq!(shown_size((320, 1), 64), (64, 1));
        let shrunk = shrink_all(&[
            (image(8, 8, 0xff11_2233), (4, 4)),
            (image(2, 2, 0xff11_2233), (2, 2)),
        ]);
        assert_eq!((shrunk[0].width, shrunk[1].width), (4, 2));
    }

    #[test]
    fn draws_cells_clipped_to_the_area() {
        let mut selected = tile(0, -5, Thumb::Image(image(4, 4, 0xff11_2233)));
        selected.selected = true;
        let mut marked = tile(30, 10, Thumb::Failed);
        marked.marked = true;
        let mut buf = vec![0; 60 * 40];
        let tiles = [selected, marked, tile(-10, 35, Thumb::Loading)];
        paint(&mut buf, 60, &tiles, &STYLE, 1.0);
        let at = |x: usize, y: usize| buf[y * 60 + x];
        assert_eq!(at(25, 20), STYLE.background);
        assert_eq!(at(0, 0), STYLE.border);
        assert_eq!(at(3, 1), STYLE.selected);
        assert_eq!(at(9, 5), 0xff11_2233);
        assert_eq!(at(30, 29), STYLE.mark);
        // The badge.
        assert_eq!(at(45, 16), STYLE.mark);

        let mut failed = vec![0; 20 * 20];
        paint(&mut failed, 20, &[tile(0, 0, Thumb::Failed)], &STYLE, 1.0);
        assert_eq!(failed[10 * 20 + 10], STYLE.failed, "the cross");
        paint(&mut failed, 20, &[tile(0, 0, Thumb::OnDemand)], &STYLE, 1.0);
        assert_eq!(failed[10 * 20 + 10], STYLE.background, "only an outline");
        assert!(failed.contains(&STYLE.placeholder));

        // Repainting one cell gives the same as painting all.
        let before = buf.clone();
        paint_tile(&mut buf, 60, &tiles[1], &STYLE, 1.0);
        assert_eq!(buf, before);
    }

    #[test]
    fn translucent_thumbnails_show_the_cell() {
        let mut buf = vec![0; 20 * 20];
        let clear = tile(0, 0, Thumb::Image(image(4, 4, 0)));
        paint(&mut buf, 20, &[clear], &STYLE, 1.0);
        assert_eq!(buf[10 * 20 + 10], STYLE.background);
    }
}

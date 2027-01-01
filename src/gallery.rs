//! Fixed-cell gallery geometry.
//!
//! Everything is in buffer pixels. "Content" coordinates start at the top of
//! the first row's padding and do not move with scrolling.

pub mod paint;

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
}

/// A grid of square cells, centred in the window as far as the viewport allows;
/// one that does not fit its height starts at the top and scrolls. Cheap to
/// make; make a new one when an input changes.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    /// Where a cell has to be to count as shown.
    viewport: Rect,
    /// Top and height of what can be drawn to, the viewport included.
    window: (i64, u32),
    cell: u32,
    padding: u32,
    columns: usize,
    count: usize,
    scroll: u64,
}

impl Layout {
    /// `cell` and `padding` are logical sizes. `scroll` is clamped.
    pub fn new(
        viewport: Rect,
        cell: u32,
        padding: u32,
        scale: f64,
        count: usize,
        scroll: u64,
    ) -> Self {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        // The conversion saturates.
        let px = |v: f64| (v * scale).round() as u32;
        let cell = px(cell.into()).max(1);
        let padding = px(padding.into());
        let pitch = u64::from(cell) + u64::from(padding);
        let columns = u64::from(viewport.w.saturating_sub(padding)) / pitch;
        let mut layout = Self {
            viewport,
            window: (viewport.y, viewport.h),
            cell,
            padding,
            columns: columns.max(1) as usize,
            count,
            scroll: 0,
        };
        layout.scroll = layout.clamp_scroll(scroll);
        layout
    }

    /// Has the cells reach beyond the viewport, over a window from `top` on
    /// that is `height` high.
    pub fn within(mut self, top: i64, height: u32) -> Self {
        self.window = (top, height);
        self
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn scroll(&self) -> u64 {
        self.scroll
    }

    pub fn content_height(&self) -> u64 {
        if self.count == 0 {
            return 0;
        }
        self.row_top(self.rows()).max(0) as u64
    }

    pub fn max_scroll(&self) -> u64 {
        self.content_height().saturating_sub(self.viewport.h.into())
    }

    pub fn clamp_scroll(&self, scroll: u64) -> u64 {
        scroll.min(self.max_scroll())
    }

    /// The cell of entry `index`, which may lie outside the viewport.
    pub fn cell_rect(&self, index: usize) -> Rect {
        Rect {
            x: self.cell_left(index % self.columns),
            y: self.screen_y(self.row_top(index / self.columns)),
            w: self.cell,
            h: self.cell,
        }
    }

    /// The entries with a cell at least partly in the window.
    pub fn visible(&self) -> Range<usize> {
        if self.window.1 == 0 {
            return 0..0;
        }
        let (pitch, pad) = (self.pitch(), i64::from(self.padding));
        let top = self.scroll as i64 + (self.window.0 - self.viewport.y);
        let bottom = top.saturating_add(self.window.1.into());
        // First row ending below the top, first row starting below the bottom.
        let first = (top - pad - i64::from(self.cell)).div_euclid(pitch) + 1;
        let end = (bottom - pad).saturating_add(pitch - 1).div_euclid(pitch);
        let index = |row: i64| (row.max(0) as usize).saturating_mul(self.columns);
        let end = index(end).min(self.count);
        index(first).min(end)..end
    }

    /// The scroll offset nearest to the current one that shows entry `index`.
    pub fn scroll_to_show(&self, index: usize) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let row = index.min(self.count - 1) / self.columns;
        let pad = i64::from(self.padding);
        let top = self.row_top(row);
        let align_top = top.saturating_sub(pad);
        let align_bottom = top
            .saturating_add(i64::from(self.cell) + pad)
            .saturating_sub(self.viewport.h.into());
        // Their order flips if the viewport is shorter than a padded cell.
        let low = align_top.min(align_bottom);
        let high = align_top.max(align_bottom);
        let scroll = (self.scroll as i64).clamp(low, high);
        self.clamp_scroll(scroll.max(0) as u64)
    }

    /// Fully visible rows when scrolled to a row, at least 1.
    pub fn page_rows(&self) -> usize {
        let rows = i64::from(self.viewport.h.saturating_sub(self.padding)) / self.pitch();
        rows.max(1) as usize
    }

    /// The entry `rows` rows below (negative: above), in the same column if
    /// that row is long enough.
    pub fn move_rows(&self, index: usize, rows: isize) -> usize {
        if self.count == 0 {
            return 0;
        }
        let index = index.min(self.count - 1);
        let row = (index / self.columns)
            .saturating_add_signed(rows)
            .min(self.rows() - 1);
        (row * self.columns + index % self.columns).min(self.count - 1)
    }

    pub fn move_pages(&self, index: usize, pages: isize) -> usize {
        let rows = self.page_rows().try_into().unwrap_or(isize::MAX);
        self.move_rows(index, pages.saturating_mul(rows))
    }

    pub fn move_half_pages(&self, index: usize, halves: isize) -> usize {
        let rows = (self.page_rows() / 2).max(1);
        let rows = rows.try_into().unwrap_or(isize::MAX);
        self.move_rows(index, halves.saturating_mul(rows))
    }

    /// The leftmost entry of the row of `index`.
    pub fn row_start(&self, index: usize) -> usize {
        let index = index.min(self.count.saturating_sub(1));
        index - index % self.columns
    }

    /// The rightmost entry of the row of `index`.
    pub fn row_end(&self, index: usize) -> usize {
        self.row_start(index)
            .saturating_add(self.columns - 1)
            .min(self.count.saturating_sub(1))
    }

    fn pitch(&self) -> i64 {
        i64::from(self.cell) + i64::from(self.padding)
    }

    fn rows(&self) -> usize {
        self.count.div_ceil(self.columns)
    }

    /// Content y of the cells of `row`, capped so that sums cannot overflow.
    fn row_top(&self, row: usize) -> i64 {
        i64::try_from(row)
            .unwrap_or(i64::MAX)
            .saturating_mul(self.pitch())
            .saturating_add(self.padding.into())
            .min(i64::MAX / 4)
    }

    fn cell_left(&self, column: usize) -> i64 {
        let pad = i64::from(self.padding);
        // A single row may not fill all columns.
        let columns = self.columns.min(self.count.max(1));
        let width = (columns as i64) * self.pitch() - pad;
        let left = self.viewport.x + (i64::from(self.viewport.w) - width).div_euclid(2);
        left + column as i64 * self.pitch()
    }

    fn screen_y(&self, content: i64) -> i64 {
        let height = self.content_height() as i64;
        let free = (i64::from(self.viewport.h) - height).max(0);
        let centred = self.window.0 + (i64::from(self.window.1) - height).div_euclid(2);
        let top = centred.clamp(self.viewport.y, self.viewport.y + free);
        top.saturating_add(content - self.scroll as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEW: Rect = Rect {
        x: 0,
        y: 20,
        w: 350,
        h: 230,
    };

    /// Cells of 100 with padding 10: 3 columns from x = 15, pitch 110.
    fn grid(count: usize, scroll: u64) -> Layout {
        Layout::new(VIEW, 100, 10, 1.0, count, scroll)
    }

    #[test]
    fn cells_and_scrolling() {
        let g = grid(10, 0);
        assert_eq!(g.columns(), 3);
        assert_eq!(
            g.cell_rect(4),
            Rect {
                x: 125,
                y: 140,
                w: 100,
                h: 100
            }
        );
        assert_eq!(g.content_height(), 450);
        assert_eq!(g.max_scroll(), 220);
        assert_eq!(grid(10, 9999).scroll(), 220);
        assert_eq!(g.visible(), 0..6);
        assert_eq!(grid(10, 1).visible(), 0..9);
        assert_eq!(grid(10, 110).visible(), 3..9);
        assert_eq!(grid(10, 111).visible(), 3..10);
        assert_eq!(grid(10, 220).cell_rect(9).y, 140);
        assert_eq!(g.page_rows(), 2);
    }

    #[test]
    fn small_grids_are_centred() {
        // One full row: 120 high with its padding, in 230.
        let at = |g: Layout, i| (g.cell_rect(i).x, g.cell_rect(i).y);
        assert_eq!(at(grid(3, 0), 0), (15, 20 + 55 + 10));
        assert_eq!(at(grid(1, 0), 0), (125, 85));
        assert_eq!(
            (at(grid(2, 0), 0), at(grid(2, 0), 1)),
            ((70, 85), (180, 85))
        );
        // Exactly as high as the viewport, and with a short last row.
        assert_eq!(at(grid(4, 0), 3), (15, 20 + 120));
        assert_eq!(grid(2, 0).visible(), 0..2);
    }

    #[test]
    fn a_bar_does_not_move_the_cells() {
        // A window 250 high, 20 of which are for a bar at either end. With the
        // bar, what is drawn to begins below it or ends above it.
        for (count, scroll) in [(3, 0), (6, 0), (30, 0), (30, 500), (30, 9999)] {
            for bar_on_top in [false, true] {
                let y = if bar_on_top { 20 } else { 0 };
                let area = Rect { y, ..VIEW };
                let without = Layout::new(area, 100, 10, 1.0, count, scroll).within(0, 250);
                let area = Rect { y: 0, ..VIEW };
                let with = Layout::new(area, 100, 10, 1.0, count, scroll).within(-y, 250);
                assert_eq!(with.cell_rect(0).y + y, without.cell_rect(0).y);
                assert_eq!(with.visible(), without.visible());
                assert_eq!(with.scroll_to_show(7), without.scroll_to_show(7));
            }
        }
        // Centred in the window, unless the bar would cover it.
        let view = Rect { y: 0, ..VIEW };
        let top = |count| {
            let g = Layout::new(view, 100, 10, 1.0, count, 0).within(0, 250);
            g.cell_rect(0).y
        };
        assert_eq!((top(3), top(6)), (65 + 10, 10));
        // The cells under a hidden bar are drawn.
        let g = Layout::new(view, 100, 10, 1.0, 30, 0);
        assert_eq!((g.visible(), g.within(0, 250).visible()), (0..6, 0..9));
    }

    #[test]
    fn scale() {
        let g = Layout::new(VIEW, 100, 10, 1.5, 10, 0);
        assert_eq!((g.columns(), g.cell_rect(0).w), (2, 150));
        assert_eq!(g.cell_rect(2).y - g.cell_rect(0).y, 165);
        let g = Layout::new(VIEW, 100, 10, 2.0, 10, 0);
        assert_eq!(g.columns(), 1);
        assert_eq!(g.cell_rect(0).x, 75);
    }

    #[test]
    fn scroll_follows_the_cursor() {
        let g = grid(30, 0);
        assert_eq!(g.scroll_to_show(0), 0);
        assert_eq!(g.scroll_to_show(3), 0);
        assert_eq!(g.scroll_to_show(6), 110);
        assert_eq!(g.scroll_to_show(usize::MAX), g.max_scroll());
        let g = grid(30, 500);
        assert_eq!(g.scroll_to_show(29), 880);
        assert_eq!(g.scroll_to_show(3), 110);
        assert_eq!(g.scroll_to_show(18), 550);
        // Shorter than a cell: move only as far as needed to fill it.
        let low = Rect { h: 50, ..VIEW };
        let g = Layout::new(low, 100, 10, 1.0, 30, 150);
        assert_eq!(g.scroll_to_show(3), 150);
        assert_eq!(g.scroll_to_show(6), 220);
        assert_eq!(g.scroll_to_show(0), 70);
    }

    #[test]
    fn row_movement() {
        let g = grid(11, 0);
        assert_eq!(g.move_rows(1, 1), 4);
        assert_eq!(g.move_rows(1, -1), 1);
        assert_eq!(g.move_rows(8, 1), 10);
        assert_eq!(g.move_rows(9, 1), 9);
        assert_eq!(g.move_rows(10, -3), 1);
        assert_eq!(g.move_pages(0, 1), 6);
        assert_eq!(g.move_half_pages(0, 1), 3);
        assert_eq!(g.move_pages(2, isize::MAX), 10);
        assert_eq!(g.move_pages(10, isize::MIN), 1);
        assert_eq!((g.row_start(4), g.row_end(4)), (3, 5));
        assert_eq!((g.row_start(3), g.row_end(5)), (3, 5));
        // The last row is short.
        assert_eq!((g.row_start(10), g.row_end(9)), (9, 10));
    }

    #[test]
    fn extremes() {
        let views = [(0, 0), (1, 1), (0, 500), (500, 0), (u32::MAX, u32::MAX)];
        for (w, h) in views {
            for count in [0, 1, 7, usize::MAX] {
                for (cell, pad) in [(0, 0), (100, 10), (u32::MAX, u32::MAX)] {
                    for scale in [0.0, f64::NAN, 1.5, 1e30] {
                        let view = Rect { x: 0, y: 0, w, h };
                        let g = Layout::new(view, cell, pad, scale, count, u64::MAX);
                        assert!(g.columns() >= 1);
                        assert!(g.scroll() <= g.max_scroll());
                        let visible = g.visible();
                        assert!(visible.start <= visible.end && visible.end <= count);
                        g.cell_rect(count.saturating_sub(1));
                        assert!(g.scroll_to_show(count) <= g.max_scroll());
                        assert!(g.move_pages(0, isize::MAX) <= count);
                        assert!(g.row_start(count) <= g.row_end(count));
                        assert!(g.row_end(count) <= count);
                    }
                }
            }
        }
    }
}

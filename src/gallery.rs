//! Fixed-cell gallery geometry.
//!
//! Everything is in buffer pixels. "Content" coordinates start at the top of
//! the first row's padding and do not move with scrolling.

use std::ops::Range;

/// Autoscroll speed with the pointer on the edge of the viewport, in cell
/// pitches per second.
const SCROLL_PITCHES: f64 = 4.0;

/// Width of the insertion marker in logical pixels.
const MARKER: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub w: u32,
    pub h: u32,
}

/// Where a drag would drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insertion {
    /// In `0..=count`.
    pub index: usize,
    /// Tells the end of a row from the start of the next, which share `index`.
    pub marker: Rect,
}

/// A grid of square cells, centred horizontally. Cheap to make; make a new one
/// when an input changes.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    viewport: Rect,
    cell: u32,
    padding: u32,
    marker: u32,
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
            cell,
            padding,
            marker: px(MARKER).max(1),
            columns: columns.max(1) as usize,
            count,
            scroll: 0,
        };
        layout.scroll = layout.clamp_scroll(scroll);
        layout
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

    /// The entries with a cell at least partly in the viewport.
    pub fn visible(&self) -> Range<usize> {
        if self.viewport.h == 0 {
            return 0..0;
        }
        let (pitch, pad) = (self.pitch(), i64::from(self.padding));
        let top = self.scroll as i64;
        let bottom = top.saturating_add(self.viewport.h.into());
        // First row ending below the top, first row starting below the bottom.
        let first = (top - pad - i64::from(self.cell)).div_euclid(pitch) + 1;
        let end = (bottom - pad).saturating_add(pitch - 1).div_euclid(pitch);
        let index = |row: i64| (row.max(0) as usize).saturating_mul(self.columns);
        let end = index(end).min(self.count);
        index(first).min(end)..end
    }

    /// The entry whose cell is at the point.
    pub fn hit(&self, x: i64, y: i64) -> Option<usize> {
        let v = self.viewport;
        if x < v.x || y < v.y || x >= v.x + i64::from(v.w) || y >= v.y + i64::from(v.h) {
            return None;
        }
        let dx = x - self.cell_left(0);
        let dy = self.content_y(y) - i64::from(self.padding);
        if dx < 0 || dy < 0 {
            return None;
        }
        let (pitch, cell) = (self.pitch(), i64::from(self.cell));
        if dx % pitch >= cell || dy % pitch >= cell {
            return None;
        }
        let (column, row) = ((dx / pitch) as usize, (dy / pitch) as usize);
        if column >= self.columns {
            return None;
        }
        let index = row.checked_mul(self.columns)?.checked_add(column)?;
        (index < self.count).then_some(index)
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

    /// Where a drag at the point would drop: before a cell on its left half,
    /// after it on its right half. Points outside the viewport count as at its
    /// edge; below the last row is the end.
    pub fn insertion(&self, x: i64, y: i64) -> Insertion {
        let v = self.viewport;
        let x = x.min(v.x + i64::from(v.w) - 1).max(v.x);
        let y = y.min(v.y + i64::from(v.h) - 1).max(v.y);
        let pitch = self.pitch();
        // Rows meet in the middle of the gap between them.
        let dy = self.content_y(y) - i64::from(self.padding / 2);
        let row = (dy.div_euclid(pitch).max(0)) as usize;
        let slot = (x - self.cell_left(0) - i64::from(self.cell / 2)).div_euclid(pitch) + 1;
        let slot = slot.clamp(0, self.columns as i64) as usize;
        let index = row.saturating_mul(self.columns).saturating_add(slot);
        let (index, row, slot) = if row < self.rows() && index <= self.count {
            (index, row, slot)
        } else {
            let row = self.rows().saturating_sub(1);
            (self.count, row, self.count - row * self.columns)
        };
        let gap_middle = self.cell_left(slot) - i64::from(self.padding.div_ceil(2));
        Insertion {
            index,
            marker: Rect {
                x: gap_middle - i64::from(self.marker / 2),
                y: self.screen_y(self.row_top(row)),
                w: self.marker,
                h: self.cell,
            },
        }
    }

    /// Pixels per second to scroll while dragging with the pointer at `y`;
    /// negative is up. Grows from the inner side of each edge zone, and further
    /// beyond the edge up to a limit.
    pub fn autoscroll(&self, y: i64) -> f64 {
        let v = self.viewport;
        if v.h == 0 {
            return 0.0;
        }
        let pitch = self.pitch();
        let zone = (pitch / 2).min(i64::from(v.h / 4)).max(1);
        let above = v.y.saturating_add(zone).saturating_sub(y);
        let below = y.saturating_sub(v.y + i64::from(v.h) - 1 - zone);
        let (depth, sign) = if above > 0 {
            (above, -1.0)
        } else if below > 0 {
            (below, 1.0)
        } else {
            return 0.0;
        };
        let depth = (depth as f64 / zone as f64).min(3.0);
        sign * depth * SCROLL_PITCHES * pitch as f64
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
        let width = (self.columns as i64) * self.pitch() - pad;
        let left = self.viewport.x + (i64::from(self.viewport.w) - width).div_euclid(2);
        left + column as i64 * self.pitch()
    }

    fn screen_y(&self, content: i64) -> i64 {
        self.viewport.y.saturating_add(content - self.scroll as i64)
    }

    fn content_y(&self, screen: i64) -> i64 {
        screen
            .saturating_sub(self.viewport.y)
            .saturating_add(self.scroll as i64)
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
    fn scale() {
        let g = Layout::new(VIEW, 100, 10, 1.5, 10, 0);
        assert_eq!((g.columns(), g.cell_rect(0).w), (2, 150));
        assert_eq!(g.cell_rect(2).y - g.cell_rect(0).y, 165);
        let g = Layout::new(VIEW, 100, 10, 2.0, 10, 0);
        assert_eq!(g.columns(), 1);
        assert_eq!(g.cell_rect(0).x, 75);
    }

    #[test]
    fn hits() {
        let g = grid(4, 0);
        assert_eq!(g.hit(15, 30), Some(0));
        assert_eq!(g.hit(114, 129), Some(0));
        assert_eq!(g.hit(115, 30), None);
        assert_eq!(g.hit(125, 30), Some(1));
        assert_eq!(g.hit(14, 30), None);
        assert_eq!(g.hit(20, 29), None);
        assert_eq!(g.hit(20, 145), Some(3));
        assert_eq!(g.hit(130, 145), None);
        assert_eq!(g.hit(20, 10), None);
        assert_eq!(g.hit(340, 30), None);
        // The status bar above covers scrolled cells.
        assert_eq!(grid(30, 50).hit(20, 19), None);
        assert_eq!(grid(30, 50).hit(20, 20), Some(0));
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
    }

    #[test]
    fn insertion_points() {
        let g = grid(5, 0);
        let at = |x, y| g.insertion(x, y);
        assert_eq!(at(0, 30).index, 0);
        assert_eq!(at(64, 30).index, 0);
        assert_eq!(at(65, 30).index, 1);
        assert_eq!(at(174, 30).index, 1);
        assert_eq!(at(175, 30).index, 2);
        // The same index at the end of one row and the start of the next.
        let end = at(349, 30);
        let start = at(0, 150);
        assert_eq!((end.index, start.index), (3, 3));
        assert_eq!((end.marker.x, end.marker.y), (339, 30));
        assert_eq!((start.marker.x, start.marker.y), (9, 140));
        // Past the last item and below the last row.
        assert_eq!(at(349, 150), at(0, 249));
        assert_eq!(at(0, 999).index, 5);
        assert_eq!(at(349, 150).index, 5);
        assert_eq!(at(349, 150).marker.x, 229);
        assert_eq!(at(0, -999).index, 0);
        assert_eq!(grid(3, 0).insertion(0, 200).index, 3);
        assert_eq!(grid(3, 0).insertion(0, 200).marker.y, 30);
        assert_eq!(grid(0, 0).insertion(300, 200).index, 0);
    }

    #[test]
    fn autoscroll_speed() {
        let g = grid(30, 0);
        assert_eq!(g.autoscroll(135), 0.0);
        assert_eq!(g.autoscroll(75), 0.0);
        assert!(g.autoscroll(74) < 0.0);
        assert!(g.autoscroll(20) < g.autoscroll(50));
        assert_eq!(g.autoscroll(20), -440.0);
        assert_eq!(g.autoscroll(249), 440.0);
        assert_eq!(g.autoscroll(i64::MAX), 1320.0);
        assert_eq!(g.autoscroll(i64::MIN), -1320.0);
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
                        g.hit(0, 0);
                        g.hit(i64::MAX, i64::MAX);
                        assert!(g.scroll_to_show(count) <= g.max_scroll());
                        assert!(g.move_pages(0, isize::MAX) <= count);
                        assert!(g.insertion(i64::MAX, i64::MAX).index <= count);
                        assert!(g.insertion(i64::MIN, i64::MIN).index <= count);
                        g.autoscroll(0);
                    }
                }
            }
        }
    }
}

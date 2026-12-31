//! GIF animation: the frames are composed here, following browsers.

use std::time::Duration;

use super::{Reader, corrupt, lzw};
use crate::decode::anim::{Parts, Source, check_limit};
use crate::decode::{DecodeError, Format, MAX_PIXELS, is_opaque, pixel_count, zeroed};

/// Disposal methods of the graphic control extension.
const RESTORE_BACKGROUND: u8 = 2;
const RESTORE_PREVIOUS: u8 = 3;

/// The part of a frame that lies on the canvas.
#[derive(Clone, Copy)]
struct Rect {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

struct Gif {
    limit: usize,
    canvas: Vec<u32>,
    width: usize,
    height: usize,
    /// The global colour table's position in the file.
    global: Option<(usize, usize)>,
    /// Where the blocks start, and how far we have read.
    start: usize,
    pos: usize,
    /// What to do with the last frame before drawing the next one.
    dispose: Option<(u8, Rect)>,
    /// The pixels under the last frame, if it is to be undone.
    saved: Vec<u32>,
    first: bool,
}

/// The structure of a file, found without decompressing anything.
#[derive(Default)]
struct Scan {
    frames: usize,
    /// The right and bottom edges of the first frame.
    extent: (u32, u32),
    loops: Option<u32>,
}

/// Fills `scan` until the trailer or the first damage.
fn scan(r: &mut Reader<'_>, scan: &mut Scan) -> Result<(), DecodeError> {
    loop {
        match r.byte()? {
            0x21 => {
                let label = r.byte()?;
                let mut block = r.block()?;
                let looping = label == 0xff && matches!(block, b"NETSCAPE2.0" | b"ANIMEXTS1.0");
                while !block.is_empty() {
                    block = r.block()?;
                    if let (true, &[1, lo, hi]) = (looping, block) {
                        let n = u32::from(u16::from_le_bytes([lo, hi]));
                        scan.loops = Some(n);
                    }
                }
            }
            0x2c => {
                let (left, top) = (r.word()?, r.word()?);
                let (w, h) = (r.word()?, r.word()?);
                if scan.frames == 0 {
                    scan.extent = (left + w, top + h);
                }
                scan.frames += 1;
                let packed = r.byte()?;
                r.palette(packed)?;
                r.byte()?; // LZW code size
                while !r.block()?.is_empty() {}
            }
            _ => return Ok(()),
        }
    }
}

pub(in crate::decode) fn open(data: &[u8], limit: usize) -> Result<Option<Parts>, DecodeError> {
    let mut r = Reader(data);
    let Ok((screen_w, screen_h, global)) = header(&mut r) else {
        return Ok(None); // the still decoder reports it
    };
    let start = data.len() - r.0.len();
    let global = global.map(|len| (start - len, len));
    let mut found = Scan::default();
    // Damage ends the animation where it is.
    let _ = scan(&mut r, &mut found);
    if found.frames < 2 {
        return Ok(None);
    }
    let width = if screen_w == 0 {
        found.extent.0
    } else {
        screen_w
    };
    let height = if screen_h == 0 {
        found.extent.1
    } else {
        screen_h
    };
    let len = pixel_count(Format::Gif, width, height)?;
    check_limit(len.saturating_mul(4), limit)?;
    let loops = match found.loops {
        None => Some(1),
        Some(0) => None,
        Some(n) => Some(n + 1),
    };
    Ok(Some(Parts {
        source: Box::new(Gif {
            limit,
            canvas: zeroed(len)?,
            width: width as usize,
            height: height as usize,
            global,
            start,
            pos: start,
            dispose: None,
            saved: Vec::new(),
            first: true,
        }),
        width,
        height,
        loops,
    }))
}

/// The screen size and the length of the global colour table.
fn header(r: &mut Reader<'_>) -> Result<(u32, u32, Option<usize>), DecodeError> {
    r.take(6)?;
    let width = r.word()?;
    let height = r.word()?;
    let packed = r.byte()?;
    r.take(2)?;
    let global = r.palette(packed)?.map(<[u8]>::len);
    Ok((width, height, global))
}

impl Gif {
    /// The canvas rows of `rect`.
    fn rows(&mut self, rect: Rect) -> impl Iterator<Item = &mut [u32]> {
        self.canvas
            .chunks_exact_mut(self.width)
            .skip(rect.top)
            .take(rect.height)
            .map(move |row| &mut row[rect.left..rect.left + rect.width])
    }

    fn compose(&mut self, data: &[u8]) -> Result<Option<(Duration, bool)>, DecodeError> {
        let mut r = Reader(&data[self.pos..]);
        let (mut transparent, mut delay, mut disposal) = (None, 0, 0);
        loop {
            match r.byte()? {
                0x21 => {
                    let label = r.byte()?;
                    let mut block = r.block()?;
                    if label == 0xf9 && block.len() >= 4 {
                        disposal = (block[0] >> 2) & 7;
                        delay = u16::from_le_bytes([block[1], block[2]]);
                        transparent = (block[0] & 1 != 0).then(|| block[3]);
                    }
                    while !block.is_empty() {
                        block = r.block()?;
                    }
                }
                0x2c => break,
                0x3b => return Ok(None),
                _ => return Err(corrupt("bad block")),
            }
        }

        let (left, top) = (r.word()? as usize, r.word()? as usize);
        let (w, h) = (r.word()? as usize, r.word()? as usize);
        let packed = r.byte()?;
        let global = self.global.map(|(at, len)| &data[at..at + len]);
        let palette = r
            .palette(packed)?
            .or(global)
            .ok_or_else(|| corrupt("no colour table"))?;
        // Unlike in a still image, a frame may be empty.
        let frame_len = w
            .checked_mul(h)
            .filter(|&n| n <= MAX_PIXELS)
            .ok_or(DecodeError::TooLarge)?;
        let left = left.min(self.width);
        let top = top.min(self.height);
        let rect = Rect {
            left,
            top,
            width: w.min(self.width - left),
            height: h.min(self.height - top),
        };
        let save = if disposal == RESTORE_PREVIOUS {
            rect.width * rect.height
        } else {
            0
        };
        // The canvas, the colour indices, and the old or new saved pixels.
        let held = self.canvas.len() * 4 + self.saved.len().max(save) * 4;
        check_limit(held.saturating_add(frame_len), self.limit)?;

        let indices = lzw(&mut r, frame_len)?;
        // A file cut off after the pixels still shows this frame.
        while r.block().is_ok_and(|b| !b.is_empty()) {}
        self.pos = data.len() - r.0.len();

        match self.dispose.take() {
            Some((RESTORE_BACKGROUND, old)) => self.rows(old).for_each(|row| row.fill(0)),
            Some((RESTORE_PREVIOUS, old)) if old.width > 0 => {
                let saved = std::mem::take(&mut self.saved);
                for (row, from) in self.rows(old).zip(saved.chunks_exact(old.width)) {
                    row.copy_from_slice(from);
                }
            }
            _ => {}
        }
        if save > 0 {
            let mut saved = Vec::new();
            saved
                .try_reserve_exact(save)
                .map_err(|_| DecodeError::OutOfMemory)?;
            self.rows(rect).for_each(|row| saved.extend_from_slice(row));
            self.saved = saved;
        }
        self.dispose = Some((disposal, rect));

        let mut colors = [0xff00_0000u32; 256];
        for (color, rgb) in colors.iter_mut().zip(palette.as_chunks::<3>().0) {
            *color |= u32::from(rgb[0]) << 16 | u32::from(rgb[1]) << 8 | u32::from(rgb[2]);
        }
        if let Some(i) = transparent {
            colors[usize::from(i)] = 0;
        }
        let interlaced = packed & 0x40 != 0;
        let passes: &[(usize, usize)] = if interlaced {
            &[(0, 8), (4, 8), (2, 4), (1, 2)]
        } else {
            &[(0, 1)]
        };
        let rows = passes
            .iter()
            .flat_map(|&(first, step)| (first..h).step_by(step));
        if rect.width > 0 {
            for (y, line) in rows.zip(indices.chunks_exact(w)) {
                if y >= rect.height {
                    continue;
                }
                let start = (rect.top + y) * self.width + rect.left;
                for (p, &i) in self.canvas[start..start + rect.width].iter_mut().zip(line) {
                    // Only the transparent index maps to zero.
                    let color = colors[usize::from(i)];
                    if color != 0 {
                        *p = color;
                    }
                }
            }
        }
        let delay = Duration::from_millis(u64::from(delay) * 10);
        Ok(Some((delay, is_opaque(&self.canvas))))
    }
}

impl Source for Gif {
    fn next_frame(&mut self, data: &[u8]) -> Result<Option<(Duration, bool)>, DecodeError> {
        match self.compose(data) {
            // Damage after the first frame only ends the loop.
            Err(DecodeError::Corrupt(..)) if !self.first => Ok(None),
            result => {
                self.first = false;
                result
            }
        }
    }

    fn pixels(&self) -> &[u32] {
        &self.canvas
    }

    fn rewind(&mut self, _: &[u8]) -> Result<(), DecodeError> {
        self.pos = self.start;
        self.canvas.fill(0);
        self.saved = Vec::new();
        self.dispose = None;
        self.first = true;
        Ok(())
    }
}

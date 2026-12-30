//! A GIF decoder for the first frame.

use super::{DecodeError, Format, Image, MAX_PIXELS, is_opaque, pixel_count, zeroed};

pub(super) mod anim;

/// LZW codes are at most 12 bits.
const CODES: usize = 4096;

fn corrupt(why: &str) -> DecodeError {
    DecodeError::Corrupt(Format::Gif, why.into())
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let (head, tail) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| corrupt("truncated file"))?;
        self.0 = tail;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn word(&mut self) -> Result<u32, DecodeError> {
        let b = self.take(2)?;
        Ok(u32::from(u16::from_le_bytes([b[0], b[1]])))
    }

    /// A colour table if the packed field announces one.
    fn palette(&mut self, packed: u8) -> Result<Option<&'a [u8]>, DecodeError> {
        if packed & 0x80 == 0 {
            return Ok(None);
        }
        self.take(3 << ((packed & 7) + 1)).map(Some)
    }

    /// The next data sub-block; empty at the terminator.
    fn block(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = self.byte()?;
        self.take(usize::from(n))
    }
}

/// What precedes the pixel data of the first image.
struct Header<'a> {
    /// The canvas.
    width: u32,
    height: u32,
    /// The frame on it.
    left: usize,
    top: usize,
    w: u32,
    h: u32,
    packed: u8,
    palette: &'a [u8],
    transparent: Option<u8>,
}

fn header<'a>(r: &mut Reader<'a>) -> Result<Header<'a>, DecodeError> {
    r.take(6)?;
    let screen_w = r.word()?;
    let screen_h = r.word()?;
    let packed = r.byte()?;
    r.take(2)?; // background colour index, aspect ratio
    let global = r.palette(packed)?;

    let mut transparent = None;
    loop {
        match r.byte()? {
            // Extension. Only the graphic control one matters here.
            0x21 => {
                let label = r.byte()?;
                let mut block = r.block()?;
                if label == 0xf9 && block.len() >= 4 {
                    transparent = (block[0] & 1 != 0).then(|| block[3]);
                }
                while !block.is_empty() {
                    block = r.block()?;
                }
            }
            0x2c => break,
            _ => return Err(corrupt("no image")),
        }
    }

    let (left, top) = (r.word()? as usize, r.word()? as usize);
    let (w, h) = (r.word()?, r.word()?);
    let packed = r.byte()?;
    let palette = r
        .palette(packed)?
        .or(global)
        .ok_or_else(|| corrupt("no colour table"))?;
    // Some files leave the screen size at zero; use the frame's extent then.
    let width = if screen_w == 0 {
        left as u32 + w
    } else {
        screen_w
    };
    let height = if screen_h == 0 {
        top as u32 + h
    } else {
        screen_h
    };
    Ok(Header {
        width,
        height,
        left,
        top,
        w,
        h,
        packed,
        palette,
        transparent,
    })
}

pub(super) fn dimensions(data: &[u8]) -> Result<(u32, u32), DecodeError> {
    let header = header(&mut Reader(data))?;
    Ok((header.width, header.height))
}

pub(super) fn decode(data: &[u8]) -> Result<Image, DecodeError> {
    let mut r = Reader(data);
    let Header {
        width,
        height,
        left,
        top,
        w,
        h,
        packed,
        palette,
        transparent,
    } = header(&mut r)?;
    let frame_len = pixel_count(Format::Gif, w, h)?;
    let len = pixel_count(Format::Gif, width, height)?;
    debug_assert!(len <= MAX_PIXELS);

    let mut colors = [0xff00_0000u32; 256];
    for (color, rgb) in colors.iter_mut().zip(palette.as_chunks::<3>().0) {
        *color |= u32::from(rgb[0]) << 16 | u32::from(rgb[1]) << 8 | u32::from(rgb[2]);
    }
    if let Some(i) = transparent {
        colors[usize::from(i)] = 0;
    }

    let indices = lzw(&mut r, frame_len)?;

    let (w, h) = (w as usize, h as usize);
    let mut pixels = zeroed(len)?;
    let interlaced = packed & 0x40 != 0;
    let passes: &[(usize, usize)] = if interlaced {
        &[(0, 8), (4, 8), (2, 4), (1, 2)]
    } else {
        &[(0, 1)]
    };
    let rows = passes
        .iter()
        .flat_map(|&(first, step)| (first..h).step_by(step));
    let visible = w.min((width as usize).saturating_sub(left));
    for (y, line) in rows.zip(indices.chunks_exact(w)) {
        if top + y >= height as usize || visible == 0 {
            continue;
        }
        let start = (top + y) * width as usize + left;
        for (p, &i) in pixels[start..start + visible].iter_mut().zip(line) {
            *p = colors[usize::from(i)];
        }
    }
    let opaque = is_opaque(&pixels);
    Ok(Image {
        width,
        height,
        pixels,
        opaque,
    })
}

/// Decompresses `len` colour indices.
fn lzw(r: &mut Reader<'_>, len: usize) -> Result<Vec<u8>, DecodeError> {
    let min_bits = u32::from(r.byte()?);
    if !(1..=8).contains(&min_bits) {
        return Err(corrupt("bad LZW code size"));
    }
    let clear = 1usize << min_bits;
    let end = clear + 1;

    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| DecodeError::OutOfMemory)?;
    out.resize(len, 0u8);
    let mut pos = 0;

    // Each code is a previous code plus one byte.
    let mut prefix = [0u16; CODES];
    let mut suffix = [0u8; CODES];
    let mut first = [0u8; CODES];
    let mut length = [0u16; CODES];
    for i in 0..clear {
        suffix[i] = i as u8;
        first[i] = i as u8;
        length[i] = 1;
    }
    let mut next = end + 1;
    let mut bits = min_bits + 1;
    let mut previous = None;

    let mut block: &[u8] = &[];
    let (mut acc, mut held) = (0u32, 0u32);
    while pos < len {
        while held < bits {
            if block.is_empty() {
                block = r.block()?;
                if block.is_empty() {
                    return Err(corrupt("truncated image data"));
                }
            }
            acc |= u32::from(block[0]) << held;
            held += 8;
            block = &block[1..];
        }
        let code = (acc & ((1 << bits) - 1)) as usize;
        acc >>= bits;
        held -= bits;

        if code == clear {
            next = end + 1;
            bits = min_bits + 1;
            previous = None;
            continue;
        }
        if code == end {
            return Err(corrupt("image data ends early"));
        }
        // `code == next` is the entry about to be added.
        if code > next || code >= CODES || (code == next && previous.is_none()) {
            return Err(corrupt("bad LZW code"));
        }
        if let Some(p) = previous
            && next < CODES
        {
            prefix[next] = p as u16;
            first[next] = first[p];
            suffix[next] = if code == next { first[p] } else { first[code] };
            length[next] = length[p] + 1;
            next += 1;
            if next == 1 << bits && bits < 12 {
                bits += 1;
            }
        }
        // Write the string backwards, dropping what overflows the frame.
        let n = usize::from(length[code]);
        let mut c = code;
        for i in (0..n).rev() {
            if let Some(slot) = out.get_mut(pos + i) {
                *slot = suffix[c];
            }
            c = usize::from(prefix[c]);
        }
        pos += n;
        previous = Some(code);
    }
    Ok(out)
}

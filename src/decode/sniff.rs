use std::fmt;

use super::gzip;

/// How far into a file the `<svg` tag may start.
pub(super) const SVG_SCAN: usize = 128 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Gif,
    Webp,
    /// Including gzip-compressed SVGZ.
    Svg,
    Avif,
    Jxl,
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Gif => "GIF",
            Self::Webp => "WebP",
            Self::Svg => "SVG",
            Self::Avif => "AVIF",
            Self::Jxl => "JPEG XL",
        })
    }
}

/// Detects the format from the leading bytes.
pub fn sniff(data: &[u8]) -> Option<Format> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(Format::Png)
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some(Format::Jpeg)
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some(Format::Gif)
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some(Format::Webp)
    } else if data.starts_with(b"\xff\x0a") || data.starts_with(b"\0\0\0\x0cJXL \r\n\x87\n") {
        Some(Format::Jxl)
    } else if is_avif(data) {
        Some(Format::Avif)
    } else if data.starts_with(b"\x1f\x8b\x08") {
        // Without zlib, assume SVGZ: decoding then says what is missing.
        gzip::inflate(data, SVG_SCAN)
            .map_or(true, |out| is_svg(&out.data))
            .then_some(Format::Svg)
    } else {
        is_svg(data).then_some(Format::Svg)
    }
}

/// An ISO media file whose `ftyp` box names an AVIF brand.
fn is_avif(data: &[u8]) -> bool {
    let Some(&[a, b, c, d, b'f', b't', b'y', b'p']) = data.get(..8) else {
        return false;
    };
    // A size of 0 means up to the end of the file.
    let size = match u32::from_be_bytes([a, b, c, d]) as usize {
        0 => data.len(),
        n => n.min(data.len()),
    };
    // The major brand, a version number, then the compatible brands.
    let fields = data[..size.min(4096)].get(8..).unwrap_or_default();
    fields
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .any(|(i, brand)| i != 1 && matches!(brand, b"avif" | b"avis"))
}

/// Whether the first element is `svg`, possibly with a namespace prefix.
pub(super) fn is_svg(data: &[u8]) -> bool {
    let data = &data[..data.len().min(SVG_SCAN)];
    let mut rest = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    loop {
        rest = rest.trim_ascii_start();
        let skipped = if let Some(r) = rest.strip_prefix(b"<?") {
            after(r, b"?>")
        } else if let Some(r) = rest.strip_prefix(b"<!--") {
            after(r, b"-->")
        } else if let Some(r) = rest.strip_prefix(b"<!DOCTYPE") {
            after_doctype(r)
        } else {
            break;
        };
        match skipped {
            Some(r) => rest = r,
            None => return false,
        }
    }
    let Some(tag) = rest.strip_prefix(b"<") else {
        return false;
    };
    let Some(end) = tag
        .iter()
        .position(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
    else {
        return false;
    };
    let mut parts = tag[..end].rsplitn(2, |&b| b == b':');
    parts.next() == Some(b"svg") && parts.next().is_none_or(|prefix| !prefix.is_empty())
}

fn after<'a>(data: &'a [u8], end: &[u8]) -> Option<&'a [u8]> {
    let at = data.windows(end.len()).position(|w| w == end)?;
    Some(&data[at + end.len()..])
}

/// Skips the rest of a DOCTYPE, whose internal subset and quoted strings may
/// contain `>`.
fn after_doctype(mut data: &[u8]) -> Option<&[u8]> {
    let mut subset = false;
    loop {
        if let Some(r) = data.strip_prefix(b"<!--") {
            data = after(r, b"-->")?;
            continue;
        }
        let (&byte, r) = data.split_first()?;
        data = r;
        match byte {
            b'"' | b'\'' => data = after(data, &[byte])?,
            b'[' => subset = true,
            b']' => subset = false,
            b'>' if !subset => return Some(data),
            _ => {}
        }
    }
}

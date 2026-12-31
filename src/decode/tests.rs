use super::*;

mod fixtures;
use fixtures::*;

fn decode(data: &[u8]) -> Image {
    decode_bytes(data).unwrap()
}

/// Channels within a few steps, for lossy formats.
fn close(p: u32, want: u32) -> bool {
    p.to_le_bytes()
        .iter()
        .zip(want.to_le_bytes())
        .all(|(&a, b)| a.abs_diff(b) <= 4)
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |c, &b| {
        (0..8).fold(c ^ u32::from(b), |c, _| {
            (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg())
        })
    })
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let crc = crc32(&out[start..]);
    out.extend(crc.to_be_bytes());
}

/// An 8-bit PNG with an uncompressed zlib stream.
fn png(width: u32, height: u32, color_type: u8, pixels: &[u8]) -> Vec<u8> {
    let mut raw = Vec::new();
    for row in pixels.chunks((pixels.len() / height as usize).max(1)) {
        raw.push(0);
        raw.extend(row);
    }
    let mut z = vec![0x78, 0x01, 0x01];
    z.extend((raw.len() as u16).to_le_bytes());
    z.extend((!(raw.len() as u16)).to_le_bytes());
    z.extend(&raw);
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), &x| {
        let a = (a + u32::from(x)) % 65521;
        (a, (b + a) % 65521)
    });
    z.extend((b << 16 | a).to_be_bytes());

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, color_type, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// LZW with a clear code before the table can grow past the initial width.
fn gif_data(indices: &[u8]) -> Vec<u8> {
    let (clear, end) = (4u32, 5u32);
    let mut codes = Vec::new();
    for pair in indices.chunks(2) {
        codes.push(clear);
        codes.extend(pair.iter().map(|&i| u32::from(i)));
    }
    codes.push(end);
    let (mut bytes, mut acc, mut held) = (Vec::new(), 0u32, 0);
    for c in codes {
        acc |= c << held;
        held += 3;
        while held >= 8 {
            bytes.push(acc as u8);
            acc >>= 8;
            held -= 8;
        }
    }
    bytes.push(acc as u8);
    let mut out = vec![2, bytes.len() as u8];
    out.extend(bytes);
    out.extend([0, 0x3b]);
    out
}

/// Palette: black, red, green, blue.
fn gif(
    screen: (u16, u16),
    frame: [u16; 4],
    packed: u8,
    transparent: Option<u8>,
    data: &[u8],
) -> Vec<u8> {
    let mut out = b"GIF89a".to_vec();
    out.extend(screen.0.to_le_bytes());
    out.extend(screen.1.to_le_bytes());
    out.extend([0x81, 0, 0, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]);
    if let Some(t) = transparent {
        out.extend([0x21, 0xf9, 4, 1, 0, 0, t, 0]);
    }
    out.push(0x2c);
    frame.iter().for_each(|v| out.extend(v.to_le_bytes()));
    out.push(packed);
    out.extend(data);
    out
}

const BLACK: u32 = 0xff00_0000;
const RED: u32 = 0xffff_0000;
const GREEN: u32 = 0xff00_ff00;
const BLUE: u32 = 0xff00_00ff;

#[test]
fn sniffing() {
    assert_eq!(sniff(&png(1, 1, 0, &[0])), Some(Format::Png));
    assert_eq!(sniff(JPEG_RGB), Some(Format::Jpeg));
    assert_eq!(sniff(b"GIF87a..."), Some(Format::Gif));
    assert_eq!(sniff(WEBP_LOSSY), Some(Format::Webp));
    for junk in [&b""[..], b"RIFF", b"RIFF\0\0\0\0WAVE", b"\x89PNG", b"text"] {
        assert_eq!(sniff(junk), None);
        assert!(matches!(
            decode_bytes(junk),
            Err(DecodeError::UnknownFormat)
        ));
    }
}

#[test]
fn png_is_premultiplied() {
    let img = decode(&png(2, 1, 6, &[255, 0, 0, 128, 0, 0, 255, 255]));
    assert_eq!(img.pixels, [0x8080_0000, BLUE]);
    assert!(!img.opaque);
    let img = decode(&png(2, 1, 2, &[255, 0, 0, 0, 255, 0]));
    assert_eq!(img.pixels, [RED, GREEN]);
    assert!(img.opaque);
}

#[test]
fn webp() {
    let img = decode(WEBP_ALPHA);
    assert_eq!((img.width, img.height, img.opaque), (4, 2, false));
    assert_eq!(img.pixels[..4], [RED, GREEN, BLUE, 0x8080_8080]);
    assert_eq!(img.pixels[5], 0);

    let img = decode(WEBP_LOSSY);
    assert!(img.opaque);
    assert!(img.pixels.iter().all(|&p| close(p, 0xffc8_6432)));
}

#[test]
fn animated_webp_places_the_first_frame() {
    let img = decode(WEBP_ANIM);
    assert_eq!((img.width, img.height, img.opaque), (6, 8, false));
    for (i, &p) in img.pixels.iter().enumerate() {
        let inside = (2..4).contains(&(i % 6)) && (4..6).contains(&(i / 6));
        assert_eq!(p, if inside { RED } else { 0 }, "pixel {i}");
    }
}

/// WEBP_ALPHA with its header claiming there is no alpha, still and as the
/// frame of an animation at (2, 2) on an 8x6 canvas.
#[test]
fn webp_undeclared_alpha_is_ignored() {
    let mut still = WEBP_ALPHA.to_vec();
    // alpha_is_used follows the two 14-bit dimensions of the VP8L header.
    still[24] &= !0x10;
    let img = decode(&still);
    assert!(img.opaque);
    assert!(img.pixels.iter().all(|&p| p >> 24 == 0xff));

    let riff = |id: &[u8; 4], data: &[u8]| {
        let mut out = id.to_vec();
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        out
    };
    // x / 2, y / 2, width - 1, height - 1, duration, flags.
    let mut frame = vec![1, 0, 0, 1, 0, 0, 3, 0, 0, 1, 0, 0, 100, 0, 0, 0];
    frame.extend(&still[12..]);
    let mut body = b"WEBP".to_vec();
    body.extend(riff(b"VP8X", &[2, 0, 0, 0, 7, 0, 0, 5, 0, 0]));
    body.extend(riff(b"ANIM", &[0; 6]));
    body.extend(riff(b"ANMF", &frame));
    let img = decode(&riff(b"RIFF", &body));
    assert_eq!((img.width, img.height, img.opaque), (8, 6, false));
    for (i, &p) in img.pixels.iter().enumerate() {
        let inside = (2..6).contains(&(i % 8)) && (2..4).contains(&(i / 8));
        assert_eq!(p >> 24, if inside { 0xff } else { 0 }, "pixel {i}");
    }
}

#[test]
fn jpeg() {
    let img = decode(JPEG_RGB);
    assert_eq!((img.width, img.height, img.opaque), (16, 8, true));
    assert!(img.pixels.iter().all(|&p| close(p, 0xffc8_6432)));
    let img = decode(JPEG_GRAY);
    assert!(img.pixels.iter().all(|&p| close(p, 0xff4d_4d4d)));
    let img = decode(JPEG_CMYK);
    assert!(img.pixels.iter().all(|&p| close(p, 0xffff_0080)));
}

fn with_exif(jpeg: &[u8], tiff: &[u8]) -> Vec<u8> {
    let mut out = vec![0xff, 0xd8, 0xff, 0xe1];
    out.extend((tiff.len() as u16 + 8).to_be_bytes());
    out.extend(b"Exif\0\0");
    out.extend(tiff);
    out.extend(&jpeg[2..]);
    out
}

fn tiff(big: bool, orientation: u16) -> Vec<u8> {
    let w = |v: u16| {
        if big {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    };
    let d = |v: u32| {
        if big {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    };
    let mut t = if big { b"MM" } else { b"II" }.to_vec();
    t.extend(w(42));
    t.extend(d(8));
    t.extend(w(1));
    t.extend(w(0x0112));
    t.extend(w(3));
    t.extend(d(1));
    t.extend(w(orientation));
    t.extend([0, 0]);
    t
}

#[test]
fn exif_parsing() {
    for big in [false, true] {
        for o in 0..=9 {
            let data = with_exif(JPEG_RGB, &tiff(big, o));
            let want = if (1..=8).contains(&o) { o as u8 } else { 1 };
            assert_eq!(exif::orientation(&data), want);
        }
    }
    // Every truncation, and every byte damaged.
    let good = with_exif(JPEG_RGB, &tiff(true, 6));
    for n in 0..good.len() {
        exif::orientation(&good[..n]);
        let mut bad = good.clone();
        bad[n] = 0xff;
        exif::orientation(&bad);
    }
    let img = decode(&good);
    assert_eq!((img.width, img.height), (8, 16));
}

#[test]
fn all_orientations() {
    // Stored as 0 1 2 / 3 4 5.
    let want: [&[u32]; 8] = [
        &[0, 1, 2, 3, 4, 5],
        &[2, 1, 0, 5, 4, 3],
        &[5, 4, 3, 2, 1, 0],
        &[3, 4, 5, 0, 1, 2],
        &[0, 3, 1, 4, 2, 5],
        &[3, 0, 4, 1, 5, 2],
        &[5, 2, 4, 1, 3, 0],
        &[2, 5, 1, 4, 0, 3],
    ];
    for (o, want) in (1..).zip(want) {
        let image = Image {
            width: 3,
            height: 2,
            pixels: (0..6).collect(),
            opaque: true,
        };
        let out = exif::orient(image, o, true).unwrap();
        let size = if o >= 5 { (2, 3) } else { (3, 2) };
        assert_eq!((out.width, out.height), size, "orientation {o}");
        assert_eq!(out.pixels, want, "orientation {o}");
    }
}

#[test]
fn gif_basics() {
    let img = decode(&gif(
        (2, 2),
        [0, 0, 2, 2],
        0,
        None,
        &gif_data(&[1, 2, 3, 0]),
    ));
    assert_eq!(img.pixels, [RED, GREEN, BLUE, BLACK]);
    assert!(img.opaque);
}

#[test]
fn gif_offset_transparency_and_clipping() {
    let data = gif_data(&[1, 2, 3, 1]);
    let img = decode(&gif((3, 3), [1, 1, 2, 2], 0, Some(2), &data));
    assert_eq!(img.pixels, [0, 0, 0, 0, RED, 0, 0, BLUE, RED]);
    assert!(!img.opaque);
    // The frame sticks out of the screen.
    let img = decode(&gif((2, 2), [1, 1, 2, 2], 0, None, &data));
    assert_eq!(img.pixels, [0, 0, 0, RED]);
    let img = decode(&gif((2, 2), [9, 9, 2, 2], 0, None, &data));
    assert_eq!(img.pixels, [0; 4]);
}

#[test]
fn gif_interlace() {
    // Rows arrive as 0, 4, 2, 1, 3.
    let data = gif_data(&[1, 2, 3, 0, 1]);
    let img = decode(&gif((1, 5), [0, 0, 1, 5], 0x40, None, &data));
    assert_eq!(img.pixels, [RED, BLACK, BLUE, RED, GREEN]);
}

#[test]
fn gif_growing_code_table() {
    // clear, 1, 6 (the entry being defined), 7: a run of six red pixels, the
    // code width going from 3 to 4 bits after the second new entry.
    let codes = [(4u32, 3), (1, 3), (6, 3), (7, 4), (5, 4)];
    let (mut acc, mut held) = (0u32, 0);
    for (c, n) in codes {
        acc |= c << held;
        held += n;
    }
    let mut data = vec![2, 3];
    data.extend(&acc.to_le_bytes()[..3]);
    data.push(0);
    let img = decode(&gif((3, 2), [0, 0, 3, 2], 0, None, &data));
    assert_eq!(img.pixels, [RED; 6]);
}

#[test]
fn damaged_input_is_an_error_not_a_panic() {
    let files = [
        png(2, 2, 6, &[9; 16]),
        JPEG_RGB.to_vec(),
        JPEG_GRAY.to_vec(),
        JPEG_CMYK.to_vec(),
        gif((2, 2), [0, 0, 2, 2], 0, Some(1), &gif_data(&[1, 2, 3, 0])),
        WEBP_ALPHA.to_vec(),
        WEBP_LOSSY.to_vec(),
        WEBP_ANIM.to_vec(),
    ];
    for file in &files {
        for n in 0..file.len() {
            // A cut may still leave a whole image; it must only not crash.
            let _ = decode_bytes(&file[..n]);
            for value in [0, 0xff, file[n] ^ 0x80] {
                let mut bad = file.clone();
                bad[n] = value;
                let _ = decode_bytes(&bad);
            }
        }
        assert!(decode_bytes(&file[..file.len() / 3]).is_err() || file.starts_with(b"\xff\xd8"));
        assert!(decode_bytes(&file[..12]).is_err());
    }
}

#[test]
fn huge_dimensions_are_rejected() {
    for data in [
        png(100_000, 1, 0, &[0]),
        png(20_000, 20_000, 0, &[0]),
        gif((65535, 65535), [0, 0, 2, 2], 0, None, &gif_data(&[0; 4])),
        gif((2, 2), [0, 0, 65535, 65535], 0, None, &gif_data(&[0; 4])),
    ] {
        assert!(decode_bytes(&data).is_err());
    }
}

#[test]
fn only_regular_files_are_read() {
    let fifo = std::env::temp_dir().join(format!("rivvc-fifo-{}", std::process::id()));
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let got = decode_file(&fifo);
    std::fs::remove_file(&fifo).unwrap();
    assert!(matches!(got, Err(DecodeError::NotRegularFile)));
    assert!(matches!(
        decode_file(Path::new("/dev/zero")),
        Err(DecodeError::NotRegularFile)
    ));
    assert!(matches!(
        decode_file(Path::new("/nonexistent")),
        Err(DecodeError::Io(_))
    ));
}

#[test]
fn progressive_jpeg() {
    let img = decode(JPEG_PROGRESSIVE);
    assert_eq!((img.width, img.height, img.opaque), (16, 8, true));
    assert!(img.pixels.iter().all(|&p| close(p, 0xffc8_6432)));
}

/// A 2x1 PNG of the given bit depth and colour type; `extra` goes before the
/// pixel data, which is one unfiltered row.
fn png_of(depth: u8, color_type: u8, extra: &[(&[u8; 4], &[u8])], row: &[u8]) -> Vec<u8> {
    let mut raw = vec![0];
    raw.extend(row);
    let mut z = vec![0x78, 0x01, 0x01];
    z.extend((raw.len() as u16).to_le_bytes());
    z.extend((!(raw.len() as u16)).to_le_bytes());
    z.extend(&raw);
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), &x| {
        let a = (a + u32::from(x)) % 65521;
        (a, (b + a) % 65521)
    });
    z.extend((b << 16 | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(
        &mut out,
        b"IHDR",
        &[0, 0, 0, 2, 0, 0, 0, 1, depth, color_type, 0, 0, 0],
    );
    for (kind, data) in extra {
        chunk(&mut out, kind, data);
    }
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

#[test]
fn png_16bit_and_palette() {
    let row = [0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff];
    assert_eq!(decode(&png_of(16, 2, &[], &row)).pixels, [RED, BLUE]);
    let palette: [u8; 6] = [255, 0, 0, 0, 255, 0];
    let img = decode(&png_of(8, 3, &[(b"PLTE", &palette)], &[0, 1]));
    assert_eq!((img.pixels, img.opaque), (vec![RED, GREEN], true));
    let trns: [(&[u8; 4], &[u8]); 2] = [(b"PLTE", &palette), (b"tRNS", &[0])];
    let img = decode(&png_of(8, 3, &trns, &[0, 1]));
    assert_eq!((img.pixels, img.opaque), (vec![0, GREEN], false));
}

/// Several random bytes at once, from a fixed seed.
#[test]
fn random_damage_is_not_a_panic() {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut random = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let exif = with_exif(JPEG_RGB, &tiff(false, 6));
    for file in [JPEG_PROGRESSIVE, JPEG_CMYK, &exif, WEBP_ANIM, WEBP_ALPHA] {
        for _ in 0..400 {
            let mut bad = file.to_vec();
            for _ in 0..1 + random(6) {
                let at = random(bad.len());
                bad[at] = random(256) as u8;
            }
            if let Ok(img) = decode_bytes(&bad) {
                assert_eq!(img.pixels.len(), img.width as usize * img.height as usize);
            }
        }
    }
}

/// libjpeg warns about the junk and then fails for lack of a quantisation
/// table: nothing is decoded, so this must not count as an image.
#[test]
fn jpeg_failing_after_a_warning_is_an_error() {
    let mut bad = JPEG_GRAY[..2].to_vec();
    let mut at = 2;
    while JPEG_GRAY[at + 1] != 0xda {
        let len = 2 + usize::from(u16::from_be_bytes([JPEG_GRAY[at + 2], JPEG_GRAY[at + 3]]));
        if JPEG_GRAY[at + 1] == 0xdb {
            bad.extend([0; 3]);
        } else {
            bad.extend(&JPEG_GRAY[at..at + len]);
        }
        at += len;
    }
    bad.extend(&JPEG_GRAY[at..]);
    let got = decode_bytes(&bad);
    assert!(
        matches!(got, Err(DecodeError::Corrupt(Format::Jpeg, _))),
        "decoded as {:?}",
        got.map(|i| (i.width, i.height, i.pixels[0]))
    );
}

#[test]
fn dimensions_come_from_the_headers() {
    let rgb = png(3, 2, 2, &[7; 18]);
    let gif = gif((4, 3), [0, 0, 4, 3], 0, None, &gif_data(&[0; 12]));
    let files: [&[u8]; 9] = [
        &rgb,
        &gif,
        WEBP_ALPHA,
        WEBP_LOSSY,
        WEBP_ANIM,
        JPEG_GRAY,
        JPEG_RGB,
        JPEG_CMYK,
        JPEG_PROGRESSIVE,
    ];
    for data in files {
        let image = decode(data);
        assert_eq!(dimensions(data), Some((image.width, image.height)));
        for end in 0..data.len() {
            dimensions(&data[..end]);
        }
    }
    assert_eq!(dimensions(b"nothing"), None);
}

#[test]
fn lossless_jpeg_is_not_scaled() {
    // A flat grey 32x32 image from `cjpeg -lossless 1`.
    const DATA: &[u8] = &[
        0xff, 0xd8, 0xff, 0xee, 0x00, 0x0e, 0x41, 0x64, 0x6f, 0x62, 0x65, 0x00, 0x64, 0x00, 0x00,
        0x00, 0x00, 0x00, 0xff, 0xc3, 0x00, 0x11, 0x08, 0x00, 0x20, 0x00, 0x20, 0x03, 0x52, 0x11,
        0x00, 0x47, 0x11, 0x00, 0x42, 0x11, 0x00, 0xff, 0xc4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff,
        0xda, 0x00, 0x0c, 0x03, 0x52, 0x00, 0x47, 0x00, 0x42, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xd9,
    ];
    for min in [1, 16, 32] {
        let img = decode_bytes_thumb(DATA, min).unwrap();
        assert_eq!((img.width, img.height), (32, 32), "{min}");
        assert!(img.pixels.iter().all(|&p| p == 0xff80_8080));
    }
}

/// `cjpeg -grayscale -lossless 1`: 16x8, 50 on the left and 200 on the right.
#[rustfmt::skip]
const JPEG_GRAY_LOSSLESS: &[u8] = &[255,216,255,224,0,16,74,70,73,70,0,1,1,0,0,1,0,1,0,0,255,195,0,11,8,0,8,0,16,1,1,17,0,255,196,0,22,0,1,1,1,0,0,0,0,0,0,0,0,0,0,0,0,0,0,8,7,255,218,0,8,1,1,0,1,0,0,204,64,82,192,0,41,96,0,20,176,0,10,88,0,5,44,0,2,150,0,1,75,0,0,165,128,127,255,217];

#[test]
fn a_grayscale_lossless_jpeg_decodes() {
    let (dark, light) = (0xff32_3232, 0xffc8_c8c8);
    let check = |img: Image, size: (u32, u32), at: &dyn Fn(u32, u32) -> bool| {
        assert_eq!((img.width, img.height, img.opaque), (size.0, size.1, true));
        for (i, &p) in img.pixels.iter().enumerate() {
            let (x, y) = (i as u32 % size.0, i as u32 / size.0);
            assert_eq!(p, if at(x, y) { light } else { dark }, "at {x},{y}");
        }
    };
    check(decode(JPEG_GRAY_LOSSLESS), (16, 8), &|x, _| x >= 8);
    // Lossless images cannot be scaled down.
    let thumb = |data| decode_bytes_thumb(data, 4).unwrap();
    check(thumb(JPEG_GRAY_LOSSLESS), (16, 8), &|x, _| x >= 8);
    // EXIF orientation 6: a quarter turn clockwise.
    let exif =
        b"\xff\xe1\0\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    let turned = [&JPEG_GRAY_LOSSLESS[..2], exif, &JPEG_GRAY_LOSSLESS[2..]].concat();
    check(decode(&turned), (8, 16), &|_, y| y >= 8);
    check(thumb(&turned), (8, 16), &|_, y| y >= 8);
}

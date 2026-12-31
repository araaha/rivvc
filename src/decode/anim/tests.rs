use std::time::{Duration, Instant};

use super::*;
use crate::decode::decode_bytes;

mod fixtures;
use fixtures::*;

const LIMIT: usize = 64 << 20;
const BLACK: u32 = 0xff00_0000;
const RED: u32 = 0xffff_0000;
const GREEN: u32 = 0xff00_ff00;
const BLUE: u32 = 0xff00_00ff;

/// A frame of a test GIF, with indices into black, red, green, blue.
struct Gce<'a> {
    rect: [u16; 4],
    disposal: u8,
    delay: u16,
    transparent: Option<u8>,
    interlaced: bool,
    local: bool,
    indices: &'a [u8],
}

fn frame(rect: [u16; 4], disposal: u8, indices: &[u8]) -> Gce<'_> {
    Gce {
        rect,
        disposal,
        delay: 5,
        transparent: None,
        interlaced: false,
        local: false,
        indices,
    }
}

/// LZW with a clear code before the table can grow past the initial width.
fn lzw_data(out: &mut Vec<u8>, indices: &[u8]) {
    let mut codes = Vec::new();
    for pair in indices.chunks(2) {
        codes.push(4u32);
        codes.extend(pair.iter().map(|&i| u32::from(i)));
    }
    codes.push(5);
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
    out.push(2);
    for block in bytes.chunks(255) {
        out.push(block.len() as u8);
        out.extend(block);
    }
    out.push(0);
}

fn gif(screen: (u16, u16), loops: Option<u16>, frames: &[Gce]) -> Vec<u8> {
    let palette = [0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255];
    let mut out = b"GIF89a".to_vec();
    out.extend(screen.0.to_le_bytes());
    out.extend(screen.1.to_le_bytes());
    out.extend([0x81, 0, 0]);
    out.extend(palette);
    if let Some(n) = loops {
        out.extend(b"\x21\xff\x0bNETSCAPE2.0\x03\x01");
        out.extend(n.to_le_bytes());
        out.push(0);
    }
    for f in frames {
        out.extend([0x21, 0xf9, 4]);
        out.push(f.disposal << 2 | u8::from(f.transparent.is_some()));
        out.extend(f.delay.to_le_bytes());
        out.extend([f.transparent.unwrap_or(0), 0, 0x2c]);
        f.rect.iter().for_each(|v| out.extend(v.to_le_bytes()));
        out.push(u8::from(f.local) << 7 | u8::from(f.interlaced) << 6 | u8::from(f.local));
        if f.local {
            // Reversed: blue, green, red, black.
            out.extend(palette.chunks(3).rev().flatten());
        }
        lzw_data(&mut out, f.indices);
    }
    out.push(0x3b);
    out
}

fn animation(data: Vec<u8>) -> Animation {
    match open(data, LIMIT).unwrap() {
        Opened::Animation(a) => a,
        Opened::Still(_) => panic!("not animated"),
    }
}

/// The frames of one play, as (pixels, milliseconds, opaque).
fn play(a: &mut Animation) -> Vec<(Vec<u32>, u64, bool)> {
    let mut frames = Vec::new();
    while let Some(f) = a.next_frame().unwrap() {
        frames.push((f.pixels.to_vec(), f.delay.as_millis() as u64, f.opaque));
    }
    assert!(a.next_frame().unwrap().is_none());
    frames
}

fn play_twice(a: &mut Animation) -> Vec<(Vec<u32>, u64, bool)> {
    let first = play(a);
    a.rewind().unwrap();
    assert_eq!(play(a), first);
    // Rewinding in the middle of a play starts over too.
    a.rewind().unwrap();
    assert!(a.next_frame().unwrap().is_some());
    a.rewind().unwrap();
    assert_eq!(play(a), first);
    first
}

#[test]
fn gif_disposal_and_transparency() {
    for (disposal, under) in [
        (0, [GREEN, GREEN]),
        (1, [GREEN, GREEN]),
        (2, [0, 0]),
        (3, [RED, RED]),
    ] {
        let mut dot = frame([3, 0, 1, 1], 0, &[3]);
        dot.delay = 20;
        let data = gif(
            (4, 1),
            Some(0),
            &[
                frame([0, 0, 4, 1], 1, &[1, 1, 1, 1]),
                frame([0, 0, 2, 1], disposal, &[2, 2]),
                dot,
            ],
        );
        let frames = play_twice(&mut animation(data));
        assert_eq!(frames[0], (vec![RED; 4], 50, true));
        assert_eq!(frames[1].0, [GREEN, GREEN, RED, RED]);
        let want = vec![under[0], under[1], RED, BLUE];
        assert_eq!(frames[2], (want, 200, disposal != 2), "{disposal}");
    }
}

#[test]
fn gif_transparent_interlaced_local_and_clipped() {
    // Rows arrive as 0, 4, 2, 1, 3.
    let mut tall = frame([0, 0, 1, 5], 1, &[1, 2, 3, 0, 1]);
    tall.interlaced = true;
    // Index 0 of the local palette is blue; 1 is transparent. The second column
    // lies outside the canvas, and so does everything below row 4.
    let mut local = frame([1, 3, 2, 4], 2, &[0, 3, 1, 3, 2, 3, 2, 3]);
    local.local = true;
    local.transparent = Some(1);
    let last = frame([9, 9, 1, 1], 0, &[1]);
    let mut a = animation(gif((2, 5), None, &[tall, local, last]));
    let frames = play_twice(&mut a);
    #[rustfmt::skip]
    let first = [RED, 0, BLACK, 0, BLUE, 0, RED, 0, GREEN, 0];
    assert_eq!(frames[0], (first.to_vec(), 50, false));
    let mut second = first;
    second[7] = BLUE;
    assert_eq!(frames[1].0, second);
    // Row 4 showed the transparent index; then the rectangle is cleared.
    let mut third = first;
    third[9] = 0;
    assert_eq!(frames[2].0, third);
}

#[test]
fn gif_loops_and_delays() {
    for (loops, want) in [
        (None, Some(1)),
        (Some(0), None),
        (Some(1), Some(2)),
        (Some(u16::MAX), Some(65536)),
    ] {
        let mut short = frame([0, 0, 1, 1], 0, &[1]);
        short.delay = 1;
        let mut none = frame([0, 0, 1, 1], 0, &[2]);
        none.delay = 0;
        let two = frame([0, 0, 1, 1], 0, &[3]);
        let mut long = frame([0, 0, 1, 1], 0, &[3]);
        long.delay = 2;
        let mut a = animation(gif((1, 1), loops, &[short, none, two, long]));
        assert_eq!(a.loops(), want);
        let delays: Vec<u64> = play(&mut a).iter().map(|f| f.1).collect();
        assert_eq!(delays, [100, 100, 50, 20]);
    }
}

#[test]
fn gif_truncation_ends_the_loop() {
    let data = gif(
        (2, 1),
        None,
        &[
            frame([0, 0, 2, 1], 0, &[1, 1]),
            frame([0, 0, 2, 1], 0, &[2, 2]),
        ],
    );
    // Without the trailer, the terminator and the end of the second frame.
    let mut a = animation(data[..data.len() - 4].to_vec());
    assert_eq!(play_twice(&mut a), [(vec![RED; 2], 50, true)]);
    // Damage in the first frame is an error, which ends the play.
    let mut bad = data.clone();
    let at = bad.iter().position(|&b| b == 0x2c).unwrap() + 10;
    assert_eq!(bad[at], 2); // the LZW code size
    bad[at] = 13;
    let mut a = animation(bad);
    assert!(a.next_frame().is_err());
    assert!(a.next_frame().unwrap().is_none());
}

#[test]
fn webp_blending_and_disposal() {
    let mut a = animation(WEBP.to_vec());
    assert_eq!((a.width(), a.height(), a.loops()), (4, 4, Some(3)));
    let frames = play_twice(&mut a);
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0], (vec![RED; 16], 50, true));
    let (pixels, delay, opaque) = &frames[1];
    assert_eq!((*delay, *opaque), (100, true));
    assert!(close(pixels[0], 0xff7f_8000), "{:08x}", pixels[0]);
    assert_eq!((pixels[2], pixels[10]), (RED, RED));
    let (pixels, delay, opaque) = &frames[2];
    assert_eq!((*delay, *opaque), (200, false));
    assert_eq!(pixels[..4], [0, 0, RED, RED]);
    assert_eq!(pixels[8..12], [RED, RED, BLUE, RED]);
    assert_eq!(pixels[12..], [RED, RED, RED, BLUE]);
}

fn close(p: u32, want: u32) -> bool {
    p.to_le_bytes()
        .iter()
        .zip(want.to_le_bytes())
        .all(|(&a, b)| a.abs_diff(b) <= 4)
}

/// False, with a note, if the library for `fixture` is not installed.
fn installed(fixture: &[u8]) -> bool {
    match decode_bytes(fixture) {
        Err(DecodeError::Unavailable(format, why)) if why.starts_with("cannot load") => {
            eprintln!("skipped: no {format} support here: {why}");
            false
        }
        _ => true,
    }
}

/// Opaque red, half-transparent green, opaque blue, played three times.
fn check_three(data: &[u8]) {
    let mut a = animation(data.to_vec());
    assert_eq!((a.width(), a.height(), a.loops()), (8, 8, Some(3)));
    let frames = play_twice(&mut a);
    let want = [
        (RED, 50, true),
        (0x8000_8000, 100, false),
        (BLUE, 200, true),
    ];
    assert_eq!(frames.len(), want.len());
    for ((pixels, delay, opaque), (color, ms, solid)) in frames.iter().zip(want) {
        assert_eq!((pixels.len(), *delay, *opaque), (64, ms, solid));
        assert!(pixels.iter().all(|&p| close(p, color)), "{:08x}", pixels[0]);
    }
}

#[test]
fn avif() {
    if installed(AVIF) {
        check_three(AVIF);
    }
}

#[test]
fn jxl() {
    if installed(JXL) {
        check_three(JXL);
    }
}

#[test]
fn stills_give_the_data_back() {
    let one = gif((1, 1), Some(0), &[frame([0, 0, 1, 1], 0, &[1])]);
    for data in [
        &one[..],
        AVIF_STILL,
        JXL_STILL,
        b"\x89PNG\r\n\x1a\n",
        b"junk",
        b"GIF89a",
        b"",
    ] {
        match open(data.to_vec(), 0) {
            Ok(Opened::Still(back)) => assert_eq!(back, data),
            Ok(Opened::Animation(_)) => panic!("animated"),
            Err(e) => panic!("{e:?}"),
        }
    }
}

#[test]
fn memory_limit() {
    let gif = gif(
        (4, 1),
        None,
        &[
            frame([0, 0, 4, 1], 0, &[1; 4]),
            frame([0, 0, 4, 1], 3, &[2; 4]),
        ],
    );
    for (data, enough) in [(&gif[..], 36), (WEBP, 192), (AVIF, 1536), (JXL, 2560)] {
        if !installed(data) {
            continue;
        }
        match open(data.to_vec(), 15) {
            Err(e) => {
                assert!(matches!(e.error, DecodeError::TooLarge), "{e:?}");
                assert_eq!(e.data, data);
            }
            Ok(_) => panic!("opened"),
        }
        assert!(play(&mut animation_within(data, enough * 2)).len() >= 2);
    }
    // AVIF and JPEG XL are charged for their libraries' memory too.
    for (data, per_pixel) in [(AVIF, 48), (JXL, 80)] {
        if installed(data) {
            let refused = open(data.to_vec(), 64 * per_pixel - 1);
            assert!(matches!(refused, Err(e) if matches!(e.error, DecodeError::TooLarge)));
        }
    }
    // The canvas fits, the first frame's indices do not, nor the saved pixels
    // of the second.
    assert!(animation_within(&gif, 19).next_frame().is_err());
    let mut a = animation_within(&gif, 35);
    assert!(a.next_frame().unwrap().is_some());
    assert!(matches!(a.next_frame(), Err(DecodeError::TooLarge)));
}

fn animation_within(data: &[u8], limit: usize) -> Animation {
    match open(data.to_vec(), limit) {
        Ok(Opened::Animation(a)) => a,
        _ => panic!("not opened within {limit}"),
    }
}

#[test]
fn animations_can_move_between_threads() {
    let mut a = animation(WEBP.to_vec());
    assert!(a.next_frame().unwrap().is_some());
    std::thread::spawn(move || assert_eq!(play(&mut a).len(), 2))
        .join()
        .unwrap();
}

/// Truncated and mutated files must neither crash nor hang.
#[test]
fn fuzz() {
    let gif = gif(
        (4, 4),
        Some(0),
        &[
            frame([0, 0, 4, 4], 1, &[1; 16]),
            frame([1, 1, 2, 2], 3, &[2; 4]),
            frame([0, 2, 3, 2], 2, &[3; 6]),
        ],
    );
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut random = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    for (name, seed) in [
        ("GIF", &gif[..]),
        ("WebP", WEBP),
        ("AVIF", AVIF),
        ("JXL", JXL),
    ] {
        if !installed(seed) {
            continue;
        }
        let start = Instant::now();
        let (mut rounds, mut opened, mut frames) = (0, 0, 0);
        while rounds < 4000 && start.elapsed() < Duration::from_secs(8) {
            let mut data = seed.to_vec();
            if rounds < seed.len() {
                data.truncate(rounds);
            } else {
                for _ in 0..1 + random(4) {
                    let at = random(data.len());
                    data[at] = random(256) as u8;
                }
            }
            rounds += 1;
            let Ok(Opened::Animation(mut a)) = open(data, 1 << 20) else {
                continue;
            };
            opened += 1;
            let len = (a.width() * a.height()) as usize;
            for _ in 0..2 {
                for _ in 0..16 {
                    let Ok(Some(f)) = a.next_frame() else { break };
                    assert_eq!(f.pixels.len(), len);
                    frames += 1;
                }
                if a.rewind().is_err() {
                    break;
                }
            }
        }
        eprintln!("fuzz {name}: {rounds} inputs, {opened} animations, {frames} frames");
    }
}

/// `clap`, `irot` and `imir` apply to every frame of a sequence, as they do to
/// the still image.
#[test]
fn avif_sequence_transforms() {
    if !installed(AVIF_TRANSFORMED) {
        return;
    }
    let mut a = animation(AVIF_TRANSFORMED.to_vec());
    assert_eq!((a.width(), a.height()), (4, 8));
    let frames = play_twice(&mut a);
    const WHITE: u32 = 0xffff_ffff;
    let want = [[WHITE, GREEN, BLUE, RED], [RED, BLUE, WHITE, GREEN]];
    assert_eq!(frames.len(), want.len());
    for ((pixels, ..), want) in frames.iter().zip(want) {
        // The centres of the four quarters.
        let got = [(1, 2), (3, 2), (1, 6), (3, 6)].map(|(x, y)| pixels[y * 4 + x]);
        assert!(
            got.iter().zip(want).all(|(&g, w)| close(g, w)),
            "{got:08x?}"
        );
    }
}

#[test]
fn first_frame_is_the_still_image() {
    let gif = gif(
        (4, 1),
        None,
        &[
            frame([1, 0, 2, 1], 2, &[1, 2]),
            frame([0, 0, 4, 1], 0, &[3; 4]),
        ],
    );
    for data in [&gif[..], WEBP, AVIF, JXL, AVIF_TRANSFORMED] {
        if !installed(data) {
            continue;
        }
        let still = decode_bytes(data).unwrap();
        let mut a = animation(data.to_vec());
        assert_eq!((a.width(), a.height()), (still.width, still.height));
        let first = a.next_frame().unwrap().unwrap();
        assert_eq!(first.pixels, still.pixels);
        assert_eq!(first.opaque, still.opaque);
    }
}

/// Playing GIF and WebP animations loads no optional library. Runs itself in a
/// new process, where no other test can have loaded them.
#[test]
fn gif_and_webp_animations_load_no_optional_library() {
    const NAME: &str = "decode::anim::tests::gif_and_webp_animations_load_no_optional_library";
    const CHILD: &str = "RIVVC_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        // A wrong name would run nothing and succeed.
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        return;
    }
    let gif = gif(
        (1, 1),
        None,
        &[frame([0, 0, 1, 1], 0, &[1]), frame([0, 0, 1, 1], 0, &[2])],
    );
    for data in [&gif[..], WEBP] {
        decode_bytes(data).unwrap();
        assert!(!play(&mut animation(data.to_vec())).is_empty());
    }
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    for name in ["librsvg", "libcairo", "libavif", "libjxl"] {
        assert!(!maps.contains(name), "{name} loaded");
    }
}

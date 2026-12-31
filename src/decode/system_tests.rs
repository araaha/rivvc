//! Tests for the formats whose libraries are loaded at run time. Each skips,
//! saying so, where its library is not installed.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use super::svg::MAX_DEFAULT_PIXELS;
use super::*;

#[path = "tests/system_fixtures.rs"]
mod fixtures;
use fixtures::*;

const RED: u32 = 0xffff_0000;
const GREEN: u32 = 0xff00_ff00;
const BLUE: u32 = 0xff00_00ff;
const WHITE: u32 = 0xffff_ffff;

/// False, with a note, if the library for `fixture` is not installed. Any other
/// failure to use it fails the test.
fn installed(fixture: &[u8]) -> bool {
    match decode_opened_bytes(fixture) {
        Err(DecodeError::Unavailable(format, why)) if why.starts_with("cannot load") => {
            eprintln!("skipped: no {format} support here: {why}");
            false
        }
        _ => true,
    }
}

fn decode(data: &[u8]) -> Image {
    decode_opened_bytes(data).unwrap()
}

/// Channels within a few steps, for lossy formats and conversions.
fn close(p: u32, want: u32) -> bool {
    p.to_le_bytes()
        .iter()
        .zip(want.to_le_bytes())
        .all(|(&a, b)| a.abs_diff(b) <= 4)
}

fn at(img: &Image, x: u32, y: u32) -> u32 {
    img.pixels[(y * img.width + x) as usize]
}

/// The pixels at the centres of the top left, top right, bottom left and bottom
/// right quarters.
fn quarters(img: &Image) -> [u32; 4] {
    let (w, h) = (img.width, img.height);
    [(1, 1), (3, 1), (1, 3), (3, 3)].map(|(x, y)| at(img, x * w / 4, y * h / 4))
}

fn assert_quarters(img: &Image, want: [u32; 4]) {
    let got = quarters(img);
    assert!(
        got.iter().zip(want).all(|(&g, w)| close(g, w)),
        "{got:08x?} instead of {want:08x?}"
    );
}

fn assert_quad(data: &[u8]) {
    let img = decode(data);
    assert_eq!((img.width, img.height, img.opaque), (16, 8, true));
    assert_quarters(&img, [RED, GREEN, BLUE, WHITE]);
}

fn assert_all(img: &Image, size: (u32, u32), opaque: bool, want: u32) {
    assert_eq!(
        (img.width, img.height, img.opaque),
        (size.0, size.1, opaque)
    );
    assert_eq!(img.pixels.len(), (size.0 * size.1) as usize);
    assert!(
        img.pixels.iter().all(|&p| close(p, want)),
        "{:08x} instead of {want:08x}",
        img.pixels[0]
    );
}

fn assert_gray(data: &[u8]) {
    let img = decode(data);
    assert_eq!((img.width, img.height, img.opaque), (16, 8, true));
    assert!(close(at(&img, 2, 4), 0xff32_3232), "{:08x}", at(&img, 2, 4));
    assert!(
        close(at(&img, 13, 4), 0xffc8_c8c8),
        "{:08x}",
        at(&img, 13, 4)
    );
}

#[test]
fn sniffing() {
    for data in [AVIF_QUAD, AVIF_ANIM] {
        assert_eq!(sniff(data), Some(Format::Avif));
    }
    for data in [JXL_QUAD, JXL_BOX] {
        assert_eq!(sniff(data), Some(Format::Jxl));
    }
    // A compatible brand is enough; the minor version is not a brand.
    let ftyp = |brands: &[u8; 12]| [b"\0\0\0\x14ftyp", &brands[..]].concat();
    assert_eq!(sniff(&ftyp(b"mif1\0\0\0\0avif")), Some(Format::Avif));
    assert_eq!(sniff(&ftyp(b"isomavifmp41")), None);
    assert_eq!(sniff(b"\0\0\0\x0cftypmif1\0\0\0\0avif"), None);
    for data in [
        &b"<svg/>"[..],
        b"\xef\xbb\xbf \n<?xml version='1.0'?>\n<!-- <html> -->\n<svg\nwidth='1'>",
        b"<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"a>b\" [\n<!-- ]> -->\n<!ENTITY a \"]>\">\n]>\n<svg>",
        b"<s:svg xmlns:s='http://www.w3.org/2000/svg'/>",
        SVG_QUAD,
    ] {
        assert!(sniff::is_svg(data), "{}", String::from_utf8_lossy(data));
    }
    for data in [
        &b""[..],
        b"<",
        b"<svg",
        b"<svgx/>",
        b"<:svg/>",
        b"<html><svg/></html>",
        b"text <svg/>",
        b"<!-- <svg/>",
        b"<?xml <svg/>",
        b"<!DOCTYPE [ <svg/>",
    ] {
        assert_eq!(sniff(data), None, "{}", String::from_utf8_lossy(data));
    }
    let mut late = b"<!--".to_vec();
    late.resize(200 << 10, b' ');
    late.extend(b"--><svg/>");
    assert_eq!(sniff(&late), None);
}

#[test]
fn sniffing_gzip() {
    if !installed(SVGZ_QUAD) {
        return;
    }
    assert_eq!(sniff(SVGZ_QUAD), Some(Format::Svg));
    assert_eq!(sniff(GZ_TEXT), None);
    assert!(matches!(
        SvgDocument::open(GZ_TEXT),
        Err(DecodeError::Corrupt(Format::Svg, _))
    ));
    for cut in [0, 3, 10, SVGZ_QUAD.len() / 2, SVGZ_QUAD.len() - 4] {
        assert!(SvgDocument::open(&SVGZ_QUAD[..cut]).is_err(), "cut {cut}");
    }
}

#[test]
fn gzip_bomb_is_bounded() {
    if !installed(SVGZ_QUAD) {
        return;
    }
    let out = gzip::inflate(SVGZ_QUAD, 7).unwrap();
    assert_eq!(
        (out.data.as_slice(), out.complete),
        (&b"<?xml v"[..], false)
    );
}

#[test]
fn avif_pixels() {
    if !installed(AVIF_QUAD) {
        return;
    }
    assert_quad(AVIF_QUAD);
    // The first frame of a sequence.
    assert_quad(AVIF_ANIM);
    for data in [AVIF_ALPHA, AVIF_PREMUL] {
        assert_all(&decode(data), (16, 8), false, 0x8064_3219);
    }
    for data in [AVIF_D10, AVIF_D12] {
        assert_all(&decode(data), (16, 8), true, 0xffc8_6432);
    }
    assert_gray(AVIF_GRAY);
}

/// `data` with the byte after the property type `kind` replaced.
fn patched(data: &[u8], kind: &[u8; 4], value: u8) -> Vec<u8> {
    let at = data.windows(4).position(|w| w == kind).unwrap();
    let mut out = data.to_vec();
    out[at + 4] = value;
    out
}

#[test]
fn avif_transforms() {
    if !installed(AVIF_QUAD) {
        return;
    }
    let (r, g, b, w) = (RED, GREEN, BLUE, WHITE);
    // Quarter turns anticlockwise.
    let turned = [[r, g, b, w], [g, w, r, b], [w, b, g, r], [b, r, w, g]];
    for (angle, want) in turned.into_iter().enumerate() {
        let img = decode(&patched(AVIF_IROT, b"irot", angle as u8));
        let size = if angle % 2 == 0 { (16, 8) } else { (8, 16) };
        assert_eq!((img.width, img.height), size);
        assert_quarters(&img, want);
        // Rotation comes first, then the mirror.
        for axis in 0..2 {
            let data = patched(AVIF_BOTH, b"irot", angle as u8);
            let img = decode(&patched(&data, b"imir", axis));
            assert_eq!((img.width, img.height), size);
            let [tl, tr, bl, br] = want;
            let flipped = if axis == 0 {
                [bl, br, tl, tr]
            } else {
                [tr, tl, br, bl]
            };
            assert_quarters(&img, flipped);
        }
    }
    assert_quarters(&decode(AVIF_IMIR), [b, w, r, g]);
    let cropped = decode(AVIF_CLAP);
    assert_eq!((cropped.width, cropped.height), (4, 4));
    assert_quarters(&cropped, [r, g, b, w]);
}

#[test]
fn jxl_pixels() {
    if !installed(JXL_QUAD) {
        return;
    }
    assert_quad(JXL_QUAD);
    assert_quad(JXL_BOX);
    assert_quad(JXL_ANIM);
    for data in [JXL_ALPHA, JXL_PREMUL] {
        assert_all(&decode(data), (16, 8), false, 0x8064_3219);
    }
    // Colours above their alpha in a file that says it is premultiplied.
    assert_all(&decode(JXL_OVERBRIGHT), (16, 8), false, 0x8080_6432);
    assert_all(&decode(JXL_DEEP), (16, 8), true, 0xffc8_6432);
    assert_all(&decode(JXL_LOSSY), (16, 8), true, 0xffc8_6432);
    assert_gray(JXL_GRAY);
    assert_gray(JXL_GRAYLOSSY);
    // EXIF orientations 5 and 6 of the same 16x8 picture.
    for (data, want) in [
        (JXL_O5, [RED, BLUE, GREEN, WHITE]),
        (JXL_O6, [BLUE, RED, WHITE, GREEN]),
    ] {
        let img = decode(data);
        assert_eq!((img.width, img.height), (8, 16));
        assert_quarters(&img, want);
    }
}

#[test]
fn svg_pixels_and_sizes() {
    if !installed(SVG_QUAD) {
        return;
    }
    for data in [SVG_QUAD, SVGZ_QUAD] {
        let img = decode(data);
        assert_eq!((img.width, img.height, img.opaque), (16, 8, true));
        assert_eq!(quarters(&img), [RED, BLUE, RED, BLUE]);
    }
    let document = SvgDocument::open(SVG_QUAD).unwrap();
    assert_eq!(document.intrinsic_size(), (16.0, 8.0));
    let large = document.render(160, 80).unwrap();
    assert_eq!(quarters(&large), [RED, BLUE, RED, BLUE]);
    // Sharp: no blend at the edge.
    assert_eq!((at(&large, 79, 40), at(&large, 80, 40)), (RED, BLUE));
    // A different aspect ratio centres the document.
    let tall = document.render(16, 16).unwrap();
    assert_eq!(
        (at(&tall, 4, 1), at(&tall, 4, 8), tall.opaque),
        (0, RED, false)
    );
    let part = document.render_region(160, 80, 70, 10, 20, 30).unwrap();
    assert_eq!((part.width, part.height), (20, 30));
    assert_eq!((at(&part, 9, 0), at(&part, 10, 29)), (RED, BLUE));
    let deep = document
        .render_region(1 << 20, 1 << 19, (1 << 19) - 5, 1000, 10, 1)
        .unwrap();
    assert_eq!((at(&deep, 4, 0), at(&deep, 5, 0)), (RED, BLUE));
}

fn svg(attributes: &str, body: &str) -> Vec<u8> {
    format!("<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' {attributes}>{body}</svg>")
        .into_bytes()
}

#[test]
fn svg_without_a_plain_size() {
    if !installed(SVG_QUAD) {
        return;
    }
    let size = |attributes: &str| {
        SvgDocument::open(&svg(attributes, ""))
            .unwrap()
            .default_size()
    };
    assert_eq!(size("viewBox='0 0 30 20'"), (30, 20));
    assert_eq!(size("width='60' viewBox='0 0 30 20'"), (60, 40));
    assert_eq!(size("height='10' viewBox='0 0 30 20'"), (15, 10));
    assert_eq!(size(""), (512, 512));
    assert_eq!(size("width='100%' height='100%'"), (512, 512));
    assert_eq!(size("width='1in' height='0.5in'"), (96, 48));
    assert_eq!(size("width='0.2' height='0.2'"), (1, 1));
    assert_eq!(size("width='1000000' height='10'"), (32767, 1));
    assert_eq!(size("width='100000' height='100000'"), (4096, 4096));
    let (w, h) = size("width='8000' height='4000'");
    assert!(w as usize * h as usize <= MAX_DEFAULT_PIXELS && w.abs_diff(2 * h) <= 1);

    let document = SvgDocument::open(SVG_QUAD).unwrap();
    for (w, h) in [(0, 1), (1, 0)] {
        assert!(document.render(w, h).is_err());
    }
    for (w, h) in [(32768, 1), (10000, 10000), (u32::MAX, u32::MAX)] {
        assert!(matches!(document.render(w, h), Err(DecodeError::TooLarge)));
    }
    assert!(document.render_region(u32::MAX, 8, 0, 0, 1, 1).is_err());
}

#[test]
fn svg_hostile_documents() {
    if !installed(SVG_QUAD) {
        return;
    }
    for data in [
        &b"<svg>"[..],
        b"<svg xmlns='http://www.w3.org/2000/svg'><rect></svg>",
        b"<svg xmlns='http://www.w3.org/2000/svg'>\0\xff</svg>",
    ] {
        assert!(decode_opened_bytes(data).is_err());
    }
    // Billion laughs.
    let mut bomb = String::from("<!DOCTYPE svg [<!ENTITY a0 'aaaaaaaaaa'>");
    for i in 1..10 {
        let inner = format!("&a{};", i - 1).repeat(10);
        bomb += &format!("<!ENTITY a{i} '{inner}'>");
    }
    bomb += "]><svg xmlns='http://www.w3.org/2000/svg'><text>&a9;</text></svg>";
    assert!(decode_opened_bytes(bomb.as_bytes()).is_err());
    // A tree of references that would draw 10^10 shapes.
    let mut uses = String::from("<g id='u0'><rect width='1' height='1'/></g>");
    for i in 1..=10 {
        let inner = format!("<use href='#u{}'/>", i - 1).repeat(10);
        uses += &format!("<g id='u{i}'>{inner}</g>");
    }
    let data = svg(
        "width='8' height='8'",
        &format!("<defs>{uses}</defs><use href='#u10'/>"),
    );
    assert!(decode_opened_bytes(&data).is_err());
}

#[test]
fn svg_slow_documents_are_stopped() {
    if !installed(SVG_QUAD) || !svg::can_interrupt() {
        return;
    }
    // Some seconds of filtering at 500x500, element by element.
    let shapes = "<rect width='500' height='500' filter='url(#f)'/>".repeat(40);
    let data = svg(
        "width='500' height='500'",
        &format!(
            "<filter id='f'><feTurbulence baseFrequency='0.1' numOctaves='4'/></filter>{shapes}"
        ),
    );
    let why = |result: Result<Image, DecodeError>| match result {
        Err(DecodeError::Unsupported(Format::Svg, why)) => why,
        other => panic!("not stopped: {:?}", other.map(|i| (i.width, i.height))),
    };
    let start = Instant::now();
    let mut document = SvgDocument::open(&data).unwrap();
    document.deadline = Duration::from_millis(50);
    assert_eq!(why(document.render(500, 500)), "rendering takes too long");
    // The next rendering starts afresh.
    document.deadline = Duration::from_secs(60);
    assert!(document.render(2, 2).is_ok());

    let canceller = document.canceller();
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(50));
            canceller.cancel();
        });
        assert_eq!(why(document.render(500, 500)), "rendering was cancelled");
    });
    assert_eq!(why(document.render(2, 2)), "rendering was cancelled");
    // Generous: one whole rendering takes about as long.
    assert!(start.elapsed() < Duration::from_secs(4));
}

const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = (0..3).fold(0, |n, i| n << 8 | u32::from(*chunk.get(i).unwrap_or(&0)));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                BASE64[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// Nothing outside the document may be read: local files, by absolute or
/// relative reference, must have no effect, while data: URIs work.
#[test]
fn svg_loads_no_external_resources() {
    if !installed(SVG_QUAD) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("rivvc-svg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let red_svg = svg(
        "width='8' height='8'",
        "<rect width='8' height='8' fill='red'/>",
    );
    let style = "rect { fill: red !important }";
    let fragment = "<rect xmlns='http://www.w3.org/2000/svg' width='8' height='8' fill='red'/>";
    // A valid 16x8 opaque PNG.
    let png = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 0,
        3, 1, 1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    for (name, content) in [
        ("red.png", &png[..]),
        ("red.svg", &red_svg),
        ("red.css", style.as_bytes()),
        ("red.xml", fragment.as_bytes()),
    ] {
        std::fs::write(dir.join(name), content).unwrap();
    }
    // The same files relative to the working directory.
    let up = "../".repeat(std::env::current_dir().unwrap().components().count() - 1);
    let relative = format!("{up}{}", dir.strip_prefix("/").unwrap().display());
    assert!(Path::new(&relative).join("red.png").exists());
    let absolute = dir.display().to_string();

    let size = "width='8' height='8'";
    let image = |href: &str| {
        svg(
            size,
            &format!(
                "<image width='8' height='8' preserveAspectRatio='none' xlink:href='{href}'/>"
            ),
        )
    };
    let white = "<rect width='8' height='8' fill='white'/>";
    for base in [format!("file://{absolute}"), absolute, relative] {
        for file in ["red.png", "red.svg"] {
            let got = decode(&image(&format!("{base}/{file}")));
            assert!(got.pixels.iter().all(|&p| p == 0), "{base}/{file} loaded");
        }
        let used = svg(size, &format!("<use xlink:href='{base}/red.svg#r'/>"));
        assert!(decode(&used).pixels.iter().all(|&p| p == 0));
        let mut sheet =
            format!("<?xml-stylesheet type='text/css' href='{base}/red.css'?>").into_bytes();
        sheet.extend(svg(size, white));
        assert_all(&decode(&sheet), (8, 8), true, WHITE);
        let import = svg(
            size,
            &format!("<style>@import url('{base}/red.css');</style>{white}"),
        );
        assert_all(&decode(&import), (8, 8), true, WHITE);
        let include = svg(
            &format!("{size} xmlns:xi='http://www.w3.org/2001/XInclude'"),
            &format!("<xi:include href='{base}/red.xml'/>"),
        );
        // Refusing the whole document is as good.
        if let Ok(got) = decode_opened_bytes(&include) {
            assert!(got.pixels.iter().all(|&p| p == 0), "XInclude from {base}");
        }
        let mut entity =
            format!("<!DOCTYPE svg [<!ENTITY e SYSTEM '{base}/red.xml'>]>").into_bytes();
        entity.extend(svg(size, "&e;"));
        if let Ok(got) = decode_opened_bytes(&entity) {
            assert!(got.pixels.iter().all(|&p| p == 0), "entity from {base}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();

    for (kind, content) in [("image/png", &png[..]), ("image/svg+xml", &red_svg)] {
        let got = decode(&image(&format!("data:{kind};base64,{}", base64(content))));
        assert_all(&got, (8, 8), true, RED);
    }
    let sheet = format!(
        "<style>@import url('data:text/css;base64,{}');</style>{white}",
        base64(style.as_bytes())
    );
    assert_all(&decode(&svg(size, &sheet)), (8, 8), true, RED);
}

/// Truncations and random damage must end in an image or an error.
#[test]
fn damaged_files_are_not_a_panic() {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut random = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let groups: [(&str, &[&[u8]]); 4] = [
        (
            "AVIF",
            &[
                AVIF_QUAD, AVIF_ALPHA, AVIF_BOTH, AVIF_CLAP, AVIF_D10, AVIF_GRAY, AVIF_ANIM,
            ],
        ),
        (
            "JXL",
            &[
                JXL_QUAD, JXL_BOX, JXL_LOSSY, JXL_ALPHA, JXL_GRAY, JXL_O6, JXL_ANIM,
            ],
        ),
        ("SVG", &[SVG_QUAD]),
        ("SVGZ", &[SVGZ_QUAD]),
    ];
    for (name, files) in groups {
        if !installed(files[0]) {
            continue;
        }
        let (mut runs, mut decoded) = (0, 0);
        let mut run = |data: &[u8]| {
            runs += 1;
            if let Ok(img) = decode_opened_bytes(data) {
                decoded += 1;
                assert_eq!(img.pixels.len(), img.width as usize * img.height as usize);
            }
        };
        for file in files {
            for cut in 0..file.len() {
                run(&file[..cut]);
            }
            for _ in 0..300 {
                let mut bad = file.to_vec();
                for _ in 0..1 + random(6) {
                    let at = random(bad.len());
                    bad[at] = random(256) as u8;
                }
                run(&bad);
            }
        }
        println!("fuzz {name}: {runs} inputs, {decoded} still decoded");
    }
}

#[test]
fn probing_reads_headers_only() {
    let size = |data| dimensions(data);
    if installed(AVIF_QUAD) {
        assert_eq!(size(AVIF_QUAD), Some((16, 8)));
        // As stored: the decoded image is turned.
        let stored = size(AVIF_IROT).unwrap();
        let img = decode(AVIF_IROT);
        assert_eq!(stored, (img.height, img.width));
        let peak = |data| probe(data).unwrap().peak_bytes;
        assert_eq!(peak(AVIF_QUAD), 16 * 8 * 32);
        assert!(peak(AVIF_D10) > 4 * peak(AVIF_GRAY) / 3);
        assert_eq!(size(&AVIF_QUAD[..40]), None);
    }
    if installed(JXL_QUAD) {
        assert_eq!(size(JXL_QUAD), Some((16, 8)));
        // Upright already.
        assert_eq!(size(JXL_O6), Some((8, 16)));
        assert_eq!(probe(JXL_BOX).unwrap().peak_bytes, 16 * 8 * 64);
        assert_eq!(size(&JXL_QUAD[..3]), None);
    }
    assert_eq!(probe(SVG_QUAD), None);
}

#[test]
fn thumbnail_decodes_give_the_same_pixels() {
    for data in [AVIF_BOTH, AVIF_CLAP, AVIF_ALPHA, JXL_ALPHA, JXL_O6] {
        if installed(data) {
            assert_eq!(decode_bytes_thumb(data, 4).unwrap(), decode(data));
        }
    }
}

/// Thumbnail decodes start no threads, however many run at once, and others
/// share the cores. Runs itself in a new process, to count only its own.
#[test]
fn threads_stay_bounded() {
    const NAME: &str = "decode::system_tests::threads_stay_bounded";
    const CHILD: &str = "RIVVC_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--quiet", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    const CALLERS: usize = 8;
    let cores = threads::cores();
    // A joined thread can stay listed for a while under load, after its share
    // has been given back, so those that are exiting are not counted.
    let count = || {
        const PF_EXITING: u64 = 4;
        let tasks = std::fs::read_dir("/proc/self/task").unwrap();
        tasks
            .filter(|task| {
                let stat = task.as_ref().unwrap().path().join("stat");
                // Unreadable once the thread is gone.
                std::fs::read_to_string(stat).is_ok_and(|stat| {
                    // The flags are the seventh field after the name.
                    let fields = stat.rsplit_once(')').unwrap().1;
                    let flags = fields.split_whitespace().nth(6).unwrap();
                    flags.parse::<u64>().unwrap() & PF_EXITING == 0
                })
            })
            .count()
    };
    // The most threads there are while `callers` decode `data` over and over.
    let most = |data: &[u8], callers: usize, decode: &(dyn Fn(&[u8]) + Sync)| {
        thread::scope(|scope| {
            let running: Vec<_> = (0..callers)
                .map(|_| scope.spawn(|| (0..100).for_each(|_| decode(data))))
                .collect();
            let mut most = 0;
            while !running.iter().all(|r| r.is_finished()) {
                most = most.max(count());
            }
            most
        })
    };
    let thumb = |data: &[u8]| drop(decode_bytes_thumb(data, 4).unwrap());
    let full = |data: &[u8]| drop(decode_opened_bytes(data).unwrap());
    for data in [AVIF_QUAD, JXL_QUAD] {
        if !installed(data) {
            continue;
        }
        let before = count();
        let thumbs = most(data, CALLERS, &thumb);
        let alone = most(data, 1, &full);
        let together = most(data, CALLERS, &full);
        let format = sniff(data).unwrap();
        println!(
            "{format}: {before} threads before; {thumbs} thumbnailing, {alone} for one decode, {together} for {CALLERS}"
        );
        assert!(thumbs <= before + CALLERS);
        // Each takes the cores divided by those running when it starts.
        let shares: usize = (1..=CALLERS).map(|n| (cores / n).max(1)).sum();
        // libavif has as many again for converting the colours.
        let pools = if format == Format::Avif { 2 } else { 1 };
        assert!(together <= before + CALLERS + pools * shares);
        if cores > 2 {
            assert!(alone > before + 2);
        }
    }
}

/// The libraries are only loaded when their format is met. Runs itself in a new
/// process, where no other test can have loaded them.
#[test]
fn common_formats_load_no_optional_library() {
    const NAME: &str = "decode::system_tests::common_formats_load_no_optional_library";
    const CHILD: &str = "RIVVC_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--quiet"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    // libz is not listed: libpng links it.
    let loaded = || {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        ["librsvg", "libcairo", "libavif", "libjxl"].map(|name| maps.contains(name))
    };
    let png = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 0,
        3, 1, 1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    assert_eq!(decode(&png).pixels, [RED]);
    // Enough of a JPEG to reach its decoder.
    assert!(decode_opened_bytes(b"\xff\xd8\xff\xd9").is_err());
    assert_eq!(loaded(), [false; 4]);
    // And the check does notice them.
    if installed(AVIF_QUAD) && decode_opened_bytes(AVIF_QUAD).is_ok() {
        assert!(loaded()[2]);
    }
}

#[test]
fn svg_is_rendered_only_when_asked_for() {
    for data in [SVG_QUAD, SVGZ_QUAD] {
        assert!(is_svg(data));
        assert!(matches!(
            decode_bytes(data),
            Err(DecodeError::OnDemand(Format::Svg))
        ));
        assert!(matches!(
            decode_bytes_thumb(data, 320),
            Err(DecodeError::OnDemand(Format::Svg))
        ));
    }
    assert!(!is_svg(GZ_TEXT) && !is_svg(JXL_QUAD) && !is_svg(b"<html/>"));

    let dir = std::env::temp_dir().join(format!("rivvc-on-demand-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Longer than the part that is read to recognise it.
    let mut long = SVG_QUAD.to_vec();
    long.resize(1 << 20, b' ');
    for (name, data, want) in [
        ("plain", SVG_QUAD, true),
        ("gzipped", SVGZ_QUAD, true),
        ("long", &long, true),
        ("other", GZ_TEXT, false),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, data).unwrap();
        assert_eq!(is_svg_file(&path).unwrap(), want, "{name}");
        if want {
            assert!(matches!(decode_file(&path), Err(DecodeError::OnDemand(_))));
        }
    }
    if installed(SVG_QUAD) {
        let img = decode_opened_file(&dir.join("gzipped")).unwrap();
        assert_eq!((img.width, img.height), (16, 8));
    }
    assert!(matches!(
        is_svg_file(Path::new("/dev/zero")),
        Err(DecodeError::NotRegularFile)
    ));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn svgz_with_a_header_longer_than_the_scan_is_recognised() {
    if !installed(SVGZ_QUAD) {
        return;
    }
    // With a file name, which has no length limit.
    let padded = |gz: &[u8]| {
        assert_eq!(gz[3], 0, "no optional fields yet");
        let mut out = gz[..10].to_vec();
        out[3] = 8;
        out.resize(10 + 2 * sniff::SVG_SCAN, b'a');
        out.push(0);
        out.extend(&gz[10..]);
        out
    };
    let path = std::env::temp_dir().join(format!("rivvc-padded-{}", std::process::id()));
    for (data, want) in [(padded(SVGZ_QUAD), true), (padded(GZ_TEXT), false)] {
        std::fs::write(&path, &data).unwrap();
        assert_eq!(is_svg(&data), want);
        assert_eq!(is_svg_file(&path).unwrap(), want);
        let refused = matches!(decode_bytes(&data), Err(DecodeError::OnDemand(_)));
        assert_eq!(refused, want);
    }
    std::fs::remove_file(&path).unwrap();
}

/// Memory is set aside going by the probe, so whatever decodes must have been
/// probed, at no less than the size it comes out at.
#[test]
fn probing_damaged_avif_and_jxl_never_understates() {
    let fixtures = [
        AVIF_QUAD, AVIF_IROT, AVIF_CLAP, AVIF_ALPHA, AVIF_D10, AVIF_ANIM, JXL_QUAD, JXL_BOX,
        JXL_ALPHA, JXL_DEEP, JXL_O6, JXL_ANIM,
    ];
    let mut seed = 0x1234_5678_u32;
    let mut random = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize % n
    };
    let check = |data: &[u8], what: &str| {
        let probed = probe(data);
        if let Some(p) = probed {
            let pixels = u64::from(p.width) * u64::from(p.height);
            assert!(pixels > 0 && pixels <= MAX_PIXELS as u64, "{what}: {p:?}");
            assert!(p.peak_bytes >= pixels * 4, "{what}: {p:?}");
        }
        // Damaged sizes may be large; those are not worth decoding here.
        let large = probed.is_some_and(|p| u64::from(p.width) * u64::from(p.height) > 1 << 22);
        if !large && let Ok(img) = decode_bytes(data) {
            let p = probed.unwrap_or_else(|| panic!("{what}: decodes unprobed"));
            assert!(
                img.pixels.len() as u64 <= u64::from(p.width) * u64::from(p.height),
                "{what}: {}x{} from {p:?}",
                img.width,
                img.height
            );
        }
    };
    for (n, data) in fixtures.into_iter().enumerate() {
        if !installed(data) {
            continue;
        }
        for len in 0..=data.len() {
            check(&data[..len], &format!("fixture {n} cut to {len}"));
        }
        for round in 0..1500 {
            let mut bad = data.to_vec();
            for _ in 0..1 + random(4) {
                let at = random(bad.len());
                bad[at] = random(256) as u8;
            }
            check(&bad, &format!("fixture {n} damaged, round {round}"));
        }
    }
    // Nothing but a signature, then noise.
    for head in [&AVIF_QUAD[..32], b"\xff\x0a", &JXL_BOX[..12]] {
        for _ in 0..500 {
            let mut data = head.to_vec();
            data.extend((0..random(300)).map(|_| random(256) as u8));
            check(&data, "noise");
        }
    }
}

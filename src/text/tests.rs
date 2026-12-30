use super::*;

/// A renderer for the system's monospace font, or `None` if it has none.
pub(crate) fn renderer() -> Option<TextRenderer> {
    match TextRenderer::with_cache_dir("monospace", DEFAULT_SIZE, None) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("skipping: no monospace font: {e}");
            None
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rivvc-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn renderer_is_send() {
    fn send<T: Send>() {}
    send::<TextRenderer>();
}

#[test]
fn blending() {
    assert_eq!(premultiply(0x80ff_0000, 255), 0x8080_0000);
    assert_eq!(over(0x8080_0000, 0xff00_00ff), 0xff80_007f);
    assert_eq!(over(0, 0x1234_5678), 0x1234_5678);
}

#[test]
fn canvas_clips_to_the_buffer() {
    let mut buf = vec![0; 10];
    let mut canvas = Canvas::new(&mut buf, 4, 100, 4);
    assert_eq!(canvas.height(), 2);
    canvas.fill(i64::MIN, -5, i64::MAX, i64::MAX, 0xffff_ffff);
    canvas.fill(2, 0, i64::MAX, 1, 0xff00_0000);
    assert_eq!(buf[8..], [0, 0]);
    for (w, h, stride) in [(0, 0, 0), (5, 5, 0), (u32::MAX, u32::MAX, u32::MAX)] {
        Canvas::new(&mut buf, w, h, stride).fill(0, 0, 100, 100, !0);
        Canvas::new(&mut [], w, h, stride).fill(0, 0, 100, 100, !0);
    }
}

#[test]
fn cache_round_trip() {
    let temp = TempDir::new("cache");
    let dir = temp.0.join("sub");
    // Not UTF-8, as a path may be.
    let font = temp.0.join(OsStr::from_bytes(b"font-\xff.ttf"));
    fs::write(&font, b"not a font").unwrap();
    let found = fontconfig::Match {
        path: font.clone(),
        index: 0x10002,
        fallback: false,
    };
    let file = cache_file(&dir, "Some Family");
    write_cache(&dir, &file, "Some Family", &found).unwrap();
    assert_eq!(
        read_cache(&file, "Some Family"),
        Some((font.clone(), 0x10002))
    );
    assert_eq!(read_cache(&file, "Other"), None);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

    let good = fs::read(&file).unwrap();
    for len in 0..good.len() {
        fs::write(&file, &good[..len]).unwrap();
        assert_eq!(read_cache(&file, "Some Family"), None);
    }
    fs::write(&file, &good).unwrap();
    fs::remove_file(&font).unwrap();
    assert_eq!(read_cache(&file, "Some Family"), None);
}

#[test]
fn old_fallbacks_expire() {
    let temp = TempDir::new("fallback");
    let font = temp.0.join("font");
    fs::write(&font, b"x").unwrap();
    let found = fontconfig::Match {
        path: font,
        index: 0,
        fallback: true,
    };
    let file = cache_file(&temp.0, "x");
    write_cache(&temp.0, &file, "x", &found).unwrap();
    assert!(read_cache(&file, "x").is_some());
    let old = SystemTime::now() - FALLBACK_TTL * 2;
    let handle = fs::File::options().write(true).open(&file).unwrap();
    handle.set_modified(old).unwrap();
    assert!(read_cache(&file, "x").is_none());
}

#[test]
fn lookup_fills_the_cache_and_recovers_from_a_bad_one() {
    if renderer().is_none() {
        return;
    }
    let temp = TempDir::new("lookup");
    let family = "no such family 7f3a";
    let file = cache_file(&temp.0, family);
    let open = || TextRenderer::with_cache_dir(family, 14.0, Some(&temp.0));
    assert!(open().is_ok());
    let (font, _) = read_cache(&file, family).unwrap();
    fs::write(&file, b"garbage").unwrap();
    assert!(open().is_ok());
    assert!(read_cache(&file, family).is_some());
    assert!(TextRenderer::new(font.to_str().unwrap(), 14.0).is_ok());
}

#[test]
fn bad_fonts_are_errors() {
    let missing = TextRenderer::new("/nonexistent/font.ttf", 14.0);
    assert!(matches!(missing, Err(Error::Font(..))));
    assert!(matches!(
        TextRenderer::new("/dev/null", 14.0),
        Err(Error::Font(..))
    ));
}

#[test]
fn truncation() {
    let Some(mut r) = renderer() else { return };
    let px = r.px(1.25);
    let long = "a-rather-long-file-name-ünï-日本.png";
    let full = r.measure(long, px);
    assert_eq!(r.truncate(long, px, full, Keep::Start), long);
    for max in [0, 1, 10, 40, full / 2, full - 1] {
        for keep in [Keep::Start, Keep::End] {
            let cut = r.truncate(long, px, max, keep);
            assert!(r.measure(&cut, px) <= max);
            if !cut.is_empty() {
                assert!(match keep {
                    Keep::Start => cut.ends_with(ELLIPSIS),
                    Keep::End => cut.starts_with(ELLIPSIS),
                });
            }
        }
    }
}

#[test]
fn control_characters_are_shown() {
    let Some(mut r) = renderer() else { return };
    assert_eq!(r.measure("a\n\t\0\u{202e}b", 14), r.measure("a????b", 14));
}

#[test]
fn drawing_stays_inside_the_clip() {
    let Some(mut r) = renderer() else { return };
    let mut buf = vec![0; 100 * 30];
    let mut canvas = Canvas::new(&mut buf, 100, 30, 100);
    r.draw(
        &mut canvas,
        -7,
        20,
        "WWWWWWWWWWWWWWWWWWWW",
        20,
        !0,
        (10, 50),
    );
    for (i, &p) in buf.iter().enumerate() {
        assert!(p == 0 || (10..50).contains(&(i % 100)));
    }
    assert!(buf.iter().any(|&p| p != 0));
    for (x, y) in [(i64::MAX / 2, 0), (-1000, -1000), (0, 1000)] {
        let mut canvas = Canvas::new(&mut buf, 100, 30, 100);
        r.draw(&mut canvas, x, y, "W\n", u32::MAX, !0, (0, 100));
    }
}

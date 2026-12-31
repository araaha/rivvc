use super::fallback::{MAX_CHARS, State};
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
        Some((font.clone(), 0x10002, false))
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

/// Whether a cache entry is still read after `FALLBACK_TTL`.
fn survives_expiry(family: &str, fallback: bool) -> bool {
    let temp = TempDir::new(&format!("expiry-{family}-{fallback}"));
    let font = temp.0.join("font");
    fs::write(&font, b"x").unwrap();
    let found = fontconfig::Match {
        path: font,
        index: 0,
        fallback,
    };
    let file = cache_file(&temp.0, family);
    write_cache(&temp.0, &file, family, &found).unwrap();
    assert!(read_cache(&file, family).is_some());
    let old = SystemTime::now() - FALLBACK_TTL * 2;
    let handle = fs::File::options().write(true).open(&file).unwrap();
    handle.set_modified(old).unwrap();
    read_cache(&file, family).is_some()
}

#[test]
fn old_fallbacks_and_generic_families_expire() {
    assert!(!survives_expiry("x", true));
    for generic in ["monospace", "Sans", "SANS-SERIF", "serif"] {
        assert!(!survives_expiry(generic, false));
    }
    assert!(survives_expiry("x", false));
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
    assert!(open().unwrap().is_fallback());
    let (font, _, _) = read_cache(&file, family).unwrap();
    // From the cache.
    assert!(open().unwrap().is_fallback());
    fs::write(&file, b"garbage").unwrap();
    assert!(open().is_ok());
    assert!(read_cache(&file, family).is_some());
    let direct = TextRenderer::new(font.to_str().unwrap(), 14.0).unwrap();
    assert!(!direct.is_fallback());
}

#[test]
fn font_paths() {
    let home = || Some(OsString::from("/h"));
    let path = |family| font_path(family, home()).unwrap();
    assert_eq!(path("~/a.ttf"), Some("/h/a.ttf".into()));
    assert_eq!(path("~//a.ttf"), Some("/h/a.ttf".into()));
    assert_eq!(path("/a.ttf"), Some("/a.ttf".into()));
    assert_eq!(path("Some Family"), None);
    for bad in ["a/b.ttf", "./a.ttf", "~user/a.ttf"] {
        assert!(matches!(font_path(bad, home()), Err(Error::Lookup(_))));
    }
    assert!(font_path("~/a.ttf", None).is_err());
}

fn fifo(path: &Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the name is NUL-terminated.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

#[test]
fn fifos_do_not_block() {
    let temp = TempDir::new("fifo");
    let pipe = temp.0.join("pipe");
    fifo(&pipe);
    assert!(matches!(
        TextRenderer::from_file(&pipe, 0, 14.0),
        Err(Error::Font(..))
    ));
    assert_eq!(read_cache(&pipe, "x"), None);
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

/// The state of the process that only a fallback lookup may change.
fn resources() -> (usize, usize, bool) {
    let count = |dir| fs::read_dir(dir).unwrap().count();
    let maps = fs::read_to_string("/proc/self/maps").unwrap();
    (
        count("/proc/self/task"),
        count("/proc/self/fd"),
        maps.contains("libfontconfig"),
    )
}

/// Runs in a process of its own, as other tests load fontconfig and start
/// threads.
#[test]
fn covered_text_needs_no_fallback_machinery() {
    const FONT: &str = "RIVVC_TEST_FONT";
    if let Some(font) = std::env::var_os(FONT) {
        let before = resources();
        assert!(!before.2);
        let mut r = TextRenderer::from_file(Path::new(&font), 0, DEFAULT_SIZE).unwrap();
        r.prewarm();
        let mut buf = vec![0; 200 * 30];
        let mut canvas = Canvas::new(&mut buf, 200, 30, 200);
        let px = r.px(1.0);
        r.metrics(px);
        r.truncate("covered-name.png", px, 40, Keep::End);
        r.draw(&mut canvas, 0, 20, "abc 123\n", px, !0, (0, 200));
        assert!(!r.process());
        assert_eq!(r.fd(), None);
        assert_eq!(resources(), before);
        return;
    }
    if renderer().is_none() {
        return;
    }
    let Ok(found) = fontconfig::find("monospace") else {
        return;
    };
    let test = "text::tests::covered_text_needs_no_fallback_machinery";
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--test-threads=1", "--quiet"])
        .env(FONT, found.path)
        .status()
        .unwrap();
    assert!(status.success());
}

/// Waits for the lookups in progress, and returns whether text changed.
fn settle(r: &mut TextRenderer) -> bool {
    let mut changed = false;
    while r.others.chars.values().any(|&s| s == State::Pending) {
        let mut fds = libc::pollfd {
            fd: r.fd().expect("a lookup without a descriptor"),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut fds, 1, 60_000) };
        assert_eq!(n, 1, "no answer from fontconfig");
        changed |= r.process();
    }
    changed
}

/// A character the monospace font lacks and another installed font has.
fn foreign(r: &TextRenderer) -> Option<char> {
    let chars: Vec<char> = "中あ한اשกअ".chars().filter(|&c| !r.face.has(c)).collect();
    let found = fontconfig::Sorted::load()?.find(&chars);
    let c = found.iter().find(|(_, font)| font.is_some()).map(|f| f.0);
    if c.is_none() {
        eprintln!("skipping: no fallback font for any of the test characters");
    }
    c
}

#[test]
fn missing_glyphs_come_from_another_font() {
    let Some(mut r) = renderer() else { return };
    let Some(c) = foreign(&r) else { return };
    let px = r.px(2.0);
    let text = format!("a{c}b");
    let boxed = r.measure(&text, px);
    assert!(r.fd().is_some());
    assert_eq!(r.glyphs[&(c, px)].face, 0);
    // Until it is taken in, the box stays.
    assert_eq!(r.measure(&text, px), boxed);
    assert!(settle(&mut r));
    assert!(!r.process());

    let width = r.measure(&text, px);
    let glyph = &r.glyphs[&(c, px)];
    assert_ne!(glyph.face, 0);
    assert!(!glyph.coverage.is_empty());
    let advances: i32 = ['a', c, 'b']
        .iter()
        .map(|c| r.glyphs[&(*c, px)].advance)
        .sum();
    // No kerning in a monospace font or across fonts.
    assert_eq!(width, pixels(advances.into()));
    assert_eq!(r.truncate(&text, px, width, Keep::Start), text);
    let cut = r.truncate(&text, px, width - 1, Keep::Start);
    assert!(r.measure(&cut, px) < width);

    let mut buf = vec![0; 200 * 60];
    let mut canvas = Canvas::new(&mut buf, 200, 60, 200);
    r.draw(&mut canvas, 0, 40, &c.to_string(), px, !0, (0, 200));
    assert!(buf.iter().any(|&p| p != 0));

    // Another size needs no lookup.
    let small = r.px(1.0);
    r.measure(&text, small);
    assert_ne!(r.glyphs[&(c, small)].face, 0);
    assert!(r.glyphs[&(c, small)].advance < r.glyphs[&(c, px)].advance);
}

/// Overwrites every outline of a TrueType font, leaving its character map.
fn break_outlines(font: &mut [u8]) -> Option<()> {
    if !font.starts_with(&[0, 1, 0, 0]) {
        return None;
    }
    let tables = u16::from_be_bytes([font[4], font[5]]);
    let record = font[12..].chunks(16).take(tables.into());
    let glyf = record.into_iter().find(|r| r.starts_with(b"glyf"))?;
    let word = |at: usize| u32::from_be_bytes(glyf[at..at + 4].try_into().unwrap()) as usize;
    let (start, len) = (word(8), word(12));
    font.get_mut(start..start + len)?.fill(0xff);
    Some(())
}

#[test]
fn a_fallback_that_cannot_render_gives_way_to_the_box() {
    let Some(mut r) = renderer() else { return };
    let Ok(found) = fontconfig::find("monospace") else {
        return;
    };
    let mut font = fs::read(&found.path).unwrap();
    if break_outlines(&mut font).is_none() {
        eprintln!("skipping: the monospace font has no TrueType outlines");
        return;
    }
    let temp = TempDir::new("broken-outlines");
    let path = temp.0.join("broken.ttf");
    fs::write(&path, font).unwrap();
    // The chosen font has this one, which stands for its box here.
    let c = 'a';
    let px = r.px(1.0);
    let slot = r.others.open((path.into(), 0), c).unwrap();
    assert!(r.others.render(slot, c, px).is_none());
    r.others.chars.insert(c, State::Found(slot));

    let width = r.measure("a", px);
    assert_eq!(r.others.chars[&c], State::Missing);
    let glyph = &r.glyphs[&(c, px)];
    assert_eq!(glyph.face, 0);
    assert!(!glyph.coverage.is_empty());
    assert_eq!(width, pixels(glyph.advance.into()));
}

#[test]
fn characters_no_font_has_are_asked_for_once() {
    let Some(mut r) = renderer() else { return };
    let px = r.px(1.0);
    // A noncharacter, which no font may have.
    let width = r.measure("\u{10ffff}", px);
    assert!(!settle(&mut r));
    assert_eq!(r.others.chars[&'\u{10ffff}'], State::Missing);
    assert_eq!(r.measure("\u{10ffff}", px), width);
    assert_eq!(r.others.chars.len(), 1);
}

#[test]
fn many_distinct_characters_stay_bounded() {
    let Some(mut r) = renderer() else { return };
    let px = r.px(1.0);
    let many: String = ('\u{3400}'..).take(3 * MAX_CHARS).collect();
    r.measure(&many, px);
    assert!(r.others.chars.len() <= MAX_CHARS);
    assert!(r.glyphs.len() <= MAX_GLYPHS);
    // Dropping with a lookup in progress does not wait for it.
    r.measure("\u{ac00}", px);
    drop(r);
}

/// Astral and other planes, round after round past the limit of what is
/// remembered: nothing grows without bound, and lookups still work after.
#[test]
fn rounds_of_distinct_characters_from_many_planes() {
    let Some(mut r) = renderer() else { return };
    let px = r.px(1.0);
    for first in [
        '\u{0900}',
        '\u{3400}',
        '\u{ac00}',
        '\u{e000}',
        '\u{1f300}',
        '\u{20000}',
        '\u{100000}',
    ] {
        let text: String = (first..).take(MAX_CHARS / 2 + 100).collect();
        r.measure(&text, px);
        settle(&mut r);
        assert!(r.others.chars.len() <= MAX_CHARS);
        assert!(r.glyphs.len() <= MAX_GLYPHS);
        assert!(r.glyphs.values().all(|g| g.face <= 16));
    }
    // Forgotten at this redraw, then asked for afresh.
    r.process();
    r.measure("\u{10fffd}\u{10fffe}", px);
    settle(&mut r);
    assert!(r.others.chars.contains_key(&'\u{10fffe}'));
}

/// Runs in a process of its own, to see its threads and descriptors.
#[test]
fn dropping_during_a_lookup_leaves_nothing_behind() {
    const CHILD: &str = "RIVVC_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test = "text::tests::dropping_during_a_lookup_leaves_nothing_behind";
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--test-threads=1", "--quiet"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let lookups = || {
        fs::read_dir("/proc/self/task")
            .unwrap()
            .filter(|task| {
                let comm = task.as_ref().unwrap().path().join("comm");
                fs::read_to_string(comm).is_ok_and(|c| c.starts_with("rivvc-fallback"))
            })
            .count()
    };
    let eventfds = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter(|fd| {
                fs::read_link(fd.as_ref().unwrap().path())
                    .is_ok_and(|to| to.to_string_lossy().contains("eventfd"))
            })
            .count()
    };
    let before = eventfds();
    for _ in 0..3 {
        let Some(mut r) = renderer() else { return };
        let px = r.px(1.0);
        r.measure("\u{ac00}\u{4e2d}\u{10ffff}", px);
        // Not yet taken in, so still pending whatever the thread has done.
        if !r.others.chars.values().any(|&s| s == State::Pending) {
            return;
        }
        drop(r);
    }
    let start = std::time::Instant::now();
    while lookups() > 0 || eventfds() > before {
        assert!(start.elapsed().as_secs() < 60, "a lookup thread is left");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

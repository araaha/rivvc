use super::*;
use crate::text::tests::renderer;

fn data() -> BarData<'static> {
    BarData {
        mode: "viewer",
        name: "a very long\nfile name — ünïcode 写真 with many words in it.jpeg",
        path: "/some/quite/deeply/nested/directory/of/pictures/holiday.jpeg",
        index: 2,
        count: 10,
        dimensions: Some((4000, 3000)),
        scale: Some(0.25),
        filesize: Some(3 << 20),
        format: Some("jpeg"),
        mtime: Some(0),
        marks: 2,
        cut: 0,
        keys: "gg",
        order_modified: true,
        loading: true,
    }
}

fn full_style() -> BarStyle {
    BarStyle {
        left: vec![
            Module::Mode,
            Module::Name,
            Module::Dimensions,
            Module::Scale,
        ],
        center: vec![Module::Path, Module::Format, Module::Mtime],
        right: vec![
            Module::Filesize,
            Module::OrderModified,
            Module::Loading,
            Module::Marks,
            Module::Keys,
            Module::Index,
        ],
        ..BarStyle::default()
    }
}

#[test]
fn module_names() {
    for (i, m) in Module::ALL.into_iter().enumerate() {
        assert_eq!(m as usize, i);
        assert_eq!(Module::parse(m.name()), Some(m));
    }
    assert_eq!(Module::parse("order-modified"), Some(Module::OrderModified));
    assert_eq!(Module::parse("Mode"), None);
}

#[test]
fn values() {
    let d = data();
    assert_eq!(value(Module::Index, &d), "3/10");
    assert_eq!(value(Module::Dimensions, &d), "4000x3000");
    assert_eq!(value(Module::Scale, &d), "25%");
    assert_eq!(value(Module::Filesize, &d), "3.0 MiB");
    assert_eq!(value(Module::Marks, &d), "2 marked");
    let cut = BarData { cut: 3, ..d };
    assert_eq!(value(Module::Marks, &cut), "2 marked, 3 cut");
    let empty = BarData::default();
    for m in Module::ALL {
        assert_eq!(value(m, &empty), "", "{}", m.name());
    }
    assert_eq!(percent(0.004).as_deref(), Some("0.4%"));
    assert_eq!(percent(f64::NAN), None);
    assert_eq!(file_size(1023), "1023 B");
    assert_eq!(file_size(1536), "1.5 KiB");
    assert_eq!(file_size((1 << 20) - 1), "1.0 MiB");
    assert_eq!(file_size(u64::MAX), "16.0 EiB");
    let time = local_time(1_000_000_000).unwrap();
    assert!(time.starts_with("2001-09-") && time.len() == 16, "{time}");
    assert_eq!(local_time(i64::MAX), None);
}

#[test]
fn nothing_overlaps_at_any_width() {
    let Some(mut r) = renderer() else { return };
    let (style, data) = (full_style(), data());
    for scale in [1.0, 1.25, 2.0] {
        for width in (0..3200).step_by(7) {
            let segments = layout(&mut r, width, scale, &style, &data);
            let mut spans: Vec<(i64, i64)> =
                segments.iter().map(|s| (s.x, s.x + s.width)).collect();
            spans.sort_unstable();
            assert!(
                spans.windows(2).all(|w| w[0].1 <= w[1].0),
                "{width} {spans:?}"
            );
            // Only a module left alone may be wider than the window.
            if segments.len() > 1 {
                assert!(spans.iter().all(|&(a, b)| a >= 0 && b <= width));
            }
        }
    }
}

#[test]
fn centre_and_truncation() {
    let Some(mut r) = renderer() else { return };
    let style = BarStyle {
        left: vec![Module::Mode],
        center: vec![Module::Format],
        right: vec![Module::Index],
        ..BarStyle::default()
    };
    let s = layout(&mut r, 1000, 1.0, &style, &data());
    assert!((s[1].x * 2 + s[1].width - 1000).abs() <= 1);
    assert_eq!(s[2].x + s[2].width, 1000);

    let s = layout(&mut r, 400, 1.0, &BarStyle::default(), &data());
    let name = s.iter().find(|s| s.module == Module::Name).unwrap();
    assert!(name.text.ends_with('…'), "{}", name.text);
}

#[test]
fn draws_at_several_scales() {
    let Some(mut r) = renderer() else { return };
    for scale in [1.0, 1.25, 2.0] {
        for position in [Position::Top, Position::Bottom] {
            let style = BarStyle {
                position,
                ..full_style()
            };
            let (w, h, stride) = (900, 200, 910);
            let mut buf = vec![0; 910 * 200];
            let rect = draw(&mut r, &mut buf, w, h, stride, scale, &style, &data());
            assert_eq!(rect.height, height(&mut r, &style, scale));
            assert_eq!(rect.width, w);
            let rows = rect.y as usize..(rect.y + rect.height) as usize;
            for (y, row) in buf.chunks(910).enumerate() {
                if rows.contains(&y) {
                    assert!(row[..900].iter().all(|&p| p >> 24 == 255));
                    assert!(row[900..].iter().all(|&p| p == 0));
                } else {
                    assert!(row.iter().all(|&p| p == 0));
                }
            }
        }
    }
}

#[test]
fn translucent_background_is_premultiplied() {
    let Some(mut r) = renderer() else { return };
    let style = BarStyle {
        background: 0x80ff_ffff,
        ..BarStyle::default()
    };
    let mut buf = vec![0; 300 * 40];
    let data = BarData::default();
    draw(&mut r, &mut buf, 300, 40, 300, 1.0, &style, &data);
    assert_eq!(buf[300 * 40 - 1], 0x8080_8080);
}

#[test]
fn a_notice_is_centred_even_with_the_bar_hidden() {
    let Some(mut r) = renderer() else { return };
    let style = BarStyle {
        visible: false,
        ..BarStyle::default()
    };
    let mut buf = vec![0; 400 * 200];
    draw_notice(
        &mut r,
        &mut buf,
        (400, 200),
        1.0,
        &style,
        0xff00_0000,
        "gone",
    );
    let lit: Vec<usize> = (0..buf.len()).filter(|&i| buf[i] > 0xff00_0000).collect();
    let (first, last) = (lit.first().unwrap(), lit.last().unwrap());
    assert!(first / 400 > 70 && last / 400 < 130);
    assert!(lit.iter().all(|i| (150..250).contains(&(i % 400))));
    for (w, h) in [(0, 0), (1, 1), (50, 3)] {
        let mut buf = vec![0; (w * h) as usize];
        draw_notice(&mut r, &mut buf, (w, h), 2.0, &style, 0, "gone");
    }
}

#[test]
fn tiny_and_hidden() {
    let Some(mut r) = renderer() else { return };
    let (style, data) = (full_style(), data());
    for scale in [0.0, 1.0, 2.0, 1000.0, f64::NAN] {
        for (w, h) in [(0, 0), (1, 1), (0, 50), (50, 0), (3, 7), (40, 2)] {
            let mut buf = vec![0; (w * h) as usize];
            let rect = draw(&mut r, &mut buf, w, h, w, scale, &style, &data);
            assert!(rect.height <= h);
        }
        // Lies about the size.
        draw(&mut r, &mut [0; 5], 100, 100, 100, scale, &style, &data);
    }
    let hidden = BarStyle {
        visible: false,
        ..style
    };
    let mut buf = vec![0; 100];
    let rect = draw(&mut r, &mut buf, 10, 10, 10, 1.0, &hidden, &data);
    assert_eq!(rect.height, 0);
    assert!(buf.iter().all(|&p| p == 0));
    // The room kept for it is the same either way.
    assert_eq!(height(&mut r, &hidden, 1.0), 0);
    let shown = BarStyle {
        visible: true,
        ..hidden
    };
    assert_eq!(full_height(&mut r, 1.0), height(&mut r, &shown, 1.0));
}

#[test]
#[ignore = "timing"]
fn draw_time() {
    let Some(mut r) = renderer() else { return };
    let (style, data) = (full_style(), data());
    let mut buf = vec![0; 2880 * 60];
    draw(&mut r, &mut buf, 2880, 60, 2880, 2.0, &style, &data);
    let start = std::time::Instant::now();
    for _ in 0..200 {
        draw(&mut r, &mut buf, 2880, 60, 2880, 2.0, &style, &data);
    }
    eprintln!("{:?} per draw", start.elapsed() / 200);
}

use super::*;

/// The oriented image point, in pixels, under a window position.
fn under(v: &View, x: f64, y: f64) -> (f64, f64) {
    let p = v.placement();
    (
        (x - p.x as f64) * f64::from(v.oriented().0) / p.width as f64,
        (y - p.y as f64) * f64::from(v.oriented().1) / p.height as f64,
    )
}

fn rect(v: &View) -> (i64, i64, u64, u64) {
    let p = v.placement();
    (p.x, p.y, p.width, p.height)
}

#[test]
fn zoom_steps() {
    assert!(ZOOM_STEPS.is_sorted());
    // Fit is 5%: nothing below, 10% above.
    let mut v = View::new(2000, 1000, 100, 100);
    assert_eq!(v.zoom(), 0.05);
    v.zoom_out();
    assert_eq!(v.mode(), Some(Mode::Fit));
    v.zoom_in();
    assert_eq!((v.mode(), v.zoom()), (None, 0.1));
    for &step in &ZOOM_STEPS[1..] {
        v.zoom_in();
        assert_eq!(v.zoom(), step);
    }
    v.zoom_in();
    assert_eq!(v.zoom(), 45.0);
    for &step in ZOOM_STEPS.iter().rev().skip(1) {
        v.zoom_out();
        assert_eq!(v.zoom(), step);
    }
    v.zoom_out();
    assert_eq!(v.zoom(), 0.1);
    // Between two steps, and above the last.
    let mut v = View::new(100, 100, 215, 500);
    v.zoom_out();
    assert_eq!(v.zoom(), 2.0);
    v.reset();
    v.zoom_in();
    assert_eq!(v.zoom(), 2.2);
    let mut v = View::new(1, 1, 500, 500);
    v.zoom_in();
    assert_eq!(v.mode(), Some(Mode::Fit));
    v.zoom_out();
    assert_eq!(v.zoom(), 45.0);
}

#[test]
fn modes_follow_the_window() {
    let mut v = View::new(100, 50, 400, 400);
    assert_eq!(rect(&v), (0, 100, 400, 200));
    for (mode, want) in [
        (Mode::Actual, (150, 175, 100, 50)),
        (Mode::Optimal, (150, 175, 100, 50)),
        (Mode::Fill, (-200, 0, 800, 400)),
        (Mode::Width, (0, 100, 400, 200)),
        (Mode::Height, (-200, 0, 800, 400)),
        (Mode::Fit, (0, 100, 400, 200)),
    ] {
        v.set_mode(mode);
        assert_eq!(rect(&v), want, "{mode:?}");
    }
    v.set_mode(Mode::Optimal);
    v.set_window(50, 50);
    assert_eq!(rect(&v), (0, 12, 50, 25));
    v.set_window(300, 300);
    assert_eq!(rect(&v), (100, 125, 100, 50));
    // A manual zoom stays.
    v.zoom_in();
    v.set_window(1000, 1000);
    assert_eq!((v.zoom(), v.mode()), (1.1, None));
}

#[test]
fn fit_matches_the_first_frame() {
    for (iw, ih) in [(4000, 3000), (333, 777), (10_000, 1), (1, 1), (2881, 1801)] {
        for (ww, wh) in [(2880, 1800), (1001, 999), (1, 7)] {
            let r = crate::render::fit_rect(iw, ih, ww, wh);
            assert_eq!(
                rect(&View::new(iw, ih, ww, wh)),
                (r.x.into(), r.y.into(), r.width.into(), r.height.into()),
                "{iw}x{ih} in {ww}x{wh}"
            );
        }
    }
}

#[test]
fn zooming_keeps_the_anchor() {
    let mut v = View::new(4000, 3000, 800, 600);
    v.set_mode(Mode::Actual);
    for (x, y) in [(400.0, 300.0), (13.0, 580.0), (799.0, 1.0)] {
        let before = under(&v, x, y);
        for _ in 0..6 {
            v.zoom_in_at(x, y);
            let after = under(&v, x, y);
            let tolerance = 1.0 / v.zoom();
            assert!(
                (after.0 - before.0).abs() <= tolerance,
                "{before:?} {after:?}"
            );
            assert!(
                (after.1 - before.1).abs() <= tolerance,
                "{before:?} {after:?}"
            );
        }
        for _ in 0..6 {
            v.zoom_out_at(x, y);
        }
        let after = under(&v, x, y);
        assert!((after.0 - before.0).abs() <= 1.0 && (after.1 - before.1).abs() <= 1.0);
    }
    // Clamping wins over the anchor: no gap appears.
    v.set_mode(Mode::Actual);
    v.pan_page(-9, -9);
    v.zoom_out_at(800.0, 600.0);
    assert_eq!((v.placement().x, v.placement().y), (0, 0));
}

#[test]
fn panning_is_clamped() {
    let mut v = View::new(1000, 100, 300, 300);
    v.set_mode(Mode::Actual);
    assert_eq!(rect(&v), (-350, 100, 1000, 100));
    v.pan(-1, 0);
    assert_eq!(v.placement().x, -330);
    v.pan(1, 1);
    assert_eq!((v.placement().x, v.placement().y), (-350, 100));
    v.pan_page(1, -1);
    assert_eq!((v.placement().x, v.placement().y), (-650, 100));
    v.pan_page(9, 0);
    assert_eq!(v.placement().x, -700);
    v.pan_page(-9, 0);
    assert_eq!(v.placement().x, 0);
    v.drag(-7.0, 50.0);
    assert_eq!((v.placement().x, v.placement().y), (-7, 100));
    // Fractions add up.
    for _ in 0..10 {
        v.drag(-0.3, 0.0);
    }
    assert_eq!(v.placement().x, -10);
    v.drag(1000.0, 0.0);
    assert_eq!(v.placement().x, 0);
    v.centre();
    assert_eq!(v.placement().x, -350);
}

#[test]
fn transforms_compose_on_screen() {
    let id = Orientation::default();
    let mut all = vec![id];
    let mut i = 0;
    while i < all.len() {
        let o = all[i];
        for next in [o.rotate_90(), o.flip_horizontal()] {
            if !all.contains(&next) {
                all.push(next);
            }
        }
        i += 1;
    }
    assert_eq!(all.len(), 8);
    for &o in &all {
        assert_eq!(o.rotate_90().rotate_270(), o);
        assert_eq!(o.rotate_90().rotate_90().rotate_90(), o.rotate_270());
        assert_eq!(o.flip_horizontal().flip_horizontal(), o);
        assert_eq!(
            o.flip_horizontal().flip_vertical(),
            o.rotate_90().rotate_90()
        );
    }
}

#[test]
fn rotation_swaps_the_size_and_follows_the_centre() {
    let mut v = View::new(400, 200, 100, 100);
    v.rotate_90();
    assert_eq!(rect(&v), (25, 0, 50, 100));
    v.rotate_270();
    v.set_mode(Mode::Actual);
    v.pan_page(-9, -9);
    // The top left corner turns to the top right.
    v.rotate_90();
    assert_eq!(rect(&v), (-100, 0, 200, 400));
    v.flip_vertical();
    assert_eq!(rect(&v), (-100, -300, 200, 400));
    v.toggle_antialias();
    v.set_image(10, 10);
    assert!(!v.antialias());
    assert_eq!(v.orientation(), Orientation::default());
    assert_eq!(v.mode(), Some(Mode::Fit));
}

#[test]
fn new_images_follow_the_zoom_policy() {
    let mut view = View::new(100, 100, 200, 200);
    view.set_zoom_policy(Mode::Optimal, false);
    view.set_mode(Mode::Width);
    view.set_image(50, 50);
    assert_eq!(view.mode(), Some(Mode::Optimal));
    view.set_zoom_policy(Mode::Fit, true);
    view.zoom_in();
    let zoom = view.zoom();
    view.set_image(400, 300);
    assert_eq!((view.mode(), view.zoom()), (None, zoom));
}

use std::collections::{BTreeSet, HashSet};
use std::hint::black_box;
use std::time::Instant;

use super::*;

fn os(s: &str) -> OsString {
    OsString::from(s)
}

/// A model of one-letter names.
fn model(names: &str) -> Model {
    Model::new(names.chars().map(|c| os(&c.to_string())))
}

fn text(m: &Model, ids: &[u64]) -> String {
    ids.iter()
        .map(|&i| m.name(i).unwrap().to_str().unwrap())
        .collect()
}

fn shown(m: &Model) -> String {
    text(m, m.ids())
}

fn full(m: &Model) -> String {
    text(m, m.full_order())
}

fn under(m: &Model) -> String {
    m.cursor_id().map_or_else(String::new, |i| text(m, &[i]))
}

fn mark(m: &mut Model, positions: &[usize]) {
    for &p in positions {
        m.set_mark(p, true);
    }
}

#[test]
fn cursor_and_marks() {
    let mut m = model("abcd");
    assert_eq!(m.cursor(), Some(0));
    assert_eq!(m.set_cursor(99), Some(0..4));
    assert_eq!(m.set_cursor(3), None);
    assert_eq!(m.toggle_mark(), Some(3..4));
    assert_eq!(m.set_mark(3, true), None);
    assert_eq!(m.set_mark(1, true), Some(1..2));
    assert_eq!(m.set_mark(9, true), None);
    assert_eq!(m.mark_count(), 2);
    assert_eq!(m.clear_marks(), Some(1..4));
    assert_eq!(m.clear_marks(), None);
    assert_eq!(m.undo(), None);
}

#[test]
fn nudges_insert_and_clamp() {
    let mut m = model("abcdefgh");
    assert_eq!(m.nudge_left(1), None);
    assert_eq!(m.nudge_right(2), Some(0..3));
    assert_eq!((shown(&m), under(&m)), ("bcadefgh".into(), "a".into()));
    assert_eq!(m.nudge_down(1, 3), Some(2..6));
    assert_eq!(shown(&m), "bcdefagh");
    m.nudge_up(1, 3);
    assert_eq!(shown(&m), "bcadefgh");
    m.nudge_down(usize::MAX, 3);
    assert_eq!(shown(&m), "bcdefgha");
    assert_eq!(m.nudge_down(1, 3), None);
    m.nudge_up(9, 9);
    assert_eq!((shown(&m), m.cursor()), ("abcdefgh".into(), Some(0)));
}

#[test]
fn marked_entries_gather_at_the_cursor() {
    let mut m = model("abcdefgh");
    mark(&mut m, &[1, 4, 6]);
    m.set_cursor(3);
    // Unmarked before the cursor: a, c. Gathered and moved right by one.
    m.nudge_right(1);
    assert_eq!((shown(&m), under(&m)), ("acdbegfh".into(), "d".into()));
    m.undo();
    assert_eq!(shown(&m), "abcdefgh");
    assert_eq!(m.undo(), None);
    m.move_to(0);
    assert_eq!(shown(&m), "begacdfh");
    m.move_to_end();
    assert_eq!(shown(&m), "acdfhbeg");
    m.move_to(2);
    assert_eq!(shown(&m), "acbegdfh");
    m.move_to_start();
    assert_eq!(shown(&m), "begacdfh");
    assert_eq!(under(&m), "d");
    assert!(m.is_marked(m.ids()[0]));
}

#[test]
fn swapping_two_marked_entries() {
    let mut m = model("abcdef");
    m.set_cursor(1);
    assert_eq!(m.swap(), None);
    mark(&mut m, &[1]);
    assert_eq!(m.swap(), None);
    mark(&mut m, &[4]);
    assert_eq!(m.swap(), Some(1..5));
    // The cursor and the marks stay on their files.
    assert_eq!((shown(&m), under(&m)), ("aecdbf".into(), "b".into()));
    assert_eq!(m.mark_count(), 2);
    m.undo();
    assert_eq!(shown(&m), "abcdef");
    m.redo();
    assert_eq!(shown(&m), "aecdbf");
    mark(&mut m, &[0]);
    assert_eq!(m.swap(), None);
    // A visual selection of two.
    let mut m = model("abc");
    m.start_visual(0);
    m.set_cursor(1);
    m.swap();
    assert_eq!((shown(&m), m.is_visual()), ("bac".into(), false));
    m.cut();
    assert_eq!(m.swap(), None);
}

#[test]
fn cut_and_paste() {
    let mut m = model("abcdef");
    m.set_cursor(1);
    assert_eq!(m.cut(), Some(1..6));
    assert_eq!((shown(&m), full(&m)), ("acdef".into(), "abcdef".into()));
    assert_eq!(under(&m), "c");
    assert_eq!(m.nudge_right(1), None);
    assert_eq!(m.move_to_end(), None);
    assert_eq!(m.redo(), None);
    mark(&mut m, &[3, 4]);
    m.cut();
    assert_eq!(text(&m, m.cut_ids()), "bef");
    assert_eq!(shown(&m), "acd");
    m.set_cursor(2);
    m.paste_before();
    assert_eq!((shown(&m), under(&m)), ("acbefd".into(), "d".into()));
    assert!(m.cut_ids().is_empty());
    m.undo();
    assert_eq!(shown(&m), "abcdef");
    m.redo();
    assert_eq!(shown(&m), "acbefd");
    assert_eq!(m.paste_after(), None);
}

#[test]
fn what_is_cut_is_not_marked() {
    let mut m = model("abcdef");
    mark(&mut m, &[1, 3]);
    let revision = m.marks_revision();
    m.cut();
    assert_eq!(m.mark_count(), 0);
    assert_ne!(m.marks_revision(), revision);
    m.cancel_cut();
    assert_eq!(
        (m.mark_count(), m.is_marked(1), m.is_marked(3)),
        (2, true, true)
    );
    m.cut();
    m.paste_after();
    assert_eq!(m.mark_count(), 0);
}

#[test]
fn sorting_is_one_undoable_step() {
    let mut m = model("cab");
    assert!(m.sort().is_some());
    assert_eq!(shown(&m), "abc");
    assert!(m.is_natural() && m.sort().is_none());
    m.undo();
    assert_eq!(shown(&m), "cab");
    m.cut();
    assert_eq!(m.sort(), None);
}

#[test]
fn cutting_everything_is_recoverable() {
    let mut m = model("abc");
    mark(&mut m, &[0, 1, 2]);
    assert_eq!(m.cut(), Some(0..3));
    assert_eq!((m.len(), m.cursor(), m.cut()), (0, None, None));
    assert_eq!(full(&m), "abc");
    assert_eq!(m.cancel_cut(), Some(0..3));
    assert_eq!((shown(&m), under(&m)), ("abc".into(), "a".into()));
    assert_eq!(m.cancel_cut(), None);
    m.cut();
    m.paste_after();
    assert_eq!((shown(&m), m.cursor()), ("abc".into(), Some(0)));
    // Putting everything back in place is no undo step.
    assert_eq!(m.undo(), None);
    m.clear_marks();
    m.set_cursor(2);
    m.cut();
    assert_eq!(under(&m), "b");
    assert_eq!(m.undo(), Some(2..3));
    assert_eq!((shown(&m), under(&m)), ("abc".into(), "b".into()));
}

#[test]
fn adds_and_removes() {
    let mut m = model("bdf");
    assert_eq!(m.add(os("d")), None);
    m.add(os("a"));
    m.add(os("e"));
    assert_eq!((shown(&m), under(&m)), ("abdef".into(), "b".into()));
    assert!(m.is_natural());
    assert_eq!(m.undo(), None);
    m.set_cursor(4);
    m.nudge_left(4);
    assert!(!m.is_natural());
    m.add(os("c"));
    assert_eq!(shown(&m), "fabdec");
    assert_eq!(m.remove(OsStr::new("zz")), None);
    assert_eq!(m.remove(OsStr::new("f")), Some(0..6));
    assert_eq!(under(&m), "a");
    assert!(!m.is_natural());
    m.remove(OsStr::new("c"));
    assert!(m.is_natural());
    m.set_cursor(3);
    m.remove(OsStr::new("e"));
    assert_eq!(under(&m), "d");
    for n in ["a", "b", "d"] {
        m.remove(OsStr::new(n));
    }
    assert_eq!((m.len(), m.cursor()), (0, None));
    assert_eq!(m.add(os("x")), Some(0..1));
    assert_eq!(under(&m), "x");
}

#[test]
fn renames() {
    let mut m = model("abcd");
    m.set_cursor(1);
    m.toggle_mark();
    let b = m.cursor_id().unwrap();
    assert_eq!(m.rename(OsStr::new("b"), OsStr::new("z")), Some(1..4));
    // A natural order stays one.
    assert_eq!((shown(&m), m.cursor_id()), ("acdz".into(), Some(b)));
    assert!(m.is_marked(b) && m.is_natural());
    m.move_to_start();
    assert_eq!(shown(&m), "zacd");
    // A swap is atomic.
    let a = m.id_of(OsStr::new("a")).unwrap();
    m.apply_renames(&[(os("a"), os("z")), (os("z"), os("a"))]);
    assert_eq!(shown(&m), "azcd");
    assert_eq!(m.id_of(OsStr::new("z")), Some(a));
    assert_eq!(m.cursor_id(), Some(b));
    // Over an existing name.
    m.rename(OsStr::new("d"), OsStr::new("a"));
    assert_eq!((shown(&m), under(&m)), ("zca".into(), "a".into()));
    assert_eq!(m.mark_count(), 0);
    // From an unknown name.
    assert_eq!(m.rename(OsStr::new("q"), OsStr::new("c")), None);
    m.rename(OsStr::new("q"), OsStr::new("e"));
    assert_eq!(shown(&m), "zcae");
}

#[test]
fn external_changes_reach_the_cut() {
    let mut m = model("abcde");
    mark(&mut m, &[1, 2]);
    m.cut();
    m.rename(OsStr::new("b"), OsStr::new("x"));
    m.remove(OsStr::new("c"));
    m.add(os("f"));
    assert_eq!(text(&m, m.cut_ids()), "x");
    assert_eq!(full(&m), "adefx");
    m.rename(OsStr::new("e"), OsStr::new("x"));
    assert!(m.cut_ids().is_empty());
    assert_eq!(shown(&m), "adfx");
}

#[test]
fn undo_survives_external_changes() {
    let mut m = model("acdf");
    m.move_to_end();
    assert_eq!(shown(&m), "cdfa");
    m.add(os("e"));
    m.remove(OsStr::new("c"));
    m.undo();
    // The restored rest is in natural order.
    assert_eq!(shown(&m), "adef");
    m.redo();
    assert_eq!(shown(&m), "dfae");

    let mut m = model("cab");
    m.set_cursor(2);
    m.move_to_start();
    assert_eq!(shown(&m), "bca");
    m.add(os("z"));
    m.undo();
    // Else after the current predecessor.
    assert_eq!(shown(&m), "cazb");

    // A step left with nothing to do is skipped.
    let mut m = model("abc");
    m.move_to_end();
    m.set_cursor(0);
    m.nudge_right(1);
    m.remove(OsStr::new("b"));
    assert_eq!(shown(&m), "ca");
    m.undo();
    assert_eq!(shown(&m), "ac");
    assert_eq!(m.undo(), None);
}

#[test]
fn history_is_bounded() {
    let mut m = model("ab");
    for _ in 0..HISTORY {
        m.nudge_right(1);
        m.nudge_left(1);
    }
    let mut steps = 0;
    while m.undo().is_some() {
        steps += 1;
    }
    assert_eq!(steps, HISTORY);
}

#[test]
fn any_bytes_in_names() {
    use std::os::unix::ffi::OsStringExt;
    let odd = OsString::from_vec(b"\xff\n".to_vec());
    let m = Model::new([odd.clone(), os("a"), odd.clone()]);
    assert_eq!(m.len(), 2);
    assert_eq!(m.id_of(&odd), Some(0));
    assert!(!m.is_natural());
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

/// What must hold after any operation; `names` and `marked` are tracked
/// independently of the model.
fn check(m: &Model, names: &HashSet<OsString>, marked: &BTreeSet<u64>) {
    let all: HashSet<u64> = m.full_order().iter().copied().collect();
    assert_eq!(all.len(), m.full_order().len());
    let got: HashSet<OsString> = all.iter().map(|&i| m.name(i).unwrap().into()).collect();
    assert_eq!(&got, names);
    assert_eq!(m.by_name.len(), names.len());
    assert!(all.iter().all(|&i| m.id_of(m.name(i).unwrap()) == Some(i)));
    let cut: HashSet<u64> = m.cut_ids().iter().copied().collect();
    assert_eq!(cut.len(), m.cut_ids().len());
    assert!(cut.is_subset(&all));
    let mut rest = m.full_order().to_vec();
    rest.retain(|i| !cut.contains(i));
    assert_eq!(rest, m.ids());
    match m.cursor() {
        Some(c) => assert_eq!(m.ids().get(c).copied(), m.cursor_id()),
        None => assert!(m.is_empty() && m.cursor_id().is_none()),
    }
    let got: BTreeSet<u64> = all.iter().copied().filter(|&i| m.is_marked(i)).collect();
    assert_eq!(&got, marked);
    assert_eq!(m.mark_count(), marked.len());
    assert_eq!(m.is_natural(), m.sorted(m.full_order()));
    assert!(m.undo.len() + m.redo.len() <= HISTORY);
}

#[test]
fn dropped_files_keep_their_places_in_the_order_to_save() {
    let whole = |m: &Model| -> String {
        let name = |&i: &u64| m.entry(i).or_else(|| m.dropped.get(&i)).unwrap();
        let ids = m.whole_order();
        ids.iter().map(|i| name(i).name.to_str().unwrap()).collect()
    };
    let mut m = model("cabd");
    m.drop_all(&[1]);
    m.drop_all(&[2]);
    assert_eq!((full(&m), whole(&m)), ("cd".into(), "cabd".into()));
    m.undo();
    assert_eq!((full(&m), whole(&m)), ("cbd".into(), "cabd".into()));
    m.redo();
    assert_eq!((full(&m), whole(&m)), ("cd".into(), "cabd".into()));
    // They follow the file before them.
    m.move_to_end();
    assert_eq!((full(&m), whole(&m)), ("dc".into(), "dcab".into()));
    m.sort();
    assert_eq!((full(&m), whole(&m)), ("cd".into(), "abcd".into()));
    m.undo();
    assert_eq!(whole(&m), "dcab");
    m.undo();
    m.undo();
    m.undo();
    assert_eq!((full(&m), whole(&m)), ("cabd".into(), "cabd".into()));

    // What is left being in natural order does not make the whole so.
    let mut m = model("cab");
    m.drop_all(&[0]);
    m.undo();
    m.redo();
    assert!(m.is_natural());
    assert_eq!(whole(&m), "cab");

    // A natural order stays one with files added, and the first may be dropped.
    let mut m = model("ace");
    m.drop_all(&[0, 1]);
    m.add(os("b"));
    assert_eq!(whole(&m), "abce");
    m.add(os("c"));
    m.forget_dropped(0);
    assert_eq!(whole(&m), "bce", "another file has the name now");
}

#[test]
fn random_operations() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for round in 0..150 {
        let start: Vec<OsString> = (0..rng.below(20)).map(|i| os(&i.to_string())).collect();
        let mut names: HashSet<OsString> = start.iter().cloned().collect();
        let mut marked = BTreeSet::new();
        // To be marked again if the cut is cancelled.
        let mut cut = BTreeSet::new();
        let mut m = Model::new(start);
        for step in 0..600 {
            let before = (m.full_order().to_vec(), m.ids().to_vec(), m.cursor_id());
            let pending = !m.cut_ids().is_empty();
            let op = rng.below(21);
            let pos = rng.below(m.len() + 3);
            let pick = |rng: &mut Rng, m: &Model| {
                let n = m.full_order().len();
                (n > 0).then(|| m.name(m.full_order()[rng.below(n)]).unwrap().to_os_string())
            };
            let fresh = os(&rng.below(40).to_string());
            let changed = match op {
                0 => m.set_cursor(pos),
                1 | 2 => {
                    if let Some(&id) = m.ids().get(pos) {
                        let on = !m.is_marked(id);
                        if on {
                            marked.insert(id);
                        } else {
                            marked.remove(&id);
                        }
                        m.set_mark(pos, on)
                    } else {
                        None
                    }
                }
                3 if rng.below(3) == 0 => {
                    marked.clear();
                    cut.clear();
                    m.clear_marks()
                }
                3 => m.nudge_left(rng.below(4)),
                4 => m.nudge_right(rng.below(4)),
                5 => m.nudge_up(rng.below(3), rng.below(6)),
                6 => m.nudge_down(rng.below(3), rng.below(6)),
                7 => m.move_to(pos),
                8 => m.move_to_end(),
                9 => m.move_to_start(),
                10 => {
                    cut.append(&mut marked);
                    m.cut()
                }
                11 | 12 => {
                    cut.clear();
                    if op == 11 {
                        m.paste_before()
                    } else {
                        m.paste_after()
                    }
                }
                13 => {
                    marked.append(&mut cut);
                    m.cancel_cut()
                }
                14 => {
                    marked.append(&mut cut);
                    m.undo()
                }
                15 => m.redo(),
                16 => {
                    names.insert(fresh.clone());
                    m.add(fresh)
                }
                17 => match pick(&mut rng, &m) {
                    Some(name) => {
                        names.remove(&name);
                        marked.remove(&m.id_of(&name).unwrap());
                        cut.remove(&m.id_of(&name).unwrap());
                        m.remove(&name)
                    }
                    None => None,
                },
                18 | 19 => {
                    let old = pick(&mut rng, &m).unwrap_or_else(|| os("none"));
                    if old != fresh {
                        if let Some(id) = m.id_of(&fresh)
                            && m.id_of(&old).is_some()
                        {
                            marked.remove(&id);
                            cut.remove(&id);
                        }
                        names.remove(&old);
                        names.insert(fresh.clone());
                    } else {
                        names.insert(fresh.clone());
                    }
                    m.rename(&old, &fresh)
                }
                _ => {
                    // Rotate some names at once.
                    let k = rng.below(5);
                    let mut set: Vec<OsString> =
                        (0..k).filter_map(|_| pick(&mut rng, &m)).collect();
                    set.sort();
                    set.dedup();
                    let renames: Vec<_> = (0..set.len())
                        .map(|i| (set[i].clone(), set[(i + 1) % set.len()].clone()))
                        .collect();
                    m.apply_renames(&renames)
                }
            };
            check(&m, &names, &marked);
            let context = format!("round {round} step {step} op {op}");
            if changed.is_none() && op != 1 && op != 2 && !pending {
                assert_eq!(m.full_order(), before.0, "{context}");
                assert_eq!(m.ids(), before.1, "{context}");
                assert_eq!(m.cursor_id(), before.2, "{context}");
            }
            if let Some(range) = &changed {
                // Everything outside the range is as it was.
                for i in (0..m.len().max(before.1.len())).filter(|i| !range.contains(i)) {
                    assert_eq!(m.ids().get(i), before.1.get(i), "{context}");
                }
            }
            if (3..=9).contains(&op) || op == 14 || op == 15 {
                // The cursor stays on its image when only the order changes.
                if before.2.is_some() {
                    assert_eq!(m.cursor_id(), before.2, "{context}");
                }
            }
            let reorder = (3..=9).contains(&op) || op == 11 || op == 12;
            if reorder && m.full_order() != before.0 {
                assert!(op >= 11 || !pending, "{context}");
                let after = m.full_order().to_vec();
                m.undo();
                assert_eq!(m.full_order(), before.0, "{context}");
                m.redo();
                assert_eq!(m.full_order(), after, "{context}");
                check(&m, &names, &marked);
            }
        }
    }
}

/// `cargo test --release model::tests::timing -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn timing() {
    const N: usize = 10_000;
    let names = || (0..N).map(|i| os(&format!("IMG_{i}.jpg")));
    let time = |label: &str, m: &mut Model, f: &dyn Fn(&mut Model)| {
        let start = Instant::now();
        f(m);
        println!("{label:28} {:>9.1?}", start.elapsed());
    };
    let start = Instant::now();
    let mut m = black_box(Model::new(names()));
    println!("{:28} {:>9.1?}", "new", start.elapsed());
    time("is_natural", &mut m, &|m| {
        black_box(m.is_natural());
    });
    m.set_cursor(N / 2);
    time("nudge one", &mut m, &|m| {
        m.nudge_right(1);
    });
    for p in (0..N).step_by(2) {
        m.set_mark(p, true);
    }
    time("gather 5000 and move", &mut m, &|m| {
        m.move_to_start();
    });
    time("undo", &mut m, &|m| {
        m.undo();
    });
    time("redo", &mut m, &|m| {
        m.redo();
    });
    time("cut 5000", &mut m, &|m| {
        m.cut();
    });
    time("paste 5000", &mut m, &|m| {
        m.paste_after();
    });
    time("clear marks", &mut m, &|m| {
        m.clear_marks();
    });
    time("add (unnatural)", &mut m, &|m| {
        m.add(os("new.jpg"));
    });
    time("remove", &mut m, &|m| {
        m.remove(OsStr::new("IMG_5.jpg"));
    });
    time("undo after add/remove", &mut m, &|m| {
        m.undo();
    });
    let renames: Vec<_> = names()
        .enumerate()
        .map(|(i, n)| (n, os(&format!("{i:05}.jpg"))))
        .collect();
    time("apply 10000 renames", &mut m, &|m| {
        m.apply_renames(&renames);
    });
    let mut m = Model::new(names());
    time("add (natural, first)", &mut m, &|m| {
        m.add(os("IMG_5000b.jpg"));
    });
    time("add (natural)", &mut m, &|m| {
        m.add(os("IMG_7000b.jpg"));
    });
}

fn marked(m: &Model) -> String {
    let ids: Vec<u64> = m
        .ids()
        .iter()
        .copied()
        .filter(|&i| m.is_marked(i))
        .collect();
    text(m, &ids)
}

#[test]
fn marks_a_range_and_inverts() {
    let mut m = model("abcdef");
    assert!(!m.mark_range(2), "no anchor");
    m.set_anchor(4);
    assert!(m.mark_range(2));
    assert_eq!(marked(&m), "cde");
    assert!(m.mark_range(0), "from where the last one ended");
    assert_eq!(marked(&m), "abcde");
    let before = m.marks_revision();
    m.invert_marks();
    assert_eq!((marked(&m).as_str(), m.mark_count()), ("f", 1));
    assert_ne!(m.marks_revision(), before);
}

#[test]
fn finds_marked_entries_by_count() {
    let mut m = model("abcdef");
    mark(&mut m, &[1, 3, 5]);
    assert_eq!(m.marked_beyond(1, true, 1), Some(3));
    assert_eq!(m.marked_beyond(1, true, 9), Some(5));
    assert_eq!(m.marked_beyond(5, true, 1), None);
    assert_eq!(m.marked_beyond(5, false, 2), Some(1));
    assert_eq!(m.marked_beyond(1, false, 1), None);
}

#[test]
fn a_visual_selection_follows_the_cursor_and_can_be_undone() {
    let mut m = model("abcdef");
    mark(&mut m, &[0]);
    m.start_visual(2);
    assert_eq!(marked(&m), "ac");
    m.set_cursor(4);
    assert_eq!(marked(&m), "acde");
    m.set_cursor(0);
    assert_eq!(marked(&m), "abc");
    m.end_visual(false);
    assert_eq!(marked(&m), "a");
    assert!(!m.is_visual());
    m.start_visual(3);
    m.set_cursor(4);
    m.end_visual(true);
    m.set_cursor(5);
    assert_eq!(marked(&m), "ade");
}

#[test]
fn removing_files_drops_their_marks_and_ends_a_selection() {
    let mut m = model("abcde");
    m.start_visual(1);
    m.set_cursor(2);
    let before = m.marks_revision();
    m.remove_all([os("c").as_os_str(), os("d").as_os_str()]);
    assert_eq!(shown(&m), "abe");
    assert_eq!((marked(&m).as_str(), m.mark_count()), ("b", 1));
    assert!(!m.is_visual());
    assert_ne!(m.marks_revision(), before);
}

#[test]
fn dropped_files_come_back_with_undo() {
    let mut m = model("abcdef");
    m.set_cursor(3);
    m.nudge_left(1);
    assert_eq!(shown(&m), "abdcef");
    m.drop_all(&[3]);
    assert_eq!((shown(&m).as_str(), m.cursor()), ("abcef", Some(2)));
    m.undo();
    assert_eq!((shown(&m).as_str(), m.cursor()), ("abdcef", Some(2)));
    assert!(m.id_of(&os("d")).is_some());
    m.undo();
    assert_eq!(shown(&m), "abcdef");
    m.redo();
    m.redo();
    assert_eq!(shown(&m), "abcef");
    assert!(m.id_of(&os("d")).is_none());
    m.undo();
    assert_eq!(shown(&m), "abdcef");
}

#[test]
fn dropped_files_come_back_marked() {
    let mut m = model("abcdef");
    mark(&mut m, &[1, 4]);
    m.drop_all(&[1, 4]);
    assert_eq!((shown(&m).as_str(), m.mark_count()), ("acdf", 0));
    m.undo();
    assert_eq!((marked(&m).as_str(), m.mark_count()), ("be", 2));
    m.redo();
    assert_eq!((shown(&m).as_str(), m.mark_count()), ("acdf", 0));
    m.clear_marks();
    m.undo();
    assert_eq!((shown(&m).as_str(), m.mark_count()), ("abcdef", 0));
}

#[test]
fn every_file_can_be_dropped_and_come_back() {
    let mut m = model("abc");
    for id in 0..3 {
        m.drop_all(&[id]);
    }
    assert_eq!((m.len(), m.cursor()), (0, None));
    m.undo();
    assert_eq!((shown(&m).as_str(), m.cursor()), ("c", Some(0)));
    m.undo();
    m.undo();
    assert_eq!((shown(&m).as_str(), m.cursor()), ("abc", Some(0)));
    assert_eq!(m.undo(), None);
}

#[test]
fn undoing_a_drop_copes_with_what_happened_on_disk() {
    let mut m = model("abcde");
    m.drop_all(&[1]);
    m.drop_all(&[2]);
    m.drop_all(&[3]);
    // One is deleted, one renamed, and a file takes the name of the third.
    m.forget_dropped(1);
    m.rename_dropped(2, os("z"));
    m.add(os("d"));
    assert_eq!(shown(&m), "ade");
    while m.undo().is_some() {}
    assert!(shown(&m).contains('z') && !shown(&m).contains('b'));
    assert_eq!(shown(&m).matches('d').count(), 1);
    assert_eq!(m.len(), 4);
}

#[test]
fn files_added_since_a_drop_stay_on_undo_and_redo() {
    let mut m = model("abde");
    m.drop_all(&[1]);
    m.add(os("c"));
    m.undo();
    assert_eq!(shown(&m), "abcde");
    m.redo();
    assert_eq!(shown(&m), "acde");
}

#[test]
fn a_drop_while_something_is_cut_is_undone_after_the_cut() {
    let mut m = model("abcd");
    m.cut();
    m.drop_all(&[2]);
    assert_eq!(shown(&m), "bd");
    m.undo();
    assert_eq!(shown(&m), "abd");
    m.undo();
    assert_eq!(shown(&m), "abcd");
}

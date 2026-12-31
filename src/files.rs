//! Turns command line arguments into the list of files to view.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::order;

/// A directory could not be listed.
#[derive(Debug)]
pub struct CollectError {
    pub path: PathBuf,
    pub source: io::Error,
}

impl fmt::Display for CollectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cannot read directory {}: {}",
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for CollectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Keeps file arguments in order and expands each directory argument to its
/// files. Arguments that are not directories (even missing ones) are passed
/// through, so that decoding them reports the problem. Directories that cannot
/// be read are returned besides the files, which include what was listed of
/// them before the failure.
pub fn collect(args: &[OsString]) -> (Vec<PathBuf>, Vec<CollectError>) {
    let recover = &mut |_: &Path| {};
    collect_recovering(args, recover)
}

/// As `collect`. `recover` is called for a folder an interrupted rename has
/// left traces in, which is then listed again.
pub fn collect_recovering(
    args: &[OsString],
    recover: &mut dyn FnMut(&Path),
) -> (Vec<PathBuf>, Vec<CollectError>) {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for arg in args {
        let path = Path::new(arg);
        if path.is_dir() {
            if let Err(source) = list_recovering(path, &mut out, recover) {
                errors.push(CollectError {
                    path: path.to_path_buf(),
                    source,
                });
            }
        } else {
            out.push(path.to_path_buf());
        }
    }
    (out, errors)
}

/// The files of the folder `file` is in, with any that cannot be read, and the
/// position of `file` among them.
pub fn collect_adjacent(
    file: &Path,
    recover: &mut dyn FnMut(&Path),
) -> (Vec<PathBuf>, Vec<CollectError>, usize) {
    let dir = folder_of(file);
    let mut paths = Vec::new();
    let errors: Vec<_> = list_recovering(dir, &mut paths, recover)
        .err()
        .map(|source| CollectError {
            path: dir.to_path_buf(),
            source,
        })
        .into_iter()
        .collect();
    // Keeps names as they were given.
    if file.parent().is_none_or(|p| p.as_os_str().is_empty()) {
        for path in &mut paths {
            if let Ok(name) = path.strip_prefix(".") {
                *path = name.to_path_buf();
            }
        }
    }
    let name = file.file_name();
    let index = paths.iter().position(|p| p.file_name() == name);
    // A hidden file is not listed.
    let index = index.unwrap_or_else(|| {
        let bytes = |p: &Path| p.file_name().map_or(&[][..], |n| n.as_bytes()).to_vec();
        let wanted = bytes(file);
        let at = paths.partition_point(|p| natural_cmp(&bytes(p), &wanted).is_lt());
        paths.insert(at, file.to_path_buf());
        at
    });
    (paths, errors, index)
}

/// The folder `file` is in.
pub fn folder_of(file: &Path) -> &Path {
    let parent = file.parent().filter(|p| !p.as_os_str().is_empty());
    parent.unwrap_or(Path::new("."))
}

fn list_recovering(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    recover: &mut dyn FnMut(&Path),
) -> io::Result<()> {
    let before = out.len();
    let mut traces = false;
    let listed = list_dir(dir, out, &mut traces);
    if !traces {
        return listed;
    }
    recover(dir);
    out.truncate(before);
    list_dir(dir, out, &mut traces)
}

/// Appends the visible regular files (and symlinks to them) of `dir`, in
/// natural order. `traces` tells of names an interrupted rename left.
fn list_dir(dir: &Path, out: &mut Vec<PathBuf>, traces: &mut bool) -> io::Result<()> {
    let mut names = Vec::new();
    let mut result = Ok(());
    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let name = entry.file_name();
        if name.as_bytes().starts_with(b".") {
            *traces |= order::rename::is_trace(&name);
            continue;
        }
        // Comes from d_type; only symlinks need a stat.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file() || (kind.is_symlink() && entry.path().is_file()) {
            names.push(name);
        }
    }
    names.sort_unstable_by(|a, b| natural_cmp(a.as_bytes(), b.as_bytes()));
    out.extend(names.into_iter().map(|n| dir.join(n)));
    result
}

/// Natural order: runs of ASCII digits compare by numeric value and other
/// characters by their lowercase form. Bytes that are not UTF-8 sort after all
/// characters. Names that are equal that way are ordered by their bytes.
pub fn natural_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let x = digits(&a[i..]);
            let y = digits(&b[j..]);
            i += x.len();
            j += y.len();
            let (x, y) = (trim_zeros(x), trim_zeros(y));
            let order = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if order != Ordering::Equal {
                return order;
            }
        } else {
            let (x, n) = folded(&a[i..]);
            let (y, m) = folded(&b[j..]);
            if x != y {
                return x.cmp(&y);
            }
            i += n;
            j += m;
        }
    }
    (i < a.len()).cmp(&(j < b.len())).then_with(|| a.cmp(b))
}

/// The sort key of the character at the start of `s`, which must not be empty,
/// and its length in bytes.
fn folded(s: &[u8]) -> (u32, usize) {
    if s[0].is_ascii() {
        return (u32::from(s[0].to_ascii_lowercase()), 1);
    }
    let head = &s[..s.len().min(4)];
    let first = head
        .utf8_chunks()
        .next()
        .and_then(|c| c.valid().chars().next());
    match first {
        Some(c) => {
            let lower = c.to_lowercase().next().unwrap_or(c);
            (u32::from(lower), c.len_utf8())
        }
        None => (u32::from(char::MAX) + 1 + u32::from(s[0]), 1),
    }
}

fn digits(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
    &s[..n]
}

fn trim_zeros(s: &[u8]) -> &[u8] {
    &s[s.iter().take_while(|&&c| c == b'0').count()..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(mut v: Vec<&[u8]>) -> Vec<&[u8]> {
        v.sort_by(|a, b| natural_cmp(a, b));
        v
    }

    #[test]
    fn adjacent_files_include_a_hidden_one() {
        let dir = std::env::temp_dir().join(format!("rivvc-adjacent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a", "c", ".b"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        for (file, want, at) in [("c", vec!["a", "c"], 1), (".b", vec![".b", "a", "c"], 0)] {
            let (paths, errors, index) = collect_adjacent(&dir.join(file), &mut |_| {});
            let names: Vec<_> = paths.iter().map(|p| p.file_name().unwrap()).collect();
            assert!(errors.is_empty());
            assert_eq!(
                (names, index),
                (want.iter().map(|n| n.as_ref()).collect(), at)
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn natural_order() {
        let want: Vec<&[u8]> = vec![
            b"1.png",
            b"2.png",
            b"010.png",
            b"10.png",
            b"a",
            b"a2b3",
            b"a2b10",
            b"a10",
            b"a99999999999999999999999999",
            b"a100000000000000000000000000",
            b"\xff1",
            b"\xff2",
            b"\xff10",
        ];
        let mut shuffled = want.clone();
        shuffled.reverse();
        assert_eq!(sorted(shuffled), want);
    }

    #[test]
    fn case_is_ignored_except_to_break_ties() {
        let want: Vec<&[u8]> = vec![
            b"A1.png",
            b"a1.png",
            b"a2.png",
            b"B1.png",
            b"b01.png",
            b"c",
            b"C2",
            "\u{c4}1".as_bytes(),
            "\u{e4}2".as_bytes(),
            "\u{c4}3".as_bytes(),
            b"\xc3",
            b"\xff",
        ];
        let mut shuffled = want.clone();
        shuffled.reverse();
        assert_eq!(sorted(shuffled), want);
    }

    #[test]
    fn collect_expands_directories() {
        use std::os::unix::ffi::OsStringExt;
        let dir = std::env::temp_dir().join(format!("rivvc-files-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let odd = OsString::from_vec(b"3\xff".to_vec());
        for name in ["10", "2", ".hidden", "sub/inner"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(dir.join(&odd), b"x").unwrap();
        std::os::unix::fs::symlink("2", dir.join("4link")).unwrap();
        std::os::unix::fs::symlink("sub", dir.join("5dirlink")).unwrap();
        std::os::unix::fs::symlink("gone", dir.join("6broken")).unwrap();
        let args = [OsString::from("missing"), dir.clone().into_os_string()];
        let (got, errors) = collect(&args);
        std::fs::remove_dir_all(&dir).unwrap();
        let want = [
            PathBuf::from("missing"),
            dir.join("2"),
            dir.join(odd),
            dir.join("4link"),
            dir.join("10"),
        ];
        assert_eq!(got, want);
        assert!(errors.is_empty());
    }

    #[test]
    fn unreadable_directory_keeps_the_other_arguments() {
        use std::fs::{Permissions, set_permissions};
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rivvc-locked-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        set_permissions(&dir, Permissions::from_mode(0o000)).unwrap();
        // Root can list it anyway.
        let locked = std::fs::read_dir(&dir).is_err();
        let args = ["a".into(), dir.clone().into_os_string(), "b".into()];
        let (got, errors) = collect(&args);
        set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(got, [PathBuf::from("a"), PathBuf::from("b")]);
        assert_eq!(errors.len(), usize::from(locked));
        assert!(errors.iter().all(|e| e.path == dir));
    }
}

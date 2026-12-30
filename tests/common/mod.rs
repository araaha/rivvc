//! Helpers shared by the integration tests.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rivvc::decode::Image;
use rivvc::thumb::{Batch, Item, Scheduler, View};

/// A fresh directory, removed again on drop.
pub struct Temp(pub PathBuf);

impl Temp {
    pub fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rivvc-it-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A colour that stays recognisable through JPEG, unique for `k < 1331`.
pub fn colour(k: u64) -> [u8; 3] {
    assert!(k < 1331);
    [k % 11, k / 11 % 11, k / 121].map(|c| (c * 23 + 10) as u8)
}

/// Whether the pixel at the top middle has the colour of `k`.
pub fn shows(img: &Image, k: u64) -> bool {
    let p = img.pixels[(img.height / 4 * img.width + img.width / 2) as usize];
    let [b, g, r, _] = p.to_le_bytes();
    [r, g, b]
        .iter()
        .zip(colour(k))
        .all(|(&a, b)| a.abs_diff(b) <= 8)
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |mut c, &b| {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg());
        }
        c
    })
}

/// An uncompressed RGB PNG of one colour.
pub fn png(side: u32, rgb: [u8; 3]) -> Vec<u8> {
    let mut raw = Vec::new();
    for _ in 0..side {
        raw.extend([0]); // no filter
        for _ in 0..side {
            raw.extend(rgb);
        }
    }
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65535).peekable();
    while let Some(b) = blocks.next() {
        z.push(u8::from(blocks.peek().is_none()));
        z.extend((b.len() as u16).to_le_bytes());
        z.extend((!(b.len() as u16)).to_le_bytes());
        z.extend(b);
    }
    let (mut a, mut s) = (1u32, 0u32);
    for &b in &raw {
        a = (a + u32::from(b)) % 65521;
        s = (s + a) % 65521;
    }
    z.extend((s << 16 | a).to_be_bytes());

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |name: &[u8], data: &[u8]| {
        out.extend((data.len() as u32).to_be_bytes());
        let body = [name, data].concat();
        out.extend(&body);
        out.extend(crc32(&body).to_be_bytes());
    };
    let mut head = [side.to_be_bytes(), side.to_be_bytes()].concat();
    head.extend([8, 2, 0, 0, 0]);
    chunk(b"IHDR", &head);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

pub fn write_png(path: &Path, side: u32, k: u64) {
    fs::write(path, png(side, colour(k))).unwrap();
}

pub fn view(start: usize, end: usize) -> View {
    View {
        visible: start..end,
        cursor: start,
        ..View::default()
    }
}

pub fn item(id: u64, path: PathBuf) -> Item {
    Item { id, path }
}

/// Takes batches until the scheduler is idle.
pub fn settle(s: &Scheduler, mut on: impl FnMut(Batch)) {
    let start = Instant::now();
    loop {
        let idle = s.is_idle();
        on(s.take());
        if idle {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "never idle");
        std::thread::sleep(Duration::from_millis(1));
    }
}

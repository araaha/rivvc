//! Wire encoding: 32-bit words in host byte order. A message is the object id,
//! `size << 16 | opcode`, then the arguments.

use std::fmt;

pub const HEADER_LEN: usize = 8;

/// The compositor sent something that does not parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed;

impl fmt::Display for Malformed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("malformed message from the compositor")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub object: u32,
    pub opcode: u16,
    /// Of the whole message, header included.
    pub size: usize,
}

/// `Ok(None)` if `data` does not yet hold a whole header.
pub fn header(data: &[u8]) -> Result<Option<Header>, Malformed> {
    let Some(head) = data.get(..HEADER_LEN) else {
        return Ok(None);
    };
    let mut args = Args::new(head);
    let object = args.uint()?;
    let word = args.uint()?;
    let size = (word >> 16) as usize;
    if size < HEADER_LEN || size % 4 != 0 {
        return Err(Malformed);
    }
    Ok(Some(Header {
        object,
        opcode: word as u16,
        size,
    }))
}

/// Builds one request at the end of a buffer; dropping it fills in the size.
pub struct Message<'a> {
    buf: &'a mut Vec<u8>,
    start: usize,
    opcode: u16,
}

impl<'a> Message<'a> {
    pub fn new(buf: &'a mut Vec<u8>, object: u32, opcode: u16) -> Self {
        let start = buf.len();
        buf.extend_from_slice(&object.to_ne_bytes());
        buf.extend_from_slice(&[0; 4]);
        Self { buf, start, opcode }
    }

    pub fn uint(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub fn int(&mut self, v: i32) -> &mut Self {
        self.uint(v as u32)
    }

    /// `s` must be short and free of NUL bytes.
    pub fn string(&mut self, s: &str) -> &mut Self {
        self.uint(s.len() as u32 + 1);
        self.buf.extend_from_slice(s.as_bytes());
        // The terminator and the padding.
        let zeros = 4 - s.len() % 4;
        self.buf.extend_from_slice(&[0; 4][..zeros]);
        self
    }
}

impl Drop for Message<'_> {
    fn drop(&mut self) {
        let size = self.buf.len() - self.start;
        debug_assert!(size <= usize::from(u16::MAX));
        let word = (size as u32) << 16 | u32::from(self.opcode);
        self.buf[self.start + 4..self.start + 8].copy_from_slice(&word.to_ne_bytes());
    }
}

/// Reads the arguments of an event.
pub struct Args<'a> {
    data: &'a [u8],
}

impl<'a> Args<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        let (head, rest) = self.data.split_at_checked(n).ok_or(Malformed)?;
        self.data = rest;
        Ok(head)
    }

    pub fn uint(&mut self) -> Result<u32, Malformed> {
        let bytes = self.take(4)?.try_into().map_err(|_| Malformed)?;
        Ok(u32::from_ne_bytes(bytes))
    }

    pub fn int(&mut self) -> Result<i32, Malformed> {
        Ok(self.uint()? as i32)
    }

    pub fn array(&mut self) -> Result<&'a [u8], Malformed> {
        let len = self.uint()? as usize;
        let padded = len.checked_next_multiple_of(4).ok_or(Malformed)?;
        Ok(&self.take(padded)?[..len])
    }

    /// The bytes without the terminator; a null string is empty.
    pub fn string(&mut self) -> Result<&'a [u8], Malformed> {
        match self.array()? {
            [] => Ok(&[]),
            [s @ .., 0] => Ok(s),
            _ => Err(Malformed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes() {
        let mut buf = Vec::new();
        Message::new(&mut buf, 3, 7).uint(42).int(-1);
        for s in ["", "a", "ab", "abc", "abcd"] {
            let start = buf.len();
            Message::new(&mut buf, 4, 1).string(s).uint(9);
            let h = header(&buf[start..]).unwrap().unwrap();
            assert_eq!((h.object, h.opcode), (4, 1));
            assert_eq!(h.size, 8 + 4 + (s.len() + 1).next_multiple_of(4) + 4);
            assert_eq!(h.size, buf.len() - start);
            let mut a = Args::new(&buf[start + 8..]);
            assert_eq!(a.string().unwrap(), s.as_bytes());
            assert_eq!(a.uint().unwrap(), 9);
            assert_eq!(a.uint(), Err(Malformed));
        }
        let h = header(&buf).unwrap().unwrap();
        assert_eq!((h.object, h.opcode, h.size), (3, 7, 16));
        let mut a = Args::new(&buf[8..16]);
        assert_eq!((a.uint().unwrap(), a.int().unwrap()), (42, -1));
    }

    #[test]
    fn rejects_truncated_and_bad_input() {
        let mut buf = Vec::new();
        Message::new(&mut buf, 3, 0).string("hello");
        assert_eq!(header(&buf[..7]), Ok(None));
        for end in 8..buf.len() {
            assert_eq!(Args::new(&buf[8..end]).string(), Err(Malformed));
        }
        for len in [5u32, u32::MAX, u32::MAX - 2] {
            assert_eq!(Args::new(&len.to_ne_bytes()).array(), Err(Malformed));
        }
        // No terminator.
        let bad = [4u32.to_ne_bytes(), *b"abcd"].concat();
        assert_eq!(Args::new(&bad).string(), Err(Malformed));
        for size in [0u32, 4, 10] {
            let bad = [1u32.to_ne_bytes(), (size << 16).to_ne_bytes()].concat();
            assert_eq!(header(&bad), Err(Malformed));
        }
    }
}

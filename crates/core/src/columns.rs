//! Blocks by columns (`docs/format.md`): what the records of a `SENT`, `SSTR`, `ASTR` or
//! `ALSE` block have in one field lies together, which zstd takes better than whole records.
//! A block is the length in bytes of each column but the last (varints), then the columns.
//! Numbers are varints; strings end with a zero byte, so a column of them needs no lengths.

use std::io;

use crate::varint::{self, Reader, invalid};

/// A block of `columns`.
pub fn join<const N: usize>(columns: [Vec<u8>; N]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 * N + columns.iter().map(Vec::len).sum::<usize>());
    for c in &columns[..N - 1] {
        varint::put(&mut out, c.len() as u64);
    }
    for c in &columns {
        out.extend_from_slice(c);
    }
    out
}

/// A reader of each column of a block.
pub fn split<const N: usize>(block: &[u8]) -> io::Result<[Reader<'_>; N]> {
    let mut r = Reader::new(block);
    let mut lens = [0; N];
    for len in &mut lens[..N - 1] {
        *len = r.count()?;
    }
    let mut out = [Reader::new(&[]); N];
    for (c, len) in out[..N - 1].iter_mut().zip(lens) {
        *c = Reader::new(r.bytes(len)?);
    }
    out[N - 1] = Reader::new(&block[r.i..]);
    Ok(out)
}

/// An error unless all of the columns have been read: they hold the same records.
pub fn finish(columns: &[Reader], texts: &[Text]) -> io::Result<()> {
    match columns.iter().all(Reader::at_end) && texts.iter().all(Text::at_end) {
        true => Ok(()),
        false => Err(invalid("a block's columns do not match")),
    }
}

/// Appends a string to a column of them. A zero byte in it, which no name has, is left out.
pub fn put_text(column: &mut Vec<u8>, s: &str) {
    column.extend(s.bytes().filter(|&b| b != 0));
    column.push(0);
}

/// Reads a column of strings.
#[derive(Clone, Copy)]
pub struct Text<'a>(&'a str);

impl<'a> Text<'a> {
    pub fn new(column: Reader<'a>) -> io::Result<Self> {
        std::str::from_utf8(&column.b[column.i..])
            .map(Self)
            .map_err(|_| invalid("bad UTF-8"))
    }

    pub fn read(&mut self) -> io::Result<&'a str> {
        let (s, rest) = self
            .0
            .split_once('\0')
            .ok_or_else(|| invalid("truncated string"))?;
        self.0 = rest;
        Ok(s)
    }

    /// The next `n` strings.
    pub fn list(&mut self, n: u64) -> io::Result<Vec<String>> {
        // Each takes a byte or more.
        if n > self.0.len() as u64 {
            return Err(invalid("count larger than the data"));
        }
        (0..n).map(|_| self.read().map(str::to_owned)).collect()
    }

    /// The strings not read yet, as they are stored.
    pub fn rest(&self) -> &'a str {
        self.0
    }

    /// Bytes not read yet.
    pub fn left(&self) -> usize {
        self.0.len()
    }

    /// Passes over the next `n` strings.
    pub fn skip(&mut self, n: u64) -> io::Result<()> {
        (0..n).try_for_each(|_| self.read().map(drop))
    }

    pub fn at_end(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_round_trip() {
        let mut names = Vec::new();
        for s in ["Main Street", "", "Rue de l'Église", "a\0b"] {
            put_text(&mut names, s);
        }
        let block = join([vec![1, 2, 3], Vec::new(), names]);
        let [a, b, c] = split(&block).unwrap();
        assert_eq!((a.b, b.b), (&[1u8, 2, 3][..], &[][..]));
        let mut t = Text::new(c).unwrap();
        assert!(finish(&[b], &[t]).is_err());
        assert_eq!(t.read().unwrap(), "Main Street");
        assert!(t.list(4).is_err());
        let mut t = Text::new(c).unwrap();
        let all = t.list(4).unwrap();
        assert_eq!(all, ["Main Street", "", "Rue de l'Église", "ab"]);
        assert!(finish(&[b], &[t]).is_ok() && finish(&[a], &[t]).is_err());
        assert!(t.read().is_err() && t.list(u64::MAX).is_err());

        // Lengths past the end, no end of a string, bytes that are not text.
        assert!(split::<3>(&[200, 1, 0, 0]).is_err());
        assert!(split::<3>(&[2, 2, 0, 0, 0]).is_err());
        assert!(split::<3>(&[]).is_err());
        assert!(Text::new(Reader::new(b"abc")).unwrap().read().is_err());
        assert!(Text::new(Reader::new(&[0xff, 0])).is_err());
    }
}

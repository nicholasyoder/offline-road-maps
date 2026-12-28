//! The layout every street, search, address, admin polygon, grid and routing section shares
//! (`docs/format.md`): `count:u32 nblocks:u32 dict_offset:u32 dict_length:u32 hash:u64
//! (first:u32 offset:u32 length:u32)* dictionary block*`, each block one zstd frame, offsets
//! from the section's start. The hash covers everything before the blocks, so a damaged
//! index is an error when the section is opened. A section may span chunks: then the head,
//! the dictionary and each block are records ([`write_spanning`]). `RCHE` has the same head
//! with another index.
//! Also a small cache of decoded blocks, shared by the readers.

use std::collections::HashMap;
use std::hash::Hash;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use xxhash_rust::xxh3::Xxh3;
use zstd::zstd_safe::DDict;

use crate::pack::{Pack, Section, Writer};
use crate::varint::{Reader, invalid};
use crate::zframe;

/// Bytes before the index.
pub const FIXED: usize = 24;

fn hash(fixed: &[u8], index: &[u8], dict: &[u8]) -> u64 {
    let mut h = Xxh3::new();
    for b in [fixed, index, dict] {
        h.update(b);
    }
    h.digest()
}

/// A section's bytes up to the end of its index; `dict_at` is where `dict` will be.
pub fn head(count: u32, blocks: u32, dict_at: u32, dict: &[u8], index: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FIXED + index.len());
    for v in [count, blocks, dict_at, dict.len() as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    let h = hash(&out, index, dict);
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(index);
    out
}

/// A section's head as read, its hash checked.
pub(crate) struct Head {
    pub count: u32,
    pub blocks: usize,
    pub index: Vec<u8>,
    pub dict: Option<DDict<'static>>,
    /// Where the blocks may start.
    pub end: u64,
}

impl Head {
    /// Reads the head of `s`, whose index takes `index_len(nblocks)` bytes.
    pub fn read(pack: &Pack, s: &Section, index_len: impl Fn(u64) -> u64) -> io::Result<Self> {
        let name = String::from_utf8_lossy(&s.id);
        if s.len < FIXED as u64 || s.len > u32::MAX.into() {
            return Err(invalid(format!("bad {name} section")));
        }
        let fixed = pack.read(s.offset, FIXED)?;
        let u32_at = |i: usize| u32::from_le_bytes(fixed[i..i + 4].try_into().unwrap());
        let index_len = index_len(u32_at(4).into());
        let index_end = FIXED as u64 + index_len;
        if index_end > s.len {
            return Err(invalid(format!("{name} block index past the end")));
        }
        let index = pack.read(s.offset + FIXED as u64, index_len as usize)?;
        let (at, len) = (u64::from(u32_at(8)), u64::from(u32_at(12)));
        let (mut end, mut bytes) = (index_end, Vec::new());
        if len > 0 {
            if at < index_end || at + len > s.len {
                return Err(invalid(format!("{name} dictionary is out of bounds")));
            }
            bytes = pack.read(s.offset + at, len as usize)?;
            end = at + len;
        }
        if hash(&fixed[..16], &index, &bytes) != u64::from_le_bytes(fixed[16..].try_into().unwrap())
        {
            return Err(invalid(format!("the {name} block index is damaged")));
        }
        let dict = match bytes.is_empty() {
            true => None,
            false => Some(
                DDict::try_create(&bytes)
                    .ok_or_else(|| invalid(format!("{name} has a bad zstd dictionary")))?,
            ),
        };
        Ok(Self {
            count: u32_at(0),
            blocks: u32_at(4) as usize,
            index,
            dict,
            end,
        })
    }
}

/// A blocked section's index, held in RAM.
pub struct Blocked {
    pub section: Section,
    /// What the section counts: streets, entries, addresses, cells, …
    pub count: u32,
    /// Per block: its `first` key and its frame's offset and length.
    firsts: Vec<u32>,
    frames: Vec<(u32, u32)>,
    /// The dictionary its blocks were compressed with, if any.
    dict: Option<DDict<'static>>,
}

impl Blocked {
    /// Reads the index of section `id`, or `None` if the pack has no such section.
    pub fn open(pack: &Pack, id: [u8; 4]) -> io::Result<Option<Self>> {
        let Some(&section) = pack.section(id) else {
            return Ok(None);
        };
        let name = String::from_utf8_lossy(&id);
        let head = Head::read(pack, &section, |n| 12 * n)?;
        let (index, n, mut end) = (head.index, head.blocks, head.end);
        let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let mut firsts = Vec::with_capacity(n);
        let mut frames = Vec::with_capacity(n);
        for i in 0..n {
            let (first, offset, len) = (
                u32_at(&index, 12 * i),
                u32_at(&index, 12 * i + 4),
                u32_at(&index, 12 * i + 8),
            );
            if u64::from(offset) < end || u64::from(offset) + u64::from(len) > section.len {
                return Err(invalid(format!("{name} block {i} is out of bounds")));
            }
            if firsts.last().is_some_and(|&f| first < f) {
                return Err(invalid(format!("{name} blocks out of order")));
            }
            end = u64::from(offset) + u64::from(len);
            firsts.push(first);
            frames.push((offset, len));
        }
        Ok(Some(Self {
            section,
            count: head.count,
            firsts,
            frames,
            dict: head.dict,
        }))
    }

    pub fn blocks(&self) -> usize {
        self.firsts.len()
    }

    pub fn first(&self, block: usize) -> u32 {
        self.firsts[block]
    }

    /// The last block whose `first` is at most `key`.
    pub fn find(&self, key: u32) -> Option<usize> {
        self.firsts.partition_point(|&f| f <= key).checked_sub(1)
    }

    /// Reads and decompresses block `block`; also returns the compressed bytes read.
    pub fn read(&self, pack: &Pack, block: usize) -> io::Result<(Vec<u8>, u64)> {
        let (offset, len) = self.frames[block];
        let frame = pack.read(self.section.offset + u64::from(offset), len as usize)?;
        let raw = zframe::decompress_block(&frame, self.dict.as_ref())?;
        Ok((raw, frame.len() as u64))
    }

    pub fn heap_bytes(&self) -> usize {
        self.firsts.capacity() * 4 + self.frames.capacity() * 8
    }
}

/// A blocked section's bytes, for one written contiguous: `frames` are its blocks' `first`
/// and compressed bytes.
pub fn section(count: u32, dict: &[u8], frames: &[(u32, Vec<u8>)]) -> io::Result<Vec<u8>> {
    let dict_at = FIXED + 12 * frames.len();
    let mut offset = dict_at + dict.len();
    let mut index = Vec::with_capacity(12 * frames.len());
    for (first, b) in frames {
        let at = u32::try_from(offset).map_err(|_| invalid("a section over 4 GiB"))?;
        for v in [*first, at, b.len() as u32] {
            index.extend_from_slice(&v.to_le_bytes());
        }
        offset += b.len();
    }
    let mut out = head(count, frames.len() as u32, dict_at as u32, dict, &index);
    out.reserve_exact(offset - out.len());
    out.extend_from_slice(dict);
    for (_, b) in frames {
        out.extend_from_slice(b);
    }
    Ok(out)
}

/// Writes a blocked section as a spanning one: the index is one record and each block
/// another, so none crosses a chunk boundary. `blocks` are each block's `(first, length)`,
/// and `frames` their bytes in the same order, already compressed where the section's blocks
/// are, with `dict` (empty for none).
pub fn write_spanning(
    w: &mut Writer,
    id: [u8; 4],
    count: u32,
    blocks: &[(u32, u32)],
    dict: &[u8],
    frames: impl IntoIterator<Item = io::Result<Vec<u8>>>,
) -> io::Result<Section> {
    let head_len = FIXED as u64 + 12 * blocks.len() as u64;
    let lens = [head_len, dict.len() as u64]
        .into_iter()
        .chain(blocks.iter().map(|&(_, len)| u64::from(len)));
    let offsets = w.spanning_offsets(lens);
    let too_big = || invalid(format!("{} is over 4 GiB", String::from_utf8_lossy(&id)));
    let at = |v: u64| u32::try_from(v).map_err(|_| too_big());
    let mut index = Vec::with_capacity(12 * blocks.len());
    for (&(first, len), &offset) in blocks.iter().zip(&offsets[2..]) {
        for v in [first, at(offset)?, len] {
            index.extend_from_slice(&v.to_le_bytes());
        }
    }
    let head = head(count, blocks.len() as u32, at(offsets[1])?, dict, &index);
    w.begin_spanning(id);
    let start = w.record(&head)?;
    w.record(dict)?;
    let mut frames = frames.into_iter();
    for (&(_, len), &offset) in blocks.iter().zip(&offsets[2..]) {
        let b = frames
            .next()
            .ok_or_else(|| invalid("a block is missing"))??;
        if b.len() != len as usize {
            return Err(invalid("a block has the wrong length"));
        }
        let at = w.record(&b)?;
        debug_assert_eq!(at - start, offset);
    }
    let s = w.end_spanning();
    if s.len > u32::MAX.into() {
        return Err(too_big());
    }
    Ok(s)
}

pub fn string(r: &mut Reader) -> io::Result<String> {
    let n = r.count()?;
    String::from_utf8(r.bytes(n)?.to_vec()).map_err(|_| invalid("bad UTF-8"))
}

pub fn strings(r: &mut Reader) -> io::Result<Vec<String>> {
    (0..r.count()?).map(|_| string(r)).collect()
}

/// Decoded blocks, least recently used first out once they hold more than `budget` bytes.
/// `Sync`, so the readers that own one can be shared.
pub struct Cache<K, V> {
    budget: usize,
    inner: Mutex<CacheInner<K, V>>,
    /// Compressed bytes read from the pack on misses.
    pub bytes_read: AtomicU64,
}

struct CacheInner<K, V> {
    map: HashMap<K, (Arc<V>, usize, u64)>,
    held: usize,
    tick: u64,
}

impl<K: Copy + Eq + Hash, V> Cache<K, V> {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            inner: Mutex::new(CacheInner {
                map: HashMap::new(),
                held: 0,
                tick: 0,
            }),
            bytes_read: AtomicU64::new(0),
        }
    }

    /// The value for `key`, from `load` on a miss: `(value, bytes it holds, bytes read)`.
    pub fn get(
        &self,
        key: K,
        load: impl FnOnce() -> io::Result<(V, usize, u64)>,
    ) -> io::Result<Arc<V>> {
        {
            let mut c = self.inner.lock().unwrap();
            c.tick += 1;
            let tick = c.tick;
            if let Some((v, _, t)) = c.map.get_mut(&key) {
                *t = tick;
                return Ok(v.clone());
            }
        }
        let (v, bytes, read) = load()?;
        self.bytes_read.fetch_add(read, Ordering::Relaxed);
        let v = Arc::new(v);
        let mut c = self.inner.lock().unwrap();
        let tick = c.tick;
        if let Some((_, old, _)) = c.map.insert(key, (v.clone(), bytes, tick)) {
            c.held -= old;
        }
        c.held += bytes;
        // Over the budget, drop the oldest down to 3/4 of it in one pass, so a cache of
        // thousands of blocks does not scan them all on every miss. Keep the newest value
        // even when it alone is over the budget.
        if c.held > self.budget {
            let mut by_age: Vec<(u64, K, usize)> =
                c.map.iter().map(|(k, e)| (e.2, *k, e.1)).collect();
            by_age.sort_unstable_by_key(|e| e.0);
            let target = self.budget / 4 * 3;
            for (_, k, b) in by_age.into_iter().take(c.map.len() - 1) {
                if c.held <= target {
                    break;
                }
                c.map.remove(&k);
                c.held -= b;
            }
        }
        Ok(v)
    }

    /// Bytes the cached values hold, as their loaders counted them.
    pub fn held(&self) -> usize {
        self.inner.lock().unwrap().held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_evicts_the_least_recently_used() {
        let c: Cache<u32, u32> = Cache::new(30);
        let load = |v| move || Ok((v, 10, 1));
        for k in 0..3 {
            c.get(k, load(k)).unwrap();
        }
        c.get(0, load(99)).unwrap();
        c.get(3, load(3)).unwrap();
        // 1 was the least recently used; 0 was used again, so it stays.
        assert_eq!(*c.get(0, load(99)).unwrap(), 0);
        assert_eq!(*c.get(1, load(11)).unwrap(), 11);
        assert_eq!(c.held(), 30);
        assert_eq!(c.bytes_read.load(Ordering::Relaxed), 5);
    }
}

//! Node sets over OSM node IDs, their members' ranks, and the locations of the members,
//! stored by rank.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, bail};

use crate::geom::P;

/// Room for node IDs below 2^36 (about 69 billion; the highest in 2026 is around 13.5 billion).
/// A set holds one empty slot per 2^22 IDs, 16,384 slots.
const CAPACITY: u64 = 1 << 36;

pub(super) fn pack(p: P) -> u64 {
    (u64::from(p[0]) << 32) | u64::from(p[1])
}

pub(super) fn unpack(v: u64) -> P {
    [(v >> 32) as u32, v as u32]
}

/// A bitset over node IDs that only allocates the pages it touches. Inserts are atomic, so
/// parallel readers can mark nodes without collecting them first.
pub struct NodeSet {
    pages: Vec<OnceLock<Box<[AtomicU64]>>>,
}

const PAGE_BITS: u64 = 1 << 22;
const PAGE_WORDS: usize = (PAGE_BITS / 64) as usize;

impl NodeSet {
    pub fn new() -> Self {
        Self {
            pages: (0..CAPACITY / PAGE_BITS).map(|_| OnceLock::new()).collect(),
        }
    }

    /// The page's words and the word index and bit mask of `id`.
    fn locate(id: i64) -> Option<(usize, usize, u64)> {
        let id = u64::try_from(id).ok().filter(|&id| id < CAPACITY)?;
        let bit = id % PAGE_BITS;
        Some((
            (id / PAGE_BITS) as usize,
            (bit / 64) as usize,
            1 << (bit % 64),
        ))
    }

    /// Adds `id`; returns whether it was already in the set. An ID the set has no room for is
    /// an error, so its ways do not lose the node unnoticed.
    pub fn insert(&self, id: i64) -> Result<bool> {
        let Some((page, word, mask)) = Self::locate(id) else {
            bail!(
                "node ID {id} is outside 0..2^36, the builder's node sets (raise nodes::CAPACITY)"
            );
        };
        let words =
            self.pages[page].get_or_init(|| (0..PAGE_WORDS).map(|_| AtomicU64::new(0)).collect());
        Ok(words[word].fetch_or(mask, Ordering::Relaxed) & mask != 0)
    }

    pub fn contains(&self, id: i64) -> bool {
        Self::locate(id).is_some_and(|(page, word, mask)| {
            self.pages[page]
                .get()
                .is_some_and(|w| w[word].load(Ordering::Relaxed) & mask != 0)
        })
    }
}

/// Words per rank block. A block's rank is stored; the words before `id` within its block
/// are counted at lookup.
const RANK_WORDS: usize = 8;

/// The members of a [`NodeSet`] numbered `0..len` in ID order.
pub struct NodeRanks {
    set: NodeSet,
    /// Per page: the number of members before each block of [`RANK_WORDS`] words.
    ranks: Vec<Box<[u64]>>,
    len: u64,
}

impl NodeRanks {
    pub fn new(set: NodeSet) -> Self {
        let mut total = 0;
        let ranks = set
            .pages
            .iter()
            .map(|p| match p.get() {
                None => Box::default(),
                Some(words) => words
                    .chunks(RANK_WORDS)
                    .map(|block| {
                        let r = total;
                        total += block
                            .iter()
                            .map(|w| u64::from(w.load(Ordering::Relaxed).count_ones()))
                            .sum::<u64>();
                        r
                    })
                    .collect(),
            })
            .collect();
        Self {
            set,
            ranks,
            len: total,
        }
    }

    /// `id`'s number, if it is a member.
    pub fn rank(&self, id: i64) -> Option<u64> {
        let (page, word, mask) = NodeSet::locate(id)?;
        let words = self.set.pages[page].get()?;
        let w = words[word].load(Ordering::Relaxed);
        if w & mask == 0 {
            return None;
        }
        let block = word / RANK_WORDS;
        let before: u32 = words[block * RANK_WORDS..word]
            .iter()
            .map(|x| x.load(Ordering::Relaxed).count_ones())
            .sum();
        Some(self.ranks[page][block] + u64::from(before + (w & (mask - 1)).count_ones()))
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    /// The members cut into ranges of at most `max` (but no shorter than a page of the set):
    /// the first ID and the first rank of each. The first range starts at the lowest ID.
    pub fn ranges(&self, max: u64) -> Vec<(i64, u64)> {
        let mut out = vec![(i64::MIN, 0)];
        let starts = self.ranks.iter().enumerate();
        let mut pages = starts
            .filter_map(|(page, r)| Some((page, *r.first()?)))
            .peekable();
        while let Some((page, first)) = pages.next() {
            let end = pages.peek().map_or(self.len, |p| p.1);
            let start = out.last().expect("never empty").1;
            if end - start > max && first > start {
                out.push(((page as u64 * PAGE_BITS) as i64, first));
            }
        }
        out
    }
}

/// The locations of the nodes in a [`NodeSet`], one 8-byte slot per member, addressed by the
/// member's rank in the set. Slot value 0 means "not found in the file"; the world corner it
/// would decode to is never a real location. Slots are atomic so the node pass can fill them
/// in parallel.
pub struct RankedLocations {
    ranks: NodeRanks,
    slots: Vec<AtomicU64>,
}

impl RankedLocations {
    pub fn new(set: NodeSet) -> Self {
        let ranks = NodeRanks::new(set);
        let slots = (0..ranks.len()).map(|_| AtomicU64::new(0)).collect();
        Self { ranks, slots }
    }

    fn slot(&self, id: i64) -> Option<&AtomicU64> {
        self.slots.get(self.ranks.rank(id)? as usize)
    }

    /// Stores `p` if `id` is in the set.
    pub fn set(&self, id: i64, p: P) {
        if let Some(s) = self.slot(id) {
            s.store(pack(p), Ordering::Relaxed);
        }
    }

    pub fn get(&self, id: i64) -> Option<P> {
        let v = self.slot(id)?.load(Ordering::Relaxed);
        (v != 0).then(|| unpack(v))
    }

    /// `id`'s number in the set, if it is a member, found in the file or not.
    pub fn rank(&self, id: i64) -> Option<u64> {
        self.ranks.rank(id)
    }

    /// Members of the set, found in the file or not.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// The members' locations by rank, `[0, 0]` for those not found. Frees the set.
    pub fn into_locations(self) -> Vec<P> {
        drop(self.ranks);
        self.slots
            .into_iter()
            .map(|s| unpack(s.into_inner()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_set() {
        let s = NodeSet::new();
        for id in [0, 63, 64, 13_000_000_000, (1 << 36) - 1] {
            assert!(!s.insert(id).unwrap());
        }
        assert!(s.insert(64).unwrap());
        assert!(s.contains(63) && s.contains(13_000_000_000) && !s.contains(65));
        assert!(!s.contains(-1) && !s.contains(1 << 40));
        // Past the cap, or negative: an error, not a node quietly left out.
        assert!(s.insert(1 << 36).is_err() && s.insert(-1).is_err());
        assert!(!s.contains(1 << 36));
    }

    #[test]
    fn rank_ranges() {
        let s = NodeSet::new();
        let page = PAGE_BITS as i64;
        for id in [3, 4, 5, page, page + 1, 4 * page, 9 * page + 7] {
            s.insert(id).unwrap();
        }
        let ranks = NodeRanks::new(s);
        assert_eq!(ranks.ranges(100), [(i64::MIN, 0)]);
        // The first page is over the limit by itself; the last two fit together.
        assert_eq!(ranks.ranges(2), [(i64::MIN, 0), (page, 3), (4 * page, 5)]);
        for (id, first) in &ranks.ranges(1)[1..] {
            assert!(ranks.rank(*id).is_none_or(|r| r == *first));
        }
        assert_eq!(NodeRanks::new(NodeSet::new()).ranges(1), [(i64::MIN, 0)]);
    }

    #[test]
    fn ranked_locations() {
        let s = NodeSet::new();
        // Across words, blocks and pages.
        let ids = [5, 64, 600, 1_000, PAGE_BITS as i64 + 3, 13_000_000_000];
        for &id in &ids {
            s.insert(id).unwrap();
        }
        let locs = RankedLocations::new(s);
        assert_eq!(locs.len(), ids.len());
        for (i, &id) in ids.iter().enumerate() {
            locs.set(id, [i as u32 + 1, 7]);
        }
        locs.set(6, [9, 9]);
        for (i, &id) in ids.iter().enumerate() {
            assert_eq!(locs.get(id), Some([i as u32 + 1, 7]));
        }
        assert_eq!(locs.get(6), None);
        assert_eq!(locs.get(-5), None);
    }
}

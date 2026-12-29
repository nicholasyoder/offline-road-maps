//! `SENT` (entries), `STWN` (towns), `SFST` (token → postings) and `SPST` (postings), as in
//! `docs/format.md`.

use std::io;

use anyhow::Result;
use omp_core::columns::{self, put_text};
use omp_core::geo::morton;
use omp_core::search::order_key;
use omp_core::varint::{Reader, delta, invalid, put, put_str};
use serde::Serialize;

use super::{Entry, Index, Kind};
use crate::geom::P;
use crate::street::encode::{Blocks, DICT_KIB, blocked, read_blocks, string};

pub use omp_core::search::{SENT, SFST, SHIFT, SKEY, SPST, STWN};
const LEVEL: i32 = 19;
/// Uncompressed bytes per `SENT` block, about.
pub const BLOCK: usize = 16 << 10;

#[derive(Serialize, Default)]
pub struct Sizes {
    pub block_kib: usize,
    pub entries: u64,
    pub sent_raw: u64,
    pub sent: u64,
    pub sent_blocks: u64,
    /// Raw bytes per kind, and the raw bytes of street names (also in `SSTR`).
    pub raw_by_kind: Vec<(Kind, u64)>,
    pub street_names_raw: u64,
    pub stwn: u64,
    pub sfst: u64,
    pub spst: u64,
}

pub struct Sections {
    pub sent: Vec<u8>,
    pub skey: Vec<u8>,
    pub stwn: Vec<u8>,
    pub sfst: Vec<u8>,
    pub spst: Vec<u8>,
}

impl Sections {
    /// The sections in pack order.
    pub fn list(self) -> [([u8; 4], Vec<u8>); 5] {
        [
            (SENT, self.sent),
            (SKEY, self.skey),
            (STWN, self.stwn),
            (SFST, self.sfst),
            (SPST, self.spst),
        ]
    }
}

/// A `SENT` block being filled: its columns (`docs/format.md`).
#[derive(Default)]
struct Columns {
    kinds: Vec<u8>,
    importances: Vec<u8>,
    points: Vec<u8>,
    admins: Vec<u8>,
    towns: Vec<u8>,
    references: Vec<u8>,
    alts: Vec<u8>,
    names: Vec<u8>,
    /// The last entry's importance bucket and Morton code.
    last: Option<(u8, u64)>,
    /// The last reference of each kind.
    last_reference: [u64; Kind::ALL.len()],
}

impl Columns {
    fn add(&mut self, e: &Entry) {
        put(&mut self.kinds, u64::from(e.class) << 3 | e.kind as u64);
        self.importances.push(e.importance);
        // The entries of a bucket ascend along the curve.
        let bucket = e.importance >> 4;
        let point = morton(e.p.map(|c| c >> SHIFT));
        let from = self.last.filter(|l| l.0 == bucket).map_or(0, |l| l.1);
        put(&mut self.points, delta(point, from));
        self.last = Some((bucket, point));
        put(&mut self.admins, e.admin.map_or(0, |a| u64::from(a) + 1));
        put(&mut self.towns, u64::from(e.town));
        let last = &mut self.last_reference[e.kind as usize];
        put(&mut self.references, delta(e.reference, *last));
        *last = e.reference;
        put(&mut self.alts, e.alts.len() as u64);
        put_text(&mut self.names, &e.name);
        for a in &e.alts {
            put_text(&mut self.names, a);
        }
    }

    fn len(&self) -> usize {
        [
            &self.kinds,
            &self.importances,
            &self.points,
            &self.admins,
            &self.towns,
            &self.references,
            &self.alts,
            &self.names,
        ]
        .iter()
        .map(|c| c.len())
        .sum()
    }

    fn block(self) -> Vec<u8> {
        columns::join([
            self.kinds,
            self.importances,
            self.points,
            self.admins,
            self.towns,
            self.references,
            self.alts,
            self.names,
        ])
    }
}

/// The entries cut into blocks of about `block` raw bytes; also the raw bytes per kind.
fn blocks(entries: &[Entry], block: usize) -> (Blocks, u64, Vec<u64>) {
    let mut out = Vec::new();
    let (mut cur, mut first, mut raw) = (Columns::default(), 0u32, 0u64);
    let mut by_kind = vec![0u64; Kind::ALL.len()];
    for (i, e) in entries.iter().enumerate() {
        let mut before = cur.len();
        if before >= block {
            out.push((first, std::mem::take(&mut cur).block()));
            first = i as u32;
            before = 0;
        }
        cur.add(e);
        let bytes = (cur.len() - before) as u64;
        by_kind[e.kind as usize] += bytes;
        raw += bytes;
    }
    if cur.len() > 0 {
        out.push((first, cur.block()));
    }
    (out, raw, by_kind)
}

/// `n:varint bytes:varint` then `bytes` of ID deltas (the first from 0).
fn postings_list(ids: &[u32], out: &mut Vec<u8>) {
    let mut deltas = Vec::with_capacity(ids.len() * 2);
    let mut prev = 0;
    for &id in ids {
        put(&mut deltas, u64::from(id - prev));
        prev = id;
    }
    put(out, ids.len() as u64);
    put(out, deltas.len() as u64);
    out.extend_from_slice(&deltas);
}

/// The four sections, with `SENT` blocks of about `block` raw bytes.
pub fn sections(index: &Index, block: usize) -> Result<(Sections, Sizes)> {
    let n = index.entries.len();
    let (b, sent_raw, by_kind) = blocks(&index.entries, block);
    let skey = b
        .iter()
        .map(|&(first, _)| &index.entries[first as usize])
        .flat_map(|e| order_key(e.importance, e.p).to_le_bytes())
        .collect();
    let (sent, sent_blocks) = blocked(n, b, DICT_KIB)?;

    let mut towns_raw = Vec::new();
    put(&mut towns_raw, index.towns.len() as u64);
    for t in &index.towns {
        put_str(&mut towns_raw, t);
    }
    let stwn = zstd::bulk::compress(&towns_raw, LEVEL)?;

    let mut spst = Vec::new();
    let mut fst = fst::MapBuilder::memory();
    for (token, ids) in &index.postings {
        fst.insert(token, spst.len() as u64)?;
        postings_list(ids, &mut spst);
    }
    let sfst = fst.into_inner()?;

    let raw_by_kind: Vec<(Kind, u64)> = Kind::ALL.iter().copied().zip(by_kind).collect();
    let street_names_raw = index
        .entries
        .iter()
        .filter(|e| e.kind == Kind::Street)
        .map(|e| e.name.len() as u64)
        .sum();
    let sizes = Sizes {
        block_kib: block >> 10,
        entries: n as u64,
        sent_raw,
        sent: sent.len() as u64,
        sent_blocks,
        raw_by_kind,
        street_names_raw,
        stwn: stwn.len() as u64,
        sfst: sfst.len() as u64,
        spst: spst.len() as u64,
    };
    Ok((
        Sections {
            sent,
            skey,
            stwn,
            sfst,
            spst,
        },
        sizes,
    ))
}

/// An entry as decoded from `SENT`.
#[derive(Debug, PartialEq)]
pub struct Decoded {
    pub kind: Kind,
    pub class: u16,
    pub importance: u8,
    pub name: String,
    pub p: P,
    pub admin: Option<u32>,
    pub town: u32,
    pub reference: u64,
    pub alts: Vec<String>,
}

/// Every entry in `SENT`, in order.
pub fn decode_entries(sent: &[u8]) -> io::Result<Vec<Decoded>> {
    let (count, blocks) = read_blocks(sent)?;
    let mut out = Vec::with_capacity(count);
    for (first, b) in &blocks {
        if *first as usize != out.len() {
            return Err(invalid("SENT block out of order"));
        }
        let entries = omp_core::search::decode_entries(b)?;
        for e in (0..entries.len()).filter_map(|i| entries.get(i)) {
            out.push(Decoded {
                kind: Kind::from_code(e.kind as u8).ok_or_else(|| invalid("bad kind"))?,
                class: e.class,
                importance: e.importance,
                name: e.name,
                p: e.p,
                admin: e.admin,
                town: e.town.map_or(0, |t| t + 1),
                reference: e.reference,
                alts: e.alts,
            });
        }
    }
    if out.len() != count {
        return Err(invalid("SENT holds a different number of entries"));
    }
    Ok(out)
}

pub fn decode_towns(stwn: &[u8]) -> io::Result<Vec<String>> {
    let raw = zstd::stream::decode_all(stwn)?;
    let mut r = Reader::new(&raw);
    (0..r.count()?).map(|_| string(&mut r)).collect()
}

/// The postings of `token`: the IDs of the entries holding it.
pub fn lookup(sfst: &[u8], spst: &[u8], token: &str) -> io::Result<Option<Vec<u32>>> {
    let map = fst::Map::new(sfst).map_err(|_| invalid("bad SFST"))?;
    let Some(offset) = map.get(token) else {
        return Ok(None);
    };
    let mut r = Reader::new(
        spst.get(offset as usize..)
            .ok_or_else(|| invalid("postings past the end"))?,
    );
    let n = r.count()?;
    let bytes = r.count()?;
    let mut d = Reader::new(r.bytes(bytes)?);
    let mut ids = Vec::with_capacity(n);
    let mut prev = 0u32;
    for _ in 0..n {
        prev += d.varint()? as u32;
        ids.push(prev);
    }
    Ok(Some(ids))
}

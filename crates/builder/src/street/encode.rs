//! `SSTR` (street table) and `SGEO` (street geometry), as in `docs/format.md`.

use std::io;

use anyhow::Result;
use omp_core::blocked::{FIXED, section as blocked_section};
use omp_core::columns::{self, put_text};
use omp_core::varint::{Reader, invalid, put, zigzag};
use omp_core::zframe;
use rayon::prelude::*;
use serde::Serialize;

use super::{SHIFT, Street, Table};
use crate::admin::towns::Source;
#[cfg(test)]
use crate::geom::P;

pub use omp_core::street::{SGEO, SSTR};
const LEVEL: i32 = 19;
/// Uncompressed bytes per block, about.
pub const BLOCK: usize = 32 << 10;

#[derive(Serialize, Default)]
pub struct Sizes {
    pub block_kib: usize,
    pub streets: u64,
    pub sstr_raw: u64,
    pub sstr: u64,
    pub sstr_blocks: u64,
    pub sgeo_raw: u64,
    pub sgeo: u64,
    pub sgeo_blocks: u64,
}

pub fn source_code(s: Source) -> u8 {
    match s {
        Source::Addresses => 0,
        Source::Admin => 1,
        Source::Neighbours => 2,
        Source::Place => 3,
        Source::None => 4,
    }
}

/// An `SSTR` block being filled: its columns (`docs/format.md`).
#[derive(Default)]
struct Columns<'a> {
    flags: Vec<u8>,
    admins: Vec<u8>,
    lengths: Vec<u8>,
    alts: Vec<u8>,
    refs: Vec<u8>,
    names: Vec<u8>,
    /// Each street's town.
    towns: Vec<&'a str>,
}

impl<'a> Columns<'a> {
    fn add(&mut self, s: Street<'a>) {
        put(
            &mut self.flags,
            u64::from(s.class()) | u64::from(source_code(s.town_source())) << 5,
        );
        put(&mut self.admins, s.admin().map_or(0, |a| u64::from(a) + 1));
        put(&mut self.lengths, s.length_m().round() as u64);
        put(&mut self.alts, s.alt_names().len() as u64);
        put(&mut self.refs, s.refs().len() as u64);
        put_text(&mut self.names, s.name());
        for n in s.alt_names().chain(s.refs()) {
            put_text(&mut self.names, n);
        }
        self.towns.push(s.town());
    }

    /// The bytes so far, but for the table of towns, with a byte for each street's.
    fn len(&self) -> usize {
        [
            &self.flags,
            &self.admins,
            &self.lengths,
            &self.alts,
            &self.refs,
            &self.names,
        ]
        .iter()
        .map(|c| c.len())
        .sum::<usize>()
            + self.towns.len()
    }

    fn block(self) -> Vec<u8> {
        let mut table = self.towns.clone();
        table.sort_unstable();
        table.dedup();
        let (mut towns, mut town_names) = (Vec::new(), Vec::new());
        for t in &self.towns {
            put(&mut towns, table.partition_point(|x| x < t) as u64);
        }
        for t in table {
            put_text(&mut town_names, t);
        }
        columns::join([
            self.flags,
            towns,
            self.admins,
            self.lengths,
            self.alts,
            self.refs,
            town_names,
            self.names,
        ])
    }
}

/// `SSTR`'s blocks of about `block` bytes.
fn record_blocks(table: &Table, block: usize) -> Blocks {
    let mut out = Vec::new();
    let (mut cur, mut first) = (Columns::default(), 0u32);
    for i in 0..table.len() {
        if cur.len() >= block {
            out.push((first, std::mem::take(&mut cur).block()));
            first = i as u32;
        }
        cur.add(table.street(i));
    }
    if cur.len() > 0 {
        out.push((first, cur.block()));
    }
    out
}

/// Appends a street's parts as deltas from `cur`, in units of 2^[`SHIFT`].
fn geometry(s: Street, cur: &mut [i32; 2], out: &mut Vec<u8>) {
    put(out, s.parts().len() as u64);
    for part in s.parts() {
        put(out, part.len() as u64);
        for p in part {
            let q = [(p[0] >> SHIFT) as i32, (p[1] >> SHIFT) as i32];
            put(out, zigzag(q[0] - cur[0]));
            put(out, zigzag(q[1] - cur[1]));
            *cur = q;
        }
    }
}

/// Dictionary size for the blocked sections that have one, in KiB.
pub const DICT_KIB: usize = 112;

/// Compresses `blocks`, with a zstd dictionary of `dict_kib` KiB trained on them if that is
/// not 0 and there is at least 16 times as much to train on (a dictionary costs its size); returns the frames and the dictionary (empty for
/// none). Samples are taken evenly, about 100 times the dictionary's size.
pub fn compress_blocks(blocks: Blocks, dict_kib: usize) -> Result<(Blocks, Vec<u8>)> {
    let raw: usize = blocks.iter().map(|(_, b)| b.len()).sum();
    let dict = match sample_step(raw, blocks.len(), dict_kib) {
        Some(step) => {
            let samples: Vec<&[u8]> = blocks.iter().step_by(step).map(|(_, b)| &b[..]).collect();
            train(&samples, dict_kib)
        }
        None => Vec::new(),
    };
    Ok((compress_with(blocks, &dict)?, dict))
}

/// Every how many blocks to take a sample for [`train`], of `n` blocks with `raw` bytes in
/// all; `None` for no dictionary.
pub fn sample_step(raw: usize, n: usize, dict_kib: usize) -> Option<usize> {
    let dict = dict_kib << 10;
    (dict > 0 && n >= 8 && raw >= 16 * dict).then(|| (raw / (dict * 100)).max(1))
}

/// A dictionary of `dict_kib` KiB, or an empty one if zstd cannot make it.
pub fn train(samples: &[&[u8]], dict_kib: usize) -> Vec<u8> {
    zstd::dict::from_samples(samples, dict_kib << 10).unwrap_or_default()
}

/// Compresses `blocks` with `dict` (empty for none).
pub fn compress_with(blocks: Blocks, dict: &[u8]) -> Result<Blocks> {
    blocks
        .into_par_iter()
        .map_init(
            || zframe::block_compressor(LEVEL, dict),
            |c, (f, b)| -> Result<(u32, Vec<u8>)> {
                let c = c.as_mut().map_err(|e| anyhow::anyhow!("zstd: {e}"))?;
                Ok((f, c.compress(&b)?))
            },
        )
        .collect()
}

/// A blocked section's bytes (`omp_core::blocked`), and how many blocks it has.
pub fn blocked(count: usize, blocks: Blocks, dict_kib: usize) -> Result<(Vec<u8>, u64)> {
    let (frames, dict) = compress_blocks(blocks, dict_kib)?;
    let out = blocked_section(count as u32, &dict, &frames)?;
    Ok((out, frames.len() as u64))
}

/// `SGEO`'s blocks of about `block` bytes; the cursor starts at (0, 0) in each.
fn geometry_blocks(table: &Table, block: usize) -> Blocks {
    let mut out = Vec::new();
    let (mut cur, mut first) = (Vec::new(), 0u32);
    let mut cursor = [0i32; 2];
    for i in 0..table.len() {
        if cur.len() >= block {
            out.push((first, std::mem::take(&mut cur)));
            first = i as u32;
            cursor = [0, 0];
        }
        geometry(table.street(i), &mut cursor, &mut cur);
    }
    if !cur.is_empty() {
        out.push((first, cur));
    }
    out
}

/// The two sections' bytes and their sizes, with blocks of about `block` bytes.
pub fn sections(table: &Table, block: usize) -> Result<(Vec<u8>, Vec<u8>, Sizes)> {
    let n = table.len();
    let raw = |b: &Blocks| b.iter().map(|(_, b)| b.len() as u64).sum();
    let b = record_blocks(table, block);
    let sstr_raw = raw(&b);
    let (sstr, sstr_blocks) = blocked(n, b, DICT_KIB)?;
    let b = geometry_blocks(table, block);
    let sgeo_raw = raw(&b);
    let (sgeo, sgeo_blocks) = blocked(n, b, 0)?;
    let sizes = Sizes {
        block_kib: block >> 10,
        streets: n as u64,
        sstr_raw,
        sstr: sstr.len() as u64,
        sstr_blocks,
        sgeo_raw,
        sgeo: sgeo.len() as u64,
        sgeo_blocks,
    };
    Ok((sstr, sgeo, sizes))
}

/// A street record as decoded from `SSTR`.
#[cfg(test)]
#[derive(Debug, PartialEq)]
pub struct Record {
    pub class: u8,
    pub town_source: u8,
    pub name: String,
    pub town: String,
    pub admin: Option<u32>,
    pub length_m: u64,
    pub alt_names: Vec<String>,
    pub refs: Vec<String>,
}

pub fn string(r: &mut Reader) -> io::Result<String> {
    let n = r.count()?;
    String::from_utf8(r.bytes(n)?.to_vec()).map_err(|_| invalid("bad UTF-8"))
}

/// Blocks with their first street.
pub type Blocks = Vec<(u32, Vec<u8>)>;

/// The street count and decompressed blocks of a blocked section.
pub fn read_blocks(section: &[u8]) -> io::Result<(usize, Blocks)> {
    let u32_at = |i: usize| -> io::Result<u32> {
        section
            .get(i..i + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
            .ok_or_else(|| invalid("truncated block index"))
    };
    let count = u32_at(0)? as usize;
    let n = u32_at(4)? as usize;
    let (dict_at, dict_len) = (u32_at(8)? as usize, u32_at(12)? as usize);
    let dict = section
        .get(dict_at..dict_at + dict_len)
        .ok_or_else(|| invalid("dictionary past the end"))?;
    let mut dec = zstd::bulk::Decompressor::with_dictionary(dict)?;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let first = u32_at(FIXED + 12 * i)?;
        let offset = u32_at(FIXED + 4 + 12 * i)? as usize;
        let len = u32_at(FIXED + 8 + 12 * i)? as usize;
        let frame = section
            .get(offset..offset + len)
            .ok_or_else(|| invalid("block past the end"))?;
        let size = zstd::zstd_safe::get_frame_content_size(frame)
            .ok()
            .flatten()
            .ok_or_else(|| invalid("block without a content size"))? as usize;
        out.push((first, dec.decompress(frame, size)?));
    }
    Ok((count, out))
}

/// Every street in `SSTR` and `SGEO`, in order (for tests; the app reads them with
/// `omp_core`).
#[cfg(test)]
pub fn decode(sstr: &[u8], sgeo: &[u8]) -> io::Result<Vec<(Record, Vec<Vec<P>>)>> {
    let (count, blocks) = read_blocks(sstr)?;
    let mut records = Vec::with_capacity(count);
    for (first, b) in &blocks {
        if *first as usize != records.len() {
            return Err(invalid("SSTR block out of order"));
        }
        for s in omp_core::street::decode_records(b)? {
            records.push(Record {
                class: s.class,
                town_source: s.town_source as u8,
                name: s.name,
                town: s.town,
                admin: s.admin,
                length_m: s.length_m,
                alt_names: s.alt_names,
                refs: s.refs,
            });
        }
    }
    let (gcount, blocks) = read_blocks(sgeo)?;
    if gcount != count || records.len() != count {
        return Err(invalid("SSTR and SGEO counts differ"));
    }
    let mut parts_of: Vec<Vec<Vec<P>>> = Vec::with_capacity(count);
    for (first, b) in &blocks {
        if *first as usize != parts_of.len() {
            return Err(invalid("SGEO block out of order"));
        }
        let mut r = Reader::new(b);
        let mut cur = [0i32; 2];
        while !r.at_end() {
            let nparts = r.count()?;
            let mut parts = Vec::with_capacity(nparts);
            for _ in 0..nparts {
                let npts = r.count()?;
                let mut part = Vec::with_capacity(npts);
                for _ in 0..npts {
                    cur[0] += r.zvarint()?;
                    cur[1] += r.zvarint()?;
                    part.push([(cur[0] as u32) << SHIFT, (cur[1] as u32) << SHIFT]);
                }
                parts.push(part);
            }
            parts_of.push(parts);
        }
    }
    if parts_of.len() != count {
        return Err(invalid("SGEO holds a different number of streets"));
    }
    Ok(records.into_iter().zip(parts_of).collect())
}

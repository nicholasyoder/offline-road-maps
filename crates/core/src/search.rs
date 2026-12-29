//! The search sections (`SENT`, `STWN`, `SFST`, `SPST`, `docs/format.md`), and [`Search`],
//! which opens them with the admin, street, address and grid readers and answers the
//! lookups that need several: placing an address, resolving a house number, and what is
//! near a point.
//!
//! The `fst`, the towns and the block indexes stay in RAM (phase 2 decision 1); entries,
//! postings, streets and addresses are read with positioned reads into small caches.

use std::io;
use std::sync::Arc;

use crate::addr::{self, Address, Addresses, Loose, Range};
use crate::admin::Admin;
use crate::blocked::{Blocked, Cache, strings};
use crate::columns::{self, Text};
use crate::geo::{self, P};
use crate::grid::Grid;
use crate::normalize::{self, BEFORE};
use crate::pack::{Pack, Section};
use crate::street::{STEP_M, Spot, Streets};
use crate::varint::{Reader, invalid, undelta};
use crate::zframe;

pub const SENT: [u8; 4] = *b"SENT";
pub const STWN: [u8; 4] = *b"STWN";
pub const SFST: [u8; 4] = *b"SFST";
pub const SPST: [u8; 4] = *b"SPST";
/// The [`order_key`] of each `SENT` block's first entry.
pub const SKEY: [u8; 4] = *b"SKEY";
/// `SENT` points are in units of 2^6 world units.
pub const SHIFT: u32 = 6;
/// Decoded entry blocks kept, in bytes.
const CACHE_BYTES: usize = 12 << 20;
/// How far [`Index::town_near`] looks for a city or town, and for a village.
pub const TOWN_M: f64 = 25_000.0;
pub const VILLAGE_M: f64 = 10_000.0;

/// What an entry is (`SENT` `kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// An admin area no place node stands for; `class` is its level, `reference` its ID.
    Admin = 0,
    /// A `places` node; `reference` is the admin ID + 1 of the area it stands for, or 0.
    Place = 1,
    /// A street; `class` is its road class, `reference` its street ID.
    Street = 2,
    Poi = 3,
    /// `class` 0 five digits, 1 Canadian; `reference` metres holding 90% of its addresses.
    Postcode = 4,
    /// A `labels` feature: lake, river, park, …
    Feature = 5,
    /// A street known only from unattached addresses; `reference` as for postcodes.
    AddressStreet = 6,
}

impl Kind {
    pub fn from_code(c: u64) -> Option<Self> {
        Some(match c {
            0 => Self::Admin,
            1 => Self::Place,
            2 => Self::Street,
            3 => Self::Poi,
            4 => Self::Postcode,
            5 => Self::Feature,
            6 => Self::AddressStreet,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub kind: Kind,
    pub class: u16,
    pub importance: u8,
    pub name: String,
    /// To 2^6 world units.
    pub p: P,
    /// The deepest admin area holding it (for an area, its parent).
    pub admin: Option<u32>,
    /// Index into the towns.
    pub town: Option<u32>,
    pub reference: u64,
    pub alts: Vec<String>,
}

/// The tokens of one of an entry's names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    pub tokens: Vec<String>,
    /// The name they are of: 0 the entry's own, else 1 + the index of the alternative.
    pub of: usize,
}

impl AsRef<[String]> for Name {
    fn as_ref(&self) -> &[String] {
        &self.tokens
    }
}

/// The names an entry is found by, as their search tokens: its own, the alternatives in
/// order, and the other names of the routes among a street's ([`normalize::route_names`]).
/// `state` is the code of the state it is in. The postings hold all these tokens, and the
/// query compares with them.
pub fn entry_names(kind: Kind, name: &str, alts: &[String], state: Option<&str>) -> Vec<Name> {
    if kind == Kind::Postcode {
        let tokens = vec![normalize::postcode_token(name)];
        return vec![Name { tokens, of: 0 }];
    }
    let given = || std::iter::once(name).chain(alts.iter().map(String::as_str));
    let mut out: Vec<Name> = given()
        .enumerate()
        .map(|(of, n)| Name {
            tokens: normalize::search_tokens(n),
            of,
        })
        .collect();
    if matches!(kind, Kind::Street | Kind::AddressStreet) {
        for (of, n) in given().enumerate() {
            // Most names hold no number, and a search asks this of a thousand a keystroke.
            if !out[of].tokens.iter().any(|t| normalize::is_route_number(t)) {
                continue;
            }
            for tokens in normalize::route_names(n, state, of > 0) {
                let tokens = tokens.to_vec();
                if !out.iter().any(|o| o.tokens == tokens) {
                    out.push(Name { tokens, of });
                }
            }
        }
    }
    out
}

/// A token's postings: entry IDs, ascending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Postings {
    pub ids: Vec<u32>,
    /// Entries holding the token: more than `ids` when the list was read only in part.
    pub total: u64,
}

/// A `SENT` block: its numbers read, its names left as they are stored. A search wants a few
/// entries of each of hundreds of blocks, so a string is made only for those asked for.
pub struct Entries {
    records: Vec<Record>,
    /// The names, each ended by a zero byte: an entry's own, then its alternatives.
    names: Box<str>,
}

/// An [`Entry`] without its names.
struct Record {
    kind: Kind,
    importance: u8,
    class: u16,
    /// Where its names begin, and how many alternatives there are.
    names: u32,
    alts: u32,
    p: P,
    admin: Option<u32>,
    town: Option<u32>,
    reference: u64,
}

impl Entries {
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<Entry> {
        let r = self.records.get(i)?;
        let mut names = self.names[r.names as usize..]
            .split('\0')
            .map(str::to_owned);
        Some(Entry {
            kind: r.kind,
            class: r.class,
            importance: r.importance,
            name: names.next()?,
            p: r.p,
            admin: r.admin,
            town: r.town,
            reference: r.reference,
            alts: names.take(r.alts as usize).collect(),
        })
    }

    fn heap_bytes(&self) -> usize {
        self.records.capacity() * std::mem::size_of::<Record>() + self.names.len()
    }
}

/// Reads a `SENT` block.
pub fn decode_entries(raw: &[u8]) -> io::Result<Entries> {
    let [
        mut kinds,
        mut importances,
        mut points,
        mut admins,
        mut towns,
        mut references,
        mut alts,
        names,
    ] = columns::split(raw)?;
    let mut names = Text::new(names)?;
    let text = names;
    let mut out: Vec<Record> = Vec::new();
    let mut point = 0;
    let mut last = [0; 8];
    while !kinds.at_end() {
        let kc = kinds.varint()?;
        let kind = Kind::from_code(kc & 7).ok_or_else(|| invalid("bad entry kind"))?;
        let importance = importances.bytes(1)?[0];
        // Each importance bucket begins again at the start of the curve.
        if out
            .last()
            .is_some_and(|e| e.importance >> 4 != importance >> 4)
        {
            point = 0;
        }
        point = undelta(points.varint()?, point);
        let reference = &mut last[kind as usize];
        *reference = undelta(references.varint()?, *reference);
        let at = text.left() - names.left();
        let alts = alts.varint()?;
        names.skip(1)?;
        names.skip(alts)?;
        out.push(Record {
            kind,
            class: (kc >> 3) as u16,
            importance,
            names: at as u32,
            alts: alts as u32,
            p: geo::unmorton(point).map(|c| c << SHIFT),
            admin: admins.varint()?.checked_sub(1).map(|a| a as u32),
            town: towns.varint()?.checked_sub(1).map(|t| t as u32),
            reference: *reference,
        });
    }
    columns::finish(
        &[importances, points, admins, towns, references, alts],
        &[names],
    )?;
    out.shrink_to_fit();
    Ok(Entries {
        records: out,
        names: text.rest().into(),
    })
}

/// The order of entry IDs as one number: importance bucket, highest first, then the Morton
/// code of the stored point (whose low 12 bits are 0). IDs ascend with it.
pub fn order_key(importance: u8, p: P) -> u64 {
    (u64::from(15 - (importance >> 4)) << 52) | (geo::morton(p) >> 12)
}

/// Entries, towns and the token index.
pub struct Index {
    pack: Arc<Pack>,
    sent: Blocked,
    spst: Section,
    towns: Vec<String>,
    fst: fst::Map<Vec<u8>>,
    entries: Cache<usize, Entries>,
    /// Per `SENT` block, the [`order_key`] of its first entry, from `SKEY`.
    first_keys: Vec<u64>,
}

impl Index {
    pub fn open(pack: Arc<Pack>) -> io::Result<Option<Self>> {
        let sent = Blocked::open(&pack, SENT)?;
        let (Some(sent), Some(&skey), Some(&stwn), Some(&sfst), Some(&spst)) = (
            sent,
            pack.section(SKEY),
            pack.section(STWN),
            pack.section(SFST),
            pack.section(SPST),
        ) else {
            return Ok(None);
        };
        let raw = zframe::decompress(
            &mut zstd::zstd_safe::DCtx::create(),
            &pack.read_section(&stwn)?,
            None,
        )?;
        let towns = strings(&mut Reader::new(&raw))?;
        let fst = fst::Map::new(pack.read_section(&sfst)?).map_err(|_| invalid("bad SFST"))?;
        // `fst` trusts the bytes past its header and panics on damaged ones; its checksum
        // (5 MiB for North America) finds them first.
        fst.as_fst()
            .verify()
            .map_err(|_| invalid("SFST is damaged"))?;
        let raw = pack.read_section(&skey)?;
        let (keys, rest) = raw.as_chunks();
        if keys.len() != sent.blocks() || !rest.is_empty() {
            return Err(invalid("SKEY does not match SENT"));
        }
        let first_keys: Vec<u64> = keys.iter().map(|b| u64::from_le_bytes(*b)).collect();
        if !first_keys.is_sorted() {
            return Err(invalid("SKEY is out of order"));
        }
        Ok(Some(Self {
            pack,
            sent,
            spst,
            towns,
            fst,
            entries: Cache::new(CACHE_BYTES),
            first_keys,
        }))
    }

    pub fn count(&self) -> u32 {
        self.sent.count
    }

    pub fn towns(&self) -> &[String] {
        &self.towns
    }

    pub fn town(&self, i: u32) -> Option<&str> {
        self.towns.get(i as usize).map(String::as_str)
    }

    /// The token map, for prefix and fuzzy matching: token → offset of its postings.
    pub fn tokens(&self) -> &fst::Map<Vec<u8>> {
        &self.fst
    }

    fn block(&self, block: usize) -> io::Result<Arc<Entries>> {
        self.entries.get(block, || {
            let (raw, read) = self.sent.read(&self.pack, block)?;
            let v = decode_entries(&raw)?;
            let bytes = v.heap_bytes();
            Ok((v, bytes, read))
        })
    }

    pub fn entry(&self, id: u32) -> io::Result<Entry> {
        let block = self
            .sent
            .find(id)
            .filter(|_| id < self.count())
            .ok_or_else(|| invalid("no such entry"))?;
        self.block(block)?
            .get((id - self.sent.first(block)) as usize)
            .ok_or_else(|| invalid("SENT block holds fewer entries"))
    }

    /// Entry ID intervals, half open and ascending, holding every entry whose point is in
    /// one of `bboxes`, in every importance bucket. Entry IDs follow [`order_key`], so each
    /// bucket's part of a bbox is a few ID intervals; they are found from the blocks' first
    /// keys and are whole blocks, so they hold other entries too.
    pub fn intervals(&self, bboxes: &[[u32; 4]]) -> io::Result<Vec<(u32, u32)>> {
        self.intervals_from(bboxes, 0)
    }

    /// [`Self::intervals`] in the importance buckets that hold `min_importance` and up.
    fn intervals_from(
        &self,
        bboxes: &[[u32; 4]],
        min_importance: u8,
    ) -> io::Result<Vec<(u32, u32)>> {
        let mut ranges: Vec<(u64, u64)> = bboxes
            .iter()
            .flat_map(|b| geo::morton_ranges(*b))
            .map(|(lo, hi)| (lo >> 12, hi >> 12))
            .collect();
        ranges.sort_unstable();
        let mut out = Vec::new();
        let blocks = self.sent.blocks();
        for bucket in 0..=15 - u64::from(min_importance >> 4) {
            for &(lo, hi) in &ranges {
                let (klo, khi) = ((bucket << 52) | lo, (bucket << 52) | hi);
                let start = self
                    .first_keys
                    .partition_point(|&k| k < klo)
                    .saturating_sub(1);
                let end = self.first_keys.partition_point(|&k| k <= khi);
                if end > start {
                    let to = if end < blocks {
                        self.sent.first(end)
                    } else {
                        self.count()
                    };
                    out.push((self.sent.first(start), to));
                }
            }
        }
        out.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(out.len());
        for (a, b) in out {
            match merged.last_mut() {
                Some(last) if a <= last.1 => last.1 = last.1.max(b),
                _ => merged.push((a, b)),
            }
        }
        Ok(merged)
    }

    /// The entries in `bboxes`, with their IDs, in ID order.
    pub fn entries_in(&self, bboxes: &[[u32; 4]]) -> io::Result<Vec<(u32, Entry)>> {
        self.entries_from(bboxes, 0)
    }

    /// [`Self::entries_in`] of `min_importance` and up (and some below it).
    pub fn entries_from(
        &self,
        bboxes: &[[u32; 4]],
        min_importance: u8,
    ) -> io::Result<Vec<(u32, Entry)>> {
        let inside = |p: P| {
            bboxes
                .iter()
                .any(|b| b[0] <= p[0] && p[0] <= b[2] && b[1] <= p[1] && p[1] <= b[3])
        };
        let mut out = Vec::new();
        for (a, b) in self.intervals_from(bboxes, min_importance)? {
            let mut id = a;
            while id < b {
                let block = self.sent.find(id).ok_or_else(|| invalid("no such entry"))?;
                let first = self.sent.first(block);
                let entries = self.block(block)?;
                for (i, r) in entries
                    .records
                    .iter()
                    .enumerate()
                    .skip((id - first) as usize)
                {
                    let eid = first + i as u32;
                    if eid >= b {
                        break;
                    }
                    if inside(r.p) {
                        out.extend(entries.get(i).map(|e| (eid, e)));
                    }
                }
                let next = first.saturating_add(entries.len() as u32);
                if next <= id {
                    // A damaged index: going on would read this block again for good.
                    return Err(invalid("SENT block holds fewer entries"));
                }
                id = next;
            }
        }
        Ok(out)
    }

    /// The town a point is near, with its distance in metres, for where a day's driving
    /// ends (phase 4 step 4.5): the nearest city or town within [`TOWN_M`], else the
    /// nearest village within [`VILLAGE_M`]. `places` names the `places` layer's classes,
    /// from the schema.
    pub fn town_near(&self, p: P, places: &[String]) -> io::Result<Option<(Entry, f64)>> {
        let bbox = geo::bbox_around(p, TOWN_M);
        let mut best: Option<(u8, f64, Entry)> = None;
        // Villages are 105 and up, suburbs 95.
        for (_, e) in self.entries_from(&[bbox], 96)? {
            let rank = match places.get(e.class as usize).map(String::as_str) {
                _ if e.kind != Kind::Place => continue,
                Some("city" | "town") => 0,
                Some("village") => 1,
                _ => continue,
            };
            let d = geo::distance_m(geo::to_unit(p), geo::to_unit(e.p));
            let within = if rank == 0 { TOWN_M } else { VILLAGE_M };
            if d <= within && best.as_ref().is_none_or(|b| (rank, d) < (b.0, b.1)) {
                best = Some((rank, d, e));
            }
        }
        Ok(best.map(|(_, d, e)| (e, d)))
    }

    /// The postings of `token`, or `None` if no entry holds it.
    pub fn postings(&self, token: &str) -> io::Result<Option<Postings>> {
        match self.fst.get(token) {
            Some(offset) => self.postings_at(offset, usize::MAX).map(Some),
            None => Ok(None),
        }
    }

    /// The postings list at `offset` in `SPST` (an `fst` value), reading at most its first
    /// `limit` IDs, which are the most important.
    pub fn postings_at(&self, offset: u64, limit: usize) -> io::Result<Postings> {
        let len = self.spst.len;
        if offset >= len {
            return Err(invalid("postings past the end of SPST"));
        }
        let head = self
            .pack
            .read(self.spst.offset + offset, (len - offset).min(30) as usize)?;
        let mut r = Reader::new(&head);
        let (n, bytes) = (r.varint()?, r.varint()?);
        let at = offset + r.i as u64;
        if at.checked_add(bytes).is_none_or(|end| end > len) || n > bytes {
            return Err(invalid("postings list past the end of SPST"));
        }
        let take = n.min(limit as u64);
        let mut ids = Vec::with_capacity(take as usize);
        let (mut prev, mut pos) = (0u32, 0u64);
        // Of a list read in part, about as many bytes as its IDs take, then the rest.
        while (ids.len() as u64) < take {
            let left = take - ids.len() as u64;
            let guess = u128::from(left) * u128::from(bytes) / u128::from(n);
            let whole = take == n || guess < 4096;
            let want = if whole {
                left.saturating_mul(5)
            } else {
                guess as u64 + 16
            };
            let read = want.min(bytes - pos) as usize;
            let deltas = self.pack.read(self.spst.offset + at + pos, read)?;
            // A varint cut off at the end is read again with the next part.
            let end = deltas
                .iter()
                .rposition(|b| b & 0x80 == 0)
                .map_or(0, |i| i + 1);
            if end == 0 {
                return Err(invalid("postings list ends early"));
            }
            let mut d = Reader::new(&deltas[..end]);
            while (ids.len() as u64) < take && !d.at_end() {
                prev = prev
                    .checked_add(d.varint()? as u32)
                    .ok_or_else(|| invalid("posting out of range"))?;
                ids.push(prev);
            }
            pos += d.i as u64;
        }
        Ok(Postings { ids, total: n })
    }

    pub fn heap_bytes(&self) -> usize {
        self.sent.heap_bytes()
            + self.towns.iter().map(|t| 24 + t.capacity()).sum::<usize>()
            + self.fst.as_fst().as_bytes().len()
            + self.entries.held()
            + self.first_keys.len() * 8
    }

    pub fn bytes_read(&self) -> u64 {
        self.entries
            .bytes_read
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Where a house number on a street is.
#[derive(Clone, Debug, PartialEq)]
pub struct Located {
    pub p: P,
    /// Interpolated from a range, or an NAR blockface point.
    pub approx: bool,
    pub found: Found,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Found {
    Point(Address),
    Range(Range),
}

/// An address near a point.
#[derive(Clone, Debug, PartialEq)]
pub struct Nearby {
    pub p: P,
    pub dist_m: f64,
    pub address: NearAddress,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NearAddress {
    Street(Address),
    Loose(Loose),
}

/// Every reader search and "what's here" need, over one pack.
pub struct Search {
    pub index: Index,
    pub admin: Admin,
    pub streets: Streets,
    pub addresses: Option<Addresses>,
    pub grid: Grid,
    /// The pack's box: west, south, east, north, in units of 1e-7 degree.
    pub bbox: [i32; 4],
    /// The names and codes of states, provinces and countries, folded, with their area:
    /// made on the first query (`find`).
    pub(crate) states: std::sync::OnceLock<Vec<(String, u32)>>,
}

impl Search {
    /// Opens the search readers; `None` for a pack without search. The address sections are optional.
    pub fn open(pack: Arc<Pack>) -> io::Result<Option<Self>> {
        let (Some(index), Some(admin), Some(streets), Some(grid)) = (
            Index::open(pack.clone())?,
            Admin::open(pack.clone())?,
            Streets::open(pack.clone())?,
            Grid::open(pack.clone())?,
        ) else {
            return Ok(None);
        };
        let bbox = pack.info.bbox;
        let addresses = Addresses::open(pack)?;
        Ok(Some(Self {
            index,
            admin,
            streets,
            addresses,
            grid,
            bbox,
            states: std::sync::OnceLock::new(),
        }))
    }

    /// Where an address on a street is: the point at its offset.
    pub fn address_point(&self, a: &Address) -> io::Result<P> {
        Ok(self
            .streets
            .geometry(a.street)?
            .point_at(f64::from(a.offset) * STEP_M))
    }

    /// Number `number` (with `suffix`, "" for none) on `street`: its points if it has any
    /// (all of them, the exact suffix first), else the ranges holding it, interpolated.
    pub fn locate(&self, street: u32, number: u32, suffix: &str) -> io::Result<Vec<Located>> {
        let Some(addresses) = &self.addresses else {
            return Ok(Vec::new());
        };
        let geom = self.streets.geometry(street)?;
        let mut points: Vec<Address> = addresses
            .run(street)?
            .into_iter()
            .filter(|a| a.number == number)
            .collect();
        if !points.is_empty() {
            points.sort_by_key(|a| !a.suffix.eq_ignore_ascii_case(suffix));
            return Ok(points
                .into_iter()
                .map(|a| Located {
                    p: geom.point_at(f64::from(a.offset) * STEP_M),
                    approx: a.approx,
                    found: Found::Point(a),
                })
                .collect());
        }
        // Ranges hold plain numbers: 7168 between 7100 and 7198 says nothing of N7168.
        if suffix.contains(BEFORE) {
            return Ok(Vec::new());
        }
        Ok(addresses
            .ranges(street)?
            .into_iter()
            .filter(|r| r.holds(number))
            .map(|r| Located {
                p: geom.point_at(r.offset_of(number) * STEP_M),
                approx: true,
                found: Found::Range(r),
            })
            .collect())
    }

    /// The streets within `radius_m` of `p`, nearest first, with where `p` lies on each.
    pub fn streets_near(&self, p: P, radius_m: f64) -> io::Result<Vec<(u32, Spot)>> {
        self.streets.near(&self.grid, p, radius_m)
    }

    /// The point addresses within `radius_m` of `p`, on streets and unattached, nearest
    /// first. Ranges are not included.
    pub fn addresses_near(&self, p: P, radius_m: f64) -> io::Result<Vec<Nearby>> {
        let Some(addresses) = &self.addresses else {
            return Ok(Vec::new());
        };
        let mpu = geo::metres_per_unit(p);
        let cells = self.grid.around(p, radius_m)?;
        let mut out = Vec::new();
        for (s, _) in self.streets_near(p, radius_m)? {
            let geom = self.streets.geometry(s)?;
            for a in addresses.run(s)? {
                let q = geom.point_at(f64::from(a.offset) * STEP_M);
                let d = geo::dist(p, q) * mpu;
                if d <= radius_m {
                    out.push(Nearby {
                        p: q,
                        dist_m: d,
                        address: NearAddress::Street(a),
                    });
                }
            }
        }
        for ((x, y), c) in cells {
            if !c.loose {
                continue;
            }
            for l in addresses.loose_in(loose_cell(x, y))? {
                let d = geo::dist(p, l.p) * mpu;
                if d <= radius_m {
                    out.push(Nearby {
                        p: l.p,
                        dist_m: d,
                        address: NearAddress::Loose(l),
                    });
                }
            }
        }
        out.sort_by(|a, b| a.dist_m.total_cmp(&b.dist_m));
        Ok(out)
    }

    /// Bytes the readers hold in RAM: the `fst`, tables, block indexes and caches.
    pub fn heap_bytes(&self) -> usize {
        self.index.heap_bytes()
            + self.admin.heap_bytes()
            + self.streets.heap_bytes()
            + self.addresses.as_ref().map_or(0, Addresses::heap_bytes)
            + self.grid.heap_bytes()
            + self
                .states
                .get()
                .map_or(0, |v| v.iter().map(|(n, _)| 32 + n.capacity()).sum())
    }

    /// Compressed bytes read from the pack into the caches so far.
    pub fn bytes_read(&self) -> u64 {
        self.index.bytes_read()
            + self.admin.bytes_read()
            + self.streets.bytes_read()
            + self.addresses.as_ref().map_or(0, Addresses::bytes_read)
            + self.grid.bytes_read()
    }
}

/// The `ALSE` cell of a grid cell: both are z14.
pub fn loose_cell(x: u32, y: u32) -> u32 {
    debug_assert_eq!(u32::from(crate::grid::ZOOM), addr::CELL_ZOOM);
    geo::morton([x, y]) as u32
}

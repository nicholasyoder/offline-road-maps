//! The street table (phase 2 step 2.2, decision 2): one record per street, shared by search,
//! addresses, "what's here" and later routing, each with its own simplified geometry.
//! Addresses are offsets along that geometry. `omp-builder streets` reads a PBF and reports
//! counts and section sizes.
//!
//! A street is a run of connected named ways with the same normalized `name`, as in the
//! address spike, with two changes: it is split where its postal town changes (the town its
//! addresses give, step 2.1) or, where it has no addresses, at a city boundary (admin 8);
//! and it is split at about [`STREET_MAX_M`]. Ways are first cut into **pieces** where they
//! cross an admin 8 boundary and every [`PIECE_MAX_M`], and streets are made of pieces.
//!
//! The table, and what building it needs, are flat arrays with names as indexes, so that
//! North America's ten million streets fit a small machine (docs/dev/builder-memory-plan.md,
//! M3). Metres along a street are worked out when needed.

pub mod encode;
pub mod grid;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Args;
use omp_core::geo::{self, dist};
use omp_core::normalize::street_key;
use rayon::prelude::*;
use serde::Serialize;

use crate::addr::merge::Vote;
use crate::addr::names::Names;
use crate::addr::osm::{self, HIGHWAYS, WayRef, Ways};
use crate::addr::streets::morton;
use crate::admin::towns::{self, FALLBACK, Fallbacks, Located, Source, Town};
use crate::admin::{self, Admin};
use crate::geom::{self, P};
use crate::pbf::Pbf;
use crate::spill::{self, Spill};
use crate::tally::Tally;
use crate::{peak_rss_mib, release_memory};

/// Ways are cut into pieces at most about this long, so a long way can be split.
pub const PIECE_MAX_M: f64 = 5_000.0;
/// A street stops growing once it is this long, so a 200 km rural route is not one record.
pub const STREET_MAX_M: f64 = 20_000.0;
/// Douglas–Peucker tolerance of the stored geometry (addresses are quantized to 5 m).
pub const SIMPLIFY_M: f64 = 2.0;
/// Stored points are in units of 2^[`SHIFT`] world units; address offsets in steps of
/// [`STEP_M`] (`ASTR`), each part starting on a fresh step, so a rounded offset belongs to one
/// part only. Both are the format's, from `omp_core`.
pub use omp_core::street::{SHIFT, STEP_M};

/// No admin area, street or other index.
const NONE: u32 = u32::MAX;
/// Ways cut by one task.
const TASK_WAYS: usize = 4096;
/// Streets built at once, before they are moved into the flat arrays.
const BATCH_STREETS: usize = 1 << 17;

/// A street's record in [`Table`]; [`Street`] reads it.
#[derive(Clone, Copy)]
struct Rec {
    /// Into [`Table::names`] and [`Table::towns`].
    name: u32,
    town: u32,
    /// Or [`NONE`].
    admin: u32,
    /// `alts` alternate names, then `refs` refs, from here in [`Table::more`].
    more: u32,
    alts: u32,
    refs: u32,
    /// Its first part, and how many.
    part: u32,
    parts: u32,
    class: u8,
    town_source: Source,
}

/// A street of a [`Table`].
#[derive(Clone, Copy)]
pub struct Street<'a> {
    table: &'a Table,
    rec: &'a Rec,
}

impl<'a> Street<'a> {
    /// The commonest `name` of its ways, by length (or the first alternate or ref).
    pub fn name(self) -> &'a str {
        self.table.names.get(self.rec.name)
    }

    /// Other names of its ways whose key differs from `name`'s, sorted.
    pub fn alt_names(self) -> impl ExactSizeIterator<Item = &'a str> {
        self.more(self.rec.more, self.rec.alts)
    }

    /// Sorted.
    pub fn refs(self) -> impl ExactSizeIterator<Item = &'a str> {
        self.more(self.rec.more + self.rec.alts, self.rec.refs)
    }

    fn more(self, from: u32, n: u32) -> impl ExactSizeIterator<Item = &'a str> {
        let t = self.table;
        t.more[from as usize..(from + n) as usize]
            .iter()
            .map(|&n| t.names.get(n))
    }

    /// The most important [`HIGHWAYS`] class of its ways.
    pub fn class(self) -> u8 {
        self.rec.class
    }

    pub fn town(self) -> &'a str {
        &self.table.towns[self.rec.town as usize]
    }

    pub fn town_source(self) -> Source {
        self.rec.town_source
    }

    /// The deepest admin area holding its middle point.
    pub fn admin(self) -> Option<u32> {
        (self.rec.admin != NONE).then_some(self.rec.admin)
    }

    /// Stored points (multiples of 2^[`SHIFT`]) of each part; offsets run on from one part
    /// to the next.
    pub fn parts(self) -> impl ExactSizeIterator<Item = &'a [P]> {
        let geo = &self.table.geo;
        self.part_ids().map(|k| geo.part(k))
    }

    fn part_ids(self) -> std::ops::Range<usize> {
        self.rec.part as usize..(self.rec.part + self.rec.parts) as usize
    }

    /// Metres per world unit along the street: those at its first point.
    fn mpu(self) -> f64 {
        geom::metres_per_unit(self.table.geo.part(self.rec.part as usize)[0])
    }

    pub fn length_m(self) -> f64 {
        let k = self.part_ids().end - 1;
        let part = self.table.geo.part(k);
        walk(part, self.table.geo.start_m[k], self.mpu(), part.len() - 1)
    }

    /// The point `m` metres along it, clamped to its ends.
    pub fn point_at(self, m: f64) -> P {
        self.table.geo.point_at(self.part_ids(), self.mpu(), m)
    }
}

/// The geometry of streets, part after part. Offsets along a street are metres as the app
/// computes them: segment lengths in world units times the metres per unit at the street's
/// first point. Its part 0 starts at 0; part k + 1 at `STEP_M × (⌈end of part k / STEP_M⌉ + 1)`.
#[derive(Default)]
struct Geo {
    points: Vec<P>,
    /// Where each part ends in `points`; it starts where the one before ends.
    end: Vec<u32>,
    /// The offset each part starts at.
    start_m: Vec<f64>,
}

impl Geo {
    fn part(&self, k: usize) -> &[P] {
        let from = k.checked_sub(1).map_or(0, |p| self.end[p]);
        &self.points[from as usize..self.end[k] as usize]
    }

    /// Appends a street's parts.
    fn push<'a>(&mut self, parts: impl Iterator<Item = &'a [P]>) {
        let mut mpu = None;
        let mut at = 0.0;
        for part in parts {
            let mpu = match mpu {
                Some(m) => {
                    at = STEP_M * ((at / STEP_M).ceil() + 1.0);
                    m
                }
                None => *mpu.insert(geom::metres_per_unit(part[0])),
            };
            self.start_m.push(at);
            self.points.extend_from_slice(part);
            self.end
                .push(u32::try_from(self.points.len()).expect("fewer than 2^32 stored points"));
            at = walk(part, at, mpu, part.len() - 1);
        }
    }

    /// The point `m` metres along the street of parts `parts`: on the last part that starts at
    /// or before `m`, clamped to its ends.
    fn point_at(&self, parts: std::ops::Range<usize>, mpu: f64, m: f64) -> P {
        let before = self.start_m[parts.clone()].partition_point(|&s| s <= m);
        let k = parts.start + before.saturating_sub(1);
        let part = self.part(k);
        let mut from = self.start_m[k];
        for i in 1..part.len() {
            let (a, b) = (part[i - 1], part[i]);
            let to = from + dist(a, b) * mpu;
            if to >= m || i == part.len() - 1 {
                let seg = to - from;
                let t = if seg > 0.0 {
                    ((m - from) / seg).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let lerp =
                    |a: u32, b: u32| (f64::from(a) + (f64::from(b) - f64::from(a)) * t) as u32;
                return [lerp(a[0], b[0]), lerp(a[1], b[1])];
            }
            from = to;
        }
        part[0]
    }
}

/// The offset of point `i` of a part that starts at offset `at`.
fn walk(part: &[P], at: f64, mpu: f64, i: usize) -> f64 {
    part[..=i]
        .windows(2)
        .fold(at, |at, w| at + dist(w[0], w[1]) * mpu)
}

/// Which street each piece of a way is in: `(OSM way ID, first vertex, street)`, sorted, so
/// routing can name its segments once the table is gone. Vertex indices count the way's
/// nodes that have a location, as both the street and the graph reads do.
#[derive(Default)]
pub struct WayStreets(pub Vec<(i64, u32, u32)>);

impl WayStreets {
    /// The street of way `way` at its vertex `vertex`.
    pub fn street(&self, way: i64, vertex: u32) -> Option<u32> {
        let i = self.0.partition_point(|&(w, v, _)| (w, v) <= (way, vertex));
        let &(w, _, s) = self.0.get(i.checked_sub(1)?)?;
        (w == way).then_some(s)
    }
}

/// Where a point lies relative to a street.
#[derive(Clone, Copy, Debug)]
pub struct Spot {
    pub street: u32,
    pub offset_m: f64,
    /// On the left when walking in the offset direction.
    pub left: bool,
}

/// A point projected onto one part of a street, before its offset is worked out.
struct Projected {
    /// The segment, by its first point, and how far along it (0–1).
    seg: usize,
    t: f64,
    dist_m: f64,
    left: bool,
}

/// Projects `p` onto points `lo..=hi` of `part`.
fn project(part: &[P], mpu: f64, lo: usize, hi: usize, p: P) -> Projected {
    if lo == hi {
        return Projected {
            seg: lo,
            t: 0.0,
            dist_m: dist(part[lo], p) * mpu,
            left: false,
        };
    }
    let q = geo::xy(p);
    let mut best = (f64::INFINITY, lo, 0.0, false);
    for i in lo..hi {
        let (a, b) = (geo::xy(part[i]), geo::xy(part[i + 1]));
        let (t, f) = geo::seg_nearest(q, a, b);
        let d2 = (q[0] - f[0]).powi(2) + (q[1] - f[1]).powi(2);
        if d2 < best.0 {
            best = (d2, i, t, geo::left_of(q, a, b));
        }
    }
    Projected {
        seg: best.1,
        t: best.2,
        dist_m: best.0.sqrt() * mpu,
        left: best.3,
    }
}

/// A run of a way's vertices inside one street part, between stored points `lo..=hi` of the
/// part.
#[derive(Clone, Copy)]
struct Piece {
    /// Its first vertex in its way.
    from: u32,
    street: u32,
    part: u32,
    lo: u32,
    hi: u32,
}

#[derive(Serialize, Default)]
pub struct Stats {
    pub ways: u64,
    pub way_vertices: u64,
    pub pieces: u64,
    /// Cuts where a way enters another admin 8 area, and at [`PIECE_MAX_M`].
    pub cuts_area: u64,
    pub cuts_length: u64,
    pub streets: u64,
    /// Streets labelled by their addresses' postal town, and by their admin 8 area.
    pub by_postal_town: u64,
    pub by_area: u64,
    /// Streets that stopped growing at [`STREET_MAX_M`].
    pub capped: u64,
    pub parts: u64,
    pub multi_part: u64,
    pub max_parts: u64,
    pub stored_points: u64,
    pub length_km: f64,
    pub longest_m: f64,
    pub with_alt_names: u64,
    pub with_refs: u64,
    pub without_admin: u64,
    pub town_by_source: BTreeMap<Source, u64>,
    /// Streets per class name.
    pub classes: BTreeMap<String, u64>,
    /// The postal towns' spellings, one for each area it is found in.
    pub towns: Tally,
    pub build_s: f64,
}

/// The street table, with what is needed to place addresses on it.
pub struct Table {
    recs: Vec<Rec>,
    geo: Geo,
    /// The ways' names, and the towns' ("" for none).
    names: Names,
    towns: Vec<String>,
    more: Vec<u32>,
    way_ids: Vec<i64>,
    pieces: Vec<Piece>,
    /// Pieces of way `w`: `way_pieces[way_start[w]..way_start[w + 1]]`.
    way_start: Vec<u32>,
    pub stats: Stats,
}

/// A piece before it is in a street.
#[derive(Clone, Copy)]
struct Cut {
    way: u32,
    from: u32,
    to: u32,
    /// Its admin 8 area, or [`NONE`].
    area: u32,
    length_m: f64,
}

impl Cut {
    fn coords<'a>(&self, ways: &'a Ways) -> &'a [P] {
        &ways.at(self.way as usize).coords[self.from as usize..=self.to as usize]
    }

    /// Its middle vertex.
    fn mid(&self, ways: &Ways) -> P {
        ways.at(self.way as usize).coords[(self.from as usize + self.to as usize) / 2]
    }
}

/// Cuts way `w` where it enters another admin 8 area and every [`PIECE_MAX_M`], and adds to
/// the number of each kind of cut.
fn cut_way(w: u32, way: WayRef, admin: &Admin, out: &mut Vec<Cut>, counts: &mut [u64; 2]) {
    let area8 = |p: P| admin.at_level(&admin.chain(p), 8).unwrap_or(NONE);
    let c = way.coords;
    let mpu = geom::metres_per_unit(c[0]);
    let (mut start, mut area, mut len) = (0, area8(c[0]), 0.0);
    for i in 1..c.len() {
        len += dist(c[i - 1], c[i]) * mpu;
        if i == c.len() - 1 {
            break;
        }
        let a = area8(c[i]);
        let by_area = a != area;
        let by_length = len >= PIECE_MAX_M;
        if by_area || by_length {
            counts[usize::from(!by_area)] += 1;
            out.push(Cut {
                way: w,
                from: start,
                to: i as u32,
                area,
                length_m: len,
            });
            (start, area, len) = (i as u32, a, 0.0);
        }
    }
    out.push(Cut {
        way: w,
        from: start,
        to: c.len() as u32 - 1,
        area,
        length_m: len,
    });
}

/// Finds the pieces of one key that start or end at a node.
struct EndIndex {
    /// `(node, key, piece)`, sorted.
    ends: Vec<(i64, u32, u32)>,
    /// `starts[b]` is the first end whose node is in bucket `b` or later; a bucket is
    /// 2^`shift` node IDs.
    starts: Vec<u32>,
    shift: u32,
}

impl EndIndex {
    const MAX_BUCKETS: i64 = 1 << 25;

    fn new(mut ends: Vec<(i64, u32, u32)>) -> Self {
        ends.par_sort_unstable();
        ends.dedup();
        // The node sets hold no negative IDs, so no way has one.
        let max = ends.last().map_or(0, |e| e.0);
        let mut shift = 0;
        while max >> shift >= Self::MAX_BUCKETS {
            shift += 1;
        }
        let mut starts = vec![0; (max >> shift) as usize + 2];
        for e in &ends {
            starts[(e.0 >> shift) as usize + 1] += 1;
        }
        for b in 1..starts.len() {
            starts[b] += starts[b - 1];
        }
        Self {
            ends,
            starts,
            shift,
        }
    }

    fn at(&self, node: i64, key: u32) -> impl Iterator<Item = u32> {
        let b = (node >> self.shift) as usize;
        let bucket = match self.starts.get(b..b + 2) {
            Some(s) => &self.ends[s[0] as usize..s[1] as usize],
            None => &[],
        };
        let from = bucket.partition_point(|e| (e.0, e.1) < (node, key));
        bucket[from..]
            .iter()
            .take_while(move |e| (e.0, e.1) == (node, key))
            .map(|e| e.2)
    }
}

/// The pieces of the ways, and which touch.
struct Pieces {
    ways: Ways,
    cuts: Vec<Cut>,
    /// The nodes each piece starts and ends at.
    ends: Vec<[i64; 2]>,
    /// The key of each of the ways' names. Keys are numbered by the first way with them.
    key_of: Vec<u32>,
}

impl Pieces {
    /// The key of a piece's way: that of its `name`.
    fn key(&self, piece: u32) -> u32 {
        let way = self.cuts[piece as usize].way;
        self.key_of[self.ways.at(way as usize).names[0] as usize]
    }
}

/// One street built from its pieces, with names as indexes into the ways' names.
struct Built {
    name: u32,
    alts: Vec<u32>,
    refs: Vec<u32>,
    class: u8,
    parts: Vec<Vec<P>>,
    /// `(piece, part, lo, hi)`.
    placed: Vec<(u32, u32, u32, u32)>,
    first_way: i64,
}

/// Chains the pieces of one street into parts: from a free end (the westmost), on through
/// the straightest unused piece at each end, until none is left.
fn chain_parts(pieces: &Pieces, members: &[u32]) -> Vec<Vec<(u32, bool)>> {
    let ends = |m: u32| pieces.ends[m as usize].into();
    let coords = |m: u32| pieces.cuts[m as usize].coords(&pieces.ways);
    let mut at: HashMap<i64, Vec<usize>> = HashMap::new();
    for (k, &m) in members.iter().enumerate() {
        let (a, b) = ends(m);
        at.entry(a).or_default().push(k);
        if b != a {
            at.entry(b).or_default().push(k);
        }
    }
    // The points of piece k from its start (or its end, if reversed).
    let pts = |k: usize, rev: bool| -> Vec<P> {
        let s = coords(members[k]);
        if rev {
            s.iter().rev().copied().collect()
        } else {
            s.to_vec()
        }
    };
    let mut used = vec![false; members.len()];
    let mut left = members.len();
    let mut parts = Vec::new();
    while left > 0 {
        let free = |node: i64, used: &[bool]| at[&node].iter().filter(|&&k| !used[k]).count();
        // Start at a free end if there is one, the westmost; else the westmost start.
        let mut start: Option<(P, usize, bool)> = None;
        for k in (0..members.len()).filter(|&k| !used[k]) {
            let (a, b) = ends(members[k]);
            let s = coords(members[k]);
            for (node, p, rev) in [(a, s[0], false), (b, s[s.len() - 1], true)] {
                if free(node, &used) == 1 && start.is_none_or(|s| (p, k) < (s.0, s.1)) {
                    start = Some((p, k, rev));
                }
            }
        }
        let (_, k0, rev0) = start.unwrap_or_else(|| {
            let k = (0..members.len())
                .filter(|&k| !used[k])
                .min_by_key(|&k| (coords(members[k])[0], k))
                .unwrap();
            ([0, 0], k, false)
        });
        used[k0] = true;
        left -= 1;
        let mut part: VecDeque<(usize, bool)> = VecDeque::from([(k0, rev0)]);
        // Extend at the tail, then at the head. An oriented piece runs from its start node
        // to its end node.
        let start_end = |k: usize, rev: bool| {
            let (a, b) = ends(members[k]);
            if rev { (b, a) } else { (a, b) }
        };
        for forward in [true, false] {
            loop {
                let (k, rev) = if forward {
                    *part.back().unwrap()
                } else {
                    *part.front().unwrap()
                };
                let p = pts(k, rev);
                let n = p.len();
                // The node to go on from, and the direction arriving at it.
                let (node, dir) = if forward {
                    (start_end(k, rev).1, (p[n - 2], p[n - 1]))
                } else {
                    (start_end(k, rev).0, (p[1], p[0]))
                };
                let mut best: Option<(f64, usize, bool)> = None;
                for &j in at.get(&node).into_iter().flatten() {
                    if used[j] {
                        continue;
                    }
                    // Forward, the next piece starts at `node`; backward, it ends there.
                    let (ja, jb) = ends(members[j]);
                    let jrev = if forward { ja != node } else { jb != node };
                    let q = pts(j, jrev);
                    let m = q.len();
                    let out = if forward {
                        (q[0], q[1])
                    } else {
                        (q[m - 1], q[m - 2])
                    };
                    let turn = angle(dir, out);
                    if best.is_none_or(|b| (turn, j) < (b.0, b.1)) {
                        best = Some((turn, j, jrev));
                    }
                }
                let Some((_, j, jrev)) = best else { break };
                used[j] = true;
                left -= 1;
                if forward {
                    part.push_back((j, jrev));
                } else {
                    part.push_front((j, jrev));
                }
            }
        }
        parts.push(part.into_iter().map(|(k, rev)| (members[k], rev)).collect());
    }
    parts
}

/// The turn between two directions, in radians (0 = straight on).
fn angle(a: (P, P), b: (P, P)) -> f64 {
    let d = |s: (P, P)| {
        (
            f64::from(s.1[0]) - f64::from(s.0[0]),
            f64::from(s.1[1]) - f64::from(s.0[1]),
        )
    };
    let (u, v) = (d(a), d(b));
    let (nu, nv) = (u.0.hypot(u.1), v.0.hypot(v.1));
    if nu == 0.0 || nv == 0.0 {
        return std::f64::consts::PI;
    }
    ((u.0 * v.0 + u.1 * v.1) / (nu * nv))
        .clamp(-1.0, 1.0)
        .acos()
}

/// Builds one street from its pieces: parts, stored points, names and class.
fn build_street(pieces: &Pieces, members: &[u32]) -> Built {
    let Pieces { ways, cuts, .. } = pieces;
    let chained = chain_parts(pieces, members);
    let mut parts = Vec::with_capacity(chained.len());
    let mut placed = Vec::with_capacity(members.len());
    for (pi, pieces) in chained.iter().enumerate() {
        // Concatenated vertices, and where each piece starts and ends in them.
        let mut line: Vec<P> = Vec::new();
        let mut spans = Vec::with_capacity(pieces.len());
        for &(m, rev) in pieces {
            let s = cuts[m as usize].coords(ways);
            // Each piece after the first shares its first point with the line's last.
            let skip = usize::from(!line.is_empty());
            let start = line.len() - skip;
            if rev {
                line.extend(s.iter().rev().skip(skip));
            } else {
                line.extend(s.iter().skip(skip));
            }
            spans.push((m, start, line.len() - 1));
        }
        // Quantize, dropping repeats, then simplify.
        let mut q: Vec<P> = Vec::with_capacity(line.len());
        let mut qi = Vec::with_capacity(line.len());
        for p in &line {
            let s = [(p[0] >> SHIFT) << SHIFT, (p[1] >> SHIFT) << SHIFT];
            if q.last() != Some(&s) {
                q.push(s);
            }
            qi.push(q.len() - 1);
        }
        let tolerance = SIMPLIFY_M / geom::metres_per_unit(q[0]);
        let kept = geom::simplify_kept(&q, tolerance);
        let stored: Vec<P> = kept.iter().map(|&i| q[i]).collect();
        for (m, a, b) in spans {
            let (qa, qb) = (qi[a], qi[b]);
            let mut lo = kept.partition_point(|&k| k <= qa) - 1;
            let mut hi = kept.partition_point(|&k| k < qb).min(kept.len() - 1);
            if lo == hi && stored.len() > 1 {
                if hi + 1 < stored.len() {
                    hi += 1;
                } else {
                    lo -= 1;
                }
            }
            placed.push((m, pi as u32, lo as u32, hi as u32));
        }
        parts.push(stored);
    }

    // Names: the commonest `name` by length; the others whose key differs, and refs.
    let text = |n: u32| ways.names().get(n);
    let mut by_name: HashMap<u32, f64> = HashMap::new();
    let mut alts: Vec<u32> = Vec::new();
    let mut refs: Vec<u32> = Vec::new();
    let mut class = u8::MAX;
    for &m in members {
        let c = &cuts[m as usize];
        let w = ways.at(c.way as usize);
        *by_name.entry(w.names[0]).or_default() += c.length_m;
        alts.extend(&w.names[1..w.nnames.max(1)]);
        refs.extend(&w.names[w.nnames.max(1)..]);
        if w.nnames == 0 {
            // A way with only refs is named by its first.
            refs.push(w.names[0]);
        }
        class = class.min(w.class);
    }
    let name = by_name
        .iter()
        .max_by(|a, b| a.1.total_cmp(b.1).then(text(*b.0).cmp(text(*a.0))))
        .map(|(&n, _)| n)
        .unwrap();
    alts.extend(by_name.keys());
    // The same text has the same index.
    for list in [&mut alts, &mut refs] {
        list.sort_unstable_by_key(|&n| text(n));
        list.dedup();
        list.retain(|&n| n != name);
    }
    let key = pieces.key(members[0]);
    alts.retain(|&a| pieces.key_of[a as usize] != key);
    let first_way = members
        .iter()
        .map(|&m| ways.at(cuts[m as usize].way as usize).id)
        .min()
        .unwrap();
    Built {
        name,
        alts,
        refs,
        class,
        parts,
        placed,
        first_way,
    }
}

/// The town names of the table, each once.
struct TownNames {
    list: Vec<String>,
    ids: HashMap<String, u32>,
}

impl TownNames {
    fn new(towns: &[Town]) -> Self {
        let list: Vec<String> = towns.iter().map(|t| t.name.clone()).collect();
        // Towns with different keys have different names.
        let ids = list.iter().cloned().zip(0..).collect();
        Self { list, ids }
    }

    fn intern(&mut self, name: String) -> u32 {
        let n = self.list.len() as u32;
        *self.ids.entry(name).or_insert_with_key(|name| {
            self.list.push(name.clone());
            n
        })
    }
}

/// Postal town votes, and the cities they index.
pub type Votes<'a> = (&'a Spill<Vote>, &'a Names);

impl Table {
    /// Builds the table from all street ways, and the `votes` of the addresses if there are
    /// any.
    pub fn build(mut ways: Ways, admin: &Admin, votes: Option<Votes>) -> Result<Self> {
        let start = Instant::now();
        let mut stats = Stats {
            ways: ways.len() as u64,
            way_vertices: ways.points() as u64,
            ..Default::default()
        };

        let key_of = name_keys(&ways);
        let (cuts, way_start) = cut_ways(&ways, admin, &mut stats);
        stats.pieces = cuts.len() as u64;
        let ends = cuts
            .par_iter()
            .map(|c| {
                let r = ways.at(c.way as usize).refs;
                [r[c.from as usize], r[c.to as usize]]
            })
            .collect();
        release_memory();
        let mut pieces = Pieces {
            ways,
            cuts,
            ends,
            key_of,
        };
        let (adj_start, adj) = touching(&pieces);
        ways = std::mem::take(&mut pieces.ways);
        ways.drop_refs();
        pieces.ways = ways;
        let neighbours = |i: usize| &adj[adj_start[i] as usize..adj_start[i + 1] as usize];
        let cuts = &pieces.cuts;

        // The postal town of each piece, as an index into `postal_towns`.
        let (postal_towns, postal) = match votes {
            Some(v) => postal_towns(&pieces, &way_start, admin, v, &mut stats.towns)?,
            None => (Vec::new(), vec![NONE; cuts.len()]),
        };
        release_memory();

        // Labels: the postal town, spread to touching pieces in the same admin 8 area
        // that have none; else the admin 8 area.
        const AREA: u64 = 1 << 32;
        const UNLABELLED: u64 = u64::MAX;
        let mut label: Vec<u64> = postal
            .iter()
            .map(|&p| if p == NONE { UNLABELLED } else { p.into() })
            .collect();
        drop(postal);
        let mut queue: VecDeque<u32> = (0..cuts.len() as u32)
            .filter(|&i| label[i as usize] != UNLABELLED)
            .collect();
        while let Some(i) = queue.pop_front() {
            let i = i as usize;
            for &j in neighbours(i) {
                if label[j as usize] == UNLABELLED && cuts[j as usize].area == cuts[i].area {
                    label[j as usize] = label[i];
                    queue.push_back(j);
                }
            }
        }
        for (l, c) in label.iter_mut().zip(cuts) {
            if *l == UNLABELLED {
                *l = AREA | u64::from(c.area);
            }
        }

        // Streets: touching pieces with the same label, up to the length cap. Street `g`'s
        // pieces are `members[group_start[g]..group_start[g + 1]]`.
        let mut in_street = vec![false; cuts.len()];
        let mut stamp = vec![NONE; cuts.len()];
        let mut members: Vec<u32> = Vec::with_capacity(cuts.len());
        let mut group_start: Vec<u32> = vec![0];
        for seed in 0..cuts.len() {
            if in_street[seed] {
                continue;
            }
            let g = group_start.len() as u32;
            let mut total = 0.0;
            queue.clear();
            queue.push_back(seed as u32);
            stamp[seed] = g;
            while let Some(i) = queue.pop_front() {
                if total >= STREET_MAX_M {
                    stats.capped += 1;
                    break;
                }
                members.push(i);
                let i = i as usize;
                in_street[i] = true;
                total += cuts[i].length_m;
                for &j in neighbours(i) {
                    let k = j as usize;
                    if !in_street[k] && stamp[k] != g && label[k] == label[i] {
                        stamp[k] = g;
                        queue.push_back(j);
                    }
                }
            }
            if label[seed] & AREA == 0 {
                stats.by_postal_town += 1;
            } else {
                stats.by_area += 1;
            }
            group_start.push(members.len() as u32);
        }
        drop((stamp, in_street, queue, adj, adj_start));
        let count = group_start.len() - 1;
        let group = |g: usize| &members[group_start[g] as usize..group_start[g + 1] as usize];

        // The streets in the order found, and for each its place in the final order (its
        // middle point on a Morton curve, its key and its first way) and in the admin areas.
        let mut recs: Vec<Rec> = Vec::with_capacity(count);
        let mut geo = Geo::default();
        let mut more: Vec<u32> = Vec::new();
        let mut rows: Vec<Located> = Vec::with_capacity(count);
        let mut sort_keys: Vec<(u64, u32, i64)> = Vec::with_capacity(count);
        let mut placed = vec![
            Piece {
                from: 0,
                street: NONE,
                part: 0,
                lo: 0,
                hi: 0
            };
            cuts.len()
        ];
        for from in (0..count).step_by(BATCH_STREETS) {
            let built: Vec<Built> = (from..count.min(from + BATCH_STREETS))
                .into_par_iter()
                .map(|g| build_street(&pieces, group(g)))
                .collect();
            for (g, b) in (from..).zip(built) {
                for (m, part, lo, hi) in b.placed {
                    placed[m as usize] = Piece {
                        from: cuts[m as usize].from,
                        street: g as u32,
                        part,
                        lo,
                        hi,
                    };
                }
                recs.push(Rec {
                    name: b.name,
                    town: NONE,
                    admin: NONE,
                    more: more.len() as u32,
                    alts: b.alts.len() as u32,
                    refs: b.refs.len() as u32,
                    part: geo.end.len() as u32,
                    parts: b.parts.len() as u32,
                    class: b.class,
                    town_source: Source::None,
                });
                more.extend(b.alts.iter().chain(&b.refs));
                geo.push(b.parts.iter().map(Vec::as_slice));
                // The point comes below.
                sort_keys.push((0, pieces.key(group(g)[0]), b.first_way));
            }
            let mids: Vec<(P, Located, u32)> = recs[from..]
                .par_iter()
                .enumerate()
                .map(|(i, r)| {
                    let parts = r.part as usize..(r.part + r.parts) as usize;
                    let mpu = geom::metres_per_unit(geo.part(parts.start)[0]);
                    let last = geo.part(parts.end - 1);
                    let length_m = walk(last, geo.start_m[parts.end - 1], mpu, last.len() - 1);
                    let p = geo.point_at(parts, mpu, length_m / 2.0);
                    let chain = admin.chain(p);
                    let l = label[group(from + i)[0] as usize];
                    let postal = (l & AREA == 0).then_some(l as u32);
                    let deepest = chain.last().copied().unwrap_or(NONE);
                    (p, Located::new(admin, p, &chain, postal), deepest)
                })
                .collect();
            for (i, (p, row, deepest)) in (from..).zip(mids) {
                sort_keys[i].0 = morton(p);
                recs[i].admin = deepest;
                recs[i].town = row.postal().unwrap_or(NONE);
                rows.push(row);
            }
        }
        drop((label, members, group_start));
        let Pieces { ways, .. } = pieces;
        let (way_ids, names) = ways.into_ids_and_names();
        release_memory();

        // Towns: the postal town, else the fallbacks (decision 4).
        let mut towns = TownNames::new(&postal_towns);
        let fb = Fallbacks::new(admin, &rows, &postal_towns);
        for (b, batch) in recs.chunks_mut(BATCH_STREETS).enumerate() {
            let found: Vec<Option<(String, Source)>> = batch
                .par_iter()
                .enumerate()
                .map(|(i, r)| {
                    (r.town == NONE).then(|| match fb.first(b * BATCH_STREETS + i, &FALLBACK) {
                        Some((m, name)) => (name, m.source()),
                        None => (String::new(), Source::None),
                    })
                })
                .collect();
            for (r, found) in batch.iter_mut().zip(found) {
                (r.town, r.town_source) = match found {
                    Some((name, source)) => (towns.intern(name), source),
                    None => (r.town, Source::Addresses),
                };
            }
        }
        drop(fb);
        drop((rows, postal_towns));

        // Street IDs in the final order.
        let mut order: Vec<u32> = (0..count as u32).collect();
        order.par_sort_unstable_by_key(|&g| sort_keys[g as usize]);
        drop(sort_keys);
        let mut id_of = vec![NONE; count];
        let mut sorted = Geo {
            points: Vec::with_capacity(geo.points.len()),
            end: Vec::with_capacity(geo.end.len()),
            start_m: Vec::with_capacity(geo.end.len()),
        };
        let recs: Vec<Rec> = order
            .iter()
            .enumerate()
            .map(|(id, &g)| {
                id_of[g as usize] = id as u32;
                let r = recs[g as usize];
                let part = sorted.end.len() as u32;
                sorted.push((r.part..r.part + r.parts).map(|k| geo.part(k as usize)));
                Rec { part, ..r }
            })
            .collect();
        drop((order, geo));
        for p in &mut placed {
            p.street = id_of[p.street as usize];
        }

        let mut table = Self {
            recs,
            geo: sorted,
            names,
            towns: towns.list,
            more,
            way_ids,
            pieces: placed,
            way_start,
            stats: Stats::default(),
        };
        table.count(&mut stats);
        stats.build_s = start.elapsed().as_secs_f64();
        table.stats = stats;
        Ok(table)
    }

    /// Fills in what [`Stats`] says of the finished streets.
    fn count(&self, stats: &mut Stats) {
        stats.streets = self.len() as u64;
        stats.parts = self.geo.end.len() as u64;
        stats.stored_points = self.geo.points.len() as u64;
        for i in 0..self.len() {
            let s = self.street(i);
            let n = s.parts().len() as u64;
            stats.multi_part += u64::from(n > 1);
            stats.max_parts = stats.max_parts.max(n);
            let len = s.length_m();
            stats.length_km += len / 1000.0;
            stats.longest_m = stats.longest_m.max(len);
            stats.with_alt_names += u64::from(s.alt_names().len() > 0);
            stats.with_refs += u64::from(s.refs().len() > 0);
            stats.without_admin += u64::from(s.admin().is_none());
            *stats.town_by_source.entry(s.town_source()).or_default() += 1;
            let class = HIGHWAYS.get(s.class() as usize).copied().unwrap_or("other");
            *stats.classes.entry(class.to_owned()).or_default() += 1;
        }
    }

    /// The number of streets.
    pub fn len(&self) -> usize {
        self.recs.len()
    }

    pub fn street(&self, id: usize) -> Street<'_> {
        Street {
            table: self,
            rec: &self.recs[id],
        }
    }

    /// The street of each piece of the ways the table was built from, for routing.
    pub fn way_streets(&self) -> WayStreets {
        let mut v = Vec::with_capacity(self.pieces.len());
        for (w, &way) in self.way_ids.iter().enumerate() {
            let (a, b) = (self.way_start[w], self.way_start[w + 1]);
            for p in &self.pieces[a as usize..b as usize] {
                v.push((way, p.from, p.street));
            }
        }
        v.par_sort_unstable();
        WayStreets(v)
    }

    /// Where `p` lies on the street holding way `w` (the input index): the nearest of the
    /// way's pieces, projected onto the stored geometry.
    pub fn locate(&self, w: u32, p: P) -> Option<Spot> {
        let (a, b) = (self.way_start[w as usize], self.way_start[w as usize + 1]);
        let mut best: Option<(Piece, Projected)> = None;
        for &piece in &self.pieces[a as usize..b as usize] {
            let s = self.street(piece.street as usize);
            let part = self.geo.part((s.rec.part + piece.part) as usize);
            let (lo, hi) = (piece.lo as usize, piece.hi as usize);
            let at = project(part, s.mpu(), lo, hi, p);
            if best.as_ref().is_none_or(|b| at.dist_m < b.1.dist_m) {
                best = Some((piece, at));
            }
        }
        best.map(|(piece, at)| self.spot(piece.street, piece.part, &at))
    }

    /// Where `p` lies on street `s`: projected onto the nearest of its parts.
    pub fn project_onto(&self, s: u32, p: P) -> Spot {
        let st = self.street(s as usize);
        let mpu = st.mpu();
        let (k, at) = (0..)
            .zip(st.parts())
            .map(|(k, part)| (k, project(part, mpu, 0, part.len() - 1, p)))
            .reduce(|a, b| if b.1.dist_m < a.1.dist_m { b } else { a })
            .expect("a street has a part");
        self.spot(s, k, &at)
    }

    /// `at` on part `part` of street `street`, with its offset.
    fn spot(&self, street: u32, part: u32, at: &Projected) -> Spot {
        let s = self.street(street as usize);
        let k = (s.rec.part + part) as usize;
        let (part, mpu) = (self.geo.part(k), s.mpu());
        let from = walk(part, self.geo.start_m[k], mpu, at.seg);
        let offset_m = match part.get(at.seg + 1) {
            Some(&next) => from + at.t * (from + dist(part[at.seg], next) * mpu - from),
            None => from,
        };
        Spot {
            street,
            offset_m,
            left: at.left,
        }
    }

    /// The street of each piece, for tests.
    #[cfg(test)]
    fn piece_streets(&self) -> Vec<u32> {
        self.pieces.iter().map(|p| p.street).collect()
    }
}

/// The key of each of the ways' names, numbered in the order of the ways' first names (the
/// streets' order depends on it), then the names no way has first.
fn name_keys(ways: &Ways) -> Vec<u32> {
    let keys: Vec<String> = (0..ways.names().len() as u32)
        .into_par_iter()
        .map(|n| street_key(ways.names().get(n)))
        .collect();
    let mut ids: HashMap<&str, u32> = HashMap::new();
    let mut key_of = vec![NONE; keys.len()];
    let first = (0..ways.len()).map(|w| ways.at(w).names[0] as usize);
    for n in first.chain(0..keys.len()) {
        if key_of[n] == NONE {
            let next = ids.len() as u32;
            key_of[n] = *ids.entry(&keys[n]).or_insert(next);
        }
    }
    key_of
}

/// The pieces of the ways, in order, and where each way's start, with a last entry for the
/// end.
fn cut_ways(ways: &Ways, admin: &Admin, stats: &mut Stats) -> (Vec<Cut>, Vec<u32>) {
    let tasks: Vec<(Vec<Cut>, [u64; 2])> = (0..ways.len().div_ceil(TASK_WAYS))
        .into_par_iter()
        .map(|t| {
            let from = t * TASK_WAYS;
            let (mut cuts, mut counts) = (Vec::with_capacity(TASK_WAYS), [0; 2]);
            for w in from..ways.len().min(from + TASK_WAYS) {
                cut_way(w as u32, ways.at(w), admin, &mut cuts, &mut counts);
            }
            (cuts, counts)
        })
        .collect();
    let mut cuts: Vec<Cut> = Vec::with_capacity(tasks.iter().map(|t| t.0.len()).sum());
    for (c, n) in tasks {
        cuts.extend(c);
        stats.cuts_area += n[0];
        stats.cuts_length += n[1];
    }
    let mut way_start = vec![0; ways.len() + 1];
    for c in &cuts {
        way_start[c.way as usize + 1] += 1;
    }
    for w in 0..ways.len() {
        way_start[w + 1] += way_start[w];
    }
    (cuts, way_start)
}

/// The pieces that touch each piece: those of `i` are `adj[start[i]..start[i + 1]]`, as
/// `(start, adj)`. Pieces with the same key touch where one's end is any vertex of the other.
fn touching(pieces: &Pieces) -> (Vec<u32>, Vec<u32>) {
    let n = pieces.cuts.len();
    let index = EndIndex::new(
        pieces
            .ends
            .par_iter()
            .enumerate()
            .flat_map_iter(|(i, e)| {
                let k = pieces.key(i as u32);
                e.map(|node| (node, k, i as u32))
            })
            .collect(),
    );
    let mut edges: Vec<(u32, u32)> = (0..n as u32)
        .into_par_iter()
        .flat_map_iter(|i| {
            let c = &pieces.cuts[i as usize];
            let k = pieces.key(i);
            let mut out = Vec::new();
            for &node in &pieces.ways.at(c.way as usize).refs[c.from as usize..=c.to as usize] {
                for j in index.at(node, k).filter(|&j| j != i) {
                    out.push((i, j));
                    out.push((j, i));
                }
            }
            out
        })
        .collect();
    drop(index);
    edges.par_sort_unstable();
    edges.dedup();
    let mut start = vec![0u32; n + 1];
    for &(a, _) in &edges {
        start[a as usize + 1] += 1;
    }
    for i in 0..n {
        start[i + 1] += start[i];
    }
    (start, edges.iter().map(|e| e.1).collect())
}

/// The postal towns, and for each piece the one most of its votes resolve to, or [`NONE`].
fn postal_towns(
    pieces: &Pieces,
    way_start: &[u32],
    admin: &Admin,
    (votes, cities): Votes,
    tally: &mut Tally,
) -> Result<(Vec<Town>, Vec<u32>)> {
    let Pieces { ways, cuts, .. } = pieces;
    let nearest_piece = |w: u32, p: P| -> u32 {
        let (a, b) = (way_start[w as usize], way_start[w as usize + 1]);
        if b - a == 1 {
            return a;
        }
        let d = |i: u32| {
            cuts[i as usize]
                .coords(ways)
                .windows(2)
                .map(|s| geo::seg_dist(geo::xy(p), geo::xy(s[0]), geo::xy(s[1])))
                .fold(f64::INFINITY, f64::min)
        };
        (a..b).min_by(|&x, &y| d(x).total_cmp(&d(y))).unwrap()
    };
    let named: Vec<bool> = cities.par_iter().map(towns::is_town).collect();
    // `(piece, city, votes)`; a piece's votes for a city may be in several.
    let mut counted: Vec<(u32, u32, u32)> = votes
        .map(|chunk| {
            let mut v: Vec<(u32, u32)> = chunk
                .into_iter()
                .filter(|v| named[v.2 as usize])
                .map(|(w, p, city)| (nearest_piece(w, p), city))
                .collect();
            v.sort_unstable();
            v.chunk_by(|a, b| a == b)
                .map(|g| (g[0].0, g[0].1, g.len() as u32))
                .collect::<Vec<_>>()
        })?
        .concat();
    counted.par_sort_unstable();
    let by_piece: Vec<&[(u32, u32, u32)]> = counted.chunk_by(|a, b| a.0 == b.0).collect();

    // A town spelling resolves the same way across one deepest admin area: as for the first
    // piece there that has it.
    let chain = |piece: u32| admin.chain(cuts[piece as usize].mid(ways));
    let deepest: Vec<u32> = by_piece
        .par_iter()
        .map(|g| chain(g[0].0).last().copied().unwrap_or(NONE))
        .collect();
    let mut spellings: Vec<(u32, u32, u32)> = by_piece
        .iter()
        .zip(&deepest)
        .flat_map(|(g, &d)| g.iter().map(move |&(piece, city, _)| (city, d, piece)))
        .collect();
    spellings.par_sort_unstable();
    spellings.dedup_by_key(|s| (s.0, s.1));
    let (resolved, known): (Vec<Town>, Vec<bool>) = spellings
        .par_iter()
        .map(|&(city, _, piece)| {
            let (raw, chain) = (cities.get(city), chain(piece));
            let known = towns::known(admin, raw, &chain, cuts[piece as usize].mid(ways));
            let is_known = known.is_some();
            let name = known.unwrap_or_else(|| towns::unknown(admin, raw, &chain));
            (Town::new(name), is_known)
        })
        .unzip();
    for ((t, &known), s) in resolved.iter().zip(&known).zip(&spellings) {
        if t.name.is_empty() {
            tally.drop("not the name of a town", cities.get(s.0));
            continue;
        }
        tally.keep();
        if !known {
            tally.change("no area or place of that name", &t.name);
        }
    }
    for (city, _) in cities
        .iter()
        .zip(&named)
        .filter(|(c, named)| !c.is_empty() && !**named)
    {
        tally.drop("not the name of a town", city);
    }
    let spelling_of: HashMap<(u32, u32), u32> =
        spellings.iter().map(|s| (s.0, s.1)).zip(0..).collect();

    // The winner of each piece, as an index into `resolved`; [`NONE`] if none is a town.
    let winners: Vec<u32> = by_piece
        .par_iter()
        .zip(&deepest)
        .map(|(g, &d)| {
            let mut counts: HashMap<&str, (u32, u32)> = HashMap::new();
            for &(_, city, n) in *g {
                let r = spelling_of[&(city, d)];
                let key = resolved[r as usize].key.as_str();
                if key.is_empty() {
                    continue;
                }
                counts.entry(key).or_insert((0, r)).0 += n;
            }
            counts
                .into_iter()
                .max_by(|a, b| a.1.0.cmp(&b.1.0).then(b.0.cmp(a.0)))
                .map_or(NONE, |(_, (_, r))| r)
        })
        .collect();
    let mut town_ids: HashMap<&str, u32> = HashMap::new();
    let mut towns: Vec<Town> = Vec::new();
    let mut postal = vec![NONE; cuts.len()];
    for (g, &r) in by_piece.iter().zip(&winners).filter(|(_, r)| **r != NONE) {
        let town = &resolved[r as usize];
        let id = *town_ids.entry(&town.key).or_insert_with(|| {
            towns.push(town.clone());
            towns.len() as u32 - 1
        });
        postal[g[0].0 as usize] = id;
    }
    Ok((towns, postal))
}

#[derive(Args)]
pub struct StreetsArgs {
    /// OSM extract (.osm.pbf).
    input: PathBuf,

    /// Write the counts and sizes here as JSON.
    #[arg(long)]
    json: Option<PathBuf>,

    /// Uncompressed KiB per `SSTR` and `SGEO` block; several may be given to compare.
    #[arg(long, value_delimiter = ',', default_value = "32")]
    block_kib: Vec<usize>,
}

#[derive(Serialize)]
struct Report {
    kind: &'static str,
    input: String,
    wall_s: f64,
    peak_rss_mib: f64,
    read_s: f64,
    stats: Stats,
    sizes: Vec<encode::Sizes>,
    /// `SGRD` at zooms 13–15, without unattached addresses.
    grid: Vec<grid::Sizes>,
}

/// `omp-builder streets`: the street table of a PBF without addresses (streets split at
/// admin 8 boundaries and the length cap only), with its section sizes.
pub fn run(args: StreetsArgs, work_dir: &Path) -> Result<()> {
    let start = Instant::now();
    let pbf = Pbf::open(&args.input)?;
    let admin = admin::load(&pbf)?;
    let t = Instant::now();
    let (ways, _) = osm::read_streets(&pbf, &spill::paths(work_dir, "streets")?)?;
    let read_s = t.elapsed().as_secs_f64();
    eprintln!(
        "  streets: {} ways read in {read_s:.1} s, peak RSS {:.0} MiB",
        ways.len(),
        peak_rss_mib()
    );
    let table = Table::build(ways, &admin, None)?;
    print_stats(&table.stats);
    let mut sizes = Vec::new();
    for &kib in &args.block_kib {
        let (_, _, s) = encode::sections(&table, kib << 10)?;
        print_sizes(&s);
        sizes.push(s);
    }
    let mut grids = Vec::new();
    for z in [grid::ZOOM_MEASURED, &[omp_core::grid::ZOOM]].concat() {
        let (_, s) = grid::section(&table, &[], z, grid::BLOCK)?;
        grid::print_sizes(&s);
        grids.push(s);
    }
    let report = Report {
        kind: "streets",
        input: args.input.display().to_string(),
        wall_s: start.elapsed().as_secs_f64(),
        peak_rss_mib: peak_rss_mib(),
        read_s,
        stats: table.stats,
        sizes,
        grid: grids,
    };
    if let Some(path) = &args.json {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(&report)?)
            .with_context(|| format!("write {}", path.display()))?;
    }
    eprintln!(
        "streets: {:.0} s, peak RSS {:.0} MiB",
        report.wall_s, report.peak_rss_mib
    );
    Ok(())
}

pub fn print_stats(s: &Stats) {
    eprintln!(
        "  streets: {} ways ({} vertices) → {} pieces ({} cut at admin 8, {} at {} km) → {} \
         streets ({} by postal town, {} by area, {} capped), {} parts ({} streets with \
         several, at most {}), {} stored points, {:.0} km, longest {:.1} km; {:.1} s",
        s.ways,
        s.way_vertices,
        s.pieces,
        s.cuts_area,
        s.cuts_length,
        PIECE_MAX_M / 1000.0,
        s.streets,
        s.by_postal_town,
        s.by_area,
        s.capped,
        s.parts,
        s.multi_part,
        s.max_parts,
        s.stored_points,
        s.length_km,
        s.longest_m / 1000.0,
        s.build_s
    );
    let towns: Vec<String> = s
        .town_by_source
        .iter()
        .map(|(k, v)| format!("{k:?} {v}"))
        .collect();
    eprintln!(
        "  streets: towns {}; {} without admin area, {} with alternate names, {} with refs",
        towns.join(", "),
        s.without_admin,
        s.with_alt_names,
        s.with_refs
    );
}

pub fn print_sizes(s: &encode::Sizes) {
    let mib = |b: u64| b as f64 / (1u64 << 20) as f64;
    eprintln!(
        "  streets: {} KiB blocks: SSTR {:.2} MiB ({:.2} raw, {} blocks), SGEO {:.2} MiB \
         ({:.2} raw, {} blocks), {:.1} + {:.1} bytes per street",
        s.block_kib,
        mib(s.sstr),
        mib(s.sstr_raw),
        s.sstr_blocks,
        mib(s.sgeo),
        mib(s.sgeo_raw),
        s.sgeo_blocks,
        s.sstr as f64 / s.streets.max(1) as f64,
        s.sgeo as f64 / s.streets.max(1) as f64
    );
}

#[cfg(test)]
mod tests;

//! The routing sections of the pack (phase 3 step 3.3, `docs/format.md`): the car graph
//! ([`crate::graph`]) and its contraction hierarchy ([`crate::ch`]), renumbered for cold
//! reads, with the segments' geometry and names, the grid that finds them, the node copies
//! of turn restrictions and the exit numbers. `omp_core::route` reads them.
//!
//! **Node order.** The top of the hierarchy comes first, highest first, as many nodes as
//! fit in about [`Params::top_mib`], so one read at the start of `RCHE` brings them into the
//! cache; the rest follow a Hilbert
//! curve of their position, so a local search and the unpacking of a route read nearby
//! blocks. Segments are ordered by the Hilbert key of their first point's z14 cell, so each
//! cell's own segments are one run of IDs (`RGRD`).
//!
//! **Memory.** North America's graph and hierarchy do not fit in memory together with what
//! is made of them (`docs/dev/builder-memory-plan.md`, M4). So [`park`] takes the graph
//! before the hierarchy is built, writes all but its edges to disk, the segments already in
//! their new order, and [`sections`] adds the new node numbers later. Blocks go to disk as
//! they are made ([`BlockWriter`]), and again once compressed ([`Frames`]).

#[cfg(test)]
mod tests;

use std::io;
use std::ops::Range;
use std::time::Instant;

use anyhow::{Result, ensure};
use omp_core::blocked::{self, FIXED};
use omp_core::pack::Writer;
use omp_core::profile;
use omp_core::route::{self as core, GRID_ZOOM, Header, SHORTCUT};
use omp_core::tile::hilbert;
use omp_core::varint::{Reader, put, put_str, zigzag};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ch::{self, AVOID, Ch};
use crate::geom::P;
use crate::graph::{self, Csr, Graph};
use crate::spill::{Spill, SpillPath};
use crate::street::WayStreets;
use crate::street::encode::{DICT_KIB, compress_with, sample_step, train};
use crate::street::grid::segment_cells;

/// `RCHE`'s dictionary, in KiB; its blocks are small, so a smaller one does as well.
const RCHE_DICT_KIB: usize = 64;
/// Uncompressed bytes per block of the zstd sections, about.
pub const BLOCK: usize = 16 << 10;
/// Blocks per chunk of a spill file: about 1 MiB of them, `RCHE`'s being smaller.
const SPILL_BLOCKS: usize = 64;
const SPILL_RCHE_BLOCKS: usize = 1024;
/// Segments per chunk of their spill file, and how many are made at a time.
const SPILL_SEGMENTS: usize = 1 << 14;
const SEGMENT_BATCH: usize = 1 << 20;

/// The layout's parameters, chosen in step 3.3 from the pages queries touch (see
/// `docs/dev/phase3-plan.md`).
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Params {
    /// Nodes per `RCHE` block.
    pub block_nodes: u32,
    /// The top of the hierarchy, stored first: about this many MiB of `RCHE`'s blocks before
    /// compression.
    pub top_mib: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            block_nodes: 32,
            top_mib: 20.0,
        }
    }
}

/// A first guess at how many of the highest nodes fit in `mib` of `RCHE`, at 2 bytes per
/// node and 5 per edge; [`order_with_top`] corrects it.
fn top_guess(h: &Ch, mib: f64) -> u32 {
    let n = h.rank.len();
    let mut by_rank = vec![0u32; n];
    for (v, &r) in h.rank.iter().enumerate() {
        by_rank[r as usize] = v as u32;
    }
    let budget = (mib * f64::from(1 << 20)) as u64;
    let mut bytes = 0u64;
    let mut top = 0;
    for &v in by_rank.iter().rev() {
        bytes += 2 + 5 * (h.up.at(v).len() + h.down.at(v).len()) as u64;
        if bytes > budget {
            break;
        }
        top += 1;
    }
    top
}

#[derive(Serialize, Default, Clone)]
pub struct Sizes {
    pub nodes: u64,
    pub edges: u64,
    pub segments: u64,
    pub labels: u64,
    pub cells: u64,
    pub cross_pairs: u64,
    pub copies: u64,
    pub junctions: u64,
    pub segment_points: u64,
    pub segments_with_street: u64,
    pub segments_with_label: u64,
    pub top_nodes: u64,
    pub top_bytes: u64,
    /// Section bytes, index included (padding at chunk boundaries not).
    pub rhdr: u64,
    pub rche: u64,
    pub rgeo: u64,
    pub rgeo_raw: u64,
    pub rnam: u64,
    pub rgrd: u64,
    pub rcpy: u64,
    pub rjct: u64,
    /// [`park`] and [`sections`].
    pub encode_s: f64,
}

impl Sizes {
    pub fn total(&self) -> u64 {
        self.rhdr + self.rche + self.rgeo + self.rnam + self.rgrd + self.rcpy + self.rjct
    }
}

/// A section's compressed blocks, on disk.
pub struct Frames {
    /// Per block: its first key and compressed length.
    index: Vec<(u32, u32)>,
    /// The zstd dictionary the blocks were compressed with, empty for none.
    dict: Vec<u8>,
    blocks: Spill<Vec<u8>>,
}

impl Frames {
    /// The dictionary's and the blocks' bytes.
    fn bytes(&self) -> u64 {
        self.dict.len() as u64
            + self
                .index
                .iter()
                .map(|&(_, len)| u64::from(len))
                .sum::<u64>()
    }

    /// The blocks, in order.
    fn read(&self) -> impl Iterator<Item = io::Result<Vec<u8>>> {
        self.blocks.batches().flat_map(|batch| match batch {
            Ok(b) => b.into_iter().map(Ok).collect(),
            Err(e) => vec![Err(io::Error::other(format!("{e:#}")))],
        })
    }
}

/// Collects a section's blocks on disk, then compresses them: the dictionary is trained on
/// samples of all of them.
struct BlockWriter<'a> {
    name: &'a str,
    path: SpillPath<'a>,
    chunk: usize,
    raw: Spill<(u32, Vec<u8>)>,
    blocks: usize,
    bytes: u64,
    /// Blocks not on disk yet.
    done: Vec<(u32, Vec<u8>)>,
    /// The block being filled and its first key, once there is one.
    cur: Option<(u32, Vec<u8>)>,
}

impl<'a> BlockWriter<'a> {
    /// `chunk` is the blocks per chunk of the spill files.
    fn new(name: &'a str, path: SpillPath<'a>, chunk: usize) -> Result<Self> {
        Ok(BlockWriter {
            name,
            path,
            chunk,
            raw: Spill::create(&path(&format!("{name}-raw")), chunk)?,
            blocks: 0,
            bytes: 0,
            done: Vec::new(),
            cur: None,
        })
    }

    /// Adds whole blocks, `(first key, bytes)`.
    fn push(&mut self, blocks: &[(u32, Vec<u8>)]) -> Result<()> {
        self.blocks += blocks.len();
        self.bytes += blocks.iter().map(|(_, b)| b.len() as u64).sum::<u64>();
        self.raw.push(blocks)
    }

    /// Adds a record that `enc` appends, in a new block if the last has about [`BLOCK`] bytes
    /// and one `can_start` here with the key `key`. `enc` is told when a block starts, to
    /// reset its cursors.
    fn record(
        &mut self,
        key: u32,
        can_start: bool,
        enc: impl FnOnce(bool, &mut Vec<u8>),
    ) -> Result<()> {
        if can_start && self.cur.as_ref().is_some_and(|(_, b)| b.len() >= BLOCK) {
            self.done.extend(self.cur.take());
            if self.done.len() >= 64 * self.chunk {
                let done = std::mem::take(&mut self.done);
                self.push(&done)?;
            }
        }
        let start = self.cur.is_none();
        enc(
            start,
            &mut self.cur.get_or_insert_with(|| (key, Vec::new())).1,
        );
        Ok(())
    }

    /// Compresses the blocks, with a dictionary of `dict_kib` KiB if that is not 0 and there
    /// is enough to train on. Also returns their bytes before.
    fn finish(mut self, dict_kib: usize) -> Result<(Frames, u64)> {
        let mut done = std::mem::take(&mut self.done);
        done.extend(self.cur.take().filter(|(_, b)| !b.is_empty()));
        self.push(&done)?;
        drop(done);
        let mut dict = Vec::new();
        if let Some(step) = sample_step(self.bytes as usize, self.blocks, dict_kib) {
            let mut samples: Vec<Vec<u8>> = Vec::new();
            let mut at = 0usize;
            for batch in self.raw.batches() {
                let batch = batch?;
                let n = batch.len();
                let skip = at.next_multiple_of(step) - at;
                samples.extend(batch.into_iter().skip(skip).step_by(step).map(|(_, b)| b));
                at += n;
            }
            let samples: Vec<&[u8]> = samples.iter().map(|b| &b[..]).collect();
            dict = train(&samples, dict_kib);
        }
        let mut index = Vec::with_capacity(self.blocks);
        let mut blocks = Spill::create(&(self.path)(self.name), self.chunk)?;
        for batch in self.raw.batches() {
            let (firsts, frames): (Vec<u32>, Vec<Vec<u8>>) =
                compress_with(batch?, &dict)?.into_iter().unzip();
            index.extend(
                firsts
                    .into_iter()
                    .zip(frames.iter().map(|b| b.len() as u32)),
            );
            blocks.push(&frames)?;
        }
        let frames = Frames {
            index,
            dict,
            blocks,
        };
        Ok((frames, self.bytes))
    }
}

/// A blocked section: its count and its blocks.
pub struct BlockedSection {
    pub id: [u8; 4],
    pub count: u32,
    frames: Frames,
}

impl BlockedSection {
    fn bytes(&self) -> u64 {
        FIXED as u64 + 12 * self.frames.index.len() as u64 + self.frames.bytes()
    }
}

pub struct Sections {
    pub rhdr: Vec<u8>,
    /// `RCHE`'s blocks of nodes.
    rche: Frames,
    pub nodes: u32,
    pub blocked: Vec<BlockedSection>,
}

/// `RCHE`'s bytes before its dictionary and blocks: the head of a blocked section, with
/// `offset:u32 × (nblocks + 1)` as its index.
fn rche_head_len(blocks: usize) -> u64 {
    FIXED as u64 + 4 * (blocks as u64 + 1)
}

impl Sections {
    /// Writes them: `RHDR` contiguous, the rest spanning chunks.
    pub fn write(&self, w: &mut Writer) -> Result<Vec<omp_core::pack::Section>> {
        let mut out = vec![w.section(core::RHDR, &self.rhdr)?];
        // RCHE: each block runs to the next one's offset, padding included.
        let Frames { index, dict, .. } = &self.rche;
        let head_len = rche_head_len(index.len());
        let lens = [head_len, dict.len() as u64]
            .into_iter()
            .chain(index.iter().map(|&(_, len)| u64::from(len)));
        let offsets = w.spanning_offsets(lens);
        let end = offsets.last().unwrap() + index.last().map_or(0, |&(_, len)| u64::from(len));
        let mut at = Vec::with_capacity(4 * (index.len() + 1));
        for &o in offsets[2..].iter().chain([&end]) {
            let o = u32::try_from(o).map_err(|_| anyhow::anyhow!("RCHE is over 4 GiB"))?;
            at.extend_from_slice(&o.to_le_bytes());
        }
        let dict_at = offsets[1] as u32;
        let head = blocked::head(self.nodes, index.len() as u32, dict_at, dict, &at);
        w.begin_spanning(core::RCHE);
        w.record(&head)?;
        w.record(dict)?;
        for b in self.rche.read() {
            w.record(&b?)?;
        }
        out.push(w.end_spanning());
        for b in &self.blocked {
            let f = &b.frames;
            out.push(core::write_spanning(
                w,
                b.id,
                b.count,
                &f.index,
                &f.dict,
                f.read(),
            )?);
        }
        Ok(out)
    }
}

/// The new node order: `order[new] = old`, and its inverse.
pub struct Order {
    pub order: Vec<u32>,
    pub id: Vec<u32>,
    pub top: u32,
}

/// The top `top` nodes by contraction rank, then the rest, each along a Hilbert curve of
/// their position (which keeps the edges' target deltas small).
pub fn node_order(coords: &[P], rank: &[u32], top: u32) -> Order {
    let n = rank.len() as u32;
    let top = top.min(n);
    let key = |v: u32| {
        let p = coords[v as usize];
        (
            rank[v as usize] < n - top,
            hilbert(24, p[0] >> 8, p[1] >> 8),
        )
    };
    let mut order: Vec<u32> = (0..n).collect();
    order.par_sort_unstable_by_key(|&v| (key(v), v));
    let mut id = vec![0u32; n as usize];
    for (new, &old) in order.iter().enumerate() {
        id[old as usize] = new as u32;
    }
    Order { order, id, top }
}

/// The node order with a top of about [`Params::top_mib`]: from [`top_guess`], scaled a few
/// times by what the top's records take once encoded (twice the guess on North America,
/// whose top edges span a continent).
fn order_with_top(coords: &[P], small: &[bool], h: &Ch, p: &Params) -> Order {
    let n = h.rank.len() as u32;
    let budget = p.top_mib * f64::from(1 << 20);
    let mut o = node_order(coords, &h.rank, top_guess(h, p.top_mib));
    for _ in 0..4 {
        let blocks = o.top.div_ceil(p.block_nodes);
        let bytes: u64 = (0..blocks)
            .into_par_iter()
            .map(|b| {
                let first = b * p.block_nodes;
                let nodes = first..(first + p.block_nodes).min(n);
                NodeColumns::block(small, h, &o, nodes).len() as u64
            })
            .sum();
        let ratio = budget / bytes.max(1) as f64;
        let next = ((f64::from(o.top) * ratio) as u32).min(n);
        if (0.9..=1.0).contains(&ratio) || next == o.top || o.top == n && ratio > 1.0 {
            break;
        }
        o = node_order(coords, &h.rank, next);
    }
    o
}

/// Hierarchy edge flags as `RCHE` stores them.
fn ch_flags(f: u8) -> u8 {
    f & AVOID | if f & ch::SHORTCUT != 0 { SHORTCUT } else { 0 }
}

/// A block of `RCHE` being filled: its columns, in order (`docs/format.md`).
#[derive(Default)]
struct NodeColumns {
    heads: Vec<u8>,
    twins: Vec<u8>,
    differences: Vec<u8>,
    targets: Vec<u8>,
    kinds: Vec<u8>,
    weights: Vec<u8>,
    middles: Vec<u8>,
    segments: Vec<u8>,
    /// The last segment direction stored.
    seg: u32,
}

impl NodeColumns {
    /// The block of the nodes `new`.
    fn block(small: &[bool], h: &Ch, o: &Order, new: Range<u32>) -> Vec<u8> {
        let mut c = NodeColumns::default();
        for v in new {
            c.node(small, h, o, v);
        }
        [
            c.heads,
            c.twins,
            c.differences,
            c.targets,
            c.kinds,
            c.weights,
            c.middles,
            c.segments,
        ]
        .concat()
    }

    /// Adds node `new`. Each edge carries its middle node (a shortcut's) or its segment
    /// direction (a base edge's), so unpacking reads only the middle nodes. The base edges of
    /// `h` have their segment direction as `mid` ([`name_segments`]).
    fn node(&mut self, small: &[bool], h: &Ch, o: &Order, new: u32) {
        let v = o.order[new as usize];
        let [up, down] = [h.up.at(v), h.down.at(v)].map(|list| {
            let mut edges: Vec<core::ChEdge> = list
                .iter()
                .map(|e| core::ChEdge {
                    other: o.id[e.other as usize],
                    weight: e.weight,
                    flags: ch_flags(e.flags),
                    mid: match e.flags & ch::SHORTCUT {
                        0 => e.mid,
                        _ => o.id[e.mid as usize],
                    },
                })
                .collect();
            edges.sort_by_key(|e| (e.other, e.weight, e.flags));
            edges
        });
        let turned = up.len() == down.len() && up.iter().zip(&down).all(|(u, d)| u.turned() == *d);
        put(
            &mut self.heads,
            (up.len() as u64) << 2
                | if turned { core::TURNED } else { 0 }
                | if small[v as usize] { core::SMALL } else { 0 },
        );
        let mut prev = new;
        for e in &up {
            self.edge(new, prev, e);
            prev = e.other;
        }
        if turned {
            return;
        }
        put(&mut self.heads, down.len() as u64);
        let mut prev = new;
        let mut left = &up[..];
        for e in &down {
            let twin = left.iter().position(|u| {
                let t = u.turned();
                (t.other, t.flags, t.mid) == (e.other, e.flags, e.mid)
            });
            match twin {
                Some(i) => {
                    let differs = left[i].weight != e.weight;
                    put(&mut self.twins, (i as u64 + 1) << 1 | u64::from(differs));
                    if differs {
                        let d = e.weight.wrapping_sub(left[i].weight);
                        put(&mut self.differences, zigzag(d as i32));
                    }
                    left = &left[i + 1..];
                }
                None => {
                    put(&mut self.twins, 0);
                    self.edge(new, prev, e);
                }
            }
            prev = e.other;
        }
    }

    /// An edge of node `new` stored in full, after one to `prev` in the same list.
    fn edge(&mut self, new: u32, prev: u32, e: &core::ChEdge) {
        put(&mut self.targets, zigzag(e.other as i32 - prev as i32));
        let bytes = (32 - e.weight.leading_zeros()).div_ceil(8) as usize;
        self.kinds.push((bytes as u8) << 3 | e.flags);
        self.weights
            .extend_from_slice(&e.weight.to_le_bytes()[..bytes]);
        match e.flags & SHORTCUT {
            0 => {
                put(&mut self.segments, zigzag(e.mid as i32 - self.seg as i32));
                self.seg = e.mid;
            }
            _ => put(&mut self.middles, zigzag(e.mid as i32 - new as i32)),
        }
    }
}

/// Segment direction `s` (`segment << 1 | reversed`) with the segment's new number.
fn renumbered(seg_id: &[u32], s: u32) -> u32 {
    seg_id[(s >> 1) as usize] << 1 | (s & 1)
}

/// Puts the new segment direction of `h`'s base edges in their `mid`, in place of the graph's
/// edge, whose old one is in `edge_segs`.
fn name_segments(edge_segs: &[u32], h: &mut Ch, seg_id: &[u32]) {
    for edges in [&mut h.up.edges, &mut h.down.edges] {
        edges
            .par_iter_mut()
            .filter(|e| e.flags & ch::SHORTCUT == 0)
            .for_each(|e| e.mid = renumbered(seg_id, edge_segs[e.mid as usize]));
    }
}

/// Encodes `RCHE`'s blocks, still to be compressed.
fn hierarchy<'a>(
    small: &[bool],
    h: &Ch,
    o: &Order,
    block_nodes: u32,
    path: SpillPath<'a>,
) -> Result<BlockWriter<'a>> {
    let n = o.order.len() as u32;
    let mut w = BlockWriter::new("rche", path, SPILL_RCHE_BLOCKS)?;
    let starts: Vec<u32> = (0..n).step_by(block_nodes as usize).collect();
    for starts in starts.chunks(64 * SPILL_RCHE_BLOCKS) {
        let blocks: Vec<(u32, Vec<u8>)> = starts
            .par_iter()
            .map(|&first| {
                let nodes = first..(first + block_nodes).min(n);
                (first / block_nodes, NodeColumns::block(small, h, o, nodes))
            })
            .collect();
        w.push(&blocks)?;
    }
    Ok(w)
}

/// Per segment, the indices in `g.csr.edges` of its forward and backward edges out of the
/// plain node at its start (`u32::MAX` for none). Every edge out of a plain node is kept by
/// the restrictions, so each direction has one.
pub(crate) fn segment_edges(g: &Graph) -> Vec<[u32; 2]> {
    let mut out = vec![[u32::MAX; 2]; g.segments.len()];
    for v in 0..g.base_nodes {
        let first = g.csr.first[v as usize];
        for (i, e) in g.csr.out(v).iter().enumerate() {
            out[(e.seg >> 1) as usize][(e.seg & 1) as usize] = first + i as u32;
        }
    }
    out
}

pub(crate) fn plain(g: &Graph, v: u32) -> u32 {
    match v < g.base_nodes {
        true => v,
        false => g.copy_of[(v - g.base_nodes) as usize],
    }
}

/// Segments in their new order: by the Hilbert key of their first point's grid cell, then
/// along a finer curve. Returns `order[new] = old`, the inverse, and each one's home key.
pub(crate) fn segment_order(g: &Graph) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
    let s = 32 - u32::from(GRID_ZOOM);
    let keys: Vec<(u32, u64)> = (0..g.segments.len() as u32)
        .into_par_iter()
        .map(|i| {
            let p = g.first_point(i);
            (
                core::cell_key(p[0] >> s, p[1] >> s),
                hilbert(24, p[0] >> 8, p[1] >> 8),
            )
        })
        .collect();
    let mut order: Vec<u32> = (0..keys.len() as u32).collect();
    order.par_sort_unstable_by_key(|&i| (keys[i as usize], i));
    let mut id = vec![0u32; order.len()];
    for (new, &old) in order.iter().enumerate() {
        id[old as usize] = new as u32;
    }
    let home = order.iter().map(|&i| keys[i as usize].0).collect();
    (order, id, home)
}

/// One direction of a [`Seg`].
#[derive(Serialize, Deserialize)]
struct SegDir {
    time_ds: u32,
    /// The edge's, and [`core::UTURN`].
    flags: u8,
    /// The node it enters, if that is a copy and not the plain node at the segment's end.
    head: Option<u32>,
}

impl SegDir {
    /// Edge `edge`, which runs to the plain node `end`.
    fn new(g: &Graph, edge: u32, end: u32) -> Self {
        let e = &g.csr.edges[edge as usize];
        let uturn = match e.uturn_ds {
            0 => 0,
            _ => core::UTURN,
        };
        SegDir {
            time_ds: e.time_ds,
            flags: e.flags | uturn,
            head: (e.to != end).then_some(e.to),
        }
    }

    /// As the reader has it; it runs to the plain node `end`.
    fn direction(&self, end: u32) -> core::Direction {
        core::Direction {
            time_ds: self.time_ds,
            flags: self.flags,
            head: self.head.unwrap_or(end),
        }
    }
}

/// A segment as `RGEO` stores it, but with the graph's node numbers until
/// [`Seg::renumber`].
#[derive(Serialize, Deserialize)]
struct Seg {
    a: u32,
    b: u32,
    /// Class, roundabout, small and one-way.
    bits: u8,
    /// Its street and 1, or 0.
    street: u32,
    label: u32,
    decimetres: u64,
    fwd: SegDir,
    bwd: Option<SegDir>,
    /// Its first point in stored units, how many it has, and the deltas between them,
    /// encoded.
    start: P,
    points: u32,
    deltas: Vec<u8>,
}

impl Seg {
    /// Segment `s` of `g`, with its edges from [`segment_edges`].
    fn new(g: &Graph, streets: &WayStreets, s: u32, [fwd, bwd]: [u32; 2]) -> Self {
        let seg = &g.segments[s as usize];
        let info = &g.way_info[seg.way as usize];
        let street = streets.street(g.ways[seg.way as usize], seg.vertex);
        let a = g.csr.source(fwd);
        let b = plain(g, g.csr.edges[fwd as usize].to);
        let mut pts = g.points(s);
        for p in &mut pts {
            *p = [p[0] >> core::SHIFT, p[1] >> core::SHIFT];
        }
        let mut deltas = Vec::new();
        for w in pts.windows(2) {
            put_delta(&mut deltas, w[0], w[1]);
        }
        let oneway = bwd == u32::MAX;
        Seg {
            a,
            b,
            bits: info.class << 3
                | u8::from(info.roundabout) << 2
                | u8::from(g.small_segments[s as usize]) << 1
                | u8::from(oneway),
            street: street.map_or(0, |s| s + 1),
            label: info.label,
            decimetres: (f64::from(seg.metres) * 10.0).round() as u64,
            fwd: SegDir::new(g, fwd, b),
            bwd: (!oneway).then(|| SegDir::new(g, bwd, a)),
            start: pts[0],
            points: pts.len() as u32,
            deltas,
        }
    }

    /// Gives its nodes their new numbers.
    fn renumber(&mut self, id: &[u32]) {
        let heads = [Some(&mut self.fwd), self.bwd.as_mut()]
            .into_iter()
            .flatten()
            .filter_map(|d| d.head.as_mut());
        for v in heads.chain([&mut self.a, &mut self.b]) {
            *v = id[*v as usize];
        }
    }

    /// About the bytes it would take by itself, uncompressed, to cut blocks by.
    fn bytes(&self) -> usize {
        20 + self.deltas.len()
    }

    /// As the reader has it.
    fn segment(&self) -> io::Result<core::Segment> {
        let mut at = self.start;
        let mut points = Vec::with_capacity(self.points as usize);
        points.push(at);
        let mut r = Reader::new(&self.deltas);
        while !r.at_end() {
            for c in &mut at {
                *c = c.wrapping_add_signed(r.zvarint()?);
            }
            points.push(at);
        }
        Ok(core::Segment {
            a: self.a,
            b: self.b,
            class: self.bits >> 3,
            roundabout: self.bits & 4 != 0,
            small: self.bits & 2 != 0,
            street: self.street.checked_sub(1),
            label: (self.label != 0).then_some(self.label),
            metres: self.decimetres as f64 / 10.0,
            forward: self.fwd.direction(self.b),
            backward: self.bwd.as_ref().map(|d| d.direction(self.a)),
            points: points
                .into_iter()
                .map(|p| p.map(|c| c << core::SHIFT))
                .collect(),
        })
    }
}

fn put_delta(out: &mut Vec<u8>, from: P, to: P) {
    for i in 0..2 {
        put(out, zigzag((i64::from(to[i]) - i64::from(from[i])) as i32));
    }
}

/// `RGEO`'s blocks of these segments, each with its first segment, still to be compressed.
fn segment_blocks(blocks: &[(u32, Vec<Seg>)]) -> io::Result<Vec<(u32, Vec<u8>)>> {
    blocks
        .par_iter()
        .map(|(first, segs)| {
            let segs: Vec<_> = segs.iter().map(Seg::segment).collect::<io::Result<_>>()?;
            Ok((*first, core::encode_segments(&segs)))
        })
        .collect()
}

/// What [`sections`] needs of the graph besides its edges, mostly on disk: everything about
/// the segments is final but their nodes' numbers.
pub struct Parked {
    /// Per node.
    coords: Spill<P>,
    small: Vec<bool>,
    base_nodes: u32,
    copy_of: Vec<u32>,
    /// The new number of each segment, and the segments in their new order.
    seg_id: Spill<u32>,
    segments: Spill<Seg>,
    copies: Spill<Copied>,
    junctions: Spill<(u32, String)>,
    rnam: BlockedSection,
    rgrd: BlockedSection,
    /// Per edge of the graph, its [`graph::Edge::seg`].
    edge_segs: Spill<u32>,
    uturn_penalty_s: u32,
    sizes: Sizes,
}

/// Takes the graph apart before its hierarchy is built: the edges, for
/// [`ch::Arcs::new`], and the rest. `streets` names the segments.
pub fn park(mut g: Graph, streets: &WayStreets, path: SpillPath) -> Result<(Csr, Parked)> {
    let start = Instant::now();
    let mut sizes = Sizes {
        segments: g.segments.len() as u64,
        labels: g.labels.len() as u64,
        ..Sizes::default()
    };
    let coords = Spill::write(&path("coords"), std::mem::take(&mut g.coords))?;
    let junctions = Spill::write(&path("junctions"), std::mem::take(&mut g.junctions))?;

    // RNAM: label 0 is the empty one, so a segment's label field is its index (0 = none).
    let mut w = BlockWriter::new("rnam", path, SPILL_BLOCKS)?;
    for (i, l) in std::mem::take(&mut g.labels).iter().enumerate() {
        w.record(i as u32, true, |_, out| {
            for f in l.fields() {
                put_str(out, f);
            }
        })?;
    }
    let rnam = BlockedSection {
        id: core::RNAM,
        count: sizes.labels as u32,
        frames: w.finish(0)?.0,
    };

    let (seg_order, seg_id, home) = segment_order(&g);
    let rgrd;
    (rgrd, sizes.cells, sizes.cross_pairs) = grid(&g, &seg_order, &home, path)?;
    drop(home);
    let copies = Spill::write(&path("copies"), copied(&g, &seg_id))?;
    let seg_id = Spill::write(&path("seg-id"), seg_id)?;
    let mut edge_segs = Spill::create(&path("edge-segs"), 1 << 16)?;
    edge_segs.extend(g.csr.edges.iter().map(|e| e.seg))?;

    let ends = segment_edges(&g);
    let mut segments = Spill::create(&path("segments"), SPILL_SEGMENTS)?;
    for batch in seg_order.chunks(SEGMENT_BATCH) {
        let batch: Vec<Seg> = batch
            .par_iter()
            .map(|&s| Seg::new(&g, streets, s, ends[s as usize]))
            .collect();
        for s in &batch {
            sizes.segment_points += u64::from(s.points);
            sizes.segments_with_street += u64::from(s.street != 0);
            sizes.segments_with_label += u64::from(s.label != 0);
        }
        segments.push(&batch)?;
    }
    sizes.encode_s = start.elapsed().as_secs_f64();
    let parked = Parked {
        coords,
        small: g.small,
        base_nodes: g.base_nodes,
        copy_of: g.copy_of,
        seg_id,
        segments,
        copies,
        junctions,
        rnam,
        rgrd,
        edge_segs,
        uturn_penalty_s: g.stats.uturn_penalty_s,
        sizes,
    };
    Ok((g.csr, parked))
}

/// The routing sections of the graph in `parked` and its hierarchy `h`.
pub fn sections(
    parked: Parked,
    mut h: Ch,
    p: &Params,
    path: SpillPath,
) -> Result<(Sections, Sizes, Order)> {
    let start = Instant::now();
    let n = parked.small.len() as u32;
    ensure!(
        h.rank.len() == n as usize && h.stats.base_edges == parked.edge_segs.len() as u64,
        "the hierarchy is not of this graph"
    );
    let mut sizes = parked.sizes;
    name_segments(&parked.edge_segs.read()?, &mut h, &parked.seg_id.read()?);
    let o = order_with_top(&parked.coords.read()?, &parked.small, &h, p);
    let rche = hierarchy(&parked.small, &h, &o, p.block_nodes, path)?;
    let edges = (h.up.edges.len() + h.down.edges.len()) as u64;
    drop((h, parked.small));
    let (rche, _) = rche.finish(RCHE_DICT_KIB)?;
    let top_blocks = (o.top.div_ceil(p.block_nodes) as usize).min(rche.index.len());
    let top_bytes = rche.index[..top_blocks]
        .iter()
        .map(|&(_, len)| u64::from(len))
        .sum();

    // RGEO.
    let mut w = BlockWriter::new("rgeo", path, SPILL_BLOCKS)?;
    let mut count = 0u32;
    // The block being filled, its first segment and about its bytes.
    let (mut block, mut first, mut bytes) = (Vec::new(), 0, 0);
    for batch in parked.segments.batches() {
        let mut batch = batch?;
        batch.par_iter_mut().for_each(|s| s.renumber(&o.id));
        let mut full = Vec::new();
        for s in batch {
            if bytes >= BLOCK {
                full.push((first, std::mem::take(&mut block)));
                (first, bytes) = (count, 0);
            }
            bytes += s.bytes();
            block.push(s);
            count += 1;
        }
        w.push(&segment_blocks(&full)?)?;
    }
    if !block.is_empty() {
        w.push(&segment_blocks(&[(first, block)])?)?;
    }
    drop(parked.segments);
    let (frames, rgeo_raw) = w.finish(DICT_KIB)?;
    let rgeo = BlockedSection {
        id: core::RGEO,
        count,
        frames,
    };

    let (rnam, rgrd) = (parked.rnam, parked.rgrd);
    let (rcpy, copies) = copies(parked.copies.read()?, &o, path)?;
    let (rjct, junctions) = junctions(
        &parked.junctions.read()?,
        &parked.copy_of,
        parked.base_nodes,
        &o,
        path,
    )?;

    let mut settings = serde_json::json!({
        "simplify_m": graph::SIMPLIFY_M,
        "maxspeed_factor": profile::MAXSPEED_FACTOR,
        "signal_s": profile::SIGNAL_S,
        "ferry_kmh": profile::FERRY_KMH,
        "ferry_boarding_s": profile::FERRY_BOARDING_S,
        "restricted_penalty_s": profile::RESTRICTED_PENALTY_S,
        "small_component": graph::SMALL_COMPONENT,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    if parked.uturn_penalty_s > 0 {
        settings.insert(core::UTURN_SETTING.into(), parked.uturn_penalty_s.into());
    }
    let header = Header {
        nodes: n,
        edges: edges as u32,
        segments: sizes.segments as u32,
        labels: sizes.labels as u32,
        block_nodes: p.block_nodes,
        top_nodes: o.top,
        top_bytes,
        settings,
    };
    let rhdr = header.encode()?;
    sizes = Sizes {
        nodes: u64::from(n),
        edges,
        copies,
        junctions,
        top_nodes: u64::from(o.top),
        top_bytes,
        rhdr: rhdr.len() as u64,
        rche: rche_head_len(rche.index.len()) + rche.bytes(),
        rgeo: rgeo.bytes(),
        rgeo_raw,
        rnam: rnam.bytes(),
        rgrd: rgrd.bytes(),
        rcpy: rcpy.bytes(),
        rjct: rjct.bytes(),
        encode_s: sizes.encode_s + start.elapsed().as_secs_f64(),
        ..sizes
    };
    let s = Sections {
        rhdr,
        rche,
        nodes: n,
        blocked: vec![rgeo, rnam, rgrd, rcpy, rjct],
    };
    Ok((s, sizes, o))
}

/// `RGRD`: per cell, its own segments (a run of IDs) and the others that pass through it.
fn grid(
    g: &Graph,
    seg_order: &[u32],
    home: &[u32],
    path: SpillPath,
) -> Result<(BlockedSection, u64, u64)> {
    let mut pairs: Vec<(u32, u32)> = seg_order
        .par_iter()
        .enumerate()
        .flat_map_iter(|(new, &old)| {
            let pts: Vec<P> = g.points(old);
            let mut c = Vec::new();
            for w in pts.windows(2) {
                segment_cells(w[0], w[1], GRID_ZOOM, &mut c);
            }
            c.sort_unstable();
            c.dedup();
            let h = home[new];
            c.into_iter()
                .map(|(x, y)| core::cell_key(x, y))
                .filter(move |&k| k != h)
                .map(move |k| (k, new as u32))
        })
        .collect();
    pairs.par_sort_unstable();
    pairs.dedup();
    let cross_pairs = pairs.len() as u64;
    // Cells: (key, first home, home count, crossing segments).
    let mut cells: Vec<(u32, u32, u32, Vec<u32>)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < home.len() || j < pairs.len() {
        let k = match (home.get(i), pairs.get(j)) {
            (Some(&h), Some(p)) => h.min(p.0),
            (Some(&h), None) => h,
            (None, Some(p)) => p.0,
            (None, None) => unreachable!(),
        };
        let first = i as u32;
        while home.get(i) == Some(&k) {
            i += 1;
        }
        let mut cross = Vec::new();
        while let Some(&(_, s)) = pairs.get(j).filter(|p| p.0 == k) {
            cross.push(s);
            j += 1;
        }
        cells.push((k, first, i as u32 - first, cross));
    }
    let (mut prev_key, mut prev_cross) = (0u32, 0u32);
    let mut w = BlockWriter::new("rgrd", path, SPILL_BLOCKS)?;
    for (k, first, nhome, cross) in &cells {
        w.record(*k, true, |start, out| {
            if start {
                put(out, u64::from(*first));
                (prev_key, prev_cross) = (*k, 0);
            }
            put(out, u64::from(k - prev_key));
            prev_key = *k;
            put(out, u64::from(*nhome));
            put(out, cross.len() as u64);
            if let Some(&c0) = cross.first() {
                put(out, zigzag(c0 as i32 - prev_cross as i32));
                prev_cross = c0;
                for w in cross.windows(2) {
                    put(out, u64::from(w[1] - w[0]));
                }
            }
        })?;
    }
    let n = cells.len() as u64;
    Ok((
        BlockedSection {
            id: core::RGRD,
            count: n as u32,
            frames: w.finish(0)?.0,
        },
        n,
        cross_pairs,
    ))
}

/// A copy of a node: the plain node, the copy, and the segment directions it may leave by, as
/// `RCPY` stores them.
type Copied = (u32, u32, Vec<u32>);

/// The copies, with the graph's node numbers but the segments' new ones (`seg_id`). With a
/// U-turn penalty, each direction is `dir << 1 | uturn`.
fn copied(g: &Graph, seg_id: &[u32]) -> Vec<Copied> {
    let uturns = g.stats.uturn_penalty_s > 0;
    g.copy_of
        .par_iter()
        .enumerate()
        .map(|(i, &p)| {
            let c = g.base_nodes + i as u32;
            let mut leaves: Vec<u32> = g
                .csr
                .out(c)
                .iter()
                .map(|e| {
                    let dir = renumbered(seg_id, e.seg);
                    match uturns {
                        true => dir << 1 | u32::from(e.uturn_ds > 0),
                        false => dir,
                    }
                })
                .collect();
            leaves.sort_unstable();
            leaves.dedup();
            (p, c, leaves)
        })
        .collect()
}

/// `RCPY`: per plain node, its copies and the segment directions each may leave by.
fn copies(mut list: Vec<Copied>, o: &Order, path: SpillPath) -> Result<(BlockedSection, u64)> {
    for (p, c, _) in &mut list {
        (*p, *c) = (o.id[*p as usize], o.id[*c as usize]);
    }
    list.par_sort_unstable();
    let mut prev = 0u32;
    let mut w = BlockWriter::new("rcpy", path, SPILL_BLOCKS)?;
    for (p, c, leaves) in &list {
        // A node's copies stay in one block; 0 is `prev` before the first, which starts one.
        w.record(*p, *p != prev, |start, out| {
            if start {
                prev = *p;
            }
            put(out, u64::from(p - prev));
            prev = *p;
            put(out, zigzag(*c as i32 - *p as i32));
            put(out, leaves.len() as u64);
            let mut last = 0;
            for (k, &l) in leaves.iter().enumerate() {
                put(out, u64::from(if k == 0 { l } else { l - last }));
                last = l;
            }
        })?;
    }
    let n = list.len() as u64;
    Ok((
        BlockedSection {
            id: core::RCPY,
            count: n as u32,
            frames: w.finish(0)?.0,
        },
        n,
    ))
}

/// `RJCT`: the exit number at each junction node and its copies.
fn junctions(
    exits: &[(u32, String)],
    copy_of: &[u32],
    base_nodes: u32,
    o: &Order,
    path: SpillPath,
) -> Result<(BlockedSection, u64)> {
    let mut copies: Vec<(u32, u32)> = copy_of
        .iter()
        .enumerate()
        .map(|(i, &p)| (p, base_nodes + i as u32))
        .collect();
    copies.sort_unstable();
    let mut list: Vec<(u32, &str)> = Vec::new();
    for (v, r) in exits {
        list.push((o.id[*v as usize], r));
        let from = copies.partition_point(|c| c.0 < *v);
        for &(_, c) in copies[from..].iter().take_while(|c| c.0 == *v) {
            list.push((o.id[c as usize], r));
        }
    }
    list.sort_unstable();
    let mut prev = 0u32;
    let mut w = BlockWriter::new("rjct", path, SPILL_BLOCKS)?;
    for &(v, r) in &list {
        w.record(v, true, |start, out| {
            if start {
                prev = v;
            }
            put(out, u64::from(v - prev));
            prev = v;
            put_str(out, r);
        })?;
    }
    let n = list.len() as u64;
    Ok((
        BlockedSection {
            id: core::RJCT,
            count: n as u32,
            frames: w.finish(0)?.0,
        },
        n,
    ))
}

pub fn print_sizes(s: &Sizes) {
    let m = crate::mib;
    eprintln!(
        "  routing: {} nodes ({} at the top, {:.1} MiB), {} edges, {} segments ({} points, {} \
         with a street, {} with a label), {} labels, {} cells ({} crossings), {} copies, {} \
         exit numbers; {:.1} s",
        s.nodes,
        s.top_nodes,
        m(s.top_bytes),
        s.edges,
        s.segments,
        s.segment_points,
        s.segments_with_street,
        s.segments_with_label,
        s.labels,
        s.cells,
        s.cross_pairs,
        s.copies,
        s.junctions,
        s.encode_s
    );
    eprintln!(
        "  routing: RCHE {:.1} MiB, RGEO {:.1} ({:.1} raw), RNAM {:.2}, RGRD {:.2}, \
         RCPY {:.2}, RJCT {:.2}, RHDR {:.3}; {:.1} MiB in all",
        m(s.rche),
        m(s.rgeo),
        m(s.rgeo_raw),
        m(s.rnam),
        m(s.rgrd),
        m(s.rcpy),
        m(s.rjct),
        m(s.rhdr),
        m(s.total())
    );
}

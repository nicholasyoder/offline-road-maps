//! The contraction hierarchy (phase 3 step 3.2) of the car graph ([`crate::graph`]).
//!
//! Nodes are contracted in rounds ([`contract`]). Each round takes the remaining nodes whose
//! priority is lower than every neighbour's and among the lowest 1% ([`Params::share`]; a
//! larger share gives more shortcuts), an independent set, and contracts them across
//! threads: the witness searches ([`witness`]) skip the whole set, so they see only nodes
//! that stay, and the shortcuts are added after. Then the neighbours' priorities are
//! computed again. The priority is the edge difference (shortcuts added minus arcs removed),
//! the contracted neighbours and the depth, each weighted ([`Params`]).
//!
//! The avoid flags ([`AVOID`]: tolls and ferries, decision 3) stay on the arcs: a shortcut
//! carries the union of its two arcs' flags, and only a witness with no flag the shortcut
//! lacks removes it. Parallel arcs between two nodes are kept while neither dominates the
//! other (shorter with fewer flags), so a toll road and the free road beside it both stay.
//! One hierarchy answers every combination of avoided flags exactly.
//!
//! **Memory** (`docs/dev/builder-memory-plan.md`, M7). [`Arcs`] is made from the graph, which
//! is not needed after it; each node's arcs are in [`arcs::Lists`], and go to disk when the
//! node is contracted.
//!
//! [`check`] compares queries with Dijkstra on the graph, and holds `omp-builder ch`.

mod arcs;
pub mod check;
#[cfg(test)]
mod tests;
mod witness;

use std::time::Instant;

use anyhow::Result;
use omp_core::profile::{FERRY, TOLL};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::graph::Csr;
use crate::peak_rss_mib;
use crate::spill::SpillPath;
use arcs::{BLOCK, Done, Lists};
use witness::{Search, Shortcut};

/// The flags a route can avoid.
pub const AVOID: u8 = TOLL | FERRY;
/// [`ChEdge::flags`]: a shortcut, whose `mid` is its middle node; otherwise `mid` is the
/// base edge's index in [`Csr::edges`].
pub const SHORTCUT: u8 = 0x40;
/// [`Arc::bits`]: the arc leaves the node whose list holds it, or enters it.
const OUT: u8 = 0x10;
const IN: u8 = 0x20;

/// An arc of the graph being contracted, kept in the lists of both its ends.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Arc {
    other: u32,
    weight: u32,
    mid: u32,
    /// Avoid flags, [`SHORTCUT`], and [`OUT`] or [`IN`].
    bits: u8,
}

impl Arc {
    fn same_pair(&self, b: &Arc) -> bool {
        self.other == b.other && (self.bits ^ b.bits) & (OUT | IN) == 0
    }

    fn dominates(&self, b: &Arc) -> bool {
        self.weight <= b.weight && self.bits & AVOID & !b.bits == 0
    }
}

/// Adds `a` to `list` unless an arc between the same nodes in the same direction dominates
/// it, and removes those it dominates.
fn insert(list: &mut Vec<Arc>, a: Arc) {
    if list.iter().any(|b| b.same_pair(&a) && b.dominates(&a)) {
        return;
    }
    list.retain(|b| !(b.same_pair(&a) && a.dominates(b)));
    list.push(a);
}

/// The weights of the priority terms, the witness search limit and the round size. The
/// defaults were tuned on Ohio (see step 3.2 in `docs/dev/phase3-plan.md`).
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Params {
    pub edge_difference: i64,
    pub contracted_neighbours: i64,
    pub depth: i64,
    /// Nodes a witness search settles at most.
    pub settled: usize,
    /// The share of the remaining nodes, lowest priority first, a round may contract.
    pub share: f64,
    /// Keep the avoid flags; without them, the hierarchy has one metric (to measure the
    /// flags' cost).
    pub flags: bool,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            edge_difference: 8,
            contracted_neighbours: 2,
            depth: 4,
            settled: 500,
            share: 0.01,
            flags: true,
        }
    }
}

/// An edge of the hierarchy, stored at its lower node.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChEdge {
    /// The higher node.
    pub other: u32,
    /// Tenths of a second, as [`crate::graph::Edge::weight`].
    pub weight: u32,
    /// The middle node of a shortcut, or the base edge.
    pub mid: u32,
    /// Avoid flags and [`SHORTCUT`].
    pub flags: u8,
}

/// Edges grouped by their lower node: `v`'s are `edges[first[v]..first[v + 1]]`.
#[derive(Default, Serialize, Deserialize)]
pub struct ChCsr {
    pub first: Vec<u32>,
    pub edges: Vec<ChEdge>,
}

impl ChCsr {
    pub fn at(&self, v: u32) -> &[ChEdge] {
        &self.edges[self.first[v as usize] as usize..self.first[v as usize + 1] as usize]
    }
}

#[derive(Serialize, Deserialize)]
pub struct Ch {
    /// Contraction order: `v` is the `rank[v]`-th node contracted.
    pub rank: Vec<u32>,
    /// Edges from a node up to higher ones (the forward search's), and edges into a node
    /// from higher ones (the backward search's), by the lower node.
    pub up: ChCsr,
    pub down: ChCsr,
    pub stats: Stats,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Stats {
    pub nodes: u64,
    /// The graph's edges, and the arcs left of them when parallel ones are pruned.
    pub base_edges: u64,
    pub base_arcs: u64,
    pub up_edges: u64,
    pub down_edges: u64,
    pub shortcuts: u64,
    /// Edges with a toll or ferry flag, shortcuts among them.
    pub flagged_edges: u64,
    pub flagged_shortcuts: u64,
    pub rounds: u64,
    pub max_depth: u32,
    pub max_weight_ds: u32,
    /// Phase 0's estimate: 12 bytes per node and per edge.
    pub bytes_estimate: u64,
    pub contract_s: f64,
    pub peak_rss_mib: f64,
}

/// A node's tie-breaker, so neighbours with equal priority do not all wait on each other.
fn mix(v: u32) -> u32 {
    let mut x = v.wrapping_mul(0x9e37_79b9);
    x ^= x >> 16;
    x = x.wrapping_mul(0x85eb_ca6b);
    x ^ x >> 13
}

/// The `k`-th lowest priority of `nodes`, counting from 0. Nearly always near the lowest of
/// all, so the priorities up to some way above that are counted, and only if that is not
/// enough are they sorted.
fn kth_priority(nodes: &[u32], prio: &[i64], k: usize) -> i64 {
    const COUNTED: usize = 1 << 12;
    let of = |v: &u32| prio[*v as usize];
    let low = nodes.par_iter().map(of).min().expect("nodes are left");
    let counts = nodes
        .par_chunks(1 << 16)
        .fold(
            || vec![0usize; COUNTED],
            |mut counts, nodes| {
                for v in nodes {
                    if let Some(c) = counts.get_mut((of(v) - low) as usize) {
                        *c += 1;
                    }
                }
                counts
            },
        )
        .reduce(
            || vec![0; COUNTED],
            |mut a, b| {
                a.iter_mut().zip(b).for_each(|(a, b)| *a += b);
                a
            },
        );
    let mut below = 0;
    for (i, c) in counts.into_iter().enumerate() {
        below += c;
        if below > k {
            return low + i as i64;
        }
    }
    let mut all: Vec<i64> = nodes.par_iter().map(of).collect();
    *all.select_nth_unstable(k).1
}

/// Rounds with at least this many nodes left end with [`crate::release_memory`].
const TRIM_NODES: usize = 1 << 20;

/// The arcs of a graph, ready to be contracted.
pub struct Arcs {
    lists: Lists,
    nodes: usize,
    base_edges: u64,
    start: Instant,
}

/// Contracts the graph `arcs` were made of. `path` gives the path of a spill file.
pub fn contract(arcs: Arcs, p: &Params, path: SpillPath) -> Result<Ch> {
    let Arcs {
        mut lists,
        nodes: n,
        base_edges,
        start,
    } = arcs;
    crate::release_memory();
    let mut done = Done::create(path)?;
    let base_arcs = lists.arcs() / 2;
    eprintln!(
        "  ch: {n} nodes, {base_arcs} arcs, {:.1} s, peak RSS {:.0} MiB",
        start.elapsed().as_secs_f64(),
        peak_rss_mib()
    );

    let mut rank = vec![u32::MAX; n];
    let mut depth = vec![0u32; n];
    let mut neighbours = vec![0u32; n];
    let mut batch_mark = vec![false; n];
    let mut dirty = vec![false; n];
    let priority = |lists: &Lists, v: u32, depth: u32, neighbours: u32, s: &mut Search| {
        let mut out = Vec::new();
        witness::shortcuts(lists, v, p.settled, &|_| false, s, &mut out);
        // Each shortcut is an arc at both its ends, as each removed arc was.
        p.edge_difference * (out.len() as i64 - lists.at(v).len() as i64)
            + p.contracted_neighbours * i64::from(neighbours)
            + p.depth * i64::from(depth)
    };
    let mut prio: Vec<i64> = (0..n as u32)
        .into_par_iter()
        .map_init(Search::default, |s, v| priority(&lists, v, 0, 0, s))
        .collect();
    let mut remaining: Vec<u32> = (0..n as u32).collect();
    let mut next_rank = 0u32;
    let mut stats = Stats {
        nodes: n as u64,
        base_edges,
        base_arcs,
        ..Stats::default()
    };
    let mut report = Instant::now();
    let mut added = 0u64;
    while !remaining.is_empty() {
        let key = |v: u32| (prio[v as usize], mix(v), v);
        let left = remaining.len();
        let k = ((left as f64 * p.share) as usize).min(left - 1);
        let cut = kth_priority(&remaining, &prio, k);
        // In order of the nodes, as `remaining` is.
        let batch: Vec<u32> = remaining
            .par_iter()
            .copied()
            .filter(|&v| {
                prio[v as usize] <= cut && lists.at(v).iter().all(|a| key(v) < key(a.other))
            })
            .collect();
        done.add(&lists, &batch)?;
        for &v in &batch {
            batch_mark[v as usize] = true;
        }
        let skip = |x: u32| batch_mark[x as usize];
        let shortcuts: Vec<Shortcut> = batch
            .par_iter()
            .map_init(Search::default, |s, &v| {
                let mut out = Vec::new();
                witness::shortcuts(&lists, v, p.settled, &skip, s, &mut out);
                out
            })
            .flatten_iter()
            .collect();
        let mut touched = Vec::new();
        for &v in &batch {
            rank[v as usize] = next_rank;
            next_rank += 1;
            for a in lists.at(v) {
                let o = a.other as usize;
                depth[o] = depth[o].max(depth[v as usize] + 1);
                neighbours[o] += 1;
                if !dirty[o] {
                    dirty[o] = true;
                    touched.push(a.other);
                }
            }
        }
        touched.par_sort_unstable();
        added += shortcuts.len() as u64;
        let mut adds: Vec<(u32, Arc)> = Vec::with_capacity(2 * shortcuts.len());
        adds.extend(shortcuts.iter().flat_map(Shortcut::arcs));
        drop(shortcuts);
        adds.par_sort_unstable_by_key(|(v, a)| (*v, a.other, a.bits, a.weight, a.mid));
        lists
            .blocks
            .par_iter_mut()
            .enumerate()
            .for_each_init(Vec::new, |list, (b, block)| {
                let (lo, hi) = ((b * BLOCK) as u32, ((b + 1) * BLOCK) as u32);
                let range =
                    |v: &[u32]| v.partition_point(|&x| x < lo)..v.partition_point(|&x| x < hi);
                for &v in &batch[range(&batch)] {
                    block.set((v - lo) as usize, &[]);
                }
                // The nodes that get arcs are among the touched.
                let mut adds = &adds[adds.partition_point(|(v, _)| *v < lo)..];
                for &v in &touched[range(&touched)] {
                    let i = (v - lo) as usize;
                    list.clear();
                    let old = block.at(i).iter();
                    list.extend(old.filter(|a| !batch_mark[a.other as usize]));
                    while let Some(((_, a), rest)) =
                        adds.split_first().filter(|((to, _), _)| *to == v)
                    {
                        insert(list, *a);
                        adds = rest;
                    }
                    block.set(i, list);
                }
                block.tidy();
            });
        drop(adds);
        for &v in &batch {
            batch_mark[v as usize] = false;
        }
        remaining = remaining
            .par_iter()
            .copied()
            .filter(|&v| rank[v as usize] == u32::MAX)
            .collect();
        let new: Vec<i64> = touched
            .par_iter()
            .map_init(Search::default, |s, &v| {
                priority(&lists, v, depth[v as usize], neighbours[v as usize], s)
            })
            .collect();
        for (&v, p) in touched.iter().zip(new) {
            prio[v as usize] = p;
            dirty[v as usize] = false;
        }
        stats.rounds += 1;
        // The lists shrink all the time, but the allocator keeps what they free: 5 GiB for North
        // America. The late rounds, most of them, free next to nothing.
        if left >= TRIM_NODES {
            crate::release_memory();
        }
        if report.elapsed().as_secs() >= 30 {
            report = Instant::now();
            eprintln!(
                "  ch: round {}, {} nodes left, {} shortcuts, {:.0} s, peak RSS {:.0} MiB",
                stats.rounds,
                remaining.len(),
                added,
                start.elapsed().as_secs_f64(),
                peak_rss_mib()
            );
        }
    }
    drop((prio, batch_mark, dirty, neighbours, remaining, lists));
    stats.max_depth = depth.iter().copied().max().unwrap_or(0);
    drop(depth);
    crate::release_memory();

    let (up, down) = done.hierarchy(n)?;
    let all = || up.edges.iter().chain(&down.edges);
    stats.up_edges = up.edges.len() as u64;
    stats.down_edges = down.edges.len() as u64;
    stats.shortcuts = all().filter(|e| e.flags & SHORTCUT != 0).count() as u64;
    stats.flagged_edges = all().filter(|e| e.flags & AVOID != 0).count() as u64;
    stats.flagged_shortcuts = all()
        .filter(|e| e.flags & AVOID != 0 && e.flags & SHORTCUT != 0)
        .count() as u64;
    stats.max_weight_ds = all().map(|e| e.weight).max().unwrap_or(0);
    stats.bytes_estimate = 12 * (stats.nodes + stats.up_edges + stats.down_edges);
    stats.contract_s = start.elapsed().as_secs_f64();
    stats.peak_rss_mib = peak_rss_mib();
    Ok(Ch {
        rank,
        up,
        down,
        stats,
    })
}

impl Arcs {
    /// Each node's arcs, in and out, with the avoid flags if [`Params::flags`]; loops left out
    /// and parallel arcs pruned.
    pub fn new(g: &Csr, p: &Params) -> Self {
        let start = Instant::now();
        let mask = if p.flags { AVOID } else { 0 };
        let n = g.nodes();
        // The edges into each node, by a counting sort.
        let mut first = vec![0u32; n + 1];
        for e in &g.edges {
            first[e.to as usize + 1] += 1;
        }
        for i in 0..n {
            first[i + 1] += first[i];
        }
        let mut next = first.clone();
        let mut into = vec![0u32; g.edges.len()];
        for (i, e) in g.edges.iter().enumerate() {
            let slot = &mut next[e.to as usize];
            into[*slot as usize] = i as u32;
            *slot += 1;
        }
        drop(next);
        let arc = |other, i: u32, dir| {
            let e = &g.edges[i as usize];
            Arc {
                other,
                weight: e.weight(),
                mid: i,
                bits: e.flags & mask | dir,
            }
        };
        let lists = Lists::new(n, |v, list| {
            for i in g.first[v as usize]..g.first[v as usize + 1] {
                let to = g.edges[i as usize].to;
                if to != v {
                    insert(list, arc(to, i, OUT));
                }
            }
            for &i in &into[first[v as usize] as usize..first[v as usize + 1] as usize] {
                let from = g.source(i);
                if from != v {
                    insert(list, arc(from, i, IN));
                }
            }
        });
        Arcs {
            lists,
            nodes: n,
            base_edges: g.edges.len() as u64,
            start,
        }
    }
}

pub fn print_stats(s: &Stats) {
    eprintln!(
        "  ch: {} nodes, {} base edges ({} arcs), {} up + {} down edges ({:.2} per base \
         edge), {} shortcuts; {} flagged edges ({} shortcuts); {} rounds, depth {}, longest \
         {:.0} s; about {:.0} MiB; {:.1} s, peak RSS {:.0} MiB",
        s.nodes,
        s.base_edges,
        s.base_arcs,
        s.up_edges,
        s.down_edges,
        (s.up_edges + s.down_edges) as f64 / s.base_edges.max(1) as f64,
        s.shortcuts,
        s.flagged_edges,
        s.flagged_shortcuts,
        s.rounds,
        s.max_depth,
        f64::from(s.max_weight_ds) / 10.0,
        crate::mib(s.bytes_estimate),
        s.contract_s,
        s.peak_rss_mib
    );
}

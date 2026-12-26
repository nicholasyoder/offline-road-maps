//! The car routing graph (phase 3 step 3.1): the roads and ferries of a PBF that the car
//! profile ([`omp_core::profile`]) lets a car use, cut into edges between intersections,
//! with turn restrictions applied by splitting nodes ([`restrict`]) and the small strongly
//! connected components marked ([`scc`]). With a U-turn penalty (phase 4 step 4.4), the
//! same splitting gives each junction a copy per approach, so turning back the way a route
//! came can cost more than the time shown.
//!
//! [`read`] reads the PBF in three passes (restrictions, ways, nodes) into an [`Input`], and
//! [`build`] makes the [`Graph`] from it, so tests can build an input by hand.
//!
//! Each stretch of a way between two graph nodes is a [`Segment`], with its geometry
//! simplified to 2 m; its one or two directed edges point to it. The segments, the ways'
//! classes and labels, and the exit numbers are what the pack's `RGEO`, `RNAM` and `RJCT`
//! are made of (step 3.3).
//!
//! Signals, gates and toll booths that are not intersections are not nodes of the graph:
//! their delay and toll flag go on the edges through them, counted where an edge enters the
//! node, so a route pays each once. Blocking barriers (bollards) cut the road: each road
//! leading to one ends at its own copy of the node.

mod read;
mod restrict;
mod scc;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::ops::Range;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use clap::Args;
use omp_core::geo;
use omp_core::profile::{self, FERRY, TOLL};
use omp_core::route::{FERRY_CLASS, Label};
use omp_core::street::CLASSES;
use omp_core::varint::{put, zigzag};
use serde::{Deserialize, Serialize};

use crate::geom::{self, P};
use crate::pbf::Pbf;
use crate::pbf::nodes::{NodeRanks, NodeSet};
use crate::{mib, peak_rss_mib};
pub use read::{ReadStats, read};
pub use restrict::RestrictionStats;
pub use scc::ComponentStats;

/// Edge flags: [`RESTRICTED`], a road a car may use only to start or end a route on it;
/// [`ENTRY`], a restricted edge leaving a node that a road open to all also touches, so a
/// route entering the restricted roads there pays [`profile::RESTRICTED_PENALTY_S`].
pub use omp_core::route::{ENTRY, RESTRICTED};

/// Segment geometry is simplified to this, as streets' is.
pub const SIMPLIFY_M: f64 = 2.0;
/// Stored points are multiples of 2^`SHIFT` world units.
pub const SHIFT: u32 = omp_core::route::SHIFT;

/// Nodes in a strongly connected component smaller than this are marked small, so snapping
/// prefers the large network (OSRM's `small_component_size`).
pub const SMALL_COMPONENT: u32 = 1000;

/// How a car may use one direction of a way: km/h (0 = not at all) and edge flags.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Dir {
    pub kmh: f32,
    pub flags: u8,
}

/// What directions need of a way, beyond the profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WayInfo {
    /// Index into [`CLASSES`], or [`FERRY_CLASS`].
    pub class: u8,
    pub roundabout: bool,
    /// Index into [`Graph::labels`]; 0 is the empty label.
    pub label: u32,
}

/// A way's class and roundabout flag, and its label: its name and signs, kept only for a
/// ferry (which has no street) or a way with signs (`destination`, `destination:ref`,
/// `junction:ref`). Other ways are named by their street.
pub fn way_tags(tags: &[(&str, &str)]) -> (u8, bool, Label) {
    let get = |k: &str| tags.iter().find(|t| t.0 == k).map_or("", |t| t.1);
    let ferry = get("route") == "ferry";
    let class = match ferry {
        true => FERRY_CLASS,
        false => CLASSES
            .iter()
            .position(|c| *c == get("highway"))
            .unwrap_or(CLASSES.len() - 1) as u8,
    };
    let roundabout = matches!(get("junction"), "roundabout" | "circular");
    let mut label = Label {
        name: String::new(),
        refs: String::new(),
        destination: get("destination").to_owned(),
        destination_ref: get("destination:ref").to_owned(),
        junction_ref: get("junction:ref").to_owned(),
    };
    if ferry || !label.is_empty() {
        label.name = get("name").to_owned();
        label.refs = get("ref").to_owned();
    }
    (class, roundabout, label)
}

/// Labels, each stored once; index 0 is the empty label.
pub struct Labels {
    pub list: Vec<Label>,
    index: HashMap<Label, u32>,
}

impl Default for Labels {
    fn default() -> Self {
        Labels {
            list: vec![Label::default()],
            index: HashMap::from([(Label::default(), 0)]),
        }
    }
}

impl Labels {
    pub fn intern(&mut self, l: Label) -> u32 {
        if let Some(&i) = self.index.get(&l) {
            return i;
        }
        let i = self.list.len() as u32;
        self.list.push(l.clone());
        self.index.insert(l, i);
        i
    }
}

/// A way the car profile keeps.
#[derive(Clone)]
pub struct WayIn {
    pub id: i64,
    /// Along the way's nodes, and against them.
    pub dirs: [Dir; 2],
    /// A ferry's crossing time from its `duration`.
    pub duration_s: Option<f32>,
    pub ferry: bool,
    pub info: WayInfo,
    /// Its nodes in [`Input::refs`] and [`Input::coords`].
    pub refs: Range<usize>,
}

impl WayIn {
    pub fn new(id: i64, way: &profile::Way, info: WayInfo, refs: Range<usize>) -> Self {
        let dir = |d: Option<profile::Direction>| {
            d.map_or(Dir::default(), |d| Dir {
                kmh: d.kmh as f32,
                flags: d.flags | if d.restricted { RESTRICTED } else { 0 },
            })
        };
        WayIn {
            id,
            dirs: [dir(way.forward), dir(way.backward)],
            duration_s: way.duration_s.map(|d| d as f32),
            ferry: way.ferry,
            info,
            refs,
        }
    }
}

/// A restriction's `via` members.
#[derive(Clone, Debug, PartialEq)]
pub enum Via {
    Node(i64),
    /// Via ways in the relation's member order.
    Ways(Vec<i64>),
}

/// A `type=restriction` relation that applies to cars.
#[derive(Clone, Debug)]
pub struct RestrictionIn {
    pub id: i64,
    pub kind: profile::Restriction,
    pub from: Vec<i64>,
    pub via: Via,
    pub to: Vec<i64>,
}

/// What [`read`] gives [`build`].
pub struct Input {
    /// Sorted by ID.
    pub ways: Vec<WayIn>,
    /// The ways' node IDs, and their locations.
    pub refs: Vec<i64>,
    pub coords: Vec<P>,
    /// The nodes on those ways that the profile does something with.
    pub nodes: HashMap<i64, profile::Node>,
    pub restrictions: Vec<RestrictionIn>,
    pub labels: Labels,
    /// `highway=motorway_junction` nodes with a `ref`: their exit numbers.
    pub junctions: Vec<(i64, String)>,
    pub read: ReadStats,
}

/// A directed edge, stored with its source node's edges.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub to: u32,
    /// Travel time in tenths of a second, with the delays of the signals and barriers it
    /// enters.
    pub time_ds: u32,
    /// Its segment (whose way and length it has) and whether it runs against the segment's
    /// points: `segment << 1 | reversed`.
    pub seg: u32,
    /// [`TOLL`], [`FERRY`], [`RESTRICTED`], [`ENTRY`].
    pub flags: u8,
    /// The U-turn penalty in tenths of a second, on an edge back the way its copy of a
    /// junction was reached ([`restrict`]); 0 on every other edge.
    pub uturn_ds: u16,
}

impl Edge {
    /// What the route minimizes: the time, plus the penalties for entering restricted roads
    /// and for a U-turn.
    pub fn weight(&self) -> u32 {
        self.time_ds
            + u32::from(self.uturn_ds)
            + match self.flags & ENTRY {
                0 => 0,
                _ => profile::RESTRICTED_PENALTY_S * 10,
            }
    }
}

/// Edges grouped by source node: node `v`'s are `edges[first[v]..first[v + 1]]`.
#[derive(Default, Serialize, Deserialize)]
pub struct Csr {
    pub first: Vec<u32>,
    pub edges: Vec<Edge>,
}

impl Csr {
    pub fn nodes(&self) -> usize {
        self.first.len().saturating_sub(1)
    }

    pub fn out(&self, v: u32) -> &[Edge] {
        &self.edges[self.first[v as usize] as usize..self.first[v as usize + 1] as usize]
    }

    /// From edges in any order, with their source nodes.
    pub(crate) fn from_edges(nodes: usize, list: Vec<(u32, Edge)>) -> Csr {
        let mut first = vec![0u32; nodes + 1];
        for (from, _) in &list {
            first[*from as usize + 1] += 1;
        }
        for i in 0..nodes {
            first[i + 1] += first[i];
        }
        let mut next = first.clone();
        let blank = Edge {
            to: 0,
            time_ds: 0,
            seg: 0,
            flags: 0,
            uturn_ds: 0,
        };
        let mut edges = vec![blank; list.len()];
        for (from, e) in list {
            let slot = &mut next[from as usize];
            edges[*slot as usize] = e;
            *slot += 1;
        }
        Csr { first, edges }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Graph {
    pub csr: Csr,
    /// Per node.
    pub coords: Vec<P>,
    /// In a strongly connected component of fewer than [`SMALL_COMPONENT`] nodes, and so are
    /// all its copies.
    pub small: Vec<bool>,
    /// Per segment: no node or copy outside the small components leaves by it, so a route
    /// from the large network cannot reach it.
    pub small_segments: Vec<bool>,
    /// Nodes `0..base_nodes` are intersections, way ends and barrier ends; the rest are
    /// copies made by turn restrictions, of the nodes in `copy_of`.
    pub base_nodes: u32,
    pub copy_of: Vec<u32>,
    /// OSM way IDs, by [`Segment::way`], and what directions need of them.
    pub ways: Vec<i64>,
    pub way_info: Vec<WayInfo>,
    pub labels: Vec<Label>,
    pub segments: Vec<Segment>,
    /// The segments' points, by [`Graph::points`].
    pub geo: Vec<u8>,
    pub geo_end: Vec<u64>,
    /// Exit numbers at base nodes, sorted.
    pub junctions: Vec<(u32, String)>,
    pub stats: Stats,
    /// The node paths the turn restrictions forbid, over base nodes, for `route --check`
    /// (step 3.4). Not saved: a graph read back from `graph --save` has none.
    #[serde(skip)]
    pub forbidden: Vec<Vec<u32>>,
}

/// A stretch of a way between two graph nodes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    /// Index into [`Graph::ways`].
    pub way: u32,
    /// The index in the way's nodes of the stretch's middle node, to find its street.
    pub vertex: u32,
    pub metres: f32,
}

impl Graph {
    /// Segment `s`'s points, simplified, from its first node to its last.
    pub fn points(&self, s: u32) -> Vec<P> {
        let start = match s {
            0 => 0,
            _ => self.geo_end[s as usize - 1],
        };
        decode_points(&self.geo[start as usize..self.geo_end[s as usize] as usize])
    }
}

impl Graph {
    /// Segment `s`'s first point, without decoding the rest.
    pub fn first_point(&self, s: u32) -> P {
        let start = match s {
            0 => 0,
            _ => self.geo_end[s as usize - 1],
        };
        let mut r = omp_core::varint::Reader::new(&self.geo[start as usize..]);
        r.count().expect("graph points");
        let x = r.varint().expect("graph points") as u32;
        let y = r.varint().expect("graph points") as u32;
        [x << SHIFT, y << SHIFT]
    }
}

/// `npts:varint x:varint y:varint (dx:zvarint dy:zvarint)*`, in units of 2^[`SHIFT`].
fn encode_points(pts: &[P], out: &mut Vec<u8>) {
    put(out, pts.len() as u64);
    let mut cur = [0i64; 2];
    for (i, p) in pts.iter().enumerate() {
        let q = [i64::from(p[0] >> SHIFT), i64::from(p[1] >> SHIFT)];
        match i {
            0 => {
                put(out, q[0] as u64);
                put(out, q[1] as u64);
            }
            _ => {
                put(out, zigzag((q[0] - cur[0]) as i32));
                put(out, zigzag((q[1] - cur[1]) as i32));
            }
        }
        cur = q;
    }
}

fn decode_points(b: &[u8]) -> Vec<P> {
    let mut r = omp_core::varint::Reader::new(b);
    let n = r.count().expect("graph points");
    let mut cur = [0i64; 2];
    (0..n)
        .map(|i| {
            match i {
                0 => cur = [r.varint().unwrap() as i64, r.varint().unwrap() as i64],
                _ => {
                    cur[0] += i64::from(r.zvarint().unwrap());
                    cur[1] += i64::from(r.zvarint().unwrap());
                }
            }
            [(cur[0] as u32) << SHIFT, (cur[1] as u32) << SHIFT]
        })
        .collect()
}

/// `pts` quantized to 2^[`SHIFT`] units and simplified to [`SIMPLIFY_M`]; at least two
/// points.
fn simplified(pts: &[P]) -> Vec<P> {
    let mut q: Vec<P> = Vec::with_capacity(pts.len());
    for p in pts {
        let s = [(p[0] >> SHIFT) << SHIFT, (p[1] >> SHIFT) << SHIFT];
        if q.last() != Some(&s) {
            q.push(s);
        }
    }
    if q.len() < 2 {
        q.push(q[0]);
        return q;
    }
    let tolerance = SIMPLIFY_M / geom::metres_per_unit(q[0]);
    geom::simplify_kept(&q, tolerance)
        .into_iter()
        .map(|i| q[i])
        .collect()
}

#[derive(Default, Serialize, Deserialize)]
pub struct Stats {
    pub read: ReadStats,
    /// Ferries left out because one end meets no road.
    pub ferries_unconnected: u64,
    pub ways: u64,
    /// Before restrictions: intersections and way ends, then the extra ends at blocking
    /// barriers.
    pub base_nodes: u64,
    pub barrier_nodes: u64,
    pub base_edges: u64,
    /// Stretches between graph nodes, their stored points and bytes.
    pub segments: u64,
    pub segment_points: u64,
    pub geo_bytes: u64,
    pub labels: u64,
    pub junctions: u64,
    /// Edges that would start and end at the same node: a node repeated in a way.
    pub loops: u64,
    pub nodes: u64,
    pub edges: u64,
    pub toll_edges: u64,
    pub ferry_edges: u64,
    pub restricted_edges: u64,
    pub entry_edges: u64,
    /// Seconds a U-turn at a junction costs in the weight (0: none; phase 4 step 4.4).
    #[serde(default)]
    pub uturn_penalty_s: u32,
    /// The largest [`Edge::weight`], in tenths of a second.
    pub max_weight_ds: u32,
    pub restrictions: RestrictionStats,
    pub components: ComponentStats,
    pub read_s: f64,
    pub build_s: f64,
    pub restrict_s: f64,
    pub components_s: f64,
    pub peak_rss_mib: f64,
}

/// The largest U-turn penalty, in seconds ([`Edge::uturn_ds`] holds tenths in 16 bits).
pub const MAX_UTURN_S: u32 = 3600;

/// Reads the PBF and builds its graph, with a U-turn penalty of `uturn_s` seconds (0: none).
pub fn make(pbf: &Pbf, uturn_s: u32) -> Result<Graph> {
    let t = Instant::now();
    let input = read(pbf)?;
    let read_s = t.elapsed().as_secs_f64();
    eprintln!(
        "  graph read: {} ways, {} node refs, {read_s:.1} s, peak RSS {:.0} MiB",
        input.ways.len(),
        input.refs.len(),
        peak_rss_mib()
    );
    let mut g = build(input, uturn_s);
    g.stats.read_s = read_s;
    g.stats.peak_rss_mib = peak_rss_mib();
    Ok(g)
}

/// Seconds to travel `metres` of `w` in direction `d`, of the way's `total` metres.
fn travel_s(w: &WayIn, d: Dir, metres: f64, total: f64) -> f64 {
    let share = if total > 0.0 { metres / total } else { 1.0 };
    let run = match w.duration_s {
        Some(s) => f64::from(s) * share,
        None => metres / (f64::from(d.kmh) / 3.6),
    };
    match w.ferry {
        true => run + profile::FERRY_BOARDING_S * share,
        false => run,
    }
}

/// The graph of `input`, with a U-turn penalty of `uturn_s` seconds at junctions (0: none).
pub fn build(mut input: Input, uturn_s: u32) -> Graph {
    assert!(
        uturn_s <= MAX_UTURN_S,
        "U-turn penalty over {MAX_UTURN_S} s"
    );
    let start = Instant::now();
    let mut stats = Stats {
        read: std::mem::take(&mut input.read),
        uturn_penalty_s: uturn_s,
        ..Stats::default()
    };
    let refs = |w: &WayIn| &input.refs[w.refs.clone()];

    // Ferries must meet a road at both ends, or another ferry that does: a crossing is
    // often mapped as several ways that meet at sea (step 3.5 found all of BC Ferries'
    // Swartz Bay routes left out by a test of each way alone). Ferries with an end that
    // meets neither are dropped until none is left.
    let ends: HashSet<i64> = input
        .ways
        .iter()
        .filter(|w| w.ferry)
        .flat_map(|w| [refs(w)[0], *refs(w).last().unwrap()])
        .collect();
    let met: HashSet<i64> = input
        .ways
        .iter()
        .filter(|w| !w.ferry)
        .flat_map(|w| refs(w).iter().copied().filter(|id| ends.contains(id)))
        .collect();
    let ferries: Vec<usize> = (0..input.ways.len())
        .filter(|&i| input.ways[i].ferry)
        .collect();
    let mut kept: HashSet<usize> = ferries.iter().copied().collect();
    loop {
        // How many kept ferries pass through each end node.
        let mut on: HashMap<i64, u32> = HashMap::new();
        for &i in &kept {
            for &id in refs(&input.ways[i]) {
                if ends.contains(&id) {
                    *on.entry(id).or_default() += 1;
                }
            }
        }
        let ok = |id: i64| met.contains(&id) || on.get(&id).is_some_and(|&n| n > 1);
        let before = kept.len();
        kept.retain(|&i| {
            let r = refs(&input.ways[i]);
            ok(r[0]) && ok(*r.last().unwrap())
        });
        if kept.len() == before {
            break;
        }
    }
    let before = input.ways.len();
    let ways = std::mem::take(&mut input.ways);
    let ways: Vec<WayIn> = ways
        .into_iter()
        .enumerate()
        .filter(|(i, w)| !w.ferry || kept.contains(i))
        .map(|(_, w)| w)
        .collect();
    stats.ferries_unconnected = (before - ways.len()) as u64;
    stats.ways = ways.len() as u64;

    // Graph nodes: nodes on two ways (or twice on one), way ends and blocking barriers.
    // `read` put every ID in a node set already, so they fit.
    let (seen, at) = (NodeSet::new(), NodeSet::new());
    let mark = |set: &NodeSet, id| set.insert(id).expect("node IDs fit a node set");
    for w in &ways {
        let r = refs(w);
        for &id in r {
            if mark(&seen, id) {
                mark(&at, id);
            }
        }
        mark(&at, r[0]);
        mark(&at, r[r.len() - 1]);
    }
    for (&id, n) in &input.nodes {
        if n.block && seen.contains(id) {
            mark(&at, id);
        }
    }
    // A stretch that leaves a node and comes back to it with no graph node between (a loop
    // drive) gets its middle node too, so it is not left out as a loop.
    for w in &ways {
        let r = refs(w);
        let mut i = 0;
        for k in 1..r.len() {
            if at.contains(r[k]) {
                if r[k] == r[i] && k > i + 1 {
                    mark(&at, r[(i + k) / 2]);
                }
                i = k;
            }
        }
    }
    drop(seen);
    let ranks = NodeRanks::new(at);
    let mut coords = vec![[0u32; 2]; ranks.len() as usize];

    // Edges, way by way. A blocking barrier's first edge uses its node; later ones get a copy.
    let members: HashSet<i64> = input
        .restrictions
        .iter()
        .flat_map(|r| {
            let via = match &r.via {
                Via::Node(_) => &[][..],
                Via::Ways(w) => &w[..],
            };
            r.from.iter().chain(via).chain(&r.to).copied()
        })
        .collect();
    let mut seqs: HashMap<i64, Vec<u32>> = HashMap::new();
    let mut blocked_used: HashSet<u32> = HashSet::new();
    let mut list: Vec<(u32, Edge)> = Vec::new();
    let (mut segments, mut geo, mut geo_end) = (Vec::new(), Vec::new(), Vec::new());
    for (wi, w) in ways.iter().enumerate() {
        let r = refs(w);
        let pts = &input.coords[w.refs.clone()];
        let total: f64 = pts.windows(2).map(|p| geo::dist_m(p[0], p[1])).sum();
        let node = |k: usize| input.nodes.get(&r[k]);
        let mut id_at = |k: usize, coords: &mut Vec<P>| -> u32 {
            let rank = ranks.rank(r[k]).expect("graph node") as u32;
            coords[rank as usize] = pts[k];
            if node(k).is_some_and(|n| n.block) && !blocked_used.insert(rank) {
                coords.push(pts[k]);
                stats.barrier_nodes += 1;
                return coords.len() as u32 - 1;
            }
            rank
        };
        let mut seq = Vec::new();
        let (mut i, mut a, mut len) = (0, id_at(0, &mut coords), 0.0);
        for k in 1..r.len() {
            len += geo::dist_m(pts[k - 1], pts[k]);
            if ranks.rank(r[k]).is_none() {
                continue;
            }
            let b = id_at(k, &mut coords);
            seq.push(a);
            if a == b {
                stats.loops += 1;
            } else {
                // The segment runs the way's direction unless only the way back is open.
                let reversed = w.dirs[0].kmh <= 0.0;
                let sid = segments.len() as u32;
                segments.push(Segment {
                    way: wi as u32,
                    vertex: ((i + k) / 2) as u32,
                    metres: len as f32,
                });
                let mut line = simplified(&pts[i..=k]);
                if reversed {
                    line.reverse();
                }
                stats.segment_points += line.len() as u64;
                encode_points(&line, &mut geo);
                geo_end.push(geo.len() as u64);
                // Forward enters nodes i+1..=k; backward enters k-1..=i.
                for (fwd, from, to, nodes) in [(true, a, b, i + 1..k + 1), (false, b, a, i..k)] {
                    let d = w.dirs[usize::from(!fwd)];
                    if d.kmh <= 0.0 {
                        continue;
                    }
                    let (mut delay, mut flags) = (0, d.flags);
                    for n in nodes.filter_map(node) {
                        if !n.block
                            && if fwd {
                                n.applies.forward()
                            } else {
                                n.applies.backward()
                            }
                        {
                            delay += n.delay_s;
                            if n.toll {
                                flags |= TOLL;
                            }
                            if n.restricted {
                                flags |= RESTRICTED;
                            }
                        }
                    }
                    let s = travel_s(w, d, len, total) + f64::from(delay);
                    let e = Edge {
                        to,
                        time_ds: ((s * 10.0).round() as u32).max(1),
                        seg: sid << 1 | u32::from(fwd == reversed),
                        flags,
                        uturn_ds: 0,
                    };
                    list.push((from, e));
                }
            }
            (i, len) = (k, 0.0);
            a = match k + 1 < r.len() {
                true => id_at(k, &mut coords),
                false => b,
            };
        }
        seq.push(a);
        if members.contains(&w.id) {
            seqs.insert(w.id, seq);
        }
    }
    let n = coords.len();
    stats.base_nodes = n as u64;
    stats.base_edges = list.len() as u64;
    stats.segments = segments.len() as u64;
    stats.geo_bytes = geo.len() as u64;
    let mut junctions: Vec<(u32, String)> = std::mem::take(&mut input.junctions)
        .into_iter()
        .filter_map(|(id, r)| Some((ranks.rank(id)? as u32, r)))
        .collect();
    junctions.sort_unstable();
    junctions.dedup_by_key(|j| j.0);
    stats.junctions = junctions.len() as u64;
    stats.labels = input.labels.list.len() as u64 - 1;

    // Entering restricted roads from open ones costs the penalty.
    let mut open = vec![false; n];
    for (from, e) in &list {
        if e.flags & RESTRICTED == 0 {
            open[*from as usize] = true;
            open[e.to as usize] = true;
        }
    }
    for (from, e) in &mut list {
        if e.flags & RESTRICTED != 0 && open[*from as usize] {
            e.flags |= ENTRY;
        }
    }
    drop(open);
    let base = Csr::from_edges(n, list);
    stats.build_s = start.elapsed().as_secs_f64();

    let t = Instant::now();
    let way_ids: Vec<i64> = ways.iter().map(|w| w.id).collect();
    let way_info: Vec<WayInfo> = ways.iter().map(|w| w.info).collect();
    drop(ways);
    let via_rank = |id: i64| ranks.rank(id).map(|r| r as u32);
    let (csr, copy_of, forbidden) = restrict::apply(
        base,
        &seqs,
        via_rank,
        &input.restrictions,
        (uturn_s * 10) as u16,
        &mut stats.restrictions,
    );
    drop(ranks);
    for &c in &copy_of {
        coords.push(coords[c as usize]);
    }
    stats.restrict_s = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let (mut small, components) = scc::mark_small(&csr, SMALL_COMPONENT);
    // A segment is in the large network when a state there leaves by it.
    let mut small_segments = vec![true; segments.len()];
    for v in (0..csr.nodes() as u32).filter(|&v| !small[v as usize]) {
        for e in csr.out(v) {
            small_segments[(e.seg >> 1) as usize] = false;
        }
    }
    // Where every approach to a junction has a restriction, all of them arrive at copies and
    // nothing at the plain node, which is then a component of its own: it counts as large
    // when one of its copies is.
    for (i, &p) in copy_of.iter().enumerate() {
        if !small[n + i] {
            small[p as usize] = false;
        }
    }
    stats.components = components;
    stats.components_s = t.elapsed().as_secs_f64();

    stats.nodes = csr.nodes() as u64;
    stats.edges = csr.edges.len() as u64;
    let count = |f: u8| csr.edges.iter().filter(|e| e.flags & f != 0).count() as u64;
    stats.toll_edges = count(TOLL);
    stats.ferry_edges = count(FERRY);
    stats.restricted_edges = count(RESTRICTED);
    stats.entry_edges = count(ENTRY);
    stats.max_weight_ds = csr.edges.iter().map(Edge::weight).max().unwrap_or(0);
    Graph {
        csr,
        coords,
        small,
        small_segments,
        base_nodes: n as u32,
        copy_of,
        ways: way_ids,
        way_info,
        labels: std::mem::take(&mut input.labels.list),
        segments,
        geo,
        geo_end,
        junctions,
        stats,
        forbidden,
    }
}

pub fn print_stats(s: &Stats) {
    let r = &s.read;
    eprintln!(
        "  graph: {} road and ferry ways read, {} kept ({} ferries, {} left out for meeting \
         no road); dropped: access {}, closed {}, size {}, speed {}; {} node refs missing",
        r.ways_read,
        s.ways,
        r.ferries.saturating_sub(s.ferries_unconnected),
        s.ferries_unconnected,
        r.dropped_access,
        r.dropped_closed,
        r.dropped_size,
        r.dropped_speed,
        r.missing_node_refs
    );
    eprintln!(
        "  graph: nodes: {} signals, {} passable barriers, {} toll booths, {} blocking \
         barriers ({} ends added)",
        r.signals, r.passable_barriers, r.toll_booths, r.blocking_barriers, s.barrier_nodes
    );
    let x = &s.restrictions;
    eprintln!(
        "  graph: restrictions: {} relations, {} for cars, {} applied ({} via ways), {} \
         missing members, {} broken; {} forbidden paths, {} nodes added",
        r.restriction_relations,
        x.for_cars,
        x.applied,
        x.via_ways,
        x.missing_members,
        x.broken,
        x.forbidden_paths,
        x.nodes_added
    );
    if s.uturn_penalty_s > 0 {
        eprintln!(
            "  graph: U-turns: {} s penalty at {} junctions, {} approach copies, {} edges \
             with the penalty",
            s.uturn_penalty_s, x.uturn_junctions, x.uturn_copies, x.uturn_edges
        );
    }
    let c = &s.components;
    eprintln!(
        "  graph: {} nodes ({} before restrictions), {} edges ({} toll, {} ferry, {} \
         restricted, {} entering restricted), longest {:.0} s; {} loops left out",
        s.nodes,
        s.base_nodes,
        s.edges,
        s.toll_edges,
        s.ferry_edges,
        s.restricted_edges,
        s.entry_edges,
        f64::from(s.max_weight_ds) / 10.0,
        s.loops
    );
    eprintln!(
        "  graph: {} segments, {} points stored ({:.1} MiB), {} labels, {} exit numbers",
        s.segments,
        s.segment_points,
        mib(s.geo_bytes),
        s.labels,
        s.junctions
    );
    eprintln!(
        "  graph: {} components, largest {} nodes; {} nodes in {} small ones; sizes 1 / \
         2–9 / 10–99 / 100–999 / 1000+: {:?}",
        c.count, c.largest, c.small_nodes, c.small, c.by_size
    );
    eprintln!(
        "  graph: read {:.1} s, edges {:.1} s, restrictions {:.1} s, components {:.1} s, \
         peak RSS {:.0} MiB",
        s.read_s, s.build_s, s.restrict_s, s.components_s, s.peak_rss_mib
    );
}

#[derive(Args)]
pub struct GraphArgs {
    /// OSM extract (.osm.pbf).
    input: PathBuf,

    /// Write the counts as JSON.
    #[arg(long)]
    json: Option<PathBuf>,

    /// Save the graph (postcard), for rerunning the next stage alone.
    #[arg(long)]
    save: Option<PathBuf>,

    /// Write the IDs of the ways in the graph, one per line, to compare with OSRM's.
    #[arg(long)]
    way_ids: Option<PathBuf>,

    /// Only list the turn restrictions whose via node is within 50 m of `lat,lon`, with
    /// their relation and way IDs (to look into a route that differs from OSRM's).
    #[arg(long)]
    restrictions_near: Option<String>,

    /// Seconds a U-turn at a junction of three or more roads adds to the weight (not to
    /// the time shown); 0 for none. For measuring only: `build` has no penalty (phase 4 step 4.4).
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..=MAX_UTURN_S as i64))]
    uturn_penalty: u32,
}

#[derive(Serialize)]
struct Report<'a> {
    kind: &'static str,
    input: String,
    wall_s: f64,
    stats: &'a Stats,
}

/// `omp-builder graph`: the car routing graph of a PBF, without the rest of `build`.
pub fn run(args: GraphArgs) -> Result<()> {
    let start = Instant::now();
    let pbf = Pbf::open(&args.input)?;
    if let Some(p) = &args.restrictions_near {
        let p = crate::find::parse_point(p)?;
        let input = read(&pbf)?;
        let at: HashMap<i64, P> = input
            .refs
            .iter()
            .copied()
            .zip(input.coords.iter().copied())
            .collect();
        let near = |id: &i64| at.get(id).is_some_and(|&q| geo::dist_m(p, q) <= 50.0);
        for r in &input.restrictions {
            let hit = match &r.via {
                Via::Node(n) => near(n),
                Via::Ways(ws) => input
                    .ways
                    .binary_search_by_key(&ws[0], |w| w.id)
                    .is_ok_and(|i| input.refs[input.ways[i].refs.clone()].iter().any(near)),
            };
            if hit {
                println!(
                    "relation {}: {:?} from {:?} via {:?} to {:?}",
                    r.id, r.kind, r.from, r.via, r.to
                );
            }
        }
        return Ok(());
    }
    let g = make(&pbf, args.uturn_penalty)?;
    print_stats(&g.stats);
    if let Some(path) = &args.way_ids {
        let mut w = std::io::BufWriter::new(std::fs::File::create(path)?);
        for id in &g.ways {
            writeln!(w, "{id}")?;
        }
        w.flush()?;
    }
    if let Some(path) = &args.save {
        let t = Instant::now();
        let mut w = std::io::BufWriter::new(std::fs::File::create(path)?);
        postcard::to_io(&g, &mut w)?;
        w.flush()?;
        eprintln!(
            "  saved {} ({:.1} MiB) in {:.1} s",
            path.display(),
            mib(std::fs::metadata(path)?.len()),
            t.elapsed().as_secs_f64()
        );
    }
    let report = Report {
        kind: "graph",
        input: args.input.display().to_string(),
        wall_s: start.elapsed().as_secs_f64(),
        stats: &g.stats,
    };
    if let Some(path) = &args.json {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, serde_json::to_string_pretty(&report)?)?;
    }
    eprintln!(
        "graph: {:.1} s, peak RSS {:.0} MiB",
        start.elapsed().as_secs_f64(),
        peak_rss_mib()
    );
    Ok(())
}

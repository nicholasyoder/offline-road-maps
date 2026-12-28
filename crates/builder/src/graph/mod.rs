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
//! **Memory.** The ways of North America, with the IDs and locations of their nodes, stay on
//! disk and are read a chunk at a time, twice: to find the graph's nodes, and to cut the ways
//! into edges ([`Part`]). The edges go to disk too until they can be put in order
//! (`docs/dev/builder-memory-plan.md`, M7).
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

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Result, ensure};
use clap::Args;
use omp_core::geo;
use omp_core::profile::{self, FERRY, TOLL};
use omp_core::route::{FERRY_CLASS, Label};
use omp_core::street::{CLASSES, class_of};
use omp_core::varint::{put, zigzag};
use serde::{Deserialize, Serialize};

use crate::geom::{self, P};
use crate::pbf::Pbf;
use crate::pbf::locate::{Located, Node};
use crate::pbf::nodes::{NodeSet, RankedLocations};
use crate::spill::{self, Spill, SpillPath};
use crate::tally;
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

/// Node and way IDs are looked up for every node of every way, so with a fast hash.
pub type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::FixedState>;
/// What the profile does with nodes, by their IDs.
pub type Nodes = HashMap<i64, profile::Node>;

/// How a car may use one direction of a way: km/h (0 = not at all) and edge flags.
#[derive(Clone, Copy, Default, Debug, PartialEq, Serialize, Deserialize)]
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
        false => class_of(get("highway")).unwrap_or(CLASSES.len() as u8 - 1),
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
            index: HashMap::from_iter([(Label::default(), 0)]),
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
#[derive(Clone, Serialize, Deserialize)]
pub struct WayIn {
    pub id: i64,
    /// Along the way's nodes, and against them.
    pub dirs: [Dir; 2],
    /// A ferry's crossing time from its `duration`.
    pub duration_s: Option<f32>,
    pub ferry: bool,
    /// [`WayInfo`]'s; the label is in [`Input::way_labels`].
    pub class: u8,
    pub roundabout: bool,
    /// How many nodes it has.
    pub refs: usize,
}

impl WayIn {
    pub fn new(id: i64, way: &profile::Way, class: u8, roundabout: bool, refs: usize) -> Self {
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
            class,
            roundabout,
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
    /// In order of their IDs if the file is; with nodes that may not be in the file.
    pub ways: Located<WayIn>,
    /// The nodes on those ways that the profile does something with.
    pub nodes: Nodes,
    pub restrictions: Vec<RestrictionIn>,
    pub labels: Labels,
    /// The labels of the ways that have one, by way ID.
    pub way_labels: HashMap<i64, u32>,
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

    /// The node an edge leaves.
    pub fn source(&self, edge: u32) -> u32 {
        self.first.partition_point(|&f| f <= edge) as u32 - 1
    }

    /// From edges in any order, with their source nodes.
    #[cfg(test)]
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

impl Stats {
    /// What became of the roads and the turn restrictions.
    pub fn report(&self) -> tally::Report {
        let mut ways = self.read.ways.clone();
        // These are found out only once the ways have their nodes.
        for (reason, n) in [
            (
                "fewer than two of its nodes in the file",
                self.read.dropped_short,
            ),
            ("a ferry that meets no road", self.ferries_unconnected),
        ] {
            ways.kept -= n;
            ways.lose_n(reason, n);
        }
        let mut report = tally::Report::default();
        report.add("roads for cars/ways", &ways);
        report.add(
            "roads for cars/restrictions as read",
            &self.read.restrictions,
        );
        report.add(
            "roads for cars/restrictions applied",
            &self.restrictions.tally,
        );
        report
    }
}

/// The largest U-turn penalty, in seconds ([`Edge::uturn_ds`] holds tenths in 16 bits).
pub const MAX_UTURN_S: u32 = 3600;

/// Reads the PBF and builds its graph, with a U-turn penalty of `uturn_s` seconds (0: none).
/// `path` gives the paths of spill files.
pub fn make(pbf: &Pbf, uturn_s: u32, path: SpillPath) -> Result<Graph> {
    let t = Instant::now();
    let input = read(pbf, path)?;
    let read_s = t.elapsed().as_secs_f64();
    eprintln!(
        "  graph read: {} nodes with tags that matter, {read_s:.1} s, peak RSS {:.0} MiB",
        input.nodes.len(),
        peak_rss_mib()
    );
    let mut g = build(input, uturn_s, path)?;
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

/// A way's nodes and their locations.
type WayNodes = (Vec<i64>, Vec<P>);

/// Each way of a chunk read back from disk, with its nodes that are in the file and their
/// locations; `None` if they are fewer than two.
fn with_nodes(
    ways: Vec<WayIn>,
    nodes: Vec<Node>,
) -> impl Iterator<Item = (WayIn, Option<WayNodes>)> {
    let mut nodes = nodes.into_iter();
    ways.into_iter().map(move |w| {
        let found = nodes.by_ref().take(w.refs);
        let (refs, pts): WayNodes = found.filter_map(|(id, p)| Some((id, p?))).unzip();
        let usable = refs.len() >= 2;
        (w, usable.then_some((refs, pts)))
    })
}

/// The graph's nodes, before restrictions: nodes on two ways (or twice on one), way ends and
/// blocking barriers. Also returns the ferries left out, by their IDs.
fn find_nodes(input: &Input, stats: &mut Stats) -> Result<(NodeSet, HashSet<i64>)> {
    #[derive(Default)]
    struct Seen {
        roads: u64,
        short: u64,
        missing: u64,
        ferries: Vec<(i64, Vec<i64>)>,
        /// The nodes of the ways that have one twice.
        repeating: Vec<Vec<i64>>,
    }
    fn repeats(refs: &[i64], sorted: &mut Vec<i64>) -> bool {
        sorted.clear();
        sorted.extend_from_slice(refs);
        sorted.sort_unstable();
        sorted.windows(2).any(|w| w[0] == w[1])
    }
    let (seen, at) = (NodeSet::new(), NodeSet::new());
    let mark = |r: &[i64]| -> Result<()> {
        for &id in r {
            if seen.insert(id)? {
                at.insert(id)?;
            }
        }
        at.insert(r[0])?;
        at.insert(r[r.len() - 1])?;
        Ok(())
    };
    // Only the roads: which nodes ferries may end at depends on them.
    let all = Mutex::new(Seen::default());
    input.ways.for_each_node(|ways, nodes| {
        let mut out = Seen {
            missing: nodes.iter().filter(|n| n.1.is_none()).count() as u64,
            ..Seen::default()
        };
        let mut sorted = Vec::new();
        for (w, found) in with_nodes(ways, nodes) {
            let Some((refs, _)) = found else {
                out.short += 1;
                continue;
            };
            if w.ferry {
                out.ferries.push((w.id, refs));
                continue;
            }
            out.roads += 1;
            mark(&refs)?;
            if repeats(&refs, &mut sorted) {
                out.repeating.push(refs);
            }
        }
        let mut all = all.lock().unwrap();
        all.roads += out.roads;
        all.short += out.short;
        all.missing += out.missing;
        all.ferries.extend(out.ferries);
        all.repeating.extend(out.repeating);
        Ok(())
    })?;
    let mut all = all.into_inner().unwrap();
    stats.read.dropped_short = all.short;
    stats.read.missing_node_refs = all.missing;

    // Ferries must meet a road at both ends, or another ferry that does: a crossing is
    // often mapped as several ways that meet at sea (step 3.5 found all of BC Ferries'
    // Swartz Bay routes left out by a test of each way alone). Ferries with an end that
    // meets neither are dropped until none is left.
    let last = |r: &[i64]| r[r.len() - 1];
    let ends: HashSet<i64> = all
        .ferries
        .iter()
        .flat_map(|(_, r)| [r[0], last(r)])
        .collect();
    let met: HashSet<i64> = ends
        .iter()
        .copied()
        .filter(|&id| seen.contains(id))
        .collect();
    let mut kept: Vec<&(i64, Vec<i64>)> = all.ferries.iter().collect();
    loop {
        // How many kept ferries pass through each end node.
        let mut on: HashMap<i64, u32> = HashMap::default();
        for (_, r) in &kept {
            for &id in r {
                if ends.contains(&id) {
                    *on.entry(id).or_default() += 1;
                }
            }
        }
        let ok = |id: i64| met.contains(&id) || on.get(&id).is_some_and(|&n| n > 1);
        let before = kept.len();
        kept.retain(|(_, r)| ok(r[0]) && ok(last(r)));
        if kept.len() == before {
            break;
        }
    }
    stats.ways = all.roads + kept.len() as u64;
    stats.ferries_unconnected = (all.ferries.len() - kept.len()) as u64;
    let mut left_out: HashSet<i64> = all.ferries.iter().map(|f| f.0).collect();
    for (id, r) in kept {
        left_out.remove(id);
        mark(r)?;
        if repeats(r, &mut Vec::new()) {
            all.repeating.push(r.clone());
        }
    }

    for (&id, n) in &input.nodes {
        if n.block && seen.contains(id) {
            at.insert(id)?;
        }
    }
    // A stretch that leaves a node and comes back to it with no graph node between (a loop
    // drive) gets its middle node too, so it is not left out as a loop. That node is on no
    // other way, so the order of the ways does not matter.
    for r in &all.repeating {
        let mut i = 0;
        for k in 1..r.len() {
            if at.contains(r[k]) {
                if r[k] == r[i] && k > i + 1 {
                    at.insert(r[(i + k) / 2])?;
                }
                i = k;
            }
        }
    }
    Ok((at, left_out))
}

/// In a [`Part`]'s node numbers: a visit to a blocking barrier, by its index in
/// [`Part::barriers`].
const BARRIER: u32 = 1 << 31;

/// A chunk of ways cut into segments and edges. The numbers of its ways and segments start
/// at 0, and those of the barriers' ends are not known yet.
#[derive(Default)]
struct Part {
    ways: Vec<i64>,
    info: Vec<WayInfo>,
    segments: Vec<Segment>,
    segment_points: u64,
    geo: Vec<u8>,
    geo_end: Vec<u64>,
    loops: u64,
    /// With their source nodes.
    edges: Vec<(u32, Edge)>,
    /// The blocking barriers in the order the ways come to them, by rank: each road leading
    /// to one ends at its own copy.
    barriers: Vec<u32>,
    /// The graph nodes along each way that a restriction names.
    seqs: Vec<(i64, Vec<u32>)>,
}

/// What [`Cutter::cut`] needs of all ways.
struct Cutter<'a> {
    input: &'a Input,
    /// The graph's nodes, and their locations once a way has been cut at them.
    nodes: &'a RankedLocations,
    left_out: &'a HashSet<i64>,
    /// The ways in restrictions.
    members: &'a HashSet<i64>,
}

impl Cutter<'_> {
    /// The graph node at `id`, if it is one.
    fn node_at(&self, id: i64, tags: Option<&profile::Node>, part: &mut Part) -> Option<u32> {
        let rank = self.nodes.rank(id)? as u32;
        Some(match tags.is_some_and(|n| n.block) {
            true => {
                part.barriers.push(rank);
                BARRIER | (part.barriers.len() as u32 - 1)
            }
            false => rank,
        })
    }

    fn cut(&self, w: &WayIn, r: &[i64], pts: &[P], part: &mut Part) {
        let way = part.ways.len() as u32;
        part.ways.push(w.id);
        part.info.push(WayInfo {
            class: w.class,
            roundabout: w.roundabout,
            label: self.input.way_labels.get(&w.id).copied().unwrap_or(0),
        });
        let total: f64 = pts.windows(2).map(|p| geo::dist_m(p[0], p[1])).sum();
        let tags: Vec<Option<&profile::Node>> =
            r.iter().map(|id| self.input.nodes.get(id)).collect();
        let mut seq = Vec::new();
        self.nodes.set(r[0], pts[0]);
        let mut a = self.node_at(r[0], tags[0], part).expect("graph node");
        let (mut i, mut len) = (0, 0.0);
        for k in 1..r.len() {
            len += geo::dist_m(pts[k - 1], pts[k]);
            let Some(b) = self.node_at(r[k], tags[k], part) else {
                continue;
            };
            self.nodes.set(r[k], pts[k]);
            seq.push(a);
            if a == b {
                part.loops += 1;
            } else {
                // The segment runs the way's direction unless only the way back is open.
                let reversed = w.dirs[0].kmh <= 0.0;
                let sid = part.segments.len() as u32;
                part.segments.push(Segment {
                    way,
                    vertex: ((i + k) / 2) as u32,
                    metres: len as f32,
                });
                let mut line = simplified(&pts[i..=k]);
                if reversed {
                    line.reverse();
                }
                part.segment_points += line.len() as u64;
                encode_points(&line, &mut part.geo);
                part.geo_end.push(part.geo.len() as u64);
                // Forward enters nodes i+1..=k; backward enters k-1..=i.
                for (fwd, from, to, nodes) in [(true, a, b, i + 1..k + 1), (false, b, a, i..k)] {
                    let d = w.dirs[usize::from(!fwd)];
                    if d.kmh <= 0.0 {
                        continue;
                    }
                    let (mut delay, mut flags) = (0, d.flags);
                    for n in tags[nodes].iter().flatten() {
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
                    part.edges.push((from, e));
                }
            }
            (i, len) = (k, 0.0);
            a = match k + 1 < r.len() {
                true => self.node_at(r[k], tags[k], part).expect("graph node"),
                false => b,
            };
        }
        seq.push(a);
        if self.members.contains(&w.id) {
            part.seqs.push((w.id, seq));
        }
    }
}

/// The edges of `spill` by source node, given how many each node has (at the next index).
/// Those entering restricted roads from an open one get [`ENTRY`]: they cost the penalty.
fn sort_edges(mut first: Vec<u32>, open: &[bool], spill: Spill<(u32, Edge)>) -> Result<Csr> {
    for i in 1..first.len() {
        first[i] += first[i - 1];
    }
    let mut next = first.clone();
    let blank = Edge {
        to: 0,
        time_ds: 0,
        seg: 0,
        flags: 0,
        uturn_ds: 0,
    };
    let mut edges = vec![blank; spill.len()];
    for batch in spill.batches() {
        for (from, mut e) in batch? {
            if e.flags & RESTRICTED != 0 && open[from as usize] {
                e.flags |= ENTRY;
            }
            let slot = &mut next[from as usize];
            edges[*slot as usize] = e;
            *slot += 1;
        }
    }
    Ok(Csr { first, edges })
}

/// Edges in memory before they go to disk, and per chunk of their file.
const EDGE_BATCH: usize = 1 << 22;
const EDGE_CHUNK: usize = 1 << 16;

/// Bytes of the segments' points per chunk of their file.
const GEO_CHUNK: usize = 1 << 20;

/// The graph of `input`, with a U-turn penalty of `uturn_s` seconds at junctions (0: none).
/// `path` gives the paths of spill files.
pub fn build(mut input: Input, uturn_s: u32, path: SpillPath) -> Result<Graph> {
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
    let (at, left_out) = find_nodes(&input, &mut stats)?;
    crate::release_memory();
    let nodes = RankedLocations::new(at);
    ensure!(
        nodes.len() < BARRIER as usize,
        "too many nodes for the graph"
    );

    // Edges, way by way.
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
    let cutter = Cutter {
        input: &input,
        nodes: &nodes,
        left_out: &left_out,
        members: &members,
    };
    let mut seqs: HashMap<i64, Vec<u32>> = HashMap::default();
    // A blocking barrier's first edge uses its node; later ones get a copy, numbered after
    // all the nodes. The barriers used, and the ranks of the copies.
    let mut used: HashSet<u32> = HashSet::new();
    let mut extra: Vec<u32> = Vec::new();
    // Per node, its edges (for now at the next index), and whether a road open to all
    // touches it.
    let mut first = vec![0u32; nodes.len() + 1];
    let mut open = vec![false; nodes.len()];
    let mut spill: Spill<(u32, Edge)> = Spill::create(&path("edges"), EDGE_CHUNK)?;
    let mut list: Vec<(u32, Edge)> = Vec::new();
    let (mut way_ids, mut way_info) = (Vec::new(), Vec::new());
    let (mut segments, mut geo, mut geo_end) = (Vec::new(), Vec::new(), Vec::new());
    input.ways.in_order(
        |ways, nodes| {
            let mut part = Part::default();
            for (w, found) in with_nodes(ways, nodes) {
                if let Some((refs, pts)) = found
                    && !(w.ferry && cutter.left_out.contains(&w.id))
                {
                    cutter.cut(&w, &refs, &pts, &mut part);
                }
            }
            Ok(part)
        },
        |part| {
            let ends: Vec<u32> = part
                .barriers
                .into_iter()
                .map(|rank| match used.insert(rank) {
                    true => rank,
                    false => {
                        extra.push(rank);
                        first.push(0);
                        open.push(false);
                        open.len() as u32 - 1
                    }
                })
                .collect();
            let node = |v: u32| match v & BARRIER {
                0 => v,
                _ => ends[(v ^ BARRIER) as usize],
            };
            let (way0, seg0, geo0) = (
                way_ids.len() as u32,
                segments.len() as u32,
                geo.len() as u64,
            );
            way_ids.extend(part.ways);
            way_info.extend(part.info);
            segments.extend(part.segments.into_iter().map(|s| Segment {
                way: s.way + way0,
                ..s
            }));
            geo.extend(part.geo);
            geo_end.extend(part.geo_end.into_iter().map(|e| e + geo0));
            stats.segment_points += part.segment_points;
            stats.loops += part.loops;
            for (from, e) in part.edges {
                let (from, to) = (node(from), node(e.to));
                first[from as usize + 1] += 1;
                if e.flags & RESTRICTED == 0 {
                    open[from as usize] = true;
                    open[to as usize] = true;
                }
                let seg = e.seg + (seg0 << 1);
                list.push((from, Edge { to, seg, ..e }));
            }
            for (id, seq) in part.seqs {
                seqs.insert(id, seq.into_iter().map(node).collect());
            }
            if list.len() >= EDGE_BATCH {
                spill.push(&list)?;
                list.clear();
            }
            Ok(())
        },
    )?;
    spill.push(&list)?;
    drop((list, used, left_out, members));
    let n = open.len();
    stats.base_nodes = n as u64;
    stats.barrier_nodes = extra.len() as u64;
    stats.base_edges = spill.len() as u64;
    stats.segments = segments.len() as u64;
    stats.geo_bytes = geo.len() as u64;
    // The nodes that exit numbers and restrictions name; then the IDs are done with.
    let rank = |id: i64| nodes.rank(id).map(|r| r as u32);
    let mut junctions: Vec<(u32, String)> = std::mem::take(&mut input.junctions)
        .into_iter()
        .filter_map(|(id, r)| Some((rank(id)?, r)))
        .collect();
    junctions.sort_unstable();
    junctions.dedup_by_key(|j| j.0);
    stats.junctions = junctions.len() as u64;
    let vias: HashMap<i64, u32> = input
        .restrictions
        .iter()
        .filter_map(|r| match r.via {
            Via::Node(id) => Some((id, rank(id)?)),
            Via::Ways(_) => None,
        })
        .collect();
    let mut coords = nodes.into_locations();
    for rank in extra {
        coords.push(coords[rank as usize]);
    }
    let Input {
        restrictions,
        mut labels,
        ..
    } = input;
    stats.labels = labels.list.len() as u64 - 1;
    let labels = std::mem::take(&mut labels.list);
    // The restrictions hold two copies of the edges, so the segments wait on disk.
    let segments = Spill::write(&path("graph-segments"), segments)?;
    let geo_end = Spill::write(&path("geo-ends"), geo_end)?;
    let mut parked_geo = Spill::create(&path("geo"), GEO_CHUNK)?;
    parked_geo.push(&geo)?;
    drop(geo);
    crate::release_memory();

    let base = sort_edges(first, &open, spill)?;
    drop(open);
    stats.build_s = start.elapsed().as_secs_f64();

    let t = Instant::now();
    let via_rank = |id: i64| vias.get(&id).copied();
    let (csr, copy_of, forbidden) = restrict::apply(
        base,
        &seqs,
        via_rank,
        &restrictions,
        (uturn_s * 10) as u16,
        &mut stats.restrictions,
    );
    drop((seqs, vias, restrictions));
    for &c in &copy_of {
        coords.push(coords[c as usize]);
    }
    crate::release_memory();
    let (segments, geo_end) = (segments.read()?, geo_end.read()?);
    let geo = parked_geo.read()?;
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
    Ok(Graph {
        csr,
        coords,
        small,
        small_segments,
        base_nodes: n as u32,
        copy_of,
        ways: way_ids,
        way_info,
        labels,
        segments,
        geo,
        geo_end,
        junctions,
        stats,
        forbidden,
    })
}

pub fn print_stats(s: &Stats) {
    let r = &s.read;
    eprintln!(
        "  graph: {} road and ferry ways read, {} kept ({} ferries, {} left out for meeting \
         no road); dropped: access {}, closed {}, size {}, winter {}, speed {}; {} node refs missing",
        r.ways_read,
        s.ways,
        r.ferries.saturating_sub(s.ferries_unconnected),
        s.ferries_unconnected,
        r.dropped_access,
        r.dropped_closed,
        r.dropped_size,
        r.dropped_winter,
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
         missing members, {} broken, {} without an exit; {} forbidden paths, {} nodes added",
        r.restriction_relations,
        x.for_cars,
        x.applied,
        x.via_ways,
        x.missing_members,
        x.broken,
        x.no_exit,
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
pub fn run(args: GraphArgs, work_dir: &Path) -> Result<()> {
    let start = Instant::now();
    let pbf = Pbf::open(&args.input)?;
    let path = spill::paths(work_dir, "graph")?;
    if let Some(p) = &args.restrictions_near {
        let p = crate::find::parse_point(p)?;
        let input = read(&pbf, &path)?;
        // The nodes near the point, and the ways with one.
        let near = Mutex::new((HashSet::new(), HashSet::new()));
        input.ways.for_each_node(|ways, nodes| {
            for (w, found) in with_nodes(ways, nodes) {
                let Some((refs, pts)) = found else { continue };
                for (id, _) in refs
                    .into_iter()
                    .zip(pts)
                    .filter(|&(_, q)| geo::dist_m(p, q) <= 50.0)
                {
                    let mut near = near.lock().unwrap();
                    near.0.insert(id);
                    near.1.insert(w.id);
                }
            }
            Ok(())
        })?;
        let (near_nodes, near_ways) = near.into_inner().unwrap();
        for r in &input.restrictions {
            let hit = match &r.via {
                Via::Node(n) => near_nodes.contains(n),
                Via::Ways(ws) => near_ways.contains(&ws[0]),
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
    let g = make(&pbf, args.uturn_penalty, &path)?;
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

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use omp_core::profile::{self, FERRY, Restriction, TOLL};

use super::*;
use crate::pbf::locate;

/// Node `10 x + y` is at grid point `(x, y)`, 100 m apart.
pub(crate) fn pos(id: i64) -> P {
    let (x, y) = ((id / 10) as f64, (id % 10) as f64);
    let lat = 40.0 + y * 100.0 / 111_320.0;
    let lon = -80.0 + x * 100.0 / (111_320.0 * 40f64.to_radians().cos());
    geom::project(lat, lon)
}

pub(crate) const STREET: &[(&str, &str)] = &[("highway", "residential")];

/// A hand-built [`Input`].
#[derive(Default)]
pub(crate) struct In {
    /// With their nodes.
    pub(crate) ways: Vec<(WayIn, Vec<i64>)>,
    nodes: Nodes,
    restrictions: Vec<RestrictionIn>,
    labels: Labels,
    way_labels: HashMap<i64, u32>,
    pub(crate) junctions: Vec<(i64, String)>,
    /// The U-turn penalty to build with, in seconds.
    pub(crate) uturn_s: u32,
}

impl In {
    pub(crate) fn way(&mut self, id: i64, tags: &[(&str, &str)], nodes: &[i64]) -> &mut Self {
        let w = profile::way(tags).unwrap();
        let (class, roundabout, label) = way_tags(tags);
        if !label.is_empty() {
            self.way_labels.insert(id, self.labels.intern(label));
        }
        let w = WayIn::new(id, &w, class, roundabout, nodes.len());
        self.ways.push((w, nodes.to_vec()));
        self
    }

    pub(crate) fn node(&mut self, id: i64, tags: &[(&str, &str)]) -> &mut Self {
        self.nodes.insert(id, profile::node(tags).unwrap());
        self
    }

    pub(crate) fn restriction(
        &mut self,
        kind: Restriction,
        from: i64,
        via: Via,
        to: i64,
    ) -> &mut Self {
        self.restrictions.push(RestrictionIn {
            id: self.restrictions.len() as i64,
            kind,
            from: vec![from],
            via,
            to: vec![to],
        });
        self
    }

    pub(crate) fn build(&self) -> Graph {
        self.build_in_chunks(3)
    }

    /// With `n` ways per chunk on disk.
    fn build_in_chunks(&self, n: usize) -> Graph {
        let mut list = self.ways.clone();
        list.sort_by_key(|w| w.0.id);
        let dir = tempfile::tempdir().unwrap();
        let path = |what: &str| dir.path().join(what);
        let ways = locate::Ways::create(&path).unwrap();
        for chunk in list.chunks(n) {
            let (ws, refs): (Vec<WayIn>, Vec<Vec<i64>>) = chunk.iter().cloned().unzip();
            ways.add(ws[0].id, &ws, &refs.concat()).unwrap();
        }
        let input = Input {
            ways: ways.locate_with(pos).unwrap(),
            nodes: self.nodes.clone(),
            restrictions: self.restrictions.clone(),
            labels: Labels {
                list: self.labels.list.clone(),
                ..Labels::default()
            },
            way_labels: self.way_labels.clone(),
            junctions: self.junctions.clone(),
            read: ReadStats::default(),
        };
        build(input, self.uturn_s, &path).unwrap()
    }
}

/// The graph node at OSM node `osm` (its first, for a barrier).
fn id(g: &Graph, osm: i64) -> u32 {
    (0..g.base_nodes)
        .find(|&i| g.coords[i as usize] == pos(osm))
        .unwrap_or_else(|| panic!("no node {osm}"))
}

fn orig(g: &Graph, v: u32) -> u32 {
    match v < g.base_nodes {
        true => v,
        false => g.copy_of[(v - g.base_nodes) as usize],
    }
}

fn edge(g: &Graph, a: i64, b: i64) -> Edge {
    let (a, b) = (id(g, a), id(g, b));
    *g.csr
        .out(a)
        .iter()
        .find(|e| orig(g, e.to) == b)
        .expect("edge")
}

fn has_edge(g: &Graph, a: i64, b: i64) -> bool {
    let (a, b) = (id(g, a), id(g, b));
    g.csr.out(a).iter().any(|e| orig(g, e.to) == b)
}

/// Shortest weights from `src` to every node, by plain Dijkstra.
fn dijkstra(g: &Csr, src: u32) -> Vec<u32> {
    let mut dist = vec![u32::MAX; g.nodes()];
    let mut heap = BinaryHeap::from([Reverse((0, src))]);
    dist[src as usize] = 0;
    while let Some(Reverse((d, v))) = heap.pop() {
        if d > dist[v as usize] {
            continue;
        }
        for e in g.out(v) {
            let nd = d + e.weight();
            if nd < dist[e.to as usize] {
                dist[e.to as usize] = nd;
                heap.push(Reverse((nd, e.to)));
            }
        }
    }
    dist
}

/// Shortest weights to every base node, reaching any of its copies.
fn distances(g: &Graph, src: u32) -> Vec<u32> {
    let d = dijkstra(&g.csr, src);
    let mut out = vec![u32::MAX; g.base_nodes as usize];
    for (v, &d) in d.iter().enumerate() {
        let o = orig(g, v as u32) as usize;
        out[o] = out[o].min(d);
    }
    out
}

/// Shortest weights on `base` (a graph without restrictions) from `src`, never walking a
/// path in `forbidden`: Dijkstra over the last few nodes walked.
fn reference(base: &Csr, forbidden: &[Vec<u32>], src: u32) -> Vec<u32> {
    reference_from(base, forbidden, 0, None, src)
}

/// [`reference`], with `uturn_ds` added for each path `[u, v, u]` where v has three or more
/// roads, and starting as if arrived at `src` from `from`.
fn reference_from(
    base: &Csr,
    forbidden: &[Vec<u32>],
    uturn_ds: u32,
    from: Option<u32>,
    src: u32,
) -> Vec<u32> {
    let mut roads = vec![std::collections::BTreeSet::new(); base.nodes()];
    for v in 0..base.nodes() as u32 {
        for e in base.out(v) {
            roads[v as usize].insert(e.to);
            roads[e.to as usize].insert(v);
        }
    }
    let keep = (forbidden.iter().map(Vec::len).max().unwrap_or(1) - 1).max(2);
    let mut best: HashMap<Vec<u32>, u32> = HashMap::default();
    let mut out = vec![u32::MAX; base.nodes()];
    let start = from.map_or(vec![src], |u| vec![u, src]);
    let mut heap = BinaryHeap::from([Reverse((0, start))]);
    while let Some(Reverse((d, hist))) = heap.pop() {
        if best.get(&hist).is_some_and(|&b| b <= d) {
            continue;
        }
        best.insert(hist.clone(), d);
        let v = *hist.last().unwrap();
        out[v as usize] = out[v as usize].min(d);
        for e in base.out(v) {
            let mut next = hist.clone();
            next.push(e.to);
            if forbidden.iter().any(|f| next.ends_with(f)) {
                continue;
            }
            let back = match next.len() >= 3 && next[next.len() - 3] == e.to {
                true => roads[v as usize].len() >= 3,
                false => false,
            };
            let w = e.weight() + if back { uturn_ds } else { 0 };
            let cut = next.len().saturating_sub(keep);
            heap.push(Reverse((d + w, next[cut..].to_vec())));
        }
    }
    out
}

#[test]
fn edges_between_intersections() {
    let g = In::default()
        .way(1, STREET, &[11, 21, 31])
        .way(2, STREET, &[21, 22])
        .build();
    assert_eq!((g.stats.nodes, g.stats.edges), (4, 6));
    let e = edge(&g, 11, 21);
    // 100 m at 25 km/h is 14.4 s.
    assert!((143..=146).contains(&e.time_ds), "{e:?}");
    let seg = g.segments[(e.seg >> 1) as usize];
    assert!((seg.metres - 100.0).abs() < 1.0);
    assert_eq!(g.ways[seg.way as usize], 1);
    // A way through a node that no other way uses is one edge.
    let g = In::default().way(1, STREET, &[11, 21, 31]).build();
    assert_eq!((g.stats.nodes, g.stats.edges), (2, 2));
    assert!((288..=292).contains(&edge(&g, 11, 31).time_ds));
    // A loop drive is cut at its middle node instead of left out.
    let g = In::default()
        .way(1, STREET, &[11, 21])
        .way(2, STREET, &[21, 31, 32, 22, 21])
        .build();
    assert_eq!((g.stats.nodes, g.stats.edges, g.stats.loops), (3, 6, 0));
    assert!(has_edge(&g, 21, 32) && has_edge(&g, 32, 21));
}

#[test]
fn first_point_is_the_first_of_points() {
    let g = In::default()
        .way(1, STREET, &[11, 21, 31])
        .way(2, STREET, &[21, 22])
        .build();
    assert!(!g.segments.is_empty());
    for s in 0..g.segments.len() as u32 {
        assert_eq!(g.first_point(s), g.points(s)[0]);
    }
}

#[test]
fn oneway_edges() {
    let oneway = &[("highway", "residential"), ("oneway", "yes")];
    let g = In::default().way(1, oneway, &[11, 21]).build();
    assert!(has_edge(&g, 11, 21) && !has_edge(&g, 21, 11));
    let reverse = &[("highway", "residential"), ("oneway", "-1")];
    let g = In::default().way(1, reverse, &[11, 21]).build();
    assert!(!has_edge(&g, 11, 21) && has_edge(&g, 21, 11));
}

#[test]
fn signals_and_barriers_on_edges() {
    let plain = In::default().way(1, STREET, &[11, 15, 21]).build();
    let t = |g: &Graph| (edge(g, 11, 21).time_ds, edge(g, 21, 11).time_ds);
    let (f, b) = t(&plain);

    let g = In::default()
        .way(1, STREET, &[11, 15, 21])
        .node(15, &[("highway", "traffic_signals")])
        .build();
    assert_eq!(t(&g), (f + 20, b + 20));
    let g = In::default()
        .way(1, STREET, &[11, 15, 21])
        .node(
            15,
            &[("highway", "traffic_signals"), ("direction", "forward")],
        )
        .build();
    assert_eq!(t(&g), (f + 20, b));

    // At an intersection, the edges entering it pay; those leaving do not.
    let g = In::default()
        .way(1, STREET, &[11, 21, 31])
        .way(2, STREET, &[21, 22])
        .node(21, &[("highway", "traffic_signals")])
        .build();
    let base = In::default()
        .way(1, STREET, &[11, 21, 31])
        .way(2, STREET, &[21, 22])
        .build();
    for (a, b, extra) in [(11, 21, 20), (21, 11, 0), (22, 21, 20), (21, 31, 0)] {
        assert_eq!(edge(&g, a, b).time_ds, edge(&base, a, b).time_ds + extra);
    }

    let g = In::default()
        .way(1, STREET, &[11, 15, 21])
        .node(15, &[("barrier", "toll_booth")])
        .build();
    for (a, b) in [(11, 21), (21, 11)] {
        let e = edge(&g, a, b);
        assert_eq!(e.flags & TOLL, TOLL);
    }
    assert_eq!(t(&g), (f + 100, b + 100));
}

#[test]
fn blocking_barriers_cut_the_road() {
    let g = In::default()
        .way(1, STREET, &[11, 21, 31])
        .way(2, STREET, &[21, 22])
        .node(21, &[("barrier", "bollard")])
        .build();
    // 11, 31, 22 and three ends at the bollard.
    assert_eq!((g.stats.nodes, g.stats.barrier_nodes), (6, 2));
    let d = distances(&g, id(&g, 11));
    for n in [31, 22] {
        assert_eq!(d[id(&g, n) as usize], u32::MAX);
    }
    // The road up to the bollard stays.
    assert!(d[id(&g, 21) as usize] < u32::MAX);
}

#[test]
fn ferries() {
    let ferry = &[("route", "ferry"), ("duration", "PT20M")];
    let g = In::default()
        .way(1, STREET, &[11, 21])
        .way(2, STREET, &[51, 61])
        .way(3, ferry, &[21, 51])
        .way(4, &[("route", "ferry")], &[61, 71])
        .build();
    assert_eq!(g.stats.ferries_unconnected, 1);
    let e = edge(&g, 21, 51);
    assert_eq!(e.flags, FERRY);
    assert_eq!(e.time_ds, 18_000);

    // A crossing in two ways that meet at sea is kept; a branch off it to nowhere is not.
    let plain = &[("route", "ferry")];
    let g = In::default()
        .way(1, STREET, &[11, 21])
        .way(2, STREET, &[51, 61])
        .way(3, plain, &[21, 31, 41])
        .way(4, plain, &[41, 51])
        .way(5, plain, &[31, 33])
        .build();
    assert_eq!(g.stats.ferries_unconnected, 1);
    assert!(has_edge(&g, 21, 41) && has_edge(&g, 41, 51));
}

#[test]
fn restricted_roads_cost_to_enter() {
    let dest = &[("highway", "residential"), ("access", "destination")];
    let g = In::default()
        .way(1, STREET, &[11, 21, 31])
        .way(2, dest, &[21, 22, 23])
        .way(3, dest, &[22, 32])
        .build();
    let e = edge(&g, 21, 22);
    assert_eq!(e.flags, RESTRICTED | ENTRY);
    assert_eq!(e.weight(), e.time_ds + profile::RESTRICTED_PENALTY_S * 10);
    assert_eq!(edge(&g, 22, 23).flags, RESTRICTED);
    assert_eq!(edge(&g, 22, 21).flags, RESTRICTED);
    assert_eq!(edge(&g, 21, 11).flags, 0);

    // A private road is restricted like a destination one, and so is the road through a
    // private gate: a gated street of plain residential roads.
    let private = &[("highway", "residential"), ("access", "private")];
    let g = In::default()
        .way(1, STREET, &[11, 21, 31])
        .way(2, private, &[21, 22])
        .way(3, STREET, &[31, 32, 33])
        .node(32, &[("barrier", "gate"), ("access", "private")])
        .build();
    assert_eq!(edge(&g, 21, 22).flags, RESTRICTED | ENTRY);
    assert_eq!(edge(&g, 31, 33).flags, RESTRICTED | ENTRY);
    assert_eq!(edge(&g, 33, 31).flags, RESTRICTED);
    assert_eq!(edge(&g, 21, 31).flags, 0);
}

/// A 3 × 3 grid of streets, one way per block, with a one-way street out to 41.
pub(crate) fn grid() -> In {
    let mut i = In::default();
    let mut id = 100;
    for x in 1..=3 {
        for y in 1..=3 {
            let n = 10 * x + y;
            if x < 3 {
                i.way(id, STREET, &[n, n + 10]);
                id += 1;
            }
            if y < 3 {
                i.way(id, STREET, &[n, n + 1]);
                id += 1;
            }
        }
    }
    i.way(
        200,
        &[("highway", "residential"), ("oneway", "yes")],
        &[31, 41],
    );
    i
}

/// The ID of the grid's way between nodes `a` and `b`.
pub(crate) fn way_id(i: &In, a: i64, b: i64) -> i64 {
    i.ways
        .iter()
        .find(|(_, r)| *r == [a, b] || *r == [b, a])
        .unwrap()
        .0
        .id
}

#[test]
fn restrictions_match_a_search_over_paths() {
    use Restriction::*;
    let base_in = grid();
    let base = base_in.build();
    let mut i = grid();
    let w = |a, b| way_id(&base_in, a, b);
    i.restriction(No, w(11, 21), Via::Node(21), w(21, 22))
        .restriction(Only, w(12, 22), Via::Node(22), w(22, 32))
        .restriction(No, w(13, 23), Via::Ways(vec![w(23, 33)]), w(33, 32))
        .restriction(No, w(21, 22), Via::Node(22), w(22, 23))
        // From a one-way street leading away from the via node: never reached.
        .restriction(No, 200, Via::Node(31), w(31, 32))
        // Not in the graph.
        .restriction(No, 999, Via::Node(21), w(21, 22))
        // The from way does not touch the via node.
        .restriction(No, w(11, 21), Via::Node(33), w(33, 32));
    let g = i.build();
    let s = &g.stats.restrictions;
    assert_eq!(
        (
            s.for_cars,
            s.applied,
            s.via_ways,
            s.missing_members,
            s.broken
        ),
        (7, 5, 1, 1, 1)
    );
    // Copies of 21, 22 (twice), 23 and 33; the one-way's copy of 31 is never reached.
    assert_eq!(s.nodes_added, 5);

    let ids = |p: &[i64]| p.iter().map(|&n| id(&base, n)).collect::<Vec<_>>();
    let forbidden: Vec<Vec<u32>> = [
        &[11, 21, 22][..],
        &[12, 22, 21],
        &[12, 22, 23],
        &[12, 22, 12],
        &[13, 23, 33, 32],
        &[21, 22, 23],
        &[41, 31, 32],
    ]
    .iter()
    .map(|p| ids(p))
    .collect();
    // The same node in `g`, found by its location.
    let in_g = |v: u32| {
        (0..g.base_nodes)
            .find(|&x| g.coords[x as usize] == base.coords[v as usize])
            .unwrap()
    };
    for src in 0..base.base_nodes {
        let want = reference(&base.csr, &forbidden, src);
        let got = distances(&g, in_g(src));
        for (v, &w) in want.iter().enumerate() {
            assert_eq!(got[in_g(v as u32) as usize], w, "from {src} to {v}");
        }
    }
    // Coming from 11, 21 is a copy without the turn to 22.
    let copy = edge(&g, 11, 21).to;
    assert!(copy >= g.base_nodes);
    let outs: Vec<u32> = g.csr.out(copy).iter().map(|e| orig(&g, e.to)).collect();
    assert!(outs.contains(&id(&g, 31)) && !outs.contains(&id(&g, 22)));
}

#[test]
fn uturn_penalty_matches_a_search_over_paths() {
    use Restriction::*;
    let base_in = grid();
    let base = base_in.build();
    let w = |a, b| way_id(&base_in, a, b);
    let mut changed = 0;
    for (restricted, uturn_s) in [(false, 1), (true, 1), (true, 60)] {
        let mut i = grid();
        i.uturn_s = uturn_s;
        let mut forbidden: Vec<Vec<i64>> = Vec::new();
        if restricted {
            i.restriction(No, w(11, 21), Via::Node(21), w(21, 22))
                .restriction(Only, w(12, 22), Via::Node(22), w(22, 32))
                .restriction(No, w(13, 23), Via::Ways(vec![w(23, 33)]), w(33, 32))
                // From 32 only straight on to 12, so reaching 21 or 23 needs a U-turn or
                // a detour.
                .restriction(Only, w(32, 22), Via::Node(22), w(22, 12))
                // At a node with two roads: no U-turn penalty there.
                .restriction(No, w(13, 23), Via::Node(13), w(13, 12));
            forbidden = vec![
                vec![11, 21, 22],
                vec![12, 22, 21],
                vec![12, 22, 23],
                vec![12, 22, 12],
                vec![13, 23, 33, 32],
                vec![32, 22, 21],
                vec![32, 22, 23],
                vec![32, 22, 32],
                vec![23, 13, 12],
            ];
        }
        let g = i.build();
        let s = &g.stats.restrictions;
        // 12, 21, 22, 23, 32 and 31 (with the one-way out to 41) have three roads or more;
        // the corners and 41 keep their free U-turn.
        assert_eq!(s.uturn_junctions, 6);
        assert!(s.uturn_edges > 0);
        let ids = |p: &[i64]| p.iter().map(|&n| id(&base, n)).collect::<Vec<_>>();
        let forbidden: Vec<Vec<u32>> = forbidden.iter().map(|p| ids(p)).collect();
        let in_g = |v: u32| {
            (0..g.base_nodes)
                .find(|&x| g.coords[x as usize] == base.coords[v as usize])
                .unwrap()
        };
        let in_base = |x: u32| {
            (0..base.base_nodes)
                .find(|&v| base.coords[v as usize] == g.coords[x as usize])
                .unwrap()
        };
        for src in 0..base.base_nodes {
            // A plain junction node stands for arriving from one road, whose edge back
            // pays the penalty: the reference starts with that road walked.
            let from = g
                .csr
                .out(in_g(src))
                .iter()
                .find(|e| e.uturn_ds > 0)
                .map(|e| in_base(orig(&g, e.to)));
            let want = reference_from(&base.csr, &forbidden, uturn_s * 10, from, src);
            let free = reference_from(&base.csr, &forbidden, 0, from, src);
            let got = distances(&g, in_g(src));
            for (v, &w) in want.iter().enumerate() {
                assert_eq!(
                    got[in_g(v as u32) as usize],
                    w,
                    "from {src} to {v}, restricted {restricted}, {uturn_s} s"
                );
                changed += usize::from(w != free[v]);
            }
        }
        // Each copy of a junction pays for turning back to the one road it was reached by,
        // and for nothing else.
        for c in g.base_nodes..g.csr.nodes() as u32 {
            let backs: Vec<&Edge> = g.csr.out(c).iter().filter(|e| e.uturn_ds > 0).collect();
            assert!(backs.len() <= 1, "copy {c} of {}", orig(&g, c));
            for e in backs {
                assert_eq!(u32::from(e.uturn_ds), uturn_s * 10);
            }
        }
    }
    // The penalty changed some shortest routes: the test reaches U-turns.
    assert!(changed > 0);

    // Two-way junctions keep one approach on the plain node, which then pays for turning
    // back towards it: 22 has four roads, so three copies.
    let mut i = grid();
    i.uturn_s = 60;
    let g = i.build();
    let v = id(&g, 22);
    assert_eq!(g.copy_of.iter().filter(|&&p| p == v).count(), 3);
    assert_eq!(g.csr.out(v).iter().filter(|e| e.uturn_ds > 0).count(), 1);
    // 31 is entered from 21 and 32 (both two-way) and leaves to 41 (one-way): one of the
    // two stays on the plain node.
    assert_eq!(g.copy_of.iter().filter(|&&p| p == id(&g, 31)).count(), 1);
    // Without the penalty, the graph is the one 3.1 builds.
    assert!(base.csr.edges.iter().all(|e| e.uturn_ds == 0));
    assert!(base.copy_of.is_empty());
}

/// Two `only_*` from one approach allow both ways; one onto a way that cannot be driven from
/// the junction bans nothing.
#[test]
fn only_restrictions_leave_a_way_out() {
    let oneway = &[("highway", "residential"), ("oneway", "yes")];
    let build = |only: &[i64]| {
        let mut i = In::default();
        i.way(1, STREET, &[21, 22])
            .way(2, STREET, &[22, 23])
            .way(3, STREET, &[22, 32])
            .way(4, STREET, &[22, 12])
            .way(5, oneway, &[13, 22]);
        for &to in only {
            i.restriction(Restriction::Only, 1, Via::Node(22), to);
        }
        let g = i.build();
        let v = edge(&g, 21, 22).to;
        let mut outs: Vec<u32> = g.csr.out(v).iter().map(|e| orig(&g, e.to)).collect();
        outs.sort_unstable();
        let want = |list: &[i64]| {
            let mut ids: Vec<u32> = list.iter().map(|&n| id(&g, n)).collect();
            ids.sort_unstable();
            assert_eq!(outs, ids, "only {only:?}");
        };
        match only {
            [2] => want(&[23]),
            [2, 3] => want(&[23, 32]),
            _ => want(&[21, 23, 32, 12]),
        }
        g.stats.restrictions.no_exit
    };
    assert_eq!(build(&[2]), 0);
    assert_eq!(build(&[2, 3]), 0);
    assert_eq!(build(&[5]), 1);
}

/// A junction all of whose approaches have a restriction is reached only at its copies; it
/// and the segments its copies leave by are still in the large network.
#[test]
fn a_junction_with_only_restricted_approaches_is_not_small() {
    let oneway = &[("highway", "residential"), ("oneway", "yes")];
    let mut i = In::default();
    // A street of more than SMALL_COMPONENT nodes, back and forth, whose east end 21 leads by
    // the one-way 21 -> 31 -> 41 -> 21 round a loop; at 31 there is a side street to 32.
    let long: Vec<i64> = (0..=i64::from(SMALL_COMPONENT)).map(|k| 1000 + k).collect();
    for (k, w) in long.windows(2).enumerate() {
        i.way(1000 + k as i64, STREET, w);
    }
    i.way(1, STREET, &[1000, 21])
        .way(2, oneway, &[21, 31])
        .way(3, oneway, &[31, 41])
        .way(4, oneway, &[41, 21])
        .way(5, oneway, &[31, 32])
        .way(6, oneway, &[32, 41])
        // The only way into 31 may not go on to 32.
        .restriction(Restriction::No, 2, Via::Node(31), 5);
    let g = i.build();
    let v = id(&g, 31);
    assert!(g.csr.edges.iter().all(|e| e.to != v), "31 is reached plain");
    assert!(!g.small[v as usize]);
    let small = |a, b| g.small_segments[(edge(&g, a, b).seg >> 1) as usize];
    assert!(!small(31, 41));
    // 32 is behind the banned turn: nothing gets to it, nor onto the street to it.
    assert!(g.small[id(&g, 32) as usize]);
    assert!(small(31, 32));
}

#[test]
fn small_components() {
    let e = |to| Edge {
        to,
        time_ds: 1,
        seg: 0,
        flags: 0,
        uturn_ds: 0,
    };
    // 0 ⇄ 1 ⇄ 2, and 3 → 0 with no way back.
    let g = Csr::from_edges(
        4,
        vec![(0, e(1)), (1, e(0)), (1, e(2)), (2, e(1)), (3, e(0))],
    );
    let (small, st) = scc::mark_small(&g, 2);
    assert_eq!(small, [false, false, false, true]);
    assert_eq!(
        (st.count, st.largest, st.small, st.small_nodes),
        (2, 3, 1, 1)
    );
    assert_eq!(st.by_size, [1, 1, 0, 0, 0]);
}

/// How the ways are split on disk does not show: their numbers, the barriers' ends and the
/// loop drives' extra nodes are the same.
#[test]
fn chunks_of_ways_do_not_change_the_graph() {
    let mut i = grid();
    let bollard = &[("barrier", "bollard")];
    i.node(22, bollard).node(33, bollard);
    i.way(400, STREET, &[33, 44, 45, 54, 33])
        .way(401, STREET, &[41, 51, 52, 42, 41])
        .way(402, &[("route", "ferry"), ("name", "Boat")], &[33, 43, 31])
        .way(403, &[("route", "ferry"), ("name", "Lost")], &[33, 66]);
    i.restriction(
        Restriction::No,
        way_id(&i, 11, 21),
        Via::Node(21),
        way_id(&i, 21, 31),
    );
    let saved = |n: usize| {
        let mut g = i.build_in_chunks(n);
        assert_eq!(g.stats.ferries_unconnected, 1);
        assert!(g.stats.barrier_nodes > 3 && g.stats.restrictions.applied == 1);
        (g.stats.build_s, g.stats.restrict_s, g.stats.components_s) = (0.0, 0.0, 0.0);
        postcard::to_stdvec(&g).unwrap()
    };
    let whole = saved(1000);
    for n in 1..6 {
        assert!(saved(n) == whole, "{n} ways per chunk");
    }
}

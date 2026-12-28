//! The graph's three PBF passes: turn restrictions, then the ways the car profile keeps,
//! then the locations and tags of their nodes, joined to the ways on disk ([`Ways`]).

use std::sync::Mutex;

use anyhow::Result;
use omp_core::profile::{self, Dropped};
use omp_core::route::Label;
use osmpbf::{Element, RelMemberType};
use serde::{Deserialize, Serialize};

use super::{HashMap, Input, Labels, Nodes, RestrictionIn, Via, WayIn, way_tags};
use crate::geom;
use crate::pbf::locate::Ways;
use crate::pbf::{Kinds, Pbf};
use crate::spill::SpillPath;
use crate::tally::Tally;

#[derive(Default, Serialize, Deserialize)]
pub struct ReadStats {
    /// Ways with a routable `highway` value, and ferries.
    pub ways_read: u64,
    pub ferries: u64,
    pub dropped_access: u64,
    pub dropped_closed: u64,
    pub dropped_size: u64,
    #[serde(default)]
    pub dropped_winter: u64,
    pub dropped_speed: u64,
    /// Ways left with fewer than two nodes found, and the nodes not found: counted when the
    /// graph is built.
    pub dropped_short: u64,
    pub missing_node_refs: u64,
    pub signals: u64,
    /// Barriers a car passes (gates, toll booths, cattle grids, …).
    pub passable_barriers: u64,
    pub toll_booths: u64,
    pub blocking_barriers: u64,
    /// `type=restriction` relations, for any vehicle.
    pub restriction_relations: u64,
    /// Of those, restrictions for cars without the members they need: no `from` or `to`
    /// way, or no `via`, or both a via node and via ways.
    pub restrictions_unusable: u64,
    /// The ways and the restrictions for cars, as far as reading them tells.
    pub ways: Tally,
    pub restrictions: Tally,
}

/// What the file's order matters for in a block of ways, and its counts; the ways are on disk.
struct WayBlock {
    /// By way ID.
    labels: Vec<(i64, Label)>,
    stats: ReadStats,
}

/// The nodes on the ways that mean something to the graph.
#[derive(Default)]
struct Found {
    nodes: Vec<(i64, profile::Node)>,
    junctions: Vec<(i64, String)>,
}

#[derive(Default)]
struct RelBlock {
    list: Vec<RestrictionIn>,
    relations: u64,
    unusable: u64,
    tally: Tally,
}

/// `path` gives the paths of the spill files the ways wait in.
pub fn read(pbf: &Pbf, path: SpillPath) -> Result<Input> {
    let mut stats = ReadStats::default();

    let mut restrictions = Vec::new();
    for b in pbf.pass(
        "restrictions",
        Kinds::RELATIONS,
        RelBlock::default,
        |block, out| {
            let mut tags = Vec::new();
            for el in block.elements() {
                let Element::Relation(r) = el else { continue };
                tags.clear();
                tags.extend(r.tags());
                if !tags.contains(&("type", "restriction")) {
                    continue;
                }
                out.relations += 1;
                let Some(kind) = profile::restriction(&tags) else {
                    continue;
                };
                let (mut from, mut to, mut via_ways, mut via_node) = (vec![], vec![], vec![], None);
                let mut extra_via = false;
                for m in r.members() {
                    match (m.role()?, m.member_type) {
                        ("from", RelMemberType::Way) => from.push(m.member_id),
                        ("to", RelMemberType::Way) => to.push(m.member_id),
                        ("via", RelMemberType::Way) => via_ways.push(m.member_id),
                        ("via", RelMemberType::Node) => {
                            extra_via |= via_node.is_some();
                            via_node = Some(m.member_id);
                        }
                        _ => {}
                    }
                }
                let via = match (via_node, via_ways.is_empty()) {
                    (Some(n), true) if !extra_via => Via::Node(n),
                    (None, false) => Via::Ways(via_ways),
                    _ => {
                        out.unusable += 1;
                        out.tally.drop("no usable via member", &r.id().to_string());
                        continue;
                    }
                };
                if from.is_empty() || to.is_empty() {
                    out.unusable += 1;
                    out.tally.drop("no from or to way", &r.id().to_string());
                    continue;
                }
                out.tally.keep();
                out.list.push(RestrictionIn {
                    id: r.id(),
                    kind,
                    from,
                    via,
                    to,
                });
            }
            Ok(())
        },
    )? {
        restrictions.extend(b.list);
        stats.restriction_relations += b.relations;
        stats.restrictions_unusable += b.unusable;
        stats.restrictions.merge(&b.tally);
    }
    restrictions.sort_unstable_by_key(|r| r.id);

    let ways = Ways::create(path)?;
    let mut labels = Labels::default();
    let mut way_labels = HashMap::default();
    pbf.pass_in_order(
        "graph ways",
        Kinds::WAYS,
        |block| {
            let (mut kept, mut refs) = (Vec::new(), Vec::new());
            let mut out = WayBlock {
                labels: Vec::new(),
                stats: ReadStats::default(),
            };
            let mut tags = Vec::new();
            for el in block.elements() {
                let Element::Way(w) = el else { continue };
                tags.clear();
                tags.extend(w.tags());
                if !tags.iter().any(|(k, _)| matches!(*k, "highway" | "route")) {
                    continue;
                }
                let s = &mut out.stats;
                match profile::way(&tags) {
                    Ok(way) => {
                        s.ways_read += 1;
                        s.ways.keep();
                        for v in profile::ignored_speeds(&tags) {
                            let sample = format!("{} {v}", w.id());
                            s.ways.change("a speed limit that is ignored", &sample);
                        }
                        if profile::conditional(&tags) {
                            let id = w.id().to_string();
                            s.ways.change("closed at times, taken as open", &id);
                        }
                        s.ferries += u64::from(way.ferry);
                        let (class, roundabout, label) = way_tags(&tags);
                        if !label.is_empty() {
                            out.labels.push((w.id(), label));
                        }
                        let first = refs.len();
                        refs.extend(w.refs());
                        let n = refs.len() - first;
                        kept.push(WayIn::new(w.id(), &way, class, roundabout, n));
                    }
                    Err(Dropped::NotRoad) => {}
                    Err(d) => {
                        s.ways_read += 1;
                        let (count, reason) = match d {
                            Dropped::Access => (&mut s.dropped_access, "not open to cars"),
                            Dropped::Closed => (&mut s.dropped_closed, "closed"),
                            Dropped::Size => (&mut s.dropped_size, "too low or narrow"),
                            Dropped::Winter => (&mut s.dropped_winter, "a winter or ice road"),
                            _ => (&mut s.dropped_speed, "no speed"),
                        };
                        *count += 1;
                        s.ways.drop(reason, &w.id().to_string());
                    }
                }
            }
            ways.add(kept.first().map_or(0, |w| w.id), &kept, &refs)?;
            Ok(out)
        },
        |blocks| {
            for b in blocks {
                stats.ways_read += b.stats.ways_read;
                stats.ferries += b.stats.ferries;
                stats.dropped_access += b.stats.dropped_access;
                stats.dropped_closed += b.stats.dropped_closed;
                stats.dropped_size += b.stats.dropped_size;
                stats.dropped_winter += b.stats.dropped_winter;
                stats.dropped_speed += b.stats.dropped_speed;
                stats.ways.merge(&b.stats.ways);
                for (id, l) in b.labels {
                    way_labels.insert(id, labels.intern(l));
                }
            }
            Ok(())
        },
    )?;

    let found = Mutex::new(Found::default());
    let ways = ways.locate(pbf, |block, node| {
        let mut out = Found::default();
        let mut tags = Vec::new();
        let mut visit = |id: i64, lat: i32, lon: i32, tags: &[(&str, &str)]| {
            if !node(id, geom::project_e7(lat, lon)) {
                return;
            }
            if let Some(n) = profile::node(tags) {
                out.nodes.push((id, n));
            }
            if tags.contains(&("highway", "motorway_junction"))
                && let Some(&(_, r)) = tags.iter().find(|t| t.0 == "ref")
            {
                out.junctions.push((id, r.to_owned()));
            }
        };
        for el in block.elements() {
            tags.clear();
            match el {
                Element::DenseNode(n) => {
                    tags.extend(n.tags());
                    visit(n.id(), n.decimicro_lat(), n.decimicro_lon(), &tags);
                }
                Element::Node(n) => {
                    tags.extend(n.tags());
                    visit(n.id(), n.decimicro_lat(), n.decimicro_lon(), &tags);
                }
                _ => {}
            }
        }
        if !out.nodes.is_empty() || !out.junctions.is_empty() {
            let mut found = found.lock().unwrap();
            found.nodes.extend(out.nodes);
            found.junctions.extend(out.junctions);
        }
        Ok(())
    })?;
    let Found {
        nodes: list,
        junctions,
    } = found.into_inner().unwrap();
    for (_, n) in &list {
        stats.signals += u64::from(n.signal);
        stats.toll_booths += u64::from(n.toll);
        if n.block {
            stats.blocking_barriers += 1;
        } else if n.delay_s > 0 && !n.signal || n.toll {
            stats.passable_barriers += 1;
        }
    }
    let nodes: Nodes = list.into_iter().collect();
    crate::release_memory();
    Ok(Input {
        ways,
        nodes,
        restrictions,
        labels,
        way_labels,
        junctions,
        read: stats,
    })
}

//! OSM address records, interpolation ranges and the named street ways addresses attach
//! to. Two passes: ways (streets, addressed buildings, interpolation lines), then nodes
//! (address points and the locations the ways need).

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use omp_core::normalize::{NumberKind, house_number};
use osmpbf::{Element, PrimitiveBlock};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::pipeline::Interner;
use super::tiger::Range;
use super::{Raw, Src};
use crate::geom::{self, BBox, P};
use crate::pbf::{
    Kinds, Pbf,
    nodes::{NodeSet, RankedLocations},
};
use crate::poly::Poly;

/// A named highway way. Addresses attach to these.
#[derive(Clone)]
pub struct StreetWay {
    pub id: i64,
    /// `name` first, then alternates and each `ref`.
    pub names: Vec<String>,
    /// How many of `names` are names; the rest are refs.
    pub nnames: usize,
    /// Index of its `highway` value in [`HIGHWAYS`].
    pub class: u8,
    pub refs: Vec<i64>,
    pub coords: Vec<P>,
}

/// A list of strings in one piece of text. Millions of small strings that outlive the data
/// around them would keep the allocator's half-empty pages from going back to the system.
#[derive(Default, Serialize, Deserialize)]
pub struct Names {
    text: String,
    /// Where each ends in `text`; it starts where the one before ends.
    end: Vec<u32>,
}

impl Names {
    pub fn new(list: &[String]) -> Self {
        let mut n = Self {
            text: String::with_capacity(list.iter().map(String::len).sum()),
            end: Vec::with_capacity(list.len()),
        };
        for s in list {
            n.text.push_str(s);
            n.end
                .push(u32::try_from(n.text.len()).expect("under 4 GiB of names"));
        }
        n
    }

    pub fn len(&self) -> usize {
        self.end.len()
    }

    pub fn get(&self, i: u32) -> &str {
        let i = i as usize;
        let from = i.checked_sub(1).map_or(0, |p| self.end[p]);
        &self.text[from as usize..self.end[i] as usize]
    }
}

/// Every street way in ID order, in flat arrays with shared names: North America's 16 million
/// take 3.7 GiB, about half of what a list of [`StreetWay`]s does.
#[derive(Default, Serialize, Deserialize)]
pub struct Ways {
    ids: Vec<i64>,
    class: Vec<u8>,
    nnames: Vec<u32>,
    /// Way `w`'s names: `name_ids[name_end[w - 1]..name_end[w]]`, from 0 for the first way.
    name_end: Vec<u32>,
    name_ids: Vec<u32>,
    /// Its points in `refs` and `coords`, likewise.
    point_end: Vec<u32>,
    refs: Vec<i64>,
    coords: Vec<P>,
    /// The distinct names and refs.
    names: Names,
}

/// One of [`Ways`]; the fields are [`StreetWay`]'s, with names as indexes into
/// [`Ways::names`].
#[derive(Clone, Copy)]
pub struct WayRef<'a> {
    pub id: i64,
    pub names: &'a [u32],
    pub nnames: usize,
    pub class: u8,
    /// Empty after [`Ways::drop_refs`].
    pub refs: &'a [i64],
    pub coords: &'a [P],
}

impl Ways {
    pub fn new(list: Vec<StreetWay>) -> Self {
        let mut names = Interner::new();
        let mut w = Self::default();
        let end = |n: usize| u32::try_from(n).expect("fewer than 2^32 street points and names");
        for s in list {
            w.ids.push(s.id);
            w.class.push(s.class);
            w.nnames.push(s.nnames as u32);
            w.name_ids.extend(s.names.iter().map(|n| names.intern(n)));
            w.name_end.push(end(w.name_ids.len()));
            w.refs.extend(s.refs);
            w.coords.extend(s.coords);
            w.point_end.push(end(w.coords.len()));
        }
        w.names = Names::new(&names.list);
        w
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Points of all ways.
    pub fn points(&self) -> usize {
        self.coords.len()
    }

    pub fn names(&self) -> &Names {
        &self.names
    }

    pub fn at(&self, w: usize) -> WayRef<'_> {
        let range = |end: &[u32]| {
            let from = w.checked_sub(1).map_or(0, |p| end[p]);
            from as usize..end[w] as usize
        };
        let points = range(&self.point_end);
        WayRef {
            id: self.ids[w],
            names: &self.name_ids[range(&self.name_end)],
            nnames: self.nnames[w] as usize,
            class: self.class[w],
            refs: self.refs.get(points.clone()).unwrap_or_default(),
            coords: &self.coords[points],
        }
    }

    /// Way `w` on its own.
    pub fn get(&self, w: usize) -> StreetWay {
        let r = self.at(w);
        StreetWay {
            id: r.id,
            names: r
                .names
                .iter()
                .map(|&n| self.names.get(n).to_owned())
                .collect(),
            nnames: r.nnames,
            class: r.class,
            refs: r.refs.to_vec(),
            coords: r.coords.to_vec(),
        }
    }

    /// Frees the node references, 40% of the memory.
    pub fn drop_refs(&mut self) {
        self.refs = Vec::new();
    }

    /// The way IDs and the names, freeing the rest.
    pub fn into_ids_and_names(self) -> (Vec<i64>, Names) {
        (self.ids, self.names)
    }
}

/// `highway` values of streets, roughly by importance; anything else is `HIGHWAYS.len()`.
pub const HIGHWAYS: &[&str] = &[
    "motorway",
    "trunk",
    "primary",
    "secondary",
    "tertiary",
    "motorway_link",
    "trunk_link",
    "primary_link",
    "secondary_link",
    "tertiary_link",
    "unclassified",
    "residential",
    "living_street",
    "busway",
    "road",
    "service",
    "pedestrian",
    "track",
];

pub fn highway_class(v: &str) -> u8 {
    HIGHWAYS
        .iter()
        .position(|h| *h == v)
        .unwrap_or(HIGHWAYS.len()) as u8
}

pub struct OsmAddresses {
    pub raws: Vec<Raw>,
    pub ranges: Vec<Range>,
    pub streets: Ways,
}

/// Highway values that are not streets an address can be on.
const NOT_STREETS: &[&str] = &[
    "abandoned",
    "bridleway",
    "bus_stop",
    "construction",
    "corridor",
    "cycleway",
    "elevator",
    "footway",
    "path",
    "platform",
    "proposed",
    "raceway",
    "razed",
    "steps",
];
const NAME_KEYS: &[&str] = &[
    "name",
    "alt_name",
    "official_name",
    "old_name",
    "short_name",
    "loc_name",
    "name:en",
    "name:fr",
];
const MAX_INTERPOLATED: u32 = 10_000;

fn get<'a>(tags: &[(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    tags.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// An `addr:*` tag set on a node or way.
struct Tagged {
    numbers: String,
    street: String,
    unit: String,
    city: String,
    postcode: String,
}

/// `addr:housenumber` with `addr:place` and no `addr:street` is kept with the place as the
/// street name, so it ends up unattached.
fn tagged(tags: &[(&str, &str)]) -> Option<Tagged> {
    let numbers = get(tags, "addr:housenumber")?;
    let street = get(tags, "addr:street")
        .or_else(|| get(tags, "addr:place"))
        .unwrap_or_default();
    Some(Tagged {
        numbers: numbers.to_owned(),
        street: street.to_owned(),
        unit: get(tags, "addr:unit").unwrap_or_default().to_owned(),
        city: get(tags, "addr:city").unwrap_or_default().trim().to_owned(),
        postcode: get(tags, "addr:postcode")
            .unwrap_or_default()
            .trim()
            .to_owned(),
    })
}

/// One record per number of a list like "12;14".
fn push_raws(t: Tagged, p: P, out: &mut Vec<Raw>) {
    let parts = t
        .numbers
        .split([';', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty());
    for n in parts {
        out.push(Raw {
            src: Src::Osm,
            number: n.to_owned(),
            street: t.street.clone(),
            unit: t.unit.clone(),
            city: t.city.clone(),
            postcode: t.postcode.clone(),
            p,
        });
    }
}

struct Interp {
    id: i64,
    refs: Vec<i64>,
    step: Option<u32>,
    parity: Option<u32>,
    street: Option<String>,
}

#[derive(Default)]
struct WayBlock {
    streets: Vec<StreetWay>,
    addr_ways: Vec<(Vec<i64>, Tagged)>,
    interps: Vec<Interp>,
}

#[derive(Default)]
struct NodeBlock {
    raws: Vec<Raw>,
    /// Numbered nodes on interpolation ways: `(id, number, addr:street)`.
    endpoints: Vec<(i64, String, String)>,
}

/// `addresses`: also collect addressed ways and interpolation lines, not only streets.
fn ways_block(block: &PrimitiveBlock, out: &mut WayBlock, addresses: bool) {
    let mut tags = Vec::new();
    for el in block.elements() {
        let Element::Way(w) = el else {
            continue;
        };
        tags.clear();
        tags.extend(w.tags());
        if let Some(h) = get(&tags, "highway")
            && !NOT_STREETS.contains(&h)
        {
            let split = |vs: &mut dyn Iterator<Item = &str>| {
                let mut v: Vec<String> = vs
                    .flat_map(|v| v.split(';'))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                v.dedup();
                v
            };
            let mut names = split(&mut NAME_KEYS.iter().filter_map(|k| get(&tags, k)));
            let nnames = names.len();
            names.extend(split(&mut get(&tags, "ref").into_iter()));
            if !names.is_empty() {
                out.streets.push(StreetWay {
                    id: w.id(),
                    names,
                    nnames,
                    class: highway_class(h),
                    refs: w.refs().collect(),
                    coords: Vec::new(),
                });
            }
        }
        if !addresses {
            continue;
        }
        if let Some(kind) = get(&tags, "addr:interpolation") {
            let (step, parity) = match kind {
                "odd" => (Some(2), Some(1)),
                "even" => (Some(2), Some(0)),
                "all" => (Some(1), None),
                n => (n.parse().ok().filter(|&s| s > 0), None),
            };
            out.interps.push(Interp {
                id: w.id(),
                refs: w.refs().collect(),
                step,
                parity,
                street: get(&tags, "addr:street").map(str::to_owned),
            });
        } else if let Some(t) = tagged(&tags) {
            out.addr_ways.push((w.refs().collect(), t));
        }
    }
}

fn nodes_block(
    block: &PrimitiveBlock,
    out: &mut NodeBlock,
    locs: &RankedLocations,
    endpoints: &HashSet<i64>,
    addresses: bool,
) {
    let mut tags = Vec::new();
    let visit = |out: &mut NodeBlock, id: i64, lat: i32, lon: i32, tags: &[(&str, &str)]| {
        let p = geom::project_e7(lat, lon);
        locs.set(id, p);
        if tags.is_empty() || !addresses {
            return;
        }
        if endpoints.contains(&id)
            && let Some(n) = get(tags, "addr:housenumber")
        {
            let street = get(tags, "addr:street").unwrap_or_default();
            out.endpoints.push((id, n.to_owned(), street.to_owned()));
        }
        if let Some(t) = tagged(tags) {
            push_raws(t, p, &mut out.raws);
        }
    };
    for el in block.elements() {
        tags.clear();
        match el {
            Element::DenseNode(n) => {
                tags.extend(n.tags());
                visit(out, n.id(), n.decimicro_lat(), n.decimicro_lon(), &tags);
            }
            Element::Node(n) => {
                tags.extend(n.tags());
                visit(out, n.id(), n.decimicro_lat(), n.decimicro_lon(), &tags);
            }
            _ => {}
        }
    }
}

/// What [`split_indexed`] did with the points, ranges and streets.
pub struct SplitStats {
    pub points: u64,
    pub ranges: u64,
    pub streets: u64,
    /// In no subdivision's boundary (other countries, open water).
    pub points_outside: u64,
    pub ranges_outside: u64,
}

/// Splits `all` by `polys`: each address point and interpolation range (by its first
/// vertex) goes to the first polygon that contains it, and each street to every polygon
/// whose bounds, grown by `margin_deg`, its bounds touch. The streets stay in one list
/// (returned): each part gets the indexes of its streets instead, in order.
pub fn split_indexed(
    all: OsmAddresses,
    polys: &[Poly],
    margin_deg: f64,
) -> (Vec<OsmAddresses>, Vec<Vec<u32>>, Ways, SplitStats) {
    let owner = |p: P| polys.iter().position(|poly| poly.contains(p));
    let point_owner: Vec<Option<usize>> = all.raws.par_iter().map(|r| owner(r.p)).collect();
    let range_owner: Vec<Option<usize>> = all
        .ranges
        .par_iter()
        .map(|r| r.line.first().and_then(|&p| owner(p)))
        .collect();
    let bounds: Vec<BBox> = polys.iter().map(|p| p.bbox(margin_deg)).collect();
    let street_owners: Vec<Vec<usize>> = (0..all.streets.len())
        .into_par_iter()
        .map(|w| {
            let b = BBox::of(all.streets.at(w).coords.iter().copied());
            let rect = [b.min[0], b.min[1], b.max[0], b.max[1]].map(i64::from);
            (0..polys.len())
                .filter(|&i| geom::bbox_overlaps(&bounds[i], &rect))
                .collect()
        })
        .collect();

    let mut parts: Vec<OsmAddresses> = polys
        .iter()
        .map(|_| OsmAddresses {
            raws: Vec::new(),
            ranges: Vec::new(),
            streets: Ways::default(),
        })
        .collect();
    let mut stats = SplitStats {
        points: all.raws.len() as u64,
        ranges: all.ranges.len() as u64,
        streets: all.streets.len() as u64,
        points_outside: 0,
        ranges_outside: 0,
    };
    for (r, o) in all.raws.into_iter().zip(point_owner) {
        match o {
            Some(i) => parts[i].raws.push(r),
            None => stats.points_outside += 1,
        }
    }
    for (r, o) in all.ranges.into_iter().zip(range_owner) {
        match o {
            Some(i) => parts[i].ranges.push(r),
            None => stats.ranges_outside += 1,
        }
    }
    let mut owned: Vec<Vec<u32>> = vec![Vec::new(); polys.len()];
    for (s, owners) in street_owners.iter().enumerate() {
        for &i in owners {
            owned[i].push(s as u32);
        }
    }
    (parts, owned, all.streets, stats)
}

pub fn read(pbf: &Pbf) -> Result<OsmAddresses> {
    read_with(pbf, true)
}

/// Only the street ways, with their coordinates: for `build --addresses none`, which merges
/// no addresses, and `omp-builder streets`.
pub fn read_streets(pbf: &Pbf) -> Result<Ways> {
    Ok(read_with(pbf, false)?.streets)
}

fn read_with(pbf: &Pbf, addresses: bool) -> Result<OsmAddresses> {
    let mut streets = Vec::new();
    let mut addr_ways = Vec::new();
    let mut interps = Vec::new();
    for mut b in pbf.pass(
        "address ways",
        Kinds::WAYS,
        WayBlock::default,
        |block, out| {
            ways_block(block, out, addresses);
            Ok(())
        },
    )? {
        streets.append(&mut b.streets);
        addr_ways.append(&mut b.addr_ways);
        interps.append(&mut b.interps);
    }
    streets.sort_unstable_by_key(|s| s.id);

    let needed = NodeSet::new();
    let all_refs = streets
        .iter()
        .flat_map(|s| &s.refs)
        .chain(addr_ways.iter().flat_map(|(r, _)| r))
        .chain(interps.iter().flat_map(|i| &i.refs));
    for &id in all_refs {
        needed.insert(id)?;
    }
    let endpoint_ids: HashSet<i64> = interps.iter().flat_map(|i| i.refs.clone()).collect();

    let locs = RankedLocations::new(needed);
    let mut raws = Vec::new();
    let mut endpoints: HashMap<i64, (String, String)> = HashMap::new();
    for mut b in pbf.pass(
        "address nodes",
        Kinds::NODES,
        NodeBlock::default,
        |block, out| {
            nodes_block(block, out, &locs, &endpoint_ids, addresses);
            Ok(())
        },
    )? {
        raws.append(&mut b.raws);
        endpoints.extend(b.endpoints.into_iter().map(|(id, n, s)| (id, (n, s))));
    }

    for s in &mut streets {
        let refs = std::mem::take(&mut s.refs);
        for id in refs {
            if let Some(p) = locs.get(id) {
                s.refs.push(id);
                s.coords.push(p);
            }
        }
    }
    streets.retain(|s| s.coords.len() >= 2);

    for (refs, t) in addr_ways {
        let coords: Vec<P> = refs.iter().filter_map(|&id| locs.get(id)).collect();
        let p = match geom::closed_way_ring(&coords, true) {
            Some(ring) => geom::centroid(&[ring]),
            None if !coords.is_empty() => coords[coords.len() / 2],
            None => continue,
        };
        push_raws(t, p, &mut raws);
    }

    interps.sort_unstable_by_key(|i| i.id);
    let mut ranges = Vec::new();
    for i in interps {
        interpolate(&i, &locs, &endpoints, &mut ranges);
    }
    // Blocks arrive in any order: sort on everything, so the merge is the same every run.
    raws.sort_unstable_by(|a, b| {
        (a.p, &a.number, &a.street, &a.unit, &a.city, &a.postcode).cmp(&(
            b.p,
            &b.number,
            &b.street,
            &b.unit,
            &b.city,
            &b.postcode,
        ))
    });
    Ok(OsmAddresses {
        raws,
        ranges,
        streets: Ways::new(streets),
    })
}

/// One range per pair of consecutive numbered nodes of an `addr:interpolation` way. The
/// numbered nodes themselves are already address points.
fn interpolate(
    i: &Interp,
    locs: &RankedLocations,
    endpoints: &HashMap<i64, (String, String)>,
    out: &mut Vec<Range>,
) {
    let Some(coords) = i
        .refs
        .iter()
        .map(|&id| locs.get(id))
        .collect::<Option<Vec<P>>>()
    else {
        return;
    };
    let numbered: Vec<(usize, &String, &String)> = i
        .refs
        .iter()
        .enumerate()
        .filter_map(|(k, id)| endpoints.get(id).map(|(n, s)| (k, n, s)))
        .collect();
    for pair in numbered.windows(2) {
        let (ka, na, sa) = pair[0];
        let (kb, nb, sb) = pair[1];
        let plain = |n: &str| house_number(n).filter(|h| h.kind == NumberKind::Plain);
        let (Some(a), Some(b), Some(step)) = (plain(na), plain(nb), i.step) else {
            continue;
        };
        let (a, b) = (a.number, b.number);
        let span = a.abs_diff(b);
        let parity_ok = i.parity.is_none_or(|p| a % 2 == p && b % 2 == p);
        if span == 0 || span % step != 0 || span / step > MAX_INTERPOLATED || !parity_ok || kb == ka
        {
            continue;
        }
        let street = i
            .street
            .clone()
            .or_else(|| [sa, sb].into_iter().find(|s| !s.is_empty()).cloned())
            .unwrap_or_default();
        let range = Range {
            right: None,
            from: a,
            to: b,
            parity: match i.parity {
                Some(1) => b'O',
                Some(_) => b'E',
                None => b'B',
            },
            street,
            line: coords[ka..=kb].to_vec(),
        };
        out.push(range);
    }
}

//! OSM address records, interpolation ranges and the named street ways addresses attach
//! to. Two passes: ways (streets, addressed buildings, interpolation lines), then nodes
//! (address points and the locations the ways need), joined on disk ([`locate`]). The address
//! points go to disk too, split by state and province.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use anyhow::Result;
use omp_core::normalize::{NumberKind, house_number};
use osmpbf::{Element, PrimitiveBlock};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::names::{Interner, Names};
use super::tiger::Range;
use super::{Raw, Src};
use crate::geom::{self, BBox, P};
use crate::pbf::{Kinds, Pbf, locate};
use crate::poly::Poly;
use crate::spill::{Chunk, SpillFile};
use crate::tally::{Report, Tally};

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

impl FromIterator<StreetWay> for Ways {
    fn from_iter<I: IntoIterator<Item = StreetWay>>(list: I) -> Self {
        let mut b = WaysBuilder::new();
        for way in list {
            b.push(way);
        }
        b.finish()
    }
}

/// [`Ways`] being filled, a way at a time.
struct WaysBuilder {
    ways: Ways,
    names: Interner,
}

impl WaysBuilder {
    fn new() -> Self {
        Self {
            ways: Ways::default(),
            names: Interner::new(),
        }
    }

    fn push(&mut self, s: StreetWay) {
        let end = |n: usize| u32::try_from(n).expect("fewer than 2^32 street points and names");
        let w = &mut self.ways;
        w.ids.push(s.id);
        w.class.push(s.class);
        w.nnames.push(s.nnames as u32);
        w.name_ids
            .extend(s.names.iter().map(|n| self.names.intern(n)));
        w.name_end.push(end(w.name_ids.len()));
        w.refs.extend(s.refs);
        w.coords.extend(s.coords);
        w.point_end.push(end(w.coords.len()));
    }

    /// The ways, put in ID order if they did not come in it (from an unsorted file).
    fn finish(self) -> Ways {
        let ways = Ways {
            names: self.names.names,
            ..self.ways
        };
        if ways.ids.is_sorted() {
            return ways;
        }
        let mut order: Vec<usize> = (0..ways.len()).collect();
        order.sort_unstable_by_key(|&w| ways.ids[w]);
        order.into_iter().map(|w| ways.get(w)).collect()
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

/// What a PBF has for the merge, by subdivision.
pub struct OsmAddresses {
    /// Every street way.
    pub streets: Ways,
    /// The address points, on disk.
    pub points: Points,
    /// The interpolation ranges, by their first vertex.
    pub ranges: Vec<Vec<Range>>,
    /// Indexes in `streets` of those whose bounds touch the subdivision's, which are grown by
    /// a margin, in order.
    pub owned: Vec<Vec<u32>>,
    /// Ranges in all, and those in no subdivision.
    pub all_ranges: usize,
    pub ranges_outside: usize,
    /// The streets and ranges left out.
    pub report: Report,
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
#[derive(Serialize, Deserialize)]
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

/// An address record on its way to its subdivision, its strings in one allocation. Ordered by
/// place, then by its strings.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Point {
    p: P,
    /// Where the number, street, unit and city end in `text`; the postcode is the rest.
    ends: [u32; 4],
    text: Box<str>,
}

impl Point {
    fn new(number: &str, t: &Tagged, p: P) -> Self {
        let fields = [number, &t.street, &t.unit, &t.city, &t.postcode];
        let mut ends = [0; 4];
        let mut at = 0;
        for (end, f) in ends.iter_mut().zip(fields) {
            at += f.len() as u32;
            *end = at;
        }
        Self {
            p,
            ends,
            text: fields.concat().into(),
        }
    }

    fn fields(&self) -> [&str; 5] {
        let [a, b, c, d] = self.ends.map(|e| e as usize);
        let t = &self.text;
        [&t[..a], &t[a..b], &t[b..c], &t[c..d], &t[d..]]
    }

    pub fn raw(&self) -> Raw<'_> {
        let [number, street, unit, city, postcode] = self.fields();
        Raw {
            src: Src::Osm,
            number,
            street,
            unit,
            city,
            postcode,
            p: self.p,
        }
    }
}

/// One record per number of a list like "12;14".
fn push_points(t: &Tagged, p: P, out: &mut Vec<Point>) {
    let parts = t
        .numbers
        .split([';', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty());
    out.extend(parts.map(|n| Point::new(n, t, p)));
}

/// Points of one subdivision kept back until there are enough for a chunk.
const POINTS_CHUNK: usize = 1 << 14;

/// Address points on disk, split by the first polygon that contains each.
pub struct Points {
    file: SpillFile,
    parts: Vec<Mutex<Part>>,
    pub count: AtomicU64,
    /// In no subdivision's boundary (other countries, open water).
    pub outside: AtomicU64,
}

#[derive(Default)]
struct Part {
    waiting: Vec<Point>,
    chunks: Vec<Chunk>,
}

impl Points {
    fn create(path: PathBuf, parts: usize) -> Result<Self> {
        Ok(Self {
            file: SpillFile::create(&path)?,
            parts: (0..parts).map(|_| Mutex::default()).collect(),
            count: AtomicU64::new(0),
            outside: AtomicU64::new(0),
        })
    }

    fn add(&self, polys: &[Poly], points: Vec<Point>) -> Result<()> {
        self.count.fetch_add(points.len() as u64, Relaxed);
        for pt in points {
            let Some(i) = owner(polys, pt.p) else {
                self.outside.fetch_add(1, Relaxed);
                continue;
            };
            let full = {
                let mut part = self.parts[i].lock().unwrap();
                part.waiting.push(pt);
                match part.waiting.len() {
                    POINTS_CHUNK => std::mem::take(&mut part.waiting),
                    _ => continue,
                }
            };
            let chunk = self.file.add(&full)?;
            self.parts[i].lock().unwrap().chunks.push(chunk);
        }
        Ok(())
    }

    /// Writes what is still waiting. Nothing may be read before.
    fn flush(&self) -> Result<()> {
        self.parts.par_iter().try_for_each(|part| {
            let mut part = part.lock().unwrap();
            let rest = std::mem::take(&mut part.waiting);
            let chunk = self.file.add(&rest)?;
            part.chunks.push(chunk);
            Ok(())
        })
    }

    /// The points of a subdivision. Blocks arrive in any order: sorted on everything, so the
    /// merge is the same every run.
    pub fn load(&self, part: usize) -> Result<Vec<Point>> {
        let part = self.parts[part].lock().unwrap();
        let read: Vec<Vec<Point>> = part
            .chunks
            .par_iter()
            .map(|c| self.file.get(c))
            .collect::<Result<_>>()?;
        let mut all: Vec<Point> = read.into_iter().flatten().collect();
        all.par_sort_unstable_by(|a, b| (a.p, a.fields()).cmp(&(b.p, b.fields())));
        Ok(all)
    }

    pub fn bytes(&self) -> u64 {
        self.file.bytes()
    }
}

/// The first of `polys` that contains `p`.
fn owner(polys: &[Poly], p: P) -> Option<usize> {
    polys.iter().position(|poly| poly.contains(p))
}

/// An interpolation line; its street if it names one.
#[derive(Serialize, Deserialize)]
struct Interp {
    step: Option<u32>,
    parity: Option<u32>,
    street: Option<String>,
}

/// A way that is a street, has an address or is an interpolation line, on disk until its
/// nodes are located. A street may be one of the others too.
#[derive(Serialize, Deserialize)]
struct WayRec {
    id: i64,
    /// How many node references it has; they are kept apart.
    refs: usize,
    /// Its names, how many of them are not refs, and its class.
    street: Option<(Vec<String>, usize, u8)>,
    interp: Option<Interp>,
    address: Option<Tagged>,
}

/// Numbered nodes on interpolation ways: ID → number and `addr:street`.
type Endpoints = HashMap<i64, (String, String)>;

/// The ways of a block that matter, and the node references of all of them. `addresses`: also
/// addressed ways and interpolation lines, not only streets.
fn ways_block(block: &PrimitiveBlock, addresses: bool) -> (Vec<WayRec>, Vec<i64>) {
    let (mut out, mut refs) = (Vec::new(), Vec::new());
    let mut tags = Vec::new();
    for el in block.elements() {
        let Element::Way(w) = el else {
            continue;
        };
        tags.clear();
        tags.extend(w.tags());
        let mut rec = WayRec {
            id: w.id(),
            refs: 0,
            street: None,
            interp: None,
            address: None,
        };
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
                rec.street = Some((names, nnames, highway_class(h)));
            }
        }
        if addresses {
            if let Some(kind) = get(&tags, "addr:interpolation") {
                let (step, parity) = match kind {
                    "odd" => (Some(2), Some(1)),
                    "even" => (Some(2), Some(0)),
                    "all" => (Some(1), None),
                    n => (n.parse().ok().filter(|&s| s > 0), None),
                };
                rec.interp = Some(Interp {
                    step,
                    parity,
                    street: get(&tags, "addr:street").map(str::to_owned),
                });
            } else {
                rec.address = tagged(&tags);
            }
        }
        if rec.street.is_some() || rec.interp.is_some() || rec.address.is_some() {
            let start = refs.len();
            refs.extend(w.refs());
            rec.refs = refs.len() - start;
            out.push(rec);
        }
    }
    (out, refs)
}

/// Hands every node of a block to `node`. With `addresses`, returns its address points, and
/// its numbered nodes among `endpoints`.
fn nodes_block(
    block: &PrimitiveBlock,
    node: &dyn Fn(i64, P) -> bool,
    endpoints: &HashSet<i64>,
    addresses: bool,
) -> (Vec<Point>, Endpoints) {
    let (mut points, mut numbered) = (Vec::new(), Endpoints::new());
    let mut tags = Vec::new();
    let mut visit = |id: i64, lat: i32, lon: i32, tags: &[(&str, &str)]| {
        let p = geom::project_e7(lat, lon);
        node(id, p);
        if tags.is_empty() || !addresses {
            return;
        }
        if endpoints.contains(&id)
            && let Some(n) = get(tags, "addr:housenumber")
        {
            let street = get(tags, "addr:street").unwrap_or_default();
            numbered.insert(id, (n.to_owned(), street.to_owned()));
        }
        if let Some(t) = tagged(tags) {
            push_points(&t, p, &mut points);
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
    (points, numbered)
}

/// The path of a spill file by its name.
type Paths<'a> = &'a dyn Fn(&str) -> PathBuf;

/// Reads the streets and the addresses, split by `polys`: each address point and interpolation
/// range goes to the first that contains it, each street to every one whose bounds, grown by
/// `margin_deg`, its own touch.
pub fn read(pbf: &Pbf, polys: &[Poly], margin_deg: f64, path: Paths) -> Result<OsmAddresses> {
    let points = Points::create(path("address-points"), polys.len())?;
    let (streets, all, report) = read_with(pbf, path, Some((polys, &points)))?;
    crate::release_memory();
    points.flush()?;

    let owners: Vec<Option<usize>> = all
        .par_iter()
        .map(|r| r.line.first().and_then(|&p| owner(polys, p)))
        .collect();
    let mut ranges: Vec<Vec<Range>> = polys.iter().map(|_| Vec::new()).collect();
    let (all_ranges, mut ranges_outside) = (all.len(), 0);
    for (r, o) in all.into_iter().zip(owners) {
        match o {
            Some(i) => ranges[i].push(r),
            None => ranges_outside += 1,
        }
    }

    let bounds: Vec<[i64; 4]> = (0..streets.len())
        .into_par_iter()
        .map(|w| {
            let b = BBox::of(streets.at(w).coords.iter().copied());
            [b.min[0], b.min[1], b.max[0], b.max[1]].map(i64::from)
        })
        .collect();
    let owned = polys
        .par_iter()
        .map(|poly| {
            let area = poly.bbox(margin_deg);
            (0..streets.len() as u32)
                .filter(|&w| geom::bbox_overlaps(&area, &bounds[w as usize]))
                .collect()
        })
        .collect();
    Ok(OsmAddresses {
        streets,
        points,
        ranges,
        owned,
        all_ranges,
        ranges_outside,
        report,
    })
}

/// Only the street ways, with their coordinates: for `build --addresses none`, which merges
/// no addresses, and `omp-builder streets`.
pub fn read_streets(pbf: &Pbf, path: Paths) -> Result<(Ways, Report)> {
    let (ways, _, report) = read_with(pbf, path, None)?;
    Ok((ways, report))
}

/// The streets, and with `addresses`, the interpolation ranges; address points are added to
/// the [`Points`].
fn read_with(
    pbf: &Pbf,
    path: Paths,
    addresses: Option<(&[Poly], &Points)>,
) -> Result<(Ways, Vec<Range>, Report)> {
    let ways = locate::Ways::create(path)?;
    let endpoint_ids = Mutex::new(HashSet::new());
    pbf.pass(
        "address ways",
        Kinds::WAYS,
        || (),
        |block, ()| {
            let (recs, refs) = ways_block(block, addresses.is_some());
            let mut at = 0;
            for rec in &recs {
                if rec.interp.is_some() {
                    let ids = &refs[at..at + rec.refs];
                    endpoint_ids.lock().unwrap().extend(ids);
                }
                at += rec.refs;
            }
            ways.add(recs.first().map_or(0, |r| r.id), &recs, &refs)
        },
    )?;
    let endpoint_ids = endpoint_ids.into_inner().unwrap();

    let endpoints = Mutex::new(Endpoints::new());
    let ways = ways.locate(pbf, |block, node| {
        let (found, numbered) = nodes_block(block, node, &endpoint_ids, addresses.is_some());
        if !numbered.is_empty() {
            endpoints.lock().unwrap().extend(numbered);
        }
        match addresses {
            Some((polys, points)) => points.add(polys, found),
            None => Ok(()),
        }
    })?;
    drop(endpoint_ids);
    let endpoints = endpoints.into_inner().unwrap();
    crate::release_memory();

    let mut streets = WaysBuilder::new();
    let mut ranges: Vec<(i64, Vec<Range>)> = Vec::new();
    let (mut street_tally, mut range_tally) = (Tally::default(), Tally::default());
    ways.in_order(
        |recs, nodes| {
            let (mut street_tally, mut range_tally) = (Tally::default(), Tally::default());
            let (mut streets, mut ranges, mut found) = (Vec::new(), Vec::new(), Vec::new());
            let mut at = 0;
            for rec in recs {
                let nodes = &nodes[at..at + rec.refs];
                at += rec.refs;
                if let Some(i) = &rec.interp {
                    ranges.push((rec.id, interpolate(i, nodes, &endpoints, &mut range_tally)));
                }
                let (refs, coords): (Vec<i64>, Vec<P>) =
                    nodes.iter().filter_map(|&(id, p)| Some((id, p?))).collect();
                if let Some(t) = &rec.address
                    && !coords.is_empty()
                {
                    let p = match geom::closed_way_ring(&coords, true) {
                        Some(ring) => geom::centroid(&[ring]),
                        None => coords[coords.len() / 2],
                    };
                    push_points(t, p, &mut found);
                }
                if let Some((names, nnames, class)) = rec.street {
                    if coords.len() < 2 {
                        street_tally.drop("fewer than two of its nodes in the file", &names[0]);
                        continue;
                    }
                    street_tally.keep();
                    if coords.len() < rec.refs {
                        street_tally.change("some of its nodes are not in the file", &names[0]);
                    }
                    streets.push(StreetWay {
                        id: rec.id,
                        names,
                        nnames,
                        class,
                        refs,
                        coords,
                    });
                }
            }
            if let Some((polys, points)) = addresses {
                points.add(polys, found)?;
            }
            Ok((streets, ranges, street_tally, range_tally))
        },
        |(found, mut lines, streets_read, ranges_read)| {
            street_tally.merge(&streets_read);
            range_tally.merge(&ranges_read);
            for s in found {
                streets.push(s);
            }
            ranges.append(&mut lines);
            Ok(())
        },
    )?;
    ranges.sort_unstable_by_key(|r| r.0);
    let ranges = ranges.into_iter().flat_map(|r| r.1).collect();
    let mut report = Report::default();
    report.add("streets/osm", &street_tally);
    report.add("address ranges/osm", &range_tally);
    Ok((streets.finish(), ranges, report))
}

/// One range per pair of consecutive numbered nodes of an `addr:interpolation` way. The
/// numbered nodes themselves are already address points.
fn interpolate(
    i: &Interp,
    nodes: &[locate::Node],
    endpoints: &Endpoints,
    tally: &mut Tally,
) -> Vec<Range> {
    let mut out = Vec::new();
    let Some(coords) = nodes.iter().map(|n| n.1).collect::<Option<Vec<P>>>() else {
        tally.drop("some of its nodes are not in the file", "");
        return out;
    };
    let numbered: Vec<(usize, &String, &String)> = nodes
        .iter()
        .enumerate()
        .filter_map(|(k, (id, _))| endpoints.get(id).map(|(n, s)| (k, n, s)))
        .collect();
    if numbered.len() < 2 {
        tally.drop("no numbers at its ends", "");
    }
    for pair in numbered.windows(2) {
        let (ka, na, sa) = pair[0];
        let (kb, nb, sb) = pair[1];
        let plain = |n: &str| house_number(n).filter(|h| h.kind == NumberKind::Plain);
        let (Some(a), Some(b), Some(step)) = (plain(na), plain(nb), i.step) else {
            tally.drop("ends are not plain numbers", &format!("{na} to {nb}"));
            continue;
        };
        let (a, b) = (a.number, b.number);
        let span = a.abs_diff(b);
        let parity_ok = i.parity.is_none_or(|p| a % 2 == p && b % 2 == p);
        if span == 0 || span % step != 0 || span / step > MAX_INTERPOLATED || !parity_ok || kb == ka
        {
            tally.drop("ends do not fit its step", &format!("{a} to {b}"));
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
        tally.keep();
        out.push(range);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(w: i32) -> Poly {
        let (e, name) = (w + 1, w);
        Poly::parse(&format!(
            "{name}\n1\n{w} 40\n{e} 40\n{e} 41\n{w} 41\nEND\nEND\n"
        ))
        .unwrap()
    }

    fn tags(numbers: &str, street: &str) -> Tagged {
        Tagged {
            numbers: numbers.into(),
            street: street.into(),
            unit: String::new(),
            city: "Élan".into(),
            postcode: "45201".into(),
        }
    }

    #[test]
    fn points_are_split_and_sorted() {
        let polys = [square(-80), square(-79)];
        let mut points = Vec::new();
        let n = 3 * POINTS_CHUNK;
        for i in 0..n {
            let p = geom::project(40.5, -79.9 + (i * 7919 % n) as f64 * 1e-6);
            push_points(&tags("12; 14,", "Rue É"), p, &mut points);
        }
        push_points(&tags("3", "A"), geom::project(40.5, -78.5), &mut points);
        push_points(&tags("3", "A"), geom::project(10.0, -78.5), &mut points);
        let dir = tempfile::tempdir().unwrap();
        let split = Points::create(dir.path().join("points"), polys.len()).unwrap();
        points
            .par_chunks(1000)
            .for_each(|c| split.add(&polys, c.to_vec()).unwrap());
        split.flush().unwrap();
        assert_eq!(split.count.load(Relaxed), 2 * n as u64 + 2);
        assert_eq!(split.outside.load(Relaxed), 1);
        assert_eq!(split.load(1).unwrap().len(), 1);
        let first = split.load(0).unwrap();
        assert_eq!(first.len(), 2 * n);
        for (k, pair) in first.chunks(2).enumerate() {
            assert!(k == 0 || pair[0].p >= first[2 * k - 1].p);
            let [a, b] = [pair[0].raw(), pair[1].raw()];
            assert_eq!((a.number, b.number, a.p == b.p), ("12", "14", true));
            assert_eq!((a.street, a.unit, a.city), ("Rue É", "", "Élan"));
            assert_eq!(a.postcode, "45201");
        }
    }

    #[test]
    fn ways_are_put_in_order() {
        let way = |id: i64| StreetWay {
            id,
            names: vec![format!("Street {id}"), "Main".into()],
            nnames: 1,
            class: 3,
            refs: vec![id, id + 1],
            coords: vec![[id as u32, 0], [id as u32, 1]],
        };
        let sorted: Ways = [2, 5, 9].map(way).into_iter().collect();
        let unsorted: Ways = [9, 2, 5].map(way).into_iter().collect();
        for w in 0..3 {
            let (a, b) = (sorted.at(w), unsorted.at(w));
            assert_eq!((a.id, a.names, a.refs), (b.id, b.names, b.refs));
            assert_eq!(a.coords, b.coords);
            assert_eq!(unsorted.get(w).names[0], format!("Street {}", a.id));
        }
    }

    #[test]
    fn interpolation_ranges() {
        let line = |step, parity| Interp {
            step,
            parity,
            street: None,
        };
        let nodes: Vec<locate::Node> = (1..=4).map(|i| (i, Some([i as u32, 0]))).collect();
        let ends: Endpoints = [(1, "2"), (3, "10"), (4, "13")]
            .map(|(id, n)| (id, (n.to_owned(), "Main".to_owned())))
            .into();
        let mut t = Tally::default();
        // 10 to 13 is no run of even numbers.
        let got = interpolate(&line(Some(2), Some(0)), &nodes, &ends, &mut t);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].from, got[0].to, got[0].parity), (2, 10, b'E'));
        assert_eq!((got[0].line.len(), &*got[0].street), (3, "Main"));
        assert_eq!(
            interpolate(&line(Some(1), None), &nodes, &ends, &mut t).len(),
            2
        );
        assert_eq!(
            (t.read, t.kept, t.dropped("ends do not fit its step")),
            (4, 3, 1)
        );
        // A line with a node missing is left out.
        let mut cut = nodes;
        cut[1].1 = None;
        assert!(interpolate(&line(Some(2), Some(0)), &cut, &ends, &mut t).is_empty());
    }
}

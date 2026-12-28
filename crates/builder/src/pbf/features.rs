//! Reads a PBF's whitelisted features into the tiles' spill file ([`Cells`]): the relations,
//! the ways (to disk), the nodes, then the ways again with their nodes' locations
//! ([`locate`](super::locate)), and the areas of the relations made from them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use omp_core::whitelist::{ElementType, GeometryKind, Whitelist};
use osmpbf::{Element, PrimitiveBlock, RelMemberType};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::locate::Ways;
use super::{Kinds, Pbf};
use crate::geom::{self, Assembly, BBox, Deltas, Geometry, P};
use crate::poly::Poly;
use crate::tally::{Report, Tally};
use crate::tiles::cells::Cells;
use crate::{mib, peak_rss_mib};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Feature {
    /// Source element: OSM id × 4 + 0 node, 1 way, 2 relation, 3 other source. Each tile's
    /// features are sorted by it, so results do not depend on parallel read order.
    pub id: i64,
    pub layer: u8,
    pub class: u16,
    pub geom: Geometry,
    /// `(index into the layer's props, value)`.
    pub props: Vec<(u8, Box<str>)>,
    /// Raises the class's minzoom for this feature (label points of small areas).
    pub minzoom: Option<u8>,
}

/// Route relation coverage, for shields.
#[derive(Default, Serialize)]
pub struct RouteStats {
    /// `type=route` + `route=road` relations with a `network` and a `ref`.
    pub relations: u64,
    /// Region → road class (motorway, trunk, primary, secondary, tertiary) → ways in a route
    /// relation, with only a `ref`, and with neither; then of all those, the ways whose first
    /// route has a shield of its own (not [`Shield::Generic`](omp_core::routes::Shield)).
    pub coverage: BTreeMap<String, BTreeMap<String, [u64; 4]>>,
    /// Network → road ways on its routes (a way on two routes of one network counts twice).
    pub networks: BTreeMap<String, u64>,
}

/// Where a road way's `routes` come from, as an index into [`RouteStats::coverage`].
#[derive(Clone, Copy, Serialize, Deserialize)]
enum RouteSource {
    Relation = 0,
    Ref = 1,
    None = 2,
}

/// The index in [`RouteStats::coverage`] of the ways with a real shield.
const REAL_SHIELD: usize = 3;

/// Smallest area a label point is made for, in square pixels at its first zoom.
const LABEL_MIN_PX2: f64 = 1024.0;
/// World units² per square pixel at z14 on a 512 px tile: (2^(32 − 14 − 9))².
const Z14_PX2: f64 = (1u64 << 18) as f64;
/// Props the builder fills instead of copying a tag of that name (see the whitelist).
const COMPUTED_PROPS: &[&str] = &["routes", "area"];

/// A label point for a named area: the point, its first zoom (where the area covers
/// [`LABEL_MIN_PX2`]), and log2 of the area in square pixels at z14. `None` if the area is
/// under [`LABEL_MIN_PX2`] even at z16.
pub fn label_point(rings: &[Vec<P>]) -> Option<(P, u8, u32)> {
    let px2 = rings.iter().map(|r| geom::ring_area(r)).sum::<f64>() / Z14_PX2;
    if px2 * 16.0 < LABEL_MIN_PX2 || !px2.is_finite() {
        return None;
    }
    // Each zoom out quarters the area.
    let steps = ((px2 / LABEL_MIN_PX2).log2() / 2.0).floor().max(0.0) as u32;
    let minzoom = 14u32.saturating_sub(steps) as u8;
    let b = BBox::of(rings.iter().flatten().copied());
    let span = f64::from((b.max[0] - b.min[0]).max(b.max[1] - b.min[1]));
    let precision = (span / 200.0).max(256.0);
    // Simplified to a quarter of the precision first: big lakes and rivers have hundreds of
    // thousands of vertices, and polylabel measures the distance to every edge per cell.
    let simple: Vec<Vec<P>> = rings
        .iter()
        .filter_map(|r| geom::simplify_ring(r, b, precision / 4.0))
        .collect();
    let p = match simple.is_empty() {
        true => geom::polylabel(rings, precision, 4096),
        false => geom::polylabel(&simple, precision, 4096),
    };
    Some((p, minzoom, px2.log2().floor().max(0.0) as u32))
}

/// The tags kept of a feature: [`KeepTags`].
pub type Kept = Vec<(String, String)>;

/// Tags to keep for the features of some layers (search's alternative names), so they need
/// no pass of their own. Values are split at `;`.
pub struct KeepTags {
    pub layers: Vec<u8>,
    pub keys: Vec<&'static str>,
}

impl KeepTags {
    /// The tags of `keys`, if any of `outs` is in `layers`.
    fn of(&self, outs: &[Out], tags: &[(&str, &str)]) -> Kept {
        if !outs.iter().any(|o| self.layers.contains(&o.layer)) {
            return Vec::new();
        }
        tags.iter()
            .filter(|(k, _)| self.keys.contains(k))
            .flat_map(|(k, v)| {
                v.split(';')
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(move |v| ((*k).to_owned(), v.to_owned()))
            })
            .collect()
    }
}

struct Ctx<'a> {
    wl: &'a Whitelist,
    keys: HashSet<&'a str>,
    roads_layer: usize,
    boundaries_layer: usize,
    /// `[layer][class]`: put in tiles, or in a layer search collects. The others only say
    /// what else the file has.
    used: Vec<Vec<bool>>,
    /// The `labels` layer and its `area` prop.
    labels: Option<(u8, Option<u8>)>,
    /// The roads layer's `routes` prop.
    routes_prop: Option<u8>,
    /// `[road class]`: counted in [`RouteStats::coverage`].
    shield_class: Vec<bool>,
    /// Regions for [`RouteStats::coverage`]; empty counts everything as `all`.
    regions: &'a [(String, Poly)],
    keep_tags: &'a KeepTags,
}

impl Ctx<'_> {
    /// The feature for an `o` made from closed rings: an area, a label point, or a centroid.
    /// `None` if it is too small for a label, or a line.
    fn area_feature(&self, id: i64, mut o: Out, rings: Vec<Vec<P>>) -> Option<Feature> {
        let mut minzoom = None;
        let g = match o.kind {
            GeometryKind::Area => Geometry::Polygon(rings),
            GeometryKind::Point if self.labels.is_some_and(|(l, _)| l == o.layer) => {
                let (p, z, area) = label_point(&rings)?;
                minzoom = Some(z);
                if let Some((_, Some(k))) = self.labels {
                    o.props.push((k, area.to_string().into()));
                    o.props.sort_unstable_by_key(|(k, _)| *k);
                }
                Geometry::Point(p)
            }
            GeometryKind::Point => Geometry::Point(geom::centroid(&rings)),
            GeometryKind::Line => return None,
        };
        Some(Feature {
            id,
            layer: o.layer,
            class: o.class,
            geom: g,
            props: o.props,
            minzoom,
        })
    }

    /// The region of a way, for [`RouteStats::coverage`].
    fn region(&self, coords: &[P]) -> &str {
        if self.regions.is_empty() {
            return "all";
        }
        let Some(&mid) = coords.get(coords.len() / 2) else {
            return "other";
        };
        self.regions
            .iter()
            .find(|(_, poly)| poly.contains(mid))
            .map_or("other", |(name, _)| name)
    }

    /// Counts the feature a way or relation (`id` is its [`Feature::id`]) gives in one layer.
    fn tally(&self, tallies: &mut Tallies, o: &Out, id: i64, f: Result<(), &'static str>) {
        let t = tallies.entry((o.layer, id & 3)).or_default();
        match f {
            Ok(()) => t.keep(),
            Err(reason) => t.drop(reason, &self.sample(o, id)),
        }
    }

    /// A feature for a tally's samples: its OSM ID, and its class.
    fn sample(&self, o: &Out, id: i64) -> String {
        let class = &self.wl.layers[o.layer as usize].classes[o.class as usize].name;
        format!("{} {class}", id >> 2)
    }

    /// Whether a class could match `tags`: every class matches on keys of [`Whitelist::keys`].
    fn interesting(&self, tags: &[(&str, &str)]) -> bool {
        tags.iter().any(|(k, _)| self.keys.contains(k))
    }
}

/// By layer and kind of element (the last two bits of [`Feature::id`]).
type Tallies = BTreeMap<(u8, i64), Tally>;

const TOO_SMALL: &str = "area too small for a label";

fn merge_tallies(to: &mut Tallies, from: &Tallies) {
    for (k, t) in from {
        to.entry(*k).or_default().merge(t);
    }
}

#[derive(Serialize, Deserialize)]
struct Out {
    layer: u8,
    class: u16,
    kind: GeometryKind,
    props: Vec<(u8, Box<str>)>,
}

#[derive(Serialize, Deserialize)]
struct WayRec {
    id: i64,
    /// How many node references it has; they are kept apart.
    refs: usize,
    outs: Vec<Out>,
    member: bool,
    kept: Kept,
    /// For road ways: where `routes` came from, the class if it is counted in the coverage,
    /// the way's route relations (indices into [`Rels::routes`]), and whether its first route
    /// has a real shield.
    route: Option<(RouteSource, Option<u16>, Vec<u32>, bool)>,
}

/// What the relation pass found, for the way passes.
#[derive(Default)]
struct Rels {
    /// Member ways of multipolygons and admin boundaries.
    members: HashSet<i64>,
    /// `(way id, boundary class)`.
    boundary_ways: HashMap<i64, u16>,
    /// Way → its road routes, as indices into `routes`.
    way_routes: HashMap<i64, Vec<u32>>,
    /// Each distinct road route: `(network, ref)`.
    routes: Vec<(Box<str>, Box<str>)>,
}

struct RelRec {
    id: i64,
    outs: Vec<Out>,
    members: Vec<(i64, bool)>,
    kept: Kept,
}

#[derive(Default)]
struct Block {
    features: Vec<Feature>,
    /// By [`Feature::id`]; only features that have some.
    kept_tags: HashMap<i64, Kept>,
    way_recs: Vec<WayRec>,
    /// The node references of `way_recs`, one way's after the other's.
    refs: Vec<i64>,
    member_coords: Vec<(i64, Vec<P>)>,
    rels: Vec<RelRec>,
    /// `(way id, boundary class)`.
    boundary_ways: Vec<(i64, u16)>,
    /// Road route relations: `(network, ref, member ways)`.
    route_rels: Vec<(Box<str>, Box<str>, Vec<i64>)>,
    /// `(region, road class, source or REAL_SHIELD)` → ways, for [`RouteStats::coverage`].
    route_coverage: HashMap<(String, u16, usize), u64>,
    /// Route index → ways, for [`RouteStats::networks`].
    route_ways: HashMap<u32, u64>,
    tallies: Tallies,
}

fn header_bbox(path: &Path) -> Result<Option<BBox>> {
    Ok(super::header_bounds(path)?.map(|[w, s, e, n]| BBox {
        min: geom::project(n, w),
        max: geom::project(s, e),
    }))
}

fn props(layer: &omp_core::whitelist::Layer, tags: &[(&str, &str)]) -> Vec<(u8, Box<str>)> {
    layer
        .props
        .iter()
        .enumerate()
        .filter(|(_, k)| !COMPUTED_PROPS.contains(&k.as_str()))
        .filter_map(|(i, k)| {
            tags.iter()
                .find(|(tk, _)| tk == k)
                .map(|(_, v)| (i as u8, Box::from(*v)))
        })
        .collect()
}

/// The layers and classes an element of type `ty` with `tags` belongs to.
fn classify(ctx: &Ctx, ty: ElementType, tags: &[(&str, &str)]) -> Vec<Out> {
    let mut outs = Vec::new();
    for (li, layer) in ctx.wl.layers.iter().enumerate() {
        if li == ctx.boundaries_layer || !layer.from.contains(&ty) {
            continue;
        }
        if let Some(ci) = layer.classify(tags).filter(|&ci| ctx.used[li][ci]) {
            outs.push(Out {
                layer: li as u8,
                class: ci as u16,
                kind: layer.geometry_of(ci),
                props: props(layer, tags),
            });
        }
    }
    outs
}

impl<'a> Ctx<'a> {
    fn new(
        wl: &'a Whitelist,
        regions: &'a [(String, Poly)],
        keep_tags: &'a KeepTags,
    ) -> Result<Self> {
        let roads_layer = wl
            .layer_index("roads")
            .context("whitelist has no roads layer")?;
        let prop = |layer: usize, name: &str| {
            wl.layers[layer]
                .props
                .iter()
                .position(|p| p == name)
                .map(|i| i as u8)
        };
        let labels = wl.layer_index("labels").map(|l| (l as u8, prop(l, "area")));
        Ok(Ctx {
            wl,
            regions,
            used: wl
                .layers
                .iter()
                .enumerate()
                .map(|(l, layer)| {
                    let searched = keep_tags.layers.contains(&(l as u8));
                    layer.classes.iter().map(|c| c.tile || searched).collect()
                })
                .collect(),
            keys: wl.keys().into_iter().collect(),
            roads_layer,
            routes_prop: prop(roads_layer, "routes"),
            shield_class: wl.layers[roads_layer]
                .classes
                .iter()
                .map(|c| {
                    ["motorway", "trunk", "primary", "secondary", "tertiary"]
                        .contains(&c.name.as_str())
                })
                .collect(),
            labels,
            boundaries_layer: wl
                .layer_index("boundaries")
                .context("whitelist has no boundaries layer")?,
            keep_tags,
        })
    }
}

/// Some ways' [`Deltas`], and where each way's start.
type EncodedCoords = (Box<[u8]>, Vec<(i64, u32)>);

/// Member ways' coordinates, compact: North America has 5.7 million such ways.
#[derive(Default)]
struct MemberCoords {
    /// Way → its [`Deltas`]: the block, and where in it they start.
    at: HashMap<i64, (u32, u32)>,
    blocks: Vec<Box<[u8]>>,
}

impl MemberCoords {
    fn get(&self, way: i64) -> Option<Vec<P>> {
        let &(block, start) = self.at.get(&way)?;
        let bytes = &self.blocks[block as usize][start as usize..];
        let (coords, _) = postcard::take_from_bytes::<Deltas>(bytes).expect("written by add");
        Some(coords.0)
    }

    /// Adds the ways of `ways`, encoded by [`MemberCoords::encode`].
    fn add(&mut self, (bytes, starts): EncodedCoords) {
        let block = self.blocks.len() as u32;
        self.blocks.push(bytes);
        self.at
            .extend(starts.into_iter().map(|(id, s)| (id, (block, s))));
    }

    fn encode(ways: Vec<(i64, Vec<P>)>) -> Result<EncodedCoords> {
        let (mut bytes, mut starts) = (Vec::new(), Vec::with_capacity(ways.len()));
        for (id, coords) in ways {
            starts.push((id, u32::try_from(bytes.len())?));
            bytes = postcard::to_extend(&Deltas(coords), bytes)?;
        }
        Ok((bytes.into(), starts))
    }

    fn bytes(&self) -> u64 {
        self.blocks.iter().map(|b| b.len() as u64).sum()
    }
}

/// What the resolved ways leave besides their features.
#[derive(Default)]
struct WayTotals {
    members: MemberCoords,
    coverage: HashMap<(String, u16, usize), u64>,
    route_ways: HashMap<u32, u64>,
    tallies: Tallies,
}

/// Adds the PBF's features to `cells`; returns the header's bounds, the route coverage, and
/// what became of the ways and relations.
/// `regions`: the regions [`RouteStats::coverage`] is split by. `keep_tags`: tags to keep
/// with the features of some layers. `spill`: the path of a spill file by its name.
pub fn read(
    pbf: &Pbf,
    wl: &Whitelist,
    cells: &Cells,
    regions: &[(String, Poly)],
    keep_tags: &KeepTags,
    spill: &dyn Fn(&str) -> PathBuf,
) -> Result<(Option<BBox>, RouteStats, Report)> {
    let ctx = Ctx::new(wl, regions, keep_tags)?;
    let progress = |what: &str| {
        crate::release_memory();
        eprintln!(
            "    {what}: peak RSS {:.0} MiB, now {:.0}",
            peak_rss_mib(),
            crate::rss_mib()
        );
    };
    let bbox = header_bbox(pbf.path())?;
    let mut routes = RouteStats::default();

    // Pass 1: relations.
    let mut rels = Vec::new();
    let mut index = Rels::default();
    let mut route_ids: HashMap<(Box<str>, Box<str>), u32> = HashMap::new();
    for mut b in pbf.pass(
        "relations",
        Kinds::RELATIONS,
        Block::default,
        |block, out| relations_block(&ctx, block, out),
    )? {
        rels.append(&mut b.rels);
        for (id, class) in b.boundary_ways {
            index
                .boundary_ways
                .entry(id)
                .and_modify(|c| *c = (*c).min(class))
                .or_insert(class);
        }
        // Blocks arrive in parallel order; route ids are only used within this run, and
        // `routes` values are sorted, so the order does not reach the pack.
        for (network, reference, ways) in b.route_rels {
            routes.relations += 1;
            let next = index.routes.len() as u32;
            let id = *route_ids
                .entry((network.clone(), reference.clone()))
                .or_insert_with(|| {
                    index.routes.push((network, reference));
                    next
                });
            for w in ways {
                let v = index.way_routes.entry(w).or_default();
                if !v.contains(&id) {
                    v.push(id);
                }
            }
        }
    }
    drop(route_ids);
    index.members = rels
        .iter()
        .flat_map(|r| &r.members)
        .map(|(id, _)| *id)
        .collect();

    // Pass 2: ways, to disk, marking the nodes they need. Pass 3: the nodes.
    let ways = Ways::create(spill)?;
    pbf.pass(
        "ways",
        Kinds::WAYS,
        || (),
        |block, ()| {
            let mut out = Block::default();
            ways_block(&ctx, block, &mut out, &index);
            let first = out.way_recs.first().map_or(0, |w| w.id);
            ways.add(first, &out.way_recs, &out.refs)
        },
    )?;
    let route_names = std::mem::take(&mut index.routes);
    drop(index);
    progress("ways on disk");
    let located = ways.locate(pbf, |block, node| {
        let mut out = Block::default();
        nodes_block(&ctx, block, &mut out, node);
        cells.add(&out.features, &out.kept_tags)
    })?;
    progress("nodes located");

    let totals = Mutex::new(WayTotals::default());
    located.for_each(|recs, locations| {
        let mut out = Block::default();
        let mut locations = locations.into_iter();
        for rec in recs {
            let coords = locations.by_ref().take(rec.refs).flatten().collect();
            resolve_way(&ctx, rec, coords, &mut out);
        }
        cells.add(&out.features, &out.kept_tags)?;
        let members = MemberCoords::encode(out.member_coords)?;
        let mut t = totals.lock().unwrap();
        t.members.add(members);
        for (key, n) in out.route_coverage {
            *t.coverage.entry(key).or_default() += n;
        }
        for (id, n) in out.route_ways {
            *t.route_ways.entry(id).or_default() += n;
        }
        merge_tallies(&mut t.tallies, &out.tallies);
        Ok(())
    })?;
    drop(located);
    let totals = totals.into_inner().unwrap();
    let roads = &wl.layers[ctx.roads_layer];
    for ((region, class, src), n) in totals.coverage {
        let class = roads.classes[class as usize].name.clone();
        let classes = routes.coverage.entry(region).or_default();
        classes.entry(class).or_default()[src] += n;
    }
    for (id, n) in totals.route_ways {
        let network = &route_names[id as usize].0;
        *routes.networks.entry(network.to_string()).or_default() += n;
    }
    progress("ways resolved");

    // Multipolygons from their member ways.
    let members = totals.members;
    eprintln!(
        "    {} relations with areas, {} member ways, {:.0} MiB of coordinates",
        rels.len(),
        members.at.len(),
        mib(members.bytes())
    );
    let tallies = Mutex::new(totals.tallies);
    let lose = |r: &RelRec, reason: &'static str| {
        let mut t = tallies.lock().unwrap();
        for o in &r.outs {
            ctx.tally(&mut t, o, r.id * 4 + 2, Err(reason));
        }
    };
    rels.into_par_iter().try_for_each(|r| {
        let ways: Option<Vec<(Vec<P>, bool)>> = r
            .members
            .iter()
            .map(|&(id, inner)| Some((members.get(id)?, inner)))
            .collect();
        let Some(ways) = ways else {
            lose(&r, "a member way is not in the file");
            return Ok(());
        };
        let refs: Vec<(&[P], bool)> = ways.iter().map(|(c, inner)| (&c[..], *inner)).collect();
        let (rings, broken) = match geom::assemble(&refs) {
            Assembly::Broken(rings) if rings.is_empty() => {
                lose(&r, "no ring closes");
                return Ok(());
            }
            Assembly::Ok(rings) => (rings, false),
            Assembly::Broken(rings) => (rings, true),
        };
        drop(ways);
        let id = r.id * 4 + 2;
        let mut read = Tallies::new();
        let mut features = Vec::new();
        for o in r.outs {
            let sample = ctx.sample(&o, id);
            let t = read.entry((o.layer, id & 3)).or_default();
            match ctx.area_feature(id, o, rings.clone()) {
                Some(f) => {
                    t.keep();
                    if broken {
                        t.change("not every ring closes", &sample);
                    }
                    features.push(f);
                }
                None => t.drop(TOO_SMALL, &sample),
            }
        }
        merge_tallies(&mut tallies.lock().unwrap(), &read);
        cells.add(&features, &HashMap::from([(id, r.kept)]))
    })?;
    progress("relations assembled");
    let mut report = Report::default();
    for (&(layer, kind), t) in &tallies.into_inner().unwrap() {
        let kind = if kind == 2 { "relations" } else { "ways" };
        report.add(format!("map/{}, {kind}", wl.layers[layer as usize].name), t);
    }
    Ok((bbox, routes, report))
}

fn relations_block(ctx: &Ctx, block: &PrimitiveBlock, out: &mut Block) -> Result<()> {
    let mut tags = Vec::new();
    for el in block.elements() {
        let Element::Relation(r) = el else { continue };
        tags.clear();
        tags.extend(r.tags());
        let ty = tags.iter().find(|(k, _)| *k == "type").map(|(_, v)| *v);
        if ty == Some("route") {
            road_route(ctx, &r, &tags, out)?;
            continue;
        }
        if !matches!(ty, Some("multipolygon" | "boundary")) || !ctx.interesting(&tags) {
            continue;
        }
        let ways = || -> Result<Vec<(i64, bool)>> {
            let mut v = Vec::new();
            for m in r.members() {
                if m.member_type == RelMemberType::Way {
                    match m.role()? {
                        "outer" | "" => v.push((m.member_id, false)),
                        "inner" => v.push((m.member_id, true)),
                        _ => {}
                    }
                }
            }
            Ok(v)
        };
        let bl = &ctx.wl.layers[ctx.boundaries_layer];
        let class = bl.classify(&tags);
        if let Some(ci) = class.filter(|&ci| ctx.used[ctx.boundaries_layer][ci]) {
            out.boundary_ways
                .extend(ways()?.into_iter().map(|(id, _)| (id, ci as u16)));
        }
        // Protected areas are often `type=boundary`, so both types are tried as areas.
        let outs = classify(ctx, ElementType::Relation, &tags);
        if !outs.is_empty() {
            out.rels.push(RelRec {
                id: r.id(),
                kept: ctx.keep_tags.of(&outs, &tags),
                outs,
                members: ways()?,
            });
        }
    }
    Ok(())
}

/// A `type=route` + `route=road` relation with a `network` and a `ref`: its member ways.
/// A `ref` of several routes (`1;2`) counts as one route each.
fn road_route(
    ctx: &Ctx,
    r: &osmpbf::Relation,
    tags: &[(&str, &str)],
    out: &mut Block,
) -> Result<()> {
    let get = |k: &str| tags.iter().find(|(tk, _)| *tk == k).map(|(_, v)| *v);
    if ctx.routes_prop.is_none() || get("route") != Some("road") {
        return Ok(());
    }
    let (Some(network), Some(reference)) = (get("network"), get("ref")) else {
        return Ok(());
    };
    let network = network.trim();
    if network.is_empty() || network.contains([';', '=']) {
        return Ok(());
    }
    let ways: Vec<i64> = r
        .members()
        .filter(|m| m.member_type == RelMemberType::Way)
        .map(|m| m.member_id)
        .collect();
    for reference in reference
        .split(';')
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        out.route_rels.push((
            network.into(),
            reference.replace('=', " ").into(),
            ways.clone(),
        ));
    }
    Ok(())
}

fn ways_block(ctx: &Ctx, block: &PrimitiveBlock, out: &mut Block, rels: &Rels) {
    let mut tags = Vec::new();
    for el in block.elements() {
        let Element::Way(w) = el else { continue };
        tags.clear();
        tags.extend(w.tags());
        let mut outs = if ctx.interesting(&tags) {
            classify(ctx, ElementType::Way, &tags)
        } else {
            Vec::new()
        };
        let mut route = None;
        if let Some(o) = outs
            .iter_mut()
            .find(|o| o.layer as usize == ctx.roads_layer)
        {
            let get = |k: &str| tags.iter().find(|(tk, _)| *tk == k).map(|(_, v)| *v);
            if let Some(k) = ctx.routes_prop {
                let ids = rels.way_routes.get(&w.id()).cloned().unwrap_or_default();
                let (src, mut list) = if !ids.is_empty() {
                    let list = ids
                        .iter()
                        .map(|&i| {
                            let (n, r) = &rels.routes[i as usize];
                            (n.to_string(), r.to_string())
                        })
                        .collect();
                    (RouteSource::Relation, list)
                } else if let Some(r) = get("ref") {
                    (RouteSource::Ref, omp_core::routes::from_ref(r))
                } else {
                    (RouteSource::None, Vec::new())
                };
                if !list.is_empty() {
                    o.props
                        .push((k, omp_core::routes::format(&mut list).into()));
                    o.props.sort_unstable_by_key(|(k, _)| *k);
                }
                let real = list.first().is_some_and(|(n, _)| {
                    omp_core::routes::shield(n) != omp_core::routes::Shield::Generic
                });
                let counted = ctx.shield_class[o.class as usize].then_some(o.class);
                route = Some((src, counted, ids, real));
            }
        }
        if let Some(&class) = rels.boundary_ways.get(&w.id()) {
            let bl = ctx.boundaries_layer;
            let level = ctx.wl.layers[bl].classes[class as usize]
                .name
                .trim_start_matches("admin_");
            let mut props = vec![(0u8, Box::from(level))];
            if let Some((_, v)) = tags.iter().find(|(k, _)| *k == "maritime") {
                props.push((1, Box::from(*v)));
            }
            outs.push(Out {
                layer: bl as u8,
                class,
                kind: GeometryKind::Line,
                props,
            });
        }
        let member = rels.members.contains(&w.id());
        if outs.is_empty() && !member {
            continue;
        }
        let before = out.refs.len();
        out.refs.extend(w.refs());
        out.way_recs.push(WayRec {
            id: w.id(),
            refs: out.refs.len() - before,
            kept: ctx.keep_tags.of(&outs, &tags),
            outs,
            member,
            route,
        });
    }
}

/// `node` stores a node location.
fn nodes_block(ctx: &Ctx, block: &PrimitiveBlock, out: &mut Block, node: impl Fn(i64, P) -> bool) {
    let mut tags = Vec::new();
    let visit = |out: &mut Block, id: i64, lat: i32, lon: i32, tags: &[(&str, &str)]| {
        let p = geom::project_e7(lat, lon);
        node(id, p);
        if !tags.is_empty() && ctx.interesting(tags) {
            let outs = classify(ctx, ElementType::Node, tags);
            let kept = ctx.keep_tags.of(&outs, tags);
            if !kept.is_empty() {
                out.kept_tags.insert(id * 4, kept);
            }
            for o in outs {
                out.features.push(Feature {
                    id: id * 4,
                    layer: o.layer,
                    class: o.class,
                    geom: Geometry::Point(p),
                    props: o.props,
                    minzoom: None,
                });
            }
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

const MISSING_NODES: &str = "some of its nodes are not in the file";

/// `coords`: the locations of the way's nodes, without those not in the file.
fn resolve_way(ctx: &Ctx, rec: WayRec, coords: Vec<P>, out: &mut Block) {
    if let Some((src, counted, ids, real)) = &rec.route {
        if let Some(class) = *counted {
            let region = ctx.region(&coords);
            let key = (region.to_owned(), class, *src as usize);
            *out.route_coverage.entry(key).or_default() += 1;
            if *real {
                let key = (region.to_owned(), class, REAL_SHIELD);
                *out.route_coverage.entry(key).or_default() += 1;
            }
        }
        for &id in ids {
            *out.route_ways.entry(id).or_default() += 1;
        }
    }
    if !rec.kept.is_empty() {
        out.kept_tags.insert(rec.id * 4 + 1, rec.kept);
    }
    let ring = geom::closed_way_ring(&coords, true);
    let missing = coords.len() < rec.refs;
    let is_label = |o: &Out| ctx.labels.is_some_and(|(l, _)| l == o.layer);
    for o in rec.outs {
        let id = rec.id * 4 + 1;
        let g = match o.kind {
            GeometryKind::Line if coords.len() >= 2 => Geometry::Lines(vec![coords.clone()]),
            GeometryKind::Area | GeometryKind::Point if ring.is_some() => {
                let rings = vec![ring.clone().unwrap_or_default()];
                let sample = ctx.sample(&o, id);
                let t = out.tallies.entry((o.layer, id & 3)).or_default();
                match ctx.area_feature(id, o, rings) {
                    Some(f) => {
                        t.keep();
                        if missing {
                            t.change(MISSING_NODES, &sample);
                        }
                        out.features.push(f);
                    }
                    None => t.drop(TOO_SMALL, &sample),
                }
                continue;
            }
            GeometryKind::Point if !coords.is_empty() && !is_label(&o) => {
                Geometry::Point(coords[coords.len() / 2])
            }
            _ => {
                let reason = match o.kind {
                    _ if coords.len() < 2 => "fewer than two of its nodes in the file",
                    _ => "its line does not close",
                };
                ctx.tally(&mut out.tallies, &o, id, Err(reason));
                continue;
            }
        };
        ctx.tally(&mut out.tallies, &o, id, Ok(()));
        if missing {
            let sample = ctx.sample(&o, id);
            let t = out.tallies.entry((o.layer, id & 3)).or_default();
            t.change(MISSING_NODES, &sample);
        }
        out.features.push(Feature {
            id,
            layer: o.layer,
            class: o.class,
            geom: g,
            props: o.props,
            minzoom: None,
        });
    }
    if rec.member {
        out.member_coords.push((rec.id, coords));
    }
}

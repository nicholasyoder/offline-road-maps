//! The address merge in `build` (phase 2 step 2.4): the [`super::pipeline`] stages, run once per
//! state and province, against one list of OSM street ways. Each merged
//! address keeps the way it attached to; once the street table is built with the postal
//! town votes gathered here, [`crate::street::Table::locate`] turns it into a street and an
//! offset ([`super::store`]). What a subdivision gives goes to disk before the next one, so the
//! memory needed is that of the largest.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use anyhow::Result;
use omp_core::normalize::street_key;
use rayon::prelude::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::attach::How;
use super::names::Interner;
use super::osm::{self, OsmAddresses, StreetWay, Ways};
use super::pipeline::{
    Records, SourceOpts, Src, attach_records, clusters, dedup, extract, fallback_ranges, select,
};
use super::postcodes::{self, Postcode};
use super::store;
use super::streets::Streets;
use super::tiger;
use crate::admin::{Admin, towns};
use crate::fetch::regions::Subdivision;
use crate::geom::{self, P};
use crate::pbf::Pbf;
use crate::poly::Poly;
use crate::search::AddressStreet;
use crate::spill::Spill;
use crate::tally::{Report, Tally};
use crate::{mib, peak_rss_mib, rss_mib};

/// Attach and dedup distances (phase 0 decision 10).
pub const ATTACH_M: f64 = 200.0;
pub const DEDUP_M: f64 = 250.0;
/// Streets this far outside a subdivision's boundary still go to it, for addresses near the
/// border (about 5 km).
const STREET_MARGIN_DEG: f64 = 0.05;

pub struct Options {
    pub subdivisions: Vec<Subdivision>,
    pub sources: SourceOpts,
    /// Holds `manifest.toml`, the address files and `poly/<ISO>.poly`.
    pub inputs: PathBuf,
    pub attach_m: f64,
    pub dedup_m: f64,
    /// `--clip-poly`: only addresses (and TIGER ranges) inside it are kept. Without it a
    /// region cut from a state would carry the state's addresses as unattached points
    /// outside its roads.
    pub clip: Option<Poly>,
}

/// The address comes from OSM.
pub const OSM: u8 = 1;
/// Its position is approximate (an NAR blockface point).
pub const APPROX: u8 = 2;
/// Unattached, but a way with the same street key is within about 1 km: the street is in
/// OSM and the address is just far from it, so its name needs no search entry.
pub const NEAR: u8 = 4;
/// Set in [`Merged::units`] on an index into [`Merged::unattached`].
pub const UNATTACHED: u32 = 1 << 31;

/// A merged address attached to an OSM way. Strings are IDs in [`Merged`]'s interners.
#[derive(Serialize, Deserialize)]
pub struct Attached {
    /// Index into the street ways [`merge`] returns.
    pub way: u32,
    pub p: P,
    pub num: u32,
    pub suffix: u32,
    pub code: u32,
    pub flags: u8,
}

/// A merged address with no street within the attach distance.
#[derive(Serialize, Deserialize)]
pub struct Unattached {
    pub p: P,
    pub num: u32,
    pub suffix: u32,
    pub code: u32,
    /// The street name its source gives.
    pub name: u32,
    /// Its postal town as the source spells it, or 0.
    pub city: u32,
    pub flags: u8,
}

/// An interpolation range with no merged point in it, on the way nearest its middle.
#[derive(Serialize, Deserialize)]
pub struct Range {
    pub way: u32,
    pub start: P,
    pub end: P,
    pub mid: P,
    pub from: u32,
    pub to: u32,
    pub parity: u8,
    /// TIGER's side, relative to the segment's direction; `None` for OSM, whose line lies
    /// on its side of the street.
    pub right: Option<bool>,
}

/// One state or province.
#[derive(Serialize, Deserialize, Default)]
pub struct SubRow {
    pub iso: String,
    /// Records with a number and a street, from all sources.
    pub records: u64,
    /// Records attached by each method (strict key, loose key, alias, fuzzy), and not.
    pub by: [u64; 4],
    pub unattached_records: u64,
    pub addresses: u64,
    pub attached: u64,
    pub approximate: u64,
    pub units: u64,
    pub ranges: u64,
    pub fallback_ranges: u64,
    pub secs: f64,
}

/// `(way, point, city)`: an address record on `way` that names a postal town.
pub type Vote = (u32, P, u32);

/// The merged addresses. The long lists are on disk; [`Merged::keep`] leaves them there.
#[derive(Serialize, Deserialize)]
pub struct Merged {
    pub attached: Spill<Attached>,
    pub unattached: Spill<Unattached>,
    /// `(address, unit)`: an index into `attached`, or into `unattached` with
    /// [`UNATTACHED`] set; sorted.
    pub units: Spill<(u32, u32)>,
    pub unit_names: Interner,
    pub suffixes: Interner,
    /// Street names of unattached addresses.
    pub names: Interner,
    pub cities: Interner,
    pub codes: Interner,
    /// Postal town votes for the street table, from every record that attached and names a
    /// town.
    pub votes: Spill<Vote>,
    pub ranges: Spill<Range>,
    /// Postcode points per state or province, for [`postcodes::combine`].
    pub postcodes: Spill<Postcode>,
    /// Manifest paths of the address files read (OSM is the input itself).
    pub files: Vec<String>,
    pub rows: Vec<SubRow>,
    pub report: Report,
}

/// Items per chunk of the lists on disk.
const CHUNK: usize = 1 << 16;

impl Merged {
    /// `keep`: whether [`Merged::keep`] may be called.
    fn create(path: &dyn Fn(&str) -> PathBuf, keep: bool) -> Result<Self> {
        fn list<T>(path: PathBuf, keep: bool) -> Result<Spill<T>>
        where
            T: Serialize + DeserializeOwned + Send + Sync,
        {
            match keep {
                true => Spill::create_named(&path, CHUNK),
                false => Spill::create(&path, CHUNK),
            }
        }
        Ok(Self {
            attached: list(path("attached"), keep)?,
            unattached: list(path("unattached"), keep)?,
            units: list(path("units"), keep)?,
            unit_names: Interner::new(),
            suffixes: Interner::new(),
            names: Interner::new(),
            cities: Interner::new(),
            codes: Interner::new(),
            votes: list(path("votes"), keep)?,
            ranges: list(path("ranges"), keep)?,
            postcodes: list(path("postcodes"), keep)?,
            files: Vec::new(),
            rows: Vec::new(),
            report: Report::default(),
        })
    }

    /// Leaves the lists on disk, for a saved stage.
    pub fn keep(&mut self) {
        self.attached.keep();
        self.unattached.keep();
        self.units.keep();
        self.votes.keep();
        self.ranges.keep();
        self.postcodes.keep();
    }

    /// Bytes on disk.
    pub fn bytes(&self) -> u64 {
        self.attached.bytes()
            + self.unattached.bytes()
            + self.units.bytes()
            + self.votes.bytes()
            + self.ranges.bytes()
            + self.postcodes.bytes()
    }
}

/// The OSM addresses and streets of `pbf` for [`merge`]. `path`: the path of a spill file by
/// its name.
pub fn read_osm(opts: &Options, pbf: &Pbf, path: &dyn Fn(&str) -> PathBuf) -> Result<OsmAddresses> {
    let polys: Vec<Poly> = opts
        .subdivisions
        .iter()
        .map(|s| Poly::read(&opts.inputs.join(format!("poly/{}.poly", s.iso()))))
        .collect::<Result<_>>()?;
    let osm = osm::read(pbf, &polys, STREET_MARGIN_DEG, path)?;
    eprintln!(
        "  addresses: OSM {} points ({:.0} MiB on disk), {} ranges, {} street ways; {} points \
         and {} ranges in no subdivision",
        osm.points.count.load(Relaxed),
        mib(osm.points.bytes()),
        osm.all_ranges,
        osm.streets.len(),
        osm.points.outside.load(Relaxed),
        osm.ranges_outside
    );
    Ok(osm)
}

/// Merges the addresses of `opts.subdivisions` with the OSM records `osm`. Returns the merge
/// and the street ways its addresses refer to. `keep`: whether [`Merged::keep`] may be called.
pub fn merge(
    opts: &Options,
    admin: &Admin,
    osm: OsmAddresses,
    path: &dyn Fn(&str) -> PathBuf,
    keep: bool,
) -> Result<(Merged, Ways)> {
    let mut m = Merged::create(path, keep)?;
    let mut units = Vec::new();
    let OsmAddresses {
        streets: ways,
        points,
        ranges,
        owned,
        report,
        ..
    } = osm;
    m.report = report;
    let mut outside = Tally::default();
    outside.read = points.outside.load(Relaxed);
    outside.lose_n("in no state or province asked for", outside.read);
    m.report.add("addresses/osm/none", &outside);
    for (i, ((sub, ranges), idx)) in opts.subdivisions.iter().zip(ranges).zip(owned).enumerate() {
        let points = || points.load(i);
        merge_one(
            opts, admin, sub, points, ranges, &idx, &ways, &mut m, &mut units,
        )?;
        // The 66 North American subdivisions would otherwise pile their freed records up.
        crate::release_memory();
    }
    units.par_sort_unstable();
    m.units.push(&units)?;
    for names in [
        &mut m.unit_names,
        &mut m.suffixes,
        &mut m.names,
        &mut m.cities,
        &mut m.codes,
    ] {
        names.freeze();
    }
    m.files.sort_unstable();
    m.files.dedup();
    Ok((m, ways))
}

/// Merges one subdivision into `m`; its units go to `units`, as [`Merged::units`] unsorted.
/// `points` and `osm_ranges` are its OSM records, and `idx` its streets among `ways`.
#[allow(clippy::too_many_arguments)]
fn merge_one(
    opts: &Options,
    admin: &Admin,
    sub: &Subdivision,
    points: impl FnOnce() -> Result<Vec<osm::Point>>,
    osm_ranges: Vec<tiger::Range>,
    idx: &[u32],
    ways: &Ways,
    m: &mut Merged,
    units: &mut Vec<(u32, u32)>,
) -> Result<()> {
    let start = Instant::now();
    let sel = select(&opts.sources, &opts.inputs, std::slice::from_ref(sub))?;
    let clip = opts.clip.as_ref();
    let osm_points = if sel.osm { points()? } else { Vec::new() };
    let (mut records, mut ranges) = extract(&sel, osm_points, clip, &sub.iso(), &mut m.report)?;
    if sel.osm {
        let inside = |r: &tiger::Range| clip.is_none_or(|c| c.meets(&r.line));
        ranges.extend(osm_ranges.into_iter().filter(inside));
    }
    let mut keys = records.set_keys();
    let Records {
        mut recs,
        street_names,
        suffixes,
        units: unit_names,
        cities,
        codes,
        tally: _,
    } = records;
    // The parts the records were read in, as much again as the records.
    crate::release_memory();
    let read_s = start.elapsed().as_secs_f64();
    let local: Vec<StreetWay> = idx.par_iter().map(|&w| ways.get(w as usize)).collect();
    let streets = Streets::build(local, &mut keys);
    attach_records(
        &mut recs,
        &street_names.names,
        &cities.names,
        &streets,
        &keys,
        admin,
        opts.attach_m,
    );
    let merge = dedup(&recs, &keys, opts.dedup_m);
    let (cluster_units, cluster_codes) = clusters(&recs, &merge);
    let (fallbacks, tally) = fallback_ranges(
        &ranges,
        &mut keys,
        &recs,
        &merge.reps,
        &streets,
        opts.attach_m,
    );
    m.report
        .add(format!("address ranges/used/{}", sub.iso()), &tally);
    m.postcodes.push(&postcodes::points(
        &recs,
        &merge.reps,
        &cluster_codes,
        &codes.names,
    ))?;

    // This subdivision's string numbers as those of all.
    let city = m.cities.intern_all(&cities.names);
    let suffix = m.suffixes.intern_all(&suffixes.names);
    let code = m.codes.intern_all(&codes.names);
    let unit = m.unit_names.intern_all(&unit_names.names);
    let mut row = SubRow {
        iso: sub.iso(),
        records: recs.len() as u64,
        addresses: merge.reps.len() as u64,
        units: cluster_units.len() as u64,
        ranges: ranges.len() as u64,
        fallback_ranges: fallbacks.len() as u64,
        ..Default::default()
    };
    drop(ranges);
    row.unattached_records = row.records;
    for a in recs.iter().filter_map(|r| r.att) {
        let k = match a.how {
            How::Strict => 0,
            How::Loose => 1,
            How::Alias => 2,
            How::Fuzzy => 3,
        };
        row.by[k] += 1;
        row.unattached_records -= 1;
    }
    m.votes.extend(recs.iter().filter_map(|r| {
        let a = r.att.filter(|_| r.city != 0)?;
        Some((idx[a.way as usize], r.p, city[r.city as usize]))
    }))?;

    let rep = |c: usize| &recs[merge.reps[c] as usize];
    let near: Vec<bool> = (0..merge.reps.len())
        .into_par_iter()
        .map(|c| {
            let r = rep(c);
            r.att.is_none() && streets.nearest(r.key, false, r.p).is_some()
        })
        .collect();
    drop(streets);
    let flags = |c: usize| {
        let src = rep(c).src;
        let set = |on: bool, flag: u8| if on { flag } else { 0 };
        set(src == Src::Osm, OSM) | set(src.approx(), APPROX) | set(near[c], NEAR)
    };
    // Each merged address's place in `m`'s lists.
    let mut slot = Vec::with_capacity(merge.reps.len());
    let (mut attached, mut unattached) = (m.attached.len() as u32, m.unattached.len() as u32);
    for c in 0..merge.reps.len() {
        let next = match rep(c).att {
            Some(_) => &mut attached,
            None => &mut unattached,
        };
        slot.push(*next | if rep(c).att.is_some() { 0 } else { UNATTACHED });
        *next += 1;
        row.approximate += u64::from(rep(c).src.approx());
    }
    row.attached = u64::from(attached) - m.attached.len() as u64;
    m.attached.extend((0..merge.reps.len()).filter_map(|c| {
        let r = rep(c);
        Some(Attached {
            way: idx[r.att?.way as usize],
            p: r.p,
            num: r.num,
            suffix: suffix[r.suffix as usize],
            code: code[cluster_codes[c] as usize],
            flags: flags(c),
        })
    }))?;
    let names = &mut m.names;
    let loose = (0..merge.reps.len()).filter(|&c| rep(c).att.is_none());
    m.unattached.extend(loose.map(|c| {
        let r = rep(c);
        Unattached {
            p: r.p,
            num: r.num,
            suffix: suffix[r.suffix as usize],
            code: code[cluster_codes[c] as usize],
            name: names.intern(street_names.names.get(r.street)),
            city: city[r.city as usize],
            flags: flags(c),
        }
    }))?;
    units.extend(
        cluster_units
            .into_iter()
            .map(|(c, u)| (slot[c as usize], unit[u as usize])),
    );
    m.ranges.extend(fallbacks.into_iter().map(|f| Range {
        way: idx[f.way as usize],
        start: f.start,
        end: f.end,
        mid: f.mid,
        from: f.from,
        to: f.to,
        parity: f.parity,
        right: f.right,
    }))?;
    m.files.extend(sel.files);
    row.secs = start.elapsed().as_secs_f64();
    eprintln!(
        "  addresses {}: {} records ({} strict, {} loose, {} alias, {} fuzzy, {} unattached) → \
         {} addresses, {:.2}% attached, {} units, {} of {} ranges kept; {:.1} s ({read_s:.1} \
         reading), RSS {:.0} MiB, peak {:.0}",
        row.iso,
        row.records,
        row.by[0],
        row.by[1],
        row.by[2],
        row.by[3],
        row.unattached_records,
        row.addresses,
        100.0 * row.attached as f64 / row.addresses.max(1) as f64,
        row.units,
        row.fallback_ranges,
        row.ranges,
        row.secs,
        rss_mib(),
        peak_rss_mib()
    );
    m.rows.push(row);
    Ok(())
}

/// The streets known only from unattached addresses with no OSM way of their key near
/// ([`NEAR`] unset): one per street key and deepest admin area, at the median of its
/// addresses, named by the commonest spelling (one in mixed case if any) and the postal town
/// most of them give. `unattached`: [`Merged::unattached`], read back.
pub fn address_streets(m: &Merged, unattached: &[Unattached], admin: &Admin) -> Vec<AddressStreet> {
    let name_keys: Vec<String> = m.names.names.par_iter().map(street_key).collect();
    let mut key_ids: HashMap<&str, u32> = HashMap::new();
    let key_of: Vec<u32> = name_keys
        .iter()
        .map(|k| {
            let n = key_ids.len() as u32;
            *key_ids.entry(k.as_str()).or_insert(n)
        })
        .collect();
    // By key and z14 cell first, so the admin chain is looked up once per cell.
    let mut pts: Vec<(u32, u32, u32)> = unattached
        .par_iter()
        .enumerate()
        .filter(|(_, u)| u.flags & NEAR == 0 && !name_keys[u.name as usize].is_empty())
        .map(|(i, u)| (key_of[u.name as usize], store::cell_of(u.p), i as u32))
        .collect();
    pts.par_sort_unstable();
    let cells: Vec<&[(u32, u32, u32)]> = pts.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)).collect();
    let mut by_area: Vec<(u32, u32, u32)> = cells
        .par_iter()
        .flat_map_iter(|g| {
            let deepest = admin
                .chain(unattached[g[0].2 as usize].p)
                .last()
                .copied()
                .unwrap_or(u32::MAX);
            g.iter().map(move |&(k, _, i)| (k, deepest, i))
        })
        .collect();
    drop(pts);
    by_area.par_sort_unstable();
    let groups: Vec<&[(u32, u32, u32)]> =
        by_area.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)).collect();
    groups
        .par_iter()
        .map(|g| {
            let us: Vec<&Unattached> = g.iter().map(|x| &unattached[x.2 as usize]).collect();
            let (p, radius_m) = geom::spread(us.iter().map(|u| u.p));
            let commonest = |ids: &mut dyn Iterator<Item = u32>| {
                let mut counts: HashMap<u32, u32> = HashMap::new();
                for id in ids {
                    *counts.entry(id).or_default() += 1;
                }
                counts
                    .into_iter()
                    .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
                    .map(|c| c.0)
            };
            let mixed = |id: &u32| m.names.names.get(*id).chars().any(char::is_lowercase);
            let name = commonest(&mut us.iter().map(|u| u.name).filter(mixed))
                .or_else(|| commonest(&mut us.iter().map(|u| u.name)))
                .unwrap();
            let chain = admin.chain(p);
            let postal = commonest(
                &mut us
                    .iter()
                    .map(|u| u.city)
                    .filter(|&c| towns::is_town(m.cities.names.get(c))),
            )
            .map(|c| towns::display(admin, m.cities.names.get(c), &chain, p))
            .filter(|t| !t.is_empty());
            AddressStreet {
                name: m.names.names.get(name).to_owned(),
                p,
                chain,
                radius_m,
                postal,
                addresses: us.len() as u64,
            }
        })
        .collect()
}

//! The stages of the address merge, run by [`super::merge`] once per state and province:
//! [`select`] the files, [`extract`] their records, normalized as they are read
//! ([`Records`]), [`attach_records`] to OSM streets, [`dedup`] across sources, gather each
//! merged address's units and postcode ([`clusters`]), and keep the interpolation ranges with
//! no point in them ([`fallback_ranges`]). They were `addr-spike`'s (phase 0 step 0.4, phase 2
//! steps 2.1–2.4), which also measured them; the spike was retired in refactor step R3.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::ValueEnum;
use omp_core::geo;
use omp_core::normalize::{house_number, postcode};
use rayon::prelude::*;

use super::attach::{self, How};
use super::names::{Interner, Names};
use super::osm::Point;
use super::sources;
use super::streets::{self, Streets, cell};
use super::tiger;
use crate::admin::Admin;
use crate::fetch::manifest::Manifest;
use crate::fetch::regions::Subdivision;
use crate::geom::{self, P};
use crate::poly::Poly;
use crate::tally::{self, Report, Tally};

#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
pub enum Input {
    Osm,
    #[value(name = "openaddresses")]
    OpenAddresses,
    Nar,
    Oda,
    Tiger,
}

/// Where a point came from, in merge priority order: on a duplicate the earlier one is
/// kept. Blockface points are approximate, so they come last. (OSM interpolation ways are
/// ranges, like TIGER, not points.)
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Src {
    Osm,
    OpenAddresses,
    Nar,
    Oda,
    NarBlockface,
}

impl Src {
    pub fn approx(self) -> bool {
        self == Src::NarBlockface
    }
}

/// One address record as read, before normalization.
pub struct Raw<'a> {
    pub src: Src,
    pub number: &'a str,
    pub street: &'a str,
    pub unit: &'a str,
    /// The postal town the source gives (OpenAddresses `city`, NAR `MAIL_MUN_NAME`, ODA
    /// `city`, OSM `addr:city`); empty if none.
    pub city: &'a str,
    /// The postal code as the source gives it (OpenAddresses `postcode`, NAR
    /// `MAIL_POSTAL_CODE`, ODA `postal_code`, OSM `addr:postcode`); empty if none.
    pub postcode: &'a str,
    pub p: P,
}

const NONE: u32 = u32::MAX;

/// Records whose exact key finds a street further than this also look by the loose key.
const LOOSE_FROM_M: f64 = 100.0;
/// Approximate points (NAR blockface) join a cluster of the same address on the same street
/// within this distance, whatever the dedup distance: they are only mid-block estimates.
const APPROX_DEDUP_M: f64 = 1000.0;
/// A range "has a point" if an address on the same street, in the range, lies within this
/// distance of the segment.
const TIGER_NEAR_M: f64 = 100.0;

/// SGC province codes, used in NAR file names and ODA `pruid`.
const SGC: &[(&str, &str)] = &[
    ("NL", "10"),
    ("PE", "11"),
    ("NS", "12"),
    ("NB", "13"),
    ("QC", "24"),
    ("ON", "35"),
    ("MB", "46"),
    ("SK", "47"),
    ("AB", "48"),
    ("BC", "59"),
    ("YT", "60"),
    ("NT", "61"),
    ("NU", "62"),
];

/// The street a record attached to.
#[derive(Clone, Copy)]
pub struct Att {
    /// Its street component, and the way within it.
    pub comp: u32,
    pub way: u32,
    pub how: How,
}

pub struct Rec {
    pub src: Src,
    pub num: u32,
    pub suffix: u32,
    pub street: u32,
    pub key: u32,
    pub unit: u32,
    pub city: u32,
    /// Normalized postcode ([`omp_core::normalize::postcode`]), interned; 0 for none.
    pub postcode: u32,
    pub p: P,
    pub att: Option<Att>,
}

fn dist_to_line_m(line: &[P], p: P) -> f64 {
    let q = geo::xy(p);
    let best = line
        .windows(2)
        .map(|s| geo::seg_dist(q, geo::xy(s[0]), geo::xy(s[1])))
        .fold(f64::INFINITY, f64::min);
    best * geom::metres_per_unit(p)
}

/// The point halfway along a polyline.
fn midpoint(line: &[P]) -> P {
    let seg = |s: &[P]| {
        (f64::from(s[1][0]) - f64::from(s[0][0])).hypot(f64::from(s[1][1]) - f64::from(s[0][1]))
    };
    let half = line.windows(2).map(seg).sum::<f64>() / 2.0;
    let mut acc = 0.0;
    for s in line.windows(2) {
        let l = seg(s);
        if acc + l >= half && l > 0.0 {
            let t = (half - acc) / l;
            let lerp = |a: u32, b: u32| (f64::from(a) + (f64::from(b) - f64::from(a)) * t) as u32;
            return [lerp(s[0][0], s[1][0]), lerp(s[0][1], s[1][1])];
        }
        acc += l;
    }
    line[0]
}

/// Which sources to read and which licenses to leave out.
pub struct SourceOpts {
    pub sources: Vec<Input>,
    /// Skip files whose license name contains one of these, ignoring case.
    pub exclude_license: Vec<String>,
}

pub struct Selected {
    pub osm: bool,
    openaddresses: Vec<PathBuf>,
    nar: Option<(PathBuf, Vec<&'static str>)>,
    oda: Vec<(PathBuf, &'static str, &'static str)>,
    tiger: Vec<PathBuf>,
    /// Manifest paths of the files selected, the excluded ones left out.
    pub files: Vec<String>,
}

/// Picks the manifest files for the subdivisions and sources, and applies the license filter.
pub fn select(args: &SourceOpts, inputs: &Path, subs: &[Subdivision]) -> Result<Selected> {
    let manifest = Manifest::load_or_default(&inputs.join("manifest.toml"))?;
    if manifest.files.is_empty() {
        bail!(
            "no files in {}; run `fetch` first",
            inputs.join("manifest.toml").display()
        );
    }
    let wants = |i: Input| args.sources.contains(&i);
    let excluded = |license: &str| {
        let l = license.to_lowercase();
        args.exclude_license
            .iter()
            .any(|x| l.contains(&x.to_lowercase()))
    };
    let mut files = Vec::new();
    let mut add = |path: &str, license: &str| -> bool {
        let keep = !excluded(license);
        if keep {
            files.push(path.to_owned());
        }
        keep
    };
    let mut sel = Selected {
        osm: wants(Input::Osm),
        openaddresses: Vec::new(),
        nar: None,
        oda: Vec::new(),
        tiger: Vec::new(),
        files: Vec::new(),
    };
    let fips: Vec<&str> = subs
        .iter()
        .filter_map(|s| match s {
            Subdivision::UsState { fips, .. } => Some(*fips),
            Subdivision::CaProvince { .. } => None,
        })
        .collect();
    let provinces: Vec<(&'static str, &'static str)> = subs
        .iter()
        .filter_map(|s| match s {
            Subdivision::CaProvince { abbr } => SGC.iter().find(|(a, _)| a == abbr).copied(),
            Subdivision::UsState { .. } => None,
        })
        .collect();
    let prefixes: Vec<String> = subs
        .iter()
        .map(|s| format!("openaddresses/{}/", s.oa_prefix()))
        .collect();
    for f in &manifest.files {
        let path = inputs.join(&f.path);
        match f.source.as_str() {
            "openaddresses"
                if wants(Input::OpenAddresses)
                    && prefixes.iter().any(|p| f.path.starts_with(p)) =>
            {
                if add(&f.path, &f.license.name) {
                    sel.openaddresses.push(path);
                }
            }
            "tiger" if wants(Input::Tiger) => {
                let name = f.path.rsplit('/').next().unwrap_or_default();
                let state = name.split('_').nth(2).and_then(|g| g.get(..2));
                if state.is_some_and(|s| fips.contains(&s)) && add(&f.path, &f.license.name) {
                    sel.tiger.push(path);
                }
            }
            "nar" if wants(Input::Nar) && !provinces.is_empty() => {
                // The newest release; paths are `statcan/nar/<YYYYMM>.zip`.
                if sel.nar.as_ref().is_none_or(|(p, _)| *p < path) && add(&f.path, &f.license.name)
                {
                    sel.nar = Some((path, provinces.iter().map(|p| p.1).collect()));
                }
            }
            "oda" if wants(Input::Oda) => {
                for &(abbr, code) in &provinces {
                    if f.path == format!("statcan/oda/ODA_{abbr}_v1.zip")
                        && add(&f.path, &f.license.name)
                    {
                        sel.oda.push((path.clone(), abbr, code));
                    }
                }
            }
            _ => {}
        }
    }
    sel.files = files;
    Ok(sel)
}

/// Records with a house number and a street, their strings as indexes in lists of their own.
/// Each source file, or part of one, is read into a `Records`; appended in order, they are the
/// same as if all had been read into one.
pub struct Records {
    pub recs: Vec<Rec>,
    pub street_names: Interner,
    pub suffixes: Interner,
    pub units: Interner,
    pub cities: Interner,
    pub codes: Interner,
    /// The records read, and those left out. Of one source: [`Records::append`] leaves the
    /// other's alone.
    pub tally: Tally,
}

/// The reason for a house number that [`house_number`] cannot read. The rest are numbers that
/// are not there; this one may be a kind of number the builder should learn.
pub const NOT_UNDERSTOOD: &str = "number not understood";

/// Why a house number that did not parse, or is 0, is none.
fn no_number(raw: &str) -> &'static str {
    let raw = raw.trim();
    // "-9" and "-1" are some sources' "unknown", as 0 is.
    let negative = raw
        .strip_prefix('-')
        .is_some_and(|n| n.parse::<u32>().is_ok());
    if raw.is_empty() || negative || raw.bytes().all(|b| b == b'0') {
        "no number"
    } else {
        NOT_UNDERSTOOD
    }
}

impl Records {
    pub fn new() -> Self {
        Self {
            recs: Vec::new(),
            street_names: Interner::new(),
            suffixes: Interner::new(),
            units: Interner::new(),
            cities: Interner::new(),
            codes: Interner::new(),
            tally: Tally::default(),
        }
    }

    /// Adds `r`, unless it is outside `clip`, has no street, or no number, one that does not
    /// parse, or 0 (OpenAddresses' "unknown").
    pub fn push(&mut self, r: Raw, clip: Option<&Poly>) {
        let Some(hn) = house_number(r.number).filter(|hn| hn.number != 0) else {
            return self.tally.drop(no_number(r.number), r.number);
        };
        if r.street.is_empty() {
            return self.tally.drop("no street", r.number);
        }
        if clip.is_some_and(|c| !c.contains(r.p)) {
            return self.tally.drop("outside --clip-poly", "");
        }
        self.tally.keep();
        self.recs.push(Rec {
            src: r.src,
            num: hn.number,
            suffix: self.suffixes.intern(&hn.suffix),
            street: self.street_names.intern(r.street),
            key: NONE,
            unit: self.units.intern(r.unit),
            city: self.cities.intern(r.city),
            postcode: postcode(r.postcode).map_or(0, |c| self.codes.intern(&c)),
            p: r.p,
            att: None,
        });
    }

    pub fn append(&mut self, other: Records) {
        let suffixes = self.suffixes.intern_all(&other.suffixes.names);
        let streets = self.street_names.intern_all(&other.street_names.names);
        let units = self.units.intern_all(&other.units.names);
        let cities = self.cities.intern_all(&other.cities.names);
        let codes = self.codes.intern_all(&other.codes.names);
        self.recs.extend(other.recs.into_iter().map(|r| Rec {
            suffix: suffixes[r.suffix as usize],
            street: streets[r.street as usize],
            unit: units[r.unit as usize],
            city: cities[r.city as usize],
            postcode: codes[r.postcode as usize],
            ..r
        }));
    }

    /// Fills in the records' street keys, which it returns.
    pub fn set_keys(&mut self) -> streets::Keys {
        let mut keys = streets::Keys::default();
        let ids = keys.intern_names(&self.street_names.names);
        for r in &mut self.recs {
            r.key = ids[r.street as usize];
        }
        keys
    }
}

/// OSM points read into one [`Records`].
const OSM_PART: usize = 1 << 15;

/// Reads the selected files, after the OSM records `osm`. Returns the records and the TIGER
/// ranges, those inside `clip` if there is one. `iso`: the state or province they are of, for
/// `report`.
pub fn extract(
    sel: &Selected,
    osm: Vec<Point>,
    clip: Option<&Poly>,
    iso: &str,
    report: &mut Report,
) -> Result<(Records, Vec<tiger::Range>)> {
    let mut all = Records::new();
    let mut add = |source: &str, parts: Vec<Records>| {
        for p in parts {
            report.add(format!("addresses/{source}/{iso}"), &p.tally);
            all.append(p);
        }
    };
    let points = osm
        .par_chunks(OSM_PART)
        .map(|points| {
            let mut part = Records::new();
            for p in points {
                part.push(p.raw(), clip);
            }
            part
        })
        .collect();
    add("osm", points);
    drop(osm);
    let files = sources::openaddresses(&sel.openaddresses, clip)?;
    let mut odd = Vec::new();
    for (path, parts) in sel.openaddresses.iter().zip(files) {
        let mut file = Tally::default();
        parts.iter().for_each(|p| file.merge(&p.tally));
        odd.extend(look_at(path, &file));
        add("openaddresses", parts);
    }
    if let Some((path, codes)) = &sel.nar {
        add("nar", sources::nar(path, codes, clip)?);
    }
    for (path, abbr, code) in &sel.oda {
        add("oda", vec![sources::oda(path, abbr, code, clip)?]);
    }
    for (key, t) in odd {
        report.add(key, &t);
    }
    let (mut ranges, read) = tiger::read(&sel.tiger)?;
    report.add(format!("address ranges/tiger/{iso}"), &read);
    if let Some(clip) = clip {
        ranges.retain(|r| clip.meets(&r.line));
    }
    Ok((all, ranges))
}

/// The report's row for the file at `path` if more than 1% of its house numbers, and more than
/// 100, are not understood: a county that writes them in a way of its own.
fn look_at(path: &Path, read: &Tally) -> Option<(String, Tally)> {
    let c = read.dropped.get(NOT_UNDERSTOOD)?;
    if c.n <= 100 || c.n * 100 <= read.read {
        return None;
    }
    let path = path.to_string_lossy();
    let name = path.rsplit_once("openaddresses/").map_or(&*path, |p| p.1);
    let row = Tally {
        read: read.read,
        kept: read.kept,
        dropped: [(NOT_UNDERSTOOD.into(), c.clone())].into(),
        ..Tally::default()
    };
    Some((format!("{}{name}", tally::FILES), row))
}

/// Attaches the records within `attach_m` ([`attach::attach`]).
pub fn attach_records(
    recs: &mut [Rec],
    names: &Names,
    cities: &Names,
    streets: &Streets,
    keys: &streets::Keys,
    admin: &Admin,
    attach_m: f64,
) {
    let loose_from = LOOSE_FROM_M.min(attach_m);
    let find = attach::attach(names, cities, streets, keys, admin, attach_m, loose_from);
    recs.par_iter_mut().for_each(|r| {
        r.att = find(r).and_then(|(h, k, how)| {
            let (comp, _) = streets.locate(&h, k)?;
            Some(Att {
                comp,
                way: h.way,
                how,
            })
        });
    });
}

/// The merge at the dedup distance.
pub struct Merge {
    /// The kept record of each cluster (each unique address).
    pub reps: Vec<u32>,
    /// Each record's cluster.
    assign: Vec<u32>,
}

/// Groups the records by (street component or unattached key, direction set, number,
/// suffix), sources in priority order, and clusters each group at `dedup_m` ([`cluster`]).
pub fn dedup(recs: &[Rec], keys: &streets::Keys, dedup_m: f64) -> Merge {
    let group = |r: &Rec| match r.att {
        Some(a) => (false, a.comp, keys.dirs[r.key as usize], r.num, r.suffix),
        None => (true, r.key, 0, r.num, r.suffix),
    };
    let mut order: Vec<u32> = (0..recs.len() as u32).collect();
    order.par_sort_unstable_by_key(|&i| {
        let r = &recs[i as usize];
        (group(r), r.src, i)
    });
    let mut bounds = Vec::new();
    let mut s = 0;
    for i in 1..=order.len() {
        if i == order.len() || group(&recs[order[i] as usize]) != group(&recs[order[s] as usize]) {
            bounds.push((s, i));
            s = i;
        }
    }
    cluster(recs, &order, &bounds, dedup_m)
}

/// Per merged address: its units as `(address, unit)` pairs (sorted, distinct), and its kept
/// record's postcode, else the first one another record of the cluster gives.
pub fn clusters(recs: &[Rec], merge: &Merge) -> (Vec<(u32, u32)>, Vec<u32>) {
    let mut units: Vec<(u32, u32)> = Vec::new();
    let mut codes: Vec<u32> = merge
        .reps
        .iter()
        .map(|&r| recs[r as usize].postcode)
        .collect();
    for (i, r) in recs.iter().enumerate() {
        let c = merge.assign[i];
        if codes[c as usize] == 0 {
            codes[c as usize] = r.postcode;
        }
        if r.unit != 0 {
            units.push((c, r.unit));
        }
    }
    units.sort_unstable();
    units.dedup();
    (units, codes)
}

/// An interpolation range with no merged point in it, on the OSM way nearest its middle.
pub struct Fallback {
    pub way: u32,
    pub start: P,
    pub end: P,
    pub mid: P,
    pub from: u32,
    pub to: u32,
    pub parity: u8,
    /// TIGER's side, relative to the segment's direction; `None` for OSM.
    pub right: Option<bool>,
}

/// The ranges with no merged address (`reps`) on their street, in them and within
/// [`TIGER_NEAR_M`] of their line, on the street nearest their middle within `attach_m`. The
/// tally says what became of all of them.
pub fn fallback_ranges(
    ranges: &[tiger::Range],
    keys: &mut streets::Keys,
    recs: &[Rec],
    reps: &[u32],
    streets: &Streets,
    attach_m: f64,
) -> (Vec<Fallback>, Tally) {
    let range_keys = {
        let mut uniq = Interner::new();
        let ids: Vec<u32> = ranges.iter().map(|r| uniq.intern(&r.street)).collect();
        let strict = keys.intern_names(&uniq.names);
        ids.into_iter()
            .map(|i| strict[i as usize])
            .collect::<Vec<u32>>()
    };
    // `(loose key, cell, record)`, sorted.
    let mut by_cell: Vec<(u32, (i32, i32), u32)> = reps
        .par_iter()
        .map(|&r| {
            let rec = &recs[r as usize];
            (keys.loose[rec.key as usize], cell(rec.p), r)
        })
        .collect();
    by_cell.par_sort_unstable();
    let hits: Vec<bool> = ranges
        .par_iter()
        .zip(&range_keys)
        .map(|(t, &k)| {
            let lk = keys.loose[k as usize];
            let b = geom::BBox::of(t.line.iter().copied());
            let (lo, hi) = (cell(b.min), cell(b.max));
            for x in lo.0 - 1..=hi.0 + 1 {
                // The cells of a column follow each other.
                let from = by_cell.partition_point(|c| (c.0, c.1) < (lk, (x, lo.1 - 1)));
                let column = by_cell[from..]
                    .iter()
                    .take_while(|c| (c.0, c.1) <= (lk, (x, hi.1 + 1)));
                for &(_, _, r) in column {
                    let rec = &recs[r as usize];
                    if t.contains(rec.num) && dist_to_line_m(&t.line, rec.p) <= TIGER_NEAR_M {
                        return true;
                    }
                }
            }
            false
        })
        .collect();
    drop(by_cell);
    let keys = &*keys;
    let kept: Vec<Fallback> = (0..ranges.len())
        .into_par_iter()
        .filter(|&i| !hits[i])
        .filter_map(|i| {
            let t = &ranges[i];
            let k = range_keys[i];
            let lk = keys.loose[k as usize];
            let mid = midpoint(&t.line);
            let hit = match streets.nearest(k, false, mid) {
                Some(h) if h.dist_m <= attach_m => h,
                _ => match streets.nearest(lk, true, mid) {
                    Some(h) if h.dist_m <= attach_m => h,
                    _ => return None,
                },
            };
            Some(Fallback {
                way: hit.way,
                start: t.line[0],
                end: *t.line.last().unwrap(),
                mid,
                from: t.from,
                to: t.to,
                parity: t.parity,
                right: t.right,
            })
        })
        .collect();
    let mut tally = Tally {
        read: ranges.len() as u64,
        kept: kept.len() as u64,
        ..Tally::default()
    };
    let covered = hits.iter().filter(|&&h| h).count() as u64;
    tally.lose_n("not needed: there is an address in it", covered);
    tally.lose_n(
        "no street of its name near",
        tally.read - tally.kept - covered,
    );
    (kept, tally)
}

/// Greedy clustering within each group: a record joins the first cluster whose kept record
/// is within `d` metres, else starts a new one.
fn cluster(recs: &[Rec], order: &[u32], bounds: &[(usize, usize)], d: f64) -> Merge {
    let mut reps: Vec<u32> = Vec::new();
    let mut assign = vec![NONE; recs.len()];
    // `(cluster, kept record)` of the group's clusters.
    let mut local: Vec<(u32, u32)> = Vec::new();
    for &(s, e) in bounds {
        local.clear();
        for &i in &order[s..e] {
            let r = &recs[i as usize];
            let limit = if r.src.approx() {
                d.max(APPROX_DEDUP_M)
            } else {
                d
            };
            let joined = local
                .iter()
                .find(|&&(_, rep)| geo::dist_m(recs[rep as usize].p, r.p) <= limit);
            assign[i as usize] = match joined {
                Some(&(cid, _)) => cid,
                None => {
                    let cid = reps.len() as u32;
                    local.push((cid, i));
                    reps.push(i);
                    cid
                }
            };
        }
    }
    Merge { reps, assign }
}

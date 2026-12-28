//! Street index for attaching addresses: named OSM ways bucketed by name key and grid cell,
//! and "streets" (connected ways sharing a key) with a linear offset along each.

use std::collections::HashMap as StdMap;

use omp_core::geo;
use omp_core::normalize::{is_direction, loose_key, street_key};
use rayon::prelude::*;

use super::names::Names;
use super::osm::StreetWay;
use crate::geom::{self, P};

/// Grid cells of 2^17 world units: about 940 m at 40° N and 560 m at 62° N, so the 3 × 3
/// cells around a point cover every way within 500 m of it.
/// The merge's hash maps: a fast fixed hash instead of std's SipHash, as nothing here needs
/// its resistance to attacks and no result depends on the order of a map.
pub type HashMap<K, V> = StdMap<K, V, foldhash::fast::FixedState>;

const CELL_SHIFT: u32 = 17;

pub fn cell(p: P) -> (i32, i32) {
    ((p[0] >> CELL_SHIFT) as i32, (p[1] >> CELL_SHIFT) as i32)
}

/// Interned street keys. Every key also has a loose key (possibly itself) and a direction
/// signature: its direction words, so "N Wren" and "S Wren" stay apart in the dedup even
/// when both attach to a street called "Wren".
#[derive(Default)]
pub struct Keys {
    map: HashMap<String, u32>,
    pub list: Vec<String>,
    pub loose: Vec<u32>,
    pub dirs: Vec<u32>,
    dir_ids: HashMap<String, u32>,
}

impl Keys {
    pub fn intern(&mut self, key: String) -> u32 {
        if let Some(&id) = self.map.get(&key) {
            return id;
        }
        let id = self.list.len() as u32;
        let loose = loose_key(&key);
        let dirs: Vec<&str> = key.split(' ').filter(|w| is_direction(w)).collect();
        let n = self.dir_ids.len() as u32;
        let dir_id = *self.dir_ids.entry(dirs.join(" ")).or_insert(n);
        self.dirs.push(dir_id);
        self.map.insert(key.clone(), id);
        self.list.push(key);
        self.loose.push(id);
        if loose != self.list[id as usize] {
            let l = self.intern(loose);
            self.loose[id as usize] = l;
        }
        id
    }

    /// The direction signature of a key without direction words, if any key has none.
    pub fn no_direction(&self) -> u32 {
        self.dir_ids.get("").copied().unwrap_or(u32::MAX)
    }

    /// Whether two keys differ in their directions at most.
    pub fn same_name(&self, a: u32, b: u32) -> bool {
        let words = |k: u32| {
            self.list[k as usize]
                .split(' ')
                .filter(|w| !is_direction(w))
        };
        a == b || self.loose[a as usize] == self.loose[b as usize] && words(a).eq(words(b))
    }

    /// The ID of `key`, if it is interned.
    pub fn get(&self, key: &str) -> Option<u32> {
        self.map.get(key).copied()
    }

    /// Keys for many names at once: normalized in parallel, interned in order.
    pub fn intern_names(&mut self, names: &Names) -> Vec<u32> {
        let keys: Vec<String> = names.par_iter().map(street_key).collect();
        keys.into_iter().map(|k| self.intern(k)).collect()
    }
}

pub struct Way {
    /// Metres from the start to each vertex.
    pub cum: Vec<f64>,
    /// Strict keys of every name and ref, and of the first.
    pub keys: Vec<u32>,
    first: u32,
}

/// A run of ways that share a key and touch: one street record in the address store.
struct Comp {
    key: u32,
    ways: Vec<u32>,
}

#[derive(Clone, Copy, Debug)]
pub struct Hit {
    pub way: u32,
    pub dist_m: f64,
    pub along_m: f64,
}

pub struct Streets {
    /// The ways as read, with their names, nodes and coordinates.
    pub raw: Vec<StreetWay>,
    pub ways: Vec<Way>,
    strict: HashMap<(u32, i32, i32), Vec<u32>>,
    loose: HashMap<(u32, i32, i32), Vec<u32>>,
    /// The distinct strict keys of the ways in each cell, for fuzzy matching.
    cell_keys: HashMap<(i32, i32), Vec<u32>>,
    /// `(way, key)` → (component, offset of the way's start along the component). The
    /// components are numbered by the Morton code of their first point.
    entry: HashMap<(u32, u32), (u32, f64)>,
}

/// Interleaves the bits of x and y (a Z-order curve).
pub fn morton(p: P) -> u64 {
    let spread = |v: u32| {
        let mut v = u64::from(v);
        v = (v | (v << 16)) & 0x0000_ffff_0000_ffff;
        v = (v | (v << 8)) & 0x00ff_00ff_00ff_00ff;
        v = (v | (v << 4)) & 0x0f0f_0f0f_0f0f_0f0f;
        v = (v | (v << 2)) & 0x3333_3333_3333_3333;
        (v | (v << 1)) & 0x5555_5555_5555_5555
    };
    spread(p[0]) | (spread(p[1]) << 1)
}

fn find(parent: &mut [u32], mut i: u32) -> u32 {
    while parent[i as usize] != i {
        parent[i as usize] = parent[parent[i as usize] as usize];
        i = parent[i as usize];
    }
    i
}

impl Streets {
    pub fn build(raw: Vec<StreetWay>, keys: &mut Keys) -> Self {
        let mut ways = Vec::with_capacity(raw.len());
        // Every way's names normalized in one parallel pass, then interned in way order.
        let normalized: Vec<Vec<String>> = raw
            .par_iter()
            .map(|s| s.names.iter().map(|n| street_key(n)).collect())
            .collect();
        for (s, names) in raw.iter().zip(normalized) {
            let ks: Vec<u32> = names.into_iter().map(|k| keys.intern(k)).collect();
            let first = ks[0];
            let mut ks_sorted = ks;
            ks_sorted.sort_unstable();
            ks_sorted.dedup();
            let mpu = geom::metres_per_unit(s.coords[0]);
            let mut cum = vec![0.0];
            for w in s.coords.windows(2) {
                let d = (f64::from(w[1][0]) - f64::from(w[0][0]))
                    .hypot(f64::from(w[1][1]) - f64::from(w[0][1]));
                cum.push(cum[cum.len() - 1] + d * mpu);
            }
            ways.push(Way {
                cum,
                keys: ks_sorted,
                first,
            });
        }

        let mut strict: HashMap<(u32, i32, i32), Vec<u32>> = HashMap::default();
        let mut loose: HashMap<(u32, i32, i32), Vec<u32>> = HashMap::default();
        let mut cells = Vec::new();
        for (wi, w) in ways.iter().enumerate() {
            cells.clear();
            for s in raw[wi].coords.windows(2) {
                let (a, b) = (cell(s[0]), cell(s[1]));
                for x in a.0.min(b.0)..=a.0.max(b.0) {
                    for y in a.1.min(b.1)..=a.1.max(b.1) {
                        cells.push((x, y));
                    }
                }
            }
            cells.sort_unstable();
            cells.dedup();
            let mut lk: Vec<u32> = w.keys.iter().map(|&k| keys.loose[k as usize]).collect();
            lk.sort_unstable();
            lk.dedup();
            for &(x, y) in &cells {
                for &k in &w.keys {
                    strict.entry((k, x, y)).or_default().push(wi as u32);
                }
                for &k in &lk {
                    loose.entry((k, x, y)).or_default().push(wi as u32);
                }
            }
        }

        let mut cell_keys: HashMap<(i32, i32), Vec<u32>> = HashMap::default();
        for &(k, x, y) in strict.keys() {
            cell_keys.entry((x, y)).or_default().push(k);
        }

        // Components: (way, key) entries for strict and loose keys, joined when two ways
        // with the same key share a node.
        let mut entries: Vec<(u32, u32)> = Vec::new();
        for (wi, w) in ways.iter().enumerate() {
            let mut ks: Vec<u32> = w
                .keys
                .iter()
                .flat_map(|&k| [k, keys.loose[k as usize]])
                .collect();
            ks.sort_unstable();
            ks.dedup();
            entries.extend(ks.into_iter().map(|k| (wi as u32, k)));
        }
        let mut parent: Vec<u32> = (0..entries.len() as u32).collect();
        // Key by key: a map of the nodes of all of them would take gigabytes for Texas.
        let mut by_key: Vec<u32> = (0..entries.len() as u32).collect();
        by_key.par_sort_unstable_by_key(|&e| (entries[e as usize].1, e));
        let same_key: Vec<&[u32]> = by_key
            .chunk_by(|&a, &b| entries[a as usize].1 == entries[b as usize].1)
            .collect();
        let touching: Vec<(u32, u32)> = same_key
            .par_iter()
            .flat_map_iter(|es| {
                let mut nodes: Vec<(i64, u32)> = es
                    .iter()
                    .flat_map(|&e| {
                        let way = &raw[entries[e as usize].0 as usize];
                        way.refs.iter().map(move |&n| (n, e))
                    })
                    .collect();
                nodes.sort_unstable();
                let mut pairs: Vec<(u32, u32)> = nodes
                    .windows(2)
                    .filter(|w| w[0].0 == w[1].0 && w[0].1 != w[1].1)
                    .map(|w| (w[0].1, w[1].1))
                    .collect();
                pairs.sort_unstable();
                pairs.dedup();
                pairs
            })
            .collect();
        for (a, b) in touching {
            let (a, b) = (find(&mut parent, a), find(&mut parent, b));
            parent[a as usize] = b;
        }
        drop(by_key);
        let mut groups: HashMap<u32, Vec<u32>> = HashMap::default();
        for ei in 0..entries.len() as u32 {
            groups.entry(find(&mut parent, ei)).or_default().push(ei);
        }
        let mut comps: Vec<(u64, Comp)> = groups
            .into_values()
            .map(|es| {
                let key = entries[es[0] as usize].1;
                let mut ws: Vec<u32> = es.iter().map(|&e| entries[e as usize].0).collect();
                ws.sort_unstable_by_key(|&w| raw[w as usize].id);
                let start = raw[ws[0] as usize].coords[0];
                (morton(start), Comp { key, ways: ws })
            })
            .collect();
        comps.sort_unstable_by_key(|(m, c)| (*m, c.key, raw[c.ways[0] as usize].id));
        let comps: Vec<Comp> = comps.into_iter().map(|(_, c)| c).collect();
        let mut entry = HashMap::default();
        for (ci, c) in comps.iter().enumerate() {
            let mut base = 0.0;
            for &w in &c.ways {
                entry.insert((w, c.key), (ci as u32, base));
                base += ways[w as usize].cum.last().unwrap();
            }
        }
        Self {
            raw,
            ways,
            strict,
            loose,
            cell_keys,
            entry,
        }
    }

    /// Distance and offset along the way of `p` relative to way `w`.
    pub fn project(&self, w: u32, p: P) -> Hit {
        let way = &self.ways[w as usize];
        let coords = &self.raw[w as usize].coords;
        let mpu = geom::metres_per_unit(p);
        let q = geo::xy(p);
        let mut best = (f64::INFINITY, 0.0);
        for (i, s) in coords.windows(2).enumerate() {
            let (t, f) = geo::seg_nearest(q, geo::xy(s[0]), geo::xy(s[1]));
            let d2 = (q[0] - f[0]).powi(2) + (q[1] - f[1]).powi(2);
            if d2 < best.0 {
                let along = way.cum[i] + t * (way.cum[i + 1] - way.cum[i]);
                best = (d2, along);
            }
        }
        Hit {
            way: w,
            dist_m: best.0.sqrt() * mpu,
            along_m: best.1,
        }
    }

    /// The nearest way with this key (strict, or the loose key's index) within the 3 × 3
    /// cells around `p`.
    pub fn nearest(&self, key: u32, loose: bool, p: P) -> Option<Hit> {
        let index = if loose { &self.loose } else { &self.strict };
        let (cx, cy) = cell(p);
        let mut best: Option<Hit> = None;
        for x in cx - 1..=cx + 1 {
            for y in cy - 1..=cy + 1 {
                for &w in index.get(&(key, x, y)).into_iter().flatten() {
                    let h = self.project(w, p);
                    if best.is_none_or(|b| h.dist_m < b.dist_m) {
                        best = Some(h);
                    }
                }
            }
        }
        best
    }

    /// The distinct strict keys of the ways in the 3 × 3 cells around `p`.
    pub fn keys_near(&self, p: P) -> Vec<u32> {
        let (cx, cy) = cell(p);
        let mut out: Vec<u32> = Vec::new();
        for x in cx - 1..=cx + 1 {
            for y in cy - 1..=cy + 1 {
                out.extend(self.cell_keys.get(&(x, y)).into_iter().flatten());
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The component of way `w` under its first name.
    pub fn component(&self, w: u32) -> u32 {
        self.entry[&(w, self.ways[w as usize].first)].0
    }

    /// Component and offset along it for a hit found under `key`.
    pub fn locate(&self, hit: &Hit, key: u32) -> Option<(u32, f64)> {
        self.entry
            .get(&(hit.way, key))
            .map(|&(c, base)| (c, base + hit.along_m))
    }
}

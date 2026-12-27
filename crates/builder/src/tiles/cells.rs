//! The features on their way from the reader to the tiles, on disk, cut into cells that can
//! be loaded and cut into tiles on their own (docs/dev/builder-memory-plan.md, M5).
//!
//! A cell is a tile at the first zoom of one of the [`LEVELS`], with its descendants in that
//! level. It holds what is left of each feature in that tile, so a coastline or a forest
//! across half a state does not come whole with every cell it touches. The cut is the same
//! one the pyramid makes on the way down to the tile, to the last coordinate.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use omp_core::whitelist::Whitelist;
use rayon::prelude::*;
use serde::Serialize;

use super::{Frag, MAX_ZOOM, SPLIT_ZOOM, cut, feature_minzoom, minzooms, split_tiles, tile_rect};
use crate::geom::{Geometry, P};
use crate::pbf::features::{Feature, Kept};
use crate::spill::{Chunk, SpillFile};

/// The zooms cut together, first and last. A cell of the first two only holds the features
/// shown in it, few of all, but over a big area.
const LEVELS: [(u8, u8); 3] = [(0, 3), (4, SPLIT_ZOOM - 1), (SPLIT_ZOOM, MAX_ZOOM)];
/// Uncompressed bytes in one chunk. Up to as much waits in memory for every cell with
/// features: some 1,900 for North America, most of them open sea with next to nothing.
const CHUNK_BYTES: usize = 512 << 10;
/// Chunks of points in memory at once.
const POINT_CHUNKS: usize = 64;

/// A [`Feature`] with a part of its geometry, field for field as it is read back.
#[derive(Serialize)]
struct Record<'a> {
    id: i64,
    layer: u8,
    class: u16,
    geom: &'a Geometry,
    props: &'a [(u8, Box<str>)],
    minzoom: Option<u8>,
}

impl<'a> Record<'a> {
    fn new(f: &'a Feature, geom: &'a Geometry) -> Self {
        Self {
            id: f.id,
            layer: f.layer,
            class: f.class,
            geom,
            props: &f.props,
            minzoom: f.minzoom,
        }
    }

    /// About the memory it takes once loaded.
    fn heap(&self) -> u64 {
        const ALLOC: usize = 16;
        let props = self.props.iter().map(|(_, v)| 24 + ALLOC + v.len());
        let parts: usize = match self.geom {
            Geometry::Point(_) => 0,
            Geometry::Lines(p) | Geometry::Polygon(p) => p
                .iter()
                .map(|p| 24 + ALLOC + p.len() * size_of::<P>())
                .sum(),
        };
        (size_of::<Feature>() + props.sum::<usize>() + parts) as u64
    }
}

/// Records of one kind: some written, the last ones not yet.
#[derive(Default)]
struct Pile {
    waiting: Vec<u8>,
    chunks: Vec<Chunk>,
    heap: u64,
}

/// A tile and what [`Cells::load`] needs to read its features.
pub struct Cell {
    pub z: u8,
    pub x: u32,
    pub y: u32,
    /// The last zoom to cut.
    pub last: u8,
    /// About the memory its features take.
    pub heap: u64,
    chunks: Vec<Chunk>,
}

pub struct Cells {
    minzoom: Vec<Vec<u8>>,
    /// Per layer, the last zoom it is put in.
    maxzoom: Vec<u8>,
    file: SpillFile,
    /// Every tile of the [`LEVELS`]' first zooms, row by row.
    piles: Vec<Mutex<Pile>>,
    /// The layers whose point features are kept apart, whole and each once.
    point_layers: Vec<u8>,
    points: Mutex<Pile>,
}

/// The index in [`Cells::piles`] of the first tile of a level.
fn first_pile(level: usize) -> usize {
    LEVELS[..level].iter().map(|&(z, _)| 1 << (2 * z)).sum()
}

impl Cells {
    /// `point_layers`: the layers [`Cells::points`] returns.
    pub fn create(path: &Path, wl: &Whitelist, point_layers: Vec<u8>) -> Result<Self> {
        Ok(Self {
            minzoom: minzooms(wl),
            maxzoom: super::maxzooms(wl),
            file: SpillFile::create(path)?,
            piles: (0..first_pile(LEVELS.len()))
                .map(|_| Mutex::default())
                .collect(),
            point_layers,
            points: Mutex::default(),
        })
    }

    /// Adds features, from any thread. `kept`: tags to return with the points, by
    /// [`Feature::id`].
    pub fn add(&self, features: &[Feature], kept: &HashMap<i64, Kept>) -> Result<()> {
        // Pile → records and their memory.
        let mut out: BTreeMap<usize, (Vec<u8>, u64)> = BTreeMap::new();
        let mut points = (Vec::new(), 0);
        let none = Kept::new();
        for f in features {
            let whole = Frag {
                f,
                bbox: f.geom.bbox(),
                geom: std::borrow::Cow::Borrowed(&f.geom),
            };
            if matches!(f.geom, Geometry::Point(_)) && self.point_layers.contains(&f.layer) {
                let r = Record::new(f, &f.geom);
                points.1 += r.heap();
                let kept = kept.get(&f.id).unwrap_or(&none);
                points.0 = postcard::to_extend(&(r, kept), points.0)?;
            }
            let minzoom = feature_minzoom(&self.minzoom, f);
            for (level, &(first, last)) in LEVELS.iter().enumerate() {
                if minzoom > last || self.maxzoom[f.layer as usize] < first {
                    continue;
                }
                let mut put = |x: u32, y: u32, geom: &Geometry| -> Result<()> {
                    let r = Record::new(f, geom);
                    let pile = first_pile(level) + ((y as usize) << first) + x as usize;
                    let (bytes, heap) = out.entry(pile).or_default();
                    *heap += r.heap();
                    *bytes = postcard::to_extend(&r, std::mem::take(bytes))?;
                    Ok(())
                };
                if first == SPLIT_ZOOM {
                    for (x, y) in split_tiles(whole.bbox) {
                        let rect = tile_rect(first, x, y);
                        if let Some(part) = cut(f, &f.geom, whole.bbox, &rect) {
                            put(x, y, &part.geom)?;
                        }
                    }
                } else {
                    descend(&whole, (0, 0, 0), first, &mut put)?;
                }
            }
        }
        for (pile, (bytes, heap)) in out {
            self.put(&self.piles[pile], &bytes, heap)?;
        }
        self.put(&self.points, &points.0, points.1)
    }

    fn put(&self, pile: &Mutex<Pile>, bytes: &[u8], heap: u64) -> Result<()> {
        let mut p = pile.lock().unwrap();
        p.waiting.extend_from_slice(bytes);
        p.heap += heap;
        if p.waiting.len() < CHUNK_BYTES {
            return Ok(());
        }
        let full = std::mem::take(&mut p.waiting);
        drop(p);
        let chunk = self.file.add_bytes(&full)?;
        pile.lock().unwrap().chunks.push(chunk);
        Ok(())
    }

    /// Writes what is still waiting; returns the cells with features. Call it once, after the
    /// last [`Cells::add`] and before anything is read back.
    pub fn finish(&mut self) -> Result<Vec<Cell>> {
        let mut points = std::mem::take(self.points.get_mut().unwrap());
        self.flush(&mut points)?;
        *self.points.get_mut().unwrap() = points;
        let piles = std::mem::take(&mut self.piles);
        let mut piles = piles.into_iter().map(|p| p.into_inner().unwrap());
        let mut cells = Vec::new();
        for (z, last) in LEVELS {
            for (i, mut pile) in piles.by_ref().take(1 << (2 * z)).enumerate() {
                self.flush(&mut pile)?;
                if !pile.chunks.is_empty() {
                    cells.push(Cell {
                        z,
                        x: i as u32 & ((1 << z) - 1),
                        y: i as u32 >> z,
                        last,
                        heap: pile.heap,
                        chunks: pile.chunks,
                    });
                }
            }
        }
        Ok(cells)
    }

    fn flush(&self, pile: &mut Pile) -> Result<()> {
        let rest = std::mem::take(&mut pile.waiting);
        if !rest.is_empty() {
            pile.chunks.push(self.file.add_bytes(&rest)?);
        }
        Ok(())
    }

    /// A cell's features, each with its part of the geometry, in the order they are drawn:
    /// by layer and ID, those of other sources than OSM last.
    pub fn load(&self, cell: &Cell) -> Result<Vec<Feature>> {
        let parts: Vec<Vec<Feature>> = cell
            .chunks
            .par_iter()
            .map(|c| self.records(c))
            .collect::<Result<_>>()?;
        let mut features = Vec::with_capacity(parts.iter().map(Vec::len).sum());
        for p in parts {
            features.extend(p);
        }
        features.par_sort_unstable_by_key(|f| (f.id & 3 == 3, f.layer, f.id, f.class));
        Ok(features)
    }

    /// Calls `f` with the point features of the point layers, part by part, each feature once
    /// and in no particular order, with their kept tags.
    pub fn points(&self, mut f: impl FnMut(Vec<Feature>, HashMap<i64, Kept>)) -> Result<()> {
        for batch in self.points.lock().unwrap().chunks.chunks(POINT_CHUNKS) {
            let parts: Vec<Vec<(Feature, Kept)>> = batch
                .par_iter()
                .map(|c| self.records(c))
                .collect::<Result<_>>()?;
            let mut tags = HashMap::new();
            let mut features = Vec::with_capacity(parts.iter().map(Vec::len).sum());
            for (feature, kept) in parts.into_iter().flatten() {
                if !kept.is_empty() {
                    tags.insert(feature.id, kept);
                }
                features.push(feature);
            }
            f(features, tags);
        }
        Ok(())
    }

    fn records<T: serde::de::DeserializeOwned>(&self, c: &Chunk) -> Result<Vec<T>> {
        let bytes = self.file.get_bytes(c)?;
        let (mut rest, mut out) = (&bytes[..], Vec::new());
        while !rest.is_empty() {
            let (v, r) = postcard::take_from_bytes(rest).with_context(|| self.file.reading())?;
            out.push(v);
            rest = r;
        }
        Ok(out)
    }

    pub fn bytes(&self) -> u64 {
        self.file.bytes()
    }
}

/// Calls `put` with the part of `part` in each tile at zoom `to`, cutting it at every zoom on
/// the way there, as `walk` does.
fn descend(
    part: &Frag,
    (z, x, y): (u8, u32, u32),
    to: u8,
    put: &mut dyn FnMut(u32, u32, &Geometry) -> Result<()>,
) -> Result<()> {
    if z == to {
        return put(x, y, &part.geom);
    }
    for i in 0..4u32 {
        let (cx, cy) = (2 * x + (i & 1), 2 * y + (i >> 1));
        let rect = tile_rect(z + 1, cx, cy);
        if let Some(kid) = cut(part.f, &part.geom, part.bbox, &rect) {
            descend(&kid, (z + 1, cx, cy), to, put)?;
        }
    }
    Ok(())
}

//! Ways with their nodes' locations, joined on disk for a file too big for memory
//! (docs/dev/builder-memory-plan.md, M2). Holding every needed node's location takes 13 GiB
//! for North America, and reading them back from a file at random needs nearly as much cache.
//! So the join is by ranges of nodes:
//!
//! 1. The way pass gives the ways and their node references to [`Ways::add`], which writes
//!    them to two files and marks the nodes.
//! 2. [`Ways::locate`] reads the nodes in file order and fills a table for one range of them
//!    at a time. When a range is complete, all references are read again, and the locations of
//!    those in the range go to a third file: for each chunk of ways, one piece per range.
//! 3. [`Located::for_each`] or [`Located::in_order`] reads each chunk's ways, references and pieces. A reference's ID
//!    says which piece holds its location.
//!
//! Every file is read and written in long runs, so little depends on the file cache.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, RwLock};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use osmpbf::{Element, PrimitiveBlock};
use rayon::prelude::*;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::nodes::{NodeRanks, NodeSet, pack, unpack};
use super::{Kinds, Pbf};
use crate::geom::{self, Deltas, P};
use crate::mib;
use crate::spill::{Chunk, SpillFile, SpillPath};

/// Nodes in one range: a table of 3 GiB, which North America fills 5 times.
const RANGE_NODES: u64 = 400_000_000;
/// The location of a node that is not in the file: a corner of the world, where none is.
const MISSING: P = [0, 0];

/// A node reference with its location; `None` if the node is not in the file.
pub type Node = (i64, Option<P>);

/// Ways of type `W` and their node references, being written.
pub struct Ways<W> {
    ways: SpillFile,
    refs: SpillFile,
    locations: SpillFile,
    /// The `first`, the ways and the references of each [`Ways::add`].
    chunks: Mutex<Vec<(i64, Chunk, Chunk)>>,
    needed: NodeSet,
    range_nodes: u64,
    kind: PhantomData<fn() -> W>,
}

/// Ways whose nodes have been located.
pub struct Located<W> {
    ways: SpillFile,
    refs: SpillFile,
    locations: SpillFile,
    /// In order of their `first`.
    chunks: Vec<(Chunk, Chunk)>,
    /// The first node ID of each range.
    starts: Vec<i64>,
    /// `[range][chunk]`: the chunk's locations in the range.
    pieces: Vec<Vec<Chunk>>,
    kind: PhantomData<fn() -> W>,
}

impl<W: Serialize + DeserializeOwned> Ways<W> {
    /// `path`: the path of a spill file by its name.
    pub fn create(path: SpillPath) -> Result<Self> {
        Ok(Self {
            ways: SpillFile::create(&path("ways"))?,
            refs: SpillFile::create(&path("way-refs"))?,
            locations: SpillFile::create(&path("way-locations"))?,
            chunks: Mutex::default(),
            needed: NodeSet::new(),
            range_nodes: RANGE_NODES,
            kind: PhantomData,
        })
    }

    /// Adds a chunk of ways, such as those of one PBF block, with the node references of all
    /// of them. `first` is the ID of its first way, which puts the chunks in order.
    pub fn add(&self, first: i64, ways: &[W], refs: &[i64]) -> Result<()> {
        if ways.is_empty() {
            return Ok(());
        }
        let mut last = 0;
        let mut deltas = Vec::with_capacity(refs.len());
        for &id in refs {
            self.needed.insert(id)?;
            deltas.push(id - last);
            last = id;
        }
        let chunk = (first, self.ways.add(ways)?, self.refs.add(&deltas)?);
        self.chunks.lock().unwrap().push(chunk);
        Ok(())
    }

    /// Reads the nodes and joins their locations to the references. `f` sees every block with
    /// nodes once, and hands the location of each node, needed or not, to its argument, which
    /// returns whether a way needs it.
    pub fn locate(
        self,
        pbf: &Pbf,
        f: impl Fn(&PrimitiveBlock, &dyn Fn(i64, P) -> bool) -> Result<()> + Sync,
    ) -> Result<Located<W>> {
        let mut join = self.join();
        if pbf.sorted() {
            join.in_one_pass(pbf, f)?;
        } else {
            join.in_a_pass_per_range(pbf, f)?;
        }
        eprintln!(
            "    locations {:.0} MiB on disk, joined in {:.1} s",
            mib(join.out.locations.bytes()),
            join.seconds
        );
        Ok(join.out)
    }

    /// Ready to read the nodes.
    fn join(self) -> Join<W> {
        let mut chunks = self.chunks.into_inner().unwrap();
        chunks.sort_unstable_by_key(|c| c.0);
        let ranks = NodeRanks::new(self.needed);
        let ranges = ranks.ranges(self.range_nodes);
        let (starts, firsts): (Vec<i64>, Vec<u64>) = ranges.into_iter().unzip();
        let ends: Vec<u64> = firsts[1..].iter().copied().chain([ranks.len()]).collect();
        let longest = firsts.iter().zip(&ends).map(|(a, b)| b - a).max();
        let join = Join {
            table: (0..longest.unwrap_or(0))
                .map(|_| AtomicU64::new(0))
                .collect(),
            firsts,
            ends,
            at: 0,
            ranks,
            out: Located {
                ways: self.ways,
                refs: self.refs,
                locations: self.locations,
                chunks: chunks.into_iter().map(|c| (c.1, c.2)).collect(),
                starts,
                pieces: Vec::new(),
                kind: self.kind,
            },
            seconds: 0.0,
        };
        eprintln!(
            "    {} needed nodes in {} ranges; ways {:.0} MiB, references {:.0} MiB on disk",
            join.ranks.len(),
            join.ends.len(),
            mib(join.out.ways.bytes()),
            mib(join.out.refs.bytes())
        );
        join
    }
}

/// Where a node goes, by its rank.
enum Place {
    /// In the table: its range is the one being read.
    Stored,
    Earlier,
    Later,
}

struct Join<W> {
    ranks: NodeRanks,
    /// Each range's first rank and the one after its last.
    firsts: Vec<u64>,
    ends: Vec<u64>,
    /// The range being read.
    at: usize,
    /// The locations of the range being read, 0 for none yet.
    table: Vec<AtomicU64>,
    out: Located<W>,
    /// Time spent in [`Join::next`].
    seconds: f64,
}

impl<W> Join<W> {
    fn store(&self, rank: u64, p: P) -> Place {
        let k = self.at;
        if rank < self.firsts[k] {
            Place::Earlier
        } else if rank >= self.ends[k] {
            Place::Later
        } else {
            self.table[(rank - self.firsts[k]) as usize].store(pack(p), Relaxed);
            Place::Stored
        }
    }

    /// One pass over a sorted file: once a batch of blocks reaches past the range, all nodes
    /// of the range have been seen.
    fn in_one_pass(
        &mut self,
        pbf: &Pbf,
        f: impl Fn(&PrimitiveBlock, &dyn Fn(i64, P) -> bool) -> Result<()> + Sync,
    ) -> Result<()> {
        let unsorted = AtomicBool::new(false);
        // The pass's two closures share it: the first reads, between calls of the second.
        let join = RwLock::new(self);
        pbf.pass_in_order(
            "nodes",
            Kinds::NODES,
            |block| {
                let join = join.read().unwrap();
                let later = RefCell::new(Vec::new());
                f(block, &|id, p| {
                    let Some(rank) = join.ranks.rank(id) else {
                        return false;
                    };
                    match join.store(rank, p) {
                        Place::Stored => {}
                        Place::Earlier => unsorted.store(true, Relaxed),
                        Place::Later => later.borrow_mut().push((rank, p)),
                    }
                    true
                })?;
                Ok(later.into_inner())
            },
            |later| {
                ensure!(
                    !unsorted.load(Relaxed),
                    "{}: the header says it is sorted, but its nodes are not",
                    pbf.path().display()
                );
                let mut join = join.write().unwrap();
                let mut later: Vec<(u64, P)> = later.into_iter().flatten().collect();
                while !later.is_empty() {
                    join.next()?;
                    later.retain(|&(rank, p)| !matches!(join.store(rank, p), Place::Stored));
                }
                Ok(())
            },
        )?;
        let join = join.into_inner().unwrap();
        while join.out.pieces.len() < join.ends.len() {
            join.next()?;
        }
        Ok(())
    }

    /// A pass per range over a file in any order.
    fn in_a_pass_per_range(
        &mut self,
        pbf: &Pbf,
        f: impl Fn(&PrimitiveBlock, &dyn Fn(i64, P) -> bool) -> Result<()> + Sync,
    ) -> Result<()> {
        for k in 0..self.ends.len() {
            let store = |id, p| {
                let rank = self.ranks.rank(id);
                if let Some(rank) = rank {
                    self.store(rank, p);
                }
                rank.is_some()
            };
            pbf.pass(
                "nodes",
                Kinds::NODES,
                || (),
                |block, ()| match k {
                    0 => f(block, &store),
                    _ => {
                        locations(block, &store);
                        Ok(())
                    }
                },
            )?;
            self.next()?;
        }
        Ok(())
    }

    /// Joins the range that has been read, and goes on to the next.
    fn next(&mut self) -> Result<()> {
        let start = Instant::now();
        let k = self.at;
        let (first, end) = (self.firsts[k], self.ends[k]);
        let from = self.out.starts[k];
        let to = self.out.starts.get(k + 1).copied().unwrap_or(i64::MAX);
        let (out, ranks, table) = (&self.out, &self.ranks, &self.table);
        let pieces = out
            .chunks
            .par_iter()
            .map(|(_, refs)| {
                let mut piece = Vec::new();
                for id in out.ids(refs)? {
                    if (from..to).contains(&id) {
                        let rank = ranks.rank(id).context("a node was not marked")?;
                        piece.push(unpack(table[(rank - first) as usize].load(Relaxed)));
                    }
                }
                out.locations.add(&Deltas(piece))
            })
            .collect::<Result<_>>()?;
        self.out.pieces.push(pieces);
        self.table[..(end - first) as usize]
            .par_iter_mut()
            .for_each(|v| *v.get_mut() = 0);
        self.at += 1;
        self.seconds += start.elapsed().as_secs_f64();
        Ok(())
    }
}

impl<W> Located<W> {
    /// The node references of a chunk of ways.
    fn ids(&self, refs: &Chunk) -> Result<Vec<i64>> {
        let mut ids: Vec<i64> = self.refs.get(refs)?;
        let mut last = 0i64;
        for id in &mut ids {
            last = last.wrapping_add(*id);
            *id = last;
        }
        Ok(ids)
    }
}

impl<W: DeserializeOwned> Located<W> {
    /// `f` of each chunk of ways, in parallel, with the locations of the references of all of
    /// them; `None` for a node that is not in the file.
    pub fn for_each(&self, f: impl Fn(Vec<W>, Vec<Option<P>>) -> Result<()> + Sync) -> Result<()> {
        self.for_each_node(|ways, nodes| f(ways, nodes.into_iter().map(|n| n.1).collect()))
    }

    /// [`Located::for_each`] with the references' IDs too.
    pub fn for_each_node(&self, f: impl Fn(Vec<W>, Vec<Node>) -> Result<()> + Sync) -> Result<()> {
        let chunks = (0..self.chunks.len()).into_par_iter().with_max_len(1);
        chunks.try_for_each(|i| {
            let (ways, nodes) = self.load(i)?;
            f(ways, nodes)
        })
    }

    /// `f` of each chunk of ways, in parallel, with the ID and the location of each reference;
    /// `done` gets the results in the chunks' order, a few in memory at a time.
    pub fn in_order<T: Send>(
        &self,
        f: impl Fn(Vec<W>, Vec<Node>) -> Result<T> + Sync,
        mut done: impl FnMut(T) -> Result<()>,
    ) -> Result<()> {
        let all: Vec<usize> = (0..self.chunks.len()).collect();
        for batch in all.chunks(4 * rayon::current_num_threads()) {
            let out: Vec<T> = batch
                .par_iter()
                .map(|&i| {
                    let (ways, nodes) = self.load(i)?;
                    f(ways, nodes)
                })
                .collect::<Result<_>>()?;
            out.into_iter().try_for_each(&mut done)?;
        }
        Ok(())
    }

    /// Chunk `i`'s ways and its references with their locations.
    fn load(&self, i: usize) -> Result<(Vec<W>, Vec<Node>)> {
        let (ways, refs) = &self.chunks[i];
        let mut pieces = self
            .pieces
            .iter()
            .map(|range| Ok(self.locations.get::<Deltas>(&range[i])?.0.into_iter()))
            .collect::<Result<Vec<_>>>()?;
        let nodes = self
            .ids(refs)?
            .into_iter()
            .map(|id| {
                let k = self.starts.partition_point(|&s| s <= id) - 1;
                let p = pieces[k].next().with_context(|| self.locations.reading())?;
                Ok((id, Some(p).filter(|&p| p != MISSING)))
            })
            .collect::<Result<_>>()?;
        Ok((self.ways.get(ways)?, nodes))
    }
}

/// The locations of a block's nodes.
fn locations(block: &PrimitiveBlock, node: &dyn Fn(i64, P) -> bool) {
    for el in block.elements() {
        let (id, lat, lon) = match el {
            Element::DenseNode(n) => (n.id(), n.decimicro_lat(), n.decimicro_lon()),
            Element::Node(n) => (n.id(), n.decimicro_lat(), n.decimicro_lon()),
            _ => continue,
        };
        node(id, geom::project_e7(lat, lon));
    }
}

#[cfg(test)]
impl<W> Ways<W> {
    /// With ranges of at most `n` nodes, but no less than a page of the node set.
    pub fn with_ranges(self, n: u64) -> Self {
        Self {
            range_nodes: n,
            ..self
        }
    }
}

#[cfg(test)]
impl<W: Serialize + DeserializeOwned> Ways<W> {
    /// [`Ways::locate`] without a file, with the nodes' locations from `at`.
    pub fn locate_with(self, at: impl Fn(i64) -> P) -> Result<Located<W>> {
        let mut join = self.join();
        assert_eq!(join.ends.len(), 1, "one range");
        for (_, refs) in &join.out.chunks {
            for id in join.out.ids(refs)? {
                join.store(join.ranks.rank(id).unwrap(), at(id));
            }
        }
        join.next()?;
        Ok(join.out)
    }
}

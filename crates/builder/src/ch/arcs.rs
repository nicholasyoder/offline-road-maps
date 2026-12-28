//! The lists of arcs of the graph being contracted, and those of the nodes that are done.
//!
//! A vector per node would take 24 bytes besides its arcs, and leave the allocator with
//! millions of small holes. So the lists of [`BLOCK`] nodes at a time share one vector: a
//! list that grows moves to its end, and the vector is packed again once a quarter of it is
//! unused. A contracted node's list is final, and goes to disk ([`Done`]).

use anyhow::Result;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::{Arc, ChCsr, ChEdge, IN, OUT, SHORTCUT};
use crate::ch::AVOID;
use crate::spill::{Chunk, SpillFile, SpillPath};

/// Nodes per [`Block`].
pub const BLOCK: usize = 1 << 14;

/// The lists of consecutive nodes.
#[derive(Default)]
pub struct Block {
    arcs: Vec<Arc>,
    /// Per node, where its list starts and its length.
    lists: Vec<(u32, u32)>,
    /// Arcs in no list.
    unused: usize,
}

impl Block {
    fn push(&mut self, list: &[Arc]) {
        self.lists.push((self.arcs.len() as u32, list.len() as u32));
        self.arcs.extend_from_slice(list);
    }

    /// The list of the block's node `i`.
    pub fn at(&self, i: usize) -> &[Arc] {
        let (start, len) = self.lists[i];
        &self.arcs[start as usize..(start + len) as usize]
    }

    /// Replaces it.
    pub fn set(&mut self, i: usize, list: &[Arc]) {
        let (start, len) = &mut self.lists[i];
        self.unused += *len as usize;
        if list.len() > *len as usize {
            // Growing by doubling would waste more than the moved lists do.
            if self.arcs.capacity() - self.arcs.len() < list.len() {
                self.arcs.reserve_exact(self.arcs.len() / 16 + list.len());
            }
            *start = self.arcs.len() as u32;
            self.arcs.extend_from_slice(list);
        } else {
            self.arcs[*start as usize..][..list.len()].copy_from_slice(list);
            self.unused -= list.len();
        }
        *len = list.len() as u32;
    }

    /// Packs the lists if enough is unused.
    pub fn tidy(&mut self) {
        if self.unused <= 256.max(self.arcs.len() / 4) {
            return;
        }
        let mut arcs = Vec::with_capacity(self.arcs.len() - self.unused);
        for (start, len) in &mut self.lists {
            let at = arcs.len() as u32;
            arcs.extend_from_slice(&self.arcs[*start as usize..(*start + *len) as usize]);
            *start = at;
        }
        self.arcs = arcs;
        self.unused = 0;
    }
}

/// Every node's list.
pub struct Lists {
    pub blocks: Vec<Block>,
}

impl Lists {
    /// The lists of `n` nodes; `f` puts a node's in the vector it is given, which is empty.
    pub fn new(n: usize, f: impl Fn(u32, &mut Vec<Arc>) + Sync) -> Self {
        let blocks = (0..n.div_ceil(BLOCK))
            .into_par_iter()
            .map(|b| {
                let nodes = b * BLOCK..((b + 1) * BLOCK).min(n);
                let mut block = Block::default();
                let mut list = Vec::new();
                for v in nodes {
                    list.clear();
                    f(v as u32, &mut list);
                    block.push(&list);
                }
                block.arcs.shrink_to_fit();
                block.lists.shrink_to_fit();
                block
            })
            .collect();
        Self { blocks }
    }

    pub fn at(&self, v: u32) -> &[Arc] {
        self.blocks[v as usize / BLOCK].at(v as usize % BLOCK)
    }

    /// Arcs in all lists.
    pub fn arcs(&self) -> u64 {
        let used = |b: &Block| (b.arcs.len() - b.unused) as u64;
        self.blocks.iter().map(used).sum()
    }
}

/// Contracted nodes in one chunk of [`Done`].
const NODES: usize = 1 << 13;

/// Contracted nodes, each with the length of its list, and their lists one after another.
#[derive(Default, Serialize, Deserialize)]
struct Nodes {
    nodes: Vec<(u32, u32)>,
    arcs: Vec<Arc>,
}

/// The contracted nodes' lists, on disk: their arcs to the nodes contracted after them.
pub struct Done {
    file: SpillFile,
    chunks: Vec<Chunk>,
    /// Not on disk yet.
    rest: Nodes,
}

impl Done {
    pub fn create(path: SpillPath) -> Result<Self> {
        Ok(Self {
            file: SpillFile::create(&path("contracted"))?,
            chunks: Vec::new(),
            rest: Nodes::default(),
        })
    }

    /// Adds the lists of `nodes`, which are final.
    pub fn add(&mut self, lists: &Lists, nodes: &[u32]) -> Result<()> {
        let gather = |nodes: &[u32], out: &mut Nodes| {
            for &v in nodes {
                let list = lists.at(v);
                out.nodes.push((v, list.len() as u32));
                out.arcs.extend_from_slice(list);
            }
        };
        // An early round contracts millions of nodes: each chunk is written as it is gathered.
        let (whole, few) = nodes.as_chunks::<NODES>();
        // The late rounds contract a few nodes each.
        gather(few, &mut self.rest);
        let chunks: Vec<Chunk> = whole
            .par_iter()
            .map(|nodes| {
                let mut out = Nodes::default();
                gather(nodes, &mut out);
                self.file.add(&out)
            })
            .collect::<Result<_>>()?;
        self.chunks.extend(chunks);
        if self.rest.nodes.len() >= NODES {
            self.write_rest()?;
        }
        Ok(())
    }

    fn write_rest(&mut self) -> Result<()> {
        let rest = std::mem::take(&mut self.rest);
        self.chunks.push(self.file.add(&rest)?);
        Ok(())
    }

    /// The up and down edges of the hierarchy of `n` nodes.
    pub fn hierarchy(mut self, n: usize) -> Result<(ChCsr, ChCsr)> {
        self.write_rest()?;
        let mut csrs = [OUT, IN].map(|dir| {
            let first = vec![0u32; n + 1];
            let edges = Vec::new();
            (dir, ChCsr { first, edges })
        });
        // Where each node's edges start, then the edges, each at its node's place.
        self.for_each(|v, list| {
            for (dir, csr) in &mut csrs {
                let edges = list.iter().filter(|a| a.bits & *dir != 0).count();
                csr.first[v as usize + 1] = edges as u32;
            }
        })?;
        let blank = ChEdge {
            other: 0,
            weight: 0,
            mid: 0,
            flags: 0,
        };
        for (_, csr) in &mut csrs {
            for i in 0..n {
                csr.first[i + 1] += csr.first[i];
            }
            csr.edges = vec![blank; csr.first[n] as usize];
        }
        self.for_each(|v, list| {
            for (dir, csr) in &mut csrs {
                let edges = &mut csr.edges[csr.first[v as usize] as usize..];
                let arcs = list.iter().filter(|a| a.bits & *dir != 0);
                for (e, a) in edges.iter_mut().zip(arcs) {
                    *e = ChEdge {
                        other: a.other,
                        weight: a.weight,
                        mid: a.mid,
                        flags: a.bits & (AVOID | SHORTCUT),
                    };
                }
            }
        })?;
        let [(_, up), (_, down)] = csrs;
        Ok((up, down))
    }

    /// `f` of each node and its list, in the order they were added.
    fn for_each(&self, mut f: impl FnMut(u32, &[Arc])) -> Result<()> {
        for batch in self.chunks.chunks(4 * rayon::current_num_threads()) {
            let parts: Vec<Nodes> = batch
                .par_iter()
                .map(|c| self.file.get(c))
                .collect::<Result<_>>()?;
            for p in parts {
                let mut arcs = &p.arcs[..];
                for (v, len) in p.nodes {
                    let (list, rest) = arcs.split_at(len as usize);
                    f(v, list);
                    arcs = rest;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arc(n: u32) -> Arc {
        Arc {
            other: n,
            weight: n * 3,
            mid: n / 2,
            bits: if n.is_multiple_of(3) { IN } else { OUT },
        }
    }

    /// Lists replaced by shorter and longer ones, over more than one block, are those of
    /// plain vectors, and little space stays unused.
    #[test]
    fn lists_are_kept_through_changes() {
        let n = BLOCK + 100;
        let start = |v: u32| (0..v % 5).map(|i| arc(v + i)).collect::<Vec<_>>();
        let mut lists = Lists::new(n, |v, out| out.extend(start(v)));
        let mut want: Vec<Vec<Arc>> = (0..n as u32).map(start).collect();
        for round in 0..20u32 {
            for v in (round as usize % 7..n).step_by(7) {
                let new: Vec<Arc> = (0..(v as u32 * 31 + round * 17) % 9).map(arc).collect();
                lists.blocks[v / BLOCK].set(v % BLOCK, &new);
                want[v] = new;
            }
            for b in &mut lists.blocks {
                b.tidy();
                assert!(b.unused <= 256.max(b.arcs.len() / 4));
            }
            for (v, want) in want.iter().enumerate() {
                assert_eq!(lists.at(v as u32), want, "node {v}");
            }
            assert_eq!(lists.arcs() as usize, want.concat().len());
        }
    }

    /// Nodes added in big and small batches come back as one hierarchy.
    #[test]
    fn contracted_nodes_come_back() {
        let n = 2 * NODES + 50;
        let lists = Lists::new(n, |v, out| out.extend((0..v % 6).map(|i| arc(v + i))));
        let dir = tempfile::tempdir().unwrap();
        let mut done = Done::create(&|what: &str| dir.path().join(what)).unwrap();
        let nodes: Vec<u32> = (0..n as u32).rev().collect();
        let (a, b) = nodes.split_at(NODES + 7);
        done.add(&lists, a).unwrap();
        for few in b.chunks(100) {
            done.add(&lists, few).unwrap();
        }
        assert!(done.chunks.len() >= 2);
        let (up, down) = done.hierarchy(n).unwrap();
        for v in 0..n as u32 {
            let edges = |dir: u8| lists.at(v).iter().filter(move |a| a.bits & dir != 0);
            let others = |c: &ChCsr| c.at(v).iter().map(|e| e.other).collect::<Vec<_>>();
            assert_eq!(others(&up), edges(OUT).map(|a| a.other).collect::<Vec<_>>());
            assert_eq!(
                others(&down),
                edges(IN).map(|a| a.other).collect::<Vec<_>>()
            );
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

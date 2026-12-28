//! Queries over the hierarchy (phase 3 step 3.4): a bidirectional search with
//! stall-on-demand, from any number of start and end nodes each with a distance already
//! driven, and the unpacking of its hierarchy edges to segment directions. The same search
//! run on past the quickest route ([`Routing::explore`]) finds alternatives' via nodes
//! (phase 4 step 4.2).
//!
//! The forward search follows up edges from the starts, the backward one down edges from
//! the ends; each settles the side with the smaller distance next and both stop once that
//! is no less than the best route met. A node is **stalled**, its edges not followed, when
//! an edge into it from a higher node the same side has reached gives it a shorter
//! distance: then the search reached it the wrong way round, and the shortest route to it
//! runs through that higher node.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::io;

use super::{AVOID, ChEdge, Path, Routing, SHORTCUT};
use crate::varint::invalid;

/// How often a search or a leg's assembly asks whether to stop: in nodes settled, or in
/// pieces.
pub(super) const STOP_EVERY: usize = 64;

/// How deep shortcuts may nest when unpacked. North America's hierarchy is 245 levels deep
/// (phase 5 audit, R2).
const MAX_UNPACK_DEPTH: u32 = 1000;

/// The error a search stopped by its caller returns, so `?` carries it out.
pub(super) fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "route stopped")
}

/// A node where a search starts or ends, and the weight already driven to reach it (or
/// still to drive from it).
pub type Seed = (u32, u32);

/// A hasher for node IDs: one multiply, enough for keys that are already well spread.
#[derive(Default)]
struct NodeHasher(u64);

impl Hasher for NodeHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 << 8 | u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.0 = u64::from(n).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

/// What a side knows of a node: its distance, the node before it (`u32::MAX` at a seed)
/// and the hierarchy edge between them.
#[derive(Clone, Copy)]
struct Label {
    d: u32,
    from: u32,
    edge: ChEdge,
}

pub(super) struct Side {
    dist: HashMap<u32, Label, BuildHasherDefault<NodeHasher>>,
    heap: BinaryHeap<Reverse<(u32, u32)>>,
}

impl Side {
    pub(super) fn new(seeds: &[Seed]) -> Self {
        let mut s = Side {
            dist: HashMap::default(),
            heap: BinaryHeap::new(),
        };
        let none = ChEdge {
            other: u32::MAX,
            weight: 0,
            flags: 0,
            mid: 0,
        };
        for &(v, d) in seeds {
            if s.dist.get(&v).is_none_or(|l| d < l.d) {
                s.dist.insert(
                    v,
                    Label {
                        d,
                        from: u32::MAX,
                        edge: none,
                    },
                );
                s.heap.push(Reverse((d, v)));
            }
        }
        s
    }

    fn min(&self) -> u32 {
        self.heap.peek().map_or(u32::MAX, |Reverse((d, _))| *d)
    }

    pub(super) fn dist(&self, v: u32) -> Option<u32> {
        self.dist.get(&v).map(|l| l.d)
    }

    /// The hierarchy edges from the seed to `v`, seed first, and the seed node.
    pub(super) fn trace(&self, mut v: u32) -> (Vec<(u32, u32, ChEdge)>, u32) {
        let mut out = Vec::new();
        loop {
            let l = self.dist[&v];
            if l.from == u32::MAX {
                out.reverse();
                return (out, v);
            }
            out.push((l.from, v, l.edge));
            v = l.from;
        }
    }
}

/// What [`Routing::explore`] leaves: both sides' labels, the nodes each settled in order
/// (forward, backward), and the quickest route met, through `meet`.
pub(super) struct Explored {
    pub f: Side,
    pub b: Side,
    pub settled: [Vec<u32>; 2],
    pub best: u32,
    pub meet: u32,
}

/// The index of the seed at node `v` that a search started from: the one with the least
/// weight, as [`Side::new`] kept.
pub(super) fn seed_index(seeds: &[Seed], v: u32) -> usize {
    (0..seeds.len())
        .filter(|&i| seeds[i].0 == v)
        .min_by_key(|&i| seeds[i].1)
        .expect("a seed at the route's end")
}

impl Routing {
    /// The shortest route from node `s` to node `t` on edges without the flags in
    /// `avoid`, unpacked to segment directions; `None` if there is none.
    pub fn shortest(&self, s: u32, t: u32, avoid: u8) -> io::Result<Option<Path>> {
        self.search(&[(s, 0)], &[(t, 0)], avoid)
    }

    /// The shortest route from any of `sources` to any of `targets`, counting each seed's
    /// weight, on edges without the flags in `avoid`.
    pub fn search(
        &self,
        sources: &[Seed],
        targets: &[Seed],
        avoid: u8,
    ) -> io::Result<Option<Path>> {
        self.search_until(sources, targets, avoid, &|| false)
    }

    /// [`Self::search`], giving up with [`stopped`] once `stop` returns true; it is asked
    /// every [`STOP_EVERY`] nodes settled.
    pub(super) fn search_until(
        &self,
        sources: &[Seed],
        targets: &[Seed],
        avoid: u8,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Option<Path>> {
        let (mut f, mut b) = (Side::new(sources), Side::new(targets));
        let (mut best, mut meet, mut settled) = (u32::MAX, u32::MAX, 0);
        loop {
            let forward = f.min() <= b.min();
            let (side, other) = match forward {
                true => (&mut f, &b),
                false => (&mut b, &f),
            };
            // The other side's next is no nearer, so neither can improve on `best`.
            if side.min() >= best {
                break;
            }
            let Some(Reverse((d, u))) = side.heap.pop() else {
                break;
            };
            if side.dist[&u].d < d {
                continue;
            }
            settled += 1;
            if settled % STOP_EVERY == 0 && stop() {
                return Err(stopped());
            }
            if let Some(o) = other.dist(u)
                && d.saturating_add(o) < best
            {
                (best, meet) = (d.saturating_add(o), u);
            }
            let node = self.node(u)?;
            let (out, into) = match forward {
                true => (node.up(), node.down()),
                false => (node.down(), node.up()),
            };
            let stalled = into.iter().any(|e| {
                e.flags & avoid == 0
                    && side
                        .dist(e.other)
                        .is_some_and(|w| w.saturating_add(e.weight) < d)
            });
            if stalled {
                continue;
            }
            for e in out {
                if e.flags & avoid != 0 {
                    continue;
                }
                let nd = d.saturating_add(e.weight);
                let better = side.dist.get(&e.other).is_none_or(|l| nd < l.d);
                if better {
                    side.dist.insert(
                        e.other,
                        Label {
                            d: nd,
                            from: u,
                            edge: *e,
                        },
                    );
                    side.heap.push(Reverse((nd, e.other)));
                }
            }
        }
        if best == u32::MAX {
            return Ok(None);
        }
        // Up from the start to the meeting node, then down to the end.
        let (mut steps, s) = f.trace(meet);
        let (down, t) = b.trace(meet);
        steps.extend(down.into_iter().rev().map(|(to, from, e)| (from, to, e)));
        let mut legs = Vec::new();
        for (from, to, e) in steps {
            self.unpack(from, to, &e, &mut legs)?;
        }
        Ok(Some(Path {
            weight: best,
            legs,
            settled,
            source: seed_index(sources, s),
            target: seed_index(targets, t),
        }))
    }

    /// Every node a search up the hierarchy from `seeds` settles and does not stall, with
    /// its distance: forward along up edges, or backward along down edges, with no end.
    /// Stopped by `stop` with [`stopped`]. Returns the nodes settled.
    pub(super) fn upward(
        &self,
        seeds: &[Seed],
        forward: bool,
        avoid: u8,
        stop: &dyn Fn() -> bool,
        visit: &mut dyn FnMut(u32, u32),
    ) -> io::Result<usize> {
        let mut side = Side::new(seeds);
        let mut settled = 0;
        while let Some(Reverse((d, u))) = side.heap.pop() {
            if side.dist[&u].d < d {
                continue;
            }
            settled += 1;
            if settled % STOP_EVERY == 0 && stop() {
                return Err(stopped());
            }
            let node = self.node(u)?;
            let (out, into) = match forward {
                true => (node.up(), node.down()),
                false => (node.down(), node.up()),
            };
            let stalled = into.iter().any(|e| {
                e.flags & avoid == 0
                    && side
                        .dist(e.other)
                        .is_some_and(|w| w.saturating_add(e.weight) < d)
            });
            if stalled {
                continue;
            }
            visit(u, d);
            for e in out.iter().filter(|e| e.flags & avoid == 0) {
                let nd = d.saturating_add(e.weight);
                if side.dist.get(&e.other).is_none_or(|l| nd < l.d) {
                    side.dist.insert(
                        e.other,
                        Label {
                            d: nd,
                            from: u,
                            edge: *e,
                        },
                    );
                    side.heap.push(Reverse((nd, e.other)));
                }
            }
        }
        Ok(settled)
    }

    /// Both sides of a search from `sources` to `targets` run on past the quickest route
    /// until neither has a node left within `limit(best)` (phase 4 step 4.2), for the
    /// alternatives' via nodes. Without `stall`, no node is stalled. Stopped by `stop` with
    /// [`stopped`].
    pub(super) fn explore(
        &self,
        sources: &[Seed],
        targets: &[Seed],
        avoid: u8,
        stall: bool,
        limit: &dyn Fn(u32) -> u32,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Explored> {
        let mut x = Explored {
            f: Side::new(sources),
            b: Side::new(targets),
            settled: [Vec::new(), Vec::new()],
            best: u32::MAX,
            meet: u32::MAX,
        };
        let mut n = 0;
        loop {
            let forward = x.f.min() <= x.b.min();
            let (side, other, list) = match forward {
                true => (&mut x.f, &x.b, &mut x.settled[0]),
                false => (&mut x.b, &x.f, &mut x.settled[1]),
            };
            if x.best != u32::MAX && side.min() > limit(x.best) {
                break;
            }
            let Some(Reverse((d, u))) = side.heap.pop() else {
                break;
            };
            if side.dist[&u].d < d {
                continue;
            }
            n += 1;
            if n % STOP_EVERY == 0 && stop() {
                return Err(stopped());
            }
            list.push(u);
            if let Some(o) = other.dist(u)
                && d.saturating_add(o) < x.best
            {
                (x.best, x.meet) = (d.saturating_add(o), u);
            }
            let node = self.node(u)?;
            let (out, into) = match forward {
                true => (node.up(), node.down()),
                false => (node.down(), node.up()),
            };
            let stalled = stall
                && into.iter().any(|e| {
                    e.flags & avoid == 0
                        && side
                            .dist(e.other)
                            .is_some_and(|w| w.saturating_add(e.weight) < d)
                });
            if stalled {
                continue;
            }
            for e in out.iter().filter(|e| e.flags & avoid == 0) {
                let nd = d.saturating_add(e.weight);
                if side.dist.get(&e.other).is_none_or(|l| nd < l.d) {
                    side.dist.insert(
                        e.other,
                        Label {
                            d: nd,
                            from: u,
                            edge: *e,
                        },
                    );
                    side.heap.push(Reverse((nd, e.other)));
                }
            }
        }
        Ok(x)
    }

    /// Appends the segment directions of `e`, a hierarchy edge from `a` to `b`.
    pub fn unpack(&self, a: u32, b: u32, e: &ChEdge, out: &mut Vec<u32>) -> io::Result<()> {
        self.unpack_each(a, b, e, &mut |_, _, base| out.push(base.mid))
    }

    /// Calls `f` with each base edge of `e`, a hierarchy edge from `a` to `b`, in order:
    /// its end nodes and itself.
    pub(super) fn unpack_each(
        &self,
        a: u32,
        b: u32,
        e: &ChEdge,
        f: &mut dyn FnMut(u32, u32, &ChEdge),
    ) -> io::Result<()> {
        self.unpack_at(a, b, e, f, 0)
    }

    /// [`Self::unpack_each`] for a shortcut `depth` levels down.
    fn unpack_at(
        &self,
        a: u32,
        b: u32,
        e: &ChEdge,
        f: &mut dyn FnMut(u32, u32, &ChEdge),
        depth: u32,
    ) -> io::Result<()> {
        let m = e.mid;
        if e.flags & SHORTCUT == 0 {
            f(a, b, e);
            return Ok(());
        }
        // A damaged `RCHE` can make a shortcut its own half; running out of stack would end
        // the app, unwinding or not.
        if depth >= MAX_UNPACK_DEPTH {
            return Err(invalid(format!(
                "shortcut {a} -> {b} is nested more than {MAX_UNPACK_DEPTH} deep"
            )));
        }
        // The middle node is below both ends: `a` to it is one of its down edges, it to `b`
        // one of its up edges, with this weight and flags between them.
        let node = self.node(m)?;
        for d in node.down().iter().filter(|d| d.other == a) {
            for u in node.up().iter().filter(|u| u.other == b) {
                if d.weight.checked_add(u.weight) == Some(e.weight)
                    && (d.flags | u.flags) & AVOID == e.flags & AVOID
                {
                    self.unpack_at(a, m, d, f, depth + 1)?;
                    return self.unpack_at(m, b, u, f, depth + 1);
                }
            }
        }
        Err(invalid(format!(
            "shortcut {a} -> {b} through {m} has no halves"
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::pack::{Info, Pack, Writer};
    use crate::route::{Header, RCHE, RCPY, RGEO, RGRD, RHDR, RJCT, RNAM, TURNED};
    use crate::varint::{put, zigzag};

    /// Nodes 0 to 2 with the shortcut 0 → 2 through 1, whose half 0 → 1 is a shortcut
    /// through 1 again (1 → 1 weighs nothing): a damaged `RCHE` that never bottoms out.
    fn looping(dir: &std::path::Path) -> Routing {
        let mut block = Vec::new();
        // Node 0 has no edges, 1 two up and one down, 2 none.
        for head in [TURNED, 2 << 2, 1, TURNED] {
            put(&mut block, head);
        }
        // The down edge has no twin: `target`, `kind`, `weight` and `mid` of three edges.
        put(&mut block, 0);
        for target in [1, -1, -1] {
            put(&mut block, zigzag(target));
        }
        block.extend([1 << 3, 0, 1 << 3 | SHORTCUT, 5, 5]);
        for mid in [0, 0, 0] {
            put(&mut block, zigzag(mid));
        }
        let block = crate::zframe::block_compressor(3, &[])
            .unwrap()
            .compress(&block)
            .unwrap();
        let at = crate::blocked::FIXED as u32 + 8;
        let index = [at, at + block.len() as u32].map(u32::to_le_bytes).concat();
        let mut rche = crate::blocked::head(3, 1, at, &[], &index);
        rche.extend_from_slice(&block);
        let header = Header {
            nodes: 3,
            edges: 3,
            block_nodes: 4,
            ..Header::default()
        };
        let mut w = Writer::create(dir, "t", 1 << 20).unwrap();
        w.section(RHDR, &header.encode().unwrap()).unwrap();
        w.section(RCHE, &rche).unwrap();
        for id in [RGEO, RNAM, RGRD, RCPY, RJCT] {
            let empty = crate::blocked::section(0, &[], &[]).unwrap();
            w.section(id, &empty).unwrap();
        }
        let info = Info {
            pack_id: [1; 16],
            bbox: [0, 0, 1, 1],
            build_time: 0,
            name: "T".into(),
            snapshot: String::new(),
        };
        let first = w.finish(&info).unwrap().remove(0);
        Routing::open(Arc::new(Pack::open(&first).unwrap()))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_shortcut_that_is_its_own_half_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let r = looping(dir.path());
        let e = ChEdge {
            other: 2,
            weight: 10,
            flags: SHORTCUT,
            mid: 1,
        };
        // Before the depth limit, this ran out of stack.
        let err = r.unpack(0, 2, &e, &mut Vec::new()).unwrap_err();
        assert!(
            err.to_string().contains("nested more than 1000 deep"),
            "{err}"
        );
    }
}

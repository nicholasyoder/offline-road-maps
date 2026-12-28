//! Geometry in Web Mercator world coordinates: clipping, simplification and multipolygon
//! ring assembly. The projection is `omp_core::geo`'s, re-exported here.

use std::collections::HashMap;

use omp_core::geo;
pub use omp_core::geo::{P, metres_per_unit, project, project_e7, unproject};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BBox {
    pub min: P,
    pub max: P,
}

impl BBox {
    pub fn of(points: impl IntoIterator<Item = P>) -> Self {
        let mut b = BBox {
            min: [u32::MAX; 2],
            max: [0; 2],
        };
        for p in points {
            b.min = [b.min[0].min(p[0]), b.min[1].min(p[1])];
            b.max = [b.max[0].max(p[0]), b.max[1].max(p[1])];
        }
        b
    }
}

/// For spill files: points as the differences from one to the next, most of them small.
#[derive(Debug, PartialEq, Eq)]
pub struct Deltas(pub Vec<P>);

struct DeltasOf<'a>(&'a [P]);

impl Serialize for DeltasOf<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut last: P = [0, 0];
        s.collect_seq(self.0.iter().map(|&p| {
            let d = [0, 1].map(|i| p[i].wrapping_sub(last[i]) as i32);
            last = p;
            d
        }))
    }
}

impl Serialize for Deltas {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        DeltasOf(&self.0).serialize(s)
    }
}

impl<'de> Deserialize<'de> for Deltas {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut last: P = [0, 0];
        let deltas = Vec::<[i32; 2]>::deserialize(d)?;
        Ok(Deltas(
            deltas
                .into_iter()
                .map(|d| {
                    last = [0, 1].map(|i| last[i].wrapping_add(d[i] as u32));
                    last
                })
                .collect(),
        ))
    }
}

/// The parts of a [`Geometry`] as [`Deltas`].
mod parts {
    use super::*;

    pub fn serialize<S: Serializer>(v: &[Vec<P>], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter().map(|p| DeltasOf(p)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<P>>, D::Error> {
        let v = Vec::<Deltas>::deserialize(d)?;
        Ok(v.into_iter().map(|p| p.0).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Geometry {
    Point(P),
    #[serde(with = "parts")]
    Lines(Vec<Vec<P>>),
    /// Rings with outer rings clockwise on screen (positive [`ring_area`]) and holes
    /// counter-clockwise, as in MVT.
    #[serde(with = "parts")]
    Polygon(Vec<Vec<P>>),
}

impl Geometry {
    pub fn bbox(&self) -> BBox {
        match self {
            Geometry::Point(p) => BBox { min: *p, max: *p },
            Geometry::Lines(parts) | Geometry::Polygon(parts) => {
                BBox::of(parts.iter().flatten().copied())
            }
        }
    }
}

/// A clip rectangle in world units, `[min_x, min_y, max_x, max_y]`, may extend past the world.
pub type Rect = [i64; 4];

pub fn bbox_inside(b: &BBox, r: &Rect) -> bool {
    i64::from(b.min[0]) >= r[0]
        && i64::from(b.min[1]) >= r[1]
        && i64::from(b.max[0]) <= r[2]
        && i64::from(b.max[1]) <= r[3]
}

pub fn bbox_overlaps(b: &BBox, r: &Rect) -> bool {
    i64::from(b.max[0]) >= r[0]
        && i64::from(b.max[1]) >= r[1]
        && i64::from(b.min[0]) <= r[2]
        && i64::from(b.min[1]) <= r[3]
}

fn clamp_p(x: f64, y: f64) -> P {
    let c = |v: f64| v.round().clamp(0.0, f64::from(u32::MAX)) as u32;
    [c(x), c(y)]
}

/// Clips `g` to `r`. Returns `None` when nothing is left.
pub fn clip(g: &Geometry, r: &Rect) -> Option<Geometry> {
    match g {
        Geometry::Point(p) => {
            bbox_inside(&BBox { min: *p, max: *p }, r).then_some(Geometry::Point(*p))
        }
        Geometry::Lines(parts) => {
            let out: Vec<Vec<P>> = parts.iter().flat_map(|l| clip_line(l, r)).collect();
            (!out.is_empty()).then_some(Geometry::Lines(out))
        }
        Geometry::Polygon(rings) => {
            let out: Vec<Vec<P>> = rings
                .iter()
                .map(|ring| clip_ring(ring, r))
                .filter(|ring| ring.len() >= 3)
                .collect();
            // A polygon that lost all its outer rings is only holes; drop it.
            let has_outer = out.iter().any(|ring| ring_area(ring) > 0.0);
            has_outer.then_some(Geometry::Polygon(out))
        }
    }
}

/// Liang–Barsky per segment; a line leaving and re-entering the rectangle becomes several parts.
fn clip_line(line: &[P], r: &Rect) -> Vec<Vec<P>> {
    let (x0, y0, x1, y1) = (r[0] as f64, r[1] as f64, r[2] as f64, r[3] as f64);
    let mut parts = Vec::new();
    let mut cur: Vec<P> = Vec::new();
    for w in line.windows(2) {
        let (ax, ay) = (f64::from(w[0][0]), f64::from(w[0][1]));
        let (bx, by) = (f64::from(w[1][0]), f64::from(w[1][1]));
        let (dx, dy) = (bx - ax, by - ay);
        let (mut t0, mut t1) = (0.0f64, 1.0f64);
        let mut visible = true;
        for (p, q) in [(-dx, ax - x0), (dx, x1 - ax), (-dy, ay - y0), (dy, y1 - ay)] {
            if p == 0.0 {
                if q < 0.0 {
                    visible = false;
                    break;
                }
            } else {
                let t = q / p;
                if p < 0.0 {
                    t0 = t0.max(t);
                } else {
                    t1 = t1.min(t);
                }
                if t0 > t1 {
                    visible = false;
                    break;
                }
            }
        }
        if !visible {
            if cur.len() >= 2 {
                parts.push(std::mem::take(&mut cur));
            }
            cur.clear();
            continue;
        }
        let a = clamp_p(ax + t0 * dx, ay + t0 * dy);
        let b = clamp_p(ax + t1 * dx, ay + t1 * dy);
        if cur.last() != Some(&a) {
            if cur.len() >= 2 {
                parts.push(std::mem::take(&mut cur));
            }
            cur.clear();
            cur.push(a);
        }
        cur.push(b);
        if t1 < 1.0 {
            parts.push(std::mem::take(&mut cur));
        }
    }
    if cur.len() >= 2 {
        parts.push(cur);
    }
    parts
}

/// Sutherland–Hodgman. Rings are implicitly closed (the last point is not repeated).
fn clip_ring(ring: &[P], r: &Rect) -> Vec<P> {
    let mut pts: Vec<[f64; 2]> = ring
        .iter()
        .map(|p| [f64::from(p[0]), f64::from(p[1])])
        .collect();
    let edges: [(usize, f64, bool); 4] = [
        (0, r[0] as f64, true),
        (0, r[2] as f64, false),
        (1, r[1] as f64, true),
        (1, r[3] as f64, false),
    ];
    for (axis, v, is_min) in edges {
        if pts.is_empty() {
            break;
        }
        let inside = |p: &[f64; 2]| if is_min { p[axis] >= v } else { p[axis] <= v };
        let mut out = Vec::with_capacity(pts.len() + 4);
        let mut prev = *pts.last().unwrap();
        for &p in &pts {
            match (inside(&prev), inside(&p)) {
                (true, true) => out.push(p),
                (true, false) => out.push(intersect(prev, p, axis, v)),
                (false, true) => {
                    out.push(intersect(prev, p, axis, v));
                    out.push(p);
                }
                (false, false) => {}
            }
            prev = p;
        }
        pts = out;
    }
    let mut res: Vec<P> = Vec::with_capacity(pts.len());
    for p in pts {
        let q = clamp_p(p[0], p[1]);
        if res.last() != Some(&q) {
            res.push(q);
        }
    }
    if res.len() > 1 && res.first() == res.last() {
        res.pop();
    }
    res
}

fn intersect(a: [f64; 2], b: [f64; 2], axis: usize, v: f64) -> [f64; 2] {
    let t = (v - a[axis]) / (b[axis] - a[axis]);
    let mut p = [a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])];
    p[axis] = v;
    p
}

/// Shoelace area; positive for clockwise on screen (y down), as MVT defines exterior rings.
pub fn ring_area<T: Copy + Into<f64>>(ring: &[[T; 2]]) -> f64 {
    let n = ring.len();
    let mut s = 0.0;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        s += a[0].into() * b[1].into() - b[0].into() * a[1].into();
    }
    s / 2.0
}

/// Whether the rings, each an axis-aligned rectangle, together cover `rect`
/// (`[x0, y0, x1, y1]`). `water-polygons-split` pieces overlap a little along the lines they
/// were cut on, so open ocean comes as two to four rectangles that overlap.
pub fn rects_cover<'a>(rings: impl IntoIterator<Item = &'a [[i32; 2]]>, rect: [i32; 4]) -> bool {
    let mut rects = Vec::new();
    for ring in rings {
        let r = drop_collinear(ring.to_vec());
        let axis_aligned = r.len() == 4
            && (0..4).all(|i| {
                let (a, b) = (r[i], r[(i + 1) % 4]);
                a[0] == b[0] || a[1] == b[1]
            });
        if !axis_aligned {
            return false;
        }
        let b = BBoxI::of(&r);
        rects.push([b.0[0], b.0[1], b.1[0], b.1[1]]);
    }
    // Every cell of the grid the rectangles' edges cut `rect` into must be in one of them.
    let cuts = |lo: usize, hi: usize| {
        let mut v: Vec<i32> = rects
            .iter()
            .flat_map(|r| [r[lo], r[hi]])
            .chain([rect[lo], rect[hi]])
            .filter(|&c| (rect[lo]..=rect[hi]).contains(&c))
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let (xs, ys) = (cuts(0, 2), cuts(1, 3));
    xs.windows(2).all(|x| {
        ys.windows(2).all(|y| {
            rects
                .iter()
                .any(|r| r[0] <= x[0] && x[1] <= r[2] && r[1] <= y[0] && y[1] <= r[3])
        })
    })
}

/// Min and max corners of integer points.
struct BBoxI([i32; 2], [i32; 2]);

impl BBoxI {
    fn of(pts: &[[i32; 2]]) -> Self {
        let mut b = BBoxI([i32::MAX; 2], [i32::MIN; 2]);
        for p in pts {
            b.0 = [b.0[0].min(p[0]), b.0[1].min(p[1])];
            b.1 = [b.1[0].max(p[0]), b.1[1].max(p[1])];
        }
        b
    }
}

/// Removes points that lie on the straight line through their neighbours, and spikes.
fn drop_collinear(ring: Vec<[i32; 2]>) -> Vec<[i32; 2]> {
    let cross = |a: [i32; 2], b: [i32; 2], c: [i32; 2]| {
        let (ux, uy) = (i64::from(b[0] - a[0]), i64::from(b[1] - a[1]));
        let (vx, vy) = (i64::from(c[0] - b[0]), i64::from(c[1] - b[1]));
        ux * vy - uy * vx
    };
    let mut pts = ring;
    loop {
        let n = pts.len();
        let mut v: Vec<[i32; 2]> = Vec::with_capacity(n);
        for &p in &pts {
            while v.len() >= 2 && cross(v[v.len() - 2], v[v.len() - 1], p) == 0 {
                v.pop();
            }
            if v.last() != Some(&p) {
                v.push(p);
            }
        }
        // The wrap-around at the ring's start.
        while v.len() >= 3 && cross(v[v.len() - 2], v[v.len() - 1], v[0]) == 0 {
            v.pop();
        }
        while v.len() >= 3 && cross(v[v.len() - 1], v[0], v[1]) == 0 {
            v.remove(0);
        }
        if v.len() > 1 && v.first() == v.last() {
            v.pop();
        }
        if v.len() == n || v.len() < 3 {
            return v;
        }
        pts = v;
    }
}

/// Douglas–Peucker on tile-local integer points. Keeps the endpoints.
pub fn simplify(pts: &[[i32; 2]], tolerance: f64) -> Vec<[i32; 2]> {
    if pts.len() <= 2 || tolerance <= 0.0 {
        return pts.to_vec();
    }
    simplify_kept(pts, tolerance)
        .into_iter()
        .map(|i| pts[i])
        .collect()
}

/// Douglas–Peucker on ring `r` (not closed) at `tolerance` world units, in `i32`
/// coordinates from `b.min` shifted down until `b` fits; `None` if under 3 points are left.
pub fn simplify_ring(r: &[P], b: BBox, tolerance: f64) -> Option<Vec<P>> {
    let span = (b.max[0] - b.min[0]).max(b.max[1] - b.min[1]);
    let k = (64 - u64::from(span).leading_zeros()).saturating_sub(30);
    let mut local: Vec<[i32; 2]> = r
        .iter()
        .map(|p| {
            [
                ((p[0] - b.min[0]) >> k) as i32,
                ((p[1] - b.min[1]) >> k) as i32,
            ]
        })
        .collect();
    local.push(local[0]);
    let mut s = simplify(&local, tolerance / f64::from(1u32 << k));
    s.pop();
    (s.len() >= 3).then(|| {
        s.iter()
            .map(|q| {
                [
                    ((q[0] as u32) << k) + b.min[0],
                    ((q[1] as u32) << k) + b.min[1],
                ]
            })
            .collect()
    })
}

/// The median point of `pts` (per axis) and the distance in metres from there that 90% of
/// them lie within.
pub fn spread(pts: impl Iterator<Item = P> + Clone) -> (P, f64) {
    let mut xs: Vec<u32> = pts.clone().map(|p| p[0]).collect();
    let mut ys: Vec<u32> = pts.clone().map(|p| p[1]).collect();
    xs.sort_unstable();
    ys.sort_unstable();
    let p = [xs[xs.len() / 2], ys[ys.len() / 2]];
    let mpu = metres_per_unit(p);
    let mut d: Vec<f64> = pts.map(|q| geo::dist(p, q) * mpu).collect();
    d.sort_by(f64::total_cmp);
    (p, d[((d.len() - 1) as f64 * 0.9) as usize])
}

/// The indices a Douglas–Peucker simplification of `pts` keeps, ascending, with the endpoints.
pub fn simplify_kept<T: Copy + Into<f64>>(pts: &[[T; 2]], tolerance: f64) -> Vec<usize> {
    if pts.len() <= 2 {
        return (0..pts.len()).collect();
    }
    let f = |p: [T; 2]| [p[0].into(), p[1].into()];
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;
    let mut stack = vec![(0, pts.len() - 1)];
    let tol2 = tolerance * tolerance;
    while let Some((a, b)) = stack.pop() {
        let (pa, pb) = (f(pts[a]), f(pts[b]));
        let (mut best, mut best_d) = (0, 0.0);
        for (i, &p) in pts.iter().enumerate().take(b).skip(a + 1) {
            let d = geo::seg_dist2(f(p), pa, pb);
            if d > best_d {
                (best, best_d) = (i, d);
            }
        }
        if best_d > tol2 {
            keep[best] = true;
            stack.push((a, best));
            stack.push((best, b));
        }
    }
    (0..pts.len()).filter(|&i| keep[i]).collect()
}

/// Area centroid of the largest outer ring, or the bbox centre for degenerate rings.
pub fn centroid(rings: &[Vec<P>]) -> P {
    let Some(ring) = rings
        .iter()
        .filter(|r| ring_area(r) > 0.0)
        .max_by(|a, b| ring_area(a).total_cmp(&ring_area(b)))
    else {
        return centroid_or_middle(BBox::of(rings.iter().flatten().copied()));
    };
    // Relative to the first point, so f64 keeps its precision.
    let o = [f64::from(ring[0][0]), f64::from(ring[0][1])];
    let (mut cx, mut cy, mut a2) = (0.0, 0.0, 0.0);
    for i in 0..ring.len() {
        let p = ring[i];
        let q = ring[(i + 1) % ring.len()];
        let (px, py) = (f64::from(p[0]) - o[0], f64::from(p[1]) - o[1]);
        let (qx, qy) = (f64::from(q[0]) - o[0], f64::from(q[1]) - o[1]);
        let c = px * qy - qx * py;
        a2 += c;
        cx += (px + qx) * c;
        cy += (py + qy) * c;
    }
    clamp_p(o[0] + cx / (3.0 * a2), o[1] + cy / (3.0 * a2))
}

/// The pole of inaccessibility (polylabel): a point inside the polygon, as far from its edges
/// as it gets to within `precision` world units, or after `max_cells` cells, whichever comes
/// first. Unlike the centroid it stays inside long lakes and crescents. Holes count, and so
/// do all outer rings: the point lands in the part with the most room.
///
/// The first cells are as wide as the shape is thin, but at most half of `max_cells`: a
/// sliver 1 unit high and 1,000 km long would need 10^8 of them.
pub fn polylabel(rings: &[Vec<P>], precision: f64, max_cells: usize) -> P {
    use std::collections::BinaryHeap;

    let b = BBox::of(rings.iter().flatten().copied());
    let o = [f64::from(b.min[0]), f64::from(b.min[1])];
    let rings: Vec<Vec<[f64; 2]>> = rings
        .iter()
        .map(|r| {
            r.iter()
                .map(|p| [f64::from(p[0]) - o[0], f64::from(p[1]) - o[1]])
                .collect()
        })
        .collect();
    let (w, h) = (
        f64::from(b.max[0] - b.min[0]),
        f64::from(b.max[1] - b.min[1]),
    );
    if w.min(h) <= 0.0 {
        return centroid_or_middle(b);
    }
    let longest = w.max(h) / (max_cells / 2).max(1) as f64;
    let size = w.min(h).max(longest);
    if size > w.min(h) {
        eprintln!("    a label for an area of {w} by {h} units starts from {size:.0}-unit cells");
    }

    struct Cell {
        c: [f64; 2],
        half: f64,
        /// Signed distance from the centre to the polygon's edges, positive inside.
        d: f64,
        /// The best distance any point in the cell could have.
        max: f64,
    }
    impl PartialEq for Cell {
        fn eq(&self, o: &Self) -> bool {
            self.max == o.max
        }
    }
    impl Eq for Cell {}
    impl PartialOrd for Cell {
        fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(o))
        }
    }
    impl Ord for Cell {
        fn cmp(&self, o: &Self) -> std::cmp::Ordering {
            self.max.total_cmp(&o.max)
        }
    }
    let cell = |c: [f64; 2], half: f64| {
        let d = signed_distance(c, &rings);
        Cell {
            c,
            half,
            d,
            max: d + half * std::f64::consts::SQRT_2,
        }
    };

    let mut queue = BinaryHeap::new();
    let half = size / 2.0;
    let mut y = 0.0;
    while y < h {
        let mut x = 0.0;
        while x < w {
            queue.push(cell([x + half, y + half], half));
            x += size;
        }
        y += size;
    }
    // Start from the area centroid, which is often good already, or the bbox centre.
    let ring_centroid = |r: &[[f64; 2]]| {
        let (mut cx, mut cy, mut a2) = (0.0, 0.0, 0.0);
        for i in 0..r.len() {
            let (p, q) = (r[i], r[(i + 1) % r.len()]);
            let c = p[0] * q[1] - q[0] * p[1];
            a2 += c;
            cx += (p[0] + q[0]) * c;
            cy += (p[1] + q[1]) * c;
        }
        (a2 != 0.0).then(|| [cx / (3.0 * a2), cy / (3.0 * a2)])
    };
    let mut best = cell([w / 2.0, h / 2.0], 0.0);
    if let Some(c) = rings
        .iter()
        .filter(|r| ring_area(r) > 0.0)
        .max_by(|a, b| ring_area(a).total_cmp(&ring_area(b)))
        .and_then(|r| ring_centroid(r))
    {
        let c = cell(c, 0.0);
        if c.d > best.d {
            best = c;
        }
    }
    let mut seen = queue.len();
    while let Some(c) = queue.pop() {
        if c.d > best.d {
            best = Cell { ..c };
        }
        if c.max - best.d <= precision || seen >= max_cells {
            continue;
        }
        let h = c.half / 2.0;
        for (dx, dy) in [(-h, -h), (h, -h), (-h, h), (h, h)] {
            queue.push(cell([c.c[0] + dx, c.c[1] + dy], h));
        }
        seen += 4;
    }
    clamp_p(best.c[0] + o[0], best.c[1] + o[1])
}

fn centroid_or_middle(b: BBox) -> P {
    [
        ((u64::from(b.min[0]) + u64::from(b.max[0])) / 2) as u32,
        ((u64::from(b.min[1]) + u64::from(b.max[1])) / 2) as u32,
    ]
}

/// Distance from `p` to the nearest ring edge, positive inside (even-odd over all rings).
fn signed_distance(p: [f64; 2], rings: &[Vec<[f64; 2]>]) -> f64 {
    let mut inside = false;
    let mut best = f64::INFINITY;
    for r in rings {
        let mut j = r.len() - 1;
        for i in 0..r.len() {
            let (a, b) = (r[i], r[j]);
            inside ^= geo::crosses(p, a, b);
            best = best.min(geo::seg_dist2(p, a, b));
            j = i;
        }
    }
    let d = best.sqrt();
    if inside { d } else { -d }
}

/// Turns a closed way (first node repeated at the end) into a ring oriented as `outer`.
pub fn closed_way_ring(coords: &[P], outer: bool) -> Option<Vec<P>> {
    if coords.len() < 4 || coords.first() != coords.last() {
        return None;
    }
    let mut ring = coords[..coords.len() - 1].to_vec();
    orient(&mut ring, outer);
    Some(ring)
}

fn orient(ring: &mut [P], outer: bool) {
    if (ring_area(ring) > 0.0) != outer {
        ring.reverse();
    }
}

/// The area of a relation, from [`assemble`].
pub struct Assembly {
    /// The rings that close, outer ones first; none if no outer one does.
    pub rings: Vec<Vec<P>>,
    /// A member way is not in the file: the extract's edge cuts the area.
    pub missing: bool,
    /// Some member ways do not join into closed rings.
    pub open: bool,
}

impl Assembly {
    /// Why there is nothing left of the area.
    pub fn lost(&self) -> Option<&'static str> {
        self.rings.is_empty().then_some(match self.missing {
            true => "cut by the edge of the file: no ring closes",
            false => "no ring closes",
        })
    }

    /// Why what is left may not be the whole area.
    pub fn partial(&self) -> Option<&'static str> {
        match (self.missing, self.open) {
            (true, _) => Some("cut by the edge of the file: only the rings that close"),
            (false, true) => Some("not every ring closes"),
            _ => None,
        }
    }
}

/// Joins the member ways of a relation (`(coords, is_inner)`, `None` for a way that is not in
/// the file) end to end into closed rings. The one rule for every reader: an area keeps the
/// outer rings that close, whatever became of the others, and the holes in those.
pub fn assemble(members: &[(Option<&[P]>, bool)]) -> Assembly {
    let missing = members.iter().any(|(c, _)| c.is_none());
    let mut rings: Vec<Vec<P>> = Vec::new();
    let mut open = false;
    let mut outers = 0;
    for inner in [false, true] {
        let ways: Vec<&[P]> = members
            .iter()
            .filter(|(_, i)| *i == inner)
            .filter_map(|(c, _)| c.filter(|c| c.len() >= 2))
            .collect();
        let mut by_end: HashMap<P, Vec<usize>> = HashMap::new();
        for (i, w) in ways.iter().enumerate() {
            by_end.entry(w[0]).or_default().push(i);
            by_end.entry(*w.last().unwrap()).or_default().push(i);
        }
        let mut used = vec![false; ways.len()];
        for start in 0..ways.len() {
            if used[start] {
                continue;
            }
            used[start] = true;
            let mut ring: Vec<P> = ways[start].to_vec();
            while ring.first() != ring.last() {
                let end = *ring.last().unwrap();
                let next = by_end
                    .get(&end)
                    .and_then(|c| c.iter().copied().find(|&i| !used[i]));
                let Some(i) = next else { break };
                used[i] = true;
                if ways[i][0] == end {
                    ring.extend_from_slice(&ways[i][1..]);
                } else {
                    ring.extend(ways[i].iter().rev().skip(1));
                }
            }
            match closed_way_ring(&ring, !inner) {
                Some(r) => rings.push(r),
                None => open = true,
            }
        }
        if !inner {
            outers = rings.len();
        }
    }
    if missing || open {
        // A hole whose outer ring is gone would be an area of its own.
        let holes = rings.split_off(outers);
        let inside = |r: &Vec<P>| r.iter().any(|&p| geo::rings_contain(&rings, p));
        let holes: Vec<Vec<P>> = holes.into_iter().filter(inside).collect();
        rings.extend(holes);
    }
    Assembly {
        rings,
        missing,
        open,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_through_a_spill_file() {
        let far = vec![[0, u32::MAX], [u32::MAX, 0], [5, 5], [6, 4]];
        for g in [
            Geometry::Point([u32::MAX, 3]),
            Geometry::Lines(vec![far.clone(), vec![[9, 9], [9, 9]]]),
            Geometry::Polygon(vec![far, Vec::new()]),
        ] {
            let bytes = postcard::to_stdvec(&g).unwrap();
            assert_eq!(postcard::from_bytes::<Geometry>(&bytes).unwrap(), g);
        }
        // Points close together take 2 bytes each after the first.
        let near = Deltas((0..100).map(|i| [1 << 31, (1 << 31) + i * 50]).collect());
        assert!(postcard::to_stdvec(&near).unwrap().len() < 220);
    }

    #[test]
    fn overlapping_rects_cover() {
        let rect = [-64, -64, 4160, 4160];
        // Two pieces overlapping along a split line, one with a collinear point.
        let a = [
            [-64, 4160],
            [-64, -64],
            [2849, -64],
            [2849, 2000],
            [2849, 4160],
        ];
        let b = [[4160, -64], [4160, 4160], [2611, 4160], [2611, -64]];
        assert!(rects_cover([&a[..], &b[..]], rect));
        // A gap between them, or a piece that is not a rectangle, is not a cover.
        let c = [[4160, -64], [4160, 4160], [2900, 4160], [2900, -64]];
        assert!(!rects_cover([&a[..], &c[..]], rect));
        let tri = [[-64, -64], [4160, -64], [4160, 4160]];
        assert!(!rects_cover([&a[..], &tri[..]], rect));
        // Four quarters meeting in the middle.
        let q = |x0, y0, x1, y1| vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
        let qs = [
            q(-64, -64, 2100, 2100),
            q(2000, -64, 4160, 2100),
            q(-64, 2000, 2100, 4160),
            q(2000, 2000, 4160, 4160),
        ];
        assert!(rects_cover(qs.iter().map(Vec::as_slice), rect));
        assert!(!rects_cover(qs[..3].iter().map(Vec::as_slice), rect));
    }

    #[test]
    fn projection_round_trips() {
        let p = project(39.9612, -82.9988);
        let (lat, lon) = unproject(p);
        assert!((lat - 39.9612).abs() < 1e-7 && (lon + 82.9988).abs() < 1e-7);
    }

    #[test]
    fn line_clip_splits_parts() {
        // Goes in, out the right side, and back in.
        let line = vec![[0, 5], [5, 5], [15, 5], [15, 8], [5, 8]];
        let parts = clip_line(&line, &[0, 0, 10, 10]);
        assert_eq!(
            parts,
            vec![vec![[0, 5], [5, 5], [10, 5]], vec![[10, 8], [5, 8]]]
        );
    }

    #[test]
    fn ring_clip_and_orientation() {
        let mut sq = vec![[0, 0], [20, 0], [20, 20], [0, 20]];
        orient(&mut sq, true);
        assert!(ring_area(&sq) > 0.0);
        let c = clip_ring(&sq, &[10, 10, 30, 30]);
        assert_eq!(c.len(), 4);
        assert_eq!(ring_area(&c), 100.0);
    }

    #[test]
    fn assembles_split_rings() {
        let a: Vec<P> = vec![[0, 0], [10, 0], [10, 10]];
        let b: Vec<P> = vec![[0, 0], [0, 10], [10, 10]];
        let whole = assemble(&[(Some(&a), false), (Some(&b), false)]);
        assert_eq!(whole.rings.len(), 1);
        assert!(ring_area(&whole.rings[0]) > 0.0);
        assert_eq!((whole.lost(), whole.partial()), (None, None));
        let open: Vec<P> = vec![[0, 0], [5, 5]];
        let a = assemble(&[(Some(&open), false)]);
        assert_eq!(a.lost(), Some("no ring closes"));
    }

    #[test]
    fn a_cut_relation_keeps_its_closed_outer_rings() {
        let sq = |x: u32, s: u32| vec![[x, 0], [x + s, 0], [x + s, s], [x, s], [x, 0]];
        let (lake, island) = (sq(100, 50), sq(110, 5));
        // The other outer ring is outside the file; an island of it is not.
        let (cut, stray) = ([[900, 0], [950, 0]], sq(910, 5));
        let a = assemble(&[
            (Some(&lake), false),
            (Some(&island), true),
            (Some(&cut), false),
            (Some(&stray), true),
            (None, false),
        ]);
        assert!(a.missing && a.open && a.lost().is_none());
        assert!(a.partial().is_some());
        assert_eq!(a.rings.len(), 2);
        assert_eq!(BBox::of(a.rings.iter().flatten().copied()).max, [150, 50]);
        // Only the island is left: nothing, not an area in its place.
        let a = assemble(&[(None, false), (Some(&island), true)]);
        assert!(a.rings.is_empty());
        assert!(a.lost().unwrap().starts_with("cut by the edge"));
    }

    #[test]
    fn a_label_in_a_sliver_takes_few_cells() {
        // 1 by 50 million units: 5·10^7 cells as wide as it is thin.
        let sliver = vec![[0, 0], [50_000_000, 0], [50_000_000, 1], [0, 1]];
        let t = std::time::Instant::now();
        let p = polylabel(&[sliver], 1.0, 4096);
        assert!(p[1] <= 1 && p[0] <= 50_000_000);
        assert!(t.elapsed().as_secs() < 5);
    }

    #[test]
    fn polylabel_stays_inside() {
        // A U shape: the centroid falls in the gap between the arms, polylabel does not.
        let u: Vec<P> = vec![
            [0, 0],
            [300, 0],
            [300, 1000],
            [700, 1000],
            [700, 0],
            [1000, 0],
            [1000, 1200],
            [0, 1200],
        ];
        let rings = vec![u];
        let c = centroid(&rings);
        assert!(c[0] > 300 && c[0] < 700 && c[1] < 1000, "centroid {c:?}");
        let p = polylabel(&rings, 1.0, 10_000);
        assert!(
            signed_distance(
                [f64::from(p[0]), f64::from(p[1])],
                &[rings[0]
                    .iter()
                    .map(|q| [f64::from(q[0]), f64::from(q[1])])
                    .collect()]
            ) > 90.0,
            "{p:?}"
        );
        // A square with a hole in the middle: the point goes around the hole.
        let sq: Vec<P> = vec![[0, 0], [1000, 0], [1000, 1000], [0, 1000]];
        let hole: Vec<P> = vec![[200, 200], [200, 800], [800, 800], [800, 200]];
        let p = polylabel(&[sq, hole], 1.0, 10_000);
        let inside_hole = (200..=800).contains(&p[0]) && (200..=800).contains(&p[1]);
        assert!(!inside_hole, "{p:?}");
    }

    #[test]
    fn simplify_drops_collinear() {
        let pts = [[0, 0], [5, 1], [10, 0], [10, 10]];
        assert_eq!(simplify(&pts, 2.0), vec![[0, 0], [10, 0], [10, 10]]);
    }
}

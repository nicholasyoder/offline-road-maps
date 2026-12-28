//! `RGEO`'s blocks (`docs/format.md`): road segments in columns, one field of every segment
//! after another. What can be told from fields before it is stored as the difference from a
//! prediction: a node seen before in the block is a back reference, whose position is known;
//! a length is compared with the points', a time with the length at a speed of the block's
//! table, and the way back with the way there.
//!
//! The encoder is here too, beside the decoder, so that both predict alike. The decoder's
//! predictions are in integers, so that they are the same on every computer; the encoder
//! uses floats only to choose the speeds and the scale it stores.

use std::collections::HashMap;
use std::io;

use super::{Direction, SHIFT, Segment};
use crate::geo::{self, P};
use crate::varint::{Reader, invalid, put};

/// Stored points are below this on both axes.
const LIMIT: i64 = 1 << (32 - SHIFT);
/// A coordinate's difference from its prediction is a byte; this one says that the rest is in
/// the overflow column.
const OVERFLOW: u8 = 255;
/// Fraction bits of the lengths of the lines between points.
const LEN_BITS: u32 = 4;
/// Fraction bits of [`Scale::at`], and of its change per stored unit south on top of them.
const SCALE_BITS: u32 = 20;
/// Speeds in a block's table at most, and how many directions one must fit to get in it.
const MAX_SPEEDS: usize = 64;
const MIN_FITS: i32 = 5;
/// The table's speed when none fits enough directions: 50 km/h.
const ANY_SPEED: u32 = 5000;
/// Classes there can be: `bits` has 5 bits for them.
const CLASSES: usize = 32;

/// Zigzag of a difference in 64 bits, which wraps, as the decoder's sum does.
fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// The next varint. Most are one byte.
#[inline]
fn next(r: &mut Reader) -> io::Result<u64> {
    match r.b.get(r.i) {
        Some(&b) if b < 0x80 => {
            r.i += 1;
            Ok(b.into())
        }
        _ => r.varint(),
    }
}

/// The next difference, added to `from`.
#[inline]
fn next_from(r: &mut Reader, from: i64) -> io::Result<i64> {
    Ok(from.wrapping_add(unzigzag(next(r)?)))
}

/// The next difference from `from`, for a value below `end`.
#[inline]
fn next_id(r: &mut Reader, from: u32, end: u32) -> io::Result<u32> {
    let v = next_from(r, from.into())?;
    match u32::try_from(v) {
        Ok(v) if v < end => Ok(v),
        _ => Err(invalid("RGEO index out of range")),
    }
}

/// The whole part of a square root. The float is only a first guess, at most 1 off.
#[inline]
fn isqrt(n: u64) -> u64 {
    let r = (n as f64).sqrt() as u64;
    if r * r > n {
        r - 1
    } else if (r + 1) * (r + 1) <= n {
        r + 1
    } else {
        r
    }
}

/// The length of the line from `a` to `b`, in stored units with [`LEN_BITS`].
#[inline]
fn line(a: [i64; 2], b: [i64; 2]) -> u64 {
    let (x, y) = (b[0] - a[0], b[1] - a[1]);
    // Below 2^26 each, so this is below 2^61.
    isqrt(((x * x + y * y) as u64) << (2 * LEN_BITS))
}

/// Decimetres per unit of [`line`], with [`SCALE_BITS`], in the block's first point and per
/// stored unit south of it (that with twice [`SCALE_BITS`]).
struct Scale {
    at: u64,
    slope: i64,
    y: i64,
}

impl Scale {
    /// The scale at `y`, and how it changes there.
    fn new(y: i64) -> Self {
        let one = (1u64 << SCALE_BITS) as f64;
        let at = |y: i64| {
            let y = y.clamp(0, LIMIT - 1) as u32;
            geo::metres_per_unit([0, y << SHIFT])
                * f64::from(10u32 << SHIFT)
                * (one / f64::from(1u32 << LEN_BITS))
        };
        let step = 1 << 12;
        Scale {
            at: at(y).round() as u64,
            slope: ((at(y + step) - at(y - step)) / (2 * step) as f64 * one).round() as i64,
            y,
        }
    }

    /// The decimetres of `len` units at `y`. Damaged data wraps.
    #[inline]
    fn decimetres(&self, len: u64, y: i64) -> i64 {
        let scale = (self.at as i64)
            .wrapping_add(self.slope.wrapping_mul(y.wrapping_sub(self.y)) >> SCALE_BITS);
        (len as i64).wrapping_mul(scale) >> SCALE_BITS
    }
}

/// The tenths of a second `decimetres` take at `speed`, in hundredths of a km/h (not 0).
#[inline]
fn time_ds(decimetres: u32, speed: u32) -> u32 {
    let speed = u64::from(speed);
    let time = (u64::from(decimetres) * 720 + speed) / (2 * speed);
    u32::try_from(time).unwrap_or(u32::MAX)
}

/// Where the next point is thought to be on one axis, as the step from the last one: half of
/// the step before, `last`; with the end known, the mean of that and an even share of the
/// way there, `left` in `steps` steps.
#[inline]
fn step(last: i32, end: Option<(i32, i32)>, first: bool) -> i32 {
    match end {
        None => last / 2,
        Some((left, steps)) => {
            let share = if steps == 1 { left } else { left / steps };
            match first {
                true => share,
                false => (share + last) / 2,
            }
        }
    }
}

/// `p` in stored units.
fn stored(p: P) -> [i64; 2] {
    p.map(|c| i64::from(c >> SHIFT))
}

fn decimetres(s: &Segment) -> u32 {
    (s.metres * 10.0).round() as u32
}

/// Up to [`MAX_SPEEDS`] speeds, each the one that gives the exact time of the most
/// directions that none before it does.
fn speeds(segs: &[Segment]) -> Vec<u32> {
    // Each direction fits the speeds from its low to its high; the ends in order.
    let mut ends: Vec<(f64, bool, u32)> = Vec::new();
    let mut fits: Vec<(f64, f64)> = Vec::new();
    for s in segs {
        let d = f64::from(decimetres(s)) * 360.0;
        for t in [Some(&s.forward), s.backward.as_ref()]
            .into_iter()
            .flatten()
            .map(|t| f64::from(t.time_ds))
            .filter(|&t| t > 1.0 && d > 0.0)
        {
            let (low, high) = (d / (t + 0.5), d / (t - 0.5));
            let i = fits.len() as u32;
            fits.push((low, high));
            ends.extend([(low, false, i), (high, true, i)]);
        }
    }
    ends.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))));
    let mut out = Vec::new();
    while out.len() < MAX_SPEEDS {
        let (mut n, mut most, mut best) = (0, 0, 0.0);
        for (k, &(v, high, _)) in ends.iter().enumerate() {
            n += if high { -1 } else { 1 };
            if n > most {
                (most, best) = (n, (v + ends[k + 1].0) / 2.0);
            }
        }
        if most < MIN_FITS {
            break;
        }
        out.push((best.round() as u32).max(1));
        ends.retain(|&(_, _, i)| {
            let (low, high) = fits[i as usize];
            !(low <= best && best <= high)
        });
    }
    if out.is_empty() {
        out.push(ANY_SPEED);
    }
    out
}

/// The speed of the table that suits a direction best: an exact time, or one with whole
/// signal delays more, and rather the speed `last`.
fn best_speed(table: &[u32], decimetres: u32, time: u32, last: usize) -> usize {
    let signal = i64::from(crate::profile::SIGNAL_S) * 10;
    let cost = |i: usize| {
        let rest = i64::from(time) - i64::from(time_ds(decimetres, table[i]));
        let cost = match rest > 0 && rest % signal == 0 {
            true => 5 + rest / signal,
            false => rest.abs() * 4,
        };
        cost - if i == last { 3 } else { 0 }
    };
    (0..table.len()).min_by_key(|&i| cost(i)).unwrap_or(0)
}

/// An `RGEO` block. The points must be multiples of 2^[`SHIFT`], two or more per segment.
pub fn encode_segments(segs: &[Segment]) -> Vec<u8> {
    let Some(first) = segs.first() else {
        return Vec::new();
    };
    let scale = Scale::new(stored(first.points[0])[1]);
    let table = speeds(segs);
    let mut out = Vec::new();
    put(&mut out, segs.len() as u64);
    put(&mut out, scale.at);
    put(&mut out, zigzag(scale.slope));
    put(&mut out, table.len() as u64);
    for &s in &table {
        put(&mut out, s.into());
    }

    let [mut npts, mut refs, mut ids, mut starts, mut over] = [const { Vec::new() }; 5];
    let mut low = [const { Vec::new() }; 2];
    let [mut streets, mut labels, mut lens] = [const { Vec::new() }; 3];
    let [mut flags, mut back_flags, mut heads] = [const { Vec::new() }; 3];
    let [mut of_table, mut rests, mut back_times] = [const { Vec::new() }; 3];
    // The nodes seen: each one's place in the list, and its position.
    let mut nodes: HashMap<u32, (usize, [i64; 2])> = HashMap::new();
    let mut seen = 0;
    let (mut new_a, mut cur, mut street) = (0, [0; 2], 0);
    let mut last_speed = [0; CLASSES];
    let mut pts: Vec<[i64; 2]> = Vec::new();
    for s in segs {
        out.push(
            s.class << 3
                | u8::from(s.roundabout) << 2
                | u8::from(s.small) << 1
                | u8::from(s.backward.is_none()),
        );
        pts.clear();
        pts.extend(s.points.iter().map(|&p| stored(p)));
        let n = pts.len();
        put(&mut npts, n as u64 - 2);

        let mut known = [false; 2];
        for (end, (id, at)) in [(s.a, pts[0]), (s.b, pts[n - 1])].into_iter().enumerate() {
            if let Some(&(i, _)) = nodes.get(&id).filter(|(_, p)| *p == at) {
                put(&mut refs, (seen - i) as u64);
                known[end] = true;
                continue;
            }
            refs.push(0);
            let from = if end == 0 { new_a } else { s.a };
            put(&mut ids, zigzag(i64::from(id) - i64::from(from)));
            if end == 0 {
                new_a = id;
                for i in 0..2 {
                    put(&mut starts, zigzag(at[i] - cur[i]));
                }
            }
            nodes.insert(id, (seen, at));
            seen += 1;
        }
        let mut last = [0; 2];
        for k in 1..if known[1] { n - 1 } else { n } {
            for i in 0..2 {
                let left = (pts[n - 1][i] - pts[k - 1][i]) as i32;
                let end = known[1].then_some((left, (n - k) as i32));
                let d = (pts[k][i] - pts[k - 1][i]) as i32;
                let v = zigzag(i64::from(d) - i64::from(step(last[i], end, k == 1)));
                match v < OVERFLOW.into() {
                    true => low[i].push(v as u8),
                    false => {
                        low[i].push(OVERFLOW);
                        put(&mut over, v - u64::from(OVERFLOW));
                    }
                }
                last[i] = d;
            }
        }
        cur = pts[n - 1];

        match s.street {
            None => streets.push(0),
            Some(id) => {
                put(&mut streets, zigzag(i64::from(id) - i64::from(street)) + 1);
                street = id;
            }
        }
        put(&mut labels, s.label.unwrap_or(0).into());
        let len = pts.windows(2).map(|w| line(w[0], w[1])).sum();
        let dm = decimetres(s);
        put(
            &mut lens,
            zigzag(i64::from(dm) - scale.decimetres(len, pts[0][1])),
        );

        flags.push(s.forward.flags);
        for (d, end) in [(Some(&s.forward), s.b), (s.backward.as_ref(), s.a)] {
            if let Some(d) = d {
                put(&mut heads, zigzag(i64::from(d.head) - i64::from(end)));
            }
        }
        let time = s.forward.time_ds;
        let last = &mut last_speed[usize::from(s.class) % CLASSES];
        let i = best_speed(&table, dm, time, *last);
        put(&mut of_table, if i == *last { 0 } else { i as u64 + 1 });
        *last = i;
        put(
            &mut rests,
            zigzag(i64::from(time) - i64::from(time_ds(dm, table[i]))),
        );
        if let Some(b) = &s.backward {
            back_flags.push(b.flags ^ s.forward.flags);
            put(
                &mut back_times,
                zigzag(i64::from(b.time_ds) - i64::from(time)),
            );
        }
    }
    let [low_x, low_y] = low;
    for column in [
        npts, refs, ids, starts, low_x, low_y, over, streets, labels, lens, flags, back_flags,
        heads, of_table, rests, back_times,
    ] {
        out.extend_from_slice(&column);
    }
    out
}

/// A stored point in world units, if it is on the map.
#[inline]
fn world(p: [i64; 2]) -> io::Result<P> {
    match p.iter().all(|c| (0..LIMIT).contains(c)) {
        true => Ok(p.map(|c| (c as u32) << SHIFT)),
        false => Err(invalid("RGEO point out of range")),
    }
}

/// An `RGEO` block of a graph with `nodes` nodes.
pub fn decode_segments(raw: &[u8], nodes: u32) -> io::Result<Vec<Segment>> {
    let r = &mut Reader::new(raw);
    if r.at_end() {
        return Ok(Vec::new());
    }
    let n = r.count()?;
    let mut scale = Scale {
        at: r.varint()?,
        slope: unzigzag(r.varint()?),
        y: 0,
    };
    let table: Vec<u32> = (0..r.count()?)
        .map(|_| match u32::try_from(next(r)?) {
            Ok(s) if s > 0 => Ok(s),
            _ => Err(invalid("RGEO speed")),
        })
        .collect::<io::Result<_>>()?;

    let bits = r.bytes(n)?;
    // Points between the ends take two bytes each, so more than the block has are damage.
    let mut steps = 0;
    let mut npts = Vec::with_capacity(n);
    for _ in 0..n {
        let k = r.count()?;
        steps += k;
        if steps > raw.len() {
            return Err(invalid("bad RGEO point count"));
        }
        npts.push(k + 2);
    }
    let mut refs = Vec::with_capacity(n);
    let mut new = [0; 2];
    for _ in 0..n {
        let of = [next(r)?, next(r)?];
        new[0] += usize::from(of[0] == 0);
        new[1] += usize::from(of[1] == 0);
        refs.push(of);
    }
    steps += new[1];

    // Each segment's ends as places in `seen`: the nodes' numbers, and their positions once
    // the points before are known.
    let mut seen: Vec<(u32, [i64; 2])> = Vec::with_capacity(new[0] + new[1]);
    let mut place = |back: u64, from: u32| -> io::Result<(usize, u32)> {
        if back == 0 {
            let id = next_id(r, from, nodes)?;
            seen.push((id, [0; 2]));
            return Ok((seen.len() - 1, id));
        }
        usize::try_from(back)
            .ok()
            .and_then(|b| seen.len().checked_sub(b))
            .map(|i| (i, seen[i].0))
            .ok_or_else(|| invalid("RGEO node before the block"))
    };
    let mut ends = Vec::with_capacity(n);
    let mut new_a = 0;
    for of in &refs {
        let (a, id) = place(of[0], new_a)?;
        if of[0] == 0 {
            new_a = id;
        }
        ends.push([a, place(of[1], id)?.0]);
    }
    let mut starts = Vec::with_capacity(new[0]);
    for _ in 0..new[0] {
        starts.push([unzigzag(next(r)?), unzigzag(next(r)?)]);
    }
    let mut starts = starts.into_iter();

    let low = [r.bytes(steps)?, r.bytes(steps)?];
    let mut low = low[0].iter().zip(low[1]);
    let mut out: Vec<Segment> = Vec::with_capacity(n);
    let mut lens = Vec::with_capacity(n);
    let mut cur = [0i64; 2];
    for i in 0..n {
        let [a, b] = ends[i];
        if refs[i][0] == 0 {
            let d = starts.next().unwrap_or_default();
            seen[a].1 = [cur[0].wrapping_add(d[0]), cur[1].wrapping_add(d[1])];
        }
        let known = refs[i][1] != 0;
        let (mut at, end) = (seen[a].1, seen[b].1);
        let mut points = Vec::with_capacity(npts[i]);
        points.push(world(at)?);
        if i == 0 {
            scale.y = at[1];
        }
        let (mut last, mut len) = ([0i32; 2], 0u64);
        for k in 1..if known { npts[i] - 1 } else { npts[i] } {
            let (&x, &y) = low.next().ok_or_else(|| invalid("bad RGEO point count"))?;
            let mut to = [0; 2];
            for (c, v) in [x, y].into_iter().enumerate() {
                let v = match v {
                    OVERFLOW => next(r)?.wrapping_add(OVERFLOW.into()),
                    v => v.into(),
                };
                // Both points are on the map, so their distance fits.
                let left = known.then(|| ((end[c] - at[c]) as i32, (npts[i] - k) as i32));
                let d = unzigzag(v).wrapping_add(step(last[c], left, k == 1).into());
                to[c] = at[c].wrapping_add(d);
                last[c] = d as i32;
            }
            points.push(world(to)?);
            len += line(at, to);
            at = to;
        }
        if known {
            points.push(world(end)?);
            len += line(at, end);
            at = end;
        } else {
            seen[b].1 = at;
        }
        cur = at;
        lens.push(len);
        let end = Direction {
            time_ds: 0,
            flags: 0,
            head: seen[b].0,
        };
        out.push(Segment {
            a: seen[a].0,
            b: seen[b].0,
            class: bits[i] >> 3,
            roundabout: bits[i] & 4 != 0,
            small: bits[i] & 2 != 0,
            street: None,
            label: None,
            metres: 0.0,
            backward: (bits[i] & 1 == 0).then_some(Direction {
                head: seen[a].0,
                ..end
            }),
            forward: end,
            points,
        });
    }

    let mut street = 0;
    for s in &mut out {
        if let Some(d) = next(r)?.checked_sub(1) {
            let id = i64::from(street).wrapping_add(unzigzag(d));
            street = u32::try_from(id).map_err(|_| invalid("RGEO street"))?;
            s.street = Some(street);
        }
    }
    for s in &mut out {
        // Label 0 is the empty one, so the field is the label itself.
        s.label = match next(r)? {
            0 => None,
            l => Some(u32::try_from(l).map_err(|_| invalid("RGEO label"))?),
        };
    }
    for (s, len) in out.iter().zip(&mut lens) {
        let y = i64::from(s.points[0][1] >> SHIFT);
        let dm = next_from(r, scale.decimetres(*len, y))?;
        *len = u32::try_from(dm)
            .map_err(|_| invalid("RGEO length"))?
            .into();
    }
    for (s, &f) in out.iter_mut().zip(r.bytes(n)?) {
        s.forward.flags = f;
    }
    for s in &mut out {
        if let Some(b) = &mut s.backward {
            b.flags = s.forward.flags ^ r.bytes(1)?[0];
        }
    }
    for s in &mut out {
        s.forward.head = next_id(r, s.b, nodes)?;
        if let Some(b) = &mut s.backward {
            b.head = next_id(r, s.a, nodes)?;
        }
    }
    let mut last_speed = [0; CLASSES];
    for (s, dm) in out.iter_mut().zip(lens) {
        let dm = dm as u32;
        s.metres = f64::from(dm) / 10.0;
        let last = &mut last_speed[usize::from(s.class)];
        if let Some(i) = next(r)?.checked_sub(1) {
            *last = i as usize;
        }
        let speed = *table.get(*last).ok_or_else(|| invalid("RGEO speed"))?;
        s.forward.time_ds = time_ds(dm, speed);
    }
    for s in &mut out {
        let time = next_from(r, s.forward.time_ds.into())?;
        s.forward.time_ds = u32::try_from(time).map_err(|_| invalid("RGEO time"))?;
    }
    for s in &mut out {
        if let Some(b) = &mut s.backward {
            let time = next_from(r, s.forward.time_ds.into())?;
            b.time_ds = u32::try_from(time).map_err(|_| invalid("RGEO time"))?;
        }
    }
    match r.at_end() {
        true => Ok(out),
        false => Err(invalid("RGEO block has trailing bytes")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: u32, y: u32) -> P {
        [(35_000_000 + x) << SHIFT, (24_000_000 + y) << SHIFT]
    }

    fn way(time_ds: u32, flags: u8, head: u32) -> Direction {
        Direction {
            time_ds,
            flags,
            head,
        }
    }

    /// Roads around a few junctions, with every field in use and values at their limits.
    fn roads() -> Vec<Segment> {
        let base = Segment {
            a: 10,
            b: 11,
            class: 5,
            roundabout: false,
            small: false,
            street: Some(7),
            label: None,
            metres: 60.0,
            forward: way(45, 0, 11),
            backward: Some(way(45, 0, 10)),
            points: vec![at(0, 0), at(140, 3)],
        };
        let mut out = vec![
            base.clone(),
            // From a node seen before to a new one, with a signal at its end.
            Segment {
                a: 11,
                b: 900,
                street: None,
                label: Some(3),
                metres: 1234.5,
                forward: way(946, 1, 901),
                points: vec![at(140, 3), at(900, 40), at(1000, 2000), at(990, 2100)],
                ..base.clone()
            },
            // Between two seen before, one way.
            Segment {
                a: 900,
                b: 10,
                class: super::super::FERRY_CLASS,
                roundabout: true,
                small: true,
                forward: way(18_000, 2, 10),
                backward: None,
                points: vec![at(990, 2100), at(70, 1500), at(3, 900), at(0, 0)],
                ..base.clone()
            },
            // The same node in another place, as no graph has it, and a loop.
            Segment {
                a: 11,
                b: 11,
                points: vec![at(141, 3), at(150, 9), at(141, 3)],
                ..base.clone()
            },
            // The corners of the world, the largest numbers, and no length.
            Segment {
                a: u32::MAX - 1,
                b: 0,
                class: 31,
                street: Some(u32::MAX - 1),
                label: Some(u32::MAX),
                metres: f64::from(u32::MAX) / 10.0,
                forward: way(u32::MAX, 255, 0),
                backward: Some(way(0, 0, u32::MAX - 1)),
                points: vec![[0, 0], [!63, !63], [0, !63], [!63, 0]],
                ..base.clone()
            },
            Segment {
                metres: 0.0,
                forward: way(1, 4, 11),
                points: vec![at(0, 0), at(0, 0)],
                ..base.clone()
            },
        ];
        // A street of blocks all driven at one speed, which gets in the table.
        for i in 0..40 {
            let dm = 1000 + 37 * i;
            out.push(Segment {
                a: 1000 + i,
                b: 1001 + i,
                metres: f64::from(dm) / 10.0,
                forward: way(time_ds(dm, 3219), 0, 1001 + i),
                backward: Some(way(time_ds(dm, 3219) + 20, 0, 1000 + i)),
                points: vec![at(300 * i, 5), at(300 * i + 300, 5)],
                ..base.clone()
            });
        }
        out
    }

    #[test]
    fn blocks_round_trip() {
        let segs = roads();
        assert_eq!(speeds(&segs)[0], 3219);
        for n in 0..=segs.len() {
            let raw = encode_segments(&segs[..n]);
            assert_eq!(decode_segments(&raw, u32::MAX).unwrap(), segs[..n]);
        }
        let raw = encode_segments(&segs);
        assert!(decode_segments(&raw, 1000).is_err(), "nodes are checked");
    }

    /// Damaged blocks are errors or other segments, never a panic, and hold no more than
    /// their bytes allow.
    #[test]
    fn damaged_blocks_do_not_panic() {
        let raw = encode_segments(&roads());
        for i in 0..raw.len() {
            assert!(decode_segments(&raw[..i], u32::MAX).is_err() || i == 0);
            for v in 0..=255 {
                let mut bad = raw.clone();
                bad[i] = v;
                let points = decode_segments(&bad, u32::MAX)
                    .map_or(0, |s| s.iter().map(|s| s.points.len()).sum());
                assert!(points <= 3 * bad.len());
            }
        }
    }

    #[test]
    fn square_roots_are_exact() {
        for r in [0, 1, 2, 3, 1000, (1 << 26) + 1, 94_906_267, (1 << 31) - 1] {
            assert_eq!(isqrt(r * r), r);
            assert_eq!(isqrt(r * r + 2 * r), r);
            if r > 0 {
                assert_eq!(isqrt(r * r - 1), r - 1);
            }
        }
    }
}

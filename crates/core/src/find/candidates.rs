//! Candidates: postings and their intersection, the localities a reading names, the
//! regions candidates are read from, and how much of each a search level reads.

use std::io;
use std::rc::Rc;

use fst::automaton::{Automaton, Str};
use fst::{IntoStreamer, Streamer};

use super::score::{match_name, place_radius_m};
use super::{Locality, QTok, Reading, Run};
use crate::fuzzy;
use crate::geo;
use crate::normalize::{generic_words, search_tokens};
use crate::query::Parsed;
use crate::search::{Entry, Kind};

/// A token in fewer entries than this is also matched within edits ("Clevland" is a street
/// somewhere, but more likely Cleveland).
const RARE: usize = 30;
/// Localities kept per reading, most important first; candidates are read from each with
/// [`Bounds::per_region`].
pub(super) const MAX_LOCALITIES: usize = 6;
/// How far beyond a town's area or place node its postal addresses are looked for.
const POSTAL_REACH_M: f64 = 10_000.0;
/// How much longer a postings list is read when every word of a name is generic ("Avenue
/// Road", "North Street"): there is no shorter list to look in.
const GENERIC_ONLY: usize = 4;

/// How much of the data a search level reads (phase2-plan.md 2.7b). Level 0 answers each
/// keystroke; the deeper ones run while the user pauses, each a superset of the one before.
#[derive(Clone, Copy, Debug)]
pub(super) struct Bounds {
    /// Candidates read per region of a reading (a locality, the view, …).
    per_region: usize,
    /// Entries read to find the places a locality names: places and areas are important, so
    /// near the start of a postings list.
    locality_ids: usize,
    /// Localities kept for a reading whose first [`MAX_LOCALITIES`] gave no address: a
    /// small town that shares its name with larger ones is searched too, and the street
    /// there that has the number wins.
    wide_localities: usize,
    /// Candidates read from each locality past the first [`MAX_LOCALITIES`]: the less
    /// important towns, with few streets of any one name.
    per_small_locality: usize,
    /// Candidates tried for a house number.
    pub(super) locate: usize,
    /// IDs read from a token's postings, the most important first. Only the street types,
    /// directions and articles of a continent have more than the first levels read.
    postings: usize,
    /// Tokens a prefix expands to, and the IDs read from each.
    expansions: usize,
    expansion_ids: usize,
    /// Run the wider town pass, the pass within edits and the pass without the words being
    /// typed whatever the passes before found.
    pub(super) always: bool,
}

/// The search levels, from the keystroke's to the deepest.
pub(super) const LEVELS: [Bounds; 4] = [
    Bounds {
        per_region: 300,
        locality_ids: 800,
        wide_localities: 30,
        per_small_locality: 30,
        locate: 30,
        postings: 400_000,
        expansions: 64,
        expansion_ids: 3_000,
        always: false,
    },
    Bounds {
        per_region: 300,
        locality_ids: 800,
        wide_localities: 30,
        per_small_locality: 30,
        locate: 30,
        postings: 400_000,
        expansions: 64,
        expansion_ids: 3_000,
        always: true,
    },
    Bounds {
        per_region: 1_200,
        locality_ids: 3_200,
        wide_localities: 120,
        per_small_locality: 60,
        locate: 120,
        postings: 1_600_000,
        expansions: 256,
        expansion_ids: 12_000,
        always: true,
    },
    Bounds {
        per_region: 4_800,
        locality_ids: 12_800,
        wide_localities: 480,
        per_small_locality: 120,
        locate: 480,
        postings: usize::MAX,
        expansions: 1_024,
        expansion_ids: 48_000,
        always: true,
    },
];

/// The locality's tokens ([`tokens_key`]) and the state.
pub(super) type LocalityKey = (String, Option<u32>);

/// Postings as read, and whether they are all the entries holding the token. A list that is
/// not whole may add candidates, and must never rule one out.
#[derive(Clone)]
pub(super) struct List {
    pub(super) ids: Rc<Vec<u32>>,
    whole: bool,
}

/// Postings as cached.
pub(super) struct Read {
    list: List,
}

impl Read {
    pub(super) fn len(&self) -> usize {
        self.list.ids.len()
    }
}

/// The entries a name's tokens give. Those of one set are in the next too.
#[derive(Default)]
pub(super) struct NameIds {
    /// Those of `exact` holding the generic words as written, when there are too many of it as
    /// well: "Autoroute 40" of all the routes 40.
    pub(super) written: Vec<u32>,
    /// Those holding the generic tokens too ("Elm Court" of all the Elms), when there are so
    /// many in `ids` that the most important of them may leave it out.
    pub(super) exact: Vec<u32>,
    /// Those holding every telling token, as far as the lists read say.
    pub(super) ids: Vec<u32>,
    /// When some lists are not whole: those holding the tokens whose lists are. They may
    /// match too.
    pub(super) loose: Vec<u32>,
}

impl NameIds {
    /// The sets to take candidates from.
    pub(super) fn sets(&self) -> impl Iterator<Item = &Vec<u32>> {
        [&self.written, &self.exact, &self.ids, &self.loose]
            .into_iter()
            .filter(|l| !l.is_empty())
    }
}

/// Localities as found: the entries read and the localities kept.
pub(super) struct Towns {
    ids: usize,
    keep: usize,
    pub(super) list: Rc<Vec<Locality>>,
}

/// Sorted, deduplicated union.
fn union(lists: &[List]) -> Vec<u32> {
    if let [one] = lists {
        return one.ids.to_vec();
    }
    let mut v: Vec<u32> = lists.iter().flat_map(|l| l.ids.iter().copied()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn intersect(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (small, large) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    small
        .iter()
        .copied()
        .filter(|x| large.binary_search(x).is_ok())
        .collect()
}

/// The IDs of `ids` inside the half-open `intervals`.
fn within(ids: &[u32], intervals: &[(u32, u32)]) -> Vec<u32> {
    let mut out = Vec::new();
    for &(a, b) in intervals {
        let i = ids.partition_point(|&x| x < a);
        let j = ids.partition_point(|&x| x < b);
        out.extend_from_slice(&ids[i..j]);
    }
    out
}

/// A bbox grown by `m` metres on every side.
fn grow(b: [u32; 4], m: f64) -> [u32; 4] {
    let r = (m / geo::metres_per_unit([b[0], b[1]])) as u32;
    [
        b[0].saturating_sub(r),
        b[1].saturating_sub(r),
        b[2].saturating_add(r),
        b[3].saturating_add(r),
    ]
}

pub(super) fn half_diagonal_m(b: [u32; 4]) -> f64 {
    geo::dist_m([b[0], b[1]], [b[2], b[3]]) / 2.0
}

/// What the matches of `qs` depend on, as a cache key.
fn tokens_key(qs: &[QTok], fuzzy: bool) -> String {
    let mut key = String::from(if fuzzy { "~" } else { "" });
    for q in qs {
        key += &format!("{}/{:?}/{}/{}|", q.text, q.prefix, q.fuzzy, q.generic);
    }
    key
}

/// The admin area an entry stands for: an area's own, or the one a place node names.
fn own_area(e: &Entry) -> Option<u32> {
    match e.kind {
        Kind::Admin => Some(e.reference as u32),
        Kind::Place => (e.reference as u32).checked_sub(1),
        _ => None,
    }
}

impl Run<'_> {
    /// The postings of one token, read at most to `limit`; `None` if no entry holds it.
    fn postings(&mut self, token: &str, limit: usize) -> io::Result<Option<List>> {
        let Some(offset) = self.s.index.tokens().get(token) else {
            return Ok(None);
        };
        // Postings are read most important first, so a shorter read is the start of a
        // longer one.
        if let Some(r) = self.postings.get(token)
            && (r.list.whole || r.list.ids.len() >= limit)
        {
            let list = if r.list.ids.len() <= limit {
                r.list.clone()
            } else {
                List {
                    ids: Rc::new(r.list.ids[..limit].to_vec()),
                    whole: false,
                }
            };
            return Ok(Some(list));
        }
        let p = self.s.index.postings_at(offset, limit)?;
        let n = p.ids.len() as u64;
        let list = List {
            ids: Rc::new(p.ids),
            whole: n == p.total,
        };
        let r = Read { list: list.clone() };
        self.postings.insert(token.to_owned(), r);
        Ok(Some(list))
    }

    /// The entries that may match token `q`: its postings, those of the words it may stand
    /// for, its completions if it is being typed, and the tokens near it when fuzzy. Whole
    /// only if every list read is, and every completion was.
    fn token_ids(&mut self, q: &QTok, limit: usize) -> io::Result<List> {
        let mut lists: Vec<List> = Vec::new();
        let mut whole = true;
        lists.extend(self.postings(&q.text, limit)?);
        for &g in &q.or {
            lists.extend(self.postings(g, limit)?);
        }
        if let Some(p) = &q.prefix {
            let map = self.s.index.tokens();
            let mut stream = map.search(Str::new(p).starts_with()).into_stream();
            let mut found = Vec::new();
            while let Some((k, _)) = stream.next() {
                if found.len() >= self.b.expansions {
                    whole = false;
                    break;
                }
                found.push(String::from_utf8_lossy(k).into_owned());
            }
            // Street types and directions are the likeliest completions.
            let generic = generic_words().filter(|g| g.starts_with(p.as_str()));
            found.extend(generic.map(str::to_owned));
            found.sort_unstable();
            found.dedup();
            for t in found {
                lists.extend(self.postings(&t, self.b.expansion_ids)?);
            }
        }
        if self.fuzzy || q.fuzzy || lists.is_empty() {
            for (t, _, _) in fuzzy::near_tokens(self.s.index.tokens(), &q.text, 24) {
                lists.extend(self.postings(&t, limit / 4)?);
            }
        }
        whole &= lists.iter().all(|l| l.whole);
        Ok(List {
            ids: Rc::new(union(&lists)),
            whole,
        })
    }

    /// The entries holding every telling token of `qs` (all of them if none is telling).
    pub(super) fn name_ids(&mut self, qs: &[QTok]) -> io::Result<Rc<NameIds>> {
        let key = format!("{}{}", tokens_key(qs, self.fuzzy), self.b.expansions);
        if let Some(v) = self.name_ids.get(&key) {
            return Ok(v.clone());
        }
        let v = Rc::new(self.intersect_tokens(qs)?);
        self.name_ids.insert(key, v.clone());
        Ok(v)
    }

    fn intersect_tokens(&mut self, qs: &[QTok]) -> io::Result<NameIds> {
        let telling = qs.iter().any(|q| !q.generic);
        let limit = if telling {
            self.b.postings
        } else {
            self.b.postings.saturating_mul(GENERIC_ONLY)
        };
        let mut lists: Vec<List> = Vec::new();
        for q in qs.iter().filter(|q| !telling || !q.generic) {
            lists.push(self.token_ids(q, limit)?);
        }
        lists.sort_by_key(|l| (!l.whole, l.ids.len()));
        let n_whole = lists.iter().filter(|l| l.whole).count();
        let mut out = NameIds::default();
        let mut it = lists.into_iter().map(|l| l.ids).enumerate();
        let Some((_, first)) = it.next() else {
            return Ok(out);
        };
        let mut acc = Rc::unwrap_or_clone(first);
        for (i, l) in it {
            if i == n_whole {
                out.loose = acc.clone();
            }
            acc = intersect(&acc, &l);
            if acc.is_empty() && i >= n_whole {
                break;
            }
        }
        out.ids = acc;
        // Only so many are looked at of a region: the generic words choose among them.
        if telling && out.ids.len() > self.b.per_region {
            let mut exact = None;
            for q in qs.iter().filter(|q| q.generic) {
                let generic = self.generic_ids(q, limit)?;
                let of = exact.as_ref().unwrap_or(&out.ids);
                exact = Some(intersect(of, &generic));
            }
            out.exact = exact.unwrap_or_default();
            if out.exact.len() > self.b.per_region
                && qs.iter().any(|q| q.generic && !q.or.is_empty())
            {
                let mut written = out.exact.clone();
                for q in qs.iter().filter(|q| q.generic) {
                    let ids = self.postings(&q.text, limit)?.map(|l| l.ids);
                    written = intersect(&written, &ids.unwrap_or_default());
                }
                out.written = written;
            }
        }
        Ok(out)
    }

    /// The entries holding the generic token `q`, or a word it may stand for.
    fn generic_ids(&mut self, q: &QTok, limit: usize) -> io::Result<Rc<Vec<u32>>> {
        let mut lists: Vec<List> = Vec::new();
        for t in std::iter::once(q.text.as_str()).chain(q.or.iter().copied()) {
            lists.extend(self.postings(t, limit)?);
        }
        Ok(match lists.pop() {
            Some(l) if lists.is_empty() => l.ids,
            Some(l) => {
                lists.push(l);
                Rc::new(union(&lists))
            }
            None => Rc::default(),
        })
    }

    /// Whether any word of the query is a rare token.
    pub(super) fn any_rare(&mut self, parsed: &Parsed) -> io::Result<bool> {
        for w in parsed.words.iter().chain(&parsed.lead) {
            for t in search_tokens(&w.text) {
                if self.is_rare(&t)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Whether a token is worth matching within edits too: long enough, and in no entry or
    /// in fewer than [`RARE`].
    pub(super) fn is_rare(&mut self, token: &str) -> io::Result<bool> {
        if fuzzy::allowed(token.len()) == 0 || token.starts_with(|c: char| c.is_ascii_digit()) {
            return Ok(false);
        }
        Ok(self
            .postings(token, RARE)?
            .is_none_or(|l| l.ids.len() < RARE))
    }

    pub(super) fn chain(&self, e: &Entry) -> Vec<u32> {
        let mut chain = match e.admin {
            Some(a) if (a as usize) < self.s.admin.areas().len() => self.s.admin.parents(a),
            _ => Vec::new(),
        };
        if let Some(a) = own_area(e).filter(|&a| (a as usize) < self.s.admin.areas().len()) {
            chain.insert(0, a);
        }
        chain
    }

    /// The places, admin areas and postal codes the words `loc` name, most important first.
    pub(super) fn localities(&mut self, r: &Reading) -> io::Result<Rc<Vec<Locality>>> {
        let keep = if self.wide {
            self.b.wide_localities
        } else {
            MAX_LOCALITIES
        };
        self.localities_within(r, self.b.locality_ids, keep)
    }

    /// The `keep` most important of [`Self::localities`] among the first `max_ids` entries
    /// holding the words.
    pub(super) fn localities_within(
        &mut self,
        r: &Reading,
        max_ids: usize,
        keep: usize,
    ) -> io::Result<Rc<Vec<Locality>>> {
        let key = (tokens_key(&r.loc, self.fuzzy), r.state);
        // Most important first: a read of more entries, keeping more, holds this one.
        if let Some(f) = self.localities.get(&key)
            && f.ids >= max_ids
            && f.keep >= keep
        {
            return Ok(if f.list.len() <= keep {
                f.list.clone()
            } else {
                Rc::new(f.list[..keep].to_vec())
            });
        }
        let found = self.name_ids(&r.loc)?;
        let ids = if found.ids.is_empty() {
            &found.loose
        } else {
            &found.ids
        };
        let mut out: Vec<Locality> = Vec::new();
        for (i, &id) in ids.iter().take(max_ids).enumerate() {
            if i % 256 == 255 {
                self.check()?;
            }
            let e = self.entry(id)?;
            // Postings run by importance bucket: once enough are found, the rest are less
            // important than all of them.
            if out.len() >= keep && out.iter().all(|l| l.importance >> 4 > e.importance >> 4) {
                break;
            }
            if !matches!(e.kind, Kind::Place | Kind::Admin | Kind::Postcode) {
                continue;
            }
            let names = self.names(id, &e);
            let Some((q, extras)) = match_name(&r.loc, &names, self.fuzzy) else {
                continue;
            };
            if q < 0.5 || extras >= 1.0 {
                continue;
            }
            let chain = self.chain(&e);
            if r.state.is_some_and(|s| !chain.contains(&s)) {
                continue;
            }
            let area = own_area(&e).and_then(|a| self.s.admin.area(a).map(|x| (a, x)));
            // States and countries are read as such, not as towns.
            if area.is_some_and(|(_, x)| x.level <= 4) {
                continue;
            }
            // Candidates come from well beyond the town: a postal town often reaches far
            // past its limits or its place node. Their town names decide.
            let (area, bbox, radius_m) = match area {
                Some((a, x)) => (
                    Some(a),
                    grow(x.bbox, POSTAL_REACH_M),
                    half_diagonal_m(x.bbox),
                ),
                None => {
                    let r = if e.kind == Kind::Postcode {
                        (e.reference as f64).max(1_000.0) + 2_000.0
                    } else {
                        place_radius_m(e.importance)
                    };
                    (None, geo::bbox_around(e.p, r.max(POSTAL_REACH_M)), r)
                }
            };
            out.push(Locality {
                area,
                p: e.p,
                radius_m,
                bbox,
                importance: e.importance,
            });
        }
        out.sort_by_key(|l| std::cmp::Reverse(l.importance));
        out.truncate(keep);
        let v = Rc::new(out);
        let covers = self
            .localities
            .get(&key)
            .is_none_or(|f| max_ids >= f.ids && keep >= f.keep);
        if covers {
            self.localities.insert(
                key,
                Towns {
                    ids: max_ids,
                    keep,
                    list: v.clone(),
                },
            );
        }
        Ok(v)
    }

    pub(super) fn postcode_locality(&mut self, code: &str) -> io::Result<Option<Locality>> {
        let token = crate::normalize::postcode_token(code);
        let Some(list) = self.postings(&token, 16)? else {
            return Ok(None);
        };
        for &id in list.ids.iter() {
            let e = self.entry(id)?;
            if e.kind == Kind::Postcode {
                let r = (e.reference as f64).max(1_000.0) + 2_000.0;
                return Ok(Some(Locality {
                    area: None,
                    p: e.p,
                    radius_m: r,
                    bbox: geo::bbox_around(e.p, r),
                    importance: e.importance,
                }));
            }
        }
        Ok(None)
    }

    /// The candidate IDs of `ids` a reading reads, sorted: each region gives its most
    /// important (lowest IDs): the postal code's surroundings, each locality, else the
    /// state and the view (near first) or the most important anywhere.
    pub(super) fn regions(
        &self,
        r: &Reading,
        postcode: Option<&Locality>,
        localities: &[Locality],
        ids: &[u32],
    ) -> io::Result<Vec<u32>> {
        let mut chosen: Vec<u32> = Vec::new();
        if postcode.is_none() && r.state.is_none() && localities.is_empty() {
            chosen.extend(ids.iter().copied().take(self.b.per_region));
        }
        let mut take = |run: &Self, b: [u32; 4], n: usize| -> io::Result<()> {
            let iv = run.s.index.intervals(&[b])?;
            chosen.extend(within(ids, &iv).into_iter().take(n));
            Ok(())
        };
        if !localities.is_empty() {
            for (i, l) in localities.iter().enumerate() {
                let n = if i < MAX_LOCALITIES {
                    self.b.per_region
                } else {
                    self.b.per_small_locality
                };
                take(self, l.bbox, n)?;
            }
            if let Some(st) = r.state.and_then(|s| self.s.admin.area(s)) {
                take(self, st.bbox, self.b.per_region)?;
            }
            // The town written may not be the one the code's addresses are in.
            if let Some(pc) = postcode {
                take(self, pc.bbox, self.b.per_region)?;
            }
        } else {
            match (postcode, r.state.and_then(|s| self.s.admin.area(s))) {
                (Some(pc), _) => take(self, pc.bbox, 2 * self.b.per_region)?,
                (None, Some(st)) => take(self, st.bbox, 2 * self.b.per_region)?,
                (None, None) => {}
            }
            if let Some(c) = self.near {
                let scale = self.view_scale_m();
                for radius in [scale / 2.0, 4.0 * scale] {
                    take(self, geo::bbox_around(c, radius), self.b.per_region)?;
                }
            }
        }
        chosen.sort_unstable();
        chosen.dedup();
        Ok(chosen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_and_intervals() {
        assert_eq!(intersect(&[1, 3, 5, 7], &[3, 4, 5]), [3, 5]);
        assert_eq!(within(&[1, 3, 5, 7, 9], &[(2, 6), (9, 10)]), [3, 5, 9]);
        let list = |ids: &[u32]| List {
            ids: Rc::new(ids.to_vec()),
            whole: true,
        };
        assert_eq!(union(&[list(&[1, 4]), list(&[2, 4])]), [1, 2, 4]);
    }
}

//! The town shown for a street, place or POI (decision 4): the postal town its addresses
//! give, else the admin 8 city, town or village it lies in, else the nearest place node.

use std::collections::HashMap;

use omp_core::normalize::tokens;
use serde::Serialize;

use super::{Admin, Area};
use crate::addr::streets::cell;
use crate::geom::P;

/// How far a place node may be from a street and still name its town.
pub const PLACE_MAX_M: f64 = 25_000.0;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The postal town most of its addresses give.
    Addresses,
    /// The admin 8 city, town or village it lies in.
    Admin,
    /// The postal town most streets around it have.
    Neighbours,
    /// The nearest `place=city|town|village` node, else a hamlet.
    Place,
    None,
}

/// The fallbacks, in the order tried for a street with no postal town (decision 4, revised
/// in 2.1). Tried on the streets that have one, as if they had none, this order names their
/// postal town for 93.8% of North America's streets; the area first, then the nearest
/// place (the plan's first order) for 59.4%.
pub const FALLBACK: [Method; 5] = [
    Method::LocalNeighbours,
    Method::Area,
    Method::Neighbours,
    Method::MajorPlace,
    Method::AnyPlace,
];

/// One way to name a street's town without its own addresses.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// The admin 8 city, town or village it lies in.
    Area,
    /// The postal town most streets within about 1 km give, counting only streets in the
    /// same municipality or township (the deepest level 7 or 8 area).
    LocalNeighbours,
    /// The postal town most streets within about 1 km give.
    Neighbours,
    /// The nearest city, town or village node.
    MajorPlace,
    /// The nearest place node, hamlets included.
    AnyPlace,
}

impl Method {
    pub fn source(self) -> Source {
        match self {
            Method::Area => Source::Admin,
            Method::LocalNeighbours | Method::Neighbours => Source::Neighbours,
            Method::MajorPlace | Method::AnyPlace => Source::Place,
        }
    }
}

/// A postal town: its display name and [`key`].
#[derive(Clone, Debug, PartialEq)]
pub struct Town {
    pub name: String,
    pub key: String,
}

impl Town {
    pub fn new(name: String) -> Self {
        Self {
            key: key(&name),
            name,
        }
    }
}

/// A street for the fallbacks.
pub struct Located {
    /// Its middle point.
    p: P,
    /// Of the areas holding it, the one at level 8, and the deepest at level 7 or 8.
    area8: Option<u32>,
    local: Option<u32>,
    /// The postal town its addresses give, an index into [`Fallbacks`]' towns.
    postal: Option<u32>,
}

impl Located {
    /// `chain`: `p`'s admin areas.
    pub fn new(admin: &Admin, p: P, chain: &[u32], postal: Option<u32>) -> Self {
        let level = |a: u32| admin.areas[a as usize].level;
        Self {
            p,
            area8: admin.at_level(chain, 8),
            local: chain
                .iter()
                .copied()
                .filter(|&a| matches!(level(a), 7 | 8))
                .max_by_key(|&a| level(a)),
            postal,
        }
    }

    pub fn postal(&self) -> Option<u32> {
        self.postal
    }
}

/// The fallbacks over a set of streets, whose postal towns are each other's neighbours.
pub struct Fallbacks<'a> {
    admin: &'a Admin,
    rows: &'a [Located],
    towns: &'a [Town],
    /// Streets with a postal town, by the ~1 km grid of [`cell`].
    near: HashMap<(i32, i32), Vec<u32>>,
}

impl<'a> Fallbacks<'a> {
    pub fn new(admin: &'a Admin, rows: &'a [Located], towns: &'a [Town]) -> Self {
        let mut near: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for (i, s) in rows.iter().enumerate() {
            if s.postal.is_some() {
                near.entry(cell(s.p)).or_default().push(i as u32);
            }
        }
        Self {
            admin,
            rows,
            towns,
            near,
        }
    }

    fn neighbours(&self, i: usize, same_area: bool) -> Option<String> {
        let local = self.rows[i].local;
        if same_area && local.is_none() {
            return None;
        }
        let (cx, cy) = cell(self.rows[i].p);
        let mut counts: HashMap<&str, (u32, &str)> = HashMap::new();
        for x in cx - 1..=cx + 1 {
            for y in cy - 1..=cy + 1 {
                for &j in self.near.get(&(x, y)).into_iter().flatten() {
                    let row = &self.rows[j as usize];
                    if j as usize == i || (same_area && row.local != local) {
                        continue;
                    }
                    if let Some(t) = row.postal {
                        let t = &self.towns[t as usize];
                        counts.entry(&t.key).or_insert((0, &t.name)).0 += 1;
                    }
                }
            }
        }
        counts
            .into_iter()
            .max_by(|a, b| a.1.0.cmp(&b.1.0).then(b.0.cmp(a.0)))
            .map(|(_, (_, name))| name.to_owned())
    }

    /// The display name of the town `m` names for street `i`.
    pub fn answer(&self, i: usize, m: Method) -> Option<String> {
        let s = &self.rows[i];
        match m {
            Method::Area => area_town(self.admin, s.area8),
            Method::LocalNeighbours => self.neighbours(i, true),
            Method::Neighbours => self.neighbours(i, false),
            Method::MajorPlace => place_town(self.admin, s.p, true),
            Method::AnyPlace => place_town(self.admin, s.p, false),
        }
    }

    /// The first method in `order` that answers, and its answer.
    pub fn first(&self, i: usize, order: &[Method]) -> Option<(Method, String)> {
        order
            .iter()
            .find_map(|&m| self.answer(i, m).map(|a| (m, a)))
    }
}

/// Abbreviations in the names of towns, as `(short, full)`.
const ABBREVIATIONS: &[(&str, &str)] = &[
    ("st", "saint"),
    ("ste", "sainte"),
    ("mt", "mount"),
    ("ft", "fort"),
    ("twp", "township"),
];

/// Matching key of a town name: folded tokens, so "SAINT-THÉOPHILE" meets "Saint-Théophile",
/// with [`ABBREVIATIONS`] written out.
pub fn key(name: &str) -> String {
    let mut words = tokens(name);
    for w in &mut words {
        if let Some((_, full)) = ABBREVIATIONS.iter().find(|(short, _)| short == w) {
            *w = (*full).to_owned();
        }
    }
    words.join(" ")
}

/// "SAINT-THÉOPHILE" → "Saint-Théophile", "NORTH CANTON" → "North Canton". Names already
/// in mixed case are left alone.
pub fn title_case(s: &str) -> String {
    if s.chars().any(char::is_lowercase) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    // Letters so far in the current word, and whether the next letter starts a word.
    let (mut letters, mut start) = (0, true);
    for c in s.chars() {
        if c.is_alphabetic() {
            if start {
                out.extend(c.to_uppercase());
            } else {
                out.extend(c.to_lowercase());
            }
            letters += 1;
            start = false;
        } else {
            // "O'Fallon" and "L'Assomption" capitalize after the apostrophe; "Mary's" does not.
            start = !matches!(c, '\'' | '’') || letters == 1;
            letters = 0;
            out.push(c);
        }
    }
    out
}

/// Words sources put after a town's name to say what kind of municipality it is
/// ("Brunswick City", "Westfield Center Vil").
const KIND_WORDS: &[&str] = &[
    "city", "village", "vil", "vlg", "town", "twp", "township", "borough", "boro",
];

/// What a town's name may begin with, to say which kind it is ("City Of Marinette").
const KINDS_OF: &[&str] = &["city of ", "village of ", "town of ", "township of "];

/// The display form of a postal town spelled `raw` by the address source: the name [`known`]
/// has for it, else `raw` in title case, without the state's abbreviation at its end.
pub fn display(admin: &Admin, raw: &str, chain: &[u32], p: P) -> String {
    known(admin, raw, chain, p).unwrap_or_else(|| unknown(admin, raw, chain))
}

/// The display form of a town that is not [`known`]: `raw` in title case, without the
/// abbreviations of its county and state ("SPRINGFIELD TOWNSHIP HAM OH"). Empty for letters
/// that must be some county's code for the town ("ER").
pub fn unknown(admin: &Admin, raw: &str, chain: &[u32]) -> String {
    let mut words: Vec<&str> = raw.split([' ', ',']).filter(|w| !w.is_empty()).collect();
    let states = state_codes(admin, chain);
    let is_state = |w: &str| states.iter().any(|s| s.eq_ignore_ascii_case(w));
    if words.len() > 1 && is_state(words[words.len() - 1]) {
        words.pop();
        let county = key(words[words.len() - 1]);
        let begins = |a: &u32| key(&admin.areas[*a as usize].name).starts_with(&county);
        if words.len() > 1 && county.len() >= 3 && chain.iter().any(begins) {
            words.pop();
        }
    }
    if words.iter().map(|w| w.chars().count()).sum::<usize>() <= 3 {
        return String::new();
    }
    let mut name = title_case(&words.join(" ")).replace(" Of ", " of ");
    if let Some(head) = name.strip_suffix(" Twp") {
        name = format!("{head} Township");
    }
    name
}

/// The abbreviations of the states and provinces in `chain`: "OH".
fn state_codes<'a>(admin: &'a Admin, chain: &[u32]) -> Vec<&'a str> {
    chain
        .iter()
        .filter_map(|&a| admin.areas[a as usize].iso.as_deref())
        .filter(|iso| iso.contains('-'))
        .map(super::abbreviation)
        .collect()
}

/// The name of an admin area in `chain` or of a place within [`PLACE_MAX_M`] of `p` with the
/// key of `raw`, else with one of its [`shorter`] keys; else of an area in `chain` that
/// differs in the words for its kind only ("Concord" for Concord Township).
pub fn known(admin: &Admin, raw: &str, chain: &[u32], p: P) -> Option<String> {
    let keys = shorter(&key(raw), &state_codes(admin, chain));
    let areas = || chain.iter().rev().map(|&a| &admin.areas[a as usize]);
    keys.iter()
        .find_map(|k| {
            let area = areas().find(|a| key(&a.name) == *k);
            area.map(|a| a.name.clone()).or_else(|| {
                let i = admin.nearest_place_named(p, k, PLACE_MAX_M)?;
                Some(admin.places[i as usize].name.clone())
            })
        })
        .or_else(|| {
            let local = |a: &&Area| matches!(a.level, 7 | 8);
            areas()
                .filter(local)
                .find(|a| {
                    keys.iter()
                        .any(|k| without_kind(k) == without_kind(&key(&a.name)))
                })
                .map(|a| a.name.clone())
        })
}

/// A town's key without the words that say which kind of town it is.
fn without_kind(key: &str) -> &str {
    let name = KINDS_OF
        .iter()
        .find_map(|k| key.strip_prefix(k))
        .unwrap_or(key);
    name.rsplit_once(' ')
        .filter(|(_, last)| KIND_WORDS.contains(last))
        .map_or(name, |(head, _)| head)
}

/// A town's key, and what is left of it without words sources put after the name, the likeliest
/// first: a [`KIND_WORDS`] word, the abbreviation of its state, and a county's before that
/// ("cincinnati ham oh": Hamilton County).
fn shorter(key: &str, states: &[&str]) -> Vec<String> {
    let mut out = vec![key.to_owned()];
    let mut add = |k: &str| {
        out.push(k.to_owned());
        if let Some((head, last)) = k.rsplit_once(' ')
            && KIND_WORDS.contains(&last)
        {
            out.push(head.to_owned());
        }
    };
    add(key);
    for kind in KINDS_OF {
        key.strip_prefix(kind).into_iter().for_each(&mut add);
    }
    if let Some((town, last)) = key.rsplit_once(' ')
        && states.iter().any(|s| s.eq_ignore_ascii_case(last))
    {
        add(town);
        if let Some((town, county)) = town.rsplit_once(' ')
            && county.len() <= 4
        {
            add(town);
        }
    }
    out.dedup();
    out
}

/// Whether `raw` can be a town: not a list of them, nor an address in the wrong column
/// ("123 Main St"). "100 Mile House" can.
pub fn is_town(raw: &str) -> bool {
    let words = tokens(raw);
    let number = |w: &String| w.bytes().all(|b| b.is_ascii_digit());
    let street = words.len() > 2
        && number(&words[0])
        && omp_core::normalize::street_tokens(raw)
            .last()
            .is_some_and(|w| omp_core::normalize::is_generic(w));
    words.iter().any(|w| !number(w)) && !street && !raw.contains(';')
}

/// The name of the admin 8 area `area8` if it is a city, town or village.
pub fn area_town(admin: &Admin, area8: Option<u32>) -> Option<String> {
    area8
        .filter(|&a| admin.towns[a as usize])
        .map(|a| admin.areas[a as usize].name.clone())
}

/// The nearest place node within [`PLACE_MAX_M`]; with `major`, only cities, towns and
/// villages.
pub fn place_town(admin: &Admin, p: P, major: bool) -> Option<String> {
    let i = if major {
        admin.nearest_major_place(p, PLACE_MAX_M)
    } else {
        admin.nearest_place(p, PLACE_MAX_M)
    };
    i.map(|i| admin.places[i as usize].name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_case_of_upper_names() {
        assert_eq!(title_case("SAINT-THÉOPHILE"), "Saint-Théophile");
        assert_eq!(title_case("NORTH CANTON"), "North Canton");
        assert_eq!(title_case("O'FALLON"), "O'Fallon");
        assert_eq!(title_case("L'ASSOMPTION"), "L'Assomption");
        assert_eq!(title_case("ST MARY'S"), "St Mary's");
        assert_eq!(title_case("Columbus"), "Columbus");
        assert_eq!(key("SAINT-THÉOPHILE"), key("Saint-Théophile"));
        assert_eq!(key("ST. CLAIRSVILLE"), key("Saint Clairsville"));
    }

    #[test]
    fn shorter_names_of_a_town() {
        let of = |k: &str| shorter(k, &["OH"]).join(", ");
        assert_eq!(of("columbus"), "columbus");
        assert_eq!(of("brunswick city"), "brunswick city, brunswick");
        assert_eq!(
            of("cincinnati ham oh"),
            "cincinnati ham oh, cincinnati ham, cincinnati"
        );
        assert_eq!(
            of("colerain township ham oh"),
            "colerain township ham oh, colerain township ham, colerain township, colerain"
        );
        assert_eq!(of("oh"), "oh");
        assert_eq!(without_kind("town of randall"), "randall");
        assert_eq!(without_kind("concord township"), "concord");
        assert_eq!(of("city of marinette"), "city of marinette, marinette");
        // Another state's abbreviation may be part of the name.
        assert_eq!(of("la porte in"), "la porte in");
    }

    #[test]
    fn towns_and_other_things() {
        for t in ["Columbus", "100 Mile House", "ST MARY'S", "Montréal-Est"] {
            assert!(is_town(t), "{t}");
        }
        for t in ["", "12", "123 Main St", "Cleves; Hooven", "-"] {
            assert!(!is_town(t), "{t}");
        }
    }
}

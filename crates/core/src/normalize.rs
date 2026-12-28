//! Text normalization for search and address matching: case folding, accent stripping,
//! tokenizing, street-name keys and house-number parsing.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// Lowercases, strips accents (NFKD minus combining marks) and splits on anything that is
/// not a letter or digit. "Saint-Jérôme" gives `["saint", "jerome"]`.
pub fn tokens(text: &str) -> Vec<String> {
    let folded: String = text
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .collect();
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Abbreviations and variants of street types and common name words, as
/// `(variant, canonical)`. Mostly USPS Publication 28 (appendix C1) and Canada Post. A few
/// position-dependent ones (`st`, `ste`, `dr` and the directionals) are handled in
/// [`street_tokens`] instead.
#[rustfmt::skip]
const ABBREVIATIONS: &[(&str, &str)] = &[
    ("aly", "alley"), ("anx", "annex"), ("arc", "arcade"), ("av", "avenue"), ("ave", "avenue"),
    ("avn", "avenue"), ("bch", "beach"), ("bd", "boulevard"), ("blf", "bluff"),
    ("blvd", "boulevard"), ("boul", "boulevard"), ("br", "branch"), ("brg", "bridge"),
    ("brk", "brook"), ("byp", "bypass"), ("byps", "bypass"), ("carref", "carrefour"),
    ("ch", "chemin"), ("cir", "circle"), ("cl", "close"), ("cmn", "common"), ("cor", "corner"),
    ("cres", "crescent"), ("crois", "croissant"), ("crk", "creek"), ("crse", "course"),
    ("crst", "crest"), ("crt", "court"), ("cswy", "causeway"), ("ct", "court"),
    ("ctr", "center"), ("centre", "center"), ("cv", "cove"), ("cyn", "canyon"), ("dl", "dale"),
    ("drv", "drive"), ("expwy", "expressway"), ("expy", "expressway"), ("exwy", "expressway"), ("ext", "extension"), ("fld", "field"),
    ("flds", "fields"), ("fls", "falls"), ("frst", "forest"), ("ft", "fort"),
    ("fwy", "freeway"), ("gdns", "gardens"), ("gln", "glen"), ("grn", "green"),
    ("grv", "grove"), ("gtwy", "gateway"), ("hbr", "harbor"), ("hl", "hill"), ("hls", "hills"),
    ("holw", "hollow"), ("hts", "heights"), ("hvn", "haven"), ("hwy", "highway"),
    ("imp", "impasse"), ("jct", "junction"), ("jr", "junior"), ("knl", "knoll"),
    ("ldg", "lodge"), ("lk", "lake"), ("lks", "lakes"), ("lndg", "landing"), ("ln", "lane"),
    ("mdw", "meadow"), ("mdws", "meadows"), ("ml", "mill"), ("mnr", "manor"),
    ("mont", "montee"), ("mt", "mount"), ("mtn", "mountain"), ("orch", "orchard"),
    ("ovlk", "overlook"), ("pk", "park"), ("pkwy", "parkway"), ("pky", "parkway"),
    ("pl", "place"), ("pln", "plain"), ("plz", "plaza"), ("pne", "pine"), ("pnes", "pines"),
    ("priv", "private"), ("prom", "promenade"), ("pt", "point"), ("pvt", "private"),
    ("rd", "road"),
    ("rdg", "ridge"), ("rg", "rang"), ("riv", "river"), ("rle", "ruelle"), ("rnch", "ranch"),
    ("rt", "route"), ("rte", "route"), ("sent", "sentier"), ("shr", "shore"), ("smt", "summit"),
    ("spg", "spring"), ("sq", "square"), ("sta", "station"), ("str", "street"),
    ("terr", "terrace"), ("ter", "terrace"), ("tpke", "turnpike"), ("trce", "trace"),
    ("trl", "trail"), ("tsse", "terrasse"), ("vlg", "village"), ("vly", "valley"),
    ("vw", "view"), ("vis", "vista"), ("wy", "way"), ("xing", "crossing"),
];

/// Canonical words that name the kind of street rather than the street. Dropped by
/// [`loose_key`].
#[rustfmt::skip]
const TYPES: &[&str] = &[
    "alley", "allee", "autoroute", "avenue", "boulevard", "bypass", "carrefour", "causeway",
    "chemin", "circle", "close", "court", "cove", "crescent", "croissant", "drive",
    "expressway", "freeway", "highway", "impasse", "lane", "loop", "montee", "parkway", "pass",
    "pike", "place", "plaza", "private", "promenade", "rang", "road", "route", "rue", "ruelle",
    "run",
    "sentier", "square", "street", "terrace", "terrasse", "trail", "turnpike", "way",
];

/// Directional abbreviations, only expanded as the first or last word (`o` is French
/// "ouest", and inside a name it is more likely an initial).
#[rustfmt::skip]
const DIRECTION_ABBREVIATIONS: &[(&str, &str)] = &[
    ("n", "north"), ("s", "south"), ("e", "east"), ("w", "west"), ("o", "west"),
    ("ne", "northeast"), ("nw", "northwest"), ("se", "southeast"), ("sw", "southwest"),
    ("no", "northwest"), ("so", "southwest"),
];

/// Directions in full; French ones map to English so "Est" and "E" agree. Carriageway
/// bounds ("I-71 SB") count as directions too.
#[rustfmt::skip]
const DIRECTIONS: &[(&str, &str)] = &[
    ("north", "north"), ("south", "south"), ("east", "east"), ("west", "west"),
    ("northeast", "northeast"), ("northwest", "northwest"), ("southeast", "southeast"),
    ("southwest", "southwest"), ("nord", "north"), ("sud", "south"), ("est", "east"),
    ("ouest", "west"), ("nb", "northbound"), ("sb", "southbound"), ("eb", "eastbound"),
    ("wb", "westbound"), ("northbound", "northbound"), ("southbound", "southbound"),
    ("eastbound", "eastbound"), ("westbound", "westbound"),
];

#[rustfmt::skip]
const ORDINALS: &[(&str, u32)] = &[
    ("first", 1), ("second", 2), ("third", 3), ("fourth", 4), ("fifth", 5), ("sixth", 6),
    ("seventh", 7), ("eighth", 8), ("ninth", 9), ("tenth", 10), ("eleventh", 11),
    ("twelfth", 12), ("thirteenth", 13), ("fourteenth", 14), ("fifteenth", 15),
    ("sixteenth", 16), ("seventeenth", 17), ("eighteenth", 18), ("nineteenth", 19),
    ("twentieth", 20), ("thirtieth", 30), ("fortieth", 40), ("fiftieth", 50),
    ("sixtieth", 60), ("seventieth", 70), ("eightieth", 80), ("ninetieth", 90),
];

#[rustfmt::skip]
const TENS: &[(&str, u32)] = &[
    ("twenty", 20), ("thirty", 30), ("forty", 40), ("fifty", 50), ("sixty", 60),
    ("seventy", 70), ("eighty", 80), ("ninety", 90),
];

/// Route designators: the words before a route number, and the short form they become, so
/// "State Rte 161", "SR 161" and "OH 161" give the same key. Matched against the whole
/// name after abbreviations are expanded.
#[rustfmt::skip]
const DESIGNATORS: &[(&[&str], &str)] = &[
    (&["state", "route"], "sr"), (&["state", "highway"], "sr"), (&["state"], "sr"),
    (&["sr"], "sr"), (&["sh"], "sr"), (&["oh"], "sr"), (&["ohio"], "sr"),
    (&["us"], "us"), (&["us", "route"], "us"), (&["us", "highway"], "us"),
    (&["united", "states", "highway"], "us"), (&["united", "states", "route"], "us"),
    (&["county", "road"], "cr"), (&["county", "route"], "cr"), (&["county", "highway"], "cr"),
    (&["county"], "cr"), (&["cr"], "cr"), (&["co", "road"], "cr"), (&["co", "route"], "cr"),
    (&["co", "highway"], "cr"), (&["co"], "cr"),
    (&["township", "road"], "tr"), (&["township", "highway"], "tr"), (&["township"], "tr"),
    (&["twp", "road"], "tr"), (&["twp", "highway"], "tr"), (&["twp"], "tr"), (&["tr"], "tr"),
    (&["th"], "tr"),
    (&["interstate"], "i"), (&["interstate", "highway"], "i"), (&["i"], "i"),
    (&["highway"], "highway"), (&["kings", "highway"], "highway"),
    (&["king", "s", "highway"], "highway"), (&["provincial", "highway"], "highway"),
    (&["route"], "route"),
];

/// Words written both joined and apart ("Middle Sideroad", "Middle Side Road").
const COMPOUNDS: &[(&str, [&str; 2])] = &[
    ("sideroad", ["side", "road"]),
    ("sdrd", ["side", "road"]),
    ("townline", ["town", "line"]),
    ("twnln", ["town", "line"]),
];

/// English and French articles, dropped by [`loose_key`] ("Crois. de la Pétanque").
const ARTICLES: &[&str] = &["d", "de", "des", "du", "l", "la", "le", "les", "the"];

/// Words that make up route designators; [`loose_key`] drops them from numbered names.
const DESIGNATOR_WORDS: &[&str] = &[
    "co",
    "county",
    "cr",
    "i",
    "interstate",
    "sr",
    "state",
    "township",
    "tr",
    "twp",
    "us",
];

/// Words that may follow "st" when it means State ("ST RTE 180").
const ROUTE_WORDS: &[&str] = &["highway", "hwy", "route", "rt", "rte"];

fn lookup<T: Copy>(table: &[(&str, T)], word: &str) -> Option<T> {
    table.iter().find(|(k, _)| *k == word).map(|(_, v)| *v)
}

/// True for a canonical direction word, as [`street_tokens`] produces them.
pub fn is_direction(word: &str) -> bool {
    DIRECTIONS.iter().any(|(_, v)| *v == word)
}

/// The canonical words of a street name, in their original order: abbreviations expanded,
/// French directions in English and ordinals as plain numbers ("Twenty-First" and "21st"
/// both give "21").
pub fn street_tokens(name: &str) -> Vec<String> {
    let mut t: Vec<String> = tokens(name)
        .into_iter()
        .flat_map(|w| match lookup(COMPOUNDS, &w) {
            Some(parts) => parts.iter().map(|p| (*p).to_owned()).collect(),
            None => vec![w],
        })
        .collect();
    let n = t.len();
    for (i, w) in t.iter_mut().enumerate() {
        let canon = if i == 0 || i + 1 == n {
            lookup(DIRECTION_ABBREVIATIONS, w)
        } else {
            None
        }
        .or_else(|| lookup(DIRECTIONS, w));
        if let Some(c) = canon {
            *w = c.to_owned();
        }
    }
    // "st" is State before a route word, Street as the last word before any directions,
    // and Saint elsewhere.
    let last = t.iter().rposition(|w| !is_direction(w)).unwrap_or(0);
    let raw = t.clone();
    for (i, w) in t.iter_mut().enumerate() {
        let next_is_route = raw
            .get(i + 1)
            .is_some_and(|x| ROUTE_WORDS.contains(&x.as_str()));
        let c = match (w.as_str(), i == last) {
            ("st", _) if next_is_route => Some("state"),
            ("st", true) => Some("street"),
            ("st", false) => Some("saint"),
            ("ste", false) => Some("sainte"),
            ("dr", true) => Some("drive"),
            (other, _) => lookup(ABBREVIATIONS, other),
        };
        if let Some(c) = c {
            *w = c.to_owned();
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(t.len());
    for w in t {
        if let Some(n) = lookup(ORDINALS, &w) {
            match out.last().and_then(|p| lookup(TENS, p)) {
                Some(tens) if n < 10 => {
                    out.pop();
                    out.push((tens + n).to_string());
                }
                _ => out.push(n.to_string()),
            }
        } else {
            out.push(strip_ordinal(w));
        }
    }
    out
}

/// "21st" and "21e" → "21"; anything else unchanged.
fn strip_ordinal(w: String) -> String {
    let digits = w.bytes().take_while(u8::is_ascii_digit).count();
    let ordinal = matches!(
        &w[digits..],
        "st" | "nd" | "rd" | "th" | "e" | "er" | "re" | "ere" | "eme" | "ieme"
    );
    if digits > 0 && ordinal {
        w[..digits].to_owned()
    } else {
        w
    }
}

/// Shortens a route designator: `["state", "route", "161"]` → `["sr", "161"]`.
fn designator(t: Vec<String>) -> Vec<String> {
    if t.len() < 2 || !t[t.len() - 1].starts_with(|c: char| c.is_ascii_digit()) {
        return t;
    }
    let prefix = &t[..t.len() - 1];
    match DESIGNATORS
        .iter()
        .find(|(words, _)| words.iter().copied().eq(prefix.iter().map(String::as_str)))
    {
        Some((_, short)) => vec![(*short).to_owned(), t[t.len() - 1].clone()],
        None => t,
    }
}

/// The matching key of a street name: its canonical words in order, route designators
/// shortened ("State Route 161" → "sr 161"), and directions moved to the end and sorted,
/// so "N High St" and "High Street North" agree.
pub fn street_key(name: &str) -> String {
    let (dirs, words): (Vec<String>, Vec<String>) = street_tokens(name)
        .into_iter()
        .partition(|w| is_direction(w));
    let mut dirs = dirs;
    dirs.sort_unstable();
    let mut t = designator(words);
    t.extend(dirs);
    t.join(" ")
}

/// The search tokens of a name, as both the index and the query use them: the words of its
/// [`street_key`] (abbreviations expanded, route designators shortened, ordinals as
/// numbers), each once. Applied to every kind of name, so "Mt Vernon" meets "Mount Vernon"
/// and "St. Louis" meets "Saint Louis". An apostrophe after one letter (or "qu") splits the
/// word, as in French elision ("l'Église" gives "l", "eglise"); any other joins it, so
/// "Tim's" gives "tims" rather than "tim" and "s".
pub fn search_tokens(name: &str) -> Vec<String> {
    let text = without_apostrophes(name);
    let mut out: Vec<String> = Vec::new();
    for w in street_key(&text).split(' ').filter(|w| !w.is_empty()) {
        if !out.iter().any(|o| o == w) {
            out.push(w.to_owned());
        }
    }
    out
}

/// `name` with its apostrophes joining or splitting words, as [`search_tokens`] says.
fn without_apostrophes(name: &str) -> String {
    let mut text = String::with_capacity(name.len());
    let mut run = String::new();
    for c in name.chars() {
        if matches!(c, '\'' | '’') {
            let elision = run.chars().count() == 1 || run.eq_ignore_ascii_case("qu");
            if elision {
                text.push(' ');
            }
            run.clear();
            continue;
        }
        if c.is_alphabetic() {
            run.push(c);
        } else {
            run.clear();
        }
        text.push(c);
    }
    text
}

/// The last word of `text` as typed so far, folded and not expanded ("McDonald's" gives
/// "mcdonalds", "St" "st"): what the search token it may become begins with.
pub fn typed_token(text: &str) -> Option<String> {
    tokens(&without_apostrophes(text)).pop()
}

/// The street type words whose abbreviation begins with `typed` ("blv" gives "boulevard"),
/// at least two letters.
pub fn abbreviated_types(typed: &str) -> Vec<&'static str> {
    let mut out: Vec<&str> = ABBREVIATIONS
        .iter()
        .filter(|(a, _)| typed.len() >= 2 && a.starts_with(typed))
        .map(|&(_, t)| t)
        .filter(|t| TYPES.contains(t) && !t.starts_with(typed))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// The number of an ordinal not yet typed in full: "9t" gives "9", "42n" "42".
pub fn begun_ordinal(typed: &str) -> Option<&str> {
    let digits = typed.bytes().take_while(u8::is_ascii_digit).count();
    let (n, rest) = typed.split_at(digits);
    let teen = n.len() >= 2 && n.as_bytes()[n.len() - 2] == b'1';
    let ending = match n.bytes().last()? {
        b'1' if !teen => "s",
        b'2' if !teen => "n",
        b'3' if !teen => "r",
        _ => "t",
    };
    (rest == ending).then_some(n)
}

/// Whether a search token names a kind of street, a direction or an article rather than
/// saying which one: such tokens may be left out of postings when they are very common.
pub fn is_generic(token: &str) -> bool {
    TYPES.contains(&token) || is_direction(token) || ARTICLES.contains(&token)
}

/// The words [`is_generic`] is true for.
pub fn generic_words() -> impl Iterator<Item = &'static str> {
    let directions = DIRECTIONS.iter().filter(|(k, v)| k == v).map(|(k, _)| *k);
    TYPES
        .iter()
        .copied()
        .chain(directions)
        .chain(ARTICLES.iter().copied())
}

/// A postal code in its display form: a US (or Mexican) five-digit code, from ZIP+4 too
/// ("45201-1234" → "45201"; four digits get the leading zero numeric sources drop), or a
/// Canadian code ("k7l3n6" → "K7L 3N6"). Anything else → `None`.
pub fn postcode(raw: &str) -> Option<String> {
    let s: String = raw
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '\u{a0}'))
        .flat_map(char::to_uppercase)
        .collect();
    let b = s.as_bytes();
    if b.iter().all(u8::is_ascii_digit) {
        let code = match b.len() {
            4 => format!("0{s}"),
            5 | 9 => s[..5].to_owned(),
            _ => return None,
        };
        return (code != "00000").then_some(code);
    }
    let canadian = b.len() == 6
        && b.iter().enumerate().all(|(i, c)| {
            if i % 2 == 0 {
                c.is_ascii_uppercase()
            } else {
                c.is_ascii_digit()
            }
        });
    canadian.then(|| format!("{} {}", &s[..3], &s[3..]))
}

/// The search token of a postal code's display form: "K7L 3N6" → "k7l3n6".
pub fn postcode_token(code: &str) -> String {
    code.chars()
        .filter(|c| *c != ' ')
        .flat_map(char::to_lowercase)
        .collect()
}

/// A looser key from a [`street_key`], for a second matching attempt: street types,
/// directions, articles and (in numbered names) route designators dropped, a plural "s"
/// removed from each word, and the words sorted and run together. So "Valleyvista Dr" meets
/// "Valley Vista Drive", "Jackies Bend" meets "Jackie's Bend", "RD 208" meets "Township
/// Road 208" and "Line 14" meets "14th Line". If nothing would be left, the key itself with
/// spaces removed.
pub fn loose_key(key: &str) -> String {
    let numbered = key
        .split(' ')
        .any(|w| w.starts_with(|c: char| c.is_ascii_digit()));
    let mut words: Vec<&str> = key
        .split(' ')
        .filter(|w| {
            !TYPES.contains(w)
                && !is_direction(w)
                && !ARTICLES.contains(w)
                && *w != "s"
                && !(numbered && DESIGNATOR_WORDS.contains(w))
        })
        .map(|w| match w.strip_suffix('s') {
            Some(stem) if w.len() > 3 && !stem.ends_with('s') => stem,
            _ => w,
        })
        .collect();
    words.sort_unstable();
    if words.is_empty() {
        key.replace(' ', "")
    } else {
        words.concat()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NumberKind {
    /// "123".
    Plain,
    /// "123A", "123 B", "12 bis".
    Letter,
    /// "123 1/2", "123½", "123.5".
    Fraction,
    /// "123-125".
    Range,
    /// On a county's grid: "N7168", "N95W16500", "28W680".
    Grid,
}

impl NumberKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Letter => "letter",
            Self::Fraction => "fraction",
            Self::Range => "range",
            Self::Grid => "grid",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HouseNumber {
    pub number: u32,
    /// Canonical suffix: "" for plain numbers, else e.g. "A", "BIS", "1/2" or "-125". That
    /// of a grid number begins with what is written before `number`, ended by [`BEFORE`]:
    /// "N95W16500" is 16500 with "N95W|", "N7168A" 7168 with "N|A". So `number` is always
    /// the part that grows along the street.
    pub suffix: String,
    pub kind: NumberKind,
}

/// Ends the part of a [`HouseNumber::suffix`] that is written before the number.
pub const BEFORE: char = '|';

/// What a suffix says to write before the number and after it.
pub fn split_suffix(suffix: &str) -> (&str, &str) {
    suffix.split_once(BEFORE).unwrap_or(("", suffix))
}

/// A house number on a grid, as rural Wisconsin and the counties west of Chicago have them:
/// "N7168", "W2328A", "N95W16500", "28W680", "1N050". A number before the letter has at
/// most two digits and three or more after it: "1204E3" is a unit, not a place on a grid.
fn grid_number(s: &str) -> Option<HouseNumber> {
    let letter = |b: u8| matches!(b.to_ascii_uppercase(), b'N' | b'S' | b'E' | b'W');
    let b = s.as_bytes();
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    // The runs: digits, a letter, digits, and perhaps a letter and digits again.
    let first = digits(0);
    let mut at = first;
    let mut last = 0;
    let mut letters = 0;
    while letters < 2 && b.get(at).is_some_and(|&c| letter(c)) {
        let n = digits(at + 1);
        if n == 0 {
            break;
        }
        (last, at) = (at + 1, at + 1 + n);
        letters += 1;
    }
    let run = at - last;
    let shape = if first == 0 {
        letters > 0
    } else {
        letters == 1 && first <= 2 && run >= 3
    };
    let end = &s[at..];
    let one_letter = end.is_empty() || end.len() == 1 && end.as_bytes()[0].is_ascii_alphabetic();
    if !shape || !one_letter || run > 9 {
        return None;
    }
    // "1N050" is not "1N50": the zeros belong to what is written before the number.
    let zeros = b[last..at - 1].iter().take_while(|&&c| c == b'0').count();
    Some(HouseNumber {
        number: s[last..at].parse().ok()?,
        suffix: format!("{}{BEFORE}{end}", &s[..last + zeros]).to_uppercase(),
        kind: NumberKind::Grid,
    })
}

/// Parses a house number. Returns `None` for anything that is not a number with an
/// optional letter, fraction or range suffix or on a grid (e.g. "12-A-3", "Lot 5"); callers
/// count those as normalization exceptions.
pub fn house_number(raw: &str) -> Option<HouseNumber> {
    let s = raw.trim().trim_end_matches('.').replace('½', " 1/2");
    if let Some(h) = grid_number(&s) {
        return Some(h);
    }
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let number: u32 = s[..digits].parse().ok()?;
    let rest = &s[digits..];
    let trimmed = rest.trim_start_matches([' ', '-']);
    let hn = |suffix: String, kind| {
        Some(HouseNumber {
            number,
            suffix,
            kind,
        })
    };
    if trimmed.is_empty() {
        return hn(String::new(), NumberKind::Plain);
    }
    let upper = trimmed.to_uppercase();
    if upper.chars().count() == 1 && upper.chars().all(|c| c.is_ascii_alphabetic())
        || upper == "BIS"
        || upper == "TER"
    {
        return hn(upper, NumberKind::Letter);
    }
    if rest == ".5" {
        return hn("1/2".into(), NumberKind::Fraction);
    }
    if let Some((a, b)) = trimmed.split_once('/')
        && rest.starts_with(' ')
        && !a.is_empty()
        && !b.is_empty()
        && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit())
    {
        return hn(format!("{a}/{b}"), NumberKind::Fraction);
    }
    let after_dash = rest.trim_start().strip_prefix(['-', '–'])?.trim_start();
    if !after_dash.is_empty() && after_dash.bytes().all(|c| c.is_ascii_digit()) {
        return hn(format!("-{after_dash}"), NumberKind::Range);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_accents_and_case() {
        assert_eq!(tokens("Saint-Jérôme"), ["saint", "jerome"]);
        assert_eq!(tokens("  N. High St. "), ["n", "high", "st"]);
        assert_eq!(
            tokens("Côte-des-Neiges–Notre-Dame"),
            ["cote", "des", "neiges", "notre", "dame"]
        );
    }

    #[test]
    fn street_keys_agree_across_spellings() {
        let same = |a: &str, b: &str| assert_eq!(street_key(a), street_key(b), "{a} vs {b}");
        same("N High St", "North High Street");
        same("High St N", "N High Street");
        same("STATE RTE 247", "State Route 247");
        same("SR 161", "OH 161");
        same("US Hwy 23", "US 23");
        same("Co Rd 12", "County Road 12");
        same("Twenty-First Street", "21st St");
        same("Rue Ste-Catherine O", "rue Sainte-Catherine Ouest");
        same("Boul. St-Laurent", "Boulevard Saint-Laurent");
        same("Ch du Lac-Wilson", "Chemin du Lac-Wilson");
        same("ST RTE 180", "SR 180");
        same("N ST RT 741", "State Route 741 North");
        same("SH 231", "SR 231");
        same("S 6 ST", "South 6th Street");
        same("7e Rue E", "7e Rue Est");
        same("1re Avenue", "1 Avenue");
        same("Hwy 7", "Highway 7");
        same(
            "Dr Martin Luther King Jr Dr",
            "Dr Martin Luther King Junior Drive",
        );
        assert_ne!(street_key("N High St"), street_key("S High St"));
        assert_ne!(
            street_key("St Clair Ave"),
            street_key("Clair Street Avenue")
        );
    }

    #[test]
    fn loose_keys_drop_types_and_directions() {
        let loose = |a: &str| loose_key(&street_key(a));
        assert_eq!(loose("Main St W"), "main");
        assert_eq!(loose("Main Avenue"), "main");
        assert_eq!(loose("North Street"), "streetnorth");
        assert_eq!(loose("VALLEYVISTA DR"), loose("Valley Vista Drive"));
        assert_eq!(loose("JACKIES BEND"), loose("Jackie's Bend"));
        assert_eq!(
            loose("BIG RUN BLUFF BLVD"),
            loose("Big Run Bluffs Boulevard")
        );
        assert_eq!(loose("RD 208"), loose("Township Road 208"));
        assert_eq!(loose("E TR 44"), loose("Township Road 44"));
        assert_eq!(loose("du Lac-Wilson CH"), loose("Chemin du Lac-Wilson"));
        assert_eq!(loose("Line 14"), loose("14th Line"));
        assert_eq!(loose("Sideroad Schafer"), loose("Schafer Side Road"));
        assert_eq!(loose("PETANQUE, CROIS DE LA"), loose("Pétanque Crescent"));
        assert_eq!(loose("CHARTLEY PRIV"), loose("Chartley Private"));
        assert_eq!(
            loose("Townline Osprey The Blue Mountains"),
            loose("Osprey-The Blue Mountains Townline")
        );
        assert_ne!(loose("N High St"), loose("Highland Ave"));
    }

    #[test]
    fn search_tokens_agree_across_spellings() {
        let same = |a: &str, b: &str| {
            let (mut x, mut y) = (search_tokens(a), search_tokens(b));
            x.sort();
            y.sort();
            assert_eq!(x, y, "{a} vs {b}");
        };
        same("Mt Vernon", "Mount Vernon");
        same("St. Louis", "Saint Louis");
        same("State Route 161", "OH 161");
        same("N High St", "High Street North");
        same("Montréal", "Montreal");
        assert_eq!(search_tokens("Main Main St"), ["main", "street"]);
        assert_eq!(search_tokens("Tim's"), ["tims"]);
        assert_eq!(
            search_tokens("Rue de l'Église"),
            ["rue", "de", "l", "eglise"]
        );
        assert_eq!(search_tokens("Jackie’s Bend"), ["jackies", "bend"]);
        assert_eq!(typed_token("McDonald's").as_deref(), Some("mcdonalds"));
        assert_eq!(typed_token("Rue de l'Ég").as_deref(), Some("eg"));
        assert_eq!(typed_token("'"), None);
        assert!(is_generic("street") && is_generic("north") && is_generic("de"));
        assert!(!is_generic("main"));
    }

    #[test]
    fn postcodes() {
        assert_eq!(postcode("45201").as_deref(), Some("45201"));
        assert_eq!(postcode("45201-1234").as_deref(), Some("45201"));
        assert_eq!(postcode("452011234").as_deref(), Some("45201"));
        assert_eq!(postcode("2134").as_deref(), Some("02134"));
        assert_eq!(postcode("k7l3n6").as_deref(), Some("K7L 3N6"));
        assert_eq!(postcode("G0M 2A0").as_deref(), Some("G0M 2A0"));
        for bad in ["", "00000", "123", "K7L", "K7L 3N", "7KL 3N6", "ABCDEF"] {
            assert_eq!(postcode(bad), None, "{bad}");
        }
        assert_eq!(postcode_token("K7L 3N6"), "k7l3n6");
    }

    #[test]
    fn house_numbers() {
        let hn = |s: &str| house_number(s).map(|h| (h.number, h.suffix, h.kind));
        use NumberKind::*;
        assert_eq!(hn("123"), Some((123, String::new(), Plain)));
        assert_eq!(hn(" 0123 "), Some((123, String::new(), Plain)));
        assert_eq!(hn("123a"), Some((123, "A".into(), Letter)));
        assert_eq!(hn("123 B"), Some((123, "B".into(), Letter)));
        assert_eq!(hn("12-A"), Some((12, "A".into(), Letter)));
        assert_eq!(hn("12 bis"), Some((12, "BIS".into(), Letter)));
        assert_eq!(hn("123 1/2"), Some((123, "1/2".into(), Fraction)));
        assert_eq!(hn("123½"), Some((123, "1/2".into(), Fraction)));
        assert_eq!(hn("17.5"), Some((17, "1/2".into(), Fraction)));
        assert_eq!(hn("2100."), Some((2100, String::new(), Plain)));
        assert_eq!(hn("123-125"), Some((123, "-125".into(), Range)));
        assert_eq!(hn("123 - 125"), Some((123, "-125".into(), Range)));
        assert_eq!(hn("N7168"), Some((7168, "N|".into(), Grid)));
        assert_eq!(hn("w2328a"), Some((2328, "W|A".into(), Grid)));
        assert_eq!(hn("N95W16500"), Some((16500, "N95W|".into(), Grid)));
        assert_eq!(hn("28W680"), Some((680, "28W|".into(), Grid)));
        assert_eq!(hn("1N050"), Some((50, "1N0|".into(), Grid)));
        assert_eq!(hn("0S123"), Some((123, "0S|".into(), Grid)));
        assert_eq!(hn("12W"), Some((12, "W".into(), Letter)));
        assert_eq!(split_suffix("N95W|A"), ("N95W", "A"));
        assert_eq!(split_suffix("1/2"), ("", "1/2"));
        for bad in [
            "",
            "N 1234",
            "D-9",
            "1204E3",
            "N95W16500E4",
            "W",
            "Lot 5",
            "12-A-3",
            "12 34",
            "1234567890",
            "123/4",
        ] {
            assert_eq!(hn(bad), None, "{bad}");
        }
    }
}

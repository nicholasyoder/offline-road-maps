//! Query parsing (phase 2 step 2.6): the words of a query, with a leading house number, a
//! unit and a postal code taken out. Which words name the street or place and which the
//! town or state is left to [`crate::find`], which tries the plausible readings.

use crate::normalize::{self, HouseNumber, NumberKind};

/// A word of the query as typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    /// A comma follows it.
    pub comma: bool,
}

/// A reading of a leading house number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Number {
    pub number: HouseNumber,
    /// The unit it gives too: Canadian "4-123" is unit 4 at number 123.
    pub unit: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The words left: street or place, then town and state, in order.
    pub words: Vec<Word>,
    /// Readings of the first word as a house number, most likely first; empty if it is not
    /// one. The words then start after it.
    pub numbers: Vec<Number>,
    /// The words read as the number, for the readings without one ("100 Mile House").
    pub lead: Vec<Word>,
    /// "Apt 4", "Unit 101", "#4", "app. 4": the unit as written after its marker.
    pub unit: Option<String>,
    /// A postal code after other words, in display form.
    pub postcode: Option<String>,
    /// The last word is still being typed.
    pub prefix: bool,
}

/// Words that introduce a unit; those in [`NUMBER_ONLY`] only before a number.
const UNIT_MARKERS: &[&str] = &[
    "apt",
    "apartment",
    "app",
    "appt",
    "appartement",
    "unit",
    "suite",
    "ste",
    "bureau",
    "bur",
    "local",
    "room",
    "rm",
    "lot",
    "floor",
    "bldg",
    "building",
];

/// Unit markers that are also something else: Sainte, Bureau (Illinois), a local road.
const NUMBER_ONLY: &[&str] = &["ste", "bureau", "local", "lot", "floor"];

/// Splits on spaces and commas; a comma is kept as a mark on the word before it.
pub fn words(text: &str) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();
    for piece in text.split_inclusive([',', ';']) {
        let comma = piece.ends_with([',', ';']);
        let piece = piece.trim_end_matches([',', ';']);
        let n = out.len();
        out.extend(piece.split_whitespace().map(|w| Word {
            text: w.to_owned(),
            comma: false,
        }));
        if comma && out.len() > n {
            out.last_mut().unwrap().comma = true;
        }
    }
    out
}

fn is_number_like(w: &str) -> bool {
    w.starts_with(|c: char| c.is_ascii_digit())
}

/// "N7168" or "28W680", in either case.
fn is_grid_number(w: &str) -> bool {
    normalize::house_number(w).is_some_and(|h| h.kind == NumberKind::Grid)
}

fn bare(w: &str) -> String {
    w.trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
}

/// "4e" or "1st" followed by a street type word.
fn ordinal_street(first: &str, next: &str) -> bool {
    let lower = first.to_lowercase();
    let digits = lower.bytes().take_while(u8::is_ascii_digit).count();
    let ordinal = matches!(
        &lower[digits..],
        "e" | "er" | "re" | "eme" | "ème" | "ieme" | "ième" | "st" | "nd" | "rd" | "th"
    );
    let typ = normalize::street_tokens(next)
        .first()
        .is_some_and(|t| normalize::is_generic(t) && !normalize::is_direction(t));
    ordinal && typ
}

/// Route designators often written against their number, as the states' codes are too.
const ROUTES: &[&str] = &[
    "a", "i", "us", "sr", "sh", "sth", "cr", "cth", "tr", "fm", "rm", "hwy", "rt", "rte",
];

/// The query with a space between a route's designator and its number ("I75", "US23"), the
/// other way to read it; `None` if it has none.
pub fn split_routes(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 1);
    let mut split = false;
    for piece in text.split_inclusive(|c: char| c.is_whitespace() || matches!(c, ',' | ';')) {
        let word = piece.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';'));
        let letters = word.bytes().take_while(u8::is_ascii_alphabetic).count();
        let (name, number) = word.split_at(letters);
        if (1..=4).contains(&number.len())
            && number.bytes().all(|b| b.is_ascii_digit())
            && (ROUTES.iter().any(|r| r.eq_ignore_ascii_case(name))
                || normalize::state_code(name).is_some())
        {
            split = true;
            out.push_str(name);
            out.push(' ');
            out.push_str(&piece[letters..]);
        } else {
            out.push_str(piece);
        }
    }
    split.then_some(out)
}

/// Abbreviations with a second meaning the search tokens do not know, tried beside the
/// first: "Pt Clinton" is Port Clinton, though "pt" is mostly Point.
const OTHER_MEANINGS: &[(&str, &str)] = &[("pt", "Port"), ("cd", "Ciudad")];

/// The query with [`OTHER_MEANINGS`] written out; `None` if it has none. Only before
/// another word: alone or last, "pt" says too little.
pub fn other_meaning(text: &str) -> Option<String> {
    let mut found = false;
    let words: Vec<&str> = text.split(' ').collect();
    let last = words.iter().rposition(|w| !w.is_empty())?;
    let out: Vec<&str> = words
        .iter()
        .enumerate()
        .map(|(i, &w)| {
            let plain = w.strip_suffix('.').unwrap_or(w);
            match OTHER_MEANINGS
                .iter()
                .find(|(a, _)| i < last && a.eq_ignore_ascii_case(plain))
            {
                Some((_, full)) => {
                    found = true;
                    *full
                }
                None => w,
            }
        })
        .collect();
    found.then(|| out.join(" "))
}

/// How many of the last words name a country ("USA", "United States"), or begin to while
/// it is `typed`.
fn country_words(w: &[Word], typed: bool) -> usize {
    const COUNTRIES: &[&str] = &["usa", "united states", "canada", "mexico", "méxico"];
    let last = |k: usize| -> String {
        w[w.len() - k..]
            .iter()
            .map(|w| w.text.replace('.', "").to_lowercase())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let begins = |k: usize| typed && COUNTRIES.iter().any(|c| c.starts_with(&last(k)));
    match w.len() {
        3.. if begins(2) => 2,
        2.. if begins(1) => 1,
        2.. if matches!(
            last(1).as_str(),
            "usa" | "us" | "canada" | "mexico" | "méxico"
        ) =>
        {
            1
        }
        3.. if last(2) == "united states" => 2,
        _ => 0,
    }
}

/// Whether the last word is a five-digit code (with +4 or not), or the last one or two are
/// a Canadian code.
fn ends_in_postcode(w: &[Word]) -> bool {
    let canadian = |t: &str| normalize::postcode(t).is_some_and(|c| c.contains(' '));
    match w {
        [.., b] if b.text.len() >= 5 && normalize::postcode(&b.text).is_some() => true,
        [.., a, b] => a.text.len() == 3 && canadian(&format!("{}{}", a.text, b.text)),
        _ => false,
    }
}

/// Parses a query. `prefix` says the last word may be incomplete (typing); a trailing space
/// ends it.
pub fn parse(text: &str, prefix: bool) -> Parsed {
    let mut w = words(text);
    let mut p = Parsed {
        prefix: prefix && !text.ends_with(char::is_whitespace) && !w.is_empty(),
        ..Parsed::default()
    };

    // A unit before the house number: "Apt 3, 100 E Broad St", "#3, 100 E Broad St".
    let leading = match &w[..] {
        [a, b, c, _, ..]
            if (a.text == "#" || UNIT_MARKERS.contains(&bare(&a.text).as_str()))
                && (is_number_like(b.text.trim_start_matches('#')) || b.text.len() == 1)
                && is_number_like(&c.text) =>
        {
            2
        }
        [a, b, _, ..] if a.text.starts_with('#') && a.text.len() > 1 && is_number_like(&b.text) => {
            1
        }
        _ => 0,
    };
    if leading > 0 {
        let unit = w[leading - 1].text.trim_start_matches('#').to_owned();
        p.unit = Some(unit);
        w.drain(..leading);
    }

    // A unit marker and its value, anywhere after the first word.
    let mut i = 1;
    while i < w.len() {
        let t = &w[i].text;
        if let Some(rest) = t.strip_prefix('#').filter(|r| !r.is_empty()) {
            p.unit = Some(rest.to_owned());
            if w.remove(i).comma {
                w[i - 1].comma = true;
            }
            continue;
        }
        let marker = bare(t);
        let next = w.get(i + 1);
        let value_next = next.is_some_and(|n| {
            is_number_like(&n.text) || n.text.chars().count() <= 2 || n.text.starts_with('#')
        });
        let unit_marker = t == "#"
            || UNIT_MARKERS.contains(&marker.as_str())
                && value_next
                && (!NUMBER_ONLY.contains(&marker.as_str())
                    || next.is_some_and(|n| is_number_like(&n.text)));
        if unit_marker && let Some(v) = next {
            let value = v
                .text
                .trim_start_matches('#')
                .trim_end_matches('.')
                .to_owned();
            let comma = v.comma;
            p.unit = Some(value);
            w.drain(i..i + 2);
            if comma {
                w[i - 1].comma = true;
            }
            continue;
        }
        i += 1;
    }

    // A country after the postal code, as map sites write addresses, says nothing more.
    let k = country_words(&w, p.prefix);
    if k > 0 && ends_in_postcode(&w[..w.len() - k]) {
        w.truncate(w.len() - k);
    }

    // A postal code after the first word: "45201", "45201-1234", "K7L 3N6", "K7L3N6".
    if w.len() >= 2 {
        let n = w.len();
        let joined = format!("{}{}", w[n - 2].text, w[n - 1].text);
        let canadian2 = n >= 3
            && w[n - 2].text.len() == 3
            && normalize::postcode(&joined).is_some_and(|c| c.contains(' '));
        if canadian2 {
            p.postcode = normalize::postcode(&joined);
            w.truncate(n - 2);
        } else if let Some(code) = normalize::postcode(&w[n - 1].text) {
            // A Canadian code always; five digits after two words or a house number, so
            // "Route 66" and "Highway 40101" keep their numbers.
            let canadian = code.contains(' ');
            let us = w[n - 1].text.len() >= 5 && (n >= 3 || is_number_like(&w[0].text));
            if canadian || us {
                p.postcode = Some(code);
                w.truncate(n - 1);
            }
        }
        if p.postcode.is_some() {
            p.prefix = false;
            if let Some(last) = w.last_mut() {
                last.comma = true;
            }
        }
    } else if w.len() == 1 && normalize::postcode(&w[0].text).is_some_and(|c| c.contains(' ')) {
        // A Canadian code typed as one word stays a word, in token form.
        w[0].text = normalize::postcode_token(&normalize::postcode(&w[0].text).unwrap());
    } else if w.len() == 1
        && w[0].text.len() == 10
        && w[0].text.as_bytes()[5] == b'-'
        && let Some(code) = normalize::postcode(&w[0].text)
    {
        // ZIP+4 alone: the ZIP.
        w[0].text = code;
    }
    // A Canadian code typed as two words, alone: one word.
    if w.len() == 2
        && p.postcode.is_none()
        && w[0].text.len() == 3
        && let Some(code) = normalize::postcode(&format!("{}{}", w[0].text, w[1].text))
        && code.contains(' ')
    {
        w = vec![Word {
            text: normalize::postcode_token(&code),
            comma: false,
        }];
    }

    // A leading house number, with "1/2" as the next word, or a Canadian "unit-number";
    // not an ordinal before a street type ("4e Rue", "12e Avenue").
    let grid = w.len() >= 2 && is_grid_number(&w[0].text);
    if w.len() >= 2
        && (grid || is_number_like(&w[0].text))
        && !ordinal_street(&w[0].text, &w[1].text)
    {
        let first = w[0].text.trim_end_matches(',').to_owned();
        let mut used = 1;
        let mut text = first.clone();
        // "N95 W16500 Main St".
        let joined = format!("{first}{}", w[1].text);
        if grid && w.len() >= 3 && is_grid_number(&w[1].text) && is_grid_number(&joined) {
            text = joined;
            used = 2;
        } else if w[1].text.contains('/') && w.len() >= 3 && !w[0].comma {
            text = format!("{first} {}", w[1].text);
            used = 2;
        }
        if let Some(h) = normalize::house_number(&text) {
            if h.kind == NumberKind::Range
                && let Some(n) = h
                    .suffix
                    .strip_prefix('-')
                    .and_then(|s| s.parse::<u32>().ok())
            {
                p.numbers.push(Number {
                    number: HouseNumber {
                        number: n,
                        suffix: String::new(),
                        kind: NumberKind::Plain,
                    },
                    unit: Some(h.number.to_string()),
                });
            }
            p.numbers.push(Number {
                number: h,
                unit: None,
            });
            // A Range like "123-125" may also be just its first number.
            if p.numbers.len() == 2 {
                let n = p.numbers[1].number.number;
                p.numbers.push(Number {
                    number: HouseNumber {
                        number: n,
                        suffix: String::new(),
                        kind: NumberKind::Plain,
                    },
                    unit: None,
                });
            }
            // "123, rue Principale": the comma ends the number, not a part.
            w[used - 1].comma = false;
            p.lead = w.drain(..used).collect();
        }
    }
    p.words = w;
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(p: &Parsed) -> Vec<&str> {
        p.words.iter().map(|w| w.text.as_str()).collect()
    }

    fn number(p: &Parsed) -> Option<(u32, &str, Option<&str>)> {
        p.numbers
            .first()
            .map(|n| (n.number.number, n.number.suffix.as_str(), n.unit.as_deref()))
    }

    #[test]
    fn splits_words_and_commas() {
        let w = words("123 Main St,  Springfield ,IL");
        let got: Vec<(&str, bool)> = w.iter().map(|w| (w.text.as_str(), w.comma)).collect();
        assert_eq!(
            got,
            [
                ("123", false),
                ("Main", false),
                ("St", true),
                ("Springfield", true),
                ("IL", false)
            ]
        );
    }

    #[test]
    fn parses_addresses() {
        let p = parse("123 Main St, Springfield, IL", false);
        assert_eq!(number(&p), Some((123, "", None)));
        assert_eq!(texts(&p), ["Main", "St", "Springfield", "IL"]);
        assert!(p.postcode.is_none() && p.unit.is_none());

        let p = parse("123A Main St Apt 4 Columbus OH 43215", false);
        assert_eq!(number(&p), Some((123, "A", None)));
        assert_eq!(p.unit.as_deref(), Some("4"));
        assert_eq!(p.postcode.as_deref(), Some("43215"));
        assert_eq!(texts(&p), ["Main", "St", "Columbus", "OH"]);

        let p = parse("123 1/2 Main St", false);
        assert_eq!(number(&p), Some((123, "1/2", None)));
        assert_eq!(texts(&p), ["Main", "St"]);

        let p = parse("4-123 Main St, Kingston ON K7L 3N6", false);
        assert_eq!(number(&p), Some((123, "", Some("4"))));
        assert_eq!(p.numbers[1].number.suffix, "-123");
        assert_eq!(p.postcode.as_deref(), Some("K7L 3N6"));
        assert_eq!(texts(&p), ["Main", "St", "Kingston", "ON"]);

        let p = parse("1200, rue Sainte-Catherine Ouest #300, Montréal", false);
        assert_eq!(number(&p), Some((1200, "", None)));
        assert_eq!(p.unit.as_deref(), Some("300"));
        assert_eq!(texts(&p), ["rue", "Sainte-Catherine", "Ouest", "Montréal"]);
        assert!(p.words[2].comma);

        let p = parse("5 Elm St # 4", false);
        assert_eq!(p.unit.as_deref(), Some("4"));
        assert_eq!(texts(&p), ["Elm", "St"]);

        let p = parse("12 Rue Ste-Anne", false);
        assert!(p.unit.is_none(), "Ste before a name is Sainte");

        let p = parse("4e Rue, Québec", false);
        assert!(p.numbers.is_empty(), "an ordinal street");
        assert_eq!(texts(&p), ["4e", "Rue", "Québec"]);
        assert_eq!(number(&parse("4E Main St", false)), Some((4, "E", None)));
    }

    #[test]
    fn reads_grid_numbers() {
        for (q, n) in [
            ("N7168 County Road F, Fond du Lac, WI", (7168, "N|", None)),
            ("n95w16500 Main St", (16500, "N95W|", None)),
            ("N95 W16500 Main St", (16500, "N95W|", None)),
            ("28W680 Main St, Warrenville", (680, "28W|", None)),
            ("1n050 Main St", (50, "1N0|", None)),
            ("28W680", (0, "", None)),
        ] {
            let p = parse(q, false);
            assert_eq!(number(&p).unwrap_or((0, "", None)), n, "{q}");
        }
        // The words stay, for the reading without a number ("E470 Toll Road").
        let p = parse("E470 Toll Road", true);
        assert_eq!(p.lead[0].text, "E470");
        // A direction before a numbered street.
        assert!(parse("N 9 St", false).numbers.is_empty());
    }

    #[test]
    fn leaves_out_the_country_after_a_postal_code() {
        for q in [
            "123 Main St, Columbus, OH 43215, USA",
            "123 Main St Columbus OH 43215-1234 United States",
        ] {
            let p = parse(q, true);
            assert_eq!(p.postcode.as_deref(), Some("43215"), "{q}");
            assert_eq!(texts(&p), ["Main", "St", "Columbus", "OH"], "{q}");
        }
        let p = parse("4 Main St, Kingston, ON K7L 3N6, Canada", true);
        assert_eq!(p.postcode.as_deref(), Some("K7L 3N6"));
        assert_eq!(texts(&p), ["Main", "St", "Kingston", "ON"]);
        // With no code, it may say which Paris.
        assert_eq!(texts(&parse("Paris, Canada", true)), ["Paris", "Canada"]);
        assert_eq!(texts(&parse("USA", true)), ["USA"]);
        assert_eq!(texts(&parse("43215-1234", true)), ["43215"]);
    }

    #[test]
    fn a_town_is_not_a_unit() {
        let p = parse("5 Main St, Bureau, IL", false);
        assert_eq!(p.unit, None);
        assert_eq!(texts(&p), ["Main", "St", "Bureau", "IL"]);
        let p = parse("5 Main St Floor 3, Columbus", false);
        assert_eq!(p.unit.as_deref(), Some("3"));
        assert_eq!(texts(&p), ["Main", "St", "Columbus"]);
    }

    #[test]
    fn reads_a_leading_unit() {
        for (q, unit) in [
            ("Apt 3, 100 E Broad St, Columbus", "3"),
            ("Suite B 100 E Broad St, Columbus", "B"),
            ("#3 100 E Broad St, Columbus", "3"),
            ("Unit #3, 100 E Broad St, Columbus", "3"),
        ] {
            let p = parse(q, true);
            assert_eq!(p.unit.as_deref(), Some(unit), "{q}");
            assert_eq!(number(&p), Some((100, "", None)), "{q}");
            assert_eq!(texts(&p), ["E", "Broad", "St", "Columbus"], "{q}");
        }
        for q in ["Lot 5 Road", "Unit 5 Main St", "Ste Anne 4 Road", "Local 5"] {
            assert_eq!(parse(q, true).unit, None, "{q}");
        }
    }

    #[test]
    fn a_country_being_typed_after_a_postal_code_says_nothing() {
        for end in ["U", "US", "Uni", "United", "United Sta", "USA"] {
            let p = parse(&format!("123 Main St, Columbus, OH 43215, {end}"), true);
            assert_eq!(p.postcode.as_deref(), Some("43215"), "{end}");
            assert_eq!(texts(&p), ["Main", "St", "Columbus", "OH"], "{end}");
        }
    }

    #[test]
    fn writes_out_other_meanings() {
        assert_eq!(other_meaning("Pt Clinton").as_deref(), Some("Port Clinton"));
        assert_eq!(
            other_meaning("cd. Juarez").as_deref(),
            Some("Ciudad Juarez")
        );
        for q in ["Pt", "West Pt ", "Point Clinton", "", " "] {
            assert_eq!(other_meaning(q), None, "{q}");
        }
    }

    #[test]
    fn splits_a_route_from_its_number() {
        assert_eq!(
            split_routes("US23, Columbus").as_deref(),
            Some("US 23, Columbus")
        );
        assert_eq!(split_routes("5 cr12 ").as_deref(), Some("5 cr 12 "));
        assert_eq!(split_routes("PA28").as_deref(), Some("PA 28"));
        assert_eq!(split_routes("A40").as_deref(), Some("A 40"));
        for q in ["I-75", "US 23", "K7L3N6", "N5678 Rd", "i", "Å23", ""] {
            assert_eq!(split_routes(q), None, "{q}");
        }
    }

    #[test]
    fn keeps_numbers_that_name_things() {
        let p = parse("Route 66", false);
        assert!(p.numbers.is_empty() && p.postcode.is_none());
        assert_eq!(texts(&p), ["Route", "66"]);
        let p = parse("45201", false);
        assert!(p.numbers.is_empty() && p.postcode.is_none());
        assert_eq!(texts(&p), ["45201"]);
        let p = parse("K7L 3N6", true);
        assert_eq!(texts(&p), ["k7l3n6"]);
        let p = parse("100 Kingston", true);
        assert_eq!(number(&p), Some((100, "", None)));
        assert_eq!(texts(&p), ["Kingston"]);
        assert!(p.prefix);
        assert!(!parse("100 Kingston ", true).prefix);
    }
}

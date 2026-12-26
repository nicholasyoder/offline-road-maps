//! Coordinates as text: how the app shows a point, and reading what people paste ("39.96,
//! -83.0", "39.96000° N, 83.00000° W", "39°57'36\"N 82°59'59.6\"W", "N39 57.600 W083 00.000").

/// `40.12345° N, 83.12345° W`.
pub fn lonlat_text(lon: f64, lat: f64) -> String {
    let ns = if lat < 0.0 { 'S' } else { 'N' };
    let ew = if lon < 0.0 { 'W' } else { 'E' };
    format!("{:.5}° {ns}, {:.5}° {ew}", lat.abs(), lon.abs())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token {
    Number {
        value: f64,
        decimals: bool,
        signed: bool,
    },
    /// A degree, minute or second sign: 0, 1, 2.
    Mark(usize),
    /// `n`, `s`, `e` or `w`.
    Side(char),
    Comma,
}

fn lex(text: &str) -> Option<Vec<Token>> {
    let text = text.trim().trim_end_matches([',', ';', '.']);
    let text = match text.strip_prefix('(') {
        Some(t) => t.strip_suffix(')')?,
        None => text,
    };
    // Two minute signs are a second sign.
    let text = text.replace("''", "\"").replace("’’", "\"");
    let mut out = Vec::new();
    let mut rest = text.as_str();
    while let Some(c) = rest.chars().next() {
        let mut used = c.len_utf8();
        match c {
            _ if c.is_whitespace() => {}
            ',' | ';' => out.push(Token::Comma),
            '°' | 'º' | '˚' => out.push(Token::Mark(0)),
            '\'' | '’' | '′' | '‘' => out.push(Token::Mark(1)),
            '"' | '”' | '″' | '“' => out.push(Token::Mark(2)),
            'n' | 'N' | 's' | 'S' | 'e' | 'E' | 'w' | 'W' => {
                out.push(Token::Side(c.to_ascii_lowercase()));
            }
            '-' | '+' | '−' | '0'..='9' => {
                let signed = !c.is_ascii_digit();
                let digits = if signed { &rest[used..] } else { rest };
                let n = digits
                    .bytes()
                    .take_while(|b| b.is_ascii_digit() || *b == b'.')
                    .count();
                if !digits.starts_with(|c: char| c.is_ascii_digit()) {
                    return None;
                }
                let value: f64 = digits[..n].parse().ok()?;
                out.push(Token::Number {
                    value: if signed && c != '+' { -value } else { value },
                    decimals: digits[..n].contains('.'),
                    signed,
                });
                used = if signed { used + n } else { n };
            }
            _ => return None,
        }
        rest = &rest[used..];
    }
    Some(out)
}

/// One half of a pair: the degrees, its side if given, and how it was written.
struct Angle {
    degrees: f64,
    side: Option<char>,
    parts: usize,
    decimals: bool,
    signed: bool,
    marked: bool,
}

fn angle(tokens: &[Token]) -> Option<Angle> {
    let (side, tokens) = match tokens {
        [Token::Side(c), rest @ ..] | [rest @ .., Token::Side(c)] => (Some(*c), rest),
        _ => (None, tokens),
    };
    let mut a = Angle {
        degrees: 0.0,
        side,
        parts: 0,
        decimals: false,
        signed: false,
        marked: false,
    };
    let mut minus = false;
    let mut it = tokens.iter().peekable();
    while let Some(t) = it.next() {
        let Token::Number {
            value,
            decimals,
            signed,
        } = *t
        else {
            return None;
        };
        // Only the last part has decimals; only the first a sign.
        if a.parts > 2 || a.decimals || a.parts > 0 && (signed || value >= 60.0) {
            return None;
        }
        if let Some(Token::Mark(m)) = it.peek() {
            if *m != a.parts {
                return None;
            }
            a.marked = true;
            it.next();
        }
        if a.parts == 0 {
            minus = signed && value.is_sign_negative();
            a.signed = signed;
        }
        a.degrees += value.abs() / [1.0, 60.0, 3600.0][a.parts];
        a.decimals = decimals;
        a.parts += 1;
    }
    if a.parts == 0 {
        return None;
    }
    if minus || matches!(side, Some('s' | 'w')) {
        a.degrees = -a.degrees;
    }
    Some(a)
}

/// Where the second half starts, and after how many tokens the first ends.
fn halves(t: &[Token]) -> Option<(&[Token], &[Token])> {
    let at = |f: fn(&Token) -> bool| t.iter().enumerate().filter(move |(_, t)| f(t));
    let mut commas = at(|t| *t == Token::Comma).map(|(i, _)| i);
    if let Some(i) = commas.next() {
        return commas.next().is_none().then(|| (&t[..i], &t[i + 1..]));
    }
    let sides: Vec<usize> = at(|t| matches!(t, Token::Side(_)))
        .map(|(i, _)| i)
        .collect();
    let i = match sides[..] {
        // "N 39.9 W 83.0": before the second; "39.9 N 83.0 W": after the first.
        [0, second] => second,
        [first, _] => first + 1,
        [] => {
            let degrees: Vec<usize> = at(|t| *t == Token::Mark(0)).map(|(i, _)| i).collect();
            match (degrees[..].len(), t.len()) {
                (2, _) => degrees[1] - 1,
                (0, 2) => 1,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((&t[..i], &t[i..]))
}

/// The point `text` gives as `(latitude, longitude)`, if it is a pair of coordinates and
/// nothing else. Latitude first, unless letters say otherwise. Whole numbers alone are not
/// enough: "50 N 100 W" is an address in Utah, and "12 40" may be anything; they need a
/// degree sign, decimals, or a comma and a minus sign ("40, -83").
pub fn parse(text: &str) -> Option<(f64, f64)> {
    let tokens = lex(text)?;
    let (a, b) = halves(&tokens)?;
    let (a, b) = (angle(a)?, angle(b)?);
    let comma = tokens.contains(&Token::Comma);
    let both_decimal = a.decimals && b.decimals;
    let clear = match (a.side, b.side) {
        (Some(_), Some(_)) => a.marked && b.marked || both_decimal,
        (None, None) if a.marked || b.marked => a.marked && b.marked,
        (None, None) => {
            a.parts == 1
                && b.parts == 1
                && (both_decimal || (a.signed || b.signed) && (comma || a.decimals || b.decimals))
        }
        _ => false,
    };
    if !clear {
        return None;
    }
    let (lat, lon) = match (a.side, b.side) {
        (Some('n' | 's') | None, Some('e' | 'w') | None) => (a.degrees, b.degrees),
        (Some('e' | 'w'), Some('n' | 's')) => (b.degrees, a.degrees),
        _ => return None,
    };
    (lat.abs() <= 90.0 && lon.abs() <= 180.0).then_some((lat, lon))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pasted_coordinates() {
        for t in [
            "39.96, -83.0",
            "39.96,-83.0",
            " 39.960000, -83.000000 ",
            "39.96 -83.0",
            "39.96 −83.0",
            "(39.96, -83.0)",
            "39.96, -83",
            "39.96000° N, 83.00000° W",
            "39.96° N 83.0° W",
            "39.96N 83.0W",
            "39.96 n, 83.0 w",
            "N 39.96 W 83.0",
            "83.0 W, 39.96 N",
            "39.96°, -83.0°",
            "39.96° -83.0°",
            "39°57'36.0\"N 83°00'00.0\"W",
            "39°57′36″N 83°0′0″W",
            "39° 57' 36'' N, 83° 0' 0'' W",
            "39°57.6'N 83°0.0'W",
            "N39 57.600 W083 00.000",
        ] {
            let (lat, lon) = parse(t).unwrap_or_else(|| panic!("{t}"));
            assert!(
                (lat - 39.96).abs() < 1e-9 && (lon + 83.0).abs() < 1e-9,
                "{t}: {lat} {lon}"
            );
        }
        assert_eq!(parse("40, -83"), Some((40.0, -83.0)));
        assert_eq!(parse("-0.5, 10.25"), Some((-0.5, 10.25)));
        assert_eq!(parse("0°30'S 78°30'W"), Some((-0.5, -78.5)));
        // What the app shows and copies.
        assert_eq!(
            parse(&lonlat_text(-83.12345, 40.12345)),
            Some((40.12345, -83.12345))
        );
    }

    #[test]
    fn leaves_other_queries_alone() {
        for t in [
            "",
            "43215",
            "43215-1234",
            "39.96",
            "39.96,",
            "40 83",
            "40, 83",
            "4 -123",
            "4-123",
            "50 N 100 W",
            "50 N, 100 W",
            "100 E",
            "E 9",
            "12 E 9 N",
            "5.5 Road",
            "3 1/2 Road 2",
            "40.7128,-83.0060 Main St",
            "95.0, -83.0",
            "39.96, -183.0",
            "39.96, -83.0, 12.5",
            "39.96 N 83.0 S",
            "39°75' N 83°0' W",
            "39.9.6, -83.0",
            "1 2 3 4",
            "K7L 3N6",
            "- , -",
            "°",
            "🏠",
        ] {
            assert_eq!(parse(t), None, "{t}");
        }
    }
}

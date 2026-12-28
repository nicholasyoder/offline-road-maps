//! What each stage read of each source, what it kept, and what it dropped and why, with a
//! few samples ([`Tally`]). `build` prints them ([`Report::print`]), beside those of the last
//! build of the same pack, which it finds in the file the last build left next to it
//! ([`Report::save`]). A new way to drop something should count here: that is how losses are
//! noticed (docs/dev/review-2026-12/builder-data.md, F6).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

/// Samples kept per reason, and how much of each.
const SAMPLES: usize = 5;
const SAMPLE_CHARS: usize = 60;

type Reason = Cow<'static, str>;

/// How many things had a reason, and some of them: the distinct samples with the lowest
/// hashes, which are the same in whatever order they come, and no one kind of them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "Saved", into = "Saved")]
pub struct Count {
    pub n: u64,
    samples: BTreeSet<(u64, String)>,
}

/// [`Count`] in a file.
#[derive(Serialize, Deserialize)]
struct Saved {
    count: u64,
    samples: Vec<String>,
}

impl From<Saved> for Count {
    fn from(s: Saved) -> Self {
        let mut c = Self {
            n: s.count,
            ..Self::default()
        };
        s.samples.iter().for_each(|t| c.sample(t));
        c
    }
}

impl From<Count> for Saved {
    fn from(c: Count) -> Self {
        Self {
            count: c.n,
            samples: c.samples().map(str::to_owned).collect(),
        }
    }
}

impl Count {
    fn sample(&mut self, text: &str) {
        let text = match text.char_indices().nth(SAMPLE_CHARS) {
            Some((end, _)) => &text[..end],
            None => text,
        };
        let hash = xxh3_64(text.as_bytes());
        let full = self.samples.len() >= SAMPLES;
        if text.is_empty() || full && self.samples.last().is_some_and(|s| s.0 <= hash) {
            return;
        }
        self.samples.insert((hash, text.to_owned()));
        if self.samples.len() > SAMPLES {
            self.samples.pop_last();
        }
    }

    fn merge(&mut self, o: &Count) {
        self.n += o.n;
        self.samples.extend(o.samples.iter().cloned());
        while self.samples.len() > SAMPLES {
            self.samples.pop_last();
        }
    }

    pub fn samples(&self) -> impl Iterator<Item = &str> {
        self.samples.iter().map(|s| s.1.as_str())
    }
}

/// What was read of a source, and what became of it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Tally {
    pub read: u64,
    pub kept: u64,
    /// Not in the pack, by reason.
    pub dropped: BTreeMap<Reason, Count>,
    /// Kept, but not whole or not as given, by reason.
    pub changed: BTreeMap<Reason, Count>,
}

impl Tally {
    pub fn keep(&mut self) {
        self.read += 1;
        self.kept += 1;
    }

    /// One read and dropped; `sample` says which one it was.
    pub fn drop(&mut self, reason: &'static str, sample: &str) {
        self.read += 1;
        self.lose(reason, sample);
    }

    /// Like [`Tally::drop`], for one that is counted in [`Tally::read`] already.
    pub fn lose(&mut self, reason: &'static str, sample: &str) {
        let c = self.dropped.entry(Cow::Borrowed(reason)).or_default();
        c.n += 1;
        c.sample(sample);
    }

    /// `n` dropped that are counted in [`Tally::read`] already, without samples.
    pub fn lose_n(&mut self, reason: &'static str, n: u64) {
        if n > 0 {
            self.dropped.entry(Cow::Borrowed(reason)).or_default().n += n;
        }
    }

    /// One of the kept that lost something.
    pub fn change(&mut self, reason: &'static str, sample: &str) {
        let c = self.changed.entry(Cow::Borrowed(reason)).or_default();
        c.n += 1;
        c.sample(sample);
    }

    pub fn merge(&mut self, o: &Tally) {
        self.read += o.read;
        self.kept += o.kept;
        for (mine, theirs) in [
            (&mut self.dropped, &o.dropped),
            (&mut self.changed, &o.changed),
        ] {
            for (reason, c) in theirs {
                mine.entry(reason.clone()).or_default().merge(c);
            }
        }
    }

    #[cfg(test)]
    pub fn dropped(&self, reason: &str) -> u64 {
        self.dropped.get(reason).map_or(0, |c| c.n)
    }

    fn is_empty(&self) -> bool {
        self.read == 0 && self.dropped.is_empty() && self.changed.is_empty()
    }
}

/// The tallies of a build, by `stage/source` or `stage/source/part` (a state, a file).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Report(BTreeMap<String, Tally>);

impl Report {
    pub fn add(&mut self, key: impl Into<String>, t: &Tally) {
        if !t.is_empty() {
            self.0.entry(key.into()).or_default().merge(t);
        }
    }

    pub fn append(&mut self, o: &Report) {
        for (key, t) in &o.0 {
            self.add(key.as_str(), t);
        }
    }

    /// The tallies with those of a source's parts added up. Tallies of single files are left
    /// out: they repeat what their source's have.
    fn by_source(&self) -> BTreeMap<String, Tally> {
        let mut out = Report::default();
        for (key, t) in self.0.iter().filter(|(k, _)| !k.starts_with(FILES)) {
            let source: Vec<&str> = key.splitn(3, '/').take(2).collect();
            out.add(source.join("/"), t);
        }
        out.0
    }

    /// Loads what [`Report::save`] wrote; `None` if there is no such file, or it is not one.
    pub fn load(path: &Path) -> Option<Self> {
        toml::from_str(&std::fs::read_to_string(path).ok()?).ok()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = format!(
            "# What the last build of this pack read, kept and dropped. The next build compares\n\
             # itself with it; the program does not need it.\n\n{}",
            toml::to_string_pretty(self)?
        );
        std::fs::write(path, text).with_context(|| format!("write {}", path.display()))
    }

    /// Prints a line per source and one per reason, with the numbers of the build `last` where
    /// they were clearly different, and the files that need a look.
    pub fn print(&self, last: Option<&Report>) {
        for line in self.lines(last) {
            eprintln!("  {line}");
        }
    }

    fn lines(&self, last: Option<&Report>) -> Vec<String> {
        let was = last.map(Report::by_source);
        let mut out = vec![format!(
            "read, kept and dropped{}:",
            match last {
                Some(_) => ", and what the last build had where that was different",
                None => " (no earlier build to compare with)",
            }
        )];
        let now = self.by_source();
        for (key, t) in &now {
            let old = was
                .as_ref()
                .map(|w| w.get(key).cloned().unwrap_or_default());
            let (stage, source) = key.split_once('/').unwrap_or((key, ""));
            out.push(format!(
                "  {stage}, {source}: {} read, {} kept",
                with_last(t.read, old.as_ref().map(|o| o.read)),
                with_last(t.kept, old.as_ref().map(|o| o.kept)),
            ));
            for (what, list, old) in [
                ("", &t.dropped, old.as_ref().map(|o| &o.dropped)),
                ("kept, but ", &t.changed, old.as_ref().map(|o| &o.changed)),
            ] {
                let mut list: Vec<_> = list.iter().collect();
                list.sort_by_key(|(_, c)| std::cmp::Reverse(c.n));
                for (reason, c) in list {
                    let before = old.map(|o| o.get(reason).map_or(0, |c| c.n));
                    let samples: Vec<&str> = c.samples().collect();
                    let samples = match samples.is_empty() {
                        true => String::new(),
                        false => format!(": {}", samples.join(" | ")),
                    };
                    let n = with_last(c.n, before);
                    out.push(format!("    {n} {what}{reason}{samples}"));
                }
                // What the last build dropped and this one does not.
                for (reason, c) in old.into_iter().flatten() {
                    let gone = !t.dropped.contains_key(reason) && !t.changed.contains_key(reason);
                    if gone && c.n > 0 {
                        out.push(format!("    0 (was {}) {what}{reason}", c.n));
                    }
                }
            }
        }
        for key in was.iter().flat_map(|w| w.keys()) {
            if !now.contains_key(key) {
                out.push(format!(
                    "  {}: nothing read any more",
                    key.replace('/', ", ")
                ));
            }
        }
        let files = self.0.iter().filter(|(k, _)| k.starts_with(FILES));
        for (key, t) in files {
            for (reason, c) in &t.dropped {
                let samples: Vec<&str> = c.samples().collect();
                out.push(format!(
                    "  look at {}: {reason} in {} of {} records: {}",
                    &key[FILES.len()..],
                    c.n,
                    t.read,
                    samples.join(" | ")
                ));
            }
        }
        out
    }
}

/// The start of the keys of single files that lost a lot.
pub const FILES: &str = "files/";

/// `n`, and what it was in the last build if that was more than 2% and 10 away.
fn with_last(n: u64, was: Option<u64>) -> String {
    match was {
        Some(w) if n.abs_diff(w) > 10.max(w / 50) => format!("{n} (was {w})"),
        _ => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_do_not_depend_on_the_order() {
        let words: Vec<String> = (0..100).map(|i| format!("N{i}")).collect();
        let mut whole = Tally::default();
        words.iter().for_each(|w| whole.drop("odd", w));
        let mut parts = Tally::default();
        for half in words.rchunks(37) {
            let mut t = Tally::default();
            half.iter().rev().for_each(|w| t.drop("odd", w));
            parts.merge(&t);
        }
        assert_eq!(whole, parts);
        assert_eq!((whole.read, whole.dropped("odd")), (100, 100));
        assert_eq!(whole.dropped["odd"].samples().count(), SAMPLES);
        // The same one again is no new sample, and a long one is cut.
        let mut t = Tally::default();
        t.drop("odd", "x");
        t.drop("odd", "x");
        t.change("long", &"é".repeat(500));
        assert_eq!(t.dropped["odd"].samples().count(), 1);
        let long = t.changed["long"].samples().next().unwrap();
        assert_eq!(long.chars().count(), SAMPLE_CHARS);
    }

    #[test]
    fn a_report_is_saved_and_compared() {
        let mut t = Tally::default();
        (0..1000).for_each(|_| t.keep());
        (0..50).for_each(|_| t.drop("no number", ""));
        t.drop("number not understood", "N7168");
        let mut last = Report::default();
        last.add("addresses/openaddresses/US-WI", &t);
        last.add("addresses/openaddresses/US-IL", &t);
        let mut file = Tally::default();
        file.drop("number not understood", "N7168");
        last.add(format!("{FILES}us/wi/a.geojson.gz"), &file);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.report.toml");
        assert!(Report::load(&path).is_none());
        last.save(&path).unwrap();
        assert_eq!(Report::load(&path).unwrap(), last);

        let alone = last.lines(None).join("\n");
        assert!(alone.contains("openaddresses: 2102 read, 2000 kept"));
        assert!(alone.contains("    100 no number\n"), "{alone}");
        assert!(alone.contains("2 number not understood: N7168"));
        assert!(alone.contains("look at us/wi/a.geojson.gz"));
        // The same again: nothing to compare. Less lost: it says what it was.
        assert!(!last.lines(Some(&last)).join("\n").contains("(was"));
        let mut now = Report::default();
        t.dropped.remove("no number");
        now.add("addresses/openaddresses/US-WI", &t);
        let lines = now.lines(Some(&last)).join("\n");
        assert!(lines.contains("1000 (was 2000) kept"), "{lines}");
        assert!(lines.contains("0 (was 100) no number"), "{lines}");
        let none = Report::default().lines(Some(&last)).join("\n");
        assert!(none.contains("addresses, openaddresses: nothing read any more"));
    }
}

//! Lists of strings in one piece of text, and the [`Interner`] that fills them.

use std::hash::BuildHasher;

use foldhash::fast::FixedState;
use hashbrown::HashTable;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// A list of strings in one piece of text. Millions of small strings that outlive the data
/// around them would keep the allocator's half-empty pages from going back to the system.
#[derive(Default, Serialize, Deserialize)]
pub struct Names {
    text: String,
    /// Where each ends in `text`; it starts where the one before ends.
    end: Vec<u32>,
}

impl Names {
    pub fn push(&mut self, s: &str) {
        self.text.push_str(s);
        self.end
            .push(u32::try_from(self.text.len()).expect("under 4 GiB of names"));
    }

    pub fn len(&self) -> usize {
        self.end.len()
    }

    pub fn get(&self, i: u32) -> &str {
        let i = i as usize;
        let from = i.checked_sub(1).map_or(0, |p| self.end[p]);
        &self.text[from as usize..self.end[i] as usize]
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        (0..self.len() as u32).map(|i| self.get(i))
    }

    pub fn par_iter(&self) -> impl IndexedParallelIterator<Item = &str> {
        (0..self.len() as u32).into_par_iter().map(|i| self.get(i))
    }
}

impl<S: AsRef<str>> FromIterator<S> for Names {
    fn from_iter<I: IntoIterator<Item = S>>(list: I) -> Self {
        let mut names = Self::default();
        for s in list {
            names.push(s.as_ref());
        }
        names
    }
}

/// Distinct strings, numbered in the order they first came. 0 is the empty string.
#[derive(Serialize, Deserialize)]
pub struct Interner {
    pub names: Names,
    /// The numbers, found by their strings' hashes.
    #[serde(skip)]
    ids: HashTable<u32>,
}

fn hash(s: &str) -> u64 {
    FixedState::default().hash_one(s)
}

impl Interner {
    pub fn new() -> Self {
        let mut i = Self {
            names: Names::default(),
            ids: HashTable::new(),
        };
        i.intern("");
        i
    }

    pub fn intern(&mut self, s: &str) -> u32 {
        let names = &self.names;
        let h = hash(s);
        if let Some(&id) = self.ids.find(h, |&id| names.get(id) == s) {
            return id;
        }
        let id = names.len() as u32;
        self.ids.insert_unique(h, id, |&id| hash(names.get(id)));
        self.names.push(s);
        id
    }

    /// The numbers here of all of `names`.
    pub fn intern_all(&mut self, names: &Names) -> Vec<u32> {
        names.iter().map(|s| self.intern(s)).collect()
    }

    /// Frees the lookup table: only `names` is used from here on.
    pub fn freeze(&mut self) {
        self.ids = HashTable::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_numbered_once() {
        let mut i = Interner::new();
        let words: Vec<String> = (0..1000).map(|n| format!("é{n}")).collect();
        for (n, w) in words.iter().enumerate() {
            assert_eq!(i.intern(w), n as u32 + 1);
        }
        assert_eq!((i.intern(""), i.intern("é7")), (0, 8));
        assert_eq!(i.names.len(), 1001);
        assert!(i.names.iter().skip(1).eq(words.iter()));

        let mut other = Interner::new();
        other.intern("é2");
        let ids = other.intern_all(&["é1", "", "é2", "é1"].into_iter().collect());
        assert_eq!(ids, [2, 0, 1, 2]);
    }
}

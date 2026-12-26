//! The trip shown, kept in `session.toml` beside `config.toml` a few seconds after each
//! change and when the app closes, and shown again at the next start: closing the app, a
//! crash or a flat battery does not lose it (roadmap step 7.2). It is a trip file with what
//! those leave out: which ends a trip without both has, and the saved trip it belongs to.
//!
//! Two copies of the app keep a session each: the first has `session.toml`, the next
//! `session-2.toml`, and so on. A lock held on `session.lock` (`session-2.lock`), which the
//! system lets go of however the app ends, says which are taken.
//!
//! A trip that itself brings the app down would do so at every start: the lock's file counts
//! the crashes in a row within [`SETTLED`] of showing it ([`crashed`]), and after [`TRIES`]
//! the session is set aside.

use std::fs::{File, TryLockError};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config;
use crate::files;
use crate::routing::TripDoc;
use crate::saver::Saver;
use crate::trips::{Named, TripFile};

const VERSION: u32 = 1;
/// How long after a change the trip is written: changes made meanwhile go with it.
const AFTER: Duration = Duration::from_secs(2);
/// The most copies of the app that each keep a session.
const COPIES: usize = 9;
/// A trip shown this long did not bring the app down.
const SETTLED: Duration = Duration::from_secs(15);
const TRIES: u32 = 2;

/// While a trip from the last session is not [`SETTLED`]: the lock's file, and the crashes in a
/// row that one now would make.
static TRYING: Mutex<Option<(File, u32)>> = Mutex::new(None);

/// Called when the app crashes: counts it against the trip just restored, if there is one.
pub fn crashed() {
    // Not waited for: the thread that crashed may hold it.
    if let Ok(mut t) = TRYING.try_lock()
        && let Some((lock, n)) = t.as_mut()
    {
        set_tries(lock, *n);
    }
}

#[derive(Serialize, Deserialize)]
struct SessionFile {
    version: u32,
    /// Whether the first stop is the start, and the last the destination.
    start: bool,
    destination: bool,
    /// The saved trip it belongs to, stored as the config stores the map's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saved_as: Option<PathBuf>,
    trip: TripFile,
}

/// Keeps the session's file up to date with the trip.
pub struct Session {
    path: PathBuf,
    exe_dir: PathBuf,
    /// Held for as long as the app runs.
    lock: Option<File>,
    /// Since when a trip from the last session is shown, until it is [`SETTLED`].
    trying: Option<Instant>,
    /// The crashes in a row it had before.
    tries: u32,
    /// Whether [`TRYING`] is this one's.
    watched: bool,
    /// The trip as last written, or as it was at the start.
    kept: TripDoc,
    /// When the trip was first seen to differ from it.
    changed: Option<Instant>,
}

impl Session {
    /// Takes a session file in `dir` (the config's folder) and puts the trip in it, if it
    /// has stops, in `trip`. With none there yet, the one in `seed`, the folder of a locked
    /// stick, is read, as its config is. Also returns what to tell the user, when it could not be read.
    pub fn start(
        dir: &Path,
        seed: Option<&Path>,
        exe_dir: &Path,
        trip: &mut TripDoc,
    ) -> (Self, Option<String>) {
        let (path, mut lock) = claim(dir);
        let from = match seed.map(|s| s.join("session.toml")) {
            Some(s) if !path.exists() => s,
            _ => path.clone(),
        };
        let tries = lock.as_mut().map_or(0, tries);
        let restored = match tries < TRIES {
            true => read(&from, exe_dir, trip),
            false => Err(format!(
                "{}: the app crashed soon after showing it, {tries} times in a row",
                from.display()
            )),
        };
        let trying = trip.has_stops().then(Instant::now);
        if let (None, Some(l)) = (trying, &mut lock) {
            set_tries(l, 0);
        }
        let note = match restored {
            Ok(()) => None,
            Err(e) => Some(format!(
                "The trip open last time could not be restored: {} {}.",
                e.trim_end_matches('.').replace('\n', " "),
                files::set_aside(&from)
            )),
        };
        let s = Self {
            path,
            exe_dir: exe_dir.to_path_buf(),
            lock,
            trying,
            tries,
            watched: false,
            kept: trip.clone(),
            changed: None,
        };
        (s, note)
    }

    /// Called every frame: has `trip` written once it has been changed for a while. Returns
    /// how long until it wants to be asked again.
    pub fn keep(&mut self, trip: &TripDoc, pack: &str, saver: &Saver) -> Option<Duration> {
        let settle = self
            .trying
            .and_then(|t| SETTLED.checked_sub(t.elapsed()))
            .filter(|w| !w.is_zero());
        if self.trying.is_some() && settle.is_none() {
            self.settle();
        }
        if *trip == self.kept {
            self.changed = None;
            return settle;
        }
        let since = self.changed.get_or_insert_with(Instant::now).elapsed();
        match AFTER.checked_sub(since) {
            Some(wait) if !wait.is_zero() => Some(settle.map_or(wait, |s| s.min(wait))),
            _ => {
                self.write(trip, pack, saver);
                settle
            }
        }
    }

    /// Has a crash from now on counted against the trip restored ([`crashed`]).
    pub fn watch(&mut self) {
        let lock = self.lock.as_ref().and_then(|l| l.try_clone().ok());
        if let (Some(_), Some(lock), Ok(mut t)) = (self.trying, lock, TRYING.lock()) {
            *t = Some((lock, self.tries + 1));
            self.watched = true;
        }
    }

    /// The trip shown did not bring the app down.
    pub fn settle(&mut self) {
        if self.trying.take().is_none() {
            return;
        }
        if self.watched
            && let Ok(mut t) = TRYING.lock()
        {
            *t = None;
        }
        if self.tries > 0
            && let Some(l) = &mut self.lock
        {
            set_tries(l, 0);
        }
    }

    /// Has `trip` written now, if it has changed.
    pub fn write(&mut self, trip: &TripDoc, pack: &str, saver: &Saver) {
        if *trip == self.kept {
            return;
        }
        let file = SessionFile {
            version: VERSION,
            start: trip.from.is_some(),
            destination: trip.to.is_some(),
            saved_as: (trip.named.as_ref()).map(|n| config::store_path(&n.path, &self.exe_dir)),
            trip: trip.to_file(pack),
        };
        match files::to_bytes(&file) {
            Ok(b) => saver.save(self.path.clone(), b),
            Err(e) => eprintln!("session: {e}"),
        }
        self.kept = trip.clone();
        self.changed = None;
    }
}

/// The first session file in `dir` that no other copy of the app has, and the lock on it.
/// Where nothing can be locked (a folder that cannot be written, a file system without
/// locks) it is the first one.
fn claim(dir: &Path) -> (PathBuf, Option<File>) {
    let name = |i: usize, ext: &str| match i {
        1 => dir.join(format!("session.{ext}")),
        i => dir.join(format!("session-{i}.{ext}")),
    };
    let _ = std::fs::create_dir_all(dir);
    for i in 1..=COPIES {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(name(i, "lock"));
        let Ok(lock) = lock else { break };
        match lock.try_lock() {
            Ok(()) => return (name(i, "toml"), Some(lock)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(_)) => break,
        }
    }
    (name(1, "toml"), None)
}

fn tries(lock: &mut File) -> u32 {
    let mut s = String::new();
    let _ = lock.read_to_string(&mut s);
    s.trim().parse().unwrap_or(0)
}

fn set_tries(lock: &mut File, n: u32) {
    let _ = lock.rewind();
    let _ = lock.write_all(n.to_string().as_bytes());
    let _ = lock.set_len(1);
}

/// Puts the trip in the session file at `path` in `trip`. No file, or one with no stops,
/// leaves it as it is.
fn read(path: &Path, exe_dir: &Path, trip: &mut TripDoc) -> Result<(), String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    // Bytes that are not text read as damaged TOML.
    let text = String::from_utf8(bytes).unwrap_or_else(|_| "\u{0}".into());
    let s: SessionFile =
        toml::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e.message()))?;
    if s.version > VERSION {
        return Err(format!(
            "{}: saved by a newer version of the app",
            path.display()
        ));
    }
    let file = s.trip.checked(path)?;
    if file.stops.is_empty() {
        return Ok(());
    }
    // As the saved trip is now: gone, this one is not saved any more.
    let named = s.saved_as.and_then(|p| {
        let path = config::resolve_path(&p, exe_dir);
        let file = TripFile::read(&path).ok()?;
        Some(Named {
            name: files::stem(&path),
            path,
            file,
        })
    });
    trip.restore(&file, named, s.start, s.destination);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::Place;

    fn place(name: &str, x: f64) -> Place {
        Place {
            name: Some(name.into()),
            ..Place::at([x, 0.4])
        }
    }

    fn empty() -> TripDoc {
        TripDoc::new(Default::default())
    }

    /// Closes the app with `trip` shown, and starts it again.
    fn again(dir: &Path, trip: &TripDoc) -> (TripDoc, Option<String>) {
        let mut saver = Saver::start(|| {});
        let (mut s, _) = Session::start(dir, None, dir, &mut empty());
        s.write(trip, "Test", &saver);
        saver.finish();
        assert!(saver.failed().is_empty());
        s.settle();
        drop(s);
        let mut back = empty();
        let (mut s, note) = Session::start(dir, None, dir, &mut back);
        s.settle();
        (back, note)
    }

    #[test]
    fn the_trip_comes_back_with_its_file_and_unsaved_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = empty();
        t.from = Some(place("a", 0.25));
        t.via = vec![place("b", 0.26)];
        t.to = Some(place("c", 0.27));
        t.avoid = omp_core::route::FERRY;
        t.via[0].stay.s = 1800.0;
        // Saved on the stick, then changed.
        let path = files::path_for(&dir.path().join("trips"), "Trip");
        let file = t.to_file("Test");
        files::write(&path, &file).unwrap();
        t.named = Some(Named {
            name: "Trip".into(),
            path: path.clone(),
            file,
        });
        let (back, note) = again(dir.path(), &t);
        assert_eq!(note, None);
        assert!(back.same(&t) && !back.unsaved());
        assert_eq!(back.named.as_ref().unwrap().path, path);
        let text = std::fs::read_to_string(dir.path().join("session.toml")).unwrap();
        assert!(text.contains("saved_as = \"trips/Trip.toml\""), "{text}");
        t.avoid = 0;
        let (back, _) = again(dir.path(), &t);
        assert!(back.same(&t) && back.unsaved());
        // The saved trip deleted meanwhile: the stops are still there.
        std::fs::remove_file(&path).unwrap();
        let (back, _) = again(dir.path(), &t);
        assert!(back.same(&t) && back.named.is_none());
    }

    #[test]
    fn a_trip_without_both_ends_keeps_the_ones_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = empty();
        t.to = Some(place("a", 0.25));
        assert!(again(dir.path(), &t).0.same(&t));
        t.via = vec![place("b", 0.26)];
        assert!(again(dir.path(), &t).0.same(&t));
        t.to = None;
        assert!(again(dir.path(), &t).0.same(&t));
        t.via.clear();
        t.from = Some(place("a", 0.25));
        assert!(again(dir.path(), &t).0.same(&t));
        // Cleared: nothing comes back, not even its options.
        t.from = None;
        t.avoid = 1;
        assert!(again(dir.path(), &t).0.same(&empty()));
    }

    #[test]
    fn a_damaged_session_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.toml");
        for bad in [
            &b"version = 1\nstart = tr"[..],
            b"\xff\x00\x01",
            b"version = 9",
        ] {
            std::fs::write(&path, bad).unwrap();
            let mut t = empty();
            let (_, note) = Session::start(dir.path(), None, dir.path(), &mut t);
            assert!(note.unwrap().contains("session.toml.bad"));
            assert!(t.same(&empty()) && !path.exists());
            let aside = std::fs::read(dir.path().join("session.toml.bad")).unwrap();
            assert_eq!(aside, bad);
        }
    }

    #[test]
    fn it_is_written_only_when_changed_and_after_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let mut saver = Saver::start(|| {});
        let mut t = empty();
        let (mut s, _) = Session::start(dir.path(), None, dir.path(), &mut t);
        assert_eq!(s.keep(&t, "", &saver), None);
        t.from = Some(place("a", 0.25));
        assert!(s.keep(&t, "", &saver).is_some_and(|w| w <= AFTER));
        // Changed for longer than that.
        s.changed = Instant::now().checked_sub(AFTER);
        assert_eq!(s.keep(&t, "", &saver), None);
        assert!(s.kept == t);
        saver.finish();
        assert!(s.path.exists());
    }

    #[test]
    fn a_trip_that_ends_the_app_each_time_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = empty();
        t.from = Some(place("a", 0.25));
        assert!(again(dir.path(), &t).0.has_stops());
        #[derive(PartialEq)]
        enum End {
            Crashed,
            Killed,
            Closed,
        }
        let start = |end: End| {
            let mut t = empty();
            let (mut s, note) = Session::start(dir.path(), None, dir.path(), &mut t);
            s.watch();
            match end {
                End::Crashed => crashed(),
                End::Killed => {}
                End::Closed => s.settle(),
            }
            // The process ends: so does what it held of the lock.
            *TRYING.lock().unwrap() = None;
            (t.has_stops(), note)
        };
        // Only crashes count, and only in a row.
        for end in [
            End::Killed,
            End::Killed,
            End::Crashed,
            End::Closed,
            End::Crashed,
        ] {
            assert!(start(end).0);
        }
        assert!(start(End::Crashed).0);
        let (shown, note) = start(End::Killed);
        assert!(!shown && note.unwrap().contains("session.toml.bad"));
        assert_eq!(start(End::Killed), (false, None));
    }

    #[test]
    fn a_locked_sticks_session_is_used_until_there_is_another() {
        let (stick, own) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut t = empty();
        t.from = Some(place("a", 0.25));
        again(stick.path(), &t);
        let start = |trip: &mut TripDoc| {
            Session::start(own.path(), Some(stick.path()), stick.path(), trip).0
        };
        let mut back = empty();
        let mut s = start(&mut back);
        assert!(back.same(&t));
        assert_eq!(s.path, own.path().join("session.toml"));
        let mut saver = Saver::start(|| {});
        s.write(&empty(), "", &saver);
        saver.finish();
        drop(s);
        let mut back = empty();
        start(&mut back);
        assert!(!back.has_stops());
    }

    #[test]
    fn two_copies_keep_a_session_each() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _) = Session::start(dir.path(), None, dir.path(), &mut empty());
        let (b, _) = Session::start(dir.path(), None, dir.path(), &mut empty());
        assert_eq!(a.path, dir.path().join("session.toml"));
        assert_eq!(b.path, dir.path().join("session-2.toml"));
        drop(a);
        let (c, _) = Session::start(dir.path(), None, dir.path(), &mut empty());
        assert_eq!(c.path, dir.path().join("session.toml"));
    }
}

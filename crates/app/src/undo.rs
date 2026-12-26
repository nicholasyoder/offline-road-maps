//! Ctrl+Z for the trip (roadmap step 7.3): the trips as they were before each change, and
//! after undoing, those undone. The app shows the trip each frame ([`Undo::observe`]) rather
//! than every change having to tell, so nothing the user can do to it is left out.

use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui::Id;
use omp_core::geo::P;
use omp_core::here::HereAddress;

use crate::routing::{Change, Field, TripDoc};

/// The most steps back.
const STEPS: usize = 100;
/// Changes of one field this close together are one step.
const TOGETHER: Duration = Duration::from_secs(1);

pub struct Undo {
    /// Earlier trips, the latest last.
    past: Vec<TripDoc>,
    /// Trips undone, the next to come back last.
    future: Vec<TripDoc>,
    now: TripDoc,
    /// The field last typed in, when, and what had the keys.
    typed: Option<(Field, Instant, Option<Id>)>,
}

impl Undo {
    pub fn new(trip: &TripDoc) -> Self {
        Self {
            past: Vec::new(),
            future: Vec::new(),
            now: trip.clone(),
            typed: None,
        }
    }

    /// Looks at the trip: a change by the user since the last look is a step. What is typed
    /// in one field while it has the keys (`focus`), or dragged there, is one together.
    pub fn observe(&mut self, trip: &TripDoc, focus: Option<Id>) {
        if *trip == self.now {
            return;
        }
        let Some(change) = trip.change_from(&self.now) else {
            self.follow_file(trip);
            self.now = trip.clone();
            return;
        };
        let field = match change {
            Change::Typed(f) => Some(f),
            Change::Step => None,
        };
        let same = field.is_some_and(|f| {
            self.typed.is_some_and(|(g, at, had)| {
                f == g && (at.elapsed() < TOGETHER || (focus.is_some() && focus == had))
            })
        });
        let before = std::mem::replace(&mut self.now, trip.clone());
        if !same {
            self.past.push(before);
            if self.past.len() > STEPS {
                self.past.remove(0);
            }
        } else if (self.past.last()).is_some_and(|p| trip.change_from(p).is_none()) {
            // Typed back to what it was.
            self.past.pop();
        }
        self.future.clear();
        self.typed = field.map(|f| (f, Instant::now(), focus));
    }

    /// Looks at the trip after the route page took its answers: stops in a new order are a
    /// step (*Optimize*), a saved route found again, or not, is none.
    pub fn settle(&mut self, trip: &TripDoc) {
        if trip.same_stops(&self.now) {
            self.now = trip.clone();
        } else {
            self.observe(trip, None);
        }
    }

    /// The trip before the last change.
    pub fn back(&mut self) -> Option<TripDoc> {
        let trip = self.past.pop()?;
        self.future
            .push(std::mem::replace(&mut self.now, trip.clone()));
        self.typed = None;
        Some(trip)
    }

    /// The trip last undone.
    pub fn forward(&mut self) -> Option<TripDoc> {
        let trip = self.future.pop()?;
        self.past
            .push(std::mem::replace(&mut self.now, trip.clone()));
        self.typed = None;
        Some(trip)
    }

    fn all(&mut self) -> impl Iterator<Item = &mut TripDoc> {
        self.past.iter_mut().chain(&mut self.future)
    }

    /// The trip was saved, under the name it had or another: so are the steps to and from it,
    /// so undoing a change after saving leaves the trip its file.
    fn follow_file(&mut self, trip: &TripDoc) {
        let path = |t: &TripDoc| t.named.as_ref().map(|n| n.path.clone());
        let (old, new) = (path(&self.now), path(trip));
        if old == new {
            for t in self.all().filter(|t| path(t) == new) {
                t.named.clone_from(&trip.named);
            }
            return;
        }
        for list in [&mut self.past, &mut self.future] {
            let near = list.iter_mut().rev();
            for t in near.take_while(|t| t.has_stops() && path(t) == old) {
                t.named.clone_from(&trip.named);
            }
        }
    }

    /// The saved trip at `from` was renamed to `to`, or deleted.
    pub fn moved(&mut self, from: &Path, to: Option<&Path>) {
        for t in self.all() {
            t.file_moved(from, to);
        }
    }

    /// An address was found for the stops put at `p`.
    pub fn name_stops_at(&mut self, p: P, a: &HereAddress) {
        for t in self.all() {
            t.name_stops_at(p, a);
        }
    }

    /// Another map was opened.
    pub fn leave_pack(&mut self) {
        for t in self.all() {
            t.leave_pack();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::Place;
    use crate::trips::Named;

    fn place(name: &str, x: f64) -> Place {
        Place {
            name: Some(name.into()),
            ..Place::at([x, 0.4])
        }
    }

    fn trip() -> (TripDoc, Undo) {
        let mut t = TripDoc::new(Default::default());
        let mut u = Undo::new(&t);
        t.from = Some(place("a", 0.25));
        u.observe(&t, None);
        t.to = Some(place("b", 0.26));
        u.observe(&t, None);
        (t, u)
    }

    fn named(t: &TripDoc, name: &str) -> Named {
        Named {
            name: name.into(),
            path: format!("{name}.toml").into(),
            file: t.to_file(""),
        }
    }

    #[test]
    fn steps_go_back_and_forward() {
        let (mut t, mut u) = trip();
        let two = t.clone();
        t.avoid = 1;
        u.observe(&t, None);
        u.observe(&t, None);
        assert_eq!(u.back().unwrap(), two);
        assert_eq!(u.forward().unwrap(), t);
        assert!(u.forward().is_none());
        t = u.back().unwrap();
        // What is shown now is seen again, and is no change.
        u.observe(&t, None);
        assert_eq!(u.future.len(), 1);
        // A new change lets go of what was undone.
        t.to = None;
        u.observe(&t, None);
        assert!(u.forward().is_none());
        assert_eq!(u.back().unwrap(), two);
        assert!(u.back().unwrap().to.is_none());
        assert!(!u.back().unwrap().has_stops());
        assert!(u.back().is_none());
        // Not without end.
        for i in 0..2 * STEPS {
            t.avoid = (i % 2) as u8 + 1;
            u.observe(&t, None);
        }
        assert_eq!(u.past.len(), STEPS);
    }

    #[test]
    fn what_is_typed_in_a_field_is_one_step() {
        let (mut t, mut u) = trip();
        let before = t.clone();
        let steps = u.past.len();
        let long_ago = |u: &mut Undo| {
            if let Some(x) = &mut u.typed {
                x.1 = x.1.checked_sub(2 * TOGETHER).unwrap();
            }
        };
        let id = Some(Id::unique("date"));
        for text in ["2", "20", "2027"] {
            t.plan.date = text.into();
            u.observe(&t, id);
            long_ago(&mut u);
        }
        assert_eq!(u.past.len(), steps + 1);
        // Another field, or the same one come back to, is another.
        t.plan.time = "9".into();
        u.observe(&t, Some(Id::unique("time")));
        t.plan.date = "2028".into();
        u.observe(&t, id);
        long_ago(&mut u);
        t.plan.date = "2029".into();
        u.observe(&t, None);
        assert_eq!(u.past.len(), steps + 4);
        for _ in 0..3 {
            u.back();
        }
        assert_eq!(u.back().unwrap(), before);
        // Typed and taken back: no step.
        t = before.clone();
        t.plan.date = "2".into();
        u.observe(&t, id);
        t.plan.date = before.plan.date.clone();
        u.observe(&t, id);
        assert_eq!(u.past.len(), steps);
        // What the page itself sets with the time is no change.
        t.plan.s.depart = "9:00 AM".into();
        u.observe(&t, None);
        assert_eq!(u.past.len(), steps);
    }

    #[test]
    fn answers_are_no_steps_but_a_new_order_is() {
        let (mut t, mut u) = trip();
        t.via = vec![place("c", 0.27), place("d", 0.28)];
        u.observe(&t, None);
        let steps = u.past.len();
        t.set_route(0, Some([5, 5]));
        u.settle(&t);
        assert_eq!(u.past.len(), steps);
        t.set_route(0, Some([6, 6]));
        u.observe(&t, None);
        assert_eq!(u.past.len(), steps + 1);
        t.via.reverse();
        u.settle(&t);
        assert_eq!(u.past.len(), steps + 2);
    }

    #[test]
    fn a_trip_undone_keeps_its_file() {
        let (mut t, mut u) = trip();
        t.named = Some(named(&t, "x"));
        u.observe(&t, None);
        assert_eq!(u.past.len(), 2, "saving is no step");
        t.avoid = 1;
        u.observe(&t, None);
        let mut back = u.back().unwrap();
        assert!(back.named.is_some() && !back.unsaved());
        // Saved again after an undo: the step undone differs from the file now.
        back.named = Some(named(&back, "x"));
        u.observe(&back, None);
        assert!(u.forward().unwrap().unsaved());
        // Another trip opened over it: undone, it is the first, with its file.
        let mut other = TripDoc::new(Default::default());
        other.from = Some(place("e", 0.3));
        other.named = Some(named(&other, "y"));
        u.observe(&other, None);
        u.moved(Path::new("x.toml"), Some(Path::new("z.toml")));
        assert_eq!(u.back().unwrap().named.unwrap().name, "z");
        u.moved(Path::new("z.toml"), None);
        assert!(u.back().unwrap().named.is_none());
    }
}

//! The trip as its own object (roadmap step 7.1): what the user planned, as plain data. The
//! app owns it, so it outlives the map it was planned on; the route page ([`super::RouteUi`])
//! holds only what was worked out from it on the map open. An earlier trip is a clone kept,
//! and [`TripDoc::same`] tells whether two are the same to the user.

use omp_core::geo::P;
use omp_core::here::HereAddress;
use omp_core::route::{Ends, Stop};

use super::times::Plan;
use super::{Place, StopAction};
use crate::config;

/// A trip: its stops and their times there, options, schedule, the routes picked, and the
/// file it is saved in. After changing the stops, the avoid options or the whole trip, tell
/// the route page ([`super::RouteUi::reroute`] or [`super::RouteUi::show`]).
#[derive(Clone, Debug, PartialEq)]
pub struct TripDoc {
    pub from: Option<Place>,
    pub via: Vec<Place>,
    pub to: Option<Place>,
    /// [`omp_core::route::TOLL`] and [`omp_core::route::FERRY`].
    pub avoid: u8,
    /// The ends *Optimize stop order* keeps.
    pub ends: Ends,
    /// The schedule's settings (phase 4 step 4.5).
    pub plan: Plan,
    /// Per leg whose route was picked among its alternatives, the point where that route
    /// leaves the quickest. Legs after the last one picked are left out.
    pub(super) routes: Vec<Option<P>>,
    /// The saved trip this is, once saved or opened (phase 4 step 4.7).
    pub named: Option<crate::trips::Named>,
}

/// What sets a trip apart from an earlier one, for undo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Something done at once: stops, a box ticked, a route picked.
    Step,
    /// Only the text or number in a field.
    Typed(Field),
}

/// A field of the schedule that is typed or dragged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Date,
    Time,
    DayStart,
    DayEnd,
    MaxDrive,
    BreakEvery,
    BreakFor,
    /// A stop's time there.
    Stay(usize),
}

/// Names `place` by the address found near it, if it is the unnamed stop at `p`. Returns
/// whether it was.
pub(super) fn name_place(place: &mut Place, p: P, a: &HereAddress) -> bool {
    let unnamed = place.p == p && place.name.is_none();
    if unnamed {
        *place = Place {
            stay: place.stay,
            ..Place::at_address(p, a)
        };
    }
    unnamed
}

impl TripDoc {
    /// A trip with no stops, to be scheduled with `schedule`.
    pub fn new(schedule: config::Schedule) -> Self {
        Self {
            from: None,
            via: Vec::new(),
            to: None,
            avoid: 0,
            ends: Ends {
                keep_first: true,
                keep_last: true,
                round_trip: false,
            },
            plan: Plan::new(schedule),
            routes: Vec::new(),
            named: None,
        }
    }

    /// The same trip to the user: all but its file, and the streets that routing fills in by
    /// itself. (`==` compares those too.)
    #[cfg(test)]
    pub fn same(&self, other: &Self) -> bool {
        let stop = |(a, x): &(StopAction, &Place), (b, y): &(StopAction, &Place)| {
            a == b && x.p == y.p && x.name == y.name && x.stay == y.stay
        };
        let (a, b) = (self.stops(), other.stops());
        a.len() == b.len()
            && a.iter().zip(&b).all(|(x, y)| stop(x, y))
            && self.avoid == other.avoid
            && self.ends == other.ends
            && self.plan == other.plan
            && self.routes == other.routes
    }

    /// The stops are the same places in the same order.
    pub fn same_stops(&self, other: &Self) -> bool {
        let of = |t: &Self| -> Vec<_> { t.stops().iter().map(|(k, x)| (*k, x.p)).collect() };
        of(self) == of(other)
    }

    /// What the user changed since `old`; `None` for nothing. Names and streets are found
    /// for the user, and the time *Depart at* starts at follows the time.
    pub fn change_from(&self, old: &Self) -> Option<Change> {
        let (a, b) = (&self.plan, &old.plan);
        let (stops, before) = (self.stops(), old.stops());
        let mut stays = stops.iter().zip(&before).map(|(x, y)| (x.1.stay, y.1.stay));
        let step = !self.same_stops(old)
            || self.avoid != old.avoid
            || self.ends != old.ends
            || self.routes != old.routes
            || a.mode != b.mode
            || (a.s.window, a.s.max_drive, a.s.breaks) != (b.s.window, b.s.max_drive, b.s.breaks)
            || stays.clone().any(|(x, y)| x.overnight != y.overnight);
        if step {
            return Some(Change::Step);
        }
        let fields = [
            (a.date != b.date, Field::Date),
            (a.time != b.time, Field::Time),
            (a.s.day_start != b.s.day_start, Field::DayStart),
            (a.s.day_end != b.s.day_end, Field::DayEnd),
            (a.s.max_drive_h != b.s.max_drive_h, Field::MaxDrive),
            (a.s.break_every_h != b.s.break_every_h, Field::BreakEvery),
            (a.s.break_min != b.s.break_min, Field::BreakFor),
        ];
        let stay = stays.position(|(x, y)| x.s != y.s).map(Field::Stay);
        let typed: Vec<Field> = (fields.into_iter().filter(|f| f.0).map(|f| f.1))
            .chain(stay)
            .collect();
        match typed[..] {
            [] => None,
            [f] => Some(Change::Typed(f)),
            _ => Some(Change::Step),
        }
    }

    /// The saved trip at `from` was renamed to `to`, or deleted: this one's file follows.
    pub fn file_moved(&mut self, from: &std::path::Path, to: Option<&std::path::Path>) {
        if let Some(n) = self.named.as_mut().filter(|n| n.path == from) {
            match to {
                Some(to) => {
                    n.name = crate::files::stem(to);
                    n.path = to.to_path_buf();
                }
                None => self.named = None,
            }
        }
    }

    pub fn has_stops(&self) -> bool {
        self.from.is_some() || self.to.is_some() || !self.via.is_empty()
    }

    /// The stops in order, each with its kind.
    pub fn stops(&self) -> Vec<(StopAction, &Place)> {
        let from = self.from.iter().map(|p| (StopAction::From, p));
        let via = self.via.iter().map(|p| (StopAction::Add, p));
        let to = self.to.iter().map(|p| (StopAction::To, p));
        from.chain(via).chain(to).collect()
    }

    pub(super) fn places(&self) -> Vec<Place> {
        self.stops().into_iter().map(|(_, p)| p.clone()).collect()
    }

    /// Puts `places` as the stops, the first as the start if `from` and the last as the
    /// destination if `to`.
    pub(super) fn put_stops(&mut self, mut places: Vec<Place>, from: bool, to: bool) {
        self.from = (from && !places.is_empty()).then(|| places.remove(0));
        self.to = if to { places.pop() } else { None };
        self.via = places;
    }

    /// Removes every stop, and lets go of the trip's file.
    pub(super) fn clear(&mut self) {
        self.put_stops(Vec::new(), false, false);
        self.named = None;
    }

    /// Names the unnamed stops at `p` by the address found near them. Returns whether there
    /// were any.
    pub fn name_stops_at(&mut self, p: P, a: &HereAddress) -> bool {
        let stops = self.from.iter_mut().chain(&mut self.via);
        let named = stops.chain(self.to.iter_mut()).filter_map(|s| {
            // Every stop there, not only the first.
            name_place(s, p, a).then_some(())
        });
        named.count() > 0
    }

    /// The stops *Optimize stop order* sends: all of them, but for a round trip whose
    /// destination is already back at the start, without it.
    pub(super) fn to_optimize(&self) -> Vec<Place> {
        let mut places = self.places();
        let back = places.len() > 2 && places.first().map(|p| p.p) == places.last().map(|p| p.p);
        if self.ends.round_trip && back {
            places.pop();
        }
        places
    }

    /// Takes what the worker found of the stops' streets: the ID of a street found by name,
    /// and the name of a street given by ID, for the stops as they were routed.
    pub(super) fn fill_streets(&mut self, stops: &[Stop], names: &[Option<String>]) {
        let mut places = self.places();
        if places.len() != stops.len() {
            return;
        }
        for (i, (p, s)) in places.iter_mut().zip(stops).enumerate() {
            if p.p != s.p {
                return;
            }
            if p.street.is_none() {
                p.street = s.street;
            }
            if p.street_name.is_none() {
                p.street_name = names.get(i).cloned().flatten();
            }
        }
        self.put_stops(places, self.from.is_some(), self.to.is_some());
    }

    /// Lets go of what holds only on the pack it was planned on, the stops' streets' IDs: on
    /// another the streets are found again by name, as for a saved trip.
    pub fn leave_pack(&mut self) {
        let stops = self.from.iter_mut().chain(&mut self.via);
        for s in stops.chain(self.to.iter_mut()) {
            s.street = None;
        }
    }

    /// The point leg `leg`'s route picked passes; `None` for the quickest.
    pub fn set_route(&mut self, leg: usize, via: Option<P>) {
        let mut routes = std::mem::take(&mut self.routes);
        if routes.len() <= leg {
            routes.resize(leg + 1, None);
        }
        routes[leg] = via;
        self.set_routes(routes);
    }

    pub(super) fn set_routes(&mut self, mut routes: Vec<Option<P>>) {
        let n = routes
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |i| i + 1);
        routes.truncate(n);
        self.routes = routes;
    }
}

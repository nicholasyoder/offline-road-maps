//! The route page's trip as a saved trip (phase 4 step 4.7, [`crate::trips`]): its stops,
//! options and schedule to a [`TripFile`] and back. A leg whose route was picked among its
//! alternatives keeps the point where it leaves the quickest (`Route::via`); opening the trip
//! looks for that leg's alternatives at once and picks the one passing that point again.

use omp_core::geo::{self, P};
use omp_core::route::{Ends, FERRY, TOLL};
use omp_core::schedule::Stay;

use super::times::Mode;
use super::{LegAlts, Place, RouteUi, TripDoc};
use crate::trips::{Named, Optimize, StopFile, StopKind, Times, TimesMode, TripFile, VERSION};

/// How near a leg's alternative must pass its saved via point to be the one picked again,
/// in metres.
const VIA_M: f64 = 100.0;

impl TripDoc {
    /// The trip as a file says it; `pack` names the pack it is made on.
    pub fn to_file(&self, pack: &str) -> TripFile {
        let places = self.places();
        let vias = &self.routes;
        let mut stops = Vec::with_capacity(places.len() + vias.len());
        for (i, p) in places.iter().enumerate() {
            if let Some(v) = i
                .checked_sub(1)
                .and_then(|leg| vias.get(leg).copied().flatten())
            {
                let (lat, lon) = geo::unproject(v);
                stops.push(StopFile {
                    name: None,
                    lat,
                    lon,
                    street: None,
                    minutes: 0.0,
                    kind: StopKind::Via,
                });
            }
            let (lat, lon) = geo::unproject(p.p);
            stops.push(StopFile {
                name: p.name.clone(),
                lat,
                lon,
                street: p.street_name.clone(),
                minutes: p.stay.s / 60.0,
                kind: match p.stay.overnight {
                    true => StopKind::Overnight,
                    false => StopKind::Stop,
                },
            });
        }
        TripFile {
            version: VERSION,
            pack: pack.into(),
            avoid_tolls: self.avoid & TOLL != 0,
            avoid_ferries: self.avoid & FERRY != 0,
            optimize: Optimize {
                keep_first: self.ends.keep_first,
                keep_last: self.ends.keep_last,
                round_trip: self.ends.round_trip,
            },
            schedule: Times {
                mode: match self.plan.mode {
                    Mode::Off => TimesMode::Off,
                    Mode::Depart => TimesMode::Depart,
                    Mode::ArriveBy => TimesMode::ArriveBy,
                },
                date: self.plan.date.clone(),
                time: self.plan.time.clone(),
                settings: self.plan.s.clone(),
            },
            stops,
        }
    }

    /// Becomes the trip of `file` as the last session left it: with the `start` and the
    /// `destination` it had, and the saved trip it belongs to.
    pub fn restore(
        &mut self,
        file: &TripFile,
        named: Option<Named>,
        start: bool,
        destination: bool,
    ) {
        self.set_file(file, named);
        let places = self.places();
        self.put_stops(places, start, destination);
    }

    /// Becomes the trip of `file`; `named` is its file.
    pub(super) fn set_file(&mut self, file: &TripFile, named: Option<Named>) {
        let mut places = Vec::new();
        let mut wanted = Vec::new();
        let mut via = None;
        for s in &file.stops {
            let p = geo::project(s.lat, s.lon);
            if s.kind == StopKind::Via {
                via = (!places.is_empty()).then_some(p);
                continue;
            }
            if !places.is_empty() {
                wanted.push(via.take());
            }
            places.push(Place {
                p,
                street: None,
                street_name: s.street.clone(),
                name: s.name.clone(),
                stay: Stay {
                    s: s.minutes.max(0.0) * 60.0,
                    overnight: s.kind == StopKind::Overnight,
                },
            });
        }
        self.avoid = (if file.avoid_tolls { TOLL } else { 0 })
            | (if file.avoid_ferries { FERRY } else { 0 });
        let o = file.optimize;
        self.ends = Ends {
            keep_first: o.keep_first,
            keep_last: o.keep_last,
            round_trip: o.round_trip,
        };
        let t = &file.schedule;
        self.plan.mode = match t.mode {
            TimesMode::Off => Mode::Off,
            TimesMode::Depart => Mode::Depart,
            TimesMode::ArriveBy => Mode::ArriveBy,
        };
        self.plan.date = t.date.clone();
        self.plan.time = t.time.clone();
        self.plan.s = t.settings.clone();
        let n = places.len();
        self.put_stops(places, n >= 1, n >= 2);
        self.set_routes(wanted);
        self.named = named;
    }

    /// The trip has changes since it was saved or opened, or was never saved.
    pub fn unsaved(&self) -> bool {
        self.named
            .as_ref()
            .is_none_or(|n| n.file.compared() != self.to_file("").compared())
    }
}

impl TripDoc {
    /// Opening another trip would lose something: a trip that could be saved and is not. (A
    /// lone stop cannot be saved, and is soon set again.)
    pub fn has_unsaved_work(&self) -> bool {
        self.from.is_some() && self.to.is_some() && self.unsaved()
    }
}

impl RouteUi {
    /// Puts the trip of `file` in the page and asks for its route; `named` is its file.
    pub fn open_file(&mut self, doc: &mut TripDoc, file: &TripFile, named: Named) {
        doc.set_file(file, Some(named));
        self.show(doc);
        self.opened = true;
    }

    /// Leg `leg`'s alternatives came: picks the one passing its saved via point, if it
    /// waits for one. A leg with none passing it keeps the quickest, and says so.
    pub(super) fn pick_wanted(&mut self, doc: &mut TripDoc, leg: usize) {
        let Some(v) = self.wanted.get_mut(leg).and_then(Option::take) else {
            return;
        };
        doc.set_route(leg, None);
        self.revised();
        let Some(LegAlts::Found(c)) = self.alts.get(leg) else {
            self.lost.push(leg);
            return;
        };
        let best = c
            .routes
            .iter()
            .enumerate()
            .map(|(k, r)| (k, passes(&r.leg.points, v)))
            .filter(|&(_, d)| d <= VIA_M)
            .min_by(|a, b| a.1.total_cmp(&b.1));
        match best {
            Some((k, _)) => self.choose(doc, leg, k),
            None => self.lost.push(leg),
        }
    }
}

/// How near the line through `points` passes `v`, in metres.
fn passes(points: &[P], v: P) -> f64 {
    let q = geo::to_unit(v);
    let near = |a: P, b: P| geo::seg_nearest(q, geo::to_unit(a), geo::to_unit(b)).1;
    let best = match points {
        [] => return f64::INFINITY,
        [a] => geo::to_unit(*a),
        _ => points
            .windows(2)
            .map(|w| near(w[0], w[1]))
            .min_by(|a, b| {
                let da = (a[0] - q[0]).hypot(a[1] - q[1]);
                let db = (b[0] - q[0]).hypot(b[1] - q[1]);
                da.total_cmp(&db)
            })
            .unwrap_or(q),
    };
    geo::distance_m(best, q)
}

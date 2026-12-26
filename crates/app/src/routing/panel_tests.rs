//! The route page, clicked and dragged as a user would, on a worker with no thread.

use std::sync::mpsc::Sender;

use eframe::egui::{Event, Key, PointerButton};

use super::*;
use crate::routing::tests::{Page, answer};
use crate::routing::worker::{Reply, Request, Worker};
use crate::routing::{Look, Place};

struct Ui {
    ctx: egui::Context,
    r: Page,
    tx: Sender<Reply>,
    cam: Camera,
    rect: Rect,
    fly: Option<(camera::Vec2, f64)>,
}

impl Ui {
    fn new() -> Self {
        let (worker, tx) = Worker::stub();
        let mut cam = Camera::new([0.2, 0.3, 0.3, 0.4]);
        cam.size = [1000.0, 800.0];
        // No animations: a section opened or closed is so on the next frame.
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|s| s.animation_time = 0.0);
        Self {
            ctx,
            r: Page::new(worker),
            tx,
            cam,
            rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 800.0)),
            fly: None,
        }
    }

    fn frame(&mut self, events: Vec<Event>) {
        let raw = egui::RawInput {
            events,
            screen_rect: Some(self.rect),
            focused: true,
            ..Default::default()
        };
        // In a panel as wide as the side panel's default.
        let mut full = self.ctx.clone().run_ui(raw, |ui| {
            self.r.escape(ui.ctx());
            self.r.take(&self.cam);
            egui::Panel::left("side").exact_size(360.0).show(ui, |ui| {
                self.fly = self
                    .r
                    .ui
                    .page_ui(&mut self.r.doc, ui, &self.cam, Units::Kilometres);
            });
        });
        full.textures_delta.clear();
    }

    fn at(&self, t: Target) -> Pos2 {
        let r = self.r.targets.iter().find(|(k, _)| *k == t);
        r.unwrap_or_else(|| panic!("{t:?} not drawn")).1.center()
    }

    fn click(&mut self, t: Target) {
        let pos = self.at(t);
        self.frame(vec![Event::PointerMoved(pos)]);
        self.frame(vec![button(pos, true)]);
        self.frame(vec![button(pos, false)]);
    }

    /// Answers the request waiting, and draws the answer.
    fn answer(&mut self) -> usize {
        let req = self.r.worker.take_request().expect("a request");
        let n = req.stops.len();
        self.tx.send(answer(&req).into()).unwrap();
        // The panel grows to fit the answer on the next frame.
        self.frame(Vec::new());
        self.frame(Vec::new());
        n
    }

    fn names(&self) -> String {
        self.r
            .doc
            .stops()
            .iter()
            .map(|(_, p)| p.name.clone().unwrap())
            .collect()
    }
}

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

fn named(n: &str, lat: f64) -> Place {
    Place {
        name: Some(n.into()),
        ..Place::at(geo::lonlat_to_unit(-83.0, lat))
    }
}

#[test]
fn stop_list() {
    let mut u = Ui::new();
    // No stops: the buttons, and More options closed.
    u.frame(Vec::new());
    let drawn: Vec<Target> = u.r.targets.iter().map(|t| t.0).collect();
    assert_eq!(
        drawn,
        [
            Target::Clear,
            Target::Reverse,
            Target::OptimizeWindow,
            Target::MoreOptions,
            Target::Times
        ]
    );

    u.r.apply(StopAction::From, named("a", 40.0));
    u.r.apply(StopAction::Add, named("b", 40.2));
    u.r.apply(StopAction::To, named("c", 40.4));
    u.frame(Vec::new());
    assert_eq!(u.answer(), 3);
    // Two legs: six steps listed.
    assert_eq!(
        u.r.targets
            .iter()
            .filter(|t| matches!(t.0, Target::Step(_)))
            .count(),
        6
    );

    // Drag the destination's handle onto the first row: it starts the route.
    let from = u.at(Target::Row(2));
    let to = u.at(Target::Row(0));
    u.frame(vec![Event::PointerMoved(from)]);
    u.frame(vec![button(from, true)]);
    for k in 1..=6 {
        let p = from + (to - from) * (k as f32 / 6.0);
        u.frame(vec![Event::PointerMoved(p)]);
    }
    u.frame(vec![button(to, false)]);
    assert_eq!(u.names(), "cab");
    assert_eq!(u.answer(), 3);

    // A click on a row (no drag) flies to its stop, which stays in its place.
    u.click(Target::Row(0));
    let (c, zoom) = u.fly.expect("fly to the stop");
    assert!((geo::unit_to_lonlat(c)[1] - 40.4).abs() < 1e-6);
    assert!(zoom >= 14.0);
    assert_eq!(u.names(), "cab");

    // Remove the stop between; reverse; avoid ferries. Its button only removes.
    u.click(Target::Remove(1));
    assert!(u.fly.is_none(), "the click went through to the row");
    assert_eq!(u.names(), "cb");
    u.answer();
    // Two stops and both ends kept: nothing to reorder, and the window says so.
    let why = u.r.optimize_blocked(&u.r.doc).unwrap();
    assert!(why.starts_with("Already optimal"), "{why}");
    u.click(Target::Reverse);
    assert_eq!(u.names(), "bc");
    u.answer();
    u.click(Target::MoreOptions);
    u.frame(Vec::new());
    u.click(Target::Avoid(FERRY));
    assert_eq!(u.r.doc.avoid, FERRY);
    u.answer();
    // Closed again, it still says what is avoided.
    u.click(Target::MoreOptions);
    u.frame(Vec::new());
    assert!(!u.drawn(Target::Avoid(FERRY)));
    assert_eq!(more_title(u.r.doc.avoid), "More options: avoiding ferries");
    assert_eq!(
        more_title(TOLL | FERRY),
        "More options: avoiding tolls and ferries"
    );
    assert_eq!(more_title(0), "More options");

    // A step clicked is drawn over the route, and the view flies to it.
    u.click(Target::Step(1));
    assert_eq!(u.r.picked, Some(1));
    assert!(u.r.overlays.iter().any(|o| o.0 == Look::Picked));
    let (c, _) = u.fly.expect("fly to the step");
    let lat = geo::unit_to_lonlat(c)[1];
    assert!(lat > 40.2 && lat < 40.4, "{lat}");

    // Escape lets go of the step and keeps the route; Clear removes the stops and the route.
    u.frame(vec![Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    assert!(u.r.picked.is_none() && u.r.route.is_some());
    assert!(!u.r.overlays.iter().any(|o| o.0 == Look::Picked));
    u.click(Target::Clear);
    assert!(!u.r.doc.has_stops() && u.r.route.is_none());
}

impl Ui {
    /// Answers the optimize request waiting with `order` (or `Err`): the trip routed in
    /// that order, each leg a minute and 500 m shorter than [`answer`]'s.
    fn optimized(&mut self, order: Result<&[usize], &str>) -> Request {
        let mut req = self.r.worker.take_request().expect("a request");
        let ends = req.optimize.expect("an optimize request");
        let mut a = match order {
            Ok(order) => {
                let mut stops: Vec<_> = order.iter().map(|&i| req.stops[i]).collect();
                if ends.round_trip {
                    stops.push(stops[0]);
                }
                let asked = req.stops.clone();
                req.stops = stops;
                let mut a = answer(&req);
                if let Ok(r) = &mut a.routed {
                    for l in r.trip.legs.iter_mut().flatten() {
                        l.time_s -= 60.0;
                        l.metres -= 500.0;
                    }
                }
                a.order = Some(Ok(order.to_vec()));
                req.stops = asked;
                a
            }
            Err(e) => {
                let mut a = answer(&req);
                a.routed = Err(e.into());
                a.order = Some(Err(e.into()));
                a
            }
        };
        a.optimize = std::time::Duration::from_millis(3);
        self.tx.send(a.into()).unwrap();
        self.frame(Vec::new());
        self.frame(Vec::new());
        req
    }

    fn drawn(&self, t: Target) -> bool {
        self.r.targets.iter().any(|(k, _)| *k == t)
    }
}

#[test]
fn optimize_stop_order() {
    use crate::routing::Reordered;
    let mut u = Ui::new();
    u.r.apply(StopAction::From, named("a", 40.0));
    u.r.apply(StopAction::Add, named("b", 40.4));
    u.r.apply(StopAction::Add, named("c", 40.2));
    u.r.apply(StopAction::To, named("d", 40.6));
    u.frame(Vec::new());
    // Not before the route is shown.
    assert_eq!(
        u.r.optimize_blocked(&u.r.doc),
        Some("Waiting for the route…")
    );
    u.answer();
    assert!(u.r.can_optimize(&u.r.doc));

    // The window opens in a window of its own.
    assert!(!u.drawn(Target::Optimize));
    u.click(Target::OptimizeWindow);
    u.frame(Vec::new());
    assert!(u.r.optimize_open && u.drawn(Target::Optimize));

    // Keeping both ends by default: b and c swap, and it says what that saved.
    u.click(Target::Optimize);
    u.frame(Vec::new());
    assert!(u.drawn(Target::CancelOptimize) && !u.drawn(Target::Optimize));
    let req = u.optimized(Ok(&[0, 2, 1, 3]));
    let ends = req.optimize.unwrap();
    assert!(ends.keep_first && ends.keep_last && !ends.round_trip);
    assert_eq!(req.stops.len(), 4);
    assert_eq!(u.names(), "acbd");
    let kinds: Vec<StopAction> = u.r.doc.stops().iter().map(|s| s.0).collect();
    use StopAction::{Add, From, To};
    assert_eq!(kinds, [From, Add, Add, To]);
    match &u.r.reordered {
        Some(Reordered::Saved { time_s, metres, .. }) => {
            assert_eq!((*time_s, *metres), (180.0, 1500.0));
        }
        r => panic!("{r:?}"),
    }
    assert!(u.r.route.is_some() && u.r.waiting.is_none());
    assert!(u.r.overlay_lines()[1].contains("order 3.0 ms"));

    // Undo puts the old order back and routes it.
    u.click(Target::Undo);
    assert_eq!(u.names(), "abcd");
    assert!(u.r.reordered.is_none());
    assert_eq!(u.answer(), 4);

    // Cancelled while it runs: the route shown stays, and the button is back.
    u.click(Target::Optimize);
    u.frame(Vec::new());
    u.click(Target::CancelOptimize);
    u.frame(Vec::new());
    assert!(u.r.waiting.is_none() && u.r.route.is_some());
    assert!(u.drawn(Target::Optimize));
    assert_eq!(u.names(), "abcd");

    // Already the quickest: no Undo. A stop changed lets go of the note.
    u.click(Target::Optimize);
    u.optimized(Ok(&[0, 1, 2, 3]));
    assert!(matches!(u.r.reordered, Some(Reordered::Already)));
    assert!(!u.drawn(Target::Undo));
    assert!(u.drawn(Target::Optimize));
    // (Here the window is drawn inside the test's, over the panel's buttons.)
    u.click(Target::CloseOptimize);
    u.click(Target::Reverse);
    assert!(u.r.reordered.is_none());
    u.answer();
    assert_eq!(u.names(), "dcba");
    u.click(Target::OptimizeWindow);
    u.frame(Vec::new());

    // A round trip: from the first, every other stop reordered, and back.
    u.click(Target::RoundTrip);
    assert!(u.r.doc.ends.round_trip);
    u.frame(Vec::new());
    u.click(Target::Optimize);
    // The box cleared while it runs changes the next one, not this one.
    u.r.doc.ends.round_trip = false;
    let req = u.optimized(Ok(&[0, 3, 1, 2]));
    u.r.doc.ends.round_trip = true;
    assert!(req.optimize.unwrap().round_trip);
    assert_eq!(u.names(), "dacbd");
    assert_eq!(u.r.route.as_ref().unwrap().trip.snaps.len(), 5);
    // Back at the start already: optimized again without the return, which comes back.
    u.click(Target::Optimize);
    let req = u.optimized(Ok(&[0, 2, 1, 3]));
    assert_eq!(req.stops.len(), 4);
    assert_eq!(u.names(), "dcabd");

    // A failure says so and keeps the route.
    u.click(Target::Optimize);
    u.optimized(Err("stop 2 has no road within reach"));
    assert!(matches!(&u.r.reordered, Some(Reordered::Failed(e)) if e.contains("stop 2")));
    assert!(u.r.route.is_some());
    assert_eq!(u.names(), "dcabd");

    // Close, and Optimize… again, close and open it.
    u.click(Target::CloseOptimize);
    u.frame(Vec::new());
    assert!(!u.r.optimize_open && !u.drawn(Target::Optimize));
    u.click(Target::OptimizeWindow);
    u.frame(Vec::new());
    assert!(u.drawn(Target::Optimize));
    u.click(Target::CloseOptimize);
    assert!(!u.r.optimize_open);
}

#[test]
fn alternatives_from_the_list() {
    use crate::routing::LegAlts;
    use crate::routing::tests::alternatives;
    let mut u = Ui::new();
    u.r.apply(StopAction::From, named("a", 40.0));
    u.r.apply(StopAction::Add, named("b", 40.2));
    u.r.apply(StopAction::To, named("c", 40.4));
    u.frame(Vec::new());
    let req = u.r.worker.take_request().unwrap();
    let a = answer(&req);
    let alts = alternatives(&a, &[]);
    u.tx.send(a.into()).unwrap();
    u.frame(Vec::new());
    u.frame(Vec::new());
    // A row per leg, closed: nothing asked, nothing to pick.
    assert!(u.drawn(Target::Leg(0)) && u.drawn(Target::Leg(1)));
    assert!(!u.drawn(Target::Alternative(1, 0)));
    assert!(u.r.worker.take_alternatives().is_none());
    let steps = |u: &Ui| {
        u.r.targets
            .iter()
            .filter(|t| matches!(t.0, Target::Step(_)))
            .count()
    };
    assert_eq!(steps(&u), 6);

    // Opening the second leg's row looks for its routes, then lists them.
    u.click(Target::Leg(1));
    assert_eq!(u.r.expanded, [false, true]);
    assert_eq!(u.r.worker.take_alternatives(), Some((req.id, vec![1])));
    u.frame(Vec::new());
    assert!(u.r.looking() && !u.drawn(Target::Alternative(1, 0)));
    for x in alts {
        u.tx.send(x).unwrap();
    }
    u.frame(Vec::new());
    u.frame(Vec::new());
    // The first leg's was not asked for: dropped.
    assert!(matches!(u.r.alts[0], LegAlts::NotAsked));
    assert!(u.drawn(Target::Alternative(1, 0)) && u.drawn(Target::Alternative(1, 1)));
    assert!(!u.drawn(Target::Alternative(0, 0)));
    assert_eq!(u.r.chosen, [0, 0]);

    // Picking the second updates the totals and the directions; the pick of a step goes.
    u.click(Target::Step(1));
    assert_eq!(u.r.picked, Some(1));
    u.click(Target::Alternative(1, 1));
    assert_eq!(u.r.chosen, [0, 1]);
    assert!(u.r.picked.is_none());
    let r = u.r.route.as_ref().unwrap();
    assert_eq!((r.trip.time_s(), r.trip.metres()), (600.0, 8000.0));
    assert_eq!(r.steps[4].metres, 2500.0);
    assert!(u.r.overlays.iter().any(|o| o.0 == Look::Alternative));
    assert_eq!(steps(&u), 6);
    // And back, once the page has been laid out again.
    u.frame(Vec::new());
    u.click(Target::Alternative(1, 0));
    assert_eq!(u.r.chosen, [0, 0]);
    assert_eq!(u.r.route.as_ref().unwrap().trip.time_s(), 360.0);
    // Closing the row hides the list and the grey line; the route picked stays.
    u.click(Target::Alternative(1, 1));
    u.frame(Vec::new());
    u.click(Target::Leg(1));
    assert_eq!(u.r.expanded, [false, false]);
    u.frame(Vec::new());
    assert!(!u.drawn(Target::Alternative(1, 0)));
    let grey = u.r.overlays.iter().find(|o| o.0 == Look::Alternative);
    assert!(grey.is_none_or(|g| g.1.is_empty()));
    assert_eq!(u.r.chosen, [0, 1]);

    // Ranked best for its turns: the quickest stays shown, and the list says so.
    let c = match &u.r.alts[1] {
        LegAlts::Found(c) => c.clone(),
        _ => panic!("found"),
    };
    let mut c = c;
    c.best = 1;
    c.routes[0].turns.uturns = 2;
    assert_eq!(
        super::ranked_note(&c).unwrap(),
        "With turn costs, the route via US 33 ranks best: 4 min slower on paper, 2 fewer \
         U-turns."
    );
}

/// *Depart at*, a stop's time there, a night at a stop, and a night along a leg made a stop
/// (step 4.5). The stub has no zones: times are in the computer's.
#[test]
fn schedule() {
    use super::super::times::Mode;
    let mut u = Ui::new();
    u.r.apply(StopAction::From, named("a", 40.0));
    u.r.apply(StopAction::Add, named("b", 40.2));
    u.r.apply(StopAction::To, named("c", 40.4));
    u.frame(Vec::new());
    u.answer();
    assert!(!u.r.targets.iter().any(|t| matches!(t.0, Target::Stay(_))));

    // Closed and with no time: no choices. Opened, Depart at.
    assert!(
        !u.r.targets
            .iter()
            .any(|t| t.0 == Target::Mode(Mode::Depart))
    );
    u.click(Target::Times);
    u.frame(Vec::new());
    u.click(Target::Mode(Mode::Depart));
    assert_eq!(u.r.doc.plan.mode, Mode::Depart);
    assert!(!u.r.doc.plan.date.is_empty());
    u.r.doc.plan.date = "2026-09-01".into();
    u.r.doc.plan.time = "08:00".into();
    u.r.doc.plan.s.window = false;
    u.r.retime();
    u.frame(Vec::new());
    // With a time set, the section still closes, and opens again.
    u.click(Target::Times);
    u.frame(Vec::new());
    assert!(
        !u.r.targets
            .iter()
            .any(|t| t.0 == Target::Mode(Mode::Depart))
    );
    assert_eq!(u.r.doc.plan.mode, Mode::Depart);
    u.click(Target::Times);
    u.frame(Vec::new());
    assert!(
        u.r.targets
            .iter()
            .any(|t| t.0 == Target::Mode(Mode::Depart))
    );
    let t = u.r.timed().expect("a schedule");
    // Two legs of 3 minutes.
    assert_eq!(
        t.sched
            .departure()
            .unwrap()
            .strftime("%-I:%M %p")
            .to_string(),
        "8:00 AM"
    );
    assert_eq!(
        t.sched.arrival().unwrap().strftime("%-I:%M %p").to_string(),
        "8:06 AM"
    );
    assert_eq!(t.sched.days(), 1);
    // Only the stop between the ends has a time there.
    let stays: Vec<Target> =
        u.r.targets
            .iter()
            .map(|t| t.0)
            .filter(|t| matches!(t, Target::Stay(_)))
            .collect();
    assert_eq!(stays, [Target::Stay(1)]);

    // Overnight at stop 2: on the next morning at 8:00.
    u.click(Target::Stay(1));
    u.frame(Vec::new());
    u.click(Target::Overnight(1));
    assert!(u.r.doc.stops()[1].1.stay.overnight);
    u.frame(Vec::new());
    let t = u.r.timed().expect("a schedule");
    assert_eq!(t.sched.days(), 2);
    assert_eq!(t.sched.events[0].stop, Some(1));
    let next = t.sched.depart[1].as_ref().unwrap();
    assert_eq!(
        next.strftime("%Y-%m-%d %H:%M").to_string(),
        "2026-09-02 08:00"
    );
    // A night at a stop is not made a stop again.
    assert!(
        !u.r.targets
            .iter()
            .any(|t| matches!(t.0, Target::MakeOvernight(_)))
    );

    // A driving day of 2 minutes: the first leg ends on day 2, and its night can be made a
    // stop.
    u.click(Target::Overnight(1));
    u.r.doc.plan.s.window = true;
    u.r.doc.plan.s.day_start = "08:00".into();
    u.r.doc.plan.s.day_end = "08:02".into();
    u.r.retime();
    u.frame(Vec::new());
    u.frame(Vec::new());
    let t = u.r.timed().expect("a schedule");
    let night = t
        .sched
        .events
        .iter()
        .position(|e| e.stop.is_none())
        .unwrap();
    assert_eq!(t.sched.events[night].leg, 0);
    // Its row and the map's disc take the day from the event, not from the row's text.
    let day = t.sched.events[night].day;
    let note =
        u.r.notes
            .iter()
            .find(|n| n.movable)
            .expect("the night's row");
    assert_eq!(note.kind, NoteKind::Night { event: night, day });
    assert!(note.text.starts_with(&format!("Day {day} ")));
    u.click(Target::MakeOvernight(night));
    let stops = u.r.doc.stops();
    assert_eq!(stops.len(), 4);
    assert!(stops[1].1.stay.overnight);
    assert_eq!(u.answer(), 4);
}

#[test]
fn a_leg_with_no_route_has_a_row_where_its_steps_would_be() {
    use omp_core::route::Kind;
    let step = crate::routing::tests::step;
    // Legs 0 and 2 routed, 1 and 3 not.
    let steps = [
        step(Kind::Depart, 0, 0..1, 100.0),
        step(Kind::Stop, 0, 1..2, 0.0),
        step(Kind::Depart, 2, 2..3, 100.0),
        step(Kind::Stop, 2, 3..4, 0.0),
    ];
    let gaps = [
        (1, "No route from stop 2 to stop 3".to_string()),
        (3, "No route from stop 4 to the destination".into()),
    ];
    let ctx = egui::Context::default();
    let mut rows = None;
    let mut out = ctx.run_ui(Default::default(), |ui| {
        rows = Some(Rows::new(
            ui,
            &steps,
            &[],
            &gaps,
            false,
            300.0,
            Units::Miles,
        ));
    });
    out.textures_delta.clear();
    let rows = rows.unwrap();
    assert_eq!(
        rows.rows,
        [
            Row::Step(0),
            Row::Step(1),
            Row::Gap(0),
            Row::Step(2),
            Row::Step(3),
            Row::Gap(1)
        ]
    );
    assert_eq!(rows.heights.len(), rows.rows.len());
    assert_eq!(rows.gaps[0], "No route from stop 2 to stop 3");
}

/// Breaks count in the trip's total time with or without a time set; with none, no clock
/// shows (the day's hours need one).
#[test]
fn total_time_with_breaks() {
    use super::super::times::Mode;
    let mut u = Ui::new();
    u.r.apply(StopAction::From, named("a", 40.0));
    u.r.apply(StopAction::To, named("b", 40.2));
    u.frame(Vec::new());
    u.answer();
    let driving = u.r.route.as_ref().unwrap().trip.time_s();
    assert_eq!(u.r.total_s(), None);

    // Breaks, no time: the total grows by the breaks, and nothing is timed.
    u.r.doc.plan.s.breaks = true;
    u.r.doc.plan.s.break_every_h = 0.04;
    u.r.doc.plan.s.break_min = 5.0;
    u.r.retime();
    u.frame(Vec::new());
    let breaks = (driving / 144.0 - 1e-9).floor();
    assert!(breaks >= 1.0, "{driving}");
    let total = u.r.total_s().expect("a total with breaks");
    assert!(
        (total - driving - breaks * 300.0).abs() < 2.0,
        "{total} {driving}"
    );
    assert!(u.r.timed().is_none());
    assert!(u.r.notes.is_empty());

    // Breaks off: the driving alone.
    u.r.doc.plan.s.breaks = false;
    u.r.retime();
    u.frame(Vec::new());
    assert_eq!(u.r.total_s(), None);

    // With a time, the same total as the schedule's.
    u.r.doc.plan.s.breaks = true;
    u.r.doc
        .plan
        .set_mode(Mode::Depart, &jiff::tz::TimeZone::UTC);
    u.r.doc.plan.date = "2026-09-01".into();
    u.r.doc.plan.time = "08:00".into();
    u.r.doc.plan.s.window = false;
    u.r.retime();
    u.frame(Vec::new());
    let with_time = u.r.total_s().expect("a total");
    assert!((with_time - total).abs() < 2.0, "{with_time} {total}");
    assert!(u.r.timed().is_some());
}

#[test]
fn a_stop_moves_with_the_keys() {
    let mut u = Ui::new();
    u.r.apply(StopAction::From, named("a", 40.0));
    u.r.apply(StopAction::Add, named("b", 40.2));
    u.r.apply(StopAction::To, named("c", 40.4));
    u.frame(Vec::new());
    u.answer();
    let key = |key, modifiers| Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    let (alt, none) = (egui::Modifiers::ALT, egui::Modifiers::NONE);
    // Nothing has the keys: nothing moves.
    u.frame(vec![key(Key::ArrowDown, alt)]);
    assert_eq!(u.names(), "abc");
    // The first row is the first thing Tab comes to.
    u.frame(vec![key(Key::Tab, none)]);
    u.frame(Vec::new());
    u.frame(vec![key(Key::ArrowDown, alt)]);
    assert_eq!(u.names(), "bac");
    // The keys go with the stop, and it stops at the end.
    u.frame(Vec::new());
    u.frame(vec![key(Key::ArrowDown, alt)]);
    assert_eq!(u.names(), "bca");
    u.frame(Vec::new());
    u.frame(vec![key(Key::ArrowDown, alt)]);
    assert_eq!(u.names(), "bca");
    u.frame(Vec::new());
    u.frame(vec![key(Key::ArrowUp, alt)]);
    assert_eq!(u.names(), "bac");
    // A row clicked moves too, step after step, without holding the map's keys.
    u.frame(vec![key(Key::Escape, none)]);
    u.click(Target::Row(2));
    assert!(!u.ctx.egui_wants_keyboard_input());
    u.frame(vec![key(Key::ArrowUp, alt)]);
    u.frame(vec![key(Key::ArrowUp, alt)]);
    assert_eq!(u.names(), "cba");
    // Not once the stops are others.
    u.r.remove_stop(1);
    u.frame(vec![key(Key::ArrowDown, alt)]);
    assert_eq!(u.names(), "ca");
}

/// An address found late for a stop, and times set at the stops, while *Optimize* runs or
/// after it: nothing of either is lost.
#[test]
fn optimize_keeps_late_names_and_new_times() {
    let stay = |min: f64| Stay {
        s: min * 60.0,
        overnight: false,
    };
    let address = |p, label: &str| omp_core::here::HereAddress {
        label: label.into(),
        p,
        dist_m: 5.0,
        approx: false,
        street: Some(3),
        postcode: None,
        units: Vec::new(),
    };
    let mut u = Ui::new();
    let unnamed = |lat| Place {
        name: None,
        ..named("", lat)
    };
    u.r.apply(StopAction::From, named("a", 40.0));
    u.r.apply(StopAction::Add, unnamed(40.4));
    u.r.apply(StopAction::Add, unnamed(40.2));
    u.r.apply(StopAction::To, named("d", 40.6));
    let (b, c) = (u.r.doc.via[0].p, u.r.doc.via[1].p);
    u.frame(Vec::new());
    u.answer();
    u.click(Target::OptimizeWindow);
    u.frame(Vec::new());
    u.click(Target::Optimize);
    // While it runs.
    let r = &mut u.r;
    r.ui.name_stops_at(&mut r.doc, b, &address(b, "b"));
    r.ui.set_stay(&mut r.doc, 1, stay(30.0));
    assert!(r.waiting.is_some() && r.optimizing.is_some());
    u.optimized(Ok(&[0, 2, 1, 3]));
    assert_eq!(u.r.doc.via[1].name.as_deref(), Some("b"));
    assert_eq!(u.r.doc.via[1].stay, stay(30.0));
    // Asked for again from the street found; what it saved is still there to undo.
    assert_eq!(u.answer(), 4);
    assert!(matches!(u.r.reordered, Some(Reordered::Saved { .. })));
    // After it.
    let r = &mut u.r;
    r.ui.name_stops_at(&mut r.doc, c, &address(c, "c"));
    r.ui.set_stay(&mut r.doc, 1, stay(10.0));
    u.frame(Vec::new());
    assert_eq!(u.names(), "acbd");
    u.answer();
    u.click(Target::Undo);
    assert_eq!(u.names(), "abcd");
    let stays: Vec<Stay> = u.r.doc.via.iter().map(|s| s.stay).collect();
    assert_eq!(stays, [stay(30.0), stay(10.0)]);
}

#[test]
fn a_trip_put_back_is_routed_only_when_its_route_changed() {
    let mut u = Ui::new();
    u.r.apply(StopAction::From, named("a", 40.0));
    u.r.apply(StopAction::To, named("b", 40.2));
    u.frame(Vec::new());
    u.answer();
    let before = u.r.doc.clone();
    u.r.doc.plan.mode = Mode::Depart;
    let r = &mut u.r;
    let old = std::mem::replace(&mut r.doc, before.clone());
    r.ui.restore(&mut r.doc, &old);
    assert!(r.waiting.is_none() && r.route.is_some());
    u.r.apply(StopAction::Clear, Place::at([0.0, 0.0]));
    assert!(u.r.route.is_none());
    let r = &mut u.r;
    let old = std::mem::replace(&mut r.doc, before);
    r.ui.restore(&mut r.doc, &old);
    assert_eq!(u.names(), "ab");
    assert_eq!(u.answer(), 2);
}

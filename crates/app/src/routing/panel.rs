//! The route page of the side panel (phase 3 steps 3.7 and 3.8): the stops in order (drag a
//! stop's handle to move it, × to remove it), a row of Clear, Reverse and *Optimize…*, the
//! avoid options under *More options*, the distance and driving time in all and per leg,
//! notices about the route, and the directions. A stop's row last clicked, or reached with
//! Tab, is moved by Alt and the arrow keys. Clicking a step flies to it and draws its
//! stretch over the route; Escape lets go of it. *Optimize…* (phase 4 step 4.1) opens a
//! window beside the panel that reorders the stops, keeping the ends checked, says what it
//! saved and offers Undo. Under the totals, each leg has a row with its distance and time
//! that opens to its routes (step 4.3): they are looked for then, listed with the one shown
//! selected, and drawn grey on the map until the row is closed; clicking another shows it.
//! *Depart at / Arrive by* (step 4.5) has its own section under *More options*: the date
//! and time, the driving day and the breaks. With a time, each stop's row says when it
//! arrives and leaves, with a field for the time spent there, and the directions get a
//! column of clock times and rows for each night ("Day 2"), break and zone crossing; a
//! night along a leg can be made a stop. Times in another zone than the departure's are
//! drawn in an accent colour.

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use omp_core::geo;
use omp_core::route::{FERRY, Kind, Modifier, Step, TOLL};
use omp_core::schedule::Stay;

use super::times::{Mode, Note, NoteKind, parse_time};
use super::worker::Choices;
use super::{
    LegAlts, Place, Reordered, RouteUi, StopAction, TripDoc, delta_text, duration_text, end, start,
    via,
};
use crate::camera::{self, Camera};
use crate::dialog::{self, Size};
use crate::keys::{self, Command};
use crate::scale::Units;
use crate::search::distance_text;
use crate::theme::{Glyph, accent, approx, icon_button, ink, row, weak};

const ICON: f32 = 20.0;
/// Where a step's text starts, from the row's left, and the line under it.
const TEXT_X: f32 = ICON + 14.0;
const STEP_FONT: FontId = FontId::proportional(13.5);
const SUB_H: f32 = 16.0;
/// The directions' column of clock times, when a time is set.
const TIME_W: f32 = 64.0;
const SMALL: FontId = FontId::proportional(11.5);
/// The *Make overnight stop* button under a night's row.
const BUTTON_H: f32 = 20.0;
/// What a click or a drag in the page landed on, for the tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Clear,
    /// A stop's row: where it is clicked and dragged, and where a dragged stop is dropped.
    Row(usize),
    Remove(usize),
    Reverse,
    /// *Optimize…*, which opens and closes the window.
    OptimizeWindow,
    MoreOptions,
    Avoid(u8),
    Optimize,
    CancelOptimize,
    CloseOptimize,
    KeepFirst,
    KeepLast,
    RoundTrip,
    Undo,
    /// A leg's row, which opens and closes its routes.
    Leg(usize),
    /// A leg's route in its list.
    Alternative(usize, usize),
    Step(usize),
    /// *Depart at / Arrive by*'s row, and its choices.
    Times,
    Mode(Mode),
    /// A stop's time there, which opens its field.
    Stay(usize),
    Overnight(usize),
    /// *Make overnight stop* under a night's row: the schedule's event.
    MakeOvernight(usize),
}

/// Where Alt and an arrow key, pressed now, move the `i`th of `n` rows.
fn moved_to(ctx: &egui::Context, i: usize, n: usize) -> Option<usize> {
    let pressed = |key| ctx.input_mut(|s| s.consume_key(egui::Modifiers::ALT, key));
    let (up, down) = (pressed(egui::Key::ArrowUp), pressed(egui::Key::ArrowDown));
    match (up, down) {
        (true, false) => i.checked_sub(1),
        (false, true) => Some(i + 1).filter(|&to| to < n),
        _ => None,
    }
}

/// A change asked for in the page, made once it is drawn.
enum Edit {
    Clear,
    Move(usize, usize),
    Remove(usize),
    /// Show a stop on the map.
    Show(usize),
    Reverse,
    Avoid(u8, bool),
    Optimize,
    CancelOptimize,
    Undo,
    Expand(usize, bool),
    Choose(usize, usize),
    Pick(usize),
    Mode(Mode),
    Retime,
    Stay(usize, Stay),
    MakeOvernight(usize),
}

impl RouteUi {
    /// Escape lets go of the step picked. Returns whether it did.
    pub fn escape(&mut self, ctx: &egui::Context) -> bool {
        if self.picked.is_none() || ctx.egui_wants_keyboard_input() {
            return false;
        }
        let esc = keys::take(ctx, Command::Close);
        if esc {
            self.pick(None);
        }
        esc
    }

    /// Draws the page in `ui`, the directions filling what is left of its height. Returns
    /// the view to fly to when a step or a stop is clicked.
    pub fn page_ui(
        &mut self,
        doc: &mut TripDoc,
        ui: &mut egui::Ui,
        cam: &Camera,
        units: Units,
    ) -> Option<(camera::Vec2, f64)> {
        self.targets.clear();
        self.refresh_times(doc);
        let mut edits = Vec::new();
        if doc.has_stops() {
            self.stop_rows(doc, ui, &mut edits);
            ui.add_space(4.0);
        }
        self.options(doc, ui, &mut edits);
        self.optimize_window(doc, &ui.ctx().clone(), units, &mut edits);
        ui.separator();
        self.summary(doc, ui, units, &mut edits);
        let left = ui.available_height();
        self.directions(ui, left.max(80.0), units, &mut edits);
        let mut fly = None;
        for e in edits {
            match e {
                Edit::Clear => self.apply(doc, StopAction::Clear, Place::at([0.0, 0.0])),
                Edit::Move(a, b) => self.move_stop(doc, a, b),
                Edit::Remove(i) => self.remove_stop(doc, i),
                Edit::Show(i) => {
                    fly = Some(cam.point_view(geo::to_unit(doc.stops()[i].1.p)));
                }
                Edit::Reverse => self.reverse(doc),
                Edit::Avoid(flag, on) => self.set_avoid(doc, flag, on),
                Edit::Optimize => self.optimize(doc),
                Edit::CancelOptimize => self.cancel_optimize(doc),
                Edit::Undo => self.undo_optimize(doc),
                Edit::Expand(leg, open) => self.expand(leg, open),
                Edit::Choose(leg, k) => self.choose(doc, leg, k),
                Edit::Pick(i) => {
                    self.pick(Some(i));
                    fly = self.step_view(i, cam.size);
                }
                Edit::Mode(m) => {
                    let stops = doc.stops();
                    let at = doc.plan.anchor(stops.len());
                    let tz = stops.get(at).map(|(_, p)| self.tz_at(p.p));
                    let tz = tz.unwrap_or(jiff::tz::TimeZone::UTC);
                    doc.plan.set_mode(m, &tz);
                    self.retime();
                }
                Edit::Retime => self.retime(),
                Edit::Stay(i, stay) => self.set_stay(doc, i, stay),
                Edit::MakeOvernight(k) => self.make_overnight(doc, k),
            }
        }
        fly
    }

    /// The stops, each a row with its numbered pin, name and remove button: clicking it shows
    /// the stop on the map, and dragging it anywhere but on the button changes the order.
    fn stop_rows(&mut self, doc: &TripDoc, ui: &mut egui::Ui, edits: &mut Vec<Edit>) {
        let stops: Vec<(StopAction, String)> = doc
            .stops()
            .iter()
            .map(|(k, p)| (*k, p.name.clone().unwrap_or_default()))
            .collect();
        let roads = self.route.as_ref().map(|r| r.roads.clone());
        let places: Vec<_> = doc.stops().iter().map(|(_, p)| p.p).collect();
        let n = stops.len();
        for (i, (kind, name)) in stops.iter().enumerate() {
            let mut shown_name = String::new();
            let row = row(ui, Sense::click_and_drag(), |ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        let fill = match kind {
                            StopAction::From => start(),
                            StopAction::To => end(),
                            _ => via(),
                        };
                        numbered(ui, fill, i + 1);
                        // A search result by its name; a point on the map by the road it is on.
                        let road = roads
                            .as_ref()
                            .and_then(|r| r.get(i))
                            .filter(|r| !r.is_empty());
                        let ll = geo::unit_to_lonlat(geo::to_unit(places[i]));
                        let text = match (name.is_empty(), road) {
                            (false, _) => name.clone(),
                            (true, Some(r)) => format!("Near {r}"),
                            (true, None) => format!("{:.5}, {:.5}", ll[1], ll[0]),
                        };
                        shown_name.clone_from(&text);
                        let what = match kind {
                            StopAction::From => "Start",
                            StopAction::To => "Destination",
                            _ => "Stop",
                        };
                        let order = match n > 1 {
                            true => "; drag to change the order, or click it and press Alt+\u{2191} or \u{2193}",
                            false => "",
                        };
                        let rest = ui.available_width() - 26.0;
                        ui.allocate_ui(Vec2::new(rest.max(40.0), 18.0), |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(text).color(ink()))
                                    .truncate()
                                    .selectable(false),
                            )
                            .on_hover_text(format!(
                                "{what}: {:.5}, {:.5}\nClick to show it on the map{order}",
                                ll[1], ll[0]
                            ));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let r = icon_button(ui, Glyph::Close, 18.0)
                                .on_hover_text("Remove this stop");
                            self.targets.push((Target::Remove(i), r.rect));
                            if r.clicked() {
                                edits.push(Edit::Remove(i));
                            }
                        });
                    });
                    self.stop_times(doc, ui, i, n, edits);
                })
            });
            let row = row.response;
            self.targets.push((Target::Row(i), row.rect));
            let label = format!("Stop {}: {}", i + 1, shown_name);
            row.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label.as_str()));
            if self.focus_row == Some(i) {
                self.focus_row = None;
                row.request_focus();
            }
            // Clicked, or reached with Tab, a row moves with the keys, which go with it.
            let focus = row.has_focus();
            let clicked = self.clicked_row == Some((i, n)) && !ui.ctx().egui_wants_keyboard_input();
            if (focus || clicked)
                && edits.is_empty()
                && let Some(to) = moved_to(ui.ctx(), i, n)
            {
                edits.push(Edit::Move(i, to));
                match focus {
                    true => self.focus_row = Some(to),
                    false => self.clicked_row = Some((to, n)),
                }
            }
            row.dnd_set_drag_payload(i);
            if row.clicked() {
                self.clicked_row = Some((i, n));
                edits.push(Edit::Show(i));
            }
            if let Some(from) = row.dnd_hover_payload::<usize>()
                && *from != i
            {
                // Where the stop would go: above this row when it comes from below.
                let y = match *from > i {
                    true => row.rect.top(),
                    false => row.rect.bottom(),
                };
                ui.painter()
                    .hline(row.rect.x_range(), y, Stroke::new(2.0, start()));
            }
            if let Some(from) = row.dnd_release_payload::<usize>() {
                edits.push(Edit::Move(*from, i));
            }
        }
    }

    /// Clear, Reverse and *Optimize…* in a row, a spinner while a route is looked for, and
    /// the avoid options under *More options*.
    fn options(&mut self, doc: &mut TripDoc, ui: &mut egui::Ui, edits: &mut Vec<Edit>) {
        let full = doc.from.is_some() && doc.to.is_some();
        ui.horizontal(|ui| {
            let r = ui
                .add_enabled(doc.has_stops(), egui::Button::new("Clear"))
                .on_hover_text(format!(
                    "Remove every stop and the route ({} brings them back)",
                    keys::hint(Command::Undo)
                ));
            self.targets.push((Target::Clear, r.rect));
            if r.clicked() {
                edits.push(Edit::Clear);
            }
            let r = ui
                .add_enabled(full, egui::Button::new("Reverse"))
                .on_hover_text("Swap the start and the destination, and reverse the stops between");
            self.targets.push((Target::Reverse, r.rect));
            if r.clicked() {
                edits.push(Edit::Reverse);
            }
            let r = ui
                .add_enabled(
                    full,
                    egui::Button::new("Optimize…").selected(self.optimize_open),
                )
                .on_hover_text("Put the stops in the order that makes the trip quickest");
            self.targets.push((Target::OptimizeWindow, r.rect));
            if r.clicked() {
                self.optimize_open = !self.optimize_open;
            }
            if self.waiting.is_some() {
                ui.add(egui::Spinner::new().size(12.0).color(weak()));
            }
        });
        let open = self.more_open;
        let hover = match open {
            true => "Hide these options",
            false => "Avoid tolls or ferries",
        };
        let r = fold_row(
            ui,
            "more-options",
            open,
            &more_title(doc.avoid),
            Some(hover),
        );
        self.targets.push((Target::MoreOptions, r.rect));
        if r.clicked() {
            self.more_open = !open;
        }
        if open {
            ui.indent("more-options", |ui| {
                for (flag, label) in [(TOLL, "Avoid tolls"), (FERRY, "Avoid ferries")] {
                    let mut on = doc.avoid & flag != 0;
                    let r = ui.checkbox(&mut on, label);
                    self.targets.push((Target::Avoid(flag), r.rect));
                    if r.changed() {
                        edits.push(Edit::Avoid(flag, on));
                    }
                }
            });
        }
        self.times_section(doc, ui, edits);
    }

    /// Under stop `i`'s row, with a time set: when it arrives and leaves, and for a stop
    /// between the ends, its time there, which opens a field to change it.
    fn stop_times(
        &mut self,
        doc: &TripDoc,
        ui: &mut egui::Ui,
        i: usize,
        n: usize,
        edits: &mut Vec<Edit>,
    ) -> Option<egui::Response> {
        let t = self.timed()?;
        let days = t.sched.days() > 1;
        let (arrive, depart) = (
            t.sched.arrive.get(i)?.clone(),
            t.sched.depart.get(i)?.clone(),
        );
        let main = arrive.as_ref().or(depart.as_ref())?;
        let shown = t.show(main, days);
        let text = match (&arrive, &depart) {
            (None, Some(_)) => format!("Leaves {}", shown.text),
            (Some(_), None) => format!("Arrives {}", shown.text),
            (Some(a), Some(d)) if a.timestamp() == d.timestamp() => {
                format!("Arrives {}", shown.text)
            }
            (Some(_), Some(d)) => {
                let same_day = arrive.as_ref().is_some_and(|a| a.date() == d.date());
                let leaves = super::times::clock(d, days && !same_day);
                format!("Arrives {}, leaves {leaves}", shown.text)
            }
            (None, None) => return None,
        };
        let color = if shown.against.is_some() {
            accent()
        } else {
            weak()
        };
        let stay = doc.stops().get(i).map(|(_, p)| p.stay).unwrap_or_default();
        let between = i > 0 && i + 1 < n;
        // Under the name, wrapping there: the times, and on a line of their own the
        // difference from the departure's zone and the time spent there.
        let r = ui.horizontal(|ui| {
            ui.add_space(38.0);
            ui.vertical(|ui| {
                let label = ui.label(egui::RichText::new(text).size(11.5).color(color));
                if let Some(h) = &shown.hover {
                    label.on_hover_text(h);
                }
                if shown.against.is_none() && !between {
                    return;
                }
                ui.horizontal_wrapped(|ui| {
                    if let Some(a) = &shown.against {
                        ui.label(egui::RichText::new(a).size(11.5).color(accent()));
                    }
                    if !between {
                        return;
                    }
                    let chip = match (stay.overnight, stay.s) {
                        (true, _) => "overnight".to_string(),
                        (false, s) if s > 0.0 => format!("{} here", duration_text(s)),
                        _ => "time here…".into(),
                    };
                    let r = ui
                        .add(egui::Button::new(egui::RichText::new(chip).size(11.5)).small())
                        .on_hover_text("Time spent at this stop");
                    self.targets.push((Target::Stay(i), r.rect));
                    if r.clicked() {
                        self.stay_open = match self.stay_open == Some(i) {
                            true => None,
                            false => Some(i),
                        };
                    }
                });
            });
        });
        if between && self.stay_open == Some(i) {
            ui.horizontal(|ui| {
                ui.add_space(38.0);
                let mut s = stay;
                let mut min = (s.s / 60.0).round();
                ui.label(egui::RichText::new("Time here").size(11.5).color(ink()));
                let r = ui.add_enabled(
                    !s.overnight,
                    egui::DragValue::new(&mut min)
                        .range(0.0..=24.0 * 60.0)
                        .speed(1.0)
                        .suffix(" min"),
                );
                if r.changed() {
                    s.s = min * 60.0;
                }
                let r = ui
                    .checkbox(&mut s.overnight, "Overnight")
                    .on_hover_text("Stay the night here: the trip goes on at the next day's start");
                self.targets.push((Target::Overnight(i), r.rect));
                if s != stay {
                    edits.push(Edit::Stay(i, s));
                }
            });
        }
        Some(r.response)
    }

    /// *Depart at / Arrive by*: closed by default, and closed or opened like *More
    /// options* whether a time is set or not; closed, its title says what is set. Off, a departure time or an arrival time, in the zone of the stop it is at;
    /// the driving day; the breaks.
    fn times_section(&mut self, doc: &mut TripDoc, ui: &mut egui::Ui, edits: &mut Vec<Edit>) {
        let set = doc.plan.mode != Mode::Off;
        let open = self.times_open;
        let title = self.times_title(doc);
        let hover = match open {
            true => "Hide these options",
            false => "Time the trip: when to leave or arrive, and the hours to drive",
        };
        let r = fold_row(ui, "times", open, &title, Some(hover));
        self.targets.push((Target::Times, r.rect));
        if r.clicked() {
            self.times_open = !open;
        }
        if !open {
            return;
        }
        let mut changed = false;
        ui.indent("times", |ui| {
            ui.horizontal_wrapped(|ui| {
                for (m, label) in [
                    (Mode::Off, "No time"),
                    (Mode::Depart, "Depart at"),
                    (Mode::ArriveBy, "Arrive by"),
                ] {
                    let r = ui.radio(doc.plan.mode == m, label);
                    self.targets.push((Target::Mode(m), r.rect));
                    if r.clicked() && doc.plan.mode != m {
                        edits.push(Edit::Mode(m));
                    }
                }
            });
            if set {
                ui.horizontal_wrapped(|ui| {
                    let bad_date = doc.plan.date.trim().parse::<jiff::civil::Date>().is_err();
                    changed |= field(ui, &mut doc.plan.date, 96.0, bad_date, "2026-11-01")
                        .on_hover_text("The date, year-month-day")
                        .changed();
                    let bad = parse_time(&doc.plan.time).is_none();
                    changed |= field(ui, &mut doc.plan.time, 64.0, bad, "8:00 AM")
                        .on_hover_text("The time, like 8:00 AM (24-hour also works)")
                        .changed();
                    let at = match doc.plan.mode {
                        Mode::ArriveBy => "at the destination",
                        _ => "at the start",
                    };
                    let zone = self.timed().and_then(|t| match doc.plan.mode {
                        Mode::ArriveBy => t.sched.arrival(),
                        _ => t.sched.departure(),
                    });
                    let text = match zone {
                        Some(z) => format!("{}, {at}", z.strftime("%Z")),
                        None => at.to_string(),
                    };
                    ui.label(egui::RichText::new(text).size(11.5).color(weak()));
                });
                if doc.plan.time.trim() != doc.plan.s.depart && parse_time(&doc.plan.time).is_some()
                {
                    doc.plan.s.depart = doc.plan.time.trim().to_owned();
                }
            }
            let s = &mut doc.plan.s;
            // The day's hours need a clock; the breaks do not.
            ui.add_enabled_ui(set, |ui| {
                ui.horizontal_wrapped(|ui| {
                    changed |= ui.checkbox(&mut s.window, "Drive from").changed();
                    let bad = parse_time(&s.day_start).is_none();
                    changed |= field(ui, &mut s.day_start, 64.0, bad, "8:00 AM").changed();
                    ui.label("to");
                    let bad = parse_time(&s.day_end).is_none();
                    changed |= field(ui, &mut s.day_end, 64.0, bad, "6:00 PM").changed();
                });
                ui.horizontal_wrapped(|ui| {
                    changed |= ui.checkbox(&mut s.max_drive, "At most").changed();
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut s.max_drive_h)
                                .range(1.0..=24.0)
                                .speed(0.25)
                                .max_decimals(2)
                                .suffix(" h"),
                        )
                        .changed();
                    ui.label("of driving a day");
                });
            });
            ui.horizontal_wrapped(|ui| {
                changed |= ui.checkbox(&mut s.breaks, "A break every").changed();
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut s.break_every_h)
                            .range(0.5..=12.0)
                            .speed(0.25)
                            .max_decimals(2)
                            .suffix(" h"),
                    )
                    .changed();
                ui.label("for");
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut s.break_min)
                            .range(5.0..=240.0)
                            .speed(1.0)
                            .suffix(" min"),
                    )
                    .changed();
            });
            if let Some(e) = self.times_failed() {
                ui.label(egui::RichText::new(e).size(11.5).color(approx()));
            }
            if let Some(t) = self.timed().filter(|t| t.sched.waited) {
                let d = t.sched.departure().map(|z| clock_short(z, false));
                let text = format!(
                    "Leaves at {}, the start of the driving day.",
                    d.unwrap_or_default()
                );
                ui.label(egui::RichText::new(text).size(11.5).color(weak()));
            }
            if set {
                ui.label(
                    egui::RichText::new("Times assume no traffic.")
                        .size(11.5)
                        .color(weak()),
                );
            }
        });
        if changed {
            edits.push(Edit::Retime);
        }
    }

    /// *Depart at / Arrive by*'s title: the time set, in its stop's zone, "Depart Sat Oct
    /// 10, 8:00 AM EDT".
    fn times_title(&self, doc: &TripDoc) -> String {
        let verb = match doc.plan.mode {
            Mode::Off => return "Depart at / Arrive by".into(),
            Mode::Depart => "Depart",
            Mode::ArriveBy => "Arrive by",
        };
        let tz = self.timed().and_then(|t| match doc.plan.mode {
            Mode::ArriveBy => t.sched.arrival(),
            _ => t.sched.departure(),
        });
        let date = doc.plan.date.trim().parse::<jiff::civil::Date>().ok();
        let asked = match (tz, date, parse_time(&doc.plan.time)) {
            (Some(z), Some(d), Some(t)) => z.time_zone().to_zoned(d.to_datetime(t)).ok(),
            _ => None,
        };
        match asked {
            Some(z) => format!("{verb} {}", z.strftime("%a %b %-d, %-I:%M %p %Z")),
            None => verb.into(),
        }
    }

    /// The *Optimize stop order* window: the ends it keeps, Optimize (or Cancel while it
    /// runs), and what it did last, with Undo. Closing it lets a search running finish.
    fn optimize_window(
        &mut self,
        doc: &mut TripDoc,
        ctx: &egui::Context,
        units: Units,
        edits: &mut Vec<Edit>,
    ) {
        if !self.optimize_open {
            return;
        }
        let mut close = false;
        let closed = dialog::show(
            ctx,
            "optimize",
            "Optimize stop order",
            Size::Fit(280.0),
            |ui| {
                let round = doc.ends.round_trip;
                let boxes = [
                    (Target::KeepFirst, "Keep first stop", round),
                    (Target::KeepLast, "Keep last stop", round),
                    (Target::RoundTrip, "Round trip", false),
                ];
                for (target, label, disabled) in boxes {
                    let ends = &mut doc.ends;
                    let on = match target {
                        Target::KeepFirst => &mut ends.keep_first,
                        Target::KeepLast => &mut ends.keep_last,
                        _ => &mut ends.round_trip,
                    };
                    let r = ui.add_enabled(!disabled, egui::Checkbox::new(on, label));
                    let r = match target {
                        Target::RoundTrip => r.on_hover_text("End back at the first stop"),
                        _ => r.on_disabled_hover_text(
                            "A round trip starts and ends at the first stop",
                        ),
                    };
                    self.targets.push((target, r.rect));
                }
                if let Some(done) = &self.reordered {
                    ui.add_space(4.0);
                    let text = match done {
                        Reordered::Saved { time_s, metres, .. } => {
                            let d = distance_text(metres.abs(), units);
                            let m = match *metres < 0.0 {
                                true => format!("; {d} longer"),
                                false => format!(", {d}"),
                            };
                            format!("Saves {}{m}", duration_text(time_s.max(0.0)))
                        }
                        Reordered::Already => "The stops are already in the quickest order.".into(),
                        Reordered::Failed(e) => {
                            format!("The stops could not be reordered ({e}). Try again.")
                        }
                    };
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(text).color(ink()));
                        if matches!(done, Reordered::Saved { .. }) {
                            let r = ui
                                .small_button("Undo")
                                .on_hover_text("Put the stops back in their order before");
                            self.targets.push((Target::Undo, r.rect));
                            if r.clicked() {
                                edits.push(Edit::Undo);
                            }
                        }
                    });
                }
                let blocked = self.optimize_blocked(doc);
                if let Some(why) = blocked.filter(|_| self.optimizing.is_none()) {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(why).color(weak()));
                }
                // Close at the window's right edge (which its title may set): a right-to-left
                // layout would stretch the window to its widest.
                let width = ui.min_rect().width().max(ui.available_width());
                ui.separator();
                ui.horizontal(|ui| {
                    if self.optimizing.is_some() {
                        let r = ui
                            .button("Cancel")
                            .on_hover_text("Stop looking for a quicker order");
                        self.targets.push((Target::CancelOptimize, r.rect));
                        if r.clicked() {
                            edits.push(Edit::CancelOptimize);
                        }
                        ui.add(egui::Spinner::new().size(12.0).color(weak()));
                    } else {
                        let r = ui
                            .add_enabled(blocked.is_none(), egui::Button::new("Optimize"))
                            .on_hover_text("Reorder the stops, keeping the ends checked");
                        self.targets.push((Target::Optimize, r.rect));
                        if r.clicked() {
                            edits.push(Edit::Optimize);
                        }
                    }
                    let close_w = egui::WidgetText::from("Close")
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::TextStyle::Button,
                        )
                        .size()
                        .x
                        + 2.0 * ui.spacing().button_padding.x;
                    let used = ui.min_rect().width() + ui.spacing().item_spacing.x;
                    ui.add_space((width - used - close_w).max(0.0));
                    let r = ui.button("Close");
                    self.targets.push((Target::CloseOptimize, r.rect));
                    close = r.clicked();
                });
            },
        );
        self.optimize_open = !closed && !close;
    }

    /// The totals, each leg's row, and the notices.
    fn summary(&mut self, doc: &TripDoc, ui: &mut egui::Ui, units: Units, edits: &mut Vec<Edit>) {
        let Some(r) = &self.route else {
            let text = match (&self.error, doc.from.is_some() && doc.to.is_some()) {
                (None, _) if !doc.has_stops() => {
                    "Pick a search result or right-click the map: “Route from here”, “Route to here”."
                        .into()
                }
                (Some(e), _) => format!("No route could be worked out ({e}). Try again, or move the stops."),
                (None, true) => "Routing…".into(),
                (None, false) if doc.from.is_none() => {
                    "Pick a search result or right-click the map: “Route from here”.".into()
                }
                (None, false) => "Pick a search result or right-click the map: “Route to here”.".into(),
            };
            ui.label(egui::RichText::new(text).color(weak()));
            return;
        };
        let trip = &r.trip;
        let head = |time: f64| {
            format!(
                "{} · {}",
                distance_text(trip.metres(), units),
                duration_text(time)
            )
        };
        match self.total_s() {
            None => {
                ui.label(
                    egui::RichText::new(head(trip.time_s()))
                        .size(16.0)
                        .strong()
                        .color(ink()),
                );
            }
            Some(total) => {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(head(total))
                            .size(16.0)
                            .strong()
                            .color(ink()),
                    );
                    ui.label(
                        egui::RichText::new(format!("{} driving", duration_text(trip.time_s())))
                            .color(weak()),
                    )
                    .on_hover_text("The driving alone, without breaks, stops and nights");
                });
            }
        }
        self.leg_rows(ui, units, edits);
        for n in self.notices(units) {
            ui.label(egui::RichText::new(format!("⚠ {n}")).color(approx()));
        }
    }

    /// Each leg's row, "1 to 2: 285 mi · 4 h 10 min", with a triangle: clicked, it opens
    /// the leg's routes or closes them.
    fn leg_rows(&mut self, ui: &mut egui::Ui, units: Units, edits: &mut Vec<Edit>) {
        let Some(r) = &self.route else { return };
        let legs: Vec<Option<(f64, f64)>> = r
            .trip
            .legs
            .iter()
            .map(|l| l.as_ref().map(|l| (l.metres, l.time_s)))
            .collect();
        for (li, leg) in legs.into_iter().enumerate() {
            let open = self.expanded.get(li).copied().unwrap_or(false);
            let via = match self.alts.get(li) {
                Some(LegAlts::Found(c)) if c.routes.len() > 1 => {
                    let road = &c.routes[self.chosen[li]].road;
                    match road.is_empty() {
                        true => String::new(),
                        false => format!(" · via {road}"),
                    }
                }
                _ => String::new(),
            };
            let text = match leg {
                Some((m, t)) => format!(
                    "{} to {}: {} · {}{via}",
                    li + 1,
                    li + 2,
                    distance_text(m, units),
                    duration_text(t)
                ),
                None => format!("{} to {}: no route", li + 1, li + 2),
            };
            let hover = match open {
                true => "Hide the other routes",
                false => "Show other routes for this leg",
            };
            let resp = fold_row(ui, ("leg", li), open, &text, leg.map(|_| hover));
            self.targets.push((Target::Leg(li), resp.rect));
            if resp.clicked() {
                edits.push(Edit::Expand(li, !open));
            }
            if open {
                ui.indent(("routes", li), |ui| self.leg_routes(ui, li, units, edits));
            }
        }
    }

    /// An open leg's routes, the one shown selected: time, distance, against the quickest,
    /// and the road it takes that the others do not.
    fn leg_routes(&mut self, ui: &mut egui::Ui, li: usize, units: Units, edits: &mut Vec<Edit>) {
        let c = match &self.alts[li] {
            LegAlts::NotAsked => return,
            LegAlts::Looking(_) => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(12.0).color(weak()));
                    ui.label(egui::RichText::new("Checking for other routes…").color(weak()));
                });
                return;
            }
            LegAlts::Failed(e) => {
                let text = format!("No other routes could be found ({e}).");
                ui.label(egui::RichText::new(text).color(approx()));
                return;
            }
            LegAlts::Found(c) => c,
        };
        if c.routes.len() < 2 {
            let text = "No other route within a quarter of the quickest's time.";
            ui.label(egui::RichText::new(text).size(12.0).color(weak()));
            return;
        }
        let quickest = c.routes[0].leg.time_s;
        let mut targets = Vec::new();
        for (k, x) in c.routes.iter().enumerate() {
            let against = match k {
                0 => "quickest".to_string(),
                _ => delta_text(x.leg.time_s - quickest),
            };
            let via = match x.road.is_empty() {
                true => String::new(),
                false => format!(" · via {}", x.road),
            };
            let text = format!(
                "{} · {} · {against}{via}",
                duration_text(x.leg.time_s),
                distance_text(x.leg.metres, units)
            );
            let shown = self.chosen.get(li) == Some(&k);
            let r = ui
                .selectable_label(shown, egui::RichText::new(text).color(ink()))
                .on_hover_text(format!(
                    "{} turns, {} U-turns",
                    x.turns.turns, x.turns.uturns
                ));
            targets.push((Target::Alternative(li, k), r.rect));
            if r.clicked() && !shown {
                edits.push(Edit::Choose(li, k));
            }
        }
        if let Some(why) = ranked_note(c) {
            ui.label(egui::RichText::new(why).size(12.0).color(weak()));
        }
        self.targets.extend(targets);
    }

    /// The steps, only those in view laid out and drawn: a long route has hundreds.
    fn directions(
        &mut self,
        ui: &mut egui::Ui,
        max_height: f32,
        units: Units,
        edits: &mut Vec<Edit>,
    ) {
        let Some(r) = &self.route else { return };
        if r.steps.is_empty() {
            return;
        }
        ui.separator();
        let width = ui.available_width();
        if self
            .rows
            .as_ref()
            .is_none_or(|c| c.width != width || c.units != units)
        {
            let timed = self.timed().is_some();
            let gaps = super::gaps(&r.trip);
            let rows = Rows::new(ui, &r.steps, &self.notes, &gaps, timed, width, units);
            self.rows = Some(rows);
        }
        let timed = self.timed();
        let rows = self.rows.as_ref().unwrap();
        let total = rows.heights.iter().sum::<f32>();
        let mut targets = Vec::new();
        // Asked for its height, so it fills the rest of the page rather than shrinking to
        // last frame's size.
        egui::ScrollArea::vertical()
            .max_height(max_height)
            .min_scrolled_height(total.min(max_height))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let (all, _) = ui.allocate_exact_size(Vec2::new(width, total), Sense::hover());
                let clip = ui.clip_rect();
                let mut y = all.top();
                for (row, &h) in rows.rows.iter().zip(&rows.heights) {
                    let rect = Rect::from_min_size(Pos2::new(all.left(), y), Vec2::new(width, h));
                    y += h;
                    if rect.bottom() < clip.top() || rect.top() > clip.bottom() {
                        continue;
                    }
                    match *row {
                        Row::Step(i) => {
                            let s = &r.steps[i];
                            let time = timed.and_then(|t| Some(t.show(t.steps.get(i)?, false)));
                            let picked = self.picked == Some(i);
                            let resp = step_row(ui, rect, i, s, &rows.subs[i], picked, time);
                            targets.push((Target::Step(i), resp.rect));
                            if resp.clicked() {
                                edits.push(Edit::Pick(i));
                            }
                        }
                        Row::Note(k) => {
                            let note = &self.notes[k];
                            let time = match (timed, &note.time) {
                                (Some(t), Some(z)) => Some(t.show(z, false)),
                                _ => None,
                            };
                            if let Some((event, button)) = note_row(ui, rect, k, note, time) {
                                targets.push((Target::MakeOvernight(event), button.rect));
                                if button.clicked() {
                                    edits.push(Edit::MakeOvernight(event));
                                }
                            }
                        }
                        Row::Gap(k) => gap_row(ui, rect, &rows.gaps[k]),
                    }
                }
            });
        self.targets.extend(targets);
    }
}

/// *More options*' title, which says what is avoided, so that closed it still says why a
/// route leaves out tolls.
fn more_title(avoid: u8) -> String {
    let avoiding: Vec<&str> = [(TOLL, "tolls"), (FERRY, "ferries")]
        .into_iter()
        .filter(|(f, _)| avoid & f != 0)
        .map(|(_, what)| what)
        .collect();
    match avoiding.is_empty() {
        true => "More options".into(),
        false => format!("More options: avoiding {}", avoiding.join(" and ")),
    }
}

/// Which route turn costs rank best when it is not the quickest (decisions 3 and 23):
/// "With turn costs, the route via US 33 ranks best: 1 min slower on paper, 2 fewer
/// U-turns."
fn ranked_note(c: &Choices) -> Option<String> {
    if c.best == 0 {
        return None;
    }
    let (b, q) = (&c.routes[c.best], &c.routes[0]);
    let fewer = |n: u32, m: u32, what: &str| {
        let d = n.saturating_sub(m);
        (d > 0).then(|| format!("{d} fewer {what}{}", if d == 1 { "" } else { "s" }))
    };
    let why = fewer(q.turns.uturns, b.turns.uturns, "U-turn")
        .or_else(|| fewer(q.turns.turns, b.turns.turns, "turn"))
        .unwrap_or_else(|| "gentler turns".into());
    let slower = b.leg.time_s - q.leg.time_s;
    let paper = match (slower / 60.0).round() {
        0.0 => "the same time on paper".to_string(),
        _ => format!("{} slower on paper", duration_text(slower)),
    };
    let which = match b.road.is_empty() {
        true => format!("route {}", c.best + 1),
        false => format!("the route via {}", b.road),
    };
    Some(format!(
        "With turn costs, {which} ranks best: {paper}, {why}."
    ))
}

/// A row that opens and closes what is under it, with a triangle that says which: a leg's
/// routes and *More options*. Without `hover` it is only a label, with no triangle.
fn fold_row(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash + std::fmt::Debug,
    open: bool,
    text: &str,
    hover: Option<&str>,
) -> egui::Response {
    // The slot for the hover fill, which goes under the text.
    let fill = ui.painter().add(egui::Shape::Noop);
    let row = ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(12.0, 16.0), Sense::hover());
        if hover.is_some() {
            triangle(ui.painter(), rect.center(), open, weak());
        }
        ui.add(egui::Label::new(egui::RichText::new(text).color(ink())).truncate());
    });
    let rect = row.response.rect;
    let Some(hover) = hover else {
        return row.response;
    };
    let resp = ui
        .interact(rect, ui.scope_id().with(id), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover);
    if resp.hovered() {
        ui.painter().set(
            fill,
            egui::Shape::rect_filled(rect, 3.0, crate::theme::hover_fill()),
        );
    }
    resp
}

/// A small triangle at `c`: pointing right when closed, down when open.
fn triangle(p: &egui::Painter, c: Pos2, open: bool, color: Color32) {
    let pts = match open {
        true => vec![
            c + Vec2::new(-4.0, -2.0),
            c + Vec2::new(4.0, -2.0),
            c + Vec2::new(0.0, 3.0),
        ],
        false => vec![
            c + Vec2::new(-2.0, -4.0),
            c + Vec2::new(3.0, 0.0),
            c + Vec2::new(-2.0, 4.0),
        ],
    };
    p.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
}

impl RouteUi {
    /// The directions as a printout holds them, with `label` for its header.
    pub fn directions_doc(
        &self,
        doc: &TripDoc,
        label: &str,
        units: Units,
    ) -> Option<DirectionsDoc> {
        let r = self.route.as_ref().filter(|r| !r.steps.is_empty())?;
        let timed = self.timed();
        let stops = doc
            .stops()
            .iter()
            .enumerate()
            .map(|(i, (kind, place))| {
                let fill = match kind {
                    StopAction::From => start(),
                    StopAction::To => end(),
                    _ => via(),
                };
                let name = place
                    .name
                    .clone()
                    .or_else(|| r.roads.get(i).filter(|r| !r.is_empty()).cloned())
                    .unwrap_or_else(|| {
                        let [lon, lat] = geo::unit_to_lonlat(geo::to_unit(place.p));
                        format!("{lat:.4}, {lon:.4}")
                    });
                (fill, name)
            })
            .collect();
        let step_times = (0..r.steps.len())
            .map(|i| timed.and_then(|t| Some(t.show(t.steps.get(i)?, false))))
            .collect();
        let note_times = self
            .notes
            .iter()
            .map(|n| match (timed, &n.time) {
                (Some(t), Some(z)) => Some(t.show(z, false)),
                _ => None,
            })
            .collect();
        Some(DirectionsDoc {
            label: label.to_owned(),
            stops,
            totals: match self.total_s() {
                None => format!(
                    "{} · {}",
                    distance_text(r.trip.metres(), units),
                    duration_text(r.trip.time_s())
                ),
                Some(total) => format!(
                    "{} · {} ({} driving)",
                    distance_text(r.trip.metres(), units),
                    duration_text(total),
                    duration_text(r.trip.time_s())
                ),
            },
            notices: self.notices(units),
            steps: r.steps.clone(),
            gaps: super::gaps(&r.trip),
            notes: self.notes.clone(),
            step_times,
            note_times,
            units,
        })
    }
}

/// What the directions' printout holds (phase 4 step 4.9), all of it plain data so a page can
/// be drawn on another thread: the stops, the totals, and the rows as the route page has them.
#[derive(Clone)]
pub struct DirectionsDoc {
    pub label: String,
    /// Each stop's pin colour and name.
    pub stops: Vec<(Color32, String)>,
    pub totals: String,
    /// What the route page says about the route ([`super::notices`]), under the totals.
    pub notices: Vec<String>,
    pub steps: Vec<Step>,
    /// The legs with no route, and their rows' text ([`super::gaps`]).
    pub gaps: Vec<(usize, String)>,
    pub notes: Vec<Note>,
    /// The clock of each step and each note, when a time is set.
    pub step_times: Vec<Option<super::times::Shown>>,
    pub note_times: Vec<Option<super::times::Shown>>,
    pub units: Units,
}

/// The directions' rows laid out for a printed page `width` points wide.
pub struct PrintRows {
    rows: Rows,
}

impl PrintRows {
    pub fn new(ui: &egui::Ui, doc: &DirectionsDoc, width: f32) -> Self {
        let timed = doc.step_times.iter().any(Option::is_some);
        Self {
            rows: Rows::new(
                ui, &doc.steps, &doc.notes, &doc.gaps, timed, width, doc.units,
            ),
        }
    }

    /// Each row's height.
    pub fn heights(&self) -> &[f32] {
        &self.rows.heights
    }

    /// Draws row `i` in `rect`, as the route page does but without a click or a hover.
    pub fn paint(&self, ui: &mut egui::Ui, rect: Rect, doc: &DirectionsDoc, i: usize) {
        match self.rows.rows[i] {
            Row::Step(s) => {
                let time = doc.step_times.get(s).cloned().flatten();
                step_row(ui, rect, s, &doc.steps[s], &self.rows.subs[s], false, time);
            }
            Row::Note(k) => {
                let mut note = doc.notes[k].clone();
                note.movable = false;
                let time = doc.note_times.get(k).cloned().flatten();
                note_row(ui, rect, k, &note, time);
            }
            Row::Gap(k) => gap_row(ui, rect, &self.rows.gaps[k]),
        }
    }
}

/// A row of the directions: a step, or a row the schedule adds (a night, a break, a zone
/// crossing).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
    Step(usize),
    Note(usize),
    /// A leg with no route, where its steps would be.
    Gap(usize),
}

/// The directions' rows as laid out for a width: their order and heights, and the distance
/// and time under each instruction.
pub(super) struct Rows {
    width: f32,
    units: Units,
    rows: Vec<Row>,
    heights: Vec<f32>,
    subs: Vec<Option<String>>,
    /// The text of each gap's row.
    gaps: Vec<String>,
}

impl Rows {
    fn new(
        ui: &egui::Ui,
        steps: &[Step],
        notes: &[Note],
        gaps: &[(usize, String)],
        timed: bool,
        width: f32,
        units: Units,
    ) -> Self {
        let subs: Vec<Option<String>> = steps
            .iter()
            .map(|s| {
                (s.metres > 0.0).then(|| {
                    format!(
                        "{} · {}",
                        distance_text(s.metres, units),
                        duration_text(s.time_s)
                    )
                })
            })
            .collect();
        let text_w = text_width(width, timed);
        let mut rows = Vec::with_capacity(steps.len() + notes.len() + gaps.len());
        let (mut next, mut gap) = (0, 0);
        for (i, step) in steps.iter().enumerate() {
            // A leg with no route goes before the first step of a later leg.
            while gaps.get(gap).is_some_and(|(leg, _)| *leg < step.leg) {
                rows.push(Row::Gap(gap));
                gap += 1;
            }
            rows.push(Row::Step(i));
            while notes.get(next).is_some_and(|n| n.after <= i) {
                rows.push(Row::Note(next));
                next += 1;
            }
        }
        rows.extend((next..notes.len()).map(Row::Note));
        rows.extend((gap..gaps.len()).map(Row::Gap));
        let p = ui.painter();
        let heights = rows
            .iter()
            .map(|row| {
                let h = match *row {
                    Row::Step(i) => {
                        let g = p.layout(steps[i].text(), STEP_FONT, ink(), text_w);
                        g.size().y + if subs[i].is_some() { SUB_H } else { 0.0 } + 8.0
                    }
                    Row::Note(k) => {
                        let n = &notes[k];
                        let g = p.layout(n.text.clone(), STEP_FONT, ink(), text_w);
                        let sub = n.sub.as_ref().map_or(0.0, |t| {
                            p.layout(t.clone(), SMALL, weak(), text_w).size().y + 1.0
                        });
                        let button = if n.movable { BUTTON_H + 4.0 } else { 0.0 };
                        g.size().y + sub + button + 8.0
                    }
                    Row::Gap(k) => {
                        p.layout(gaps[k].1.clone(), STEP_FONT, ink(), text_w)
                            .size()
                            .y
                            + 8.0
                    }
                };
                h.max(ICON + 8.0)
            })
            .collect();
        Self {
            width,
            units,
            rows,
            heights,
            subs,
            gaps: gaps.iter().map(|(_, text)| text.clone()).collect(),
        }
    }
}

/// The width of a row's text: less the clock column when a time is set.
fn text_width(width: f32, timed: bool) -> f32 {
    width - TEXT_X - if timed { TIME_W } else { 0.0 }
}

/// "2:35 PM", or with `day` "Sun 8:00 AM": a time beside one that gave its zone.
fn clock_short(z: &jiff::Zoned, day: bool) -> String {
    match day {
        true => z.strftime("%a %-I:%M %p").to_string(),
        false => z.strftime("%-I:%M %p").to_string(),
    }
}

/// A short text field, outlined in the warning colour when `bad`.
fn field(
    ui: &mut egui::Ui,
    text: &mut String,
    width: f32,
    bad: bool,
    hint: &str,
) -> egui::Response {
    let mut edit = egui::TextEdit::singleline(text)
        .desired_width(width)
        .hint_text(hint);
    if bad {
        edit = edit.background_color(crate::theme::bad_field());
    }
    ui.add(edit)
}

/// A stop's number in a disc of its pin's colour.
fn numbered(ui: &mut egui::Ui, fill: Color32, n: usize) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 8.5, fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        n.to_string(),
        FontId::proportional(11.0),
        Color32::WHITE,
    );
}

/// A step in `rect`: its icon, instruction, and the distance and time to the next.
fn step_row(
    ui: &mut egui::Ui,
    rect: Rect,
    i: usize,
    s: &Step,
    sub: &Option<String>,
    picked: bool,
    time: Option<super::times::Shown>,
) -> egui::Response {
    let resp = ui.interact(rect, ui.scope_id().with(("step", i)), Sense::click());
    let p = ui.painter();
    if picked {
        p.rect_filled(rect, 3.0, crate::theme::picked());
    } else if resp.hovered() {
        p.rect_filled(rect, 3.0, crate::theme::hover_fill());
    }
    let icon = Rect::from_min_size(rect.min + Vec2::new(2.0, 4.0), Vec2::splat(ICON));
    draw_icon(p, icon, s);
    let text_w = text_width(rect.width(), time.is_some());
    let galley = p.layout(s.text(), STEP_FONT, ink(), text_w);
    let x = rect.left() + TEXT_X - 4.0;
    let text_h = galley.size().y;
    p.galley(Pos2::new(x, rect.top() + 4.0), galley, ink());
    if let Some(sub) = sub {
        p.text(
            Pos2::new(x, rect.top() + 5.0 + text_h),
            Align2::LEFT_TOP,
            sub,
            FontId::proportional(11.5),
            weak(),
        );
    }
    p.hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(0.5, crate::theme::hover_wash(25)),
    );
    if let Some(t) = time {
        time_cell(ui, rect, ("time", i), &t);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A row's clock, at its top right: in the accent colour, with its tip, in another zone
/// than the departure's.
fn time_cell(
    ui: &mut egui::Ui,
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    t: &super::times::Shown,
) {
    let color = if t.against.is_some() {
        accent()
    } else {
        weak()
    };
    let at = Pos2::new(rect.right() - 4.0, rect.top() + 6.0);
    let r = ui
        .painter()
        .text(at, Align2::RIGHT_TOP, &t.text, SMALL, color);
    if let Some(h) = &t.hover {
        let tip = match &t.against {
            Some(a) => format!("{}, {a}\n{h}", t.text),
            None => h.clone(),
        };
        ui.interact(r, ui.scope_id().with(id), Sense::hover())
            .on_hover_text(tip);
    }
}

/// A leg with no route: a warning sign and `text`, on a note's fill.
fn gap_row(ui: &egui::Ui, rect: Rect, text: &str) {
    let p = ui.painter();
    p.rect_filled(
        rect.shrink2(Vec2::new(0.0, 1.0)),
        3.0,
        crate::theme::note_fill(),
    );
    let c = rect.min + Vec2::new(2.0 + ICON / 2.0, 4.0 + ICON / 2.0);
    p.text(
        c,
        Align2::CENTER_CENTER,
        "⚠",
        FontId::proportional(14.0),
        approx(),
    );
    let g = p.layout(
        text.to_owned(),
        STEP_FONT,
        ink(),
        text_width(rect.width(), false),
    );
    p.galley(
        Pos2::new(rect.left() + TEXT_X - 4.0, rect.top() + 4.0),
        g,
        ink(),
    );
}

/// A row the schedule adds to the directions: its icon, text and clock, and under a night
/// along a leg, *Make overnight stop*. Returns that button and the night's event.
fn note_row(
    ui: &mut egui::Ui,
    rect: Rect,
    k: usize,
    n: &Note,
    time: Option<super::times::Shown>,
) -> Option<(usize, egui::Response)> {
    let p = ui.painter().clone();
    p.rect_filled(
        rect.shrink2(Vec2::new(0.0, 1.0)),
        3.0,
        crate::theme::note_fill(),
    );
    let c = rect.min + Vec2::new(2.0 + ICON / 2.0, 4.0 + ICON / 2.0);
    match n.kind {
        NoteKind::Night { day, .. } => {
            p.circle_filled(c, 8.5, super::NIGHT);
            p.text(
                c,
                Align2::CENTER_CENTER,
                day.to_string(),
                FontId::proportional(10.5),
                Color32::WHITE,
            );
        }
        NoteKind::Break => {
            for dx in [-2.5, 2.5] {
                p.line_segment(
                    [c + Vec2::new(dx, -5.0), c + Vec2::new(dx, 5.0)],
                    Stroke::new(2.2, ink()),
                );
            }
        }
        NoteKind::Zone => {
            p.circle_stroke(c, 7.0, Stroke::new(1.6, ink()));
            p.line_segment([c, c + Vec2::new(0.0, -4.5)], Stroke::new(1.6, ink()));
            p.line_segment([c, c + Vec2::new(3.5, 0.0)], Stroke::new(1.6, ink()));
        }
    }
    let text_w = text_width(rect.width(), time.is_some());
    let x = rect.left() + TEXT_X - 4.0;
    let mut y = rect.top() + 4.0;
    let g = p.layout(n.text.clone(), STEP_FONT, ink(), text_w);
    y += g.size().y;
    p.galley(Pos2::new(x, rect.top() + 4.0), g, ink());
    if let Some(sub) = &n.sub {
        let g = p.layout(sub.clone(), SMALL, weak(), text_w);
        let h = g.size().y;
        p.galley(Pos2::new(x, y + 1.0), g, weak());
        y += h + 1.0;
    }
    if let Some(t) = time {
        time_cell(ui, rect, ("note-time", k), &t);
    }
    let NoteKind::Night { event, .. } = n.kind else {
        return None;
    };
    if !n.movable {
        return None;
    }
    let label = "Make overnight stop";
    let g = p.layout_no_wrap(label.into(), SMALL, ink());
    let button = Rect::from_min_size(
        Pos2::new(x, y + 3.0),
        Vec2::new(g.size().x + 14.0, BUTTON_H),
    );
    let resp = ui
        .interact(button, ui.scope_id().with(("overnight", k)), Sense::click())
        .on_hover_text("Add a stop here that stays the night");
    let fill = match resp.hovered() {
        true => crate::theme::soft_fill(true),
        false => crate::theme::soft_fill(false),
    };
    p.rect(
        button,
        3.0,
        fill,
        Stroke::new(1.0, crate::theme::hairline()),
        egui::StrokeKind::Inside,
    );
    p.galley(button.center() - g.size() / 2.0, g, ink());
    Some((event, resp.on_hover_cursor(egui::CursorIcon::PointingHand)))
}

/// A step's icon: an arrow bent by the turn, a ring for roundabouts, a boat for ferries,
/// and the stops' discs.
fn draw_icon(p: &egui::Painter, r: Rect, s: &Step) {
    let c = r.center();
    let pen = Stroke::new(2.2, ink());
    let disc = |fill: Color32, label: String| {
        p.circle_filled(c, 8.5, fill);
        p.text(
            c,
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(10.5),
            Color32::WHITE,
        );
    };
    match s.kind {
        Kind::Depart if s.leg == 0 => disc(start(), "1".into()),
        Kind::Depart => disc(via(), (s.leg + 1).to_string()),
        Kind::Stop => disc(via(), s.stop.to_string()),
        Kind::Arrive => disc(end(), s.stop.to_string()),
        Kind::Ferry | Kind::OffFerry => {
            let hull = vec![
                c + Vec2::new(-8.0, 0.0),
                c + Vec2::new(8.0, 0.0),
                c + Vec2::new(5.0, 5.0),
                c + Vec2::new(-5.0, 5.0),
            ];
            p.add(egui::Shape::convex_polygon(hull, ink(), Stroke::NONE));
            p.rect_filled(
                Rect::from_min_size(c + Vec2::new(-4.0, -6.0), Vec2::new(7.0, 5.0)),
                1.0,
                ink(),
            );
            let wave: Vec<Pos2> = (0..=16)
                .map(|k| {
                    let x = k as f32 - 8.0;
                    c + Vec2::new(x, 8.5 + (x * 0.8).sin() * 1.2)
                })
                .collect();
            p.add(egui::Shape::line(wave, Stroke::new(1.2, ink())));
        }
        Kind::Roundabout => {
            let ring = c + Vec2::new(0.0, 1.0);
            p.circle_stroke(ring, 4.5, pen);
            p.line_segment(
                [Pos2::new(c.x, r.bottom() - 1.0), ring + Vec2::new(0.0, 4.5)],
                pen,
            );
            arrow(p, ring, s.angle, 4.5, pen);
        }
        Kind::UTurn => {
            let right = s.angle > 0.0;
            let sx = if right { 1.0 } else { -1.0 };
            let x0 = c.x - sx * 3.5;
            let mut pts = vec![Pos2::new(x0, r.bottom() - 1.0), Pos2::new(x0, c.y - 1.0)];
            for k in 1..=8 {
                let a = std::f32::consts::PI * k as f32 / 8.0;
                pts.push(Pos2::new(
                    c.x - sx * 3.5 * a.cos(),
                    c.y - 1.0 - 3.5 * a.sin(),
                ));
            }
            let tip = Pos2::new(c.x + sx * 3.5, c.y + 5.0);
            pts.push(tip);
            p.add(egui::Shape::line(pts, pen));
            head(p, tip, Vec2::new(0.0, 1.0), pen);
        }
        _ => {
            let angle = match (s.kind, s.modifier) {
                (Kind::Continue, Modifier::Straight) => 0.0,
                _ => s.angle,
            };
            p.line_segment(
                [Pos2::new(c.x, r.bottom() - 1.0), c + Vec2::new(0.0, 2.0)],
                pen,
            );
            arrow(p, c + Vec2::new(0.0, 2.0), angle, 0.0, pen);
        }
    }
}

/// An arrow from `from` (or `skip` along it) at `angle` degrees from straight ahead.
fn arrow(p: &egui::Painter, from: Pos2, angle: f64, skip: f32, pen: Stroke) {
    let a = (angle.clamp(-150.0, 150.0) as f32).to_radians();
    let dir = Vec2::new(a.sin(), -a.cos());
    let start = from + dir * skip;
    let tip = from + dir * (skip + 8.0);
    p.line_segment([start, tip], pen);
    head(p, tip, dir, pen);
}

fn head(p: &egui::Painter, tip: Pos2, dir: Vec2, pen: Stroke) {
    let n = Vec2::new(-dir.y, dir.x);
    let back = tip - dir * 4.5;
    p.add(egui::Shape::convex_polygon(
        vec![tip + dir * 1.0, back + n * 4.0, back - n * 4.0],
        pen.color,
        Stroke::NONE,
    ));
}

#[cfg(test)]
#[path = "panel_tests.rs"]
mod tests;

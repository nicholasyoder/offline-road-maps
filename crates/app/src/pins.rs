//! Pushpins (phase 4 step 4.7): marked places with a name, a note and a symbol (a shape in a
//! colour), in sets, one TOML file per set in `pins/` next to the executable.
//!
//! A pushpin is added from the map's right-click menu, or from "what's here" and a picked
//! search result. The map renderer draws them as instanced symbols over the labels, from a
//! buffer made again only when the pins change, so a frame costs one draw call however many
//! there are (criterion 5: 10,000 pins within 0.1 ms of frame p95). Their names are drawn
//! from [`NAMES_ZOOM`] on, for the pins in view, under the route's markers. A click on one
//! opens it at the top of the Search page, with its note and the route buttons. Search finds
//! them by name or note, in memory, above the pack's results.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use omp_core::geo::{self, P, Unit};
use serde::{Deserialize, Serialize};

use crate::camera::{self, Camera};
use crate::config;
use crate::dialog;
use crate::files::{self, Saved};
use crate::keys::{self, Command};
use crate::pool::{Alloc, Kind, Pool};
use crate::routing::{self, MenuState, Place, StopAction};
use crate::style::{PIN_PAINTS, Rgba};
use crate::theme::{Glyph, approx, glyph_button, ink, weak};

/// The folder next to the executable.
pub const DIR: &str = "pins";
/// The set file format's version.
pub const VERSION: u32 = 1;
/// The set a first pushpin goes to.
const FIRST_SET: &str = "Pushpins";
/// A symbol's half size, in points; its white edge is inside it.
pub const HALF: f32 = 6.5;
pub const EDGE: f32 = 1.5;
/// Names are drawn from this zoom on, for at most this many pins in view.
pub const NAMES_ZOOM: f64 = 12.0;
const MAX_NAMES: usize = 200;
/// How near a click must be to a pin's centre, in points.
const CLICK_PT: f64 = HALF as f64 + 3.0;
/// Pins listed above the search's results.
const MAX_FOUND: usize = 6;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    #[default]
    Circle,
    Square,
    Diamond,
    Triangle,
}

impl Shape {
    pub const ALL: [Self; 4] = [Self::Circle, Self::Square, Self::Diamond, Self::Triangle];
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Colour {
    #[default]
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl Colour {
    pub const ALL: [Self; 6] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
    ];

    pub fn rgba(self) -> Rgba {
        match self {
            Self::Red => [214, 48, 49, 255],
            Self::Orange => [235, 128, 20, 255],
            Self::Yellow => [232, 190, 20, 255],
            Self::Green => [38, 150, 72, 255],
            Self::Blue => [36, 104, 224, 255],
            Self::Purple => [136, 70, 190, 255],
        }
    }

    fn color32(self) -> Color32 {
        let [r, g, b, _] = self.rgba();
        Color32::from_rgb(r, g, b)
    }
}

/// A pushpin, as the app holds it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Pin {
    pub name: String,
    pub note: String,
    pub p: P,
    pub shape: Shape,
    pub colour: Colour,
}

/// A pushpin as its set's file holds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinFile {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub shape: Shape,
    #[serde(default)]
    pub colour: Colour,
}

/// A set's file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetFile {
    pub version: u32,
    /// Drawn on the map and found by search.
    #[serde(default = "yes")]
    pub shown: bool,
    #[serde(default, rename = "pin")]
    pub pins: Vec<PinFile>,
}

fn yes() -> bool {
    true
}

impl From<&Pin> for PinFile {
    fn from(p: &Pin) -> Self {
        let (lat, lon) = geo::unproject(p.p);
        Self {
            name: p.name.clone(),
            note: p.note.clone(),
            lat,
            lon,
            shape: p.shape,
            colour: p.colour,
        }
    }
}

impl From<&PinFile> for Pin {
    fn from(f: &PinFile) -> Self {
        Self {
            name: f.name.clone(),
            note: f.note.clone(),
            p: geo::project(f.lat, f.lon),
            shape: f.shape,
            colour: f.colour,
        }
    }
}

/// A set of pushpins and its file.
#[derive(Clone, Debug)]
pub struct Set {
    pub name: String,
    pub path: PathBuf,
    pub shown: bool,
    pub pins: Vec<Pin>,
    /// Why it could not be saved last.
    pub error: Option<String>,
    /// Its pins are listed on the Trips page.
    pub expanded: bool,
    /// What its file held when last read or written here, to tell what another copy of the
    /// app changed since. `None` for a file not read, which a save replaces.
    base: Option<Kept>,
}

/// What a set's file says of its pins.
#[derive(Clone, Debug, PartialEq)]
struct Kept {
    shown: bool,
    pins: Vec<Pin>,
}

/// The pins that are in `a` more often than in `b`, and how often more.
fn extra<'a>(a: &'a [Pin], b: &'a [Pin]) -> HashMap<&'a Pin, usize> {
    let mut n: HashMap<&Pin, isize> = HashMap::new();
    for p in a {
        *n.entry(p).or_default() += 1;
    }
    for p in b {
        *n.entry(p).or_default() -= 1;
    }
    let more = n.into_iter().filter(|x| x.1 > 0);
    more.map(|(p, k)| (p, k as usize)).collect()
}

/// Takes `p` from the pins counted in `n`, if it is there.
fn take(n: &mut HashMap<&Pin, usize>, p: &Pin) -> bool {
    match n.get_mut(p) {
        Some(k) if *k > 0 => {
            *k -= 1;
            true
        }
        _ => false,
    }
}

impl Set {
    fn file(&self) -> SetFile {
        SetFile {
            version: VERSION,
            shown: self.shown,
            pins: self.pins.iter().map(PinFile::from).collect(),
        }
    }

    fn read(s: &Saved) -> Result<Self, String> {
        let kept = Self::read_file(&s.path)?;
        Ok(Self {
            name: s.name.clone(),
            path: s.path.clone(),
            shown: kept.shown,
            pins: kept.pins.clone(),
            error: None,
            expanded: false,
            base: Some(kept),
        })
    }

    fn read_file(path: &Path) -> Result<Kept, String> {
        let f: SetFile = files::read(path)?;
        if f.version > VERSION {
            return Err(format!(
                "{}: saved by a newer version of the app (format {})",
                path.display(),
                f.version
            ));
        }
        Ok(Kept {
            shown: f.shown,
            pins: f.pins.iter().map(Pin::from).collect(),
        })
    }

    fn kept(&self) -> Kept {
        Kept {
            shown: self.shown,
            pins: self.pins.clone(),
        }
    }

    /// Takes over what another copy of the app wrote to the file since it was read or
    /// written here: the pins added there, and without those deleted there. A pin edited in
    /// both is kept both ways, and one edited on one side and deleted on the other is kept.
    /// Returns where each pin is now, when anything changed.
    fn merge(&mut self) -> Result<Option<Vec<Option<usize>>>, String> {
        let Some(base) = &self.base else {
            return Ok(None);
        };
        // Deleted, or renamed there: this copy's set is written again.
        if !self.path.exists() {
            return Ok(None);
        }
        let theirs = Self::read_file(&self.path)?;
        if theirs == *base {
            return Ok(None);
        }
        let mut gone = extra(&base.pins, &theirs.pins);
        let mut new = extra(&theirs.pins, &base.pins);
        // The same change made in both is one.
        let mut ours = extra(&self.pins, &base.pins);
        let mut pins = Vec::with_capacity(self.pins.len() + new.len());
        let mut places = Vec::with_capacity(self.pins.len());
        for p in &self.pins {
            let mine = take(&mut ours, p);
            if mine {
                take(&mut new, p);
            }
            let keep = mine || !take(&mut gone, p);
            places.push(keep.then_some(pins.len()));
            if keep {
                pins.push(p.clone());
            }
        }
        pins.extend(theirs.pins.iter().filter(|p| take(&mut new, p)).cloned());
        if self.shown == base.shown {
            self.shown = theirs.shown;
        }
        self.pins = pins;
        self.base = Some(theirs);
        Ok(Some(places))
    }
}

/// One pin as the map shader draws it: its centre relative to the buffer's origin, in world
/// units, and its paint ([`PIN_PAINTS`] on) and shape.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct PinInstance {
    pub pos: [f32; 2],
    pub look: [u16; 2],
}

/// The shown pins on the GPU.
pub struct GpuPins {
    pub instances: Alloc,
    pub n: u32,
    /// The world point the positions are relative to, so `f32` keeps them to a fraction of a
    /// pixel at any zoom.
    origin: Unit,
}

/// The names of `pins` in view, from [`NAMES_ZOOM`] on, beside their symbols, for at most
/// [`MAX_NAMES`] of them.
pub fn draw_names<'a>(
    painter: &egui::Painter,
    origin: Pos2,
    cam: &Camera,
    pins: impl Iterator<Item = &'a Pin>,
) {
    if cam.zoom < NAMES_ZOOM {
        return;
    }
    let [x0, y0, x1, y1] = cam.visible();
    let m = 100.0 / cam.scale();
    let mut drawn = 0;
    for pin in pins {
        let q = geo::to_unit(pin.p);
        if q[0] < x0 - m || q[0] > x1 + m || q[1] < y0 || q[1] > y1 + m {
            continue;
        }
        if pin.name.is_empty() {
            continue;
        }
        let s = cam.world_to_screen(q);
        let at = Pos2::new(origin.x + s[0] as f32 + HALF + 3.0, origin.y + s[1] as f32);
        let galley = painter.layout_no_wrap(pin.name.clone(), FontId::proportional(12.0), ink());
        let rect = Rect::from_min_size(
            at - Vec2::new(2.0, galley.size().y / 2.0),
            galley.size() + Vec2::new(4.0, 0.0),
        );
        painter.rect_filled(rect, 3.0, crate::theme::map_box());
        painter.galley(rect.min + Vec2::new(2.0, 0.0), galley, ink());
        drawn += 1;
        if drawn == MAX_NAMES {
            break;
        }
    }
}

impl GpuPins {
    /// The buffer for `pins`, if there are any.
    pub fn upload(pool: &Arc<Pool>, pins: &[&Pin]) -> Option<GpuPins> {
        let points: Vec<(Unit, &Pin)> = pins.iter().map(|p| (geo::to_unit(p.p), *p)).collect();
        if points.is_empty() {
            return None;
        }
        let mut b = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for (q, _) in &points {
            b = [
                b[0].min(q[0]),
                b[1].min(q[1]),
                b[2].max(q[0]),
                b[3].max(q[1]),
            ];
        }
        let origin = [(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0];
        let instances: Vec<PinInstance> = points
            .iter()
            .map(|(q, p)| PinInstance {
                pos: [(q[0] - origin[0]) as f32, (q[1] - origin[1]) as f32],
                look: [(PIN_PAINTS + p.colour as usize) as u16, p.shape as u16],
            })
            .collect();
        Some(GpuPins {
            instances: pool.upload(Kind::Vertex, bytemuck::cast_slice(&instances)),
            n: instances.len() as u32,
            origin,
        })
    }

    /// The pins as `cam` draws them at `ppp` pixels per point.
    pub fn draw(self: Arc<Self>, cam: &Camera, ppp: f32) -> PinDraw {
        let ppp64 = f64::from(ppp);
        let o = cam.world_to_screen(self.origin);
        PinDraw {
            origin: [(o[0] * ppp64) as f32, (o[1] * ppp64) as f32],
            scale: (cam.scale() * ppp64) as f32,
            half: HALF * ppp,
            gpu: self,
        }
    }
}

/// The pins as a frame draws them: the buffer, its origin in viewport pixels, pixels per
/// world unit, and the symbols' half size in pixels.
pub struct PinDraw {
    pub gpu: Arc<GpuPins>,
    pub origin: [f32; 2],
    pub scale: f32,
    pub half: f32,
}

/// A pin: its set and its place in it.
pub type PinRef = (usize, usize);

/// The pushpin sets, the pin open on the Search page, and what the map draws.
pub struct PinsUi {
    pub dir: PathBuf,
    pub sets: Vec<Set>,
    /// The set new pins go to.
    pub current: usize,
    /// The pin open on the Search page.
    pub open: Option<PinRef>,
    /// A pin was opened since the side panel last looked: it shows the Search page.
    pub opened: bool,
    /// The open pin's name field takes the focus on the next frame (a new pin).
    focus_name: bool,
    /// A set whose pin's name or note is being typed: saved once the field is left.
    pending: Option<usize>,
    gpu: Option<Arc<GpuPins>>,
    /// The pins changed since the buffer was made.
    stale: bool,
    /// Counts the changes to the pins, so search's last answer is kept until they change.
    version: u64,
    /// The search box's text, the version and the pins found then.
    found: Option<(String, u64, Vec<PinRef>)>,
    /// Sets that could not be read at the start, shown on the Trips page.
    pub errors: Vec<String>,
    /// What went wrong last, shown there until something works.
    pub fault: Option<String>,
    /// Sets opened from elsewhere before whose files are not there now (a stick not plugged
    /// in): remembered, until the user forgets them.
    pub missing: Vec<PathBuf>,
    /// The list of sets kept elsewhere may have changed since [`Self::take_elsewhere`].
    moved: bool,
    /// The set being renamed, and the name typed.
    pub renaming: Option<(usize, String)>,
    /// The set whose Delete was clicked, asked about in a window.
    pub deleting: Option<usize>,
    /// The open pin whose Delete was clicked, asked about in a window.
    pub(crate) delete_asked: Option<PinRef>,
    /// Where the open pin's buttons were drawn, for the tests.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) buttons: Vec<(&'static str, Rect)>,
}

impl PinsUi {
    /// No sets, in `dir` (the bench's, and the tests').
    pub fn empty(dir: PathBuf) -> Self {
        Self {
            dir,
            sets: Vec::new(),
            current: 0,
            open: None,
            opened: false,
            focus_name: false,
            pending: None,
            gpu: None,
            stale: true,
            version: 0,
            found: None,
            errors: Vec::new(),
            fault: None,
            missing: Vec::new(),
            moved: false,
            renaming: None,
            deleting: None,
            delete_asked: None,
            buttons: Vec::new(),
        }
    }

    /// The sets in `pins/` next to the executable, then those of `elsewhere`, opened from or
    /// saved in other folders before ([`Self::take_elsewhere`]).
    pub fn load(exe_dir: &Path, elsewhere: &[PathBuf]) -> Self {
        let mut ui = Self::empty(exe_dir.join(DIR));
        match files::list(&ui.dir) {
            Ok(list) => {
                for s in &list {
                    match Set::read(s) {
                        Ok(set) => ui.sets.push(set),
                        Err(e) => ui.errors.push(e),
                    }
                }
            }
            Err(e) => ui.errors.push(format!(
                "The pushpin sets in {} cannot be listed: {}.",
                ui.dir.display(),
                files::io_text(&e)
            )),
        }
        for stored in elsewhere {
            let path = config::resolve_path(stored, exe_dir);
            if !path.exists() {
                ui.missing.push(path);
            } else if ui.set_at(&path, None).is_none() {
                let name = files::stem(&path);
                match Set::read(&Saved { name, path }) {
                    Ok(set) => ui.sets.push(set),
                    // Still remembered: it may read again.
                    Err(e) => ui.errors.push(e),
                }
            }
        }
        ui
    }

    /// The files of the sets kept outside `pins/`, as the config remembers them, when they
    /// may have changed. `before` is the list as it was: those that could not be read stay.
    pub fn take_elsewhere(&mut self, exe_dir: &Path, before: &[PathBuf]) -> Option<Vec<PathBuf>> {
        if !std::mem::take(&mut self.moved) {
            return None;
        }
        let open = self.sets.iter().map(|s| &s.path);
        let mut out: Vec<PathBuf> = open
            .filter(|p| p.parent() != Some(&self.dir))
            .chain(&self.missing)
            .map(|p| config::store_path(p, exe_dir))
            .collect();
        for p in before {
            let path = config::resolve_path(p, exe_dir);
            if !out.contains(p) && path.exists() && Set::read_file(&path).is_err() {
                out.push(p.clone());
            }
        }
        Some(out)
    }

    /// Whether set `i`'s file is outside `pins/`.
    pub fn is_elsewhere(&self, i: usize) -> bool {
        self.sets
            .get(i)
            .is_some_and(|s| s.path.parent() != Some(&self.dir))
    }

    /// The set whose file is `path`, but for set `not`.
    fn set_at(&self, path: &Path, not: Option<usize>) -> Option<usize> {
        let real = path.canonicalize().ok();
        (0..self.sets.len()).filter(|i| Some(*i) != not).find(|&i| {
            let p = &self.sets[i].path;
            p == path || real.is_some() && p.canonicalize().ok() == real
        })
    }

    /// Takes set `i`, kept elsewhere, off the list; its file stays.
    pub fn close_set(&mut self, i: usize) {
        self.flush();
        if i < self.sets.len() {
            self.drop_set(i);
            self.fault = None;
        }
    }

    /// No longer remembers `path`, one of [`Self::missing`].
    pub fn forget(&mut self, path: &Path) {
        self.missing.retain(|p| p != path);
        self.moved = true;
    }

    /// The pins or sets changed: their buffer and search's answer are made again.
    fn changed(&mut self) {
        self.stale = true;
        self.version += 1;
    }

    /// Puts `sets` in place of the sets shown (the bench's).
    pub fn replace(&mut self, sets: Vec<Set>) {
        self.sets = sets;
        self.open = None;
        self.changed();
    }

    pub fn count(&self) -> usize {
        self.sets.iter().map(|s| s.pins.len()).sum()
    }

    pub fn pin(&self, (s, i): PinRef) -> Option<&Pin> {
        self.sets.get(s)?.pins.get(i)
    }

    fn pin_mut(&mut self, (s, i): PinRef) -> Option<&mut Pin> {
        self.sets.get_mut(s)?.pins.get_mut(i)
    }

    /// The pins changed: draw them again, and keep them.
    fn touched(&mut self, set: usize) {
        self.changed();
        self.save(set);
    }

    /// Saves the set whose pin was being typed into, if any.
    pub fn flush(&mut self) {
        if let Some(i) = self.pending.take() {
            self.save(i);
        }
    }

    /// Writes set `i`'s file, with what another copy of the app changed in it since; a fault
    /// is kept with the set and shown. The pins may move: [`Self::open`] follows its own.
    pub fn save(&mut self, i: usize) {
        if let Err(e) = self.merge(i) {
            // Not written over: it may hold what another copy, or a newer version, saved.
            self.sets[i].error = Some(format!("Not saved, as its file cannot be read: {e}"));
            return;
        }
        let Some(s) = self.sets.get_mut(i) else {
            return;
        };
        match files::write(&s.path, &s.file()) {
            Ok(()) => {
                s.base = Some(s.kept());
                s.error = None;
            }
            Err(e) => {
                let dir = s.path.parent().unwrap_or(Path::new("."));
                s.error = Some(files::save_error(dir, &e));
            }
        }
    }

    /// Takes over what another copy of the app changed in set `i`'s file. Returns whether it
    /// had.
    fn merge(&mut self, i: usize) -> Result<bool, String> {
        let Some(s) = self.sets.get_mut(i) else {
            return Ok(false);
        };
        let Some(places) = s.merge()? else {
            return Ok(false);
        };
        let shown = s.shown;
        let follow = |r: &mut Option<PinRef>| {
            if let Some((set, k)) = *r
                && set == i
            {
                *r = places.get(k).copied().flatten().map(|k| (set, k));
            }
        };
        follow(&mut self.open);
        follow(&mut self.delete_asked);
        if !shown && self.open.is_some_and(|o| o.0 == i) {
            self.open = None;
        }
        self.changed();
        Ok(true)
    }

    /// Saves set `i` to `path` from now on (the file browser's choice), unless that is
    /// another set's file.
    pub fn save_as(&mut self, i: usize, path: PathBuf) {
        if let Some(k) = self.set_at(&path, Some(i)) {
            self.fault = Some(format!(
                "“{}” is the file of a set already open; choose another name.",
                self.sets[k].name
            ));
            return;
        }
        let own = self.set_at(&path, None) == Some(i);
        let Some(s) = self.sets.get_mut(i) else {
            return;
        };
        s.name = files::stem(&path);
        s.path = path;
        if !own {
            // Whatever is there, the user chose to replace it.
            s.base = None;
        }
        self.moved = true;
        self.fault = None;
        self.save(i);
    }

    /// Adds the set in `path` (from the file browser).
    pub fn open_file(&mut self, path: PathBuf) {
        self.fault = None;
        if self.set_at(&path, None).is_some() {
            return;
        }
        let saved = Saved {
            name: files::stem(&path),
            path,
        };
        match Set::read(&saved) {
            Ok(s) => {
                self.missing.retain(|p| *p != s.path);
                self.sets.push(s);
                self.moved = true;
                self.changed();
            }
            Err(e) => self.fault = Some(e),
        }
    }

    /// A new, empty set, named after `name` or "name 2", … if that is taken.
    pub fn new_set(&mut self, name: &str) -> usize {
        let taken = |n: &str| {
            self.sets.iter().any(|s| s.name.eq_ignore_ascii_case(n))
                || files::path_for(&self.dir, n).exists()
        };
        let name = (1..)
            .map(|k| match k {
                1 => name.to_string(),
                k => format!("{name} {k}"),
            })
            .find(|n| !taken(n))
            .unwrap_or_default();
        self.sets.push(Set {
            path: files::path_for(&self.dir, &name),
            name,
            shown: true,
            pins: Vec::new(),
            error: None,
            expanded: false,
            base: None,
        });
        let i = self.sets.len() - 1;
        self.save(i);
        if self.sets[i].error.is_none() {
            self.fault = None;
        }
        i
    }

    /// Adds a pin named `name` at `p` to the current set (made if there is none), and opens
    /// it on the Search page with its name ready to type over.
    pub fn add(&mut self, name: &str, p: P) -> PinRef {
        if self.current >= self.sets.len() {
            self.current = self
                .sets
                .iter()
                .position(|s| s.shown)
                .unwrap_or_else(|| self.new_set(FIRST_SET));
        }
        let set = &mut self.sets[self.current];
        set.shown = true;
        // A new pin looks like the last one added to its set.
        let (shape, colour) = set
            .pins
            .last()
            .map_or((Shape::Circle, Colour::Red), |l| (l.shape, l.colour));
        set.pins.push(Pin {
            name: name.into(),
            note: String::new(),
            p,
            shape,
            colour,
        });
        let r = (self.current, set.pins.len() - 1);
        self.open = Some(r);
        self.opened = true;
        self.focus_name = true;
        self.touched(self.current);
        // Its place, had another copy of the app changed the set.
        self.open.unwrap_or(r)
    }

    /// The name a new pin at an unnamed point gets.
    pub fn next_name(&self) -> String {
        format!("Pushpin {}", self.count() + 1)
    }

    pub fn remove(&mut self, (s, i): PinRef) {
        let Some(set) = self.sets.get_mut(s) else {
            return;
        };
        if i < set.pins.len() {
            set.pins.remove(i);
            self.open = None;
            self.touched(s);
        }
    }

    /// Moves a pin to set `to`; returns where it is now.
    fn move_to(&mut self, (s, i): PinRef, to: usize) -> PinRef {
        if s == to || to >= self.sets.len() || i >= self.sets[s].pins.len() {
            return (s, i);
        }
        let pin = self.sets[s].pins.remove(i);
        self.sets[to].pins.push(pin);
        self.sets[to].shown = true;
        let r = (to, self.sets[to].pins.len() - 1);
        self.open = Some(r);
        self.current = to;
        // Into the new set's file first: a crash between leaves the pin in both, not in none.
        self.touched(to);
        self.touched(s);
        self.open.unwrap_or(r)
    }

    pub fn set_shown(&mut self, i: usize, shown: bool) {
        if self.sets.get(i).is_some_and(|s| s.shown != shown) {
            self.sets[i].shown = shown;
            if !shown && self.open.is_some_and(|o| o.0 == i) {
                self.open = None;
            }
            self.touched(i);
        }
    }

    pub fn rename_set(&mut self, i: usize, name: &str) -> Result<(), String> {
        let s = self.sets.get_mut(i).ok_or("no such set")?;
        s.path = files::rename(&s.path, name).map_err(|e| e.to_string())?;
        s.name = files::stem(&s.path);
        self.moved = true;
        self.fault = None;
        Ok(())
    }

    pub fn delete_set(&mut self, i: usize) -> Result<(), String> {
        // A name or note still being typed is known by its set's place, which will move.
        self.flush();
        // Pins the user has not seen are not deleted with it. A file that cannot be read is.
        if self.merge(i) == Ok(true) {
            return Err(format!(
                "The set {} was changed in another copy of the app, and now shows it. \
                 Delete it again if you still want to.",
                self.sets[i].name
            ));
        }
        let Some(s) = self.sets.get(i) else {
            return Ok(());
        };
        match std::fs::remove_file(&s.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "Could not delete the set {}: {}.",
                    s.name,
                    files::io_text(&e)
                ));
            }
        }
        self.drop_set(i);
        self.fault = None;
        Ok(())
    }

    /// Takes set `i` off the list.
    fn drop_set(&mut self, i: usize) {
        self.sets.remove(i);
        self.open = None;
        // Sets are known by their places, which have moved.
        self.renaming = None;
        self.deleting = None;
        if self.current > i {
            self.current -= 1;
        }
        self.current = self.current.min(self.sets.len().saturating_sub(1));
        self.moved = true;
        self.changed();
    }

    /// The shown pins, with where each is.
    fn shown(&self) -> impl Iterator<Item = (PinRef, &Pin)> {
        self.sets
            .iter()
            .enumerate()
            .filter(|(_, s)| s.shown)
            .flat_map(|(si, s)| s.pins.iter().enumerate().map(move |(i, p)| ((si, i), p)))
    }

    /// The shown pin at `at` (points in the map), the nearest within reach.
    pub fn hit(&self, cam: &Camera, at: camera::Vec2) -> Option<PinRef> {
        let w = cam.screen_to_world(at);
        let reach = CLICK_PT / cam.scale();
        let mut best: Option<(f64, PinRef)> = None;
        for (r, pin) in self.shown() {
            let q = geo::to_unit(pin.p);
            let d = (q[0] - w[0]).hypot(q[1] - w[1]);
            if d <= reach && best.is_none_or(|b| d < b.0) {
                best = Some((d, r));
            }
        }
        best.map(|b| b.1)
    }

    /// Opens pin `r` on the Search page.
    pub fn show(&mut self, r: PinRef) {
        // Before the save, which can move it.
        self.open = Some(r);
        self.flush();
        self.opened = true;
    }

    /// The view that shows pin `r`, zoomed in to at least [`camera::POINT_ZOOM`].
    pub fn view_of(&self, r: PinRef, cam: &Camera) -> Option<(camera::Vec2, f64)> {
        let p = self.pin(r)?;
        Some(cam.point_view(geo::to_unit(p.p)))
    }

    /// The shown pins whose name or note holds `text`, case aside: names first.
    pub fn find(&self, text: &str) -> Vec<PinRef> {
        let t = text.trim().to_lowercase();
        if t.is_empty() {
            return Vec::new();
        }
        let mut by_name = Vec::new();
        let mut by_note = Vec::new();
        for (r, p) in self.shown() {
            if p.name.to_lowercase().contains(&t) {
                by_name.push(r);
            } else if p.note.to_lowercase().contains(&t) {
                by_note.push(r);
            }
        }
        by_name.extend(by_note);
        by_name.truncate(MAX_FOUND);
        by_name
    }

    /// The shown pins' buffer for the map renderer, made again if they changed; `None`
    /// without any.
    pub fn gpu(&mut self, pool: &Arc<Pool>) -> Option<Arc<GpuPins>> {
        if self.stale {
            self.stale = false;
            let pins: Vec<&Pin> = self.shown().map(|(_, p)| p).collect();
            self.gpu = GpuPins::upload(pool, &pins).map(Arc::new);
        }
        self.gpu.clone()
    }

    /// What a printed page shows of the pins, hashed: each shown pin's point, symbol and
    /// name.
    pub fn hash_shown(&self, h: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        for (_, p) in self.shown() {
            (p.p, p.shape as u8, p.colour as u8, &p.name).hash(h);
        }
    }

    /// The shown pins, for a printed page.
    pub fn shown_pins(&self) -> Vec<Pin> {
        self.shown().map(|(_, p)| p.clone()).collect()
    }

    /// The names of the pins in view, from [`NAMES_ZOOM`] on, beside their symbols.
    pub fn draw_names(&self, painter: &egui::Painter, origin: Pos2, cam: &Camera) {
        draw_names(painter, origin, cam, self.shown().map(|(_, p)| p));
    }

    /// The open pin, at the top of the Search page: its symbol and name, its note, its set
    /// and symbol, the route buttons and Delete. Returns a route button clicked, with its
    /// stop.
    pub fn panel_ui(
        &mut self,
        ui: &mut egui::Ui,
        route: &MenuState,
    ) -> Option<(StopAction, Place)> {
        let Some(r) = self.open else {
            self.delete_asked = None;
            return None;
        };
        let mut buttons = Vec::new();
        let mut close = false;
        let mut ask = false;
        let mut changed = false;
        let (mut typed, mut left) = (false, false);
        let mut move_to = None;
        let names: Vec<String> = self.sets.iter().map(|s| s.name.clone()).collect();
        let focus = std::mem::take(&mut self.focus_name);
        let error = self.sets.get(r.0).and_then(|s| s.error.clone());
        let pin = self.pin_mut(r)?;
        let mut chosen = None;
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                draw_symbol(ui.painter(), rect.center(), HALF, pin.shape, pin.colour);
                let w = (ui.available_width() - 26.0).max(60.0);
                let name = ui.add(
                    egui::TextEdit::singleline(&mut pin.name)
                        .desired_width(w)
                        .font(egui::TextStyle::Body)
                        .hint_text("Name"),
                );
                if focus {
                    name.request_focus();
                    // Typed over: all of it selected.
                    let id = name.id;
                    if let Some(mut st) = egui::TextEdit::load_state(ui.ctx(), id) {
                        let all = egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(pin.name.chars().count()),
                        );
                        st.cursor.set_char_range(Some(all));
                        st.store(ui.ctx(), id);
                    }
                }
                typed |= name.changed();
                left |= name.lost_focus();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = glyph_button(ui, Glyph::Close, 18.0)
                        .on_hover_text(keys::with_hint("Close", Command::Close))
                        .clicked();
                });
            });
            let note = ui.add(
                egui::TextEdit::multiline(&mut pin.note)
                    .desired_rows(2)
                    .desired_width(f32::INFINITY)
                    .hint_text("Note"),
            );
            typed |= note.changed();
            left |= note.lost_focus();
            ui.horizontal_wrapped(|ui| {
                for shape in Shape::ALL {
                    if symbol_button(ui, shape, pin.colour, pin.shape == shape).clicked() {
                        pin.shape = shape;
                        changed = true;
                    }
                }
                ui.add_space(6.0);
                for colour in Colour::ALL {
                    if symbol_button(ui, pin.shape, colour, pin.colour == colour).clicked() {
                        pin.colour = colour;
                        changed = true;
                    }
                }
            });
            if names.len() > 1 {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Set").size(11.5).color(weak()));
                    egui::ComboBox::from_id_salt("pin-set")
                        .selected_text(names[r.0].as_str())
                        .show_ui(ui, |ui| {
                            for (i, n) in names.iter().enumerate() {
                                if ui.selectable_label(i == r.0, n).clicked() && i != r.0 {
                                    move_to = Some(i);
                                }
                            }
                        });
                });
            } else if let Some(n) = names.first() {
                ui.label(
                    egui::RichText::new(format!("In “{n}”"))
                        .size(11.5)
                        .color(weak()),
                );
            }
            let [lon, lat] = geo::unit_to_lonlat(geo::to_unit(pin.p));
            ui.label(
                egui::RichText::new(crate::here::lonlat_text(lon, lat))
                    .size(11.5)
                    .color(ink()),
            );
            if let Some(e) = &error {
                ui.add(egui::Label::new(egui::RichText::new(e).color(approx())).wrap());
            }
            ui.add_space(2.0);
            let (a, _) = routing::stop_buttons(ui, route);
            chosen = a.map(|a| {
                let mut place = Place::at(geo::to_unit(pin.p));
                place.name = Some(pin.name.clone()).filter(|n| !n.is_empty());
                (a, place)
            });
            let d = ui.small_button("Delete pushpin");
            ask = d.clicked();
            buttons.push(("delete", d.rect));
        });
        self.buttons = buttons;
        if ask {
            self.delete_asked = Some(r);
        }
        if typed {
            self.pending = Some(r.0);
            self.version += 1;
        }
        if changed {
            self.touched(r.0);
        }
        if left || close || move_to.is_some() {
            self.flush();
        }
        if let Some(to) = move_to {
            self.open = Some(self.move_to(r, to));
        }
        if close {
            self.open = None;
        }
        chosen
    }

    /// The window that asks before the open pin is deleted, drawn with the app's other
    /// windows rather than inside the panel. Enter says yes and Esc no.
    pub fn delete_window(&mut self, ctx: &egui::Context) {
        let Some(r) = self.delete_asked else { return };
        if self.open != Some(r) {
            self.delete_asked = None;
            return;
        }
        let name = self.pin(r).map(|p| p.name.clone()).unwrap_or_default();
        let what = match name.is_empty() {
            true => "This pushpin will be deleted.".to_string(),
            false => format!("The pushpin “{name}” will be deleted."),
        };
        let mut b = [Rect::NOTHING; 2];
        let answer = dialog::confirm(ctx, "Delete pushpin?", &what, "Delete", &mut b);
        self.buttons.push(("confirm-cancel", b[0]));
        self.buttons.push(("confirm-delete", b[1]));
        if let Some(yes) = answer {
            self.delete_asked = None;
            if yes {
                self.flush();
                // Where it is after the save.
                if let Some(r) = self.open {
                    self.remove(r);
                }
            }
        }
    }

    /// Escape closes the open pin; true if it did.
    pub fn escape(&mut self, ctx: &egui::Context) -> bool {
        if self.open.is_none() || ctx.egui_wants_keyboard_input() {
            return false;
        }
        let esc = keys::take(ctx, Command::Close);
        if esc {
            self.flush();
            self.open = None;
        }
        esc
    }

    /// The shown pins matching the search box's `text`, above the pack's results, looked
    /// for again only when the text or the pins change. Returns the one clicked.
    pub fn found_ui(&mut self, ui: &mut egui::Ui, text: &str) -> Option<PinRef> {
        let fresh = self
            .found
            .as_ref()
            .is_some_and(|(t, v, _)| t == text && *v == self.version);
        if !fresh {
            self.found = Some((text.to_string(), self.version, self.find(text)));
        }
        let found = self.found.as_ref().map(|f| f.2.clone()).unwrap_or_default();
        if found.is_empty() {
            return None;
        }
        let mut clicked = None;
        ui.label(
            egui::RichText::new("Pushpins")
                .size(11.5)
                .strong()
                .color(weak()),
        );
        for r in found {
            let Some(p) = self.pin(r) else { continue };
            let resp = pin_row(ui, p, Some(&self.sets[r.0].name));
            if resp.clicked() {
                clicked = Some(r);
            }
        }
        ui.separator();
        clicked
    }
}

/// A row for a pin: its symbol, name and note, and its set if given. Clickable.
pub fn pin_row(ui: &mut egui::Ui, p: &Pin, set: Option<&str>) -> egui::Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 22.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, 3.0, crate::theme::hover_fill());
    }
    let painter = ui.painter_at(rect);
    let c = Pos2::new(rect.left() + 11.0, rect.center().y);
    draw_symbol(&painter, c, 5.5, p.shape, p.colour);
    let mut text = p.name.clone();
    if !p.note.is_empty() {
        text.push_str(" · ");
        text.push_str(p.note.lines().next().unwrap_or_default());
    }
    if let Some(s) = set {
        text.push_str(&format!("  ({s})"));
    }
    painter.text(
        Pos2::new(rect.left() + 24.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(13.0),
        ink(),
    );
    resp
}

/// A symbol in the UI, as the map draws it: the shape in its colour, edged in white, with a
/// grey line round it so it shows on the panel.
pub fn draw_symbol(painter: &egui::Painter, c: Pos2, half: f32, shape: Shape, colour: Colour) {
    let fill = colour.color32();
    let edge = Stroke::new(EDGE, Color32::WHITE);
    let outer = Stroke::new(0.75, Color32::from_gray(150));
    let poly = |pts: Vec<Pos2>| {
        painter.add(egui::Shape::convex_polygon(pts.clone(), fill, edge));
        painter.add(egui::Shape::closed_line(pts, outer));
    };
    match shape {
        Shape::Circle => {
            painter.circle(c, half, fill, edge);
            painter.circle_stroke(c, half + 0.5, outer);
        }
        Shape::Square => {
            let h = half * 0.85;
            poly(vec![
                c + Vec2::new(-h, -h),
                c + Vec2::new(h, -h),
                c + Vec2::new(h, h),
                c + Vec2::new(-h, h),
            ]);
        }
        Shape::Diamond => {
            let h = half * 1.15;
            poly(vec![
                c + Vec2::new(0.0, -h),
                c + Vec2::new(h, 0.0),
                c + Vec2::new(0.0, h),
                c + Vec2::new(-h, 0.0),
            ]);
        }
        Shape::Triangle => {
            let h = half * 1.15;
            poly(vec![
                c + Vec2::new(0.0, -h),
                c + Vec2::new(h * 0.95, h * 0.62),
                c + Vec2::new(-h * 0.95, h * 0.62),
            ]);
        }
    }
}

/// A button showing a symbol, framed when it is the one chosen.
fn symbol_button(ui: &mut egui::Ui, shape: Shape, colour: Colour, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
    if on {
        ui.painter()
            .rect_stroke(rect, 3.0, Stroke::new(1.5, ink()), egui::StrokeKind::Inside);
    } else if resp.hovered() {
        ui.painter()
            .rect_filled(rect, 3.0, crate::theme::hover_fill());
    }
    draw_symbol(ui.painter(), rect.center(), 5.5, shape, colour);
    resp
}

/// The bench's pins (`pins = N` in a flight): `n` pins spread over `bounds` (world), the
/// same each run, in one set that is not saved.
pub fn bench_set(n: usize, bounds: [f64; 4]) -> Set {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let pins = (0..n)
        .map(|i| {
            let q = [
                bounds[0] + next() * (bounds[2] - bounds[0]),
                bounds[1] + next() * (bounds[3] - bounds[1]),
            ];
            Pin {
                name: format!("Pin {i}"),
                note: String::new(),
                p: geo::from_unit(q),
                shape: Shape::ALL[i % Shape::ALL.len()],
                colour: Colour::ALL[i % Colour::ALL.len()],
            }
        })
        .collect();
    Set {
        name: "Bench".into(),
        path: PathBuf::new(),
        shown: true,
        pins,
        error: None,
        expanded: false,
        base: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_round_trip_and_pins_keep_their_points() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = PinsUi::empty(dir.path().join(DIR));
        let a = geo::project(39.961_176, -82.998_794);
        let r = ui.add("Capitol", a);
        assert_eq!(r, (0, 0));
        assert_eq!(ui.sets[0].name, FIRST_SET);
        {
            let p = ui.pin_mut(r).unwrap();
            p.note = "Tours at 10\nfree".into();
            p.shape = Shape::Diamond;
            p.colour = Colour::Purple;
        }
        ui.save(0);
        // Another set; a new pin goes to the current one, looking like its last.
        let s = ui.new_set("Food");
        assert_eq!(ui.new_set("food"), 2);
        ui.current = s;
        ui.add("Diner", geo::project(41.0, -81.5));
        ui.current = 0;
        let r2 = ui.add("Zoo", geo::project(39.96, -83.13));
        assert_eq!(ui.pin(r2).unwrap().shape, Shape::Diamond);
        ui.set_shown(2, false);

        let back = PinsUi::load(dir.path(), &[]);
        assert!(back.errors.is_empty(), "{:?}", back.errors);
        let names: Vec<&str> = back.sets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Food", "food 2", FIRST_SET]);
        assert_eq!(back.sets[2].pins, ui.sets[0].pins);
        assert_eq!(
            back.sets[2].pins[0].p, a,
            "the point is kept to the world unit"
        );
        assert!(!back.sets[1].shown && back.sets[0].shown);

        // Search: by name, then by note, in shown sets only.
        assert_eq!(ui.find("ZOO"), [r2]);
        assert_eq!(ui.find("tours"), [(0, 0)]);
        assert_eq!(ui.find("o"), [(0, 0), r2]);
        ui.set_shown(1, false);
        assert_eq!(ui.find("diner"), []);

        // Moving a pin to another set, removing one, and deleting a set.
        let moved = ui.move_to(r2, 1);
        assert_eq!(ui.pin(moved).unwrap().name, "Zoo");
        assert_eq!(ui.sets[0].pins.len(), 1);
        ui.remove(moved);
        ui.rename_set(1, "Lunch").unwrap();
        // A note typed and not yet saved is, before the set is deleted.
        ui.pin_mut((0, 0)).unwrap().note = "Closed Mondays".into();
        ui.pending = Some(0);
        assert_eq!(files::stem(&ui.sets[1].path), "Lunch");
        ui.delete_set(1).unwrap();
        let names: Vec<String> = files::list(&ui.dir)
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["food 2", FIRST_SET]);
        assert!(ui.pending.is_none());
        let back = PinsUi::load(dir.path(), &[]);
        assert_eq!(back.sets[1].pins[0].note, "Closed Mondays");
    }

    #[test]
    fn a_click_finds_the_nearest_shown_pin() {
        let mut ui = PinsUi::empty(PathBuf::new());
        let mut cam = Camera::new([0.2, 0.3, 0.3, 0.4]);
        cam.size = [1000.0, 700.0];
        cam.zoom = 12.0;
        let at = |cam: &Camera, sx: f64, sy: f64| geo::from_unit(cam.screen_to_world([sx, sy]));
        ui.sets.push(bench_set(0, [0.0; 4]));
        ui.sets[0].pins = vec![
            Pin {
                name: "a".into(),
                note: String::new(),
                p: at(&cam, 500.0, 350.0),
                shape: Shape::Circle,
                colour: Colour::Red,
            },
            Pin {
                name: "b".into(),
                note: String::new(),
                p: at(&cam, 512.0, 350.0),
                shape: Shape::Circle,
                colour: Colour::Red,
            },
        ];
        assert_eq!(ui.hit(&cam, [503.0, 351.0]), Some((0, 0)));
        assert_eq!(ui.hit(&cam, [510.0, 349.0]), Some((0, 1)));
        assert_eq!(ui.hit(&cam, [540.0, 350.0]), None);
        ui.sets[0].shown = false;
        assert_eq!(ui.hit(&cam, [503.0, 351.0]), None);
    }

    fn names(ui: &PinsUi, set: usize) -> Vec<&str> {
        ui.sets[set].pins.iter().map(|p| p.name.as_str()).collect()
    }

    /// Edits pin `i` of the first set, as the panel does.
    fn edit(ui: &mut PinsUi, i: usize, change: impl Fn(&mut Pin)) {
        change(ui.pin_mut((0, i)).unwrap());
        ui.touched(0);
    }

    #[test]
    fn two_copies_of_the_app_keep_each_others_pins() {
        let dir = tempfile::tempdir().unwrap();
        let at = |i: i32| geo::project(40.0 + f64::from(i), -83.0);
        let mut a = PinsUi::empty(dir.path().join(DIR));
        for (i, n) in ["one", "two", "three", "four"].iter().enumerate() {
            a.add(n, at(i as i32));
        }
        let mut b = PinsUi::load(dir.path(), &[]);
        // Added in one, then in the other, which had not seen it.
        a.add("from a", at(5));
        a.remove((0, 0));
        b.show((0, 1));
        let new = b.add("from b", at(6));
        assert_eq!(names(&b, 0), ["two", "three", "four", "from b", "from a"]);
        assert_eq!(b.pin(new).unwrap().name, "from b", "it followed its pin");
        assert_eq!(b.open, Some(new));
        // The pin open in one was deleted in the other.
        b.show((0, 0));
        a.remove((0, 0));
        b.set_shown(0, false);
        assert_eq!(b.open, None);
        assert_eq!(names(&b, 0), ["three", "four", "from b", "from a"]);
        // One edited in both is kept both ways; one deleted here stays deleted.
        let mut a = PinsUi::load(dir.path(), &[]);
        assert!(!a.sets[0].shown);
        edit(&mut a, 0, |p| p.note = "a's".into());
        a.remove((0, 1));
        edit(&mut b, 0, |p| p.note = "b's".into());
        let back = PinsUi::load(dir.path(), &[]);
        let notes: Vec<_> = back.sets[0]
            .pins
            .iter()
            .map(|p| (p.name.as_str(), p.note.as_str()))
            .collect();
        assert_eq!(
            notes,
            [
                ("three", "b's"),
                ("from b", ""),
                ("from a", ""),
                ("three", "a's")
            ]
        );
        // Edited in one and deleted in the other: kept. The same edit in both is one.
        let mut a = PinsUi::load(dir.path(), &[]);
        a.remove((0, 0));
        edit(&mut b, 0, |p| p.note = "again".into());
        assert_eq!(b.sets[0].pins.len(), 4);
        let mut a = PinsUi::load(dir.path(), &[]);
        edit(&mut a, 1, |p| p.colour = Colour::Blue);
        edit(&mut b, 1, |p| p.colour = Colour::Blue);
        assert_eq!(b.sets[0].pins.len(), 4);
        // A set changed elsewhere is not deleted unseen.
        a.add("late", at(7));
        assert!(b.delete_set(0).is_err());
        assert!(names(&b, 0).contains(&"late"));
        b.delete_set(0).unwrap();
        assert!(b.sets.is_empty());
        // A file that no longer reads is left as it is.
        let path = a.sets[0].path.clone();
        std::fs::write(&path, "version = 99").unwrap();
        a.add("lost?", at(8));
        assert!(a.sets[0].error.is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "version = 99");
    }

    #[test]
    fn sets_kept_elsewhere_are_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let mut ui = PinsUi::empty(dir.path().join(DIR));
        ui.add("a", geo::project(40.0, -83.0));
        ui.new_set("Food");
        assert_eq!(ui.take_elsewhere(dir.path(), &[]), None);
        let to = other.path().join("Mine.toml");
        ui.save_as(1, to.clone());
        let kept = ui.take_elsewhere(dir.path(), &[]).unwrap();
        assert_eq!(kept, std::slice::from_ref(&to));
        // Not onto the file of the other set.
        let first = ui.sets[0].path.clone();
        ui.save_as(1, first.clone());
        assert!(ui.fault.is_some());
        assert_eq!(ui.sets[1].path, to);
        assert_eq!(Set::read_file(&first).unwrap().pins.len(), 1);
        // The message goes once something works.
        ui.new_set("More");
        assert!(ui.fault.is_none());

        let mut back = PinsUi::load(dir.path(), &kept);
        assert!(back.sets.iter().any(|s| s.path == to));
        // Its stick is not there: still remembered, until told not to.
        let away = other.path().join("away.toml");
        std::fs::rename(&to, &away).unwrap();
        back.moved = true;
        let mut gone = PinsUi::load(dir.path(), &kept);
        assert_eq!(gone.missing, std::slice::from_ref(&to));
        gone.moved = true;
        assert_eq!(gone.take_elsewhere(dir.path(), &kept).unwrap(), kept);
        gone.forget(&to);
        assert!(gone.take_elsewhere(dir.path(), &kept).unwrap().is_empty());
        // Closed: off the list, its file left.
        std::fs::rename(&away, &to).unwrap();
        let mut ui = PinsUi::load(dir.path(), &kept);
        let i = ui.sets.iter().position(|s| s.path == to).unwrap();
        assert!(ui.is_elsewhere(i));
        ui.close_set(i);
        assert!(ui.take_elsewhere(dir.path(), &kept).unwrap().is_empty());
        assert!(to.exists());
    }
}

//! `config.toml`: the last view, the chosen pack and settings.
//!
//! Portable mode (roadmap §5): the file lives next to the executable, so the app and its
//! settings travel together on a USB stick. If that folder is not writable, the OS config
//! folder is used instead and the app says so.

use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::layers::Layers;
use crate::scale::Units;

const FILE: &str = "config.toml";
const APP_DIR: &str = "offline-road-maps";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The pack last opened: its folder, relative to the executable's folder when inside it,
    /// so a stick mounted at another drive letter or path still finds it.
    pub pack: Option<PathBuf>,
    pub view: Option<View>,
    /// The debug overlay (F3).
    pub debug_overlay: bool,
    /// Antialiasing samples: 4 by default; 1 turns MSAA off, for GPUs that cannot do it.
    /// Read when the window is made, so a change applies after a restart.
    pub msaa: Option<u32>,
    /// The scale bar's units; unset, they follow the pack.
    pub units: Option<Units>,
    pub layers: Layers,
    /// The map style chosen in the Map tab: its id (`styles.rs`).
    pub style: String,
    /// The Settings window (phase 5 step 5.3).
    pub display: Display,
    pub movement: Movement,
    pub start: Start,
    /// The last few searches, newest first, offered when the search box is empty.
    pub recent_searches: Vec<String>,
    /// The pushpin sets kept outside `pins/`, stored like `pack`.
    pub pin_sets: Vec<PathBuf>,
    pub side_panel: SidePanel,
    /// The schedule's settings last used (phase 4 step 4.5), for the next trip.
    pub schedule: Schedule,
    /// The print page's settings (phase 4 step 4.9).
    pub print: crate::print::Settings,
    /// Where the window was, restored at start (phase 5 step 5.7).
    pub window: WindowState,
}

/// The window's size and place, as it was when last seen not maximized.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    /// The inside of the window, in points.
    pub size: [f32; 2],
    /// Its top left corner on the desktop, when the system says (Wayland does not).
    pub pos: Option<[f32; 2]>,
    /// The size of the monitor it was on: when that has changed at the next start (a laptop
    /// off its dock), the window is brought onto the monitor instead of kept where it was.
    pub monitor: Option<[f32; 2]>,
    pub maximized: bool,
}

impl WindowState {
    pub const SIZE: RangeInclusive<f32> = 320.0..=16384.0;
}

impl WindowState {
    /// The size and position to give the window when it turns out to be on a monitor of
    /// `monitor` points that is not the one it was saved on (or is too big for it): not
    /// bigger than the monitor less a margin, in its middle. `None` when it can stay.
    pub fn fit(&self, monitor: [f32; 2]) -> Option<([f32; 2], [f32; 2])> {
        let moved = self.monitor.is_some_and(|m| m != monitor);
        let too_big = self.size[0] > monitor[0] || self.size[1] > monitor[1];
        if !(moved || too_big) {
            return None;
        }
        let size = [
            self.size[0].min(monitor[0] - 80.0).max(320.0),
            self.size[1].min(monitor[1] - 120.0).max(240.0),
        ];
        let pos = [(monitor[0] - size[0]) / 2.0, (monitor[1] - size[1]) / 2.0];
        Some((size, pos.map(|v| v.max(0.0))))
    }
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            size: [1280.0, 800.0],
            pos: None,
            monitor: None,
            maximized: false,
        }
    }
}

/// Display settings: the factors on the UI's and the map labels' sizes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Display {
    /// A factor on egui's zoom factor, which is the system's scale times this.
    pub ui_size: f64,
    /// A factor on the style's label sizes: names, shields and icons on the map only.
    pub label_size: f64,
    /// Light or dark UI: by the system's, or one of them. Apart from the map's style.
    pub theme: UiTheme,
}

/// Which colours the panel, dialogs and boxes over the map are drawn in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiTheme {
    /// What the desktop asks for (light when it does not say).
    #[default]
    System,
    Light,
    Dark,
}

impl Display {
    pub const UI_SIZE: RangeInclusive<f64> = 0.5..=2.0;
    pub const LABEL_SIZE: RangeInclusive<f64> = 0.5..=2.0;
}

impl Default for Display {
    fn default() -> Self {
        Self {
            ui_size: 1.0,
            label_size: 1.0,
            theme: UiTheme::System,
        }
    }
}

/// How the map moves under the mouse and keys. The defaults are what the map did before
/// these were settings.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Movement {
    /// Zoom levels per notch of a mouse wheel.
    pub wheel_zoom: f64,
    /// Zoom levels per press of + or -.
    pub key_zoom: f64,
    /// Points per second an arrow key pans.
    pub key_pan: f64,
    /// A pan thrown by a drag goes on gliding.
    pub inertia: bool,
    /// Seconds a glide takes to slow to a hundredth of its speed.
    pub glide: f64,
}

impl Movement {
    pub const WHEEL_ZOOM: RangeInclusive<f64> = 0.05..=1.0;
    pub const KEY_ZOOM: RangeInclusive<f64> = 0.25..=2.0;
    pub const KEY_PAN: RangeInclusive<f64> = 200.0..=2000.0;
    pub const GLIDE: RangeInclusive<f64> = 0.2..=3.0;

    /// The factor a glide's speed keeps per second.
    pub fn friction(&self) -> f64 {
        0.01_f64.powf(1.0 / self.glide)
    }
}

impl Default for Movement {
    fn default() -> Self {
        Self {
            wheel_zoom: 0.25,
            key_zoom: 1.0,
            key_pan: 700.0,
            inertia: true,
            glide: 0.8,
        }
    }
}

/// What the app opens to.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Start {
    /// The last view of a pack, else the pack fitted to the window.
    pub reopen_view: bool,
    /// The pack opened last, when `maps/` holds several or none.
    pub reopen_pack: bool,
}

impl Default for Start {
    fn default() -> Self {
        Self {
            reopen_view: true,
            reopen_pack: true,
        }
    }
}

/// `v` within `range`; a value that is not a number becomes `default`.
fn within(v: f64, range: &RangeInclusive<f64>, default: f64) -> f64 {
    if v.is_finite() {
        v.clamp(*range.start(), *range.end())
    } else {
        default
    }
}

impl Config {
    /// Every value brought into the range its control allows, so a file edited by hand, or
    /// written by another version, cannot hang or break the app (audit R6).
    pub fn clamp(&mut self) {
        let (d, m) = (Display::default(), Movement::default());
        self.display.ui_size = within(self.display.ui_size, &Display::UI_SIZE, d.ui_size);
        self.display.label_size =
            within(self.display.label_size, &Display::LABEL_SIZE, d.label_size);
        let mv = &mut self.movement;
        mv.wheel_zoom = within(mv.wheel_zoom, &Movement::WHEEL_ZOOM, m.wheel_zoom);
        mv.key_zoom = within(mv.key_zoom, &Movement::KEY_ZOOM, m.key_zoom);
        mv.key_pan = within(mv.key_pan, &Movement::KEY_PAN, m.key_pan);
        mv.glide = within(mv.glide, &Movement::GLIDE, m.glide);
        if !matches!(self.msaa, None | Some(1 | 2 | 4)) {
            self.msaa = None;
        }
        self.schedule.clamp();
        self.print.copies = self.print.copies.clamp(1, 99);
        let w = &mut self.window;
        let ok = |v: f32| v.is_finite();
        if !w
            .size
            .iter()
            .all(|v| ok(*v) && WindowState::SIZE.contains(v))
        {
            w.size = WindowState::default().size;
        }
        if w.pos
            .is_some_and(|p| !p.iter().all(|v| ok(*v) && v.abs() < 1.0e6))
        {
            w.pos = None;
        }
        if w.monitor
            .is_some_and(|m| !m.iter().all(|v| ok(*v) && *v > 0.0))
        {
            w.monitor = None;
        }
        if let Some(v) = &self.view
            && !(v.lat.is_finite() && v.lon.is_finite() && v.zoom.is_finite())
        {
            self.view = None;
        }
    }

    /// The config in `text`, a value at a time: one that does not read (a wrong type, a
    /// word that is no choice) is dropped, with a line saying which, and the rest is kept
    /// (audit R5). Err when `text` is not TOML at all.
    pub fn parse(text: &str) -> Result<(Self, Vec<String>), toml::de::Error> {
        let mut table: toml::Table = text.parse()?;
        let mut dropped = Vec::new();
        if let Err(e) = toml::Table::try_into::<Config>(table.clone()) {
            let mut path = Vec::new();
            prune(&mut table, &mut path, &mut dropped);
            if dropped.is_empty() {
                // Nothing narrows it down.
                return Err(e);
            }
        }
        let mut cfg: Config = table.try_into()?;
        cfg.clamp();
        Ok((cfg, dropped))
    }
}

/// Removes from `table` what a [`Config`] cannot be read with, a value at a time: a value
/// that reads as it is stays; a table that does not is looked into; any other is dropped.
fn prune(table: &mut toml::Table, path: &mut Vec<String>, dropped: &mut Vec<String>) {
    let keys: Vec<String> = table.keys().cloned().collect();
    for key in keys {
        path.push(key.clone());
        if !reads(path, &table[&key]) {
            match table.get_mut(&key) {
                Some(toml::Value::Table(t)) => {
                    let n = dropped.len();
                    prune(t, path, dropped);
                    // What is left of a table that still does not read (a view with no
                    // longitude) goes whole.
                    if !reads(path, &table[&key]) {
                        table.remove(&key);
                        dropped.truncate(n);
                        dropped.push(path.join("."));
                    }
                }
                _ => {
                    table.remove(&key);
                    dropped.push(path.join("."));
                }
            }
        }
        path.pop();
    }
}

/// Whether a config holding only `value` at `path` reads.
fn reads(path: &[String], value: &toml::Value) -> bool {
    let mut v = value.clone();
    for k in path.iter().rev() {
        v = toml::Value::Table(toml::Table::from_iter([(k.clone(), v)]));
    }
    match v {
        toml::Value::Table(t) => t.try_into::<Config>().is_ok(),
        _ => false,
    }
}

/// The schedule's settings, as the route page last had them: times are like `8:00 AM` (24-hour also read), local.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Schedule {
    /// The time *Depart at* starts at when it is turned on.
    pub depart: String,
    /// Drive only between `day_start` and `day_end`.
    pub window: bool,
    pub day_start: String,
    pub day_end: String,
    /// Drive at most `max_drive_h` hours a day.
    pub max_drive: bool,
    pub max_drive_h: f64,
    /// A break of `break_min` minutes every `break_every_h` hours of driving.
    pub breaks: bool,
    pub break_every_h: f64,
    pub break_min: f64,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            depart: "8:00 AM".into(),
            window: true,
            day_start: "8:00 AM".into(),
            day_end: "6:00 PM".into(),
            max_drive: false,
            max_drive_h: 9.0,
            breaks: false,
            break_every_h: 2.0,
            break_min: 15.0,
        }
    }
}

impl Schedule {
    /// The numbers brought into the ranges the route page allows, from `config.toml` and from
    /// a trip's file.
    pub fn clamp(&mut self) {
        let d = Self::default();
        self.max_drive_h = within(self.max_drive_h, &(1.0..=24.0), d.max_drive_h);
        self.break_every_h = within(self.break_every_h, &(0.5..=12.0), d.break_every_h);
        self.break_min = within(self.break_min, &(5.0..=240.0), d.break_min);
    }
}

/// The side panel (phase 3 step 3.8): open or closed, and its width in points.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidePanel {
    pub open: bool,
    pub width: f32,
}

impl Default for SidePanel {
    fn default() -> Self {
        Self {
            open: true,
            width: 360.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct View {
    pub lat: f64,
    pub lon: f64,
    pub zoom: f64,
}

/// Where the config is read from and written to.
pub struct Location {
    pub path: PathBuf,
    /// `None` in portable mode; otherwise why the OS config folder is used.
    pub fallback: Option<String>,
    /// The config next to the executable, on a locked stick: read while there is none at
    /// `path` yet, so its map, view and settings are used.
    pub seed: Option<PathBuf>,
}

impl Location {
    /// `config.toml` in `exe_dir` if that folder is writable, else in the OS config folder.
    pub fn find(exe_dir: &Path) -> Self {
        let path = exe_dir.join(FILE);
        let why = match writable(exe_dir, &path) {
            Ok(()) => {
                return Self {
                    path,
                    fallback: None,
                    seed: None,
                };
            }
            Err(e) => e,
        };
        match os_config_dir() {
            Some(dir) => Self {
                fallback: Some(format!(
                    "{} is not writable ({why}); settings are kept in {}",
                    exe_dir.display(),
                    dir.display()
                )),
                path: dir.join(FILE),
                seed: Some(path),
            },
            None => Self {
                fallback: Some(format!(
                    "{} is not writable ({why}) and there is no OS config folder; settings will not be saved",
                    exe_dir.display()
                )),
                path,
                seed: None,
            },
        }
    }

    /// The saved config, or the default if there is none, and what to tell the user. A value
    /// that does not read is dropped and the rest kept; a file that is not TOML at all is
    /// renamed `config.toml.bad`, not overwritten, and the app starts with the defaults.
    pub fn load(&self) -> (Config, Option<String>) {
        match &self.seed {
            Some(seed) if !self.path.exists() => Self::load_from(seed),
            _ => Self::load_from(&self.path),
        }
    }

    fn load_from(path: &Path) -> (Config, Option<String>) {
        // Bytes that are not text (a stick pulled out mid-write) read as damaged TOML, so the
        // file is kept like any other damaged one, not written over.
        let text = match std::fs::read(path) {
            Ok(b) => String::from_utf8(b).unwrap_or_else(|_| "\u{0}".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Config::default(), None),
            Err(e) => {
                let note = format!("{}: {e}", path.display());
                return (Config::default(), Some(note));
            }
        };
        match Config::parse(&text) {
            Ok((cfg, dropped)) if dropped.is_empty() => (cfg, None),
            Ok((cfg, dropped)) => {
                let note = format!(
                    "{}: could not read {}; those settings are back to their defaults.",
                    path.display(),
                    dropped.join(", ")
                );
                (cfg, Some(note))
            }
            Err(e) => {
                let mut bad = path.as_os_str().to_os_string();
                bad.push(".bad");
                let kept = match std::fs::rename(path, &bad) {
                    Ok(()) => format!("kept as {}", PathBuf::from(bad).display()),
                    Err(e) => format!("could not be kept ({e})"),
                };
                let note = format!(
                    "{} could not be read ({}) and {kept}; starting with the default settings.",
                    path.display(),
                    e.message()
                );
                (Config::default(), Some(note))
            }
        }
    }

    /// Writes through a temporary file, so a crash mid-write leaves the old config.
    pub fn save(&self, cfg: &Config) -> io::Result<()> {
        crate::files::write(&self.path, cfg)
    }
}

fn writable(dir: &Path, path: &Path) -> io::Result<()> {
    if path.exists() {
        return std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .map(drop);
    }
    let probe = dir.join(".config.toml.probe");
    std::fs::File::create(&probe)?.write_all(b"")?;
    std::fs::remove_file(probe)
}

fn os_config_dir() -> Option<PathBuf> {
    let env = |k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))
    };
    base.map(|b| b.join(APP_DIR))
}

/// `pack` as stored: relative to `exe_dir` when it is inside it, and then with `/` between its
/// parts, which Windows reads too, so a stick used on both finds it on either.
pub fn store_path(pack: &Path, exe_dir: &Path) -> PathBuf {
    let Ok(inside) = pack.strip_prefix(exe_dir) else {
        return pack.to_path_buf();
    };
    let parts: Option<Vec<&str>> = inside.iter().map(|p| p.to_str()).collect();
    parts.map_or_else(|| inside.to_path_buf(), |p| p.join("/").into())
}

/// A stored pack path made usable again.
pub fn resolve_path(stored: &Path, exe_dir: &Path) -> PathBuf {
    if stored.is_absolute() {
        stored.to_path_buf()
    } else {
        exe_dir.join(stored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_next_to_exe() {
        let dir = tempfile::tempdir().unwrap();
        let loc = Location::find(dir.path());
        assert!(loc.fallback.is_none());
        assert_eq!(loc.load(), (Config::default(), None));
        let cfg = Config {
            pack: Some(store_path(&dir.path().join("maps/ohio"), dir.path())),
            view: Some(View {
                lat: 40.0,
                lon: -83.0,
                zoom: 9.25,
            }),
            debug_overlay: true,
            msaa: Some(2),
            units: Some(Units::Kilometres),
            style: "night".into(),
            display: Display {
                ui_size: 0.85,
                label_size: 1.25,
                theme: UiTheme::Light,
            },
            movement: Movement {
                wheel_zoom: 0.5,
                key_zoom: 0.5,
                key_pan: 400.0,
                inertia: false,
                glide: 1.5,
            },
            start: Start {
                reopen_view: false,
                reopen_pack: false,
            },
            layers: Layers {
                rail: false,
                food: false,
                ..Layers::default()
            },
            pin_sets: vec!["/media/other/Mine.toml".into()],
            recent_searches: vec!["123 Main St, Columbus".into(), "45201".into()],
            side_panel: SidePanel {
                open: false,
                width: 412.0,
            },
            schedule: Schedule {
                window: false,
                max_drive: true,
                max_drive_h: 8.5,
                ..Schedule::default()
            },
            print: crate::print::Settings {
                paper: crate::print::Paper::A4,
                copies: 2,
                ..Default::default()
            },
            window: WindowState {
                size: [1100.0, 700.0],
                pos: Some([-1200.0, 40.0]),
                monitor: Some([1920.0, 1080.0]),
                maximized: true,
            },
        };
        assert_eq!(cfg.pack.as_deref(), Some(Path::new("maps/ohio")));
        loc.save(&cfg).unwrap();
        assert_eq!(loc.load(), (cfg, None));
        assert!(!dir.path().join("config.toml.tmp").exists());
    }

    #[test]
    fn damaged_file_is_kept_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(&path, "view = [").unwrap();
        let (cfg, note) = Location::find(dir.path()).load();
        assert_eq!(cfg, Config::default());
        assert!(note.unwrap().contains("config.toml.bad"));
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.toml.bad")).unwrap(),
            "view = ["
        );
        // Not even text.
        std::fs::write(&path, b"view\xff\xfe").unwrap();
        let (cfg, note) = Location::find(dir.path()).load();
        assert_eq!(cfg, Config::default());
        assert!(note.unwrap().contains("config.toml.bad"));
        assert_eq!(
            std::fs::read(dir.path().join("config.toml.bad")).unwrap(),
            b"view\xff\xfe"
        );
    }

    #[test]
    fn one_bad_value_loses_only_itself() {
        let text = "debug_overlay = true\nunits = \"furlongs\"\nmsaa = 2\n\
                    [layers]\nrail = false\nfood = 3\n\
                    [movement]\nkey_pan = \"fast\"\nwheel_zoom = 0.5\n\
                    [view]\nlat = 40.0\n";
        let (c, dropped) = Config::parse(text).unwrap();
        assert!(c.debug_overlay && c.units.is_none() && c.msaa == Some(2));
        assert!(!c.layers.rail && c.layers.food);
        assert_eq!(c.movement.key_pan, Movement::default().key_pan);
        assert_eq!(c.movement.wheel_zoom, 0.5);
        assert!(c.view.is_none());
        assert_eq!(
            dropped,
            ["layers.food", "movement.key_pan", "units", "view"]
        );
    }

    #[test]
    fn values_are_clamped_to_their_controls() {
        let text = "msaa = 3\n[display]\nui_size = 40.0\nlabel_size = nan\n\
                    [movement]\nglide = 0.0\nkey_pan = -5.0\n\
                    [schedule]\nmax_drive_h = 0.0\nbreak_every_h = -2.0\nbreak_min = 1e9\n\
                    [print]\ncopies = 0\n";
        let (c, dropped) = Config::parse(text).unwrap();
        assert!(dropped.is_empty());
        assert_eq!(c.msaa, None);
        assert_eq!(c.display.ui_size, 2.0);
        assert_eq!(c.display.label_size, 1.0);
        assert_eq!(c.movement.glide, 0.2);
        assert_eq!(c.movement.key_pan, 200.0);
        assert_eq!(c.schedule.max_drive_h, 1.0);
        assert_eq!(c.schedule.break_every_h, 0.5);
        assert_eq!(c.schedule.break_min, 240.0);
        assert_eq!(c.print.copies, 1);
    }

    #[test]
    fn the_window_is_kept_unless_its_monitor_is_gone() {
        let w = WindowState {
            size: [1280.0, 800.0],
            pos: Some([2000.0, 100.0]),
            monitor: Some([2560.0, 1440.0]),
            maximized: false,
        };
        assert_eq!(w.fit([2560.0, 1440.0]), None);
        // The laptop's own screen: smaller, so the window is cut to it and centred.
        let (size, pos) = w.fit([1366.0, 768.0]).unwrap();
        assert_eq!(size, [1280.0, 648.0]);
        assert!(pos[0] >= 0.0 && pos[1] >= 0.0 && pos[0] + size[0] <= 1366.0);
        // Not knowing the old monitor, a window that fits stays.
        let w = WindowState { monitor: None, ..w };
        assert_eq!(w.fit([1920.0, 1080.0]), None);
        assert!(w.fit([1024.0, 700.0]).is_some());
    }

    #[test]
    fn a_bad_window_is_dropped() {
        let (c, _) = Config::parse("[window]\nsize = [5.0, 1e9]\npos = [1e12, 0.0]\n").unwrap();
        assert_eq!(c.window, WindowState::default());
        let (c, _) = Config::parse("[window]\nsize = [900.0, 700.0]\nmaximized = true\n").unwrap();
        assert_eq!(c.window.size, [900.0, 700.0]);
        assert!(c.window.maximized);
    }

    #[test]
    fn the_default_glide_is_the_old_friction() {
        let f = Movement::default().friction();
        assert!((f - 0.004).abs() < 0.001, "{f}");
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let c: Config = toml::from_str("debug_overlay = true\nfuture = 1\n").unwrap();
        assert!(c.debug_overlay);
        // A config from before a toggle existed shows that layer.
        let c: Config = toml::from_str("[layers]\nrail = false\n").unwrap();
        assert!(!c.layers.rail && c.layers.labels && c.layers.fuel);
        assert_eq!(c.side_panel, SidePanel::default());
    }

    #[test]
    fn a_locked_sticks_settings_are_where_a_new_config_starts() {
        let (stick, os) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let loc = Location {
            path: os.path().join(FILE),
            fallback: Some("locked".into()),
            seed: Some(stick.path().join(FILE)),
        };
        assert_eq!(loc.load(), (Config::default(), None));
        let mut cfg = Config {
            pack: Some("maps/ohio".into()),
            ..Default::default()
        };
        crate::files::write(&stick.path().join(FILE), &cfg).unwrap();
        assert_eq!(loc.load().0, cfg);
        // Once this computer has its own, that is the one.
        cfg.pack = None;
        loc.save(&cfg).unwrap();
        assert_eq!(loc.load().0, cfg);
    }
}

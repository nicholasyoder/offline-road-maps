//! A view's tiles: which it needs, reading them, keeping them, and what is drawn while one
//! is missing. The window ([`MapTiles::view`], frame by frame) and the offscreen maps
//! ([`MapTiles::load`], which waits for every tile) both load and lay out tiles here, so a
//! print and the window show the same thing.
//!
//! A tile that cannot be read is drawn from its nearest stored ancestor, as one the pack
//! leaves out is, and read again after a while, a limited number of times.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use omp_core::tiles::{Tile, TileTiming};

use crate::cache::Cache;
use crate::camera::Camera;
use crate::labels;
use crate::loader::{self, Done, Loader};
use crate::mesh::{self, Prepared, TileInfo};
use crate::packs::Opened;
use crate::pool::Pool;
use crate::render::{self, Frame, GpuMesh, GpuPaint};
use crate::style::Style;
use crate::tiles::{self, Cover, Known, Plan, Resolved, TileId};

/// The window's tile cache budget: the tiles' vertex data, which lives on the GPU
/// (phase1-plan.md 1.4).
const CACHE_BUDGET: usize = 96 << 20;
/// How long after each failure the window reads a tile again; after the last it gives up.
const RETRY_WINDOW: &[Duration] = &[
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];
/// The same for an offscreen map, which waits for it.
const RETRY_OFFSCREEN: &[Duration] = &[Duration::from_millis(200), Duration::from_secs(1)];
/// Tile timings kept for the overlay's averages.
const RECENT_TILES: usize = 256;

/// What reading a tile gave.
pub enum TileData {
    /// Not in the pack; drawn from its nearest stored ancestor.
    Absent,
    Ready(Prepared),
    /// It could not be read; drawn from its nearest stored ancestor too.
    Failed(Failure),
}

pub struct Failure {
    pub error: String,
    tries: usize,
    /// When it is read again; `None` once it is given up.
    pub retry: Option<Instant>,
}

#[derive(Default)]
pub struct TileStats {
    pub loaded: usize,
    pub absent: usize,
    pub errors: usize,
    /// Polygons that could not be tessellated.
    pub failed: usize,
    pub last_error: Option<String>,
    /// The error of a tile that failed when it was read again too: not a passing fault.
    pub lasting_error: Option<String>,
    /// Recent (latency, read, decode, prepare) in ms.
    pub recent: VecDeque<[f32; 4]>,
}

/// What a view draws, and from which tiles.
pub struct Shown {
    /// The zoom of the view's tiles.
    pub z: u8,
    /// How many of them there are.
    pub visible: usize,
    pub plan: Plan,
    /// Tiles the view would use that could not be read.
    pub failed: Vec<TileId>,
    /// Tiles asked for that the view itself needs, not its margin.
    waiting: usize,
}

pub struct MapTiles {
    loader: Loader<Prepared>,
    cache: Cache<TileData>,
    /// The pack's, in world coordinates.
    bounds: [f64; 4],
    delays: &'static [Duration],
    /// When the first of the last view's failed tiles is to be read again.
    retry: Option<Instant>,
    pub stats: TileStats,
}

impl MapTiles {
    /// For the window: `wake` is called after each tile read, to repaint.
    pub fn window(
        opened: &Opened,
        style: &Arc<Style>,
        pool: Arc<Pool>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::of_pack(opened, style, pool, wake, CACHE_BUDGET, RETRY_WINDOW)
    }

    /// For one offscreen view ([`Self::load`]).
    pub fn offscreen(opened: &Opened, style: &Arc<Style>, pool: Arc<Pool>) -> Self {
        Self::of_pack(opened, style, pool, || {}, usize::MAX, RETRY_OFFSCREEN)
    }

    /// Starts the threads that read, tessellate with `style` and upload the pack's tiles.
    fn of_pack(
        opened: &Opened,
        style: &Arc<Style>,
        pool: Arc<Pool>,
        wake: impl Fn() + Send + Sync + 'static,
        budget: usize,
        delays: &'static [Duration],
    ) -> Self {
        let (reader, style) = (opened.reader.clone(), style.clone());
        Self::new(
            opened.bounds,
            budget,
            delays,
            move |id| reader.tile_timed(id.z, id.x, id.y),
            move |id, tile| mesh::prepare_tile(id, &tile, &style, &pool),
            wake,
        )
    }

    fn new(
        bounds: [f64; 4],
        budget: usize,
        delays: &'static [Duration],
        read: impl Fn(TileId) -> io::Result<(Option<Tile>, TileTiming)> + Send + Sync + 'static,
        prepare: impl Fn(TileId, Tile) -> Prepared + Send + Sync + 'static,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            loader: Loader::new(read, loader::default_threads(), prepare, wake),
            cache: Cache::new(budget),
            bounds,
            delays,
            retry: None,
            stats: TileStats::default(),
        }
    }

    /// Takes in the tiles read since the last call; each goes to `seen` first.
    pub fn take(&mut self, now: Instant, mut seen: impl FnMut(&Done<Prepared>)) {
        let done: Vec<_> = self.loader.poll().collect();
        for d in done {
            seen(&d);
            self.accept(d, now);
        }
    }

    fn accept(&mut self, d: Done<Prepared>, now: Instant) {
        let s = &mut self.stats;
        s.recent.push_back([
            d.latency.as_secs_f32() * 1e3,
            d.timing.read.as_secs_f32() * 1e3,
            d.timing.decode.as_secs_f32() * 1e3,
            d.prepare.as_secs_f32() * 1e3,
        ]);
        if s.recent.len() > RECENT_TILES {
            s.recent.pop_front();
        }
        let (data, bytes) = match d.result {
            Ok(Some(p)) => {
                s.loaded += 1;
                s.failed += p.2.failed;
                let bytes = p.0.bytes + p.1.bytes;
                (TileData::Ready(p), bytes)
            }
            Ok(None) => {
                s.absent += 1;
                (TileData::Absent, 0)
            }
            Err(e) => {
                s.errors += 1;
                let error = e.to_string();
                s.last_error = Some(error.clone());
                let tries = match self.cache.peek(d.id) {
                    None => 0,
                    Some(TileData::Failed(f)) if f.retry.is_some_and(|at| at <= now) => f.tries,
                    // Read twice (see `loader`): the first answer stands.
                    Some(_) => return,
                };
                if tries > 0 {
                    s.lasting_error = Some(error.clone());
                }
                let retry = self.delays.get(tries).map(|&d| now + d);
                let f = Failure {
                    error,
                    tries: tries + 1,
                    retry,
                };
                (TileData::Failed(f), 0)
            }
        };
        self.cache.insert(d.id, data, bytes + 64);
    }

    /// Decides what `cam`'s view draws from the tiles there are, and asks for those it still
    /// needs, then for failed ones whose time has come, then for a margin around the view.
    pub fn view(&mut self, cam: &Camera, style: &Style, now: Instant) -> Shown {
        self.plan(cam, style, now, true)
    }

    fn plan(&mut self, cam: &Camera, style: &Style, now: Instant, margin: bool) -> Shown {
        self.cache.next_frame();
        let z = tiles::tile_zoom(cam.zoom);
        let sel = tiles::select(z, cam.visible(), self.bounds);
        let caps = style.caps_below(z);
        let cache = &self.cache;
        let known = |t| {
            cache.peek(t).map(|d| match d {
                TileData::Absent => Known::Absent,
                TileData::Ready(_) => Known::Loaded,
                TileData::Failed(_) => Known::Failed,
            })
        };
        let plan = tiles::plan(&sel.visible, &caps, known);
        // The margin's next unread tiles, past the absent ones, so short pans find them ready.
        let ring: Vec<TileId> = sel
            .margin
            .iter()
            .filter(|_| margin)
            .filter_map(|&t| match tiles::resolve(t, known) {
                Resolved::Unknown(u) => Some(u),
                _ => None,
            })
            .collect();

        // Keep what this view uses, absent and failed tiles included, from being evicted.
        let mut failed = Vec::new();
        for &t in &sel.visible {
            self.touch(t, &mut failed);
        }
        for &(t, cover) in &plan.draws {
            if !matches!(cover, Cover::Missing | Cover::Empty) {
                for &m in caps.iter().filter(|&&m| t.z > m) {
                    self.touch(t.at_zoom(m), &mut failed);
                }
            }
        }
        for &t in &sel.margin {
            // Read again only once it is in view.
            self.touch(t, &mut Vec::new());
        }

        let mut wanted = plan.need.clone();
        self.retry = None;
        for &t in &failed {
            let Some(TileData::Failed(f)) = self.cache.peek(t) else {
                continue;
            };
            match f.retry {
                Some(at) if at <= now => wanted.push(t),
                Some(at) => self.retry = Some(self.retry.map_or(at, |r| r.min(at))),
                None => {}
            }
        }
        let waiting = wanted.len();
        let mut seen: HashSet<TileId> = wanted.iter().copied().collect();
        wanted.extend(ring.into_iter().filter(|&t| seen.insert(t)));
        self.loader.request(&wanted);
        Shown {
            z,
            visible: sel.visible.len(),
            plan,
            failed,
            waiting,
        }
    }

    /// Marks `t`, and the ancestors that stand in for it if it is absent or failed, as used;
    /// the failed ones go to `failed`.
    fn touch(&mut self, t: TileId, failed: &mut Vec<TileId>) {
        let mut at = Some(t);
        while let Some(a) = at {
            at = match self.cache.get(a) {
                Some(TileData::Absent) => a.parent(),
                Some(TileData::Failed(_)) => {
                    if !failed.contains(&a) {
                        failed.push(a);
                    }
                    a.parent()
                }
                _ => None,
            };
        }
    }

    /// When a failed tile of the last view is to be read again: the window needs a frame
    /// then. `None` if there is none, or its answer will wake the window.
    pub fn retry_at(&self) -> Option<Instant> {
        self.retry
    }

    /// As [`Self::view`], but waits until every tile is read or given up.
    pub fn load(&mut self, cam: &Camera, style: &Style) -> Shown {
        loop {
            let shown = self.plan(cam, style, Instant::now(), false);
            if shown.waiting == 0 {
                match self.retry {
                    None => return shown,
                    Some(at) => std::thread::sleep(at.saturating_duration_since(Instant::now())),
                }
            }
            for _ in 0..shown.waiting {
                // The limit only guards against waiting for an answer that has come already.
                match self.loader.wait(Duration::from_secs(1)) {
                    Some(d) => self.accept(d, Instant::now()),
                    None => break,
                }
            }
        }
    }

    /// Lays out a frame of `shown`'s meshes.
    pub fn layout(
        &self,
        shown: &Shown,
        cam: &Camera,
        pixels_per_point: f32,
        paints: Vec<GpuPaint>,
        style: &Style,
    ) -> Frame {
        let draws = shown.plan.draws.iter().filter_map(|&(t, cover)| {
            if cover == Cover::Empty {
                return Some((t, None));
            }
            Some((t, Some(self.mesh(t)?.0.clone())))
        });
        let capped = shown
            .plan
            .capped
            .iter()
            .filter_map(|&(t, cap, s)| Some((t, cap, s, self.mesh(s)?.0.clone())));
        render::layout(
            cam,
            pixels_per_point,
            paints,
            draws,
            capped,
            &style.pass_cap,
        )
    }

    /// Where `shown`'s labels come from.
    pub fn labels(&self, shown: &Shown) -> Vec<labels::Source<'_>> {
        shown
            .plan
            .labels
            .iter()
            .filter_map(|&(tile, square, cap)| {
                Some(labels::Source {
                    labels: &self.prepared(tile)?.1,
                    tile,
                    square,
                    cap,
                })
            })
            .collect()
    }

    fn prepared(&self, t: TileId) -> Option<&Prepared> {
        match self.cache.peek(t) {
            Some(TileData::Ready(p)) => Some(p),
            _ => None,
        }
    }

    /// A loaded tile's mesh, and about it.
    pub fn mesh(&self, t: TileId) -> Option<(&Arc<GpuMesh>, &TileInfo)> {
        self.prepared(t).map(|p| (&p.0, &p.2))
    }

    /// Why `t` could not be read, and whether it will be tried again.
    pub fn failure(&self, t: TileId) -> Option<&Failure> {
        match self.cache.peek(t) {
            Some(TileData::Failed(f)) => Some(f),
            _ => None,
        }
    }

    /// Changes whenever what a view can draw does.
    pub fn version(&self) -> u64 {
        self.cache.version
    }

    /// Tiles queued and tiles being read.
    pub fn pending(&self) -> (usize, usize) {
        self.loader.pending()
    }

    pub fn cached(&self) -> usize {
        self.cache.len()
    }

    pub fn bytes(&self) -> usize {
        self.cache.bytes()
    }

    pub fn budget(&self) -> usize {
        self.cache.budget
    }

    /// Ends the threads and waits for them, so nothing of the GPU's is left with them.
    pub fn close(self) {
        self.loader.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omp_core::schema::Schema;
    use omp_core::whitelist::{DEFAULT, Whitelist};
    use std::sync::Mutex;

    use crate::style::StyleFile;

    const WORLD: [f64; 4] = [0.0, 0.0, 1.0, 1.0];

    /// A pack of every tile, whose reads fail for the tiles in `bad`; and the reads made.
    #[derive(Clone, Default)]
    struct Stick {
        bad: Arc<Mutex<HashSet<TileId>>>,
        reads: Arc<Mutex<Vec<TileId>>>,
    }

    impl Stick {
        fn tiles(&self, delays: &'static [Duration]) -> MapTiles {
            let s = self.clone();
            MapTiles::new(
                WORLD,
                usize::MAX,
                delays,
                move |id| {
                    s.reads.lock().unwrap().push(id);
                    if s.bad.lock().unwrap().contains(&id) {
                        return Err(io::Error::other(format!("cannot read {id}")));
                    }
                    let t = Tile {
                        layers: Vec::new(),
                        bytes: 0,
                    };
                    Ok((Some(t), TileTiming::default()))
                },
                |_, _| {
                    let info = TileInfo {
                        features: 0,
                        vertices: 0,
                        bytes: 0,
                        failed: 0,
                    };
                    (Arc::new(GpuMesh::empty()), Arc::default(), info)
                },
                || {},
            )
        }

        fn reads_of(&self, t: TileId) -> usize {
            self.reads
                .lock()
                .unwrap()
                .iter()
                .filter(|&&r| r == t)
                .count()
        }
    }

    /// The built-in style, without capped layers so only the view's own tiles are read.
    fn style() -> Style {
        let schema = Schema::from_whitelist(&Whitelist::parse(DEFAULT).unwrap());
        let mut style = Style::compile(&StyleFile::builtin(), &schema).0;
        style.pass_cap = [None; _];
        style
    }

    /// A view inside tile 5/10/10, and that tile.
    fn view() -> (Camera, TileId) {
        let t = TileId::new(5, 10, 10);
        let mut cam = Camera::new(WORLD);
        cam.size = [40.0, 40.0];
        cam.zoom = 5.0;
        cam.center = [10.5 / 32.0, 10.5 / 32.0];
        (cam, t)
    }

    /// Views at `now` until nothing is on its way.
    fn settle(m: &mut MapTiles, cam: &Camera, style: &Style, now: Instant) -> Shown {
        let t0 = Instant::now();
        loop {
            // Every answer is in before the next view: one that comes between the two would
            // have its tile asked for again, which is harmless but counts as a read here.
            while m.pending() != (0, 0) {
                assert!(t0.elapsed() < Duration::from_secs(10), "never settles");
                std::thread::yield_now();
            }
            m.take(now, |_| {});
            let shown = m.view(cam, style, now);
            if shown.waiting == 0 && m.pending() == (0, 0) {
                // A tile asked for in this view may have been answered by now: only with
                // nothing more to take is the view the last.
                let mut more = false;
                m.take(now, |_| more = true);
                if !more {
                    return shown;
                }
            }
            assert!(t0.elapsed() < Duration::from_secs(10), "never settles");
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_failed_tile_is_drawn_from_its_parent_and_read_again() {
        let (stick, style) = (Stick::default(), style());
        let (cam, t) = view();
        let parent = t.parent().unwrap();
        stick.bad.lock().unwrap().insert(t);
        let mut m = stick.tiles(RETRY_WINDOW);
        let t0 = Instant::now();
        let shown = settle(&mut m, &cam, &style, t0);
        assert_eq!(shown.plan.draws, vec![(parent, Cover::Ancestor)]);
        assert_eq!(shown.plan.labels, vec![(parent, t, None)]);
        assert_eq!(shown.failed, vec![t]);
        assert_eq!(m.labels(&shown).len(), 1);
        assert!(m.stats.lasting_error.is_none());
        // Not before its time, however many frames are drawn.
        assert_eq!(m.retry_at(), Some(t0 + RETRY_WINDOW[0]));
        for _ in 0..5 {
            settle(&mut m, &cam, &style, t0 + Duration::from_secs(1));
        }
        assert_eq!(stick.reads_of(t), 1);
        // Then it is, and drawn itself; nothing is left to wake up for.
        stick.bad.lock().unwrap().clear();
        let version = m.version();
        let shown = settle(&mut m, &cam, &style, t0 + RETRY_WINDOW[0]);
        assert_eq!(shown.plan.draws, vec![(t, Cover::Exact)]);
        assert!(shown.failed.is_empty() && m.retry_at().is_none());
        assert_ne!(m.version(), version, "the last frame is not drawn again");
        assert_eq!(stick.reads_of(t), 2);
    }

    #[test]
    fn a_tile_that_keeps_failing_is_given_up() {
        let (stick, style) = (Stick::default(), style());
        let (cam, t) = view();
        stick.bad.lock().unwrap().insert(t);
        let mut m = stick.tiles(RETRY_WINDOW);
        let mut now = Instant::now();
        settle(&mut m, &cam, &style, now);
        for (i, &d) in RETRY_WINDOW.iter().enumerate() {
            assert_eq!(m.retry_at(), Some(now + d));
            now += d;
            settle(&mut m, &cam, &style, now);
            assert_eq!(stick.reads_of(t), i + 2);
            assert!(m.stats.lasting_error.is_some());
        }
        assert_eq!(m.retry_at(), None);
        now += Duration::from_secs(3600);
        let shown = settle(&mut m, &cam, &style, now);
        assert_eq!(stick.reads_of(t), 1 + RETRY_WINDOW.len());
        assert_eq!(shown.plan.draws[0].1, Cover::Ancestor);
    }

    #[test]
    fn a_failed_tile_out_of_view_does_not_wake_the_window() {
        let (stick, style) = (Stick::default(), style());
        let (mut cam, t) = view();
        stick.bad.lock().unwrap().insert(t);
        let mut m = stick.tiles(RETRY_WINDOW);
        let now = Instant::now();
        settle(&mut m, &cam, &style, now);
        // Next to it: the failed tile is in the margin.
        cam.center[0] += 1.0 / 32.0;
        settle(&mut m, &cam, &style, now);
        assert_eq!(m.retry_at(), None);
        settle(&mut m, &cam, &style, now + Duration::from_secs(60));
        assert_eq!(stick.reads_of(t), 1);
    }

    #[test]
    fn nothing_readable_is_a_hole_not_bare_land() {
        let (stick, style) = (Stick::default(), style());
        let (cam, t) = view();
        let mut at = Some(t);
        while let Some(a) = at {
            stick.bad.lock().unwrap().insert(a);
            at = a.parent();
        }
        let mut m = stick.tiles(&[]);
        let shown = settle(&mut m, &cam, &style, Instant::now());
        assert_eq!(shown.plan.draws, vec![(t, Cover::Missing)]);
        assert_eq!(shown.failed.len(), 6);
    }

    #[test]
    fn an_offscreen_map_waits_for_the_second_try() {
        const SOON: &[Duration] = &[Duration::from_millis(20)];
        let style = style();
        let (cam, t) = view();
        // For good: drawn from its parent, and reported.
        let stick = Stick::default();
        stick.bad.lock().unwrap().insert(t);
        let mut m = stick.tiles(SOON);
        let shown = m.load(&cam, &style);
        assert_eq!(
            shown.plan.draws,
            vec![(t.parent().unwrap(), Cover::Ancestor)]
        );
        assert_eq!(shown.failed, vec![t]);
        assert_eq!(m.failure(t).unwrap().error, "cannot read 5/10/10");
        assert_eq!(stick.reads_of(t), 2);
        m.close();
        // Once: drawn itself.
        let stick = Stick::default();
        stick.bad.lock().unwrap().insert(t);
        let mut m = stick.tiles(SOON);
        let heal = stick.clone();
        let healer = std::thread::spawn(move || {
            while heal.reads_of(t) == 0 {
                std::thread::yield_now();
            }
            heal.bad.lock().unwrap().clear();
        });
        let shown = m.load(&cam, &style);
        healer.join().unwrap();
        assert_eq!(shown.plan.draws, vec![(t, Cover::Exact)]);
        assert!(shown.failed.is_empty());
    }
}

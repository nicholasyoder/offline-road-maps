//! `omp-builder build`: cuts a PBF into a V4 tile pyramid and writes it as a pack with
//! `META`, `SCHM`, `TDIC`, `TDAT` and `TIDX` (see `docs/format.md`). [`run`] lists the
//! stages:
//!
//! 0. The time zones (`TZON`, phase 4 step 4.5), from timezone-boundary-builder's polygons
//!    ([`tz::read`]), first while memory is free.
//! 1. Admin areas (`SADM`, `SAPL`), so every place and POI can be given its chain of admin
//!    areas (for now only the coverage is reported).
//! 2. [`make_tiles`]: the whitelisted features ([`features::read`]: ways joined with their
//!    nodes, ring assembly, and the alternative names search wants) go to disk, cut into z6
//!    split tiles ([`Cells`]). Those are loaded and cut a few at a time, and append their V2
//!    payloads to one temp store.
//! 3. [`addresses_and_streets`]: the addresses of
//!    `--addresses` merged per state and province ([`merge`], step 2.4), then the street
//!    table (`SSTR`, `SGEO`), split where the postal town of its addresses changes, at
//!    admin 8 boundaries where it has none, and at the length cap. The merged addresses wait
//!    on disk while the table is built. Then they are placed
//!    on it and written as `ASTR`, `ASUF`, `AUNI`, `ALSE`, `ARNG` and `APCD`
//!    ([`store`]). The spatial grid (`SGRD`) lists the streets and unattached addresses in
//!    each z14 cell.
//! 4. [`search_index`] (`SENT`, `STWN`, `SFST`, `SPST`): its streets from the table before
//!    it is dropped, its places, POIs and labels from the tile stage, and its postcodes and the
//!    streets known only from their addresses from the merge.
//! 5. The car routing graph ([`graph::make`], step 3.1), its own PBF passes after the
//!    address and search stages have freed their memory and the finished sections are on
//!    disk; and its contraction hierarchy ([`ch::contract`], step 3.2), encoded as the
//!    routing sections ([`routing::sections`], step 3.3). The graph waits on disk meanwhile
//!    ([`routing::park`]), its segments named by the street table's way map; the hierarchy
//!    is made from a copy of its edges ([`ch::Arcs`]).
//! 6. [`write_pack`]: dictionaries trained once from the whole tile store, then tiles
//!    compressed and written in zoom, then Hilbert order, then the other sections, the
//!    routing ones last.
//!
//! The temporary files go away with the build, even one that is killed
//! ([`crate::spill::TempFile`]); a full disk is explained by [`explain_full_disk`].
//!
//! The PBF is read through one [`Pbf`], so each pass reads only the blobs of the element
//! types it needs. With `--reuse-stages`, the admin areas, the tiles, the address merge,
//! the routing graph and its hierarchy are saved in and reused from a cache ([`cache`]).
//!
//! `META`'s sources and settings are in [`meta`], and what `build` prints in [`report`].

mod cache;
pub mod inspect;
mod meta;
pub(crate) mod readers;
mod report;
mod route_readers;

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::Args;
use omp_core::meta::{self as pack_meta, Meta};
use omp_core::pack::{self, DEFAULT_CHUNK_CAPACITY, Info, Writer};
use omp_core::schema::{self, Schema};
use omp_core::tile::hilbert;
use omp_core::tiles::{FrameCompressor, LEVEL, TileWriter};
use omp_core::whitelist::Whitelist;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::{Xxh3, xxh3_128};

use crate::addr::postcodes::{self, Postcode};
use crate::addr::{self, Input, SourceOpts, merge, store};
use crate::admin::{self, Admin, encode as admin_encode};
use crate::fetch::regions::Subdivision;
use crate::mib;
use crate::pbf::{self, Pbf, features};
use crate::peak_rss_mib;
use crate::poly::Poly;
use crate::routing;
use crate::search::{self, AddressStreet, encode as search_encode};
use crate::spill::{self, Spill, TempFile};
use crate::street::encode::compress_blocks;
use crate::street::{self, encode as street_encode, grid};
use crate::tally::Report;
use crate::tiles::{self, Entry, Store, cells::Cells, dict, water};
use crate::{ch, graph, tz};
use cache::{Cache, Key};
use meta::Provenance;
use report::{ChainStats, Timer, ZoomTotals};

/// `TIDX`'s dictionary, in KiB: twice as much gains nothing, and small packs get one too.
const TIDX_DICT_KIB: usize = 16;

/// Bytes of temporary files at most, and of the finished pack, for a byte of the PBF; rounded
/// up from the builds measured (docs/dev/builder-memory-plan.md, M9).
const TEMP_PER_BYTE: f64 = 1.5;
const PACK_PER_BYTE: f64 = 0.8;

/// Tiles compressed in parallel before they are written in order.
const BATCH_TILES: usize = 16_384;

#[derive(Args)]
pub struct BuildArgs {
    /// OSM extract (.osm.pbf).
    input: PathBuf,

    /// Pack directory. Chunk files are named after it: `<out>/<dir name>.omp.000`, …
    #[arg(long)]
    out: PathBuf,

    /// Region name shown in the app [default: from the input file name, e.g. `Ohio`].
    #[arg(long)]
    name: Option<String>,

    /// Tag whitelist [default: the one built into omp-core].
    #[arg(long)]
    whitelist: Option<PathBuf>,

    /// osmdata.openstreetmap.de water polygons [default: <work dir>/inputs/osmdata/water-polygons-split-4326.zip].
    #[arg(long)]
    water: Option<PathBuf>,

    /// Build without the ocean. Otherwise missing water polygons are an error.
    #[arg(long, conflicts_with = "water")]
    no_water: bool,

    /// timezone-boundary-builder's zones, for `TZON` [default: <work dir>/inputs/tz/timezones-<release>.geojson.zip from `fetch`].
    #[arg(long)]
    tz: Option<PathBuf>,

    /// Build without time zones: trip times are then all in one zone. Otherwise missing
    /// polygons are an error.
    #[arg(long, conflicts_with = "tz")]
    no_tz: bool,

    /// Keep only the ocean pieces that meet this boundary (`.poly`), and only the addresses
    /// inside it. For a region cut from a bigger extract (`osmium extract -p`), give the same
    /// polygon as for the cut.
    #[arg(long)]
    clip_poly: Option<PathBuf>,

    /// Keep all ocean in the extract's bounding box, also outside `--clip-poly`, so that the
    /// map does not show land where the sea goes on.
    #[arg(long)]
    all_ocean: bool,

    /// The `fetch` manifest, for `META`'s sources [default: <work dir>/inputs/manifest.toml].
    #[arg(long)]
    manifest: Option<PathBuf>,

    /// Directory of state and province `.poly` files (`US-OH.poly`, `CA-QC.poly`, from `fetch
    /// --sources poly`), to split the route coverage report by [default: <work dir>/inputs/poly].
    #[arg(long)]
    route_regions: Option<PathBuf>,

    /// States or provinces whose addresses to merge, as ISO codes (`US-OH`, `CA-QC`), or
    /// `all` for every US state and Canadian province; none if not given. Needs their files
    /// from `fetch` and `<inputs>/poly/<ISO>.poly`.
    #[arg(long = "addresses")]
    addresses: Vec<String>,

    /// Address sources to read.
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "osm,openaddresses,nar,tiger"
    )]
    address_sources: Vec<Input>,

    /// Skip address files whose license name contains this text, ignoring case.
    #[arg(long)]
    exclude_license: Vec<String>,

    /// Also print the sizes of the address and `SENT` sections at 4 and 32 KiB blocks, and of
    /// the spatial grid at z13 and z15 (phase 2 steps 2.4–2.6); the pack is the same.
    #[arg(long, hide = true)]
    measure_blocks: bool,

    /// Reuse the admin areas, the merged addresses and the tiles of an earlier build
    /// with the same input and options, from `<temp>/cache/`, and save them there when there
    /// are none. For dev loops: the key does not cover the code, so bump a stage's version in
    /// `build/cache.rs` after changing what it outputs.
    #[arg(long)]
    reuse_stages: bool,

    /// Directory for the temporary tile store [default: <work dir>/tmp].
    #[arg(long)]
    temp: Option<PathBuf>,

    #[arg(long, default_value_t = LEVEL)]
    zstd_level: i32,

    /// Build time 0 and a pack ID derived from the contents, so the same inputs and options
    /// give a byte-identical pack.
    #[arg(long)]
    deterministic: bool,

    /// Payload bytes per chunk file (a multiple of 4096); for tests.
    #[arg(long, hide = true, default_value_t = DEFAULT_CHUNK_CAPACITY)]
    chunk_capacity: u64,
}

/// `ohio-261001.osm.pbf` → `Ohio`, `north-america-261001.osm.pbf` → `North America`.
fn region_name(input: &Path) -> String {
    let file = input.file_name().unwrap_or_default().to_string_lossy();
    let stem = file.split('.').next().unwrap_or_default();
    let stem = match stem.rsplit_once('-') {
        Some((head, date)) if date.len() == 6 && date.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => stem,
    };
    stem.split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What [`run`] works out from the arguments before it reads anything.
struct Setup {
    pbf: Pbf,
    wl: Whitelist,
    /// The region name shown in the app.
    name: String,
    /// The chunk files' name: `<file_name>.omp.000`, …
    file_name: String,
    staging: Staging,
    /// For spill files.
    temp: PathBuf,
    /// The tile store, a temporary file or part of the saved tiles.
    store_path: PathBuf,
    /// West, south, east, north, from the PBF header.
    bounds: [f64; 4],
    water: Option<PathBuf>,
    tz: Option<PathBuf>,
    clip: Option<Poly>,
    /// The ocean is kept outside `clip` too.
    all_ocean: bool,
    /// Regions the route coverage is reported by.
    regions: Vec<(String, Poly)>,
    addresses: merge::Options,
    provenance: Provenance,
    /// With `--reuse-stages`.
    stages: Option<Stages>,
}

/// The stage cache and the keys of the stages it holds.
struct Stages {
    cache: Cache,
    admin: Key,
    tiles: Key,
    addresses: Key,
    graph: Key,
    ch: Key,
}

impl Stages {
    fn new(args: &BuildArgs, temp: &Path, wl_text: &str, opts: &merge::Options) -> Result<Self> {
        let cache = Cache::new(temp, &args.input)?;
        let file = |p: &Option<PathBuf>| p.as_deref().map(cache::fingerprint).transpose();
        let admin = format!("{}", cache::ADMIN);
        let tiles = format!(
            "{admin} {}\n{:032x}\n{:?} {:?} {}",
            cache::TILES,
            xxh3_128(wl_text.as_bytes()),
            file(&args.water)?,
            file(&args.clip_poly)?,
            args.all_ocean,
        );
        let addresses = format!(
            "{admin} {}\n{:?}\n{:?} {:?} {} {} {} {:?}\n{}",
            cache::ADDRESSES,
            opts.subdivisions,
            opts.sources.sources,
            opts.sources.exclude_license,
            opts.inputs.display(),
            opts.attach_m,
            opts.dedup_m,
            file(&args.clip_poly)?,
            cache::fingerprint(&opts.inputs.join("manifest.toml"))?,
        );
        Ok(Stages {
            admin: cache.key("admin", &admin),
            tiles: cache.key("tiles", &tiles),
            addresses: cache.key("addresses", &addresses),
            graph: cache.key("graph", &cache::graph()),
            ch: cache.key("ch", &format!("{} {}", cache::graph(), cache::CH)),
            cache,
        })
    }

    /// The cache and the key `key` picks, with `--reuse-stages`.
    fn at(s: &Option<Stages>, key: impl Fn(&Stages) -> &Key) -> Option<(&Cache, &Key)> {
        s.as_ref().map(|s| (&s.cache, key(s)))
    }
}

impl Setup {
    /// The path of a spill file.
    fn spill(&self, what: &str) -> PathBuf {
        self.spills()(what)
    }

    /// [`Setup::spill`] on its own.
    fn spills(&self) -> impl Fn(&str) -> PathBuf + use<> {
        let (temp, name) = (self.temp.clone(), self.file_name.clone());
        move |what| temp.join(format!("{name}-{what}.spill"))
    }

    fn new(args: &BuildArgs, work_dir: &Path) -> Result<Self> {
        let wl_text = match &args.whitelist {
            Some(p) => {
                std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?
            }
            None => omp_core::whitelist::DEFAULT.to_owned(),
        };
        let wl = Whitelist::parse(&wl_text).context("parse whitelist")?;
        let name = args
            .name
            .clone()
            .unwrap_or_else(|| region_name(&args.input));
        let file_name = args
            .out
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .context("--out needs a directory name")?
            .to_owned();
        let temp = args.temp.clone().unwrap_or_else(|| work_dir.join("tmp"));
        std::fs::create_dir_all(&temp)?;
        std::fs::create_dir_all(&args.out)
            .with_context(|| format!("create {}", args.out.display()))?;
        restore_pack(&args.out, &file_name)?;
        let staging = staging_dir(&args.out)?;

        let water = args
            .water
            .clone()
            .unwrap_or_else(|| work_dir.join("inputs/osmdata/water-polygons-split-4326.zip"));
        let water = needed(water, args.no_water, "water", "the ocean")?;
        let manifest_path = args
            .manifest
            .clone()
            .unwrap_or_else(|| work_dir.join("inputs/manifest.toml"));
        let mut provenance = Provenance::load(&manifest_path, &args.input, water.as_deref())?;
        let tz = args.tz.clone().unwrap_or_else(|| {
            provenance
                .dir
                .join(crate::fetch::tz_path(crate::fetch::TZ_RELEASE))
        });
        let tz = needed(tz, args.no_tz, "tz", "time zones")?;
        if let Some(tz) = &tz {
            provenance.add_input(tz, "tz")?;
        }
        let bounds = pbf::header_bounds(&args.input)?
            .context("the PBF header has no bounding box; the pack needs one")?;
        let clip = args.clip_poly.as_deref().map(Poly::read).transpose()?;
        let addresses = merge::Options {
            subdivisions: Subdivision::parse_list(&args.addresses)?,
            sources: SourceOpts {
                sources: args.address_sources.clone(),
                exclude_license: args.exclude_license.clone(),
            },
            inputs: provenance.dir.clone(),
            attach_m: merge::ATTACH_M,
            dedup_m: merge::DEDUP_M,
            clip: args.clip_poly.as_deref().map(Poly::read).transpose()?,
        };
        let regions = load_regions(
            &args
                .route_regions
                .clone()
                .unwrap_or_else(|| work_dir.join("inputs/poly")),
        )?;
        // The first to read the disk: the others below would compete with it.
        let mut check = provenance.check_of(&args.input);
        let pbf = Pbf::open_with(&args.input, |bytes| {
            if let Some(c) = &mut check {
                c.update(bytes);
            }
        })?;
        check.map_or(Ok(()), meta::Check::finish)?;
        provenance.start_hashing();
        let stages = match args.reuse_stages {
            true => Some(Stages::new(args, &temp, &wl_text, &addresses)?),
            false => None,
        };
        let store_path = match &stages {
            Some(s) => s.cache.file(&s.tiles, "v2"),
            None => temp.join(format!("{file_name}-build.v2")),
        };
        Ok(Self {
            pbf,
            wl,
            name,
            store_path,
            file_name,
            staging,
            temp,
            bounds,
            water,
            tz,
            clip,
            all_ocean: args.all_ocean,
            regions,
            addresses,
            provenance,
            stages,
        })
    }
}

pub fn run(args: BuildArgs, work_dir: &Path) -> Result<()> {
    let input = args.input.clone();
    build(args, work_dir).map_err(|e| explain_full_disk(e, &input))
}

/// The input at `path`, none if it is `left_out` (`--no-<source>`), or an error if there is no
/// such file: a pack without `what` looks finished, and is found out much later.
fn needed(path: PathBuf, left_out: bool, source: &str, what: &str) -> Result<Option<PathBuf>> {
    if left_out {
        eprintln!("  {what} left out (--no-{source})");
        return Ok(None);
    }
    if !path.is_file() {
        bail!(
            "{} is missing: get it with `fetch --region <region> --sources {source}`, or build a \
             map without {what} with `--no-{source}`",
            path.display()
        );
    }
    Ok(Some(path))
}

/// Says how much space a build of `input` takes, if `e` is that a disk is full.
fn explain_full_disk(e: anyhow::Error, input: &Path) -> anyhow::Error {
    let full = e.chain().any(|c| {
        c.downcast_ref::<io::Error>()
            .is_some_and(|e| matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded))
    });
    if !full {
        return e;
    }
    let bytes = std::fs::metadata(input).map_or(0, |m| m.len());
    let need = |per_byte: f64| match mib((bytes as f64 * per_byte) as u64).ceil() {
        m if m < 1024.0 => format!("{m} MiB"),
        m => format!("{:.0} GiB", (m / 1024.0).ceil()),
    };
    e.context(format!(
        "the disk is full. For this extract, keep about {} free for temporary files \
         (`--temp`), and {} for the finished map (`--out`)",
        need(TEMP_PER_BYTE),
        need(PACK_PER_BYTE)
    ))
}

fn build(args: BuildArgs, work_dir: &Path) -> Result<()> {
    let start = Instant::now();
    let mut setup = Setup::new(&args, work_dir)?;
    eprintln!("build {}: {}", setup.name, args.input.display());
    let mut t = Timer::new();
    // First, while memory is free: the GeoJSON is a few hundred MiB parsed.
    let tzon = match &setup.tz {
        Some(z) => Some(tz::section(&tz::read(
            z,
            setup.bounds,
            setup.clip.as_ref(),
        )?)?),
        None => None,
    };
    t.stage("time zones");
    setup.provenance.check_hashing()?;
    let admin = admin::load_from(|| {
        cache::stage(Stages::at(&setup.stages, |s| &s.admin), || {
            admin::read::read(&setup.pbf)
        })
    })?;
    t.stage("admin");
    setup.provenance.check_hashing()?;
    if let Some(s) = &setup.stages
        && !setup.store_path.exists()
    {
        s.cache.forget(&s.tiles);
    }
    let mut store = None;
    let tiles = cache::stage(Stages::at(&setup.stages, |s| &s.tiles), || {
        let (tiles, file) = make_tiles(&setup, &admin, &mut t)?;
        store = Some(file);
        Ok(tiles)
    })?;
    let store = match store {
        Some(file) => file,
        None => TempFile::open(&setup.store_path)?,
    };
    let mut report = Report::default();
    report.add("admin/areas", &admin.stats.areas);
    report.append(&tiles.report);
    report.append(&tiles.collected.report(&setup.wl));
    setup.provenance.check_hashing()?;
    // Out of the way of the later stages.
    let entries = Spill::write(&setup.spill("entries"), tiles.entries)?;
    let mut search = search::Builder::new();
    let mut streets = addresses_and_streets(&args, &setup, &admin, &mut search, &mut t)?;
    report.append(&streets.report);
    if let Some(a) = &streets.addresses {
        setup.provenance.add_files(&a.files)?;
        setup.provenance.start_hashing();
    }
    let (search_sections, search_sizes) = search_index(
        &args,
        &setup,
        &admin,
        search,
        tiles.collected,
        &mut streets,
        &mut t,
    )?;
    // Out of the way of the routing stages: the finished sections and the ways' streets.
    let way_streets = std::mem::take(&mut streets.way_streets.0);
    let way_streets = Spill::write(&setup.spill("way-streets"), way_streets)?;
    let postcodes = streets.postcodes.len();
    let (sadm, sapl, admin_sizes) = admin_encode::sections(&admin)?;
    drop(admin);
    let (sstr, sgeo, street_sizes) = streets.sections;
    let mut list = vec![
        (admin_encode::SADM, sadm),
        (admin_encode::SAPL, sapl),
        (street_encode::SSTR, sstr),
        (street_encode::SGEO, sgeo),
        (grid::SGRD, streets.sgrd),
    ];
    let tz_sizes = tzon.map(|(bytes, sizes)| {
        list.push((tz::TZON, bytes));
        sizes
    });
    list.extend(search_sections.list());
    let addresses = streets.addresses.map(|a| {
        list.extend(a.sections.list());
        (a.sizes, a.rows)
    });
    let sections = list
        .into_iter()
        .map(|(id, bytes)| {
            let path = setup.spill(&String::from_utf8_lossy(&id).to_lowercase());
            let mut spill = Spill::create(&path, 1 << 20)?;
            spill.push(&bytes)?;
            Ok((id, spill))
        })
        .collect::<Result<Vec<_>>>()?;
    t.stage("sections parked");
    setup.provenance.check_hashing()?;
    let spill = setup.spills();
    let routing = cache::stage(Stages::at(&setup.stages, |s| &s.graph), || {
        graph::make(&setup.pbf, 0, &spill)
    })?;
    graph::print_stats(&routing.stats);
    report.append(&routing.stats.report());
    t.stage("routing graph");
    setup.provenance.check_hashing()?;
    let (csr, parked) = routing::park(routing, &street::WayStreets(way_streets.read()?), &spill)?;
    t.stage("routing segments");
    let hierarchy = cache::stage(Stages::at(&setup.stages, |s| &s.ch), || {
        let params = ch::Params::default();
        let arcs = ch::Arcs::new(&csr, &params);
        drop(csr);
        ch::contract(arcs, &params, &spill)
    })?;
    ch::print_stats(&hierarchy.stats);
    t.stage("routing CH");
    setup.provenance.check_hashing()?;
    let params = routing::Params::default();
    let (route_sections, route_sizes, _) = routing::sections(parked, hierarchy, &params, &spill)?;
    routing::print_sizes(&route_sizes);
    t.stage("routing sections");
    setup.provenance.finish_hashing()?;
    let build_time = match args.deterministic {
        true => 0,
        false => jiff::Timestamp::now().as_second(),
    };
    let meta = meta::meta(
        &setup.name,
        setup.bounds,
        build_time,
        std::mem::take(&mut setup.provenance.sources),
        &meta::Settings {
            wl: &setup.wl,
            zstd_level: args.zstd_level,
            postcodes,
            addresses: addresses.as_ref().map(|(sizes, rows)| (sizes, &rows[..])),
            exclude_license: &args.exclude_license,
            input: &args.input,
            water: setup.water.as_deref(),
            clip_poly: args.clip_poly.as_deref(),
            all_ocean: args.all_ocean,
            tz: setup.tz.as_deref(),
        },
    );
    let written = write_pack(
        &args,
        &setup,
        (store, entries.read()?),
        meta,
        sections,
        &route_sections,
        &mut t,
    )?;
    drop(route_sections);
    let report_path = args.out.join(format!("{}.report.toml", setup.file_name));
    let last = Report::load(&report_path);
    report.save(&report_path)?;

    report::print_zooms(&written.zooms);
    report::print_left_out(&tiles.cut, &setup.wl);
    eprintln!(
        "  admin: {} areas, SADM {:.2} MiB, SAPL {:.2} MiB ({} blocks)",
        admin_sizes.areas,
        mib(admin_sizes.sadm),
        mib(admin_sizes.sapl),
        admin_sizes.sapl_blocks
    );
    if let Some(s) = &tz_sizes {
        eprintln!(
            "  time zones: {} zones, {} vertices, TZON {:.2} MiB",
            s.zones,
            s.vertices,
            mib(s.bytes as u64)
        );
    }
    tiles.chains.print();
    street::print_sizes(&street_sizes);
    routing::print_sizes(&route_sizes);
    report::print_search_sizes(&search_sizes);
    if let Some((s, _)) = &addresses {
        report::print_address_sizes(s);
    }
    report.print(last.as_ref());
    eprintln!(
        "wrote {} in {} chunk(s), {:.1} MiB (tiles {} B, TIDX {} B, TDIC {} dictionaries); \
         {:.0} s, peak RSS {:.0} MiB, temp files {:.1} MiB",
        args.out
            .join(format!("{}.omp.000", setup.file_name))
            .display(),
        written.chunks,
        mib(written.bytes),
        written.tdat,
        written.tidx,
        written.dictionaries,
        start.elapsed().as_secs_f64(),
        peak_rss_mib(),
        mib(spill::on_disk().1)
    );
    Ok(())
}

/// What the tile stage leaves for the later ones.
#[derive(Serialize, Deserialize)]
struct Tiles {
    /// The tile store's entries, sorted, and its size.
    entries: Vec<Entry>,
    store_bytes: u64,
    cut: tiles::Stats,
    chains: ChainStats,
    collected: search::Collector,
    report: Report,
}

/// Reads the features and the ocean polygons to disk, cut into cells, then cuts the tiles from
/// them into the store, which is returned too.
fn make_tiles(setup: &Setup, admin: &Admin, t: &mut Timer) -> Result<(Tiles, TempFile)> {
    let wl = &setup.wl;
    let mut collected = search::Collector::new(wl);
    let mut chains = ChainStats::default();
    let keep_tags = collected.keep_tags();
    let mut cells = Cells::create(&setup.spill("cells"), wl, keep_tags.layers.clone())?;
    let spill = |what: &str| setup.spill(what);
    let (bbox, routes, mut report) =
        features::read(&setup.pbf, wl, &cells, &setup.regions, &keep_tags, &spill)?;
    t.stage("read");
    report::print_routes(&routes);
    if let (Some(zip), Some(bbox)) = (&setup.water, bbox) {
        let layer = wl.layer_index("water").context("no water layer")?;
        let class = wl.layers[layer]
            .classes
            .iter()
            .position(|c| c.external && c.name == "ocean")
            .context("no external ocean class in the water layer")?;
        let clip = setup.clip.as_ref().filter(|_| !setup.all_ocean);
        let (ocean, read) = water::read(zip, bbox, clip, layer as u8, class as u16)?;
        report.add("map/ocean", &read);
        ocean
            .par_chunks(256)
            .try_for_each(|part| cells.add(part, &HashMap::new()))?;
        drop(ocean);
        t.stage("water");
    }
    let mut store = Store::new(match setup.stages {
        Some(_) => TempFile::create_named(&setup.store_path)?,
        None => TempFile::create(&setup.store_path)?,
    });
    let cut = tiles::cut_pyramid(&mut cells, wl, &mut store)?;
    let (mut store, entries, store_bytes) = store.finish()?;
    if setup.stages.is_some() {
        // The saved stage must not outlive a power cut that its store did not.
        store.file().sync_all()?;
        store.keep();
    }
    cells.points(|features, kept| {
        chains.add(&features, wl, admin);
        collected.add(&features, &kept);
    })?;
    drop(cells);
    t.stage("tiles");
    let tiles = Tiles {
        entries,
        store_bytes,
        cut,
        chains,
        collected,
        report,
    };
    Ok((tiles, store))
}

/// The street table's sections and the spatial grid, the address sections if any, and what
/// search needs from the merge.
struct Streets {
    sections: (Vec<u8>, Vec<u8>, street_encode::Sizes),
    sgrd: Vec<u8>,
    /// The street of each piece of each way, to name the routing segments.
    way_streets: street::WayStreets,
    addresses: Option<Addresses>,
    postcodes: Vec<Postcode>,
    address_streets: Vec<AddressStreet>,
    report: Report,
}

struct Addresses {
    sections: store::Sections,
    sizes: store::Sizes,
    rows: Vec<merge::SubRow>,
    /// Manifest paths of the address files read.
    files: Vec<String>,
}

/// Merges the addresses, if any, builds the street table with their postal towns, adds its
/// streets to `search`, and places the addresses on it. The table and the merge are freed
/// before returning.
fn addresses_and_streets(
    args: &BuildArgs,
    setup: &Setup,
    admin: &Admin,
    search: &mut search::Builder,
    t: &mut Timer,
) -> Result<Streets> {
    // The merge's lists stay on disk, beside the rest of a saved stage if it is to be saved.
    let path = |what: &str| match &setup.stages {
        Some(s) => s.cache.file(&s.addresses, what),
        None => setup.spill(what),
    };
    let (ways, merged, mut report) =
        cache::stage(Stages::at(&setup.stages, |s| &s.addresses), || {
            let spill = |what: &str| setup.spill(what);
            if setup.addresses.subdivisions.is_empty() {
                let (ways, report) = addr::osm::read_streets(&setup.pbf, &spill)?;
                return Ok((ways, None, report));
            }
            let osm = merge::read_osm(&setup.addresses, &setup.pbf, &spill)?;
            t.stage("addresses read");
            let (mut m, ways) =
                merge::merge(&setup.addresses, admin, osm, &path, setup.stages.is_some())?;
            if setup.stages.is_some() {
                m.keep();
            }
            eprintln!("  addresses: {:.0} MiB on disk", mib(m.bytes()));
            t.stage("addresses merged");
            let report = std::mem::take(&mut m.report);
            Ok((ways, Some(m), report))
        })?;
    let loose = match &merged {
        Some(m) => m
            .unattached
            .map(|chunk| chunk.iter().map(|u| u.p).collect::<Vec<_>>())?
            .concat(),
        None => Vec::new(),
    };
    let votes = merged.as_ref().map(|m| (&m.votes, &m.cities.names));
    let table = street::Table::build(ways, admin, votes)?;
    let way_streets = table.way_streets();
    street::print_stats(&table.stats);
    report.add("streets/postal towns", &table.stats.towns);
    search.add_streets(&table, admin);
    let (sgrd, sizes) = grid::section(&table, &loose, omp_core::grid::ZOOM, grid::BLOCK)?;
    grid::print_sizes(&sizes);
    if args.measure_blocks {
        for z in [13, 15] {
            grid::print_sizes(&grid::section(&table, &loose, z, grid::BLOCK)?.1);
        }
    }
    drop(loose);
    let sections = street_encode::sections(&table, street_encode::BLOCK)?;
    t.stage("streets");

    let Some(mut m) = merged else {
        drop(table);
        t.stage("addresses");
        return Ok(Streets {
            sections,
            sgrd,
            way_streets,
            addresses: None,
            postcodes: Vec::new(),
            address_streets: Vec::new(),
            report,
        });
    };
    let unattached = m.unattached.to_vec()?;
    let (inp, dropped) =
        store::place(&table, &unattached, &m, &setup.spill("placed"), &mut report)?;
    // The table is not needed once they are placed.
    drop(table);
    let (secs, mut sizes) = store::sections(&inp, store::BLOCK)?;
    sizes.ranges_dropped = dropped;
    report::print_address_sizes(&sizes);
    if args.measure_blocks {
        for kib in [4, 32] {
            report::print_address_sizes(&store::sections(&inp, kib << 10)?.1);
        }
    }
    drop(inp);
    let address_streets = merge::address_streets(&m, &unattached, admin);
    drop(unattached);
    let postcodes = postcodes::combine(m.postcodes.to_vec()?);
    report::print_address_rows(&m.rows, &address_streets, postcodes.len());
    let addresses = Addresses {
        sections: secs,
        sizes,
        rows: std::mem::take(&mut m.rows),
        files: std::mem::take(&mut m.files),
    };
    drop(m);
    t.stage("addresses");
    Ok(Streets {
        sections,
        sgrd,
        way_streets,
        addresses: Some(addresses),
        postcodes,
        address_streets,
        report,
    })
}

/// The search sections, from the streets added to `search`, the features `collected` from
/// the tile stage, and the postcodes and address-only streets of `streets` (which it frees).
fn search_index(
    args: &BuildArgs,
    setup: &Setup,
    admin: &Admin,
    search: search::Builder,
    collected: search::Collector,
    streets: &mut Streets,
    t: &mut Timer,
) -> Result<(search_encode::Sections, search_encode::Sizes)> {
    let address_streets = std::mem::take(&mut streets.address_streets);
    let index = search.finish(
        admin,
        &setup.wl,
        collected,
        &streets.postcodes,
        &address_streets,
    )?;
    drop(address_streets);
    search::print_stats(&index.stats);
    let (sections, sizes) = search_encode::sections(&index, search_encode::BLOCK)?;
    report::print_search_sizes(&sizes);
    if args.measure_blocks {
        for kib in [4, 32] {
            report::print_search_sizes(&search_encode::sections(&index, kib << 10)?.1);
        }
    }
    drop(index);
    t.stage("search");
    Ok((sections, sizes))
}

/// What [`write_pack`] wrote.
struct Written {
    chunks: usize,
    bytes: u64,
    zooms: Vec<ZoomTotals>,
    tdat: u64,
    tidx: u64,
    dictionaries: usize,
}

/// Trains the dictionaries on the tile store, then writes `META`, `SCHM`, the tiles,
/// `sections` and the routing sections into the staging directory, and moves the finished
/// pack into `--out`.
fn write_pack(
    args: &BuildArgs,
    setup: &Setup,
    (store, mut entries): (TempFile, Vec<Entry>),
    mut meta: Meta,
    sections: Vec<([u8; 4], Spill<u8>)>,
    route_sections: &routing::Sections,
    t: &mut Timer,
) -> Result<Written> {
    let dicts = dict::train(store.file(), &entries)?;
    t.stage("dictionaries");

    meta.home = home(&entries, &setup.wl);
    let mut w = Writer::create(&setup.staging.0, &setup.file_name, args.chunk_capacity)?;
    let mut written = vec![
        w.section(pack_meta::ID, &meta.encode()?)?,
        w.section(schema::ID, &Schema::from_whitelist(&setup.wl).encode()?)?,
    ];

    // Zoom, then Hilbert order; layers in order within a tile.
    entries.par_sort_unstable_by_key(|e| (e.z, hilbert(e.z, e.x, e.y), e.layer));
    let tiles: Vec<Range<usize>> = {
        let mut v = Vec::new();
        let mut at = 0;
        for g in entries.chunk_by(|a, b| (a.z, a.x, a.y) == (b.z, b.x, b.y)) {
            v.push(at..at + g.len());
            at += g.len();
        }
        v
    };
    let pool: Mutex<Vec<FrameCompressor>> = Mutex::new(Vec::new());
    let mut zooms = vec![ZoomTotals::default(); tiles::MAX_ZOOM as usize + 1];
    let mut tw = TileWriter::begin(&mut w, &dicts)?;
    for batch in tiles.chunks(BATCH_TILES) {
        let framed: Vec<Vec<(u8, Vec<u8>)>> = batch
            .par_iter()
            .map_init(
                || Pooled {
                    pool: &pool,
                    fc: pool.lock().unwrap().pop(),
                },
                |p, r| -> Result<Vec<(u8, Vec<u8>)>> {
                    if p.fc.is_none() {
                        p.fc = Some(FrameCompressor::new(&dicts, args.zstd_level)?);
                    }
                    let fc = p.fc.as_mut().unwrap();
                    entries[r.clone()]
                        .iter()
                        .map(|e: &Entry| {
                            let raw = dict::read(store.file(), e)?;
                            Ok((e.layer, fc.compress(e.layer, e.z, &raw)?))
                        })
                        .collect()
                },
            )
            .collect::<Result<_>>()?;
        for (r, frames) in batch.iter().zip(&framed) {
            let e = &entries[r.start];
            let refs: Vec<(u8, &[u8])> = frames.iter().map(|(l, f)| (*l, &f[..])).collect();
            tw.add(e.z, e.x, e.y, &refs)?;
            let zt = &mut zooms[e.z as usize];
            zt.tiles += 1;
            zt.frames += frames.len() as u64;
            zt.raw += entries[r.clone()]
                .iter()
                .map(|e| u64::from(e.len))
                .sum::<u64>();
            zt.bytes += frames.iter().map(|(_, f)| f.len() as u64).sum::<u64>();
        }
    }
    let (tdat, tidx) = tw.finish(|blocks| {
        let blocks = blocks.into_iter().map(|b| (0, b)).collect();
        let (frames, dict) =
            compress_blocks(blocks, TIDX_DICT_KIB).map_err(std::io::Error::other)?;
        Ok((frames.into_iter().map(|(_, b)| b).collect(), dict))
    })?;
    written.extend([tdat, tidx]);
    for (id, bytes) in sections {
        written.push(w.section(id, &bytes.read()?)?);
    }
    written.extend(route_sections.write(&mut w)?);
    drop(store);
    t.stage("compress");

    let pack_id = match args.deterministic {
        true => {
            let mut h = Xxh3::new();
            for s in &written {
                h.update(&s.id);
                h.update(&s.checksum.to_le_bytes());
            }
            h.digest128()
        }
        false => {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let seed = format!("{nanos} {} {}", std::process::id(), args.out.display());
            xxh3_128(seed.as_bytes())
        }
    };
    let e7 = |d: f64| (d * 1e7).round() as i32;
    let info = Info {
        pack_id: pack_id.to_le_bytes(),
        bbox: setup.bounds.map(e7),
        build_time: meta.build_time,
        name: setup.name.clone(),
        snapshot: setup.provenance.snapshot.clone(),
    };
    let paths = w.finish(&info)?;
    let paths = replace_pack(&setup.staging.0, &args.out, &setup.file_name, &paths)?;
    t.stage("write");
    let bytes = paths
        .iter()
        .map(|p| std::fs::metadata(p).map(|m| m.len()))
        .sum::<std::io::Result<u64>>()?;
    Ok(Written {
        chunks: paths.len(),
        bytes,
        zooms,
        tdat: tdat.len,
        tidx: tidx.len,
        dictionaries: dicts.0.values().filter(|d| !d.is_empty()).count(),
    })
}

/// The rectangle (west, south, east, north) that holds all but the outermost 0.5% of the
/// roads on each side, by the size of their tiles. A side where that cuts little off, a
/// twentieth of the whole, stays where the roads end.
fn home(entries: &[Entry], wl: &Whitelist) -> Option<[f64; 4]> {
    let roads = wl.layer_index("roads")? as u8;
    let n = 1usize << tiles::MAX_ZOOM;
    let (mut cols, mut rows) = (vec![0u64; n], vec![0u64; n]);
    for e in entries {
        if e.z == tiles::MAX_ZOOM && e.layer == roads {
            cols[e.x as usize] += u64::from(e.len);
            rows[e.y as usize] += u64::from(e.len);
        }
    }
    /// The first and last tile of `sums` to show, as a range.
    fn span(sums: &[u64]) -> Option<(usize, usize)> {
        let (lo, hi) = (
            sums.iter().position(|&v| v > 0)?,
            sums.iter().rposition(|&v| v > 0)?,
        );
        let cut = sums.iter().sum::<u64>() / 200;
        let inner = |tiles: &mut dyn Iterator<Item = usize>| {
            let mut sum = 0;
            for i in tiles {
                sum += sums[i];
                if sum > cut {
                    return Some(i);
                }
            }
            None
        };
        let little = (hi + 1 - lo) / 20;
        let a = inner(&mut (lo..=hi)).filter(|a| a - lo > little);
        let b = inner(&mut (lo..=hi).rev()).filter(|b| hi - b > little);
        Some((a.unwrap_or(lo), b.unwrap_or(hi) + 1))
    }
    let ((x0, x1), (y0, y1)) = (span(&cols)?, span(&rows)?);
    let at =
        |x: usize, y: usize| omp_core::geo::unit_to_lonlat([x, y].map(|v| v as f64 / n as f64));
    let ([w, north], [e, s]) = (at(x0, y0), at(x1, y1));
    Some([w, s, e, north])
}

/// Returns a [`FrameCompressor`] to its pool when a rayon split is done with it.
struct Pooled<'a> {
    pool: &'a Mutex<Vec<FrameCompressor>>,
    fc: Option<FrameCompressor>,
}

impl Drop for Pooled<'_> {
    fn drop(&mut self) {
        if let Some(fc) = self.fc.take() {
            self.pool.lock().unwrap().push(fc);
        }
    }
}

/// The `XX-YY.poly` files in `dir`, sorted by name; none if `dir` does not exist.
fn load_regions(dir: &Path) -> Result<Vec<(String, Poly)>> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    let mut paths: Vec<(String, PathBuf)> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter_map(|p| {
            let stem = p.file_name()?.to_str()?.strip_suffix(".poly")?.to_owned();
            let b = stem.as_bytes();
            let code = b.len() == 5
                && b[2] == b'-'
                && b[..2].iter().chain(&b[3..]).all(u8::is_ascii_uppercase);
            code.then_some((stem, p))
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|(name, p)| Ok((name, Poly::read(&p)?)))
        .collect()
}

/// `<out>/.building`, emptied: the new pack is written there and moved into `<out>` only
/// once it is complete, so a build that fails leaves the old pack as it was. What a killed
/// build leaves is cleared here, by the next one.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn staging_dir(out: &Path) -> Result<Staging> {
    let dir = out.join(".building");
    match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("clear {}", dir.display()));
        }
        _ => {}
    }
    std::fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(Staging(dir))
}

/// What the old pack's chunks end in while the new ones are moved in.
const OLD: &str = ".old";

/// The chunks of the pack `name` in `out` with `end` after their number.
fn chunks(out: &Path, name: &str, end: &str) -> Result<Vec<PathBuf>> {
    let prefix = format!("{name}.omp.");
    let mut found = Vec::new();
    for e in std::fs::read_dir(out)? {
        let e = e?;
        let file = e.file_name();
        let number = file
            .to_str()
            .and_then(|f| f.strip_prefix(&prefix)?.strip_suffix(end));
        if number.is_some_and(|n| n.len() == 3 && n.bytes().all(|b| b.is_ascii_digit())) {
            found.push(e.path());
        }
    }
    Ok(found)
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    std::fs::rename(from, to)
        .with_context(|| format!("move {} to {}", from.display(), to.display()))
}

/// Puts the old pack back if a build was killed while [`replace_pack`] was at it, which a
/// chunk set aside tells.
fn restore_pack(out: &Path, name: &str) -> Result<()> {
    let old = chunks(out, name, OLD)?;
    // The first chunk is the first to be set aside, and the first to be deleted when the new
    // pack is in place: the others without it are only left over.
    let first = out.join(format!("{name}.omp.000{OLD}"));
    if !old.contains(&first) {
        for p in old {
            std::fs::remove_file(p)?;
        }
        return Ok(());
    }
    // With a first chunk in place beside it, those in place are of the new pack; without one,
    // of the old, not yet set aside.
    if out.join(format!("{name}.omp.000")).exists() {
        for p in chunks(out, name, "")? {
            std::fs::remove_file(p)?;
        }
    }
    eprintln!("  putting back the old pack: the build replacing it was stopped");
    for p in old {
        rename(&p, &p.with_extension(""))?;
    }
    Ok(())
}

/// Moves the finished chunks `new` from `staging` into `out`, and deletes the old pack's.
/// Those are set aside until the new ones are in place, so there is always one whole pack
/// ([`restore_pack`]). Returns the chunks' new paths.
fn replace_pack(staging: &Path, out: &Path, name: &str, new: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let moved = move_chunks(out, name, new);
    if moved.is_err() {
        restore_pack(out, name)?;
    }
    let moved = moved?;
    std::fs::remove_dir(staging).with_context(|| format!("remove {}", staging.display()))?;
    Ok(moved)
}

fn move_chunks(out: &Path, name: &str, new: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut old = chunks(out, name, "")?;
    old.sort();
    let aside = |p: &PathBuf| {
        let mut s = p.clone().into_os_string();
        s.push(OLD);
        PathBuf::from(s)
    };
    for p in &old {
        rename(p, &aside(p))?;
    }
    let mut moved = Vec::with_capacity(new.len());
    for p in new {
        let to = out.join(p.file_name().context("chunk without a file name")?);
        rename(p, &to)?;
        moved.push(to);
    }
    for p in &old {
        std::fs::remove_file(aside(p))?;
    }
    Ok(moved)
}

/// The first chunk of the pack at `path`: the `.omp.000` file itself, or the only one in a
/// directory.
pub fn first_chunk(path: &Path) -> Result<PathBuf> {
    if !path.is_dir() {
        return Ok(path.to_owned());
    }
    let mut found = pack::first_chunks(path);
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!("no .omp.000 file in {}", path.display()),
        _ => bail!(
            "{} holds several packs; name one of the .omp.000 files",
            path.display()
        ),
    }
}

/// A one-chunk pack of `sections` in `dir`, opened, for tests of the app's readers against
/// the builder's encoders.
#[cfg(test)]
pub fn test_pack(dir: &Path, sections: &[([u8; 4], &[u8])]) -> std::sync::Arc<pack::Pack> {
    let mut w = Writer::create(dir, "t", DEFAULT_CHUNK_CAPACITY).unwrap();
    for (id, b) in sections {
        w.section(*id, b).unwrap();
    }
    let info = Info {
        pack_id: [1; 16],
        bbox: [0; 4],
        build_time: 0,
        name: "Test".into(),
        snapshot: String::new(),
    };
    let paths = w.finish(&info).unwrap();
    std::sync::Arc::new(pack::Pack::open(&paths[0]).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_leaves_out_far_corners_only() {
        let wl = Whitelist::parse(omp_core::whitelist::DEFAULT).unwrap();
        let roads = wl.layer_index("roads").unwrap() as u8;
        let entry = |x, y, len| Entry {
            z: tiles::MAX_ZOOM,
            x,
            y,
            layer: roads,
            offset: 0,
            len,
        };
        assert_eq!(home(&[], &wl), None);
        // Even roads over a square: all of it.
        let mut v: Vec<Entry> = (0..100)
            .flat_map(|x| (0..100).map(move |y| (x, y)))
            .map(|(x, y)| entry(4000 + x, 6000 + y, 100))
            .collect();
        let whole = home(&v, &wl).unwrap();
        let world = |b: [f64; 4]| {
            let [x0, y0] = omp_core::geo::lonlat_to_unit(b[0], b[3]);
            let [x1, y1] = omp_core::geo::lonlat_to_unit(b[2], b[1]);
            [x0, y0, x1, y1].map(|v| (v * 16384.0).round() as i32)
        };
        assert_eq!(world(whole), [4000, 6000, 4100, 6100]);
        // An island on the other side of 180° changes nothing.
        v.push(entry(16000, 6050, 100));
        assert_eq!(world(home(&v, &wl).unwrap()), [4000, 6000, 4100, 6100]);
    }

    #[test]
    fn a_failed_build_keeps_the_old_pack() {
        let out = tempfile::tempdir().unwrap();
        let out = out.path();
        let build = |chunks: usize| {
            let staging = staging_dir(out).unwrap();
            let mut w = Writer::create(&staging.0, "p", pack::PAGE).unwrap();
            for i in 0..chunks {
                w.section([b'A', b'B', b'C', b'0' + i as u8], &[i as u8; 4000])
                    .unwrap();
            }
            let info = Info {
                pack_id: [chunks as u8; 16],
                bbox: [0; 4],
                build_time: 0,
                name: "P".into(),
                snapshot: String::new(),
            };
            (staging, w.finish(&info).unwrap())
        };
        let open = || pack::Pack::open(&out.join("p.omp.000")).unwrap();

        let (staging, paths) = build(3);
        replace_pack(&staging.0, out, "p", &paths).unwrap();
        assert_eq!(open().chunks(), 4);

        // A build that fails before `replace_pack` leaves the old pack openable, and nothing
        // else...
        drop(build(1));
        assert!(!out.join(".building").exists());
        assert_eq!(open().info.pack_id, [3; 16]);

        // ...and the next one clears what a killed one left, and the old pack's extra chunks.
        std::fs::create_dir(out.join(".building")).unwrap();
        std::fs::write(out.join(".building/p.omp.000"), b"x").unwrap();
        let (staging, paths) = build(1);
        replace_pack(&staging.0, out, "p", &paths).unwrap();
        assert_eq!(open().info.pack_id, [1; 16]);
        let mut left: Vec<String> = std::fs::read_dir(out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["p.omp.000", "p.omp.001"]);

        // Killed while replacing, with 0 to 3 old chunks set aside, and 0 to 2 new ones in
        // place or 0 to 2 old ones deleted: a whole pack each time.
        let run = |aside: usize, placed: usize, deleted: usize| {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path();
            let file = |n: usize, end: &str| out.join(format!("p.omp.{n:03}{end}"));
            for n in 0..2 {
                let old = file(n, if n < aside { OLD } else { "" });
                std::fs::write(old, format!("old{n}")).unwrap();
            }
            for n in 0..placed {
                std::fs::write(file(n, ""), format!("new{n}")).unwrap();
            }
            for n in 0..deleted {
                std::fs::remove_file(file(n, OLD)).unwrap();
            }
            restore_pack(out, "p").unwrap();
            assert!(chunks(out, "p", OLD).unwrap().is_empty());
            let mut left = chunks(out, "p", "").unwrap();
            left.sort();
            let text = |p: &PathBuf| std::fs::read_to_string(p).unwrap();
            left.iter().map(text).collect::<Vec<_>>().join(" ")
        };
        for (aside, placed) in [(0, 0), (1, 0), (2, 0), (2, 1), (2, 2), (2, 3)] {
            assert_eq!(run(aside, placed, 0), "old0 old1", "{aside} {placed}");
        }
        assert_eq!(run(2, 3, 1), "new0 new1 new2");
        assert_eq!(run(2, 3, 2), "new0 new1 new2");
    }

    #[test]
    fn a_missing_input_is_an_error_unless_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("water.zip");
        let e = needed(path.clone(), false, "water", "the ocean").unwrap_err();
        assert!(e.to_string().contains("--no-water"), "{e}");
        assert!(needed(path.clone(), true, "water", "x").unwrap().is_none());
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(
            needed(path.clone(), false, "water", "x").unwrap(),
            Some(path)
        );
    }

    #[test]
    fn a_full_disk_says_what_is_needed() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("a.osm.pbf");
        std::fs::File::create(&input)
            .unwrap()
            .set_len(10 << 30)
            .unwrap();
        let err = |kind: ErrorKind| anyhow::Error::new(io::Error::from(kind)).context("write x");
        let full = explain_full_disk(err(ErrorKind::StorageFull), &input);
        assert!(full.to_string().contains("about 15 GiB free"), "{full}");
        assert!(format!("{full:#}").contains("write x"));
        let other = explain_full_disk(err(ErrorKind::PermissionDenied), &input);
        assert_eq!(other.to_string(), "write x");
    }

    #[test]
    fn names_from_file_names() {
        assert_eq!(region_name(Path::new("x/ohio-261001.osm.pbf")), "Ohio");
        assert_eq!(
            region_name(Path::new("north-america-261001.osm.pbf")),
            "North America"
        );
        assert_eq!(region_name(Path::new("delaware.osm.pbf")), "Delaware");
    }
}

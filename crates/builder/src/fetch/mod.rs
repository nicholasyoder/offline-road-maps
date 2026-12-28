//! `omp-builder fetch`: downloads a region's inputs and records them in `manifest.toml`.

mod http;
pub(crate) mod manifest;
pub(crate) mod regions;
mod sources;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use ureq::Agent;

use manifest::{FileEntry, License, Manifest};
use regions::Region;

const TIGER_YEAR: u16 = 2026;
/// NAR release, `YYYYMM`.
const NAR_RELEASE: &str = "202606";
/// timezone-boundary-builder release: the tz database version its zones match, the one
/// `jiff`'s bundled database has (phase 4 step 4.5).
pub const TZ_RELEASE: &str = "2026e";

/// Where `fetch` puts a release's time zone polygons, under the inputs directory.
pub fn tz_path(release: &str) -> String {
    format!("tz/timezones-{release}.geojson.zip")
}

#[derive(Args)]
pub struct FetchArgs {
    /// Geofabrik region id, e.g. us/ohio, ontario, quebec, north-america.
    #[arg(long)]
    region: String,

    /// Sources to fetch: by default, those `build` reads by default. Ones that do not apply to the region (tiger in Canada) are skipped.
    /// `water` is global and not date-pinned; the manifest records the hash of the copy fetched.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "osm,water,poly,openaddresses,tiger,nar,tz"
    )]
    sources: Vec<Source>,

    /// Output directory [default: <work dir>/inputs]
    #[arg(long)]
    out: Option<PathBuf>,

    /// Geofabrik extract date, YYMMDD [default: the extract already fetched for the region,
    /// or with none (or `--refresh`) the newest there is]
    #[arg(long)]
    osm_snapshot: Option<String>,

    #[arg(long, default_value_t = TIGER_YEAR)]
    tiger_year: u16,

    /// National Address Register release, YYYYMM.
    #[arg(long, default_value = NAR_RELEASE)]
    nar_release: String,

    /// timezone-boundary-builder release, e.g. 2026e.
    #[arg(long, default_value = TZ_RELEASE)]
    tz_release: String,

    /// Parallel downloads.
    #[arg(long, default_value_t = 4)]
    jobs: usize,

    /// Re-download files that are already in the manifest. Without this, a file that is
    /// present with its recorded size is kept even if upstream has a newer version, so
    /// the input set stays fixed once fetched.
    #[arg(long)]
    refresh: bool,

    /// List what would be downloaded, without downloading.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Source {
    Osm,
    /// osmdata.openstreetmap.de ocean polygons (global, one file).
    Water,
    /// Geofabrik boundary polygons of each state's and province's extract.
    Poly,
    #[value(name = "openaddresses")]
    OpenAddresses,
    Tiger,
    /// StatCan Open Database of Addresses (2021); `build` reads it only when asked to.
    Oda,
    /// StatCan National Address Register.
    Nar,
    /// timezone-boundary-builder's zone polygons (global, one file).
    Tz,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Osm => "osm",
            Self::Water => "water",
            Self::Poly => "poly",
            Self::OpenAddresses => "openaddresses",
            Self::Tiger => "tiger",
            Self::Oda => "oda",
            Self::Nar => "nar",
            Self::Tz => "tz",
        }
    }
}

struct Job {
    /// Relative to the output directory, `/`-separated.
    path: String,
    source: Source,
    source_id: Option<String>,
    url: String,
    expected_size: Option<u64>,
    expected_md5: Option<String>,
    license: LicenseSpec,
}

enum LicenseSpec {
    Known(License),
    /// Read from the job's source definition when the file is downloaded.
    OpenAddresses {
        job: u64,
        layer: String,
    },
}

pub fn run(args: FetchArgs, work_dir: &Path) -> Result<()> {
    ensure!(
        args.osm_snapshot.as_deref().is_none_or(is_date),
        "--osm-snapshot must be YYMMDD"
    );
    let out = args.out.clone().unwrap_or_else(|| work_dir.join("inputs"));
    let agent = http::agent();

    let index = http::get_string(&agent, regions::GEOFABRIK_INDEX)?;
    let region = regions::resolve(&index, &args.region)?;
    let subs: Vec<String> = region.subdivisions.iter().map(|s| s.oa_prefix()).collect();
    println!(
        "region {}: {} subdivisions ({})",
        region.id,
        subs.len(),
        subs.join(" ")
    );

    let manifest_path = out.join("manifest.toml");
    let manifest = Manifest::load_or_default(&manifest_path)?;
    let mut extract = None;
    let mut jobs = Vec::new();
    for &source in &args.sources {
        let planned = match source {
            Source::Osm => {
                let (date, planned) = plan_osm(&agent, &region, &manifest, &out, &args)?;
                let have = match planned.is_empty() {
                    true => ", already here (--refresh gets the newest)",
                    false => "",
                };
                println!("osm: the extract of {date}{have}");
                extract = Some(out.join(region.pbf_path(&date)?));
                planned
            }
            Source::Water => sources::water(),
            Source::Poly => sources::polys(&index, &region)?,
            Source::OpenAddresses => sources::openaddresses(&agent, &region)?,
            Source::Tiger => sources::tiger(&agent, &region, args.tiger_year)?,
            Source::Oda => sources::oda(&region),
            Source::Nar => sources::nar(&region, &args.nar_release),
            Source::Tz => sources::tz(&args.tz_release),
        };
        println!("{}: {} files", source.as_str(), planned.len());
        jobs.extend(planned);
    }

    let (done, todo): (Vec<Job>, Vec<Job>) = jobs
        .into_iter()
        .partition(|j| !args.refresh && is_present(&manifest, &out, j));
    let known_bytes: u64 = todo.iter().filter_map(|j| j.expected_size).sum();
    println!(
        "{} files to download ({} already present); {} of them with known size total {:.1} MiB",
        todo.len(),
        done.len(),
        todo.iter().filter(|j| j.expected_size.is_some()).count(),
        known_bytes as f64 / (1 << 20) as f64
    );
    if args.dry_run {
        for j in &todo {
            println!("  {}  <-  {}", j.path, j.url);
        }
        return Ok(());
    }

    std::fs::create_dir_all(&out).with_context(|| format!("create {}", out.display()))?;
    let start = Instant::now();
    let (entries, failures) = run_jobs(&agent, &out, todo, args.jobs.max(1), &manifest_path);
    let fetched = entries.len();
    save_merged(&manifest_path, &entries)?;
    println!(
        "fetched {fetched} files in {:.0?}; manifest: {}",
        start.elapsed(),
        manifest_path.display()
    );
    if !failures.is_empty() {
        for (path, err) in &failures {
            eprintln!("FAILED {path}: {err:#}");
        }
        bail!("{} downloads failed; rerun to retry them", failures.len());
    }
    if let Some(p) = extract {
        println!("the extract to build from: {}", p.display());
    }
    Ok(())
}

/// The date of the extract to fetch, and the job unless it is there already.
fn plan_osm(
    agent: &Agent,
    region: &Region,
    manifest: &Manifest,
    out: &Path,
    args: &FetchArgs,
) -> Result<(String, Vec<Job>)> {
    let given = args.osm_snapshot.clone();
    let named = given.is_some();
    if let Some(date) = given.or_else(|| kept_snapshot(manifest, out, region, args.refresh)) {
        // Not asked for again: Geofabrik may have deleted it since.
        if !args.refresh && has_extract(manifest, out, region, &date) {
            return Ok((date, Vec::new()));
        }
        match sources::osm(agent, region, &date) {
            Ok(jobs) => return Ok((date, jobs)),
            // One cut short too long ago to go on with.
            Err(e) if !named && http::is_not_found(&e) => {}
            Err(e) => return Err(e),
        }
    }
    let date = sources::newest_osm(agent, region)?;
    let jobs = sources::osm(agent, region, &date)?;
    Ok((date, jobs))
}

fn is_date(s: &str) -> bool {
    s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Whether the region's extract of `date` is there, as the manifest records it.
fn has_extract(manifest: &Manifest, out: &Path, region: &Region, date: &str) -> bool {
    region.pbf_path(date).is_ok_and(|p| {
        manifest
            .get(&p)
            .is_some_and(|e| std::fs::metadata(out.join(&p)).is_ok_and(|m| m.len() == e.size))
    })
}

/// The date of the region's extract to go on with, rather than start on a newer one: the
/// newest fetched whole, else one whose download was cut short. With `refresh`, only the
/// latter, so that an interrupted refresh goes on too.
fn kept_snapshot(
    manifest: &Manifest,
    out: &Path,
    region: &Region,
    refresh: bool,
) -> Option<String> {
    let (dir, stem) = (out.join("osm"), region.file_stem()?);
    let mut whole: Vec<String> = Vec::new();
    let mut partial: Vec<String> = Vec::new();
    for f in std::fs::read_dir(dir).ok()?.flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        let Some((date, end)) = name
            .strip_prefix(stem)
            .and_then(|r| r.strip_prefix('-'))
            .and_then(|r| r.split_once('.'))
            .filter(|(d, _)| is_date(d))
        else {
            continue;
        };
        match end {
            "osm.pbf" if !refresh && has_extract(manifest, out, region, date) => {
                whole.push(date.to_owned());
            }
            "osm.pbf.part" => partial.push(date.to_owned()),
            _ => {}
        }
    }
    whole
        .into_iter()
        .max()
        .or_else(|| partial.into_iter().max())
}

fn is_present(manifest: &Manifest, out: &Path, job: &Job) -> bool {
    manifest
        .get(&job.path)
        .is_some_and(|e| std::fs::metadata(out.join(&job.path)).is_ok_and(|m| m.len() == e.size))
}

/// Adds `entries` to the manifest as it is on disk now, so another `fetch` writing the same
/// manifest keeps its entries.
fn save_merged(path: &Path, entries: &[FileEntry]) -> Result<()> {
    let mut manifest = Manifest::load_or_default(path)?;
    manifest.upsert(entries.iter().cloned());
    manifest.save(path)
}

/// How often the manifest is saved during a long fetch, so an interrupted one keeps its files.
const SAVE_EVERY: Duration = Duration::from_secs(30);

/// Downloads `jobs` on `workers` threads. Returns the new manifest entries and the failures.
fn run_jobs(
    agent: &Agent,
    out: &Path,
    jobs: Vec<Job>,
    workers: usize,
    manifest_path: &Path,
) -> (Vec<FileEntry>, Vec<(String, anyhow::Error)>) {
    let next = AtomicUsize::new(0);
    let results = Mutex::new((Vec::new(), Vec::new()));
    let last_save = Mutex::new(Instant::now());
    std::thread::scope(|s| {
        for _ in 0..workers.min(jobs.len()) {
            s.spawn(|| {
                while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let r = fetch_with_retries(agent, out, job);
                    let mut results = results.lock().unwrap();
                    match r {
                        Ok(e) => results.0.push(e),
                        Err(e) => results.1.push((job.path.clone(), e)),
                    }
                    let mut last = last_save.lock().unwrap();
                    if last.elapsed() >= SAVE_EVERY {
                        if let Err(e) = save_merged(manifest_path, &results.0) {
                            eprintln!("  could not save the manifest: {e:#}");
                        }
                        *last = Instant::now();
                    }
                }
            });
        }
    });
    results.into_inner().unwrap()
}

fn fetch_with_retries(agent: &Agent, out: &Path, job: &Job) -> Result<FileEntry> {
    const ATTEMPTS: u32 = 3;
    let mut attempt = 1;
    loop {
        match fetch_one(agent, out, job) {
            Ok(e) => return Ok(e),
            Err(e) if attempt < ATTEMPTS => {
                eprintln!("  retrying {} after: {e:#}", job.path);
                std::thread::sleep(Duration::from_secs(5 << attempt));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The bytes a file of this type starts with. Checked because the Census server can answer
/// with an HTML "Request Rejected" page and status 200, and TIGER lists no size or hash.
fn magic(path: &str) -> Option<&'static [u8]> {
    if path.ends_with(".zip") {
        Some(b"PK\x03\x04")
    } else if path.ends_with(".gz") {
        Some(&[0x1f, 0x8b])
    } else {
        None
    }
}

/// The unofficial North America mirror of osmdata.openstreetmap.de, tried when the main
/// host fails (it was unreachable on 2026-11-05). Same paths, same files.
fn mirror(url: &str) -> Option<String> {
    url.strip_prefix("https://osmdata.openstreetmap.de/")
        .map(|rest| format!("https://www.osmdata.org/{rest}"))
}

fn fetch_one(agent: &Agent, out: &Path, job: &Job) -> Result<FileEntry> {
    let (license, metadata_url) = match &job.license {
        LicenseSpec::Known(l) => (l.clone(), None),
        LicenseSpec::OpenAddresses { job, layer } => {
            let (l, url) = sources::openaddresses_license(agent, *job, layer)?;
            (l, Some(url))
        }
    };

    let dest = out.join(&job.path);
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let part = dest.with_file_name(format!(
        "{}.part",
        dest.file_name().unwrap_or_default().to_string_lossy()
    ));
    let started = Instant::now();
    let mut url = job.url.clone();
    let d = match http::download(agent, &url, &part, &job.path) {
        Ok(d) => d,
        Err(e) => {
            let Some(alt) = mirror(&url) else {
                return Err(e);
            };
            println!("  {}: {e:#}\n  trying the mirror {alt}", job.path);
            url = alt;
            http::download(agent, &url, &part, &job.path)?
        }
    };
    let check = || -> Result<()> {
        if let Some(size) = job.expected_size {
            ensure!(
                d.size == size,
                "size {} but the source lists {size}",
                d.size
            );
        }
        if let Some(md5) = &job.expected_md5 {
            ensure!(&d.md5 == md5, "md5 {} but the publisher's is {md5}", d.md5);
        }
        if let Some(magic) = magic(&job.path) {
            let mut head = [0u8; 4];
            let n = std::fs::File::open(&part)
                .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
                .with_context(|| format!("read {}", part.display()))?;
            ensure!(
                head[..n].starts_with(magic),
                "not the expected file type (starts with {:?}); the server may have sent an error page",
                String::from_utf8_lossy(&head[..n])
            );
        }
        Ok(())
    };
    if let Err(e) = check() {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, &dest).with_context(|| format!("rename to {}", dest.display()))?;
    println!(
        "  {} ({:.1} MiB, {:.0?})",
        job.path,
        d.size as f64 / (1 << 20) as f64,
        started.elapsed()
    );

    Ok(FileEntry {
        path: job.path.clone(),
        source: job.source.as_str().into(),
        source_id: job.source_id.clone(),
        url,
        metadata_url,
        downloaded: jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
        size: d.size,
        sha256: d.sha256,
        md5: job.expected_md5.as_ref().map(|_| d.md5),
        license,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goes_on_with_the_extract_there_is() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        std::fs::create_dir(out.join("osm")).unwrap();
        let region = Region {
            id: "us/ohio".into(),
            latest_pbf: "https://d/north-america/us/ohio-latest.osm.pbf".into(),
            subdivisions: Vec::new(),
        };
        let mut manifest = Manifest::load_or_default(&out.join("manifest.toml")).unwrap();
        let file = |name: &str| std::fs::write(out.join("osm").join(name), b"pbf").unwrap();
        let kept = |m: &Manifest, refresh| kept_snapshot(m, out, &region, refresh);
        assert_eq!(kept(&manifest, false), None);
        // Another region's, and one the manifest does not know, are not it.
        file("us-ohio-261201.osm.pbf");
        file("ohio-261201.osm.pbf");
        assert_eq!(kept(&manifest, false), None);
        // A download cut short is gone on with, a refresh's too.
        file("ohio-261224.osm.pbf.part");
        file("ohio-261224.osm.pbf.part.meta");
        assert_eq!(kept(&manifest, false).as_deref(), Some("261224"));
        assert_eq!(kept(&manifest, true).as_deref(), Some("261224"));
        // A whole one is kept, until a refresh.
        manifest.upsert([FileEntry {
            path: "osm/ohio-261201.osm.pbf".into(),
            source: "osm".into(),
            source_id: Some("us/ohio".into()),
            url: String::new(),
            metadata_url: None,
            downloaded: String::new(),
            size: 3,
            sha256: String::new(),
            md5: None,
            license: License {
                name: "ODbL-1.0".into(),
                url: None,
                attribution_required: None,
                attribution: None,
                share_alike: None,
            },
        }]);
        assert_eq!(kept(&manifest, false).as_deref(), Some("261201"));
        assert_eq!(kept(&manifest, true).as_deref(), Some("261224"));
    }

    #[test]
    fn only_osmdata_has_a_mirror() {
        assert_eq!(
            mirror("https://osmdata.openstreetmap.de/download/water-polygons-split-4326.zip")
                .as_deref(),
            Some("https://www.osmdata.org/download/water-polygons-split-4326.zip")
        );
        assert_eq!(mirror("https://download.geofabrik.de/x.osm.pbf"), None);
    }
}

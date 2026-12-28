//! Reading OSM PBF files: the index of their blocks, one parallel pass over them
//! ([`Pbf::pass`]), the header's bounds, the needed-node stores ([`nodes`]), ways joined with
//! their nodes' locations on disk ([`locate`]) and the whitelisted feature reader
//! ([`features`]).

pub mod features;
pub mod locate;
pub mod nodes;

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::BitOr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use osmpbf::{Blob, BlobDecode, BlobReader, BlobType, ByteOffset, HeaderBlock, PrimitiveBlock};
use rayon::prelude::*;

/// The element types a data block holds, as a set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Kinds(u8);

impl Kinds {
    pub const NODES: Kinds = Kinds(1);
    pub const WAYS: Kinds = Kinds(2);
    pub const RELATIONS: Kinds = Kinds(4);

    fn of(block: &PrimitiveBlock) -> Kinds {
        let mut k = 0;
        for g in block.groups() {
            if g.dense_nodes().next().is_some() || g.nodes().next().is_some() {
                k |= Kinds::NODES.0;
            }
            if g.ways().next().is_some() {
                k |= Kinds::WAYS.0;
            }
            if g.relations().next().is_some() {
                k |= Kinds::RELATIONS.0;
            }
        }
        Kinds(k)
    }

    fn meets(self, o: Kinds) -> bool {
        self.0 & o.0 != 0
    }
}

impl BitOr for Kinds {
    type Output = Kinds;
    fn bitor(self, o: Kinds) -> Kinds {
        Kinds(self.0 | o.0)
    }
}

/// Blobs in one batch of [`Pbf::pass_in_order`].
const BATCH_BLOBS: usize = 512;

/// A PBF file, with the kinds of element each data blob holds once they are known, so that
/// a pass reads and decodes only the blobs of the kinds it asks for. Extracts are sorted
/// (nodes, then ways, then relations), so a relations pass reads a few percent of the file.
pub struct Pbf {
    path: PathBuf,
    /// `(offset, kinds)` of every data blob, in file order: from [`sorted_index`] when the
    /// header says the file is sorted, else from the first pass, which reads every blob.
    index: OnceLock<Vec<(u64, Kinds)>>,
    /// Whether the header says so.
    sorted: bool,
}

impl Pbf {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, |_| ())
    }

    /// Opens the file and hands all of it to `see`, in order, to be hashed: finding the blobs
    /// takes a look at every 60 KB of the file, which on a cold disk is as slow as reading it.
    pub fn open_with(path: &Path, see: impl FnMut(&[u8]) + Send) -> Result<Self> {
        let start = Instant::now();
        let index = OnceLock::new();
        match sorted_index(path, see).with_context(|| format!("index {}", path.display()))? {
            Some(i) => {
                let count = |k: Kinds| i.iter().filter(|e| e.1.meets(k)).count();
                eprintln!(
                    "  PBF: {} blobs: {} with nodes, {} with ways, {} with relations; {:.1} s",
                    i.len(),
                    count(Kinds::NODES),
                    count(Kinds::WAYS),
                    count(Kinds::RELATIONS),
                    start.elapsed().as_secs_f64()
                );
                let _ = index.set(i);
            }
            None => eprintln!("  PBF: not sorted by type; the first pass reads all of it"),
        }
        Ok(Pbf {
            path: path.to_owned(),
            sorted: index.get().is_some(),
            index,
        })
    }

    /// Whether the file is sorted by type, then ID.
    pub fn sorted(&self) -> bool {
        self.sorted
    }

    /// The data blobs with one of `kinds`, in file order; all of them while there is no index.
    fn blobs(&self, kinds: Kinds) -> Result<Box<dyn Iterator<Item = Result<Blob>> + Send + '_>> {
        let mut reader = BlobReader::seekable_from_path(&self.path)
            .with_context(|| format!("open {}", self.path.display()))?;
        let Some(index) = self.index.get() else {
            return Ok(Box::new(reader.map(|b| Ok(b?))));
        };
        let mut last = None;
        let wanted = index.iter().enumerate();
        Ok(Box::new(
            wanted
                .filter(move |(_, (_, k))| k.meets(kinds))
                .map(move |(i, &(offset, _))| {
                    // Wanted blobs mostly follow each other: seek only over gaps.
                    if last.is_none_or(|l| l + 1 != i) {
                        reader.seek(ByteOffset(offset))?;
                    }
                    last = Some(i);
                    let blob = reader.next().context("PBF ended early")??;
                    ensure!(
                        blob.offset() == Some(ByteOffset(offset)),
                        "{} changed while it was read",
                        self.path.display()
                    );
                    Ok(blob)
                }),
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs `f` in parallel over every data block that holds one of `kinds`, each into its
    /// own `init()`, and returns the outputs in no particular order. Blocks of other kinds
    /// may be passed too (all of them on the first pass), so `f` must skip elements it does
    /// not want. Prints the pass's time as `what`, with the CPU time spent decoding blobs
    /// apart from the time in `f`.
    pub fn pass<T: Send>(
        &self,
        what: &str,
        kinds: Kinds,
        init: impl Fn() -> T + Sync,
        f: impl Fn(&PrimitiveBlock, &mut T) -> Result<()> + Sync,
    ) -> Result<Vec<T>> {
        let start = Instant::now();
        let (blobs, decode_ns, work_ns) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        let found = Mutex::new(Vec::new());
        let indexed = self.index.get();
        let out = self
            .blobs(kinds)?
            .par_bridge()
            .map(|blob| {
                let mut out = init();
                let blob = blob?;
                let t = Instant::now();
                let decoded = blob.decode()?;
                let t2 = Instant::now();
                decode_ns.fetch_add((t2 - t).as_nanos() as u64, Relaxed);
                if let BlobDecode::OsmData(block) = decoded {
                    blobs.fetch_add(1, Relaxed);
                    if indexed.is_none() {
                        let offset = blob.offset().context("blob without an offset")?.0;
                        found.lock().unwrap().push((offset, Kinds::of(&block)));
                    }
                    f(&block, &mut out)?;
                }
                work_ns.fetch_add(t2.elapsed().as_nanos() as u64, Relaxed);
                Ok(out)
            })
            .collect::<Result<Vec<T>>>()?;
        if indexed.is_none() {
            let mut found = found.into_inner().unwrap();
            found.sort_unstable_by_key(|(offset, _)| *offset);
            let _ = self.index.set(found);
        }
        eprintln!(
            "    pass {what}: {} blobs, {:.1} s, decode {:.0} CPU s, work {:.0} CPU s",
            blobs.into_inner(),
            start.elapsed().as_secs_f64(),
            decode_ns.into_inner() as f64 / 1e9,
            work_ns.into_inner() as f64 / 1e9,
        );
        Ok(out)
    }

    /// Like [`Pbf::pass`], but a batch of blocks at a time, in file order: `done` gets each
    /// batch's outputs, also in file order, before `f` sees any block of the next.
    pub fn pass_in_order<T: Send>(
        &self,
        what: &str,
        kinds: Kinds,
        f: impl Fn(&PrimitiveBlock) -> Result<T> + Sync,
        mut done: impl FnMut(Vec<T>) -> Result<()>,
    ) -> Result<()> {
        let start = Instant::now();
        let mut blobs = self.blobs(kinds)?;
        let mut count = 0;
        // Read ahead on a thread of its own, so the disk works while a batch is decoded.
        let (tx, rx) = mpsc::sync_channel::<Result<Vec<Blob>>>(1);
        std::thread::scope(|s| {
            s.spawn(move || {
                loop {
                    let batch: Result<Vec<Blob>> = blobs.by_ref().take(BATCH_BLOBS).collect();
                    let last = batch.as_ref().map_or(true, Vec::is_empty);
                    if tx.send(batch).is_err() || last {
                        break;
                    }
                }
            });
            for batch in rx {
                let batch = batch?;
                count += batch.len();
                let out: Vec<Option<T>> = batch
                    .into_par_iter()
                    .map(|blob| match blob.decode()? {
                        BlobDecode::OsmData(block) => f(&block).map(Some),
                        _ => Ok(None),
                    })
                    .collect::<Result<_>>()?;
                done(out.into_iter().flatten().collect())?;
            }
            anyhow::Ok(())
        })?;
        eprintln!(
            "    pass {what}: {count} blobs in order, {:.1} s",
            start.elapsed().as_secs_f64()
        );
        Ok(())
    }
}

/// The PBF's header block.
fn header(path: &Path) -> Result<Option<HeaderBlock>> {
    let mut reader = BlobReader::from_path(path)?;
    if let Some(blob) = reader.next()
        && let BlobDecode::OsmHeader(h) = blob?.decode()?
    {
        return Ok(Some(*h));
    }
    Ok(None)
}

/// The PBF header's bounding box: west, south, east, north in degrees.
pub fn header_bounds(path: &Path) -> Result<Option<[f64; 4]>> {
    Ok(header(path)?
        .and_then(|h| h.bbox())
        .map(|b| [b.left, b.bottom, b.right, b.top]))
}

/// Reads a file once from start to end and hands every byte to `see`. It can seek, but only
/// ahead, and reads what it skips.
struct Whole<F> {
    file: BufReader<File>,
    at: u64,
    see: F,
}

impl<F: FnMut(&[u8])> Whole<F> {
    /// Goes on by up to `n` bytes; returns how many there were.
    fn skip(&mut self, n: u64) -> io::Result<u64> {
        let mut left = n;
        while left > 0 {
            let some = self.file.fill_buf()?;
            let len = (some.len() as u64).min(left) as usize;
            if len == 0 {
                break;
            }
            (self.see)(&some[..len]);
            self.file.consume(len);
            left -= len as u64;
        }
        self.at += n - left;
        Ok(n - left)
    }
}

impl<F: FnMut(&[u8])> Read for Whole<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        (self.see)(&buf[..n]);
        self.at += n as u64;
        Ok(n)
    }
}

impl<F: FnMut(&[u8])> Seek for Whole<F> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let ahead = match to {
            SeekFrom::Start(to) => to.checked_sub(self.at),
            SeekFrom::Current(n) => u64::try_from(n).ok(),
            SeekFrom::End(_) => None,
        };
        let ahead = ahead.ok_or(io::ErrorKind::Unsupported)?;
        if self.skip(ahead)? < ahead {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(self.at)
    }
}

/// The offsets of a file's data blobs, from the blob headers alone; `None` if it has a blob of
/// an unknown type. `see` gets the whole file either way.
fn data_blobs(path: &Path, see: impl FnMut(&[u8]) + Send) -> Result<Option<Vec<u64>>> {
    let mut file = Whole {
        file: BufReader::with_capacity(1 << 20, File::open(path)?),
        at: 0,
        see,
    };
    let mut offsets = Some(Vec::new());
    let mut reader = BlobReader::new_seekable(&mut file)?;
    while let Some(next) = reader.next_header_skip_blob() {
        let (header, offset) = next?;
        match header.blob_type() {
            BlobType::OsmHeader => {}
            BlobType::OsmData => {
                let offset = offset.context("blob without an offset")?.0;
                offsets.iter_mut().for_each(|o| o.push(offset));
            }
            BlobType::Unknown(_) => offsets = None,
        }
    }
    file.skip(u64::MAX)?;
    Ok(offsets)
}

/// The index of a file whose header says it is sorted by type, then ID, from the blob
/// headers alone ([`data_blobs`]) and a binary search for the first blob holding ways or relations and the
/// first holding relations: about 40 blobs decoded. Before the first, blobs hold only nodes;
/// between the two, only ways; after the second, only relations. `None` if the file is not
/// sorted, or has a blob of an unknown type or with no elements. `see` gets the whole file.
fn sorted_index(path: &Path, see: impl FnMut(&[u8]) + Send) -> Result<Option<Vec<(u64, Kinds)>>> {
    let offsets = data_blobs(path, see)?;
    let Some(h) = header(path)? else {
        return Ok(None);
    };
    if !h
        .optional_features()
        .iter()
        .any(|f| f == "Sort.Type_then_ID")
    {
        return Ok(None);
    }
    let Some(offsets) = offsets else {
        return Ok(None);
    };
    let mut reader = BlobReader::seekable_from_path(path)?;
    let mut known: HashMap<usize, Kinds> = HashMap::new();
    let mut kinds_at = |i: usize| -> Result<Kinds> {
        if let Some(&k) = known.get(&i) {
            return Ok(k);
        }
        let k = match reader.blob_from_offset(ByteOffset(offsets[i]))?.decode()? {
            BlobDecode::OsmData(block) => Kinds::of(&block),
            _ => Kinds(0),
        };
        known.insert(i, k);
        Ok(k)
    };
    // The first blob in `lo..hi` where `kinds_at` meets `want`, or `hi`.
    let mut first = |want: Kinds, mut lo: usize, mut hi: usize| -> Result<Option<usize>> {
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let k = kinds_at(mid)?;
            if k.0 == 0 {
                return Ok(None);
            }
            match k.meets(want) {
                true => hi = mid,
                false => lo = mid + 1,
            }
        }
        Ok(Some(lo))
    };
    let n = offsets.len();
    let Some(ways) = first(Kinds::WAYS | Kinds::RELATIONS, 0, n)? else {
        return Ok(None);
    };
    let Some(rels) = first(Kinds::RELATIONS, ways, n)? else {
        return Ok(None);
    };
    let mut index = Vec::with_capacity(n);
    for (i, &offset) in offsets.iter().enumerate() {
        let k = match i {
            _ if i == ways || i == rels => kinds_at(i)?,
            _ if i < ways => Kinds::NODES,
            _ if i < rels => Kinds::WAYS,
            _ => Kinds::RELATIONS,
        };
        index.push((offset, k));
    }
    Ok(Some(index))
}

#[cfg(test)]
mod tests;

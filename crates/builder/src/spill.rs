//! Spill files: lists parked on disk while a later stage needs the memory
//! (docs/dev/builder-memory-plan.md). A list is written in compressed chunks, whole or a part
//! at a time, and read back whole, batch by batch, or chunk by chunk in parallel. Under it is
//! [`SpillFile`], for what is not one list, and under that [`TempFile`], which goes away
//! however the build ends. A list can also be kept, as part of a saved stage ([`Spill::keep`]):
//! what is serialized is where its file is.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use anyhow::{Context, Result, ensure};
use omp_core::pack::{read_at, write_at};
use rayon::prelude::*;
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zstd::zstd_safe::CParameter;

/// Items per chunk.
const CHUNK: usize = 1 << 16;
const LEVEL: i32 = 1;

/// The path of a spill file, from its name.
pub type SpillPath<'a> = &'a (dyn Fn(&str) -> PathBuf + 'a);

/// Paths in `<work_dir>/tmp`, which is made, for the spill files of the command `name`.
pub fn paths(work_dir: &Path, name: &'static str) -> Result<impl Fn(&str) -> PathBuf + use<>> {
    let temp = work_dir.join("tmp");
    std::fs::create_dir_all(&temp).with_context(|| format!("create {}", temp.display()))?;
    Ok(move |what: &str| temp.join(format!("{name}-{what}.spill")))
}

/// Bytes in all temporary files now, and the most there have been at once.
static ON_DISK: AtomicU64 = AtomicU64::new(0);
static MOST_ON_DISK: AtomicU64 = AtomicU64::new(0);

/// Bytes in all temporary files now, and the most there have been at once.
pub fn on_disk() -> (u64, u64) {
    (ON_DISK.load(Relaxed), MOST_ON_DISK.load(Relaxed))
}

/// A temporary file, open for reading and writing. One made with [`TempFile::create`] is gone
/// when it is closed, also if the build is killed: on Unix it has no name from the start, and
/// Windows deletes it with its last handle.
pub struct TempFile {
    /// `None` only while dropping: Windows cannot delete an open file.
    file: Option<File>,
    /// Where it is or was, for errors too.
    path: PathBuf,
    /// Delete the file by its path when dropped.
    delete: bool,
    /// Bytes written, as counted in [`ON_DISK`].
    bytes: AtomicU64,
}

impl TempFile {
    /// A file that goes away by itself.
    pub fn create(path: &Path) -> Result<Self> {
        let mut options = File::options();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            options.custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        }
        let mut f = Self::open_new(&mut options, path)?;
        // Should a file system refuse to delete an open file, it is deleted when dropped.
        f.delete = cfg!(unix) && std::fs::remove_file(path).is_err();
        Ok(f)
    }

    /// A file that stays at `path` until it is dropped, or for good after [`TempFile::keep`].
    pub fn create_named(path: &Path) -> Result<Self> {
        Self::open_new(&mut File::options(), path)
    }

    fn open_new(options: &mut OpenOptions, path: &Path) -> Result<Self> {
        let file = options
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        Ok(Self::new(file, path, true))
    }

    /// Opens a kept file, which stays on disk.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        Ok(Self::new(file, path, false))
    }

    fn new(file: File, path: &Path, delete: bool) -> Self {
        Self {
            file: Some(file),
            path: path.to_owned(),
            delete,
            bytes: AtomicU64::new(0),
        }
    }

    pub fn file(&self) -> &File {
        self.file.as_ref().expect("open until dropped")
    }

    /// Writes `bytes` after what was written before. By its offset, not at the file's cursor,
    /// which on Windows every read moves.
    fn append(&self, bytes: &[u8]) -> std::io::Result<()> {
        let n = bytes.len() as u64;
        let at = self.bytes.fetch_add(n, Relaxed);
        MOST_ON_DISK.fetch_max(ON_DISK.fetch_add(n, Relaxed) + n, Relaxed);
        write_at(self.file(), bytes, at)
    }

    /// Leaves the file on disk when it is dropped. For files made by
    /// [`TempFile::create_named`]; others cannot be found again.
    pub fn keep(&mut self) {
        self.delete = false;
    }
}

impl Write for TempFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.append(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.file = None;
        ON_DISK.fetch_sub(*self.bytes.get_mut(), Relaxed);
        if self.delete {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Where a chunk is in its [`SpillFile`].
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Chunk {
    at: u64,
    /// Compressed and uncompressed bytes.
    len: usize,
    raw: usize,
}

/// A file of compressed chunks, which several threads may write at once; whoever adds a chunk
/// keeps its [`Chunk`].
pub struct SpillFile {
    file: TempFile,
    end: Mutex<u64>,
}

impl SpillFile {
    /// A file that goes away by itself ([`TempFile::create`]).
    pub fn create(path: &Path) -> Result<Self> {
        Ok(Self::new(TempFile::create(path)?, 0))
    }

    /// Opens a file kept by an earlier build, of `bytes` bytes. It stays on disk.
    fn open(path: &Path, bytes: u64) -> Result<Self> {
        let file = TempFile::open(path)?;
        ensure!(
            file.file().metadata()?.len() == bytes,
            "{} has another size than when it was written",
            path.display()
        );
        Ok(Self::new(file, bytes))
    }

    fn new(file: TempFile, bytes: u64) -> Self {
        Self {
            file,
            end: Mutex::new(bytes),
        }
    }

    /// Appends a chunk of `raw` bytes that is compressed already.
    fn append(&self, bytes: &[u8], raw: usize) -> Result<Chunk> {
        let mut end = self.end.lock().unwrap();
        self.file
            .append(bytes)
            .with_context(|| format!("write {}", self.file.path.display()))?;
        let at = *end;
        *end += bytes.len() as u64;
        Ok(Chunk {
            at,
            len: bytes.len(),
            raw,
        })
    }

    /// Appends `raw` as one chunk.
    pub fn add_bytes(&self, raw: &[u8]) -> Result<Chunk> {
        self.append(&compressor()?.compress(raw)?, raw.len())
    }

    /// Appends `v` as one chunk, to be read back with [`SpillFile::get`] as the same type.
    pub fn add<T: Serialize + ?Sized>(&self, v: &T) -> Result<Chunk> {
        self.add_bytes(&postcard::to_stdvec(v)?)
    }

    pub fn get_bytes(&self, c: &Chunk) -> Result<Vec<u8>> {
        let read = || -> Result<Vec<u8>> {
            let mut bytes = vec![0; c.len];
            read_at(self.file.file(), &mut bytes, c.at)?;
            Ok(zstd::bulk::decompress(&bytes, c.raw)?)
        };
        read().with_context(|| self.reading())
    }

    pub fn get<T: DeserializeOwned>(&self, c: &Chunk) -> Result<T> {
        postcard::from_bytes(&self.get_bytes(c)?).with_context(|| self.reading())
    }

    /// What failed, for errors about the contents.
    pub fn reading(&self) -> String {
        format!("read back {}", self.file.path.display())
    }

    pub fn bytes(&self) -> u64 {
        *self.end.lock().unwrap()
    }
}

pub struct Spill<T> {
    file: SpillFile,
    /// Items per chunk.
    chunk: usize,
    /// Each with its number of items.
    chunks: Vec<(Chunk, usize)>,
    items: PhantomData<fn() -> T>,
}

impl<T: Serialize + DeserializeOwned + Send + Sync> Spill<T> {
    /// Writes `items` to `path` and frees them.
    pub fn write(path: &Path, items: Vec<T>) -> Result<Self> {
        let mut spill = Self::create(path, CHUNK)?;
        spill.push(&items)?;
        Ok(spill)
    }

    /// An empty list at `path`, to be written with [`Spill::push`] in chunks of `chunk` items.
    /// A chunk should be at most a few MiB, as [`batch_chunks`] of them are in memory at
    /// once.
    pub fn create(path: &Path, chunk: usize) -> Result<Self> {
        Ok(Self::over(TempFile::create(path)?, chunk))
    }

    /// [`Spill::create`] for a list that may be kept.
    pub fn create_named(path: &Path, chunk: usize) -> Result<Self> {
        Ok(Self::over(TempFile::create_named(path)?, chunk))
    }

    fn over(file: TempFile, chunk: usize) -> Self {
        Self {
            file: SpillFile::new(file, 0),
            chunk,
            chunks: Vec::new(),
            items: PhantomData,
        }
    }

    /// Appends `items`.
    pub fn push(&mut self, items: &[T]) -> Result<()> {
        for batch in items.chunks(self.chunk * batch_chunks()) {
            let packed: Vec<(usize, Vec<u8>)> = batch
                .par_chunks(self.chunk)
                .map_init(compressor, |c, items| {
                    let raw = postcard::to_stdvec(items)?;
                    let c = c.as_mut().map_err(|e| anyhow::anyhow!("zstd: {e}"))?;
                    Ok((raw.len(), c.compress(&raw)?))
                })
                .collect::<Result<_>>()?;
            for ((raw, bytes), items) in packed.into_iter().zip(batch.chunks(self.chunk)) {
                self.chunks
                    .push((self.file.append(&bytes, raw)?, items.len()));
            }
        }
        Ok(())
    }

    fn load(&self, (c, len): &(Chunk, usize)) -> Result<Vec<T>> {
        let items: Vec<T> = self.file.get(c)?;
        ensure!(
            items.len() == *len,
            "{}: a chunk has the wrong length",
            self.file.reading()
        );
        Ok(items)
    }

    /// Appends `items`, however many there are: a batch of them at a time is in memory.
    pub fn extend(&mut self, items: impl IntoIterator<Item = T>) -> Result<()> {
        let mut items = items.into_iter();
        let batch = self.chunk * batch_chunks();
        loop {
            let v: Vec<T> = items.by_ref().take(batch).collect();
            if v.is_empty() {
                return Ok(());
            }
            self.push(&v)?;
        }
    }

    /// `f` of each chunk's items, in parallel; the results are in the list's order.
    pub fn map<R: Send>(&self, f: impl Fn(Vec<T>) -> R + Sync) -> Result<Vec<R>> {
        self.map_from(|_, items| f(items))
    }

    /// Like [`Spill::map`]; `f` is also given the index in the list of the chunk's first item.
    pub fn map_from<R: Send>(&self, f: impl Fn(usize, Vec<T>) -> R + Sync) -> Result<Vec<R>> {
        let mut next = 0;
        let firsts: Vec<usize> = self
            .chunks
            .iter()
            .map(|c| {
                next += c.1;
                next - c.1
            })
            .collect();
        self.chunks
            .par_iter()
            .zip(firsts)
            .map(|(c, first)| Ok(f(first, self.load(c)?)))
            .collect()
    }

    /// The whole list, in order. Deletes the file.
    pub fn read(self) -> Result<Vec<T>> {
        self.to_vec()
    }

    /// The whole list, in order.
    pub fn to_vec(&self) -> Result<Vec<T>> {
        let mut out = Vec::with_capacity(self.len());
        for batch in self.batches() {
            out.extend(batch?);
        }
        Ok(out)
    }

    /// The list in order, [`batch_chunks`] chunks at a time.
    pub fn batches(&self) -> impl Iterator<Item = Result<Vec<T>>> {
        self.chunks.chunks(batch_chunks()).map(|batch| {
            let parts: Vec<Vec<T>> = batch
                .par_iter()
                .map(|c| self.load(c))
                .collect::<Result<_>>()?;
            Ok(parts.into_iter().flatten().collect())
        })
    }
}

impl<T> Spill<T> {
    pub fn bytes(&self) -> u64 {
        self.file.bytes()
    }

    /// Items in the list.
    pub fn len(&self) -> usize {
        self.chunks.iter().map(|c| c.1).sum()
    }

    /// Leaves the file on disk, for a later build to find through the serialized list. For
    /// lists made by [`Spill::create_named`].
    pub fn keep(&mut self) {
        self.file.file.keep();
    }
}

/// Where the file is and what is in it, not the items.
impl<T> Serialize for Spill<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (&self.file.file.path, self.bytes(), self.chunk, &self.chunks).serialize(s)
    }
}

impl<'de, T> Deserialize<'de> for Spill<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (path, bytes, chunk, chunks): (PathBuf, _, _, _) = Deserialize::deserialize(d)?;
        Ok(Self {
            file: SpillFile::open(&path, bytes).map_err(D::Error::custom)?,
            chunk,
            chunks,
            items: PhantomData,
        })
    }
}

/// Chunks in memory at once when a list is written or read whole.
fn batch_chunks() -> usize {
    4 * rayon::current_num_threads()
}

/// With checksums, so a damaged file is an error and not wrong data.
fn compressor() -> std::io::Result<zstd::bulk::Compressor<'static>> {
    let mut c = zstd::bulk::Compressor::new(LEVEL)?;
    c.set_parameter(CParameter::ChecksumFlag(true))?;
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_come_back_in_order_and_files_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.spill");
        let items: Vec<(u32, Option<bool>)> = (0..3 * CHUNK as u32 + 5)
            .map(|i| (i.wrapping_mul(2_654_435_761), (i % 3 > 0).then_some(true)))
            .collect();
        let s = Spill::write(&path, items.clone()).unwrap();
        assert!(s.bytes() > 0);
        let lens = s.map(|v| v.len()).unwrap();
        assert_eq!(lens, [CHUNK, CHUNK, CHUNK, 5]);
        // No name to be left behind when the build is killed; Windows deletes it by itself.
        assert!(cfg!(windows) || !path.exists());
        assert_eq!(s.read().unwrap(), items);
        assert!(!path.exists());

        let s = Spill::<u32>::write(&path, Vec::new()).unwrap();
        assert!(s.map(|v| v.len()).unwrap().is_empty());
        assert!(s.read().unwrap().is_empty());
    }

    #[test]
    fn lists_written_in_parts() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spill::create(&dir.path().join("a.spill"), 3).unwrap();
        let items: Vec<Vec<u8>> = (0..1000).map(|i| vec![i as u8; i % 7]).collect();
        s.push(&items[..10]).unwrap();
        s.push(&[]).unwrap();
        s.push(&items[10..]).unwrap();
        // Chunks of 3, but each push ends one.
        let firsts = s.map_from(|first, v| (first, v[0].clone())).unwrap();
        assert_eq!((firsts[3].0, firsts[4].0), (9, 10));
        assert!(firsts.iter().all(|(i, v)| *v == items[*i]));
        let batches: Vec<_> = s.batches().map(Result::unwrap).collect();
        assert_eq!(batches.concat(), items);
        assert_eq!((s.len(), s.to_vec().unwrap()), (1000, items.clone()));
        assert_eq!(s.read().unwrap(), items);

        let mut s = Spill::create(&dir.path().join("b.spill"), 1).unwrap();
        s.extend(items.iter().cloned()).unwrap();
        s.extend([]).unwrap();
        assert_eq!(s.read().unwrap(), items);
    }

    #[test]
    fn kept_lists_are_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.spill");
        let list = || {
            let mut s = Spill::create_named(&path, 2).unwrap();
            s.push(&[5u32, 6, 7]).unwrap();
            s
        };
        drop(list());
        assert!(!path.exists());
        let mut s = list();
        s.keep();
        let saved = postcard::to_stdvec(&s).unwrap();
        drop(s);
        for _ in 0..2 {
            let s: Spill<u32> = postcard::from_bytes(&saved).unwrap();
            assert_eq!(s.read().unwrap(), [5, 6, 7]);
        }
        // Cut short, or gone.
        std::fs::write(&path, b"x").unwrap();
        assert!(postcard::from_bytes::<Spill<u32>>(&saved).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(postcard::from_bytes::<Spill<u32>>(&saved).is_err());
    }

    #[test]
    fn chunks_from_many_threads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.spill");
        let f = SpillFile::create(&path).unwrap();
        let chunks: Vec<Chunk> = (0..500u32)
            .into_par_iter()
            .map(|i| f.add(&vec![i; i as usize % 90]).unwrap())
            .collect();
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(f.get::<Vec<u32>>(c).unwrap(), vec![i as u32; i % 90]);
        }
        // Reading does not move the place the next chunk goes to.
        for i in 0..100u32 {
            let c = f.add(&vec![i; 50]).unwrap();
            assert_eq!(f.get::<Vec<u32>>(&chunks[7]).unwrap(), [7; 7]);
            assert_eq!(f.get::<Vec<u32>>(&c).unwrap(), [i; 50]);
        }
        assert_eq!(f.bytes(), f.file.file().metadata().unwrap().len());
        assert!(on_disk().1 >= f.bytes());
        drop(f);
        assert!(!path.exists());
    }

    #[test]
    fn damaged_and_truncated_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.spill");
        let items: Vec<u32> = (0..1000).collect();
        let list = || {
            let mut s = Spill::create_named(&path, 300).unwrap();
            s.push(&items).unwrap();
            s
        };
        let s = list();
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x10;
        std::fs::write(&path, &bytes).unwrap();
        assert!(s.read().is_err());

        let s = list();
        s.file.file.file().set_len(100).unwrap();
        assert!(s.map(|v| v.len()).is_err());
    }
}

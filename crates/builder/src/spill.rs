//! Spill files: lists parked on disk while a later stage needs the memory
//! (docs/dev/builder-memory-plan.md). A list is written in compressed chunks, whole or a part
//! at a time, and read back whole, batch by batch, or chunk by chunk in parallel. Under it is
//! [`SpillFile`], for what is not one list. The file is deleted when it is dropped; one left
//! by a killed build is overwritten by the next. A list can also be kept, as part of a saved
//! stage ([`Spill::keep`]): what is serialized is where its file is.

use std::fs::File;
use std::io::Write;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use omp_core::pack::read_at;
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

/// Where a chunk is in its [`SpillFile`].
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Chunk {
    at: u64,
    /// Compressed and uncompressed bytes.
    len: usize,
    raw: usize,
}

/// A file of compressed chunks, which several threads may write at once; whoever adds a chunk
/// keeps its [`Chunk`]. Write everything before reading anything back: on Windows a read moves
/// the place the next write goes to.
pub struct SpillFile {
    /// `None` only while dropping: Windows cannot delete an open file.
    file: Option<File>,
    path: PathBuf,
    end: Mutex<u64>,
    /// Leave the file on disk when dropped.
    keep: bool,
}

impl SpillFile {
    pub fn create(path: &Path) -> Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        Ok(Self {
            file: Some(file),
            path: path.to_owned(),
            end: Mutex::new(0),
            keep: false,
        })
    }

    /// Opens a file kept by an earlier build, of `bytes` bytes. It stays on disk.
    fn open(path: PathBuf, bytes: u64) -> Result<Self> {
        let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
        ensure!(
            file.metadata()?.len() == bytes,
            "{} has another size than when it was written",
            path.display()
        );
        Ok(Self {
            file: Some(file),
            path,
            end: Mutex::new(bytes),
            keep: true,
        })
    }

    fn file(&self) -> &File {
        self.file.as_ref().expect("open until dropped")
    }

    /// Appends a chunk of `raw` bytes that is compressed already.
    fn append(&self, bytes: &[u8], raw: usize) -> Result<Chunk> {
        let mut end = self.end.lock().unwrap();
        self.file()
            .write_all(bytes)
            .with_context(|| format!("write {}", self.path.display()))?;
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
            read_at(self.file(), &mut bytes, c.at)?;
            Ok(zstd::bulk::decompress(&bytes, c.raw)?)
        };
        read().with_context(|| self.reading())
    }

    pub fn get<T: DeserializeOwned>(&self, c: &Chunk) -> Result<T> {
        postcard::from_bytes(&self.get_bytes(c)?).with_context(|| self.reading())
    }

    /// What failed, for errors about the contents.
    pub fn reading(&self) -> String {
        format!("read back {}", self.path.display())
    }

    pub fn bytes(&self) -> u64 {
        *self.end.lock().unwrap()
    }
}

impl Drop for SpillFile {
    fn drop(&mut self) {
        self.file = None;
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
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
        Ok(Self {
            file: SpillFile::create(path)?,
            chunk,
            chunks: Vec::new(),
            items: PhantomData,
        })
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

    /// Leaves the file on disk, for a later build to find through the serialized list.
    pub fn keep(&mut self) {
        self.file.keep = true;
    }
}

/// Where the file is and what is in it, not the items.
impl<T> Serialize for Spill<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (&self.file.path, self.bytes(), self.chunk, &self.chunks).serialize(s)
    }
}

impl<'de, T> Deserialize<'de> for Spill<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (path, bytes, chunk, chunks) = Deserialize::deserialize(d)?;
        Ok(Self {
            file: SpillFile::open(path, bytes).map_err(D::Error::custom)?,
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
        assert!(path.exists());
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
        let mut s = Spill::write(&path, vec![5u32, 6, 7]).unwrap();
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
        assert_eq!(f.bytes(), std::fs::metadata(&path).unwrap().len());
        drop(f);
        assert!(!path.exists());
    }

    #[test]
    fn damaged_and_truncated_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.spill");
        let items: Vec<u32> = (0..1000).collect();
        let s = Spill::write(&path, items.clone()).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x10;
        std::fs::write(&path, &bytes).unwrap();
        assert!(s.read().is_err());

        let s = Spill::write(&path, items).unwrap();
        s.file.file().set_len(100).unwrap();
        assert!(s.map(|v| v.len()).is_err());
    }
}

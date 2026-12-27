//! Spill files: lists parked on disk while a later stage needs the memory
//! (docs/dev/builder-memory-plan.md). A list is written in compressed chunks, whole or a part
//! at a time, and read back whole, batch by batch, or chunk by chunk in parallel. The file is
//! deleted when its [`Spill`] is dropped; one left by a killed build is overwritten by the
//! next.

use std::fs::File;
use std::io::Write;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use omp_core::pack::read_at;
use rayon::prelude::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use zstd::zstd_safe::CParameter;

/// Items per chunk.
const CHUNK: usize = 1 << 16;
const LEVEL: i32 = 1;

struct Chunk {
    at: u64,
    /// Compressed and uncompressed bytes.
    len: usize,
    raw: usize,
    items: usize,
}

pub struct Spill<T> {
    /// `None` only while dropping: Windows cannot delete an open file.
    file: Option<File>,
    path: PathBuf,
    /// Items per chunk.
    chunk: usize,
    chunks: Vec<Chunk>,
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
            chunk,
            chunks: Vec::new(),
            items: PhantomData,
        })
    }

    /// Appends `items`.
    pub fn push(&mut self, items: &[T]) -> Result<()> {
        let mut at = self.bytes();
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
                self.file()
                    .write_all(&bytes)
                    .with_context(|| format!("write {}", self.path.display()))?;
                self.chunks.push(Chunk {
                    at,
                    len: bytes.len(),
                    raw,
                    items: items.len(),
                });
                at += bytes.len() as u64;
            }
        }
        Ok(())
    }

    fn file(&self) -> &File {
        self.file.as_ref().expect("open until dropped")
    }

    fn load(&self, c: &Chunk) -> Result<Vec<T>> {
        let read = || -> Result<Vec<T>> {
            let mut bytes = vec![0; c.len];
            read_at(self.file(), &mut bytes, c.at)?;
            let items: Vec<T> = postcard::from_bytes(&zstd::bulk::decompress(&bytes, c.raw)?)?;
            ensure!(items.len() == c.items, "a chunk has the wrong length");
            Ok(items)
        };
        read().with_context(|| format!("read back {}", self.path.display()))
    }

    /// `f` of each chunk's items, in parallel; the results are in the list's order.
    pub fn map<R: Send>(&self, f: impl Fn(Vec<T>) -> R + Sync) -> Result<Vec<R>> {
        self.chunks
            .par_iter()
            .map(|c| self.load(c).map(&f))
            .collect()
    }

    /// The whole list, in order. Deletes the file.
    pub fn read(self) -> Result<Vec<T>> {
        let mut out = Vec::with_capacity(self.chunks.iter().map(|c| c.items).sum());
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
        self.chunks.iter().map(|c| c.len as u64).sum()
    }
}

impl<T> Drop for Spill<T> {
    fn drop(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(&self.path);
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
        let batches: Vec<_> = s.batches().map(Result::unwrap).collect();
        assert_eq!(batches.concat(), items);
        assert_eq!(s.read().unwrap(), items);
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
        s.file().set_len(100).unwrap();
        assert!(s.map(|v| v.len()).is_err());
    }
}

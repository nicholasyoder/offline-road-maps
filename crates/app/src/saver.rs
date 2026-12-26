//! Saves small files from a thread of its own ([`crate::files::write_bytes`]): `config.toml`
//! and the session. Each is flushed to the disk, which on a slow stick can take long enough
//! to be seen if the window waits for it.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

#[derive(Default)]
struct Queue {
    /// The files to write, oldest first; one asked for again is written once, as asked last.
    todo: Vec<(PathBuf, Vec<u8>)>,
    failed: Vec<(PathBuf, io::Error)>,
    quit: bool,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    asked: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Saver {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Saver {
    /// `wake` is called when a file could not be written, for [`Self::failed`] to be asked.
    pub fn start(wake: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("saver".into())
            .spawn(move || run(&s, &wake))
            .ok();
        Self { shared, thread }
    }

    /// Writes `bytes` to `path` soon.
    pub fn save(&self, path: PathBuf, bytes: Vec<u8>) {
        if self.thread.is_none() {
            // No thread to be had: here, then.
            if let Err(e) = crate::files::write_bytes(&path, &bytes) {
                self.shared.lock().failed.push((path, e));
            }
            return;
        }
        let mut q = self.shared.lock();
        match q.todo.iter_mut().find(|t| t.0 == path) {
            Some(t) => t.1 = bytes,
            None => q.todo.push((path, bytes)),
        }
        drop(q);
        self.shared.asked.notify_one();
    }

    /// The files that could not be written since last asked.
    pub fn failed(&self) -> Vec<(PathBuf, io::Error)> {
        std::mem::take(&mut self.shared.lock().failed)
    }

    /// Waits until everything asked for is written, and ends the thread.
    pub fn finish(&mut self) {
        self.shared.lock().quit = true;
        self.shared.asked.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.finish();
    }
}

fn run(shared: &Shared, wake: &impl Fn()) {
    let mut q = shared.lock();
    loop {
        if q.todo.is_empty() {
            if q.quit {
                return;
            }
            q = shared.asked.wait(q).unwrap_or_else(PoisonError::into_inner);
            continue;
        }
        let (path, bytes) = q.todo.remove(0);
        drop(q);
        let done = crate::files::write_bytes(&path, &bytes);
        q = shared.lock();
        if let Err(e) = done {
            q.failed.push((path, e));
            drop(q);
            wake();
            q = shared.lock();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_asked_is_written_and_failures_are_told() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        // A folder where the file should go: it cannot be written.
        std::fs::create_dir_all(b.join("x")).unwrap();
        let mut s = Saver::start(|| {});
        for i in 0..100 {
            s.save(a.clone(), format!("{i}").into_bytes());
        }
        s.save(b.clone(), b"no".to_vec());
        s.finish();
        assert_eq!(std::fs::read(&a).unwrap(), b"99");
        let failed = s.failed();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, b);
        assert!(s.failed().is_empty());
        // After the end it still writes.
        s.save(a.clone(), b"later".to_vec());
        assert_eq!(std::fs::read(&a).unwrap(), b"later");
    }
}

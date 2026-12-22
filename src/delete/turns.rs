//! How many threads may delete at the same time, per disk.

use std::collections::BTreeMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Condvar, Mutex};

use crate::dirfd::device;
use crate::options::Opts;

/// Default number of threads that delete on one disk (`-j` overrides it). unlink(2) mostly
/// waits on the file system, so on Linux more threads than CPUs keep it busy. macOS
/// serializes much of it, and more threads only fight over kernel locks (see docs/benchmarks.md).
const DELETE_THREADS: usize = if cfg!(target_os = "macos") { 4 } else { 16 };

impl Opts {
    /// How many threads may delete on one disk at the same time.
    pub fn delete_threads(&self) -> usize {
        match self.threads_set {
            true => self.threads,
            false => DELETE_THREADS,
        }
    }
}

/// The turns of every disk that something was deleted on, by device number.
static DISKS: Mutex<BTreeMap<u64, Arc<Turns>>> = Mutex::new(BTreeMap::new());

/// Every running delete on one disk takes turns, one per directory. In the TUI each keypress
/// starts a delete with its own workers; without a common limit 24 folders deleted one by
/// one meant 384 threads in unlink(2), more than 10x slower than one delete of all 24.
/// Each disk has its own turns, so a slow or hanging one does not hold up the others.
pub struct Turns {
    limit: usize,
    taken: Mutex<usize>,
    cv: Condvar,
}

/// A turn, given back when dropped.
pub struct Turn<'a>(&'a Turns);

impl Turns {
    pub fn new(limit: usize) -> Turns {
        Turns {
            limit,
            taken: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    /// The turns of the disk that the open directory `dir` is on. The first delete there
    /// sets the limit, which is the same for the whole process (`Opts::delete_threads`).
    pub fn on_disk_of(dir: &OwnedFd, limit: usize) -> Arc<Turns> {
        let dev = device(dir).unwrap_or(0); // unknown disks share one
        let mut disks = DISKS.lock().unwrap();
        disks
            .entry(dev)
            .or_insert_with(|| Arc::new(Turns::new(limit)))
            .clone()
    }

    /// Wait until fewer than `limit` turns are taken, by anyone, and take one.
    pub fn take(&self) -> Turn<'_> {
        let mut taken = self.taken.lock().unwrap();
        while *taken >= self.limit {
            taken = self.cv.wait(taken).unwrap();
        }
        *taken += 1;
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.taken.lock().unwrap() -= 1;
        self.0.cv.notify_one();
    }
}

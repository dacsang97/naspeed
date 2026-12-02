//! Machine-wide limits on concurrently running rustc processes, on top of
//! each cargo's own jobserver (which rustc keeps honouring): a cap of slots
//! (one per core by default), and memory admission that decides within it
//! how many run, reserving each job's learned peak before it starts (see
//! `admission`).
//!
//! Two classes of job share the slots. Foreground jobs are the builds
//! someone waits for. Background jobs (incremental warm-ups) use only idle
//! capacity: they start only while no foreground job holds or waits for a
//! permit, drop to the OS background band while one is active, and give
//! their slot and memory back (their rustc is killed and retried later) as
//! soon as a foreground job has to wait.
//!
//! Both signals are lock files in the slots dir, so a crashed process never
//! leaves one set: every foreground permit holds a shared lock on
//! `foreground.lock` for its lifetime, and on `starved.lock` while it waits
//! for a slot or for memory.

pub mod admission;
pub mod memory_probe;
pub mod peak_memory;
pub mod process_tree;
pub mod slot_pool;
mod tree_sampler;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::config::Settings;
use crate::store::key_lock::{self, FileLock, Mode};
use tree_sampler::TreeSampler;

/// How often a background job looks for idle capacity.
const BACKGROUND_POLL: Duration = Duration::from_millis(500);

struct PermitCapacity {
    // Field order matters: the reservation file goes before the slot lock
    // is released, so nobody reads it as belonging to the next holder.
    reservation: Option<ReservationFile>,
    _slot: Option<slot_pool::Slot>,
    _foreground: Option<FileLock>,
}

/// Held while a real rustc runs (passthrough or miss); hits never take one.
pub struct RustcPermit {
    sampler: Mutex<Option<TreeSampler>>,
    capacity: Mutex<Option<PermitCapacity>>,
    dir: PathBuf,
    background: bool,
    config_dir: PathBuf,
    job_key: Option<String>,
}

struct ReservationFile {
    dir: PathBuf,
    slot: usize,
    estimate: u64,
}

impl Drop for ReservationFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(admission::reservation_path(&self.dir, self.slot));
    }
}

impl RustcPermit {
    /// Tell the other wrappers which process holds this reservation, so they
    /// count only what its tree has not allocated yet; start watching the
    /// tree's footprint.
    pub fn started(&self, pid: u32) {
        if let Ok(cap) = self.capacity.lock()
            && let Some(r) = cap.as_ref().and_then(|c| c.reservation.as_ref())
        {
            let reservation = admission::Reservation {
                pid,
                estimate: r.estimate,
            };
            admission::write_reservation(&r.dir, r.slot, reservation);
        }
        if let Ok(mut sampler) = self.sampler.lock() {
            let band = self.background.then(|| self.dir.clone());
            *sampler = Some(TreeSampler::start(pid, band));
        }
    }

    /// Release the slot, reservation, and foreground lock immediately once
    /// rustc exits, then learn this job's peak (its whole tree's) for next time.
    pub fn finished(&self, child: &Child) {
        let sampled = self
            .sampler
            .lock()
            .ok()
            .and_then(|mut s| s.take())
            .map_or(0, TreeSampler::finish);
        let peak = if sampled > 0 {
            Some(sampled)
        } else {
            peak_memory::child_peak_bytes(child)
        };
        // Drop reservation & slot lock BEFORE SQLite I/O so waiting rustc jobs
        // can start immediately instead of blocking on peak recording.
        if let Ok(mut cap) = self.capacity.lock() {
            cap.take();
        }
        if let (Some(key), Some(peak)) = (&self.job_key, peak) {
            peak_memory::record(&self.config_dir, key, peak);
        }
    }

    /// A background job must give its capacity back now: a foreground job is
    /// waiting for a slot or for memory. Always false for foreground jobs.
    pub fn should_yield(&self) -> bool {
        self.background && foreground_starved(&self.dir)
    }
}

fn foreground_lock(dir: &Path) -> PathBuf {
    dir.join("foreground.lock")
}

fn starved_lock(dir: &Path) -> PathBuf {
    dir.join("starved.lock")
}

/// A foreground job holds the shared marker lock at `path`. The probe takes
/// the marker exclusively for an instant, so probes are serialized under
/// `probe.lock` (which foreground jobs never take): otherwise two background
/// jobs probing at once would each read the other's probe as a foreground
/// holder.
fn held(dir: &Path, path: &Path) -> bool {
    let _probe = key_lock::lock(&dir.join("probe.lock"), Mode::Exclusive).ok();
    matches!(key_lock::try_lock(path, Mode::Exclusive), Ok(None))
}

/// A foreground job holds a permit or waits for one.
pub fn foreground_active(dir: &Path) -> bool {
    held(dir, &foreground_lock(dir))
}

/// A foreground job waits for a slot or for memory.
pub fn foreground_starved(dir: &Path) -> bool {
    held(dir, &starved_lock(dir))
}

/// Take the shared starved lock once, the first time this job has to wait.
fn mark_starved(dir: &Path, guard: &mut Option<FileLock>) {
    if guard.is_none() {
        *guard = key_lock::lock(&starved_lock(dir), Mode::Shared).ok();
    }
}

/// Foreground: wait for a slot, then for memory admission. `args` are the
/// rustc arguments; they identify the job whose learned peak is reserved.
pub fn acquire(settings: &Settings, args: &[OsString]) -> RustcPermit {
    let job_key = peak_memory::job_key(args);
    let dir = settings.slots_dir();
    let _ = std::fs::create_dir_all(&dir);
    let foreground = key_lock::lock(&foreground_lock(&dir), Mode::Shared).ok();
    let mut starved = None;
    let slot = match slot_pool::try_acquire(&dir, settings.slots) {
        slot_pool::TryAcquire::Got(slot) => Some(slot),
        slot_pool::TryAcquire::Unusable => None,
        slot_pool::TryAcquire::AllBusy => {
            mark_starved(&dir, &mut starved);
            slot_pool::acquire(&dir, settings.slots)
        }
    };
    let mut reservation = None;
    if let Some(slot) = &slot {
        // Our slot is ours now; whatever its previous holder left is stale
        // (remove even when `min_free_mem_mb = 0` so other wrappers don't see it).
        let _ = std::fs::remove_file(admission::reservation_path(&dir, slot.index));
        // `min_free_mem_mb = 0` turns memory admission off.
        if settings.min_free_mem_mb > 0 {
            let estimate = peak_memory::estimate(&settings.config_dir, job_key.as_deref());
            let floor = settings.min_free_mem_mb.saturating_mul(1024 * 1024);
            let waited =
                admission::wait_admitted(&dir, settings.slots, slot.index, estimate, floor, || {
                    mark_starved(&dir, &mut starved)
                });
            if waited >= Duration::from_millis(100) {
                tracing::info!(waited_ms = waited.as_millis() as u64, job = ?job_key, "memory admission wait");
            }
            reservation = Some(ReservationFile {
                dir: dir.clone(),
                slot: slot.index,
                estimate,
            });
        }
    }
    drop(starved);
    RustcPermit {
        sampler: Mutex::new(None),
        capacity: Mutex::new(Some(PermitCapacity {
            reservation,
            _slot: slot,
            _foreground: foreground,
        })),
        dir,
        background: false,
        config_dir: settings.config_dir.clone(),
        job_key,
    }
}

/// Background: wait for idle capacity (no foreground job active, a free
/// slot, memory admitted at once) until `deadline`; `None` if it never came.
/// Never queues for a slot or for memory, so it never makes a foreground
/// job wait behind it.
pub fn acquire_background(
    settings: &Settings,
    args: &[OsString],
    deadline: Instant,
) -> Option<RustcPermit> {
    let job_key = peak_memory::job_key(args);
    let dir = settings.slots_dir();
    let estimate = peak_memory::estimate(&settings.config_dir, job_key.as_deref());
    let floor = settings.min_free_mem_mb.saturating_mul(1024 * 1024);
    while Instant::now() < deadline {
        if foreground_active(&dir) {
            std::thread::sleep(BACKGROUND_POLL);
            continue;
        }
        let slot = match slot_pool::try_acquire(&dir, settings.slots) {
            slot_pool::TryAcquire::Got(slot) => slot,
            slot_pool::TryAcquire::AllBusy => {
                std::thread::sleep(BACKGROUND_POLL);
                continue;
            }
            // Without a usable slot dir nothing can be coordinated; a
            // warm-up is optional, so it does not run.
            slot_pool::TryAcquire::Unusable => return None,
        };
        let _ = std::fs::remove_file(admission::reservation_path(&dir, slot.index));
        let mut reservation = None;
        if settings.min_free_mem_mb > 0 {
            if !admission::decide(&dir, settings.slots, slot.index, estimate, floor).ok {
                drop(slot);
                std::thread::sleep(BACKGROUND_POLL);
                continue;
            }
            reservation = Some(ReservationFile {
                dir: dir.clone(),
                slot: slot.index,
                estimate,
            });
        }
        return Some(RustcPermit {
            sampler: Mutex::new(None),
            capacity: Mutex::new(Some(PermitCapacity {
                reservation,
                _slot: Some(slot),
                _foreground: None,
            })),
            dir,
            background: true,
            config_dir: settings.config_dir.clone(),
            job_key,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(dir: &Path, slots: usize) -> Settings {
        let mut s = Settings::from_doc(dir.to_path_buf(), &toml_edit::DocumentMut::new());
        s.slots = slots;
        s.min_free_mem_mb = 0;
        s
    }

    #[test]
    fn background_waits_while_a_foreground_job_runs() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(dir.path(), 4);
        let fg = acquire(&s, &[]);
        assert!(foreground_active(&s.slots_dir()));
        // Three slots are free, yet a background job does not start.
        let started = Instant::now();
        let bg = acquire_background(&s, &[], Instant::now() + Duration::from_millis(700));
        assert!(bg.is_none());
        assert!(started.elapsed() >= Duration::from_millis(700));
        drop(fg);
        assert!(!foreground_active(&s.slots_dir()));
        let bg = acquire_background(&s, &[], Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(!bg.should_yield());
    }

    #[test]
    fn concurrent_probes_never_read_each_other_as_foreground() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let probes: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    (0..500).any(|_| foreground_active(&dir) || foreground_starved(&dir))
                })
            })
            .collect();
        for p in probes {
            assert!(!p.join().unwrap(), "a probe was read as a foreground job");
        }
    }

    #[test]
    fn a_starved_foreground_job_makes_background_yield() {
        let dir = tempfile::tempdir().unwrap();
        let s = settings(dir.path(), 1);
        let bg = acquire_background(&s, &[], Instant::now() + Duration::from_secs(5)).unwrap();
        assert!(!bg.should_yield());
        let s2 = s.clone();
        let fg = std::thread::spawn(move || {
            let started = Instant::now();
            let permit = acquire(&s2, &[]);
            (started.elapsed(), permit)
        });
        // The foreground job finds the only slot taken: it is starved, and
        // the background job sees that.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !bg.should_yield() {
            assert!(Instant::now() < deadline, "background never asked to yield");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(bg);
        let (waited, permit) = fg.join().unwrap();
        assert!(waited < Duration::from_secs(5));
        // Got its slot: no longer starved, still active.
        assert!(!foreground_starved(&s.slots_dir()));
        assert!(foreground_active(&s.slots_dir()));
        drop(permit);
    }
}

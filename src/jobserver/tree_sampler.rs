//! Watches a running job's process tree: records the largest footprint the
//! whole tree held at once (rustc plus its linker), which is what admission
//! reserves the next time the same job runs.
//!
//! For a background job it also keeps the tree's OS band in step with the
//! foreground: while a foreground build is active, every process of the tree
//! sits in the background band (macOS: efficiency cores, throttled I/O; set
//! per process because macOS does not pass it on to children); on an idle
//! machine the band is lifted again, so the job uses idle performance cores
//! at its nice level instead of crawling on the efficiency cores.

#[cfg(target_os = "macos")]
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use super::process_tree;

/// A rustc lives for seconds to minutes; five looks a second bound the
/// error on its peak to what it allocates in 200 ms, while the tree walk
/// (one `proc_listchildpids` per process) stays well under a millisecond.
const INTERVAL: Duration = Duration::from_millis(200);

pub struct TreeSampler {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl TreeSampler {
    /// `background`: the slots dir of a background job, whose foreground
    /// state decides the tree's band; `None` for a foreground job.
    pub fn start(root: u32, background: Option<PathBuf>) -> TreeSampler {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let handle = {
            let (stop, peak) = (stop.clone(), peak.clone());
            std::thread::Builder::new()
                .name("naspeed-tree-sampler".into())
                .spawn(move || {
                    #[cfg(target_os = "macos")]
                    let mut banded = HashMap::new();
                    let mut interval = Duration::from_millis(25);
                    while !stop.load(Ordering::Relaxed) {
                        let pids = process_tree::tree(root);
                        #[cfg(target_os = "macos")]
                        if let Some(dir) = &background {
                            keep_band(&pids, super::foreground_active(dir), &mut banded);
                        }
                        #[cfg(not(target_os = "macos"))]
                        let _ = &background;
                        peak.fetch_max(footprint(root, &pids), Ordering::Relaxed);
                        std::thread::park_timeout(interval);
                        interval = (interval * 2).min(INTERVAL);
                    }
                })
                .ok()
        };
        TreeSampler { stop, peak, handle }
    }

    /// Stop watching; the largest tree footprint seen (0 if none was read).
    pub fn finish(mut self) -> u64 {
        self.halt();
        self.peak.load(Ordering::Relaxed)
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for TreeSampler {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Put every process of the tree in (`quiet`) or out of the background
/// band, touching only those whose band differs from what was last set.
#[cfg(target_os = "macos")]
fn keep_band(pids: &[u32], quiet: bool, banded: &mut HashMap<u32, bool>) {
    for pid in pids {
        if banded.insert(*pid, quiet) != Some(quiet) {
            process_tree::set_background(*pid, quiet);
        }
    }
}

/// The sum of the tree's footprints, or the root's own lifetime peak when
/// that is larger (a spike between two looks).
fn footprint(root: u32, pids: &[u32]) -> u64 {
    let total: u64 = pids
        .iter()
        .filter_map(|p| process_tree::footprint_bytes(*p))
        .sum();
    total.max(process_tree::lifetime_peak_bytes(root).unwrap_or(0))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn records_the_peak_of_a_running_tree() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 1 & wait"])
            .spawn()
            .unwrap();
        let sampler = TreeSampler::start(child.id(), None);
        std::thread::sleep(Duration::from_millis(300));
        child.wait().unwrap();
        assert!(sampler.finish() > 0);
    }

    /// The task's base priority: 4 in the background band, 31 normal
    /// (getpriority(PRIO_DARWIN_PROCESS) only answers for the caller).
    #[cfg(target_os = "macos")]
    fn base_priority(pid: u32) -> Option<i32> {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: the buffer is a proc_taskinfo of `size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTASKINFO,
                0,
                &mut info as *mut _ as *mut libc::c_void,
                size,
            )
        };
        (n == size).then_some(info.pti_priority)
    }

    #[cfg(target_os = "macos")]
    fn wait_for_band(root: u32, quiet: bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            let tree = process_tree::tree(root);
            if tree.len() == 2
                && tree
                    .iter()
                    .all(|p| base_priority(*p).is_some_and(|b| (b <= 4) == quiet))
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// A background tree sits in the background band only while a
    /// foreground build is active, child processes included.
    #[cfg(target_os = "macos")]
    #[test]
    fn background_band_follows_the_foreground() {
        use crate::store::key_lock::{self, Mode};
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 5 & wait"])
            .spawn()
            .unwrap();
        let root = child.id();
        let sampler = TreeSampler::start(root, Some(dir.path().to_path_buf()));
        // Idle machine: no band.
        let idle = wait_for_band(root, false);
        // A foreground build starts: the whole tree drops to the band.
        let fg = key_lock::lock(&dir.path().join("foreground.lock"), Mode::Shared).unwrap();
        let quiet = wait_for_band(root, true);
        // It ends: the band is lifted again.
        drop(fg);
        let lifted = wait_for_band(root, false);
        drop(sampler);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            idle && quiet && lifted,
            "idle {idle} quiet {quiet} lifted {lifted}"
        );
    }
}

//! Memory admission: a rustc starts only when the memory it is expected to
//! need fits next to what already-running rustc are still expected to grab.
//!
//! A one-shot "is there enough free memory?" check admits every wrapper that
//! starts in the same instant, because none of them has allocated yet. So
//! each admitted rustc leaves a reservation next to its slot lock
//! (`<slots>/<i>.res`: child pid and estimate), and decisions are taken one
//! at a time under `<slots>/admit.lock`. A reservation counts only while its
//! slot lock is held, so a killed wrapper never leaves one behind.
//!
//! The charge for a running job is its grant not yet realized: its estimate
//! less the footprint its whole process tree (rustc, the linker it runs)
//! holds now, which is already gone from "available". A job granted but not
//! yet spawned is charged its whole estimate.
//!
//! Besides the budget, a new rustc waits while the machine is pushing pages
//! to swap (swap-outs grew within the last few seconds) or the kernel
//! reports critical pressure. Swap in use is not a reason to wait; swap
//! growing is.
//!
//! Progress is guaranteed: with no other admitted rustc running, the next
//! one starts whatever the memory state (there is nothing to wait for).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{memory_probe, process_tree, slot_pool};
use crate::store::key_lock::{self, Mode};

/// One admitted rustc, as seen by the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reservation {
    /// The rustc child, 0 until it is spawned.
    pub pid: u32,
    pub estimate: u64,
}

pub fn reservation_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("{slot}.res"))
}

fn parse(text: &str) -> Option<Reservation> {
    let mut it = text.split_whitespace();
    Some(Reservation {
        pid: it.next()?.parse().ok()?,
        estimate: it.next()?.parse().ok()?,
    })
}

pub fn write_reservation(dir: &Path, slot: usize, r: Reservation) {
    let path = reservation_path(dir, slot);
    let tmp = dir.join(format!("{slot}.res.tmp.{}", std::process::id()));
    let content = format!("{} {}\n", r.pid, r.estimate);
    if std::fs::write(&tmp, content).is_ok() {
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Reservations of slots other than `mine` whose holder is alive. Stale files
/// (slot no longer held) are removed.
pub fn live_reservations(dir: &Path, slots: usize, mine: Option<usize>) -> Vec<Reservation> {
    let mut out = Vec::new();
    for i in (0..slots).filter(|i| Some(*i) != mine) {
        let path = reservation_path(dir, i);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match key_lock::try_lock(&slot_pool::slot_path(dir, i), Mode::Exclusive) {
            Ok(None) => {
                // Held: a default-sized reservation if the file is mid-write.
                out.push(parse(&text).unwrap_or(Reservation {
                    pid: 0,
                    estimate: super::peak_memory::DEFAULT_ESTIMATE_BYTES,
                }));
            }
            Ok(Some(_free)) => {
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => {}
        }
    }
    out
}

/// Memory the admitted rustc are still expected to take: each one's
/// estimate minus what it already holds (already out of "available").
pub fn outstanding(others: &[Reservation], rss: impl Fn(u32) -> Option<u64>) -> u64 {
    others
        .iter()
        .map(|r| {
            let used = if r.pid == 0 {
                0
            } else {
                rss(r.pid).unwrap_or(0)
            };
            r.estimate.saturating_sub(used)
        })
        .sum()
}

/// Tree footprint for admission: an exited process contributes 0 remaining
/// demand (`Some(u64::MAX)` saturates its estimate to 0) instead of spiking
/// back to 100% of its reservation during teardown.
fn live_tree_footprint(pid: u32) -> Option<u64> {
    match process_tree::tree_footprint_bytes(pid) {
        Some(bytes) => Some(bytes),
        None if !pid_alive(pid) => Some(u64::MAX),
        None => None,
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only probes process existence.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

/// The admission rule, free of OS calls so it can be tested.
pub fn fits(
    others_running: bool,
    pressure: bool,
    available: Option<u64>,
    outstanding: u64,
    estimate: u64,
    floor: u64,
) -> bool {
    if !others_running {
        return true;
    }
    if pressure {
        return false;
    }
    match available {
        Some(avail) => avail >= outstanding.saturating_add(estimate).saturating_add(floor),
        // No reading on this platform: the slot count is the only limit.
        None => true,
    }
}

/// Swap-outs of at least this much within one window mean "swapping now".
const SWAP_GROWTH_BYTES: u64 = 16 * 1024 * 1024;
/// Swap-outs are compared against a sample at least this old ...
const SWAP_WINDOW_MS: u64 = 3_000;
/// ... and a sample older than this says nothing about now.
const SWAP_STALE_MS: u64 = 15_000;
/// After swap grew, new rustc wait at least this long.
const SWAP_HOLD_MS: u64 = 10_000;

/// Machine-wide swap-out counter as last sampled by some wrapper, kept in
/// `<slots>/swap.watch` so separate wrapper processes share one window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SwapSample {
    pub at_ms: u64,
    pub swapped_out: u64,
    /// Swap grew recently: hold new rustc until this time.
    pub hold_until_ms: u64,
}

impl SwapSample {
    fn parse(text: &str) -> Option<SwapSample> {
        let mut it = text.split_whitespace().map(|v| v.parse::<u64>().ok());
        Some(SwapSample {
            at_ms: it.next()??,
            swapped_out: it.next()??,
            hold_until_ms: it.next()??,
        })
    }
}

/// The swap rule, free of OS calls: the next sample to keep, and whether
/// the machine counts as swapping at `now_ms`.
pub fn swap_growth(prev: Option<SwapSample>, now_ms: u64, swapped_out: u64) -> (SwapSample, bool) {
    // On wall-clock rollback (`now_ms < p.at_ms`), discard any future hold so
    // a clock jump never stalls builds indefinitely.
    let hold_from_prev = prev
        .filter(|p| now_ms >= p.at_ms)
        .map_or(0, |p| p.hold_until_ms.min(now_ms.saturating_add(SWAP_HOLD_MS)));
    let fresh = SwapSample {
        at_ms: now_ms,
        swapped_out,
        hold_until_ms: hold_from_prev,
    };
    let Some(prev) = prev.filter(|p| now_ms >= p.at_ms && now_ms - p.at_ms <= SWAP_STALE_MS) else {
        // Nothing recent to compare with: start a new window.
        return (fresh, now_ms < fresh.hold_until_ms);
    };
    let grew = swapped_out.saturating_sub(prev.swapped_out) >= SWAP_GROWTH_BYTES;
    let hold_until_ms = if grew {
        now_ms + SWAP_HOLD_MS
    } else {
        prev.hold_until_ms
    };
    let next = if grew || now_ms - prev.at_ms >= SWAP_WINDOW_MS {
        SwapSample {
            hold_until_ms,
            ..fresh
        }
    } else {
        SwapSample {
            hold_until_ms,
            ..prev
        }
    };
    (next, now_ms < hold_until_ms)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether swap is growing, read and updated under the caller's admit lock.
fn swapping(dir: &Path) -> bool {
    let Some(swapped_out) = memory_probe::swapped_out_bytes() else {
        return false;
    };
    let path = dir.join("swap.watch");
    let prev = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| SwapSample::parse(&t));
    let (next, swapping) = swap_growth(prev, now_ms(), swapped_out);
    if prev != Some(next) {
        let _ = std::fs::write(
            &path,
            format!(
                "{} {} {}\n",
                next.at_ms, next.swapped_out, next.hold_until_ms
            ),
        );
    }
    swapping
}

/// One admission decision and what it was based on.
#[derive(Debug, Clone, Copy)]
pub struct Decision {
    pub ok: bool,
    pub running: usize,
    pub pressure: bool,
    pub available: Option<u64>,
    pub outstanding: u64,
}

/// Decide once, under `admit.lock`; on success the reservation is written
/// before the lock is released.
pub fn decide(dir: &Path, slots: usize, slot: usize, estimate: u64, floor: u64) -> Decision {
    let _admit = key_lock::lock(&dir.join("admit.lock"), Mode::Exclusive).ok();
    let others = live_reservations(dir, slots, Some(slot));
    let pending = outstanding(&others, live_tree_footprint);
    // Sampled on every decision, so the window stays current during a build.
    let swapping = swapping(dir);
    let pressure = !others.is_empty() && (swapping || memory_probe::under_pressure());
    let available = memory_probe::available_bytes();
    let ok = fits(
        !others.is_empty(),
        pressure,
        available,
        pending,
        estimate,
        floor,
    );
    if ok {
        write_reservation(dir, slot, Reservation { pid: 0, estimate });
    }
    Decision {
        ok,
        running: others.len(),
        pressure,
        available,
        outstanding: pending,
    }
}

/// Block until this rustc may start, then leave its reservation. Returns
/// how long it waited. `blocked` runs after every refusal (the caller
/// advertises that a foreground job is starved).
pub fn wait_admitted(
    dir: &Path,
    slots: usize,
    slot: usize,
    estimate: u64,
    floor: u64,
    mut blocked: impl FnMut(),
) -> Duration {
    let start = Instant::now();
    let mut delay = Duration::from_millis(50);
    let mut next_log = Duration::from_secs(30);
    loop {
        let d = decide(dir, slots, slot, estimate, floor);
        if d.ok {
            return start.elapsed();
        }
        blocked();
        let waited = start.elapsed();
        if waited >= next_log {
            tracing::info!(
                waited_s = waited.as_secs(),
                running = d.running,
                pressure = d.pressure,
                available_mb = d.available.map(|a| a / (1024 * 1024)),
                outstanding_mb = d.outstanding / (1024 * 1024),
                estimate_mb = estimate / (1024 * 1024),
                "waiting for memory"
            );
            next_log += Duration::from_secs(30);
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn alone_always_runs() {
        assert!(fits(false, true, Some(0), 0, 4 * GB, GB));
    }

    #[test]
    fn pressure_blocks_when_others_run() {
        assert!(!fits(true, true, Some(64 * GB), 0, GB, GB));
    }

    #[test]
    fn reservations_of_running_jobs_count() {
        // 3 GiB available, one 1.2 GiB job that has not allocated yet.
        let others = [Reservation {
            pid: 0,
            estimate: 1200 * 1024 * 1024,
        }];
        let pending = outstanding(&others, |_| None);
        assert!(!fits(
            true,
            false,
            Some(3 * GB),
            pending,
            1200 * 1024 * 1024,
            GB
        ));
        // Once it holds 1 GiB, only 200 MiB of it is still to come.
        let others = [Reservation {
            pid: 7,
            estimate: 1200 * 1024 * 1024,
        }];
        let pending = outstanding(&others, |_| Some(GB));
        assert_eq!(pending, 176 * 1024 * 1024);
        assert!(fits(true, false, Some(3 * GB), pending, GB, GB));
    }

    #[test]
    fn a_burst_of_grants_cannot_overcommit() {
        // 4 GiB available, 1 GiB floor, eight 512 MiB jobs granted in the same
        // instant (none spawned yet): only as many as the budget holds start.
        let mut granted: Vec<Reservation> = Vec::new();
        for _ in 0..8 {
            let pending = outstanding(&granted, |_| None);
            if fits(
                !granted.is_empty(),
                false,
                Some(4 * GB),
                pending,
                GB / 2,
                GB,
            ) {
                granted.push(Reservation {
                    pid: 0,
                    estimate: GB / 2,
                });
            }
        }
        assert_eq!(granted.len(), 6);
    }

    #[test]
    fn realized_footprint_is_not_charged_twice() {
        // Each running job's tree already holds part of its grant (and that
        // part is already gone from "available"); only the rest is charged.
        // A tree past its estimate is charged nothing, never negative.
        let others = [
            Reservation {
                pid: 1,
                estimate: GB,
            },
            Reservation {
                pid: 2,
                estimate: GB / 2,
            },
            Reservation {
                pid: 3,
                estimate: GB / 4,
            },
        ];
        let tree = |pid| match pid {
            1 => Some(GB / 4),
            2 => Some(GB),
            _ => None,
        };
        assert_eq!(outstanding(&others, tree), 3 * GB / 4 + GB / 4);
    }

    #[test]
    fn swapping_holds_new_jobs_for_a_while() {
        const MB: u64 = 1024 * 1024;
        // No earlier sample: a window starts, nothing is known to grow.
        let (s, swapping) = swap_growth(None, 1_000, 500 * MB);
        assert!(!swapping);
        assert_eq!(s.at_ms, 1_000);
        // Swap in use but flat: not swapping, and the window base stays
        // until it is old enough to roll.
        let (s, swapping) = swap_growth(Some(s), 2_000, 500 * MB);
        assert!(!swapping);
        assert_eq!(s.at_ms, 1_000);
        let (s, swapping) = swap_growth(Some(s), 4_500, 500 * MB + MB);
        assert!(!swapping);
        assert_eq!(s.at_ms, 4_500);
        // 32 MiB swapped out within the window: hold.
        let (s, swapping) = swap_growth(Some(s), 5_000, 533 * MB);
        assert!(swapping);
        assert_eq!(s.hold_until_ms, 15_000);
        // Still held while flat again, released after the hold.
        let (s, swapping) = swap_growth(Some(s), 9_000, 533 * MB);
        assert!(swapping);
        let (_, swapping) = swap_growth(Some(s), 15_001, 533 * MB);
        assert!(!swapping);
        // A stale sample is not compared with, but its hold is kept.
        let held = SwapSample {
            at_ms: 0,
            swapped_out: 0,
            hold_until_ms: 50_000,
        };
        let (s, swapping) = swap_growth(Some(held), 40_000, 900 * MB);
        assert!(swapping);
        assert_eq!((s.at_ms, s.swapped_out), (40_000, 900 * MB));
        assert_eq!(
            SwapSample::parse("1 2 3"),
            Some(SwapSample {
                at_ms: 1,
                swapped_out: 2,
                hold_until_ms: 3
            })
        );
        assert_eq!(SwapSample::parse("1 x"), None);
    }

    #[test]
    fn unknown_platform_falls_back_to_slots() {
        assert!(fits(true, false, None, 10 * GB, GB, GB));
    }

    #[test]
    fn reservations_live_only_while_their_slot_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let held = slot_pool::acquire(dir.path(), 3).unwrap();
        let r = Reservation {
            pid: 42,
            estimate: 7,
        };
        write_reservation(dir.path(), held.index, r);
        // A file whose slot nobody holds is stale.
        let free = (0..3).find(|i| *i != held.index).unwrap();
        write_reservation(dir.path(), free, r);
        assert_eq!(live_reservations(dir.path(), 3, None), vec![r]);
        assert!(!reservation_path(dir.path(), free).exists());
        // Our own slot is never counted against ourselves.
        assert!(live_reservations(dir.path(), 3, Some(held.index)).is_empty());
    }

    #[test]
    fn second_job_waits_until_first_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let a = slot_pool::acquire(dir.path(), 2).unwrap();
        // Nothing else running: admitted at once despite an absurd floor.
        wait_admitted(dir.path(), 2, a.index, GB, u64::MAX / 4, || {});
        let path = dir.path().to_path_buf();
        let waiter = std::thread::spawn(move || {
            let b = slot_pool::acquire(&path, 2).unwrap();
            wait_admitted(&path, 2, b.index, GB, u64::MAX / 4, || {})
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiter.is_finished());
        drop(a);
        let waited = waiter.join().unwrap();
        assert!(waited >= Duration::from_millis(300));
    }

    #[test]
    fn swap_growth_clears_hold_on_clock_rollback() {
        let held = SwapSample {
            at_ms: 100_000,
            swapped_out: 500 * 1024 * 1024,
            hold_until_ms: 110_000,
        };
        // Clock jumps backward to 50_000: must not stay held for 60 seconds.
        let (next, swapping) = swap_growth(Some(held), 50_000, 500 * 1024 * 1024);
        assert!(!swapping);
        assert_eq!(next.hold_until_ms, 0);
        assert_eq!(next.at_ms, 50_000);
    }
}

//! Memory held by one process and everything it started: rustc plus the
//! linker it runs, or a compiler a build script spawned. Admission charges a
//! job for the whole tree, because a rustc that is "done" allocating can
//! still have a 1 GB `ld` under it.
//!
//! The measure is the one the kernel's own accounting uses:
//! - macOS: `phys_footprint` (`proc_pid_rusage`), the number Activity
//!   Monitor shows. Dirty and compressed pages count; clean file pages that
//!   every rustc maps (`librustc_driver`) do not, so concurrent rustc are
//!   not each charged for one shared dylib.
//! - Linux: resident anonymous memory (`statm` resident less shared), the
//!   closest cheap equivalent.
//! - Windows: the working set; children are not walked.

/// More processes than this under one rustc means something odd (a build
/// script fork bomb); stop walking rather than spend time on it.
const MAX_TREE: usize = 256;

#[cfg(target_os = "macos")]
mod imp {
    fn rusage(pid: u32) -> Option<libc::rusage_info_v4> {
        let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        // SAFETY: the buffer is a rusage_info_v4, as RUSAGE_INFO_V4 asks.
        let rc = unsafe {
            libc::proc_pid_rusage(
                pid as libc::c_int,
                libc::RUSAGE_INFO_V4,
                &mut info as *mut _ as *mut libc::rusage_info_t,
            )
        };
        (rc == 0).then_some(info)
    }

    pub fn footprint_bytes(pid: u32) -> Option<u64> {
        rusage(pid).map(|i| i.ri_phys_footprint)
    }

    pub fn lifetime_peak_bytes(pid: u32) -> Option<u64> {
        rusage(pid).map(|i| i.ri_lifetime_max_phys_footprint)
    }

    pub fn child_pids(pid: u32) -> Vec<u32> {
        let mut buf: Vec<libc::pid_t> = vec![0; 32];
        loop {
            let bytes = (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
            // SAFETY: the buffer holds `bytes` bytes; the call returns a pid count.
            let n = unsafe {
                libc::proc_listchildpids(pid as libc::pid_t, buf.as_mut_ptr().cast(), bytes)
            };
            if n <= 0 {
                return Vec::new();
            }
            let n = n as usize;
            // A full buffer may have been cut short: ask again with more room.
            if n >= buf.len() && buf.len() < super::MAX_TREE {
                buf.resize(buf.len() * 4, 0);
                continue;
            }
            return buf[..n.min(buf.len())]
                .iter()
                .filter(|p| **p > 0)
                .map(|p| *p as u32)
                .collect();
        }
    }

    /// Background band (`on`): lowest CPU priority, throttled disk I/O, and
    /// on Apple silicon the efficiency cores only; `off` leaves it. Set this
    /// way (from outside) it is not passed on to children, so it is set on
    /// each process of a tree. A band a process inherited from its parent
    /// cannot be lifted from outside, so `lower_child_priority` never sets one.
    pub fn set_background(pid: u32, on: bool) {
        let band = if on { libc::PRIO_DARWIN_BG } else { 0 };
        // SAFETY: plain libc call; failure (process gone) is harmless.
        unsafe {
            libc::setpriority(libc::PRIO_DARWIN_PROCESS, pid as libc::id_t, band);
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    fn page_size() -> u64 {
        // SAFETY: plain libc call.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page > 0 { page as u64 } else { 4096 }
    }

    pub fn footprint_bytes(pid: u32) -> Option<u64> {
        let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        super::anon_resident_bytes(&statm, page_size())
    }

    pub fn lifetime_peak_bytes(_pid: u32) -> Option<u64> {
        None
    }

    pub fn child_pids(pid: u32) -> Vec<u32> {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for task in tasks.flatten() {
            if let Ok(text) = std::fs::read_to_string(task.path().join("children")) {
                out.extend(
                    text.split_whitespace()
                        .filter_map(|p| p.parse::<u32>().ok()),
                );
            }
        }
        out
    }

    /// `SCHED_IDLE`: runs only when a CPU has nothing else to do, so it
    /// costs nothing on an idle machine and stays on whatever `on` says.
    /// Inherited by children, so setting it on the job's root covers its tree.
    pub fn set_background(pid: u32, _on: bool) {
        let param = libc::sched_param { sched_priority: 0 };
        // SAFETY: plain libc call; failure (process gone) is harmless.
        unsafe {
            libc::sched_setscheduler(pid as libc::pid_t, libc::SCHED_IDLE, &param);
        }
    }
}

#[cfg(windows)]
mod imp {
    pub fn footprint_bytes(pid: u32) -> Option<u64> {
        super::super::memory_probe::process_rss_bytes(pid)
    }
    pub fn lifetime_peak_bytes(_pid: u32) -> Option<u64> {
        None
    }
    pub fn child_pids(_pid: u32) -> Vec<u32> {
        Vec::new()
    }
    pub fn set_background(_pid: u32, _on: bool) {}
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    pub fn footprint_bytes(_pid: u32) -> Option<u64> {
        None
    }
    pub fn lifetime_peak_bytes(_pid: u32) -> Option<u64> {
        None
    }
    pub fn child_pids(_pid: u32) -> Vec<u32> {
        Vec::new()
    }
    pub fn set_background(_pid: u32, _on: bool) {}
}

pub use imp::{child_pids, footprint_bytes, lifetime_peak_bytes, set_background};

/// Start `cmd` as a background job's process: nice 15, and on Linux
/// `SCHED_IDLE` as well, both inherited by everything it starts and costing
/// nothing on an idle machine (Windows: below-normal priority class). Only
/// the child gets them: the naspeed process coordinating the job takes the
/// slots dir's locks (`admit.lock`, the foreground probe), and holding one
/// of those while descheduled at idle priority would stall every
/// foreground wrapper waiting for it. On macOS the background band is not
/// set here either: one inherited from the parent could not be lifted while
/// the machine is idle, so `tree_sampler` sets it per process of the tree.
pub fn lower_child_priority(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: only async-signal-safe syscalls between fork and exec;
        // their failure leaves the child at normal priority.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 15);
                #[cfg(target_os = "linux")]
                {
                    let param = libc::sched_param { sched_priority: 0 };
                    libc::sched_setscheduler(0, libc::SCHED_IDLE, &param);
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS);
    }
}

/// `root` and every process below it, breadth first, at most `MAX_TREE`.
pub fn tree(root: u32) -> Vec<u32> {
    let mut out = vec![root];
    let mut next = 0;
    while next < out.len() && out.len() < MAX_TREE {
        let children = child_pids(out[next]);
        for child in children {
            if out.len() >= MAX_TREE {
                break;
            }
            if !out.contains(&child) {
                out.push(child);
            }
        }
        next += 1;
    }
    out
}

/// SIGKILL every descendant of `child`, then `child` itself, and reap it,
/// so a killed rustc leaves no linker running on. Descendants are listed
/// before anything is signalled: a dead parent's children are re-parented.
pub fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    for pid in tree(child.id()).into_iter().skip(1).rev() {
        if let Ok(pid) = libc::pid_t::try_from(pid) {
            // SAFETY: plain libc call on a pid of our own tree.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Footprint of `root` plus all its descendants. `None` when `root` itself
/// cannot be read (gone, or no reading on this platform); a descendant that
/// exits mid-walk counts as 0.
pub fn tree_footprint_bytes(root: u32) -> Option<u64> {
    let own = footprint_bytes(root)?;
    let rest: u64 = tree(root)
        .into_iter()
        .skip(1)
        .filter_map(footprint_bytes)
        .sum();
    Some(own.saturating_add(rest))
}

/// `statm` (pages): resident less shared, i.e. anonymous resident memory.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn anon_resident_bytes(statm: &str, page: u64) -> Option<u64> {
    let mut fields = statm.split_whitespace().skip(1);
    let resident: u64 = fields.next()?.parse().ok()?;
    let shared: u64 = fields.next()?.parse().ok()?;
    Some(resident.saturating_sub(shared) * page)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The child runs at nice 15; the caller keeps its own priority.
    #[cfg(unix)]
    #[test]
    fn only_the_child_gets_the_low_priority() {
        let nice = |pid: &str| {
            let out = std::process::Command::new("ps")
                .args(["-o", "nice=", "-p", pid])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let own = nice(&std::process::id().to_string());
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "ps -o nice= -p $$"]);
        lower_child_priority(&mut cmd);
        let out = cmd.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "15");
        assert_eq!(nice(&std::process::id().to_string()), own);
    }

    #[test]
    fn statm_is_resident_less_shared() {
        assert_eq!(
            anon_resident_bytes("1000 300 100 5 0 200 0", 4096),
            Some(200 * 4096)
        );
        assert_eq!(anon_resident_bytes("garbage", 4096), None);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn own_footprint_is_readable() {
        let own = footprint_bytes(std::process::id()).expect("own footprint");
        assert!(own > 0);
    }

    /// A shell with a child of its own: the tree sees both levels, and the
    /// tree's footprint is at least the root's.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn tree_includes_grandchildren() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 5 & sleep 5 & wait"])
            .spawn()
            .unwrap();
        let root = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut seen = Vec::new();
        while std::time::Instant::now() < deadline {
            seen = tree(root);
            if seen.len() >= 3 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let own = footprint_bytes(root);
        let total = tree_footprint_bytes(root);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(seen[0], root);
        assert!(total.unwrap() >= own.unwrap());
    }

    #[test]
    fn missing_process_has_no_footprint() {
        // Pid numbers this high are not handed out.
        assert_eq!(tree_footprint_bytes(u32::MAX / 2), None);
        assert_eq!(tree(u32::MAX / 2), vec![u32::MAX / 2]);
    }
}

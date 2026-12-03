//! What each rustc job needed last time. After every compile the wrapper
//! records the peak footprint of the child's process tree (rustc and the
//! linker it ran; see `tree_sampler`), keyed by the job's shape (crate,
//! test harness or not, full build or metadata only, opt level). Admission
//! reserves that much before the next run of the same job starts.
//!
//! Kept machine-wide in `<config dir>/rustc-memory.sqlite`: memory is a
//! machine resource, unlike the per-volume artifact stores.

use std::ffi::OsString;
use std::path::Path;
use std::process::Child;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

/// Reserved for a job never seen before while too few jobs are known to
/// say what is typical. Most crates need far less; the big ones are learned
/// after their first build.
pub const DEFAULT_ESTIMATE_BYTES: u64 = 512 * 1024 * 1024;
/// With at least this many learned jobs, an unknown job reserves what 9 in
/// 10 known jobs stay under (between the two bounds) instead of the default:
/// a cold build of a new project is then not held to a few jobs at a time
/// by 512 MiB reservations for crates that need 80 MiB.
const TYPICAL_MIN_SAMPLES: i64 = 32;
const TYPICAL_FLOOR_BYTES: u64 = 128 * 1024 * 1024;

/// Identity of a rustc job for memory purposes. `None` when the arguments
/// carry no crate name (`rustc -vV` probes and the like).
pub fn job_key(args: &[OsString]) -> Option<String> {
    let mut crate_name = None;
    let mut test = false;
    let mut bin = false;
    let mut link = false;
    let mut opt = "0".to_owned();
    let mut it = args.iter().map(|a| a.to_string_lossy());
    while let Some(arg) = it.next() {
        match arg.as_ref() {
            "--crate-name" => crate_name = it.next().map(|v| v.into_owned()),
            "--crate-type" => {
                if let Some(v) = it.next()
                    && v.split(',').any(|k| k == "bin")
                {
                    bin = true;
                }
            }
            "--emit" => {
                if let Some(v) = it.next()
                    && v.split(',').any(|k| k == "link")
                {
                    link = true;
                }
            }
            "--test" => test = true,
            "-C" => {
                if let Some(v) = it.next()
                    && let Some(level) = v.strip_prefix("opt-level=")
                {
                    opt = level.to_owned();
                }
            }
            a => {
                if let Some(name) = a.strip_prefix("--crate-name=") {
                    crate_name = Some(name.to_owned());
                } else if let Some(ct) = a.strip_prefix("--crate-type=") {
                    if ct.split(',').any(|k| k == "bin") {
                        bin = true;
                    }
                } else if let Some(emit) = a.strip_prefix("--emit=") {
                    if emit.split(',').any(|k| k == "link") {
                        link = true;
                    }
                } else if let Some(level) = a.strip_prefix("-Copt-level=") {
                    opt = level.to_owned();
                }
            }
        }
    }
    let kind = if test {
        "test"
    } else if bin {
        "bin"
    } else {
        "lib"
    };
    let emit = if link { "link" } else { "meta" };
    crate_name.map(|c| format!("{c}:{kind}:{emit}:o{opt}"))
}

fn open_readonly(config_dir: &Path) -> rusqlite::Result<Connection> {
    let path = config_dir.join("rustc-memory.sqlite");
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(500))?;
    Ok(conn)
}

fn open_rw(config_dir: &Path) -> rusqlite::Result<Connection> {
    let _ = std::fs::create_dir_all(config_dir);
    let path = config_dir.join("rustc-memory.sqlite");
    let existed = path.is_file();
    let conn = Connection::open(&path)?;
    conn.busy_timeout(Duration::from_secs(2))?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    if !existed {
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    ensure_schema(&conn)?;
    Ok(conn)
}

fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS peaks (
             key TEXT PRIMARY KEY,
             peak_bytes INTEGER NOT NULL,
             samples INTEGER NOT NULL DEFAULT 1,
             updated INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS peaks_by_bytes ON peaks(peak_bytes);",
    )
}

/// Learned peak for `key`; for an unknown job the typical learned peak, or
/// the default when too little is known or the database is unreadable.
pub fn estimate(config_dir: &Path, key: Option<&str>) -> u64 {
    let Ok(conn) = open_readonly(config_dir) else {
        return DEFAULT_ESTIMATE_BYTES;
    };
    let known = key.and_then(|k| {
        conn.query_row("SELECT peak_bytes FROM peaks WHERE key = ?1", [k], |r| {
            r.get::<_, i64>(0)
        })
        .optional()
        .ok()
        .flatten()
    });
    match known {
        Some(b) => b.max(0) as u64,
        None => typical_peak(&conn).unwrap_or(DEFAULT_ESTIMATE_BYTES),
    }
}

/// The 90th percentile of learned peaks, clamped to
/// `[TYPICAL_FLOOR_BYTES, DEFAULT_ESTIMATE_BYTES]`.
fn typical_peak(conn: &Connection) -> Option<u64> {
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM peaks", [], |r| r.get(0))
        .ok()?;
    if count < TYPICAL_MIN_SAMPLES {
        return None;
    }
    let p90: i64 = conn
        .query_row(
            "SELECT peak_bytes FROM peaks ORDER BY peak_bytes LIMIT 1 OFFSET ?1",
            [count * 9 / 10],
            |r| r.get(0),
        )
        .ok()?;
    Some((p90.max(0) as u64).clamp(TYPICAL_FLOOR_BYTES, DEFAULT_ESTIMATE_BYTES))
}

/// New stored peak: jump straight up to a bigger sample (under-reserving is
/// what causes swapping), decay slowly towards a smaller one (a crate that
/// shrank should eventually stop over-reserving).
pub fn blend(old: u64, sample: u64) -> u64 {
    if sample >= old {
        sample
    } else {
        old - (old - sample) / 8
    }
}

/// Remember `sample` for `key`. Failures are ignored: learning is an
/// optimisation, never a reason to fail a build.
pub fn record(config_dir: &Path, key: &str, sample: u64) {
    let result = (|| -> rusqlite::Result<()> {
        let conn = open_rw(config_dir)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let sample = sample.min(i64::MAX as u64) as i64;
        // Single atomic upsert+blend avoids a SELECT/UPDATE TOCTOU race and
        // matches `blend(old, sample)`.
        conn.execute(
            "INSERT INTO peaks (key, peak_bytes, samples, updated) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(key) DO UPDATE SET
               peak_bytes = CASE
                 WHEN excluded.peak_bytes >= peaks.peak_bytes THEN excluded.peak_bytes
                 ELSE peaks.peak_bytes - (peaks.peak_bytes - excluded.peak_bytes) / 8
               END,
               samples = peaks.samples + 1,
               updated = excluded.updated",
            params![key, sample, now],
        )?;
        Ok(())
    })();
    if let Err(e) = result {
        tracing::debug!(key, "rustc peak not recorded: {e}");
    }
}

/// The `n` jobs with the largest learned peaks, for `naspeed status`.
pub fn heaviest(config_dir: &Path, n: usize) -> Vec<(String, u64)> {
    let Ok(conn) = open_readonly(config_dir) else {
        return Vec::new();
    };
    let Ok(mut stmt) =
        conn.prepare("SELECT key, peak_bytes FROM peaks ORDER BY peak_bytes DESC LIMIT ?1")
    else {
        return Vec::new();
    };
    stmt.query_map([n as i64], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
    })
    .map(|rows| rows.filter_map(Result::ok).collect())
    .unwrap_or_default()
}

/// Peak resident size of a child that has been waited for: the fallback
/// when the tree sampler read nothing (a job shorter than one look).
///
/// Unix: `RUSAGE_CHILDREN` is the largest peak of all waited-for children
/// of this process (and their waited-for descendants, so the linker rustc
/// runs is included). The wrapper's only sizeable child is rustc.
#[cfg(unix)]
pub fn child_peak_bytes(_child: &Child) -> Option<u64> {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) } != 0 {
        return None;
    }
    let max = usage.ru_maxrss.max(0) as u64;
    // Bytes on macOS, KiB elsewhere.
    Some(if cfg!(target_os = "macos") {
        max
    } else {
        max * 1024
    })
}

/// Windows: the peak working set of the exited child, read from its handle.
#[cfg(windows)]
pub fn child_peak_bytes(child: &Child) -> Option<u64> {
    super::memory_probe::child_working_set(child).map(|(_, peak)| peak)
}

#[cfg(not(any(unix, windows)))]
pub fn child_peak_bytes(_child: &Child) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn key_separates_test_link_and_opt_level() {
        let lib = args(&[
            "--crate-name",
            "api",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=3",
        ]);
        assert_eq!(job_key(&lib).as_deref(), Some("api:lib:link:o3"));
        let test = args(&["--crate-name", "api", "--emit=dep-info,link", "--test"]);
        assert_eq!(job_key(&test).as_deref(), Some("api:test:link:o0"));
        let check = args(&[
            "--crate-name",
            "api",
            "--emit=dep-info,metadata",
            "-Copt-level=1",
        ]);
        assert_eq!(job_key(&check).as_deref(), Some("api:lib:meta:o1"));
        assert_eq!(job_key(&args(&["-vV"])), None);
    }

    #[test]
    fn blend_rises_at_once_and_decays_slowly() {
        assert_eq!(blend(100, 300), 300);
        assert_eq!(blend(800, 0), 700);
        assert_eq!(blend(800, 800), 800);
    }

    #[test]
    fn records_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            estimate(dir.path(), Some("x:lib:link:o0")),
            DEFAULT_ESTIMATE_BYTES
        );
        assert_eq!(estimate(dir.path(), None), DEFAULT_ESTIMATE_BYTES);
        record(dir.path(), "x:lib:link:o0", 1000);
        record(dir.path(), "x:lib:link:o0", 200);
        assert_eq!(estimate(dir.path(), Some("x:lib:link:o0")), 900);
        record(dir.path(), "y:lib:link:o0", 5000);
        let top = heaviest(dir.path(), 1);
        assert_eq!(top, vec![("y:lib:link:o0".to_owned(), 5000)]);
    }

    #[test]
    fn unknown_jobs_reserve_the_typical_learned_peak() {
        const MB: u64 = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        // Too few known jobs: the default.
        for i in 0..31 {
            record(dir.path(), &format!("c{i}:lib:link:o0"), 100 * MB);
        }
        assert_eq!(
            estimate(dir.path(), Some("new:lib:link:o0")),
            DEFAULT_ESTIMATE_BYTES
        );
        // 40 jobs, 90% of them under 200 MiB: an unknown job reserves 200 MiB.
        for i in 31..37 {
            record(dir.path(), &format!("c{i}:lib:link:o0"), 200 * MB);
        }
        for i in 37..40 {
            record(dir.path(), &format!("c{i}:lib:link:o0"), 3000 * MB);
        }
        assert_eq!(estimate(dir.path(), Some("new:lib:link:o0")), 200 * MB);
        assert_eq!(estimate(dir.path(), None), 200 * MB);
        // A known job keeps its own peak.
        assert_eq!(estimate(dir.path(), Some("c39:lib:link:o0")), 3000 * MB);
        // Never below the floor, never above the default.
        let small = tempfile::tempdir().unwrap();
        for i in 0..40 {
            record(small.path(), &format!("c{i}:lib:link:o0"), MB);
        }
        assert_eq!(estimate(small.path(), None), TYPICAL_FLOOR_BYTES);
        let big = tempfile::tempdir().unwrap();
        for i in 0..40 {
            record(big.path(), &format!("c{i}:lib:link:o0"), 4000 * MB);
        }
        assert_eq!(estimate(big.path(), None), DEFAULT_ESTIMATE_BYTES);
    }

    #[cfg(unix)]
    #[test]
    fn child_peak_is_measured() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "true"])
            .spawn()
            .unwrap();
        child.wait().unwrap();
        assert!(child_peak_bytes(&child).is_some_and(|b| b > 0));
    }
}

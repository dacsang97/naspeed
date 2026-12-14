//! The few OS services naspeed needs that std does not cover the same way on
//! Unix and Windows: permission bits, symlinks, volume identity, free space,
//! process priority and small per-file attributes (xattrs on Unix, NTFS/ReFS
//! alternate data streams on Windows). Everything else stays plain std.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

use std::io;
use std::path::{Path, PathBuf};

/// `std::fs::canonicalize` without Windows' `\\?\` prefix where a plain path
/// means the same thing: rustc, cargo and the paths they print use the plain
/// form, and both forms must compare equal.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// Create `path` if it is missing and set its mtime to now. Markers whose
/// age throttles work are stamped this way: rewriting an empty file leaves
/// its mtime alone on NTFS, so a marker written like that never looks fresh.
pub fn touch(path: &Path) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    filetime::set_file_mtime(path, filetime::FileTime::now())
}

/// `name` as an executable file name on this OS (`rustc` → `rustc.exe`).
pub fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    /// What a helper process is told to do, and the dir it works in.
    const ROLE: &str = "NASPEED_TEST_HELPER_ROLE";
    const DIR: &str = "NASPEED_TEST_HELPER_DIR";
    /// Arguments a command line has to carry through unchanged.
    const TRICKY_ARGS: [&str; 6] = [
        "plain",
        "two words",
        "quo\"te",
        "trailing\\",
        "both \\\" kinds\\",
        "",
    ];

    /// This test binary, run for `helper_process` alone.
    fn helper(role: &str, dir: &Path) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "platform::tests::helper_process"])
            .env(ROLE, role)
            .env(DIR, dir);
        cmd
    }

    fn wait_for(path: &Path, max: Duration) {
        let deadline = Instant::now() + max;
        while !path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Not a test of its own: the body of the processes the tests below
    /// start. Without a role it does nothing.
    #[test]
    fn helper_process() {
        let Ok(role) = std::env::var(ROLE) else {
            return;
        };
        let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
        match role.as_str() {
            // Start the lingering helper detached, then exit at once.
            "detach" => {
                let mut cmd = helper("linger", &dir);
                cmd.args(TRICKY_ARGS)
                    .env("NASPEED_TEST_SET", "a value")
                    .env_remove("NASPEED_TEST_DROP");
                spawn_detached(&mut cmd).unwrap();
            }
            // Report what this process was given, then stay until released.
            "linger" => {
                let args: Vec<String> = std::env::args().skip(3).collect();
                let report = format!(
                    "{args:?}\n{:?}\n{:?}\n",
                    std::env::var("NASPEED_TEST_SET").ok(),
                    std::env::var("NASPEED_TEST_DROP").ok(),
                );
                std::fs::write(dir.join("report.tmp"), report).unwrap();
                std::fs::rename(dir.join("report.tmp"), dir.join("report")).unwrap();
                wait_for(&dir.join("release"), Duration::from_secs(20));
            }
            "parent" => {
                std::fs::write(dir.join("parent"), format!("{:?}", parent_pid())).unwrap();
            }
            other => panic!("unknown helper role {other}"),
        }
    }

    /// Runs the `detach` helper the way cargo runs a wrapper, its output
    /// read through pipes to their end, and returns how long that took.
    fn run_detaching_helper(dir: &Path) -> Duration {
        let started = Instant::now();
        let out = helper("detach", dir)
            .env("NASPEED_TEST_DROP", "set by the caller")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let took = started.elapsed();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        took
    }

    /// Cargo takes a compile as finished only once the pipes it reads the
    /// wrapper's output from are closed by their last holder.
    #[test]
    fn detached_process_does_not_hold_the_callers_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let took = run_detaching_helper(dir.path());
        // The detached helper lingers until this file appears: a reader
        // kept waiting for it would have waited out its 20 s.
        std::fs::write(dir.path().join("release"), b"").unwrap();
        assert!(took < Duration::from_secs(10), "{took:?}");
    }

    #[test]
    fn detached_process_gets_exact_arguments_and_environment() {
        let dir = tempfile::tempdir().unwrap();
        run_detaching_helper(dir.path());
        let report = dir.path().join("report");
        wait_for(&report, Duration::from_secs(30));
        let text = std::fs::read_to_string(&report).unwrap_or_default();
        std::fs::write(dir.path().join("release"), b"").unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                format!("{TRICKY_ARGS:?}").as_str(),
                "Some(\"a value\")",
                "None"
            ]
        );
    }

    #[test]
    fn parent_pid_is_the_process_that_started_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let out = helper("parent", dir.path()).output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("parent")).unwrap(),
            format!("Some({})", std::process::id())
        );
    }

    #[test]
    fn waits_until_the_process_exits_and_no_longer() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = helper("linger", dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let release = dir.path().join("release");
        // Reaped as soon as it exits, as cargo's parent would.
        let reaper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            std::fs::write(release, b"").unwrap();
            child.wait()
        });
        let started = Instant::now();
        wait_for_exit(pid, Duration::from_secs(60));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(400), "{waited:?}");
        assert!(waited < Duration::from_secs(30), "{waited:?}");
        reaper.join().unwrap().unwrap();

        // A process that never exits: the wait is capped.
        let started = Instant::now();
        wait_for_exit(std::process::id(), Duration::from_millis(300));
        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    #[test]
    fn mode_round_trips_writability() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"x").unwrap();
        set_mode(&p, 0o444).unwrap();
        let meta = std::fs::metadata(&p).unwrap();
        assert!(meta.permissions().readonly());
        assert_eq!(mode_of(&meta) & 0o222, 0);
        set_mode(&p, 0o644).unwrap();
        let meta = std::fs::metadata(&p).unwrap();
        assert!(!meta.permissions().readonly());
        assert_ne!(mode_of(&meta) & 0o200, 0);
    }

    #[test]
    fn attrs_round_trip_and_keep_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, b"payload").unwrap();
        let old = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        filetime::set_file_mtime(&p, old).unwrap();
        assert_eq!(get_attr(&p, "user.naspeed.test"), None);
        if set_attr(&p, "user.naspeed.test", b"v1").is_err() {
            // Filesystem without xattrs / streams (e.g. tmpfs without user
            // xattrs): the memo is optional, nothing more to check.
            return;
        }
        assert_eq!(
            get_attr(&p, "user.naspeed.test").as_deref(),
            Some(&b"v1"[..])
        );
        let meta = std::fs::metadata(&p).unwrap();
        assert_eq!(filetime::FileTime::from_last_modification_time(&meta), old);
        assert_eq!(meta.len(), 7);
        assert_eq!(std::fs::read(&p).unwrap(), b"payload");
    }

    /// A restored file must never look newer than a file created after it
    /// (cargo's `invoked.timestamp`), or cargo sees the next build dirty.
    #[test]
    fn set_mtime_now_is_not_ahead_of_files_created_later() {
        let dir = tempfile::tempdir().unwrap();
        let restored = dir.path().join("restored");
        let later = dir.path().join("later");
        std::fs::write(&restored, b"x").unwrap();
        for _ in 0..2000 {
            set_mtime_now(&restored).unwrap();
            let _ = std::fs::remove_file(&later);
            std::fs::write(&later, b"").unwrap();
            let mtime = |p: &Path| {
                filetime::FileTime::from_last_modification_time(&std::fs::metadata(p).unwrap())
            };
            assert!(mtime(&restored) <= mtime(&later));
        }
    }

    #[test]
    fn same_dir_is_same_device() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert!(device_of(dir.path()).is_some());
        assert_eq!(device_of(dir.path()), device_of(&sub));
        assert!(is_writable_dir(dir.path()));
        assert!(free_bytes(dir.path()).is_some_and(|b| b > 0));
        assert!(disk_space(dir.path()).is_some_and(|(avail, total)| avail > 0 && total >= avail));
    }
}

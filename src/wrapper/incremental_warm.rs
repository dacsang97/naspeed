//! Rebuild rustc's incremental state for a workspace crate that was just
//! restored from the store.
//!
//! A hit puts the crate's outputs in place but leaves `-C incremental`'s
//! session dir empty, so the first edit afterwards recompiles that crate
//! and everything depending on it from scratch (a deep edit in a fresh
//! worktree took 29 s instead of 11 s). After a hit the wrapper starts
//! `naspeed __warm-incremental <rustc> <args>` detached: it waits for a
//! machine slot, runs the same compile at low priority with `--out-dir`
//! pointed at a throwaway dir, and so leaves a finalized incremental session
//! behind. Cargo never sees it; the restored outputs stay untouched.
//!
//! The warm-up waits until the cargo process that ran the wrapper has
//! exited. Run alongside the build, warm-ups took slots and memory
//! admission from it: on a mid-size workspace a second checkout went from 12.5-13.6 s
//! to 19.6-19.9 s, while the first deep edit afterwards was no faster.
//!
//! After that it is a background job (see `jobserver`): it starts only while
//! no foreground build holds or waits for a permit and runs at nice 15
//! (`SCHED_IDLE` on Linux). While a foreground build is active its rustc and
//! linker sit in the macOS background band (efficiency cores, throttled
//! I/O), lifted again when the machine is idle. When a foreground build has
//! to wait for a slot or for memory, the warm-up's rustc is killed, the
//! capacity goes back, and the compile is retried once the machine is idle.
//!
//! rustc locks its session dirs, so a foreground compile started while the
//! warm-up runs simply does not reuse the unfinished session.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::config::Settings;
use crate::jobserver;

pub const SUBCOMMAND: &str = "__warm-incremental";
/// Pid of the cargo process the warm-up waits for.
const AFTER_PID_ENV: &str = "NASPEED_WARM_AFTER_PID";
/// Give up waiting for cargo after this long (a pid can be reused).
const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// `args` with every `--out-dir` pointed at `out_dir`.
pub fn redirect_out_dir(args: &[OsString], out_dir: &Path) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--out-dir" {
            out.push(arg.clone());
            it.next();
            out.push(out_dir.as_os_str().to_owned());
        } else if arg.to_str().is_some_and(|a| a.starts_with("--out-dir=")) {
            let mut v = OsString::from("--out-dir=");
            v.push(out_dir);
            out.push(v);
        } else {
            out.push(arg.clone());
        }
    }
    out
}

/// Replace `link` with `obj` inside `--emit=...` for executable warm-ups so
/// rustc runs full codegen and writes the finalized `-C incremental` session
/// without spending time/disk linking a 100+ MB binary into `/tmp`.
pub(crate) fn strip_executable_link(args: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--emit" {
            out.push(arg.clone());
            if let Some(val) = it.next() {
                out.push(replace_link_with_obj(val));
            }
        } else if let Some(rest) = arg.to_str().and_then(|s| s.strip_prefix("--emit=")) {
            let mut v = OsString::from("--emit=");
            v.push(replace_link_with_obj(&OsString::from(rest)));
            out.push(v);
        } else {
            out.push(arg.clone());
        }
    }
    out
}

fn replace_link_with_obj(val: &OsString) -> OsString {
    let Some(s) = val.to_str() else {
        return val.clone();
    };
    let mut kinds: Vec<&str> = s
        .split(',')
        .map(|k| if k == "link" { "obj" } else { k })
        .collect();
    kinds.dedup();
    OsString::from(kinds.join(","))
}

/// Start the warm-up and return at once (the wrapper must not wait).
/// `args` are the expanded rustc arguments the wrapper would have run.
pub fn spawn(program: &Path, args: &[OsString]) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg(SUBCOMMAND)
        .arg(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Cargo's jobserver fds are not ours to use once the wrapper exits.
        .env_remove("CARGO_MAKEFLAGS")
        .env_remove("MAKEFLAGS")
        .env_remove("MFLAGS");
    // Detach into its own process group so a parent `ns dev` stopping cargo's
    // process group after cargo exits never kills or waits on warm-ups.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        // The wrapper's parent is the cargo running this build.
        cmd.env(
            AFTER_PID_ENV,
            std::os::unix::process::parent_id().to_string(),
        );
    }
    match cmd.spawn() {
        Ok(child) => tracing::debug!(
            crate_name = crate_name(args).unwrap_or_default(),
            pid = child.id(),
            "incremental warm-up started"
        ),
        Err(e) => tracing::debug!("incremental warm-up not started: {e}"),
    }
}

/// Block until process `pid` is gone, or `max` has passed.
fn wait_for_exit(pid: u32, max: std::time::Duration) {
    let deadline = std::time::Instant::now() + max;
    while process_alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // Signal 0 checks existence; EPERM still means it exists.
    // SAFETY: kill with signal 0 sends nothing.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

/// `--crate-name` from rustc arguments, for logs.
fn crate_name(args: &[OsString]) -> Option<&str> {
    let i = args.iter().position(|a| a == "--crate-name")?;
    args.get(i + 1)?.to_str()
}

/// How a background compile ended.
#[derive(Debug)]
pub enum WarmOutcome {
    /// It ran to its end; `yields` times it was killed to make room first.
    Finished { status: ExitStatus, yields: u32 },
    /// No idle capacity before the deadline (or rustc could not start).
    NotRun { yields: u32 },
}

/// How often a running background compile checks whether to yield.
const YIELD_POLL: Duration = Duration::from_millis(100);

/// Run `program args` as a background job: wait for idle capacity, and
/// whenever a foreground build is starved, kill the compile, give the
/// capacity back and start over later.
pub fn compile_yielding(
    settings: &Settings,
    program: &Path,
    args: &[OsString],
    deadline: Instant,
) -> WarmOutcome {
    let mut yields = 0;
    loop {
        let Some(permit) = jobserver::acquire_background(settings, args, deadline) else {
            return WarmOutcome::NotRun { yields };
        };
        let mut command = Command::new(program);
        jobserver::process_tree::lower_child_priority(&mut command);
        let mut child = match command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                tracing::debug!("incremental warm-up could not start rustc: {e}");
                return WarmOutcome::NotRun { yields };
            }
        };
        permit.started(child.id());
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    permit.finished(&child);
                    return WarmOutcome::Finished { status, yields };
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!("incremental warm-up lost its rustc: {e}");
                    jobserver::process_tree::kill_tree(&mut child);
                    return WarmOutcome::NotRun { yields };
                }
            }
            if permit.should_yield() {
                jobserver::process_tree::kill_tree(&mut child);
                yields += 1;
                tracing::debug!(
                    crate_name = crate_name(args).unwrap_or_default(),
                    yields,
                    "incremental warm-up yielded to a foreground build"
                );
                break;
            }
            std::thread::sleep(YIELD_POLL);
        }
        // Slot and reservation go back before waiting for the next chance.
        drop(permit);
    }
}

/// Body of `naspeed __warm-incremental <rustc> <args…>`.
pub fn run(program: &Path, args: &[OsString]) -> i32 {
    // Low priority, never slowing the build the user is waiting for, goes
    // to the rustc tree only (`lower_child_priority`): this process takes
    // the slots dir's locks and must not hold them while starved of CPU.
    let queued = Instant::now();
    if let Some(pid) = std::env::var(AFTER_PID_ENV)
        .ok()
        .and_then(|p| p.parse::<u32>().ok())
    {
        wait_for_exit(pid, MAX_WAIT);
    }
    let settings = Settings::load();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let out_dir = std::env::temp_dir().join(format!("naspeed-warm-{}-{nanos}", std::process::id()));
    if std::fs::create_dir_all(&out_dir).is_err() {
        return 1;
    }
    let started = Instant::now();
    let outcome = compile_yielding(
        &settings,
        program,
        &redirect_out_dir(args, &out_dir),
        queued + MAX_WAIT,
    );
    let _ = std::fs::remove_dir_all(&out_dir);
    // Visible with NASPEED_LOG=info (the wrapper's log file is inherited),
    // so a build log shows whether restored crates got their sessions.
    let (ok, yields) = match &outcome {
        WarmOutcome::Finished { status, yields } => (status.success(), *yields),
        WarmOutcome::NotRun { yields } => (false, *yields),
    };
    tracing::info!(
        crate_name = crate_name(args).unwrap_or_default(),
        ok,
        yields,
        queued_ms = started.duration_since(queued).as_millis() as u64,
        total_ms = started.elapsed().as_millis() as u64,
        "incremental warm-up finished"
    );
    if ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn waits_until_the_process_exits_and_no_longer() {
        use std::time::{Duration, Instant};
        let mut child = std::process::Command::new("sleep")
            .arg("0.5")
            .spawn()
            .unwrap();
        let pid = child.id();
        // Reaped as soon as it exits, as cargo's parent would.
        let reaper = std::thread::spawn(move || child.wait());
        let started = Instant::now();
        wait_for_exit(pid, Duration::from_secs(20));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(300), "{waited:?}");
        assert!(waited < Duration::from_secs(10), "{waited:?}");
        reaper.join().unwrap().unwrap();

        // A process that never exits: the wait is capped.
        let started = Instant::now();
        wait_for_exit(std::process::id(), Duration::from_millis(300));
        assert!(started.elapsed() >= Duration::from_millis(300));
    }

    /// A warm-up holding the only slot gives it up as soon as a foreground
    /// build waits for it, then reruns once the build is done.
    #[cfg(unix)]
    #[test]
    fn warm_up_yields_to_a_starved_foreground_build() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings =
            Settings::from_doc(dir.path().to_path_buf(), &toml_edit::DocumentMut::new());
        settings.slots = 1;
        settings.min_free_mem_mb = 0;
        let slots = settings.slots_dir();
        let bg_settings = settings.clone();
        let warm = std::thread::spawn(move || {
            let started = Instant::now();
            let outcome = compile_yielding(
                &bg_settings,
                Path::new("sleep"),
                &[OsString::from("1")],
                Instant::now() + Duration::from_secs(30),
            );
            (outcome, started.elapsed())
        });
        // Wait until the warm-up holds the slot.
        let deadline = Instant::now() + Duration::from_secs(5);
        while jobserver::slot_pool::in_use(&slots, 1) == 0 {
            assert!(Instant::now() < deadline, "warm-up never took the slot");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        let asked = Instant::now();
        let fg = jobserver::acquire(&settings, &[]);
        let waited = asked.elapsed();
        // The foreground build got the slot well before `sleep 1` would
        // have ended on its own.
        assert!(waited < Duration::from_millis(800), "{waited:?}");
        std::thread::sleep(Duration::from_millis(300));
        drop(fg);
        let (outcome, took) = warm.join().unwrap();
        match outcome {
            WarmOutcome::Finished { status, yields } => {
                assert!(status.success());
                assert_eq!(yields, 1);
            }
            other => panic!("{other:?}"),
        }
        // One killed run, the foreground build, then a full second run.
        assert!(took >= Duration::from_millis(1300), "{took:?}");
    }

    #[test]
    fn out_dir_is_redirected_in_both_spellings() {
        let args: Vec<OsString> = [
            "--crate-name",
            "x",
            "--out-dir",
            "/t/debug/deps",
            "-C",
            "incremental=/t/debug/incremental",
            "--out-dir=/t/other",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let got = redirect_out_dir(&args, Path::new("/tmp/w"));
        let got: Vec<&str> = got.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            got,
            [
                "--crate-name",
                "x",
                "--out-dir",
                "/tmp/w",
                "-C",
                "incremental=/t/debug/incremental",
                "--out-dir=/tmp/w"
            ]
        );
    }
}

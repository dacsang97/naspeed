//! One application process group and the readers that drain its output pipes.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::dev_settings::{AppSettings, AppTarget};
use super::line_reader;
use super::log_bus::{AppState, LogBus, LogSource, Stream};
use super::process_supervisor::{GroupChild, STOP_GRACE};

pub struct AppSlot {
    pub settings: AppSettings,
    pub binary: Option<PathBuf>,
    /// Set when the launcher rejects a live patch; `ns dev` restarts the app
    /// on the next poll so stale code cannot keep serving.
    pub live_rejected: std::sync::Arc<std::sync::atomic::AtomicBool>,
    child: Option<GroupChild>,
    readers: Vec<JoinHandle<()>>,
    bus: LogBus,
    colorize: bool,
    /// Consecutive crash restarts; reset on watched/manual restarts or after
    /// running cleanly past `CRASH_STREAK_RESET_UPTIME`.
    crash_streak: u32,
    /// When the most recent child process was spawned.
    started_at: Option<Instant>,
    /// When the next automatic retry after a nonzero exit may run.
    retry_at: Option<Instant>,
}

/// BSD/POSIX `sysexits.h` `EX_CONFIG`: non-retryable configuration, port, or
/// lock error that waits for watched input changes or a manual restart.
pub const EXIT_CONFIG: i32 = 78;

/// First automatic retry delay after an app exits nonzero.
pub const CRASH_RETRY_MIN: Duration = Duration::from_secs(1);
/// The retry delay stops growing here; retries continue at this interval so a
/// crash that becomes healthy after an outside fix (own watcher, editor,
/// generated code) recovers without a manual restart.
pub const CRASH_RETRY_MAX: Duration = Duration::from_secs(30);
/// Minimum healthy runtime before a subsequent crash resets `crash_streak`.
pub const CRASH_STREAK_RESET_UPTIME: Duration = Duration::from_secs(5);

impl AppSlot {
    pub fn new(settings: AppSettings, bus: LogBus, colorize: bool) -> AppSlot {
        AppSlot {
            settings,
            binary: None,
            live_rejected: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            child: None,
            readers: Vec::new(),
            bus,
            colorize,
            crash_streak: 0,
            started_at: None,
            retry_at: None,
        }
    }

    /// Schedules the next automatic restart after a nonzero exit or a failed
    /// spawn; returns the delay. Doubles from `CRASH_RETRY_MIN`, capped at
    /// `CRASH_RETRY_MAX`.
    pub fn queue_crash_retry(&mut self) -> Duration {
        self.queue_crash_retry_at(Instant::now())
    }

    pub fn queue_crash_retry_at(&mut self, now: Instant) -> Duration {
        if self.started_at.take().is_some_and(|started| {
            now.saturating_duration_since(started) >= CRASH_STREAK_RESET_UPTIME
        }) {
            self.crash_streak = 0;
        }
        self.crash_streak = self.crash_streak.saturating_add(1);
        let shift = self.crash_streak.saturating_sub(1).min(5);
        let delay = CRASH_RETRY_MIN
            .saturating_mul(1 << shift)
            .min(CRASH_RETRY_MAX);
        self.retry_at = Some(now + delay);
        delay
    }

    /// Clears any scheduled crash retry and resets the backoff streak.
    pub fn reset_crash_streak(&mut self) {
        self.crash_streak = 0;
        self.started_at = None;
        self.retry_at = None;
    }

    /// Whether the scheduled crash retry is due.
    pub fn retry_due(&self) -> bool {
        self.retry_at.is_some_and(|at| Instant::now() >= at)
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(GroupChild::pid)
    }

    pub fn start(
        &mut self,
        root: &Path,
        binary: Option<PathBuf>,
        env: Vec<(String, String)>,
    ) -> Result<u32> {
        let mut command = match &self.settings.target {
            AppTarget::Binary { args, .. } => {
                let binary = binary
                    .as_ref()
                    .context("built application has no successful build")?;
                let mut command = Command::new(binary);
                command.args(args).current_dir(root);
                command
            }
            AppTarget::External { argv, cwd } => {
                let mut command = Command::new(&argv[0]);
                command.args(&argv[1..]).current_dir(cwd);
                command
            }
        };
        command
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_color_environment(&mut command, &env, self.colorize);
        self.bus
            .status(self.settings.bin.clone(), AppState::Starting);
        let mut child = GroupChild::spawn(command)?;
        let pid = child.pid();
        let stdout = child.child_mut().stdout.take().context("app stdout pipe")?;
        let stderr = child.child_mut().stderr.take().context("app stderr pipe")?;
        let source = LogSource::App(self.settings.bin.clone());
        self.readers.push(line_reader::spawn(
            stdout,
            self.bus.clone(),
            source.clone(),
            Stream::Stdout,
        ));
        self.live_rejected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let rejected = self.live_rejected.clone();
        self.readers.push(line_reader::spawn_tapped(
            stderr,
            self.bus.clone(),
            source,
            Stream::Stderr,
            move |line| {
                if line.starts_with("naspeed app live rejected:") {
                    rejected.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            },
        ));
        if let Some(binary) = binary {
            self.binary = Some(binary);
        }
        self.child = Some(child);
        self.bus
            .status(self.settings.bin.clone(), AppState::Running { pid });
        self.started_at = Some(Instant::now());
        self.retry_at = None;
        Ok(pid)
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        let Some(status) = child.try_wait()? else {
            return Ok(None);
        };
        child.stop(STOP_GRACE);
        self.child = None;
        self.drain_readers();
        Ok(Some(status))
    }

    pub fn stop(&mut self, grace: Duration) {
        self.started_at = None;
        self.retry_at = None;
        if let Some(mut child) = self.child.take() {
            child.stop(grace);
            self.bus
                .status(self.settings.bin.clone(), AppState::Stopped);
        }
        self.drain_readers();
    }

    /// Drops readers that already finished without blocking on the rest. A
    /// descendant that left the child's process group inherits the pipes and
    /// holds them open after the child dies; joining such a reader would
    /// deadlock the dev loop (no crash detection, no restart, no shutdown).
    /// Blocked readers are retried on the next drain and end on their own
    /// when the pipe finally closes. Dropping a finished handle just detaches
    /// an already-terminated thread.
    fn drain_readers(&mut self) {
        self.readers.retain(|reader| !reader.is_finished());
    }
}

impl Drop for AppSlot {
    fn drop(&mut self) {
        self.stop(STOP_GRACE);
    }
}

fn apply_color_environment(command: &mut Command, env: &[(String, String)], colorize: bool) {
    let no_color =
        std::env::var_os("NO_COLOR").is_some() || env.iter().any(|(key, _)| key == "NO_COLOR");
    if !colorize || no_color {
        return;
    }
    for key in ["CLICOLOR_FORCE", "FORCE_COLOR"] {
        if !env.iter().any(|(name, _)| name == key) {
            command.env(key, "1");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::dev::log_bus::DevEvent;

    #[test]
    fn child_output_caps_long_lines_and_flushes_final_partial_line() {
        let root = tempfile::tempdir().unwrap();
        let settings = AppSettings {
            bin: "fixture".into(),
            target: AppTarget::Binary {
                owner: "fixture".into(),
                args: vec![
                    "-c".into(),
                    "printf '%70000d\\n' 0; printf 'unterminated'".into(),
                ],
            },
            env_file: None,
            ports: Vec::new(),
            live: None,
        };
        let (bus, rx) = LogBus::channel();
        let mut slot = AppSlot::new(settings, bus, false);
        slot.start(root.path(), Some(PathBuf::from("/bin/sh")), Vec::new())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if slot.try_wait().unwrap().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "fixture child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Readers are not joined on exit (see `drain_readers`), so their
        // lines can arrive after `try_wait` reports the exit.
        let mut lines: Vec<String> = Vec::new();
        while lines.len() < 2 {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(DevEvent::Log(line)) => lines.push(line.raw),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        lines.extend(rx.try_iter().filter_map(|event| match event {
            DevEvent::Log(line) => Some(line.raw),
            _ => None,
        }));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0].len(), 65_536 + "…[truncated]".len());
        assert!(lines[0].ends_with("…[truncated]"));
        assert_eq!(lines[1], "unterminated");
    }

    #[test]
    fn detached_stdout_writer_outliving_child_does_not_block() {
        let root = tempfile::tempdir().unwrap();
        let settings = AppSettings {
            bin: "fixture".into(),
            target: AppTarget::Binary {
                owner: "fixture".into(),
                args: vec![
                    // Monitor mode puts the background job in its own process
                    // group, so it survives the group kill, keeps the stdout pipe
                    // open, and outlives this shell (exit 7).
                    "-mc".into(),
                    "sh -c 'sleep 30' ns-fixture-orphan & exit 7".into(),
                ],
            },
            env_file: None,
            ports: Vec::new(),
            live: None,
        };
        let (bus, _rx) = LogBus::channel();
        let mut slot = AppSlot::new(settings, bus, false);
        slot.start(root.path(), Some(PathBuf::from("/bin/bash")), Vec::new())
            .unwrap();

        // With blocking reader joins this pair would take the full 30s.
        let started = Instant::now();
        let deadline = started + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = slot.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "try_wait blocked on the detached pipe writer"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(7));
        slot.stop(STOP_GRACE);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stop blocked on the detached pipe writer"
        );

        let _ = std::process::Command::new("pkill")
            .args(["-f", "ns-fixture-orphan"])
            .status();
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    fn test_slot() -> AppSlot {
        let settings = AppSettings {
            bin: "fixture".into(),
            target: AppTarget::Binary {
                owner: "fixture".into(),
                args: Vec::new(),
            },
            env_file: None,
            ports: Vec::new(),
            live: None,
        };
        let (bus, _rx) = LogBus::channel();
        AppSlot::new(settings, bus, false)
    }

    #[test]
    fn rapid_crashes_preserve_exponential_backoff_until_healthy_uptime_or_reset() {
        let mut slot = test_slot();
        let t0 = Instant::now();

        let expected_secs = [1, 2, 4, 8, 16, 30, 30];
        for (idx, want_secs) in expected_secs.into_iter().enumerate() {
            // Simulate a spawn that exits 50ms later (< CRASH_STREAK_RESET_UPTIME).
            let spawn_time = t0 + Duration::from_secs(idx as u64);
            slot.started_at = Some(spawn_time);
            slot.retry_at = None;

            let got = slot.queue_crash_retry_at(spawn_time + Duration::from_millis(50));
            assert_eq!(got, Duration::from_secs(want_secs), "attempt {idx}");
        }

        // Running cleanly past CRASH_STREAK_RESET_UPTIME resets the next crash delay to 1s.
        let stable_start = t0 + Duration::from_secs(100);
        slot.started_at = Some(stable_start);
        let after_stable = slot.queue_crash_retry_at(stable_start + CRASH_STREAK_RESET_UPTIME);
        assert_eq!(after_stable, CRASH_RETRY_MIN);

        // Bump streak again, then verify reset_crash_streak clears retry_at and streak.
        slot.started_at = Some(stable_start + Duration::from_secs(10));
        assert_eq!(
            slot.queue_crash_retry_at(stable_start + Duration::from_secs(11)),
            Duration::from_secs(2)
        );
        slot.reset_crash_streak();
        assert!(!slot.retry_due());
        assert_eq!(
            slot.queue_crash_retry_at(stable_start + Duration::from_secs(12)),
            CRASH_RETRY_MIN
        );
    }
}

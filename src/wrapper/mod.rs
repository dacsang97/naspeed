//! Wrapper mode: `naspeed <rustc> <args…>` as invoked by cargo through
//! `build.rustc-wrapper`.

pub mod baked_paths;
pub mod build_script_run;
pub mod cache_key;
pub mod cacheability;
pub mod check_executable;
pub mod check_mode;
pub mod executable;
pub mod execute;
pub mod extern_identity;
pub mod incremental_warm;
pub mod key_inputs;
pub mod link_inputs;
pub mod rustc_args;
pub mod toolchain_fingerprint;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};

use crate::config::Settings;
use crate::jobserver::{self, RustcPermit};

pub type Env = BTreeMap<String, String>;

/// Captured diagnostics when `direct_build` runs inside `ns dev`'s TUI instead
/// of writing straight to process stderr.
#[derive(Debug, Default)]
pub struct DiagnosticSink {
    /// Rendered `error`-level compiler diagnostics (for `CargoOutcome.errors`).
    pub errors: Mutex<Vec<String>>,
    /// All rendered non-empty lines (warnings, notes, linker output, errors).
    pub lines: Mutex<Vec<String>>,
}

impl DiagnosticSink {
    pub fn push_rustc_line(&self, line: &str) {
        let trimmed = line.trim();
        if trimmed.starts_with('{')
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        {
            match val.get("$message_type").and_then(|v| v.as_str()) {
                Some("artifact") | Some("future_incompat") => return,
                _ => {
                    let level = val
                        .get("level")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let msg = val
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    if let Some(rendered) = val.get("rendered").and_then(|v| v.as_str()) {
                        if level.starts_with("error") && !msg.starts_with("aborting due to") {
                            self.errors.lock().unwrap().push(rendered.to_owned());
                        }
                        self.lines.lock().unwrap().push(rendered.to_owned());
                        return;
                    }
                    if val.get("$message_type").is_some() {
                        return;
                    }
                }
            }
        }
        if !trimmed.is_empty() {
            self.lines.lock().unwrap().push(line.to_owned());
        }
    }
}

/// How a wrapper invocation forwards rustc's stderr to the caller.
#[derive(Clone)]
pub enum StderrMode {
    /// Forward raw bytes untouched (Cargo parses rustc's JSON messages).
    Raw,
    /// Render rustc JSON diagnostic lines to human text on process stderr and
    /// hide internal `$message_type: "artifact"` notifications.
    RenderRustcJson,
    /// Render and collect rustc JSON diagnostics into a `DiagnosticSink`
    /// without writing directly to process stderr (used by `ns dev`).
    CaptureRustcJson(Arc<DiagnosticSink>),
}

/// Callback invoked as soon as `rustc` emits its `.rmeta` metadata artifact,
/// allowing downstream non-linking libraries to start compiling in parallel
/// with upstream LLVM codegen (Cargo-style pipelining).
pub type RmetaCallback = Arc<dyn Fn() + Send + Sync>;

pub(crate) fn is_rmeta_artifact_line(line: &str) -> bool {
    if !line.contains("\"metadata\"") || !line.contains("\"artifact\"") {
        return false;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return false;
    };
    val.get("$message_type").and_then(|v| v.as_str()) == Some("artifact")
        && val.get("emit").and_then(|v| v.as_str()) == Some("metadata")
}

/// Format one line of rustc stderr for human display when running without Cargo.
/// Returns `None` to suppress internal Cargo-protocol JSON notifications.
pub(crate) fn render_rustc_stderr_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return Some(line.to_owned());
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Some(line.to_owned());
    };
    match val.get("$message_type").and_then(|v| v.as_str()) {
        Some("artifact") | Some("future_incompat") => None,
        _ => {
            if let Some(rendered) = val.get("rendered").and_then(|v| v.as_str()) {
                if rendered.ends_with('\n') {
                    Some(rendered.to_owned())
                } else {
                    Some(format!("{rendered}\n"))
                }
            } else if val.get("$message_type").is_some() {
                None
            } else {
                Some(line.to_owned())
            }
        }
    }
}

/// The process environment. Windows variable names are case-insensitive
/// (`Path` is `PATH`), so they are upper-cased there to make lookups exact.
pub fn current_env() -> Env {
    std::env::vars_os()
        .map(|(k, v)| {
            let k = k.to_string_lossy();
            let k = if cfg!(windows) {
                k.to_uppercase()
            } else {
                k.into_owned()
            };
            (k, v.to_string_lossy().into_owned())
        })
        .collect()
}

pub fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + sig;
    }
    1
}

/// Run rustc untouched, inheriting stdio.
pub fn passthrough(program: &Path, args: &[OsString]) -> i32 {
    run_permitted(program, args, None)
}

/// `passthrough` under a permit: the permit learns the child's pid while it
/// runs and its peak memory once it exits.
pub fn run_permitted(program: &Path, args: &[OsString], permit: Option<&RustcPermit>) -> i32 {
    let mut cmd = Command::new(program);
    cmd.args(args);
    run_command_permitted(program, cmd, permit, StderrMode::Raw, None)
}

/// Run a command with explicit working directory and environment under a permit.
pub fn run_permitted_in(
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &Env,
    permit: Option<&RustcPermit>,
    stderr_mode: StderrMode,
    on_rmeta: Option<RmetaCallback>,
) -> i32 {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd).env_clear().envs(env);
    run_command_permitted(program, cmd, permit, stderr_mode, on_rmeta)
}

fn run_command_permitted(
    program: &Path,
    mut cmd: Command,
    permit: Option<&RustcPermit>,
    stderr_mode: StderrMode,
    on_rmeta: Option<RmetaCallback>,
) -> i32 {
    if !matches!(stderr_mode, StderrMode::Raw) || on_rmeta.is_some() {
        cmd.stderr(Stdio::piped());
    }
    if matches!(stderr_mode, StderrMode::CaptureRustcJson(_)) {
        cmd.stdout(Stdio::null());
    }
    let result = cmd.spawn().and_then(|mut child| {
        let err_thread = child.stderr.take().map(|stderr| {
            let mode = stderr_mode.clone();
            let mut rmeta_cb = on_rmeta;
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if rmeta_cb.is_some()
                                && is_rmeta_artifact_line(&line)
                                && let Some(cb) = rmeta_cb.take()
                            {
                                cb();
                            }
                            match &mode {
                                StderrMode::Raw => {
                                    let mut out = std::io::stderr().lock();
                                    let _ = out.write_all(line.as_bytes());
                                    let _ = out.flush();
                                }
                                StderrMode::RenderRustcJson => {
                                    if let Some(rendered) = render_rustc_stderr_line(&line) {
                                        let mut out = std::io::stderr().lock();
                                        let _ = out.write_all(rendered.as_bytes());
                                        let _ = out.flush();
                                    }
                                }
                                StderrMode::CaptureRustcJson(sink) => {
                                    sink.push_rustc_line(&line);
                                }
                            }
                        }
                    }
                }
            })
        });
        if let Some(p) = permit {
            p.started(child.id());
        }
        let status = child.wait()?;
        if let Some(p) = permit {
            p.finished(&child);
        }
        if let Some(t) = err_thread {
            let _ = t.join();
        }
        Ok(status)
    });
    match result {
        Ok(status) => exit_code(status),
        Err(err) => {
            match &stderr_mode {
                StderrMode::CaptureRustcJson(sink) => {
                    let msg = format!("naspeed: failed to run {}: {err}", program.display());
                    sink.errors.lock().unwrap().push(msg.clone());
                    sink.lines.lock().unwrap().push(msg);
                }
                _ => eprintln!("naspeed: failed to run {}: {err}", program.display()),
            }
            1
        }
    }
}

/// True for lightweight rustc probes (`rustc -vV`, `--print=cfg`,
/// `--print=file-names`, `-V`, `--version`) that never compile a crate and
/// should not contend on slots, memory admission, or SQLite.
fn is_probe_call(args: &[OsString]) -> bool {
    let mut has_probe_flag = false;
    let mut has_emit = false;
    for arg in args {
        let Some(s) = arg.to_str() else { continue };
        if s == "--emit" || s.starts_with("--emit=") {
            has_emit = true;
        } else if matches!(s, "-vV" | "-V" | "--version" | "--print") || s.starts_with("--print=") {
            has_probe_flag = true;
        }
    }
    has_probe_flag && !has_emit
}

pub fn run(argv: &[OsString]) -> i32 {
    let settings = Settings::load();
    let program = Path::new(&argv[0]);
    let args = &argv[1..];
    if settings.disabled || is_probe_call(args) {
        return passthrough(program, args);
    }
    let code = match execute::run(&settings, program, args) {
        Some(code) => code,
        None => {
            let permit = jobserver::acquire(&settings, args);
            tracing::debug!("rustc start");
            let code = run_permitted(program, args, Some(&permit));
            tracing::debug!("rustc end");
            code
        }
    };
    if code == 0
        && let Some(record_path) = std::env::var_os(crate::engine::direct_build::RECORD_PLAN_ENV)
        && !record_path.is_empty()
    {
        crate::engine::direct_build::maybe_record_invocation(
            Path::new(&record_path),
            program,
            args,
        );
    }
    code
}

/// Execute a previously recorded rustc unit directly in-process (used by the
/// Zero-Cargo direct build driver). Tries the CAS store first and falls back to
/// running `rustc` under the jobserver permit, rendering rustc JSON diagnostics
/// cleanly for human stderr.
pub fn run_recorded(
    settings: &Settings,
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &Env,
) -> i32 {
    run_recorded_with_mode(
        settings,
        program,
        args,
        cwd,
        env,
        StderrMode::RenderRustcJson,
        None,
    )
}

/// Like `run_recorded`, with an optional metadata-ready pipelining callback and
/// optional diagnostic sink (used by `direct_build` and `ns dev`).
pub fn run_recorded_pipelined(
    settings: &Settings,
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &Env,
    sink: Option<Arc<DiagnosticSink>>,
    on_rmeta: Option<RmetaCallback>,
) -> i32 {
    let mode = match sink {
        Some(s) => StderrMode::CaptureRustcJson(s),
        None => StderrMode::RenderRustcJson,
    };
    run_recorded_with_mode(settings, program, args, cwd, env, mode, on_rmeta)
}

fn run_recorded_with_mode(
    settings: &Settings,
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &Env,
    stderr_mode: StderrMode,
    on_rmeta: Option<RmetaCallback>,
) -> i32 {
    if settings.disabled || is_probe_call(args) {
        return run_permitted_in(program, args, cwd, env, None, stderr_mode, on_rmeta);
    }
    match execute::run_in(
        settings,
        program,
        args,
        cwd.to_path_buf(),
        env.clone(),
        true,
        stderr_mode.clone(),
        on_rmeta.clone(),
    ) {
        Some(code) => code,
        None => {
            let permit = jobserver::acquire(settings, args);
            tracing::debug!("rustc start");
            let code = run_permitted_in(
                program,
                args,
                cwd,
                env,
                Some(&permit),
                stderr_mode,
                on_rmeta,
            );
            tracing::debug!("rustc end");
            code
        }
    }
}

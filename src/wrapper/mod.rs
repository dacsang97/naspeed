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
use std::path::Path;
use std::process::{Command, ExitStatus};

use crate::config::Settings;
use crate::jobserver::{self, RustcPermit};

pub type Env = BTreeMap<String, String>;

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
    let result = Command::new(program)
        .args(args)
        .spawn()
        .and_then(|mut child| {
            if let Some(p) = permit {
                p.started(child.id());
            }
            let status = child.wait()?;
            if let Some(p) = permit {
                p.finished(&child);
            }
            Ok(status)
        });
    match result {
        Ok(status) => exit_code(status),
        Err(err) => {
            eprintln!("naspeed: failed to run {}: {err}", program.display());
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
        } else if matches!(s, "-vV" | "-V" | "--version" | "--print")
            || s.starts_with("--print=")
        {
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
    match execute::run(&settings, program, args) {
        Some(code) => code,
        None => {
            let permit = jobserver::acquire(&settings, args);
            tracing::debug!("rustc start");
            let code = run_permitted(program, args, Some(&permit));
            tracing::debug!("rustc end");
            code
        }
    }
}

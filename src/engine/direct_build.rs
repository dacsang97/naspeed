//! Zero-Cargo Native Build Driver for `ns build` and `ns run`.
//!
//! Eliminates `cargo` completely from the edit / rebuild / no-op loop by
//! combining two Blaze-style tiers on top of naspeed's existing CoW CAS store:
//!
//! - **Tier 0 (Request Certificate)**: validates workspace manifests, lockfile,
//!   config, toolchain files, build-script `rerun-if-*` triggers, ambient env,
//!   external dependency artifacts, and every unit's `.d` source files &
//!   outputs in parallel using racy-window-safe stat+hash stamps. When
//!   everything is clean, `ns build` exits 0 and `ns run` directly `exec`s the
//!   binary — zero `cargo`, zero `rustc`.
//! - **Tier 1 (Direct In-Process DAG Rebuild)**: when manifests / `build.rs` /
//!   build-affecting env are unchanged and only workspace `.rs` files (or unit
//!   `env-dep`s / outputs) changed, schedules dirty workspace units in
//!   topological waves in-process via `wrapper::run_recorded` (hitting CAS first
//!   and falling back to `rustc` under the jobserver). Uses `.rmeta` early
//!   cutoff so private-body edits in an upstream library skip recompiling
//!   downstream non-LTO `lib`/`rlib` crates and only relink downstream
//!   executables / dylibs / proc-macros.
//! - **Fallback (Plan Recording)**: on a cold build, manifest/lockfile/build.rs
//!   change, new Cargo target, or unrecorded unit edit, runs `cargo build
//!   --message-format=json-render-diagnostics` with `NASPEED_RECORD_PLAN` to
//!   capture the workspace unit graph and persist `<target>/.naspeed-plan/`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{debug, info, warn};

use crate::config::{CowMode, Settings, cargo_home};
use crate::store::content_hash::hash_file;
use crate::store::cow_copy;
use crate::wrapper::build_script_run::rerun_inputs;
use crate::wrapper::{
    DiagnosticSink, cache_key, cacheability, current_env, extern_identity, rustc_args,
};

/// Environment variable set during Cargo fallback runs so the rustc wrapper
/// records each successful local workspace crate invocation as JSONL.
pub const RECORD_PLAN_ENV: &str = "NASPEED_RECORD_PLAN";

/// Environment variable set during `ns test` Cargo runs so `__test-run`
/// records every executed test binary, its cwd, base args, and Cargo env.
pub const RECORD_TEST_BINS_ENV: &str = "NASPEED_RECORD_TEST_BINS";

/// Escape hatch to disable the Zero-Cargo direct build driver completely.
const DISABLE_ENV: &str = "NASPEED_NO_DIRECT_BUILD";

const PLAN_VERSION: u32 = 1;
const RACY_WINDOW_SECS: i64 = 2;

static UPLIFT_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileStamp {
    path: PathBuf,
    size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DirStamp {
    path: PathBuf,
    entries: Vec<String>,
}

/// Raw local `rustc` invocation captured by `wrapper::run` while Cargo runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedInvocation {
    crate_name: String,
    crate_types: Vec<String>,
    is_executable: bool,
    is_proc_macro: bool,
    uses_lto: bool,
    program: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    out_dir: PathBuf,
    output_stem: String,
    input_path: PathBuf,
    extern_paths: Vec<PathBuf>,
    manifest_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExecutableInfo {
    target_name: String,
    manifest_path: PathBuf,
    path: PathBuf,
    #[serde(default)]
    runner: Vec<String>,
    runtime_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PlanUnit {
    /// Stable unit identity across builds (`manifest|target|kinds|src`).
    unit_key: String,
    crate_name: String,
    crate_types: Vec<String>,
    is_executable: bool,
    is_proc_macro: bool,
    uses_lto: bool,
    /// `None` if Cargo reported this unit as `fresh: true` and no prior plan had
    /// recorded its `rustc` invocation yet.
    invocation: Option<RecordedInvocation>,
    dep_info_path: Option<PathBuf>,
    dep_files: Vec<FileStamp>,
    /// `# env-dep:` variables from `.d` and their ambient values at plan time.
    env_deps: BTreeMap<String, Option<String>>,
    /// Main artifacts produced by this unit in `out_dir` (`.rlib`, `.rmeta`, bin, ...).
    outputs: Vec<FileStamp>,
    /// For binaries uplifted from `deps/<stem>` to `<profile>/<name>`.
    uplift: Option<(PathBuf, PathBuf)>,
    uplift_stamp: Option<FileStamp>,
    /// Upstream workspace unit indices in `plan.units`.
    deps: Vec<usize>,
    /// Downstream workspace unit indices in `plan.units`.
    dependents: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BuildPlan {
    version: u32,
    created_unix_secs: i64,
    workspace_root: PathBuf,
    target_dir: PathBuf,
    /// Sorted snapshot of build-affecting ambient env vars at plan time.
    plan_env: BTreeMap<String, String>,
    /// Manifests, lockfile, cargo configs, toolchain files, `build.rs`, and
    /// build-script `rerun-if-changed` files.
    manifest_files: Vec<FileStamp>,
    /// Paths that did NOT exist at plan time (`Cargo.lock`, `build.rs`,
    /// `.cargo/config.toml`, `rust-toolchain*`, `src/main.rs`, `src/lib.rs`, ...).
    absent_probes: Vec<PathBuf>,
    /// Watched directories (e.g. `<pkg>/src/bin`, build-script `rerun-if-changed` dirs).
    watched_dirs: Vec<DirStamp>,
    /// Build-script `rerun-if-env-changed` triggers.
    cargo_env_triggers: BTreeMap<String, Option<String>>,
    /// True if any workspace member has a build script that emitted zero
    /// `rerun-if-changed`/`rerun-if-env-changed` directives (Cargo re-runs it
    /// on any package edit).
    has_untracked_build_script: bool,
    /// Non-workspace `--extern` `.rlib`/`.dylib` artifacts depended on by local units.
    external_deps: Vec<FileStamp>,
    /// Workspace units in topological order (dependencies before dependents).
    units: Vec<PlanUnit>,
    /// Executable targets built by this plan.
    executables: Vec<ExecutableInfo>,
    /// Resolved single executable for `ns run` (accounting for `default-run`).
    run_executable: Option<ExecutableInfo>,
}

fn is_naspeed_workspace_driver(program: &Path) -> bool {
    matches!(
        program.file_name().and_then(|n| n.to_str()),
        Some("naspeed-rustc-demand" | "naspeed-rustc-lazy" | "naspeed-rustc-split")
    )
}

/// Called from `wrapper::run` after a successful (`code == 0`) rustc invocation
/// when `NASPEED_RECORD_PLAN` is set. Appends one JSONL line for local workspace
/// crates (skipping registry/git crates and build scripts). Supports both plain
/// `rustc` and naspeed's own workspace drivers (`naspeed-rustc-demand`, etc.).
pub fn maybe_record_invocation(record_path: &Path, program: &Path, args: &[OsString]) {
    let rustc_flag_args: &[OsString] = if cacheability::is_rustc_program(program) {
        args
    } else if is_naspeed_workspace_driver(program)
        && args
            .first()
            .is_some_and(|a| cacheability::is_rustc_program(Path::new(a)))
    {
        &args[1..]
    } else {
        return;
    };
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let mut env = current_env();
    let home = env
        .get("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(cargo_home);
    let Ok(expanded) = rustc_args::expand_response_files(rustc_flag_args, &cwd) else {
        return;
    };
    let inv = rustc_args::parse(&expanded);
    let [input] = inv.inputs.as_slice() else {
        return;
    };
    if input == "-" {
        return;
    }
    let input_path = cwd.join(input);
    // Only record local workspace / path crates, never registry or git deps.
    if cacheability::source_root(&input_path, &home).is_some() {
        return;
    }
    let Some(crate_name) = inv.crate_name.clone() else {
        return;
    };
    let Some(out_dir_raw) = inv.out_dir.as_ref() else {
        return;
    };
    // Skip build scripts (`build_script_build`, etc.) — Cargo owns running them.
    let is_build_script =
        crate_name.starts_with("build_script_") && inv.crate_types == ["bin"] && !inv.test;
    if is_build_script {
        return;
    }
    // Require UTF-8 args so we can serialize them losslessly.
    let Some(str_args) = args
        .iter()
        .map(|a| a.to_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
    else {
        return;
    };

    // Strip volatile env vars belonging to the exited Cargo process or this recorder.
    env.remove(RECORD_PLAN_ENV);
    env.remove("CARGO_MAKEFLAGS");
    env.remove("MAKEFLAGS");

    let out_dir = cwd.join(out_dir_raw);
    let output_stem = format!(
        "{crate_name}{}",
        inv.extra_filename.as_deref().unwrap_or("")
    );
    let is_executable = if inv.test {
        inv.crate_types.is_empty() || inv.crate_types == ["bin"]
    } else {
        inv.crate_types.iter().any(|t| t == "bin")
    };
    let is_proc_macro = inv.crate_types.iter().any(|t| t == "proc-macro");
    let uses_lto = inv.tokens.iter().any(|t| {
        t.flag == "-C"
            && t.value
                .as_deref()
                .and_then(|v| v.to_str())
                .is_some_and(|v| {
                    v == "lto"
                        || v.strip_prefix("lto=")
                            .is_some_and(|m| !matches!(m, "off" | "false" | "n" | "no"))
                })
    });
    let extern_paths = inv
        .externs
        .iter()
        .filter_map(|(_, p)| p.as_ref().map(|p| normalize_path(&cwd.join(p))))
        .collect();
    let manifest_dir = env
        .get("CARGO_MANIFEST_DIR")
        .map(|d| normalize_path(&PathBuf::from(d)));

    let recorded = RecordedInvocation {
        crate_name,
        crate_types: inv.crate_types,
        is_executable,
        is_proc_macro,
        uses_lto,
        program: program.to_path_buf(),
        args: str_args,
        cwd: normalize_path(&cwd),
        env,
        out_dir: normalize_path(&out_dir),
        output_stem,
        input_path: normalize_path(&input_path),
        extern_paths,
        manifest_dir,
    };

    if let Ok(mut line) = serde_json::to_string(&recorded) {
        line.push('\n');
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(record_path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// Try to serve `ns build` or `ns run` without Cargo (Tier 0 no-op certificate
/// or Tier 1 direct in-process DAG rebuild), falling back to Cargo to record a
/// fresh plan when manifests/`build.rs`/env/targets changed.
///
/// Returns `Ok(Some(exit_code))` if handled, or `Ok(None)` to let the caller
/// fall back to plain `cargo <verb>` untouched.
pub fn run(verb: &str, args: &[OsString], separator: bool) -> Result<Option<u8>> {
    if !matches!(verb, "build" | "run") || disabled_by_env() {
        return Ok(None);
    }
    // Custom workspace compiler drivers (clippy-driver, miri, naspeed-rustc-*)
    // own their own Cargo-driven protocol and stdout reporting.
    if std::env::var_os("RUSTC_WORKSPACE_WRAPPER").is_some_and(|v| !v.is_empty()) {
        return Ok(None);
    }
    let settings = Settings::load();
    if settings.disabled {
        return Ok(None);
    }

    let (cargo_args, prog_args) = split_args(verb, args, separator);
    if verb == "build" && (separator || !prog_args.is_empty()) {
        return Ok(None);
    }
    if !is_supported_cargo_args(cargo_args) {
        return Ok(None);
    }

    let Ok(cwd) = std::env::current_dir() else {
        return Ok(None);
    };
    let cwd = normalize_path(&cwd);
    let Some(ws) = discover_workspace(&cwd, cargo_args) else {
        return Ok(None);
    };

    let key = shape_key(&ws.root, &cwd, cargo_args);
    let plan_dir = ws.target_dir.join(".naspeed-plan");
    let plan_path = plan_dir.join(format!("{key}.json"));

    let existing_plan = load_plan(&plan_path);

    if let Some(mut plan) = existing_plan.clone()
        && check_cargo_triggers(&plan)
    {
        match classify_units(&plan) {
            UnitCheck::AllClean => {
                info!(
                    verb,
                    "direct_build: tier0 certificate hit (0 cargo, 0 rustc)"
                );
                if verb == "build" {
                    return Ok(Some(0));
                }
                if let Some(exe) = &plan.run_executable {
                    return exec_binary(exe, prog_args);
                }
                // Ambiguous or missing executable: let `cargo run` print its exact message.
                return Ok(None);
            }
            UnitCheck::DirectDirty(dirty_indices) => {
                if can_direct_rebuild(&plan, &dirty_indices) {
                    info!(
                        verb,
                        dirty = dirty_indices.len(),
                        "direct_build: tier1 direct DAG rebuild (0 cargo)"
                    );
                    match execute_direct_dag(&mut plan, &dirty_indices, &settings, None) {
                        Ok(0) => {
                            plan.created_unix_secs = now_unix_secs();
                            let _ = save_plan(&plan_path, &plan);
                            if verb == "build" {
                                return Ok(Some(0));
                            }
                            if let Some(exe) = &plan.run_executable {
                                return exec_binary(exe, prog_args);
                            }
                            return Ok(None);
                        }
                        Ok(code) => {
                            // Real rustc compilation error — propagate directly without Cargo.
                            return Ok(Some(code.clamp(0, 255) as u8));
                        }
                        Err(e) => {
                            warn!("direct_build: tier1 error, falling back to cargo: {e:#}");
                        }
                    }
                } else {
                    debug!(
                        "direct_build: dirty or downstream unit unrecorded, falling back to cargo"
                    );
                }
            }
            UnitCheck::NeedsCargo(reason) => {
                debug!(reason, "direct_build: needs cargo fallback");
            }
        }
    }

    // Fallback: run `cargo build --message-format=json-render-diagnostics` to
    // build and record the workspace DAG for future zero-Cargo runs.
    record_via_cargo(
        verb,
        cargo_args,
        prog_args,
        &ws,
        &plan_dir,
        &plan_path,
        existing_plan.as_ref(),
    )
}

fn disabled_by_env() -> bool {
    std::env::var(DISABLE_ENV)
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
}

fn split_args<'a>(
    verb: &str,
    args: &'a [OsString],
    separator: bool,
) -> (&'a [OsString], &'a [OsString]) {
    if separator {
        return (&[], args);
    }
    if verb == "run"
        && let Some(pos) = args.iter().position(|a| a == "--")
    {
        return (&args[..pos], &args[pos + 1..]);
    }
    (args, &[])
}

fn is_supported_cargo_args(args: &[OsString]) -> bool {
    for arg in args {
        let Some(s) = arg.to_str() else {
            return false;
        };
        if matches!(
            s,
            "-h" | "--help"
                | "-V"
                | "--version"
                | "-v"
                | "-vv"
                | "--verbose"
                | "--message-format"
                | "--timings"
                | "--build-plan"
                | "--unit-graph"
                | "--artifact-dir"
                | "--out-dir"
                | "--manifest-path"
                | "-Z"
                | "--lazy"
                | "--lazy-ir"
                | "--split-link"
        ) || s.starts_with("--message-format=")
            || s.starts_with("--timings=")
            || s.starts_with("--artifact-dir=")
            || s.starts_with("--out-dir=")
            || s.starts_with("--manifest-path=")
            || s.starts_with("-Z")
        {
            return false;
        }
    }
    true
}

struct DiscoveredWorkspace {
    root: PathBuf,
    package_dir: PathBuf,
    target_dir: PathBuf,
}

/// Fast Cargo workspace & target-dir discovery without spawning `cargo metadata`.
fn discover_workspace(cwd: &Path, cargo_args: &[OsString]) -> Option<DiscoveredWorkspace> {
    let mut cur = cwd.to_path_buf();
    let pkg_manifest = loop {
        let candidate = cur.join("Cargo.toml");
        if candidate.is_file() {
            break candidate;
        }
        if !cur.pop() {
            return None;
        }
    };
    let package_dir = pkg_manifest.parent()?.to_path_buf();

    let pkg_toml: toml::Value = std::fs::read_to_string(&pkg_manifest)
        .ok()
        .and_then(|s| toml::from_str(&s).ok())?;

    let root = if pkg_toml.get("workspace").is_some() {
        package_dir.clone()
    } else if let Some(rel) = pkg_toml
        .get("package")
        .and_then(|p| p.get("workspace"))
        .and_then(|w| w.as_str())
    {
        normalize_path(&package_dir.join(rel))
    } else {
        // Walk ancestors looking for an enclosing `[workspace]`.
        let mut found = None;
        let mut anc = package_dir.clone();
        while anc.pop() {
            let candidate = anc.join("Cargo.toml");
            if candidate.is_file()
                && let Ok(text) = std::fs::read_to_string(&candidate)
                && let Ok(val) = toml::from_str::<toml::Value>(&text)
                && val.get("workspace").is_some()
            {
                found = Some(anc.clone());
                break;
            }
        }
        found.unwrap_or_else(|| package_dir.clone())
    };

    let target_dir = discover_target_dir(cwd, &root, cargo_args);
    Some(DiscoveredWorkspace {
        root: normalize_path(&root),
        package_dir: normalize_path(&package_dir),
        target_dir: normalize_path(&target_dir),
    })
}

fn discover_target_dir(cwd: &Path, workspace_root: &Path, cargo_args: &[OsString]) -> PathBuf {
    // 1. CLI `--target-dir` takes highest precedence.
    let mut iter = cargo_args.iter();
    while let Some(arg) = iter.next() {
        if let Some(s) = arg.to_str() {
            if s == "--target-dir"
                && let Some(val) = iter.next()
            {
                return cwd.join(val);
            }
            if let Some(val) = s.strip_prefix("--target-dir=") {
                return cwd.join(val);
            }
        }
    }
    // 2. `CARGO_TARGET_DIR` environment variable.
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR")
        && !dir.is_empty()
    {
        return cwd.join(dir);
    }
    // 3. `.cargo/config.toml` / `.cargo/config` in cwd ancestors or CARGO_HOME.
    let mut anc = Some(cwd.to_path_buf());
    while let Some(dir) = anc {
        for name in ["config.toml", "config"] {
            let cfg = dir.join(".cargo").join(name);
            if let Some(td) = read_config_target_dir(&cfg, &dir) {
                return td;
            }
        }
        anc = dir.parent().map(Path::to_path_buf);
    }
    let home = cargo_home();
    for name in ["config.toml", "config"] {
        let cfg = home.join(name);
        if let Some(td) = read_config_target_dir(&cfg, cwd) {
            return td;
        }
    }
    // 4. Default: `<workspace_root>/target`.
    workspace_root.join("target")
}

fn read_config_target_dir(cfg: &Path, base_dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(cfg).ok()?;
    let val: toml::Value = toml::from_str(&text).ok()?;
    let td = val.get("build")?.get("target-dir")?.as_str()?;
    Some(base_dir.join(td))
}

fn shape_key(workspace_root: &Path, cwd: &Path, cargo_args: &[OsString]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"naspeed-direct-plan-v1\x1f");
    h.update(workspace_root.to_string_lossy().as_bytes());
    h.update(b"\x1f");
    h.update(cwd.to_string_lossy().as_bytes());
    h.update(b"\x1f");
    for arg in cargo_args {
        h.update(arg.to_string_lossy().as_bytes());
        h.update(b"\x1e");
    }
    h.finalize().to_hex()[..32].to_owned()
}

fn normalize_path(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| {
        // Normalize `.` and `..` lexically when the path doesn't exist yet.
        let mut out = PathBuf::new();
        for comp in path.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        out
    })
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn stamp_file(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta.modified().ok()?;
    let (mtime_secs, mtime_nanos) = system_time_parts(mtime);
    let hash = hash_file(path).ok()?.to_hex().to_string();
    Some(FileStamp {
        path: path.to_path_buf(),
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
        hash,
    })
}

/// Fast stat-only stamp for compiled artifacts (`outputs`, `uplift`,
/// `external_deps`) where reading hundreds of MiB of `.rlib`/binary bytes on
/// every plan record is unnecessary — any overwrite or deletion changes
/// `(size, mtime_secs, mtime_nanos)`.
fn stamp_artifact(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta.modified().ok()?;
    let (mtime_secs, mtime_nanos) = system_time_parts(mtime);
    Some(FileStamp {
        path: path.to_path_buf(),
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
        hash: String::new(),
    })
}

fn stamp_files_parallel(paths: &[PathBuf]) -> Vec<FileStamp> {
    if paths.len() <= 16 {
        return paths.iter().filter_map(|p| stamp_file(p)).collect();
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    if threads <= 1 {
        return paths.iter().filter_map(|p| stamp_file(p)).collect();
    }
    let chunk_size = paths.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .filter_map(|p| stamp_file(p))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    })
}

fn stamp_dir(path: &Path) -> Option<DirStamp> {
    let mut entries: Vec<String> = std::fs::read_dir(path)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    Some(DirStamp {
        path: path.to_path_buf(),
        entries,
    })
}

fn system_time_parts(t: SystemTime) -> (i64, u32) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            (-(d.as_secs() as i64), d.subsec_nanos())
        }
    }
}

/// Returns `true` if `stamp` still matches disk content (racy-window safe).
fn file_stamp_matches(stamp: &FileStamp, plan_created_secs: i64) -> bool {
    let Ok(meta) = std::fs::metadata(&stamp.path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    let (secs, nanos) = system_time_parts(mtime);
    let stat_matches =
        meta.len() == stamp.size && secs == stamp.mtime_secs && nanos == stamp.mtime_nanos;

    // Stat-only artifact stamps (compiled `.rlib`/executables).
    if stamp.hash.is_empty() {
        return stat_matches;
    }

    // For content-hashed source/manifest files:
    // - On coarse whole-second filesystems (`nanos == 0`), verify the BLAKE3
    //   content hash if modified within 2s of plan creation to defeat same-second
    //   edits.
    // - On nanosecond filesystems (macOS APFS, Linux ext4/btrfs/xfs, NTFS),
    //   any edit advances `mtime_nanos`, so a matching `(size, mtime_secs,
    //   mtime_nanos)` is a safe, zero-read stat hit.
    let maybe_racy = nanos == 0 && (plan_created_secs - secs).abs() <= RACY_WINDOW_SECS;
    if stat_matches && !maybe_racy {
        return true;
    }
    // Stat changed or inside the racy window: verify content hash (also makes
    // `touch file.rs` without editing content stay a clean hit).
    hash_file(&stamp.path)
        .ok()
        .is_some_and(|h| h.to_hex().as_str() == stamp.hash)
}

fn all_stamps_match(stamps: &[FileStamp], plan_created_secs: i64) -> bool {
    if stamps.len() <= 24 {
        return stamps
            .iter()
            .all(|s| file_stamp_matches(s, plan_created_secs));
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    if threads <= 1 {
        return stamps
            .iter()
            .all(|s| file_stamp_matches(s, plan_created_secs));
    }
    let chunk_size = stamps.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let handles: Vec<_> = stamps
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .all(|s| file_stamp_matches(s, plan_created_secs))
                })
            })
            .collect();
        handles.into_iter().all(|h| h.join().unwrap_or(false))
    })
}

fn dir_stamp_matches(stamp: &DirStamp) -> bool {
    let Ok(rd) = std::fs::read_dir(&stamp.path) else {
        return false;
    };
    let mut entries: Vec<String> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    entries == stamp.entries
}

/// Snapshot of build-affecting ambient environment variables.
fn capture_plan_env() -> BTreeMap<String, String> {
    const EXACT: &[&str] = &[
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTC_LINKER",
        "RUSTUP_TOOLCHAIN",
        "CARGO_TARGET_DIR",
        "CARGO_INCREMENTAL",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_BUILD_TARGET",
        "CARGO_HOME",
        "MACOSX_DEPLOYMENT_TARGET",
        "IPHONEOS_DEPLOYMENT_TARGET",
        "SDKROOT",
        "CC",
        "CXX",
        "AR",
        "CFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
        "ZERO_AR_DATE",
        "NASPEED_WORKSPACE_CACHE",
        "NASPEED_EXECUTABLE_CACHE",
        "NASPEED_RUST_ACTION_CACHE",
        "NASPEED_COW_MODE",
        "NASPEED_STORE",
        "NASPEED_DISABLED",
        "NASPEED_LAZY_APP_PATCH",
        "NASPEED_LAZY_APP_LIVE",
        "NASPEED_LAZY_RUN_DRIVER",
        "NASPEED_SPLIT_LINK_DRIVER",
    ];
    const PREFIXES: &[&str] = &["CARGO_PROFILE_", "CARGO_TARGET_"];

    let mut out = BTreeMap::new();
    for (k, v) in current_env() {
        if EXACT.contains(&k.as_str()) || PREFIXES.iter().any(|p| k.starts_with(p)) {
            out.insert(k, v);
        }
    }
    out
}

fn check_cargo_triggers(plan: &BuildPlan) -> bool {
    if plan.version != PLAN_VERSION {
        return false;
    }
    if capture_plan_env() != plan.plan_env {
        debug!("direct_build: plan_env changed");
        return false;
    }
    // Check build-script rerun-if-env-changed triggers.
    for (var, expected) in &plan.cargo_env_triggers {
        let current = std::env::var(var).ok();
        if &current != expected {
            debug!(var, "direct_build: rerun-if-env-changed triggered");
            return false;
        }
    }
    // Check absent probes (e.g. Cargo.lock, build.rs, src/main.rs created).
    for absent in &plan.absent_probes {
        if absent.exists() {
            debug!(path = %absent.display(), "direct_build: absent probe now exists");
            return false;
        }
    }
    // Check watched dirs (e.g. src/bin/ target auto-discovery, build-script dirs).
    for dir in &plan.watched_dirs {
        if !dir_stamp_matches(dir) {
            debug!(path = %dir.path.display(), "direct_build: watched dir changed");
            return false;
        }
    }
    if !all_stamps_match(&plan.manifest_files, plan.created_unix_secs) {
        debug!("direct_build: manifest or build.rs trigger changed");
        return false;
    }
    if !all_stamps_match(&plan.external_deps, plan.created_unix_secs) {
        debug!("direct_build: external dependency artifact changed");
        return false;
    }
    true
}

enum UnitCheck {
    AllClean,
    DirectDirty(Vec<usize>),
    NeedsCargo(&'static str),
}

fn classify_units(plan: &BuildPlan) -> UnitCheck {
    if plan.units.is_empty() {
        return UnitCheck::NeedsCargo("no workspace units");
    }
    let created = plan.created_unix_secs;
    let check_one = |unit: &PlanUnit| -> Result<bool, &'static str> {
        // Check `# env-dep:` variables against current ambient env.
        for (var, expected) in &unit.env_deps {
            if var.starts_with("CARGO_") {
                // Cargo-managed env vars should only change if Cargo.toml or plan_env changed.
                continue;
            }
            let current = std::env::var(var).ok();
            if &current != expected {
                return Ok(true);
            }
        }
        // Check unit outputs exist and match stamps.
        if unit.outputs.is_empty() {
            return Err("unit has no recorded outputs");
        }
        if !all_stamps_match(&unit.outputs, created) {
            return Ok(true);
        }
        if let Some(uplift_stamp) = &unit.uplift_stamp
            && !file_stamp_matches(uplift_stamp, created)
        {
            return Ok(true);
        }
        // Check `.d` source files.
        if unit.dep_files.is_empty() {
            return Err("unit has no dep-info files");
        }
        if !all_stamps_match(&unit.dep_files, created) {
            return Ok(true);
        }
        Ok(false)
    };

    let statuses: Vec<Result<bool, &'static str>> = if plan.units.len() > 4 {
        std::thread::scope(|scope| {
            let handles: Vec<_> = plan
                .units
                .iter()
                .map(|u| scope.spawn(move || check_one(u)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or(Err("worker panic")))
                .collect()
        })
    } else {
        plan.units.iter().map(check_one).collect()
    };

    let mut dirty = Vec::new();
    for (idx, status) in statuses.into_iter().enumerate() {
        match status {
            Ok(true) => dirty.push(idx),
            Ok(false) => {}
            Err(reason) => return UnitCheck::NeedsCargo(reason),
        }
    }
    if dirty.is_empty() {
        UnitCheck::AllClean
    } else {
        UnitCheck::DirectDirty(dirty)
    }
}

/// True when every directly dirty unit AND every transitive downstream
/// dependent has a recorded `rustc` invocation, and no workspace member has an
/// untracked build script.
fn can_direct_rebuild(plan: &BuildPlan, dirty_direct: &[usize]) -> bool {
    if plan.has_untracked_build_script {
        return false;
    }
    let mut visited = vec![false; plan.units.len()];
    let mut stack = dirty_direct.to_vec();
    while let Some(idx) = stack.pop() {
        if visited[idx] {
            continue;
        }
        visited[idx] = true;
        if plan.units[idx].invocation.is_none() {
            return false;
        }
        for &dep in &plan.units[idx].dependents {
            if !visited[dep] {
                stack.push(dep);
            }
        }
    }
    true
}

fn is_linking_unit(unit: &PlanUnit) -> bool {
    unit.is_executable
        || unit.is_proc_macro
        || unit.uses_lto
        || unit.crate_types.iter().any(|t| {
            matches!(
                t.as_str(),
                "bin" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
            )
        })
}

fn primary_rlib_path(unit: &PlanUnit) -> Option<PathBuf> {
    unit.outputs
        .iter()
        .find(|o| o.path.extension().is_some_and(|e| e == "rlib"))
        .map(|o| o.path.clone())
}

fn primary_rmeta_path(unit: &PlanUnit) -> Option<PathBuf> {
    unit.outputs
        .iter()
        .find(|o| o.path.extension().is_some_and(|e| e == "rmeta"))
        .map(|o| o.path.clone())
}

/// True when `consumer` is a non-linking library whose `--extern` references
/// to `dep` exclusively point at `.rmeta` files, allowing `consumer` to start
/// compiling as soon as `dep` emits its `.rmeta` (overlapping with `dep`'s
/// LLVM codegen).
fn consumes_only_rmeta(consumer: &PlanUnit, dep: &PlanUnit) -> bool {
    if is_linking_unit(consumer) || is_linking_unit(dep) {
        return false;
    }
    let Some(inv) = &consumer.invocation else {
        return false;
    };
    let dep_outputs: HashSet<&Path> = dep.outputs.iter().map(|o| o.path.as_path()).collect();
    let mut matched_any = false;
    for ext in &inv.extern_paths {
        if dep_outputs.contains(ext.as_path()) {
            matched_any = true;
            if ext.extension().and_then(|e| e.to_str()) != Some("rmeta") {
                return false;
            }
        }
    }
    matched_any
}

struct UnitRunSnapshot {
    idx: usize,
    old_rmeta: Option<String>,
    old_rlib_hash: Option<String>,
    code: i32,
}

enum DagEvent {
    RmetaReady(usize),
    Finished(UnitRunSnapshot),
}

/// Event-driven, barrier-free in-process DAG executor (zero Cargo!) with true
/// `rustc` `.rmeta` pipelining (`lib -> lib` overlap while upstream runs LLVM
/// codegen) and `.rmeta`/`.rlib` early cutoff.
fn execute_direct_dag(
    plan: &mut BuildPlan,
    dirty_direct: &[usize],
    settings: &Settings,
    sink: Option<Arc<DiagnosticSink>>,
) -> Result<i32> {
    let n = plan.units.len();
    let mut api_dirty = vec![false; n];
    let mut code_dirty = vec![false; n];
    let mut rmeta_ready = vec![false; n];
    let mut full_done = vec![false; n];
    let mut started = vec![false; n];
    let mut old_rmeta_file_hashes: Vec<Option<String>> = vec![None; n];

    for &idx in dirty_direct {
        api_dirty[idx] = true;
    }

    // Precompute which (consumer, dep) edges can pipeline on `.rmeta`.
    let pipelinable: Vec<HashSet<usize>> = (0..n)
        .map(|i| {
            plan.units[i]
                .deps
                .iter()
                .copied()
                .filter(|&d| consumes_only_rmeta(&plan.units[i], &plan.units[d]))
                .collect()
        })
        .collect();

    let mut first_error: Option<i32> = None;
    let mut uplift_error: Option<anyhow::Error> = None;

    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel::<DagEvent>();
        let mut in_flight: usize = 0;

        loop {
            // 1. Settle any unstarted units whose deps are all `full_done` and
            //    that do NOT need rebuilding (forwarding `code_dirty` through
            //    non-LTO libraries).
            let mut progressed = true;
            while progressed {
                progressed = false;
                for i in 0..n {
                    if started[i] {
                        continue;
                    }
                    if !plan.units[i].deps.iter().all(|&d| full_done[d]) {
                        continue;
                    }
                    let needs_rebuild =
                        api_dirty[i] || (code_dirty[i] && is_linking_unit(&plan.units[i]));
                    if !needs_rebuild {
                        started[i] = true;
                        rmeta_ready[i] = true;
                        full_done[i] = true;
                        progressed = true;
                        if code_dirty[i] {
                            debug!(
                                crate_name = %plan.units[i].crate_name,
                                "direct_build: rmeta early cutoff skipped recompile"
                            );
                            for &dep in &plan.units[i].dependents {
                                code_dirty[dep] = true;
                            }
                        }
                    }
                }
            }

            // 2. Spawn all newly runnable dirty units (immediately on RmetaReady
            //    for pipelinable `lib -> lib` edges, or on full_done otherwise).
            if first_error.is_none() && uplift_error.is_none() {
                for idx in 0..n {
                    if started[idx] {
                        continue;
                    }
                    let needs_rebuild =
                        api_dirty[idx] || (code_dirty[idx] && is_linking_unit(&plan.units[idx]));
                    if !needs_rebuild {
                        continue;
                    }
                    let deps_ready = plan.units[idx].deps.iter().all(|&d| {
                        if pipelinable[idx].contains(&d) {
                            rmeta_ready[d]
                        } else {
                            full_done[d]
                        }
                    });
                    if !deps_ready {
                        continue;
                    }

                    let unit = &mut plan.units[idx];
                    let rlib = (!is_linking_unit(unit))
                        .then(|| primary_rlib_path(unit))
                        .flatten();
                    let old_rmeta = rlib
                        .as_deref()
                        .and_then(|p| extern_identity::rmeta_identity(p).ok());
                    let old_rlib_hash = rlib
                        .as_deref()
                        .and_then(|p| hash_file(p).ok())
                        .map(|h| h.to_hex().to_string());
                    old_rmeta_file_hashes[idx] = primary_rmeta_path(unit)
                        .as_deref()
                        .and_then(|p| hash_file(p).ok())
                        .map(|h| h.to_hex().to_string());

                    let Some(inv) = unit.invocation.as_mut() else {
                        first_error = Some(1);
                        break;
                    };
                    for var in unit.env_deps.keys() {
                        if var.starts_with("CARGO_") {
                            continue;
                        }
                        match std::env::var(var) {
                            Ok(val) => {
                                inv.env.insert(var.clone(), val);
                            }
                            Err(_) => {
                                inv.env.remove(var);
                            }
                        }
                    }

                    let has_pipelined_dependent = unit
                        .dependents
                        .iter()
                        .any(|&u| pipelinable[u].contains(&idx));
                    let program = inv.program.clone();
                    let os_args: Vec<OsString> = inv.args.iter().map(OsString::from).collect();
                    let cwd = inv.cwd.clone();
                    let env = inv.env.clone();
                    let tx_done = tx.clone();
                    let sink_clone = sink.clone();
                    let on_rmeta: Option<crate::wrapper::RmetaCallback> =
                        has_pipelined_dependent.then(|| {
                            let tx_meta = tx.clone();
                            Arc::new(move || {
                                let _ = tx_meta.send(DagEvent::RmetaReady(idx));
                            }) as crate::wrapper::RmetaCallback
                        });

                    started[idx] = true;
                    in_flight += 1;
                    scope.spawn(move || {
                        let code = crate::wrapper::run_recorded_pipelined(
                            settings,
                            &program,
                            &os_args,
                            &cwd,
                            &env,
                            sink_clone,
                            on_rmeta,
                        );
                        let _ = tx_done.send(DagEvent::Finished(UnitRunSnapshot {
                            idx,
                            old_rmeta,
                            old_rlib_hash,
                            code,
                        }));
                    });
                }
            }

            if in_flight == 0 {
                break;
            }

            // 3. Wait for the next pipelining or completion event.
            let Ok(event) = rx.recv() else {
                break;
            };
            match event {
                DagEvent::RmetaReady(idx) => {
                    if !rmeta_ready[idx] {
                        rmeta_ready[idx] = true;
                        let rmeta_changed = match (
                            primary_rmeta_path(&plan.units[idx])
                                .as_deref()
                                .and_then(|p| hash_file(p).ok())
                                .map(|h| h.to_hex().to_string()),
                            &old_rmeta_file_hashes[idx],
                        ) {
                            (Some(new_h), Some(old_h)) => &new_h != old_h,
                            _ => true,
                        };
                        if rmeta_changed {
                            debug!(
                                crate_name = %plan.units[idx].crate_name,
                                "direct_build: rmeta ready, pipelining downstream libs"
                            );
                            for &u in &plan.units[idx].dependents {
                                if pipelinable[u].contains(&idx) {
                                    api_dirty[u] = true;
                                }
                            }
                        }
                    }
                }
                DagEvent::Finished(outcome) => {
                    in_flight -= 1;
                    let idx = outcome.idx;
                    rmeta_ready[idx] = true;
                    full_done[idx] = true;
                    if outcome.code != 0 {
                        first_error = first_error.or(Some(outcome.code));
                        continue;
                    }

                    // Uplift rebuilt executable into `<profile>/<bin_name>`.
                    if let Some((src, dst)) = plan.units[idx].uplift.clone() {
                        if let Err(e) = uplift_executable(&src, &dst).with_context(|| {
                            format!("uplift {} -> {}", src.display(), dst.display())
                        }) {
                            if uplift_error.is_none() {
                                uplift_error = Some(e);
                            }
                            continue;
                        }
                        plan.units[idx].uplift_stamp = stamp_artifact(&dst);
                    }

                    // Refresh `.d` files, env-deps, and output stamps from disk.
                    refresh_unit_stamps(&mut plan.units[idx]);

                    // Decide downstream dirty propagation.
                    let dependents = plan.units[idx].dependents.clone();
                    if dependents.is_empty() {
                        continue;
                    }
                    let rlib = (!is_linking_unit(&plan.units[idx]))
                        .then(|| primary_rlib_path(&plan.units[idx]))
                        .flatten();
                    let (propagate_api, propagate_code) = match rlib {
                        Some(ref rlib_path) if outcome.old_rmeta.is_some() => {
                            let new_rmeta = extern_identity::rmeta_identity(rlib_path).ok();
                            let new_rlib_hash =
                                hash_file(rlib_path).ok().map(|h| h.to_hex().to_string());
                            if new_rlib_hash.is_some() && new_rlib_hash == outcome.old_rlib_hash {
                                // Byte-identical `.rlib` (e.g. comment-only edit): zero propagation!
                                (false, false)
                            } else if new_rmeta == outcome.old_rmeta {
                                // `.rmeta` unchanged, `.o` changed: early cutoff!
                                (false, true)
                            } else {
                                (true, true)
                            }
                        }
                        _ => (true, true),
                    };

                    for d in dependents {
                        if propagate_api {
                            api_dirty[d] = true;
                        }
                        if propagate_code {
                            code_dirty[d] = true;
                        }
                    }
                }
            }
        }
    });

    if let Some(err) = uplift_error {
        return Err(err);
    }
    if let Some(code) = first_error {
        return Ok(code);
    }
    if !full_done.iter().all(|&d| d) {
        anyhow::bail!("cycle in direct build unit DAG");
    }
    Ok(0)
}

fn uplift_executable(src: &Path, dst: &Path) -> Result<()> {
    if src == dst {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = UPLIFT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dst.with_file_name(format!(".naspeed-uplift-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let res = (|| -> Result<()> {
        let method = cow_copy::clone_or_copy(src, &tmp, CowMode::Auto)?;
        if method != cow_copy::Method::Hardlink
            && let Ok(meta) = std::fs::metadata(src)
        {
            let _ = crate::platform::set_mode(&tmp, crate::platform::mode_of(&meta) | 0o200);
        }
        std::fs::rename(&tmp, dst)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn refresh_unit_stamps(unit: &mut PlanUnit) {
    let cwd = unit
        .invocation
        .as_ref()
        .map(|i| i.cwd.as_path())
        .unwrap_or_else(|| Path::new("."));
    let inv_env = unit.invocation.as_ref().map(|i| &i.env);
    let (dep_files, env_deps) = read_dep_info_stamps(unit.dep_info_path.as_deref(), cwd, inv_env);
    if !dep_files.is_empty() {
        unit.dep_files = dep_files;
    }
    unit.env_deps = env_deps;
    let output_paths: Vec<PathBuf> = unit.outputs.iter().map(|o| o.path.clone()).collect();
    unit.outputs = output_paths
        .iter()
        .filter_map(|p| stamp_artifact(p))
        .collect();
}

/// Execute the built binary directly with Cargo-compatible runtime environment,
/// honoring any configured Cargo target `runner`.
fn exec_binary(exe: &ExecutableInfo, prog_args: &[OsString]) -> Result<Option<u8>> {
    if !exe.path.is_file() {
        return Ok(None);
    }
    let mut cmd = if let Some((prog, prefix)) = exe.runner.split_first() {
        let mut c = Command::new(prog);
        c.args(prefix).arg(&exe.path).args(prog_args);
        c
    } else {
        let mut c = Command::new(&exe.path);
        c.args(prog_args);
        c
    };
    for (k, v) in &exe.runtime_env {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec()).with_context(|| format!("exec {}", exe.path.display()))
    }
    #[cfg(not(unix))]
    {
        let status = cmd
            .status()
            .with_context(|| format!("run {}", exe.path.display()))?;
        Ok(Some(crate::wrapper::exit_code(status).clamp(0, 255) as u8))
    }
}

struct CargoArtifactMsg {
    manifest_path: PathBuf,
    target_name: String,
    target_kinds: Vec<String>,
    crate_types: Vec<String>,
    src_path: PathBuf,
    filenames: Vec<PathBuf>,
    executable: Option<PathBuf>,
}

/// Run `cargo build <cargo_args> --message-format=json-render-diagnostics`,
/// capture recorded local `rustc` invocations + Cargo artifact graph, persist
/// the compiled `BuildPlan`, and for `ns run` execute the built binary.
fn record_via_cargo(
    verb: &str,
    cargo_args: &[OsString],
    prog_args: &[OsString],
    ws: &DiscoveredWorkspace,
    plan_dir: &Path,
    plan_path: &Path,
    prev_plan: Option<&BuildPlan>,
) -> Result<Option<u8>> {
    std::fs::create_dir_all(plan_dir).ok();
    let seq = UPLIFT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_record = plan_dir.join(format!(".rec-{}-{seq}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&tmp_record);

    let mut cmd = crate::dev::cargo_runner::cargo_command();
    cmd.arg("build")
        .args(cargo_args)
        .arg("--message-format=json-render-diagnostics")
        .env(RECORD_PLAN_ENV, &tmp_record)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    // Ensure naspeed wraps rustc during recording unless the caller explicitly
    // set RUSTC_WRAPPER (including `RUSTC_WRAPPER=""`).
    if std::env::var_os("RUSTC_WRAPPER").is_none()
        && let Some(wrapper) = wrapper_exe()
    {
        cmd.env("RUSTC_WRAPPER", wrapper);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_record);
            return Err(e).context("run cargo build");
        }
    };

    let stdout = child.stdout.take().context("cargo stdout")?;
    let mut artifacts = Vec::new();
    let mut build_script_out_dirs = Vec::new();
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match msg["reason"].as_str() {
            Some("compiler-artifact") => {
                if let Some(a) = parse_artifact_msg(&msg) {
                    artifacts.push(a);
                }
            }
            Some("build-script-executed") => {
                if let Some(out_dir) = msg["out_dir"].as_str() {
                    build_script_out_dirs.push(normalize_path(Path::new(out_dir)));
                }
            }
            _ => {}
        }
    }

    let status = child.wait().context("wait for cargo build")?;
    let recorded = read_recorded_invocations(&tmp_record);
    let _ = std::fs::remove_file(&tmp_record);

    let code = crate::wrapper::exit_code(status);
    if code != 0 {
        return Ok(Some(code.clamp(0, 255) as u8));
    }

    let plan = compile_plan(
        ws,
        cargo_args,
        &artifacts,
        &build_script_out_dirs,
        &recorded,
        prev_plan,
    );
    if let Some(plan) = plan {
        let _ = save_plan(plan_path, &plan);
        if verb == "build" {
            return Ok(Some(0));
        }
        if let Some(exe) = &plan.run_executable {
            return exec_binary(exe, prog_args);
        }
        // Ambiguous or no executable (e.g. library crate or multi-bin without
        // `default-run`): fall back to `cargo run` so Cargo emits its exact error.
        return Ok(None);
    }

    if verb == "build" {
        Ok(Some(0))
    } else {
        Ok(None)
    }
}

pub(crate) fn wrapper_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let real = dunce::canonicalize(&exe).unwrap_or(exe);
    if !crate::cli::invoked_as_ns(real.as_os_str()) {
        Some(real)
    } else {
        let sibling = real.with_file_name(crate::platform::exe_name("naspeed"));
        sibling.is_file().then_some(sibling)
    }
}

fn parse_artifact_msg(msg: &Value) -> Option<CargoArtifactMsg> {
    let manifest_path = PathBuf::from(msg["manifest_path"].as_str()?);
    let target = &msg["target"];
    let target_name = target["name"].as_str()?.to_owned();
    let src_path = PathBuf::from(target["src_path"].as_str()?);
    let target_kinds: Vec<String> = target["kind"]
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let crate_types: Vec<String> = target["crate_types"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let filenames: Vec<PathBuf> = msg["filenames"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| normalize_path(Path::new(s))))
                .collect()
        })
        .unwrap_or_default();
    let executable = msg["executable"]
        .as_str()
        .map(|s| normalize_path(Path::new(s)));
    Some(CargoArtifactMsg {
        manifest_path: normalize_path(&manifest_path),
        target_name,
        target_kinds,
        crate_types,
        src_path: normalize_path(&src_path),
        filenames,
        executable,
    })
}

fn read_recorded_invocations(path: &Path) -> Vec<RecordedInvocation> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Ok(inv) = serde_json::from_str::<RecordedInvocation>(&line) {
            out.push(inv);
        }
    }
    out
}

fn compile_plan(
    ws: &DiscoveredWorkspace,
    cargo_args: &[OsString],
    artifacts: &[CargoArtifactMsg],
    build_script_out_dirs: &[PathBuf],
    recorded: &[RecordedInvocation],
    prev_plan: Option<&BuildPlan>,
) -> Option<BuildPlan> {
    let home = cargo_home();
    let runner = resolve_target_runner(&ws.root, cargo_args);
    let prev_by_key: HashMap<&str, &PlanUnit> = prev_plan
        .map(|p| p.units.iter().map(|u| (u.unit_key.as_str(), u)).collect())
        .unwrap_or_default();

    let mut units: Vec<PlanUnit> = Vec::new();
    let mut executables: Vec<ExecutableInfo> = Vec::new();
    let mut manifest_set: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pkg_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut local_out_dirs: BTreeSet<(PathBuf, PathBuf)> = BTreeSet::new(); // (out_dir, manifest_dir)

    // Always track workspace root Cargo.toml + Cargo.lock.
    manifest_set.insert(ws.root.join("Cargo.toml"));

    for art in artifacts {
        // Ignore registry/git crates and custom-build targets.
        if cacheability::source_root(&art.manifest_path, &home).is_some() {
            continue;
        }
        if art.target_kinds.iter().any(|k| k == "custom-build") {
            continue;
        }
        manifest_set.insert(art.manifest_path.clone());
        if let Some(pkg_dir) = art.manifest_path.parent() {
            pkg_dirs.insert(pkg_dir.to_path_buf());
        }

        let unit_key = format!(
            "{}|{}|{}|{}",
            art.manifest_path.display(),
            art.target_name,
            art.target_kinds.join(","),
            art.src_path.display()
        );
        let crate_name = art.target_name.replace('-', "_");
        let is_executable = art.executable.is_some()
            || art
                .target_kinds
                .iter()
                .any(|k| matches!(k.as_str(), "bin" | "example" | "test" | "bench"));
        let is_proc_macro = art.crate_types.iter().any(|t| t == "proc-macro");

        // Match newly recorded invocation, or preserve from previous plan.
        let matched_inv = match_recorded_invocation(art, &crate_name, is_executable, recorded)
            .cloned()
            .or_else(|| {
                prev_by_key
                    .get(unit_key.as_str())
                    .and_then(|u| u.invocation.clone())
            });

        let uses_lto = matched_inv.as_ref().is_some_and(|i| i.uses_lto);

        // Collect workspace build-script OUT_DIRs so we can capture `rerun-if-*`.
        if let Some(inv) = &matched_inv
            && let Some(od) = inv.env.get("OUT_DIR")
            && let Some(mdir) = &inv.manifest_dir
        {
            local_out_dirs.insert((normalize_path(Path::new(od)), mdir.clone()));
        }

        // Determine dep-info path, outputs, and uplift pair.
        let (dep_info_path, output_paths, uplift) = if let Some(inv) = &matched_inv {
            let dep = inv.out_dir.join(format!("{}.d", inv.output_stem));
            let mut outs = collect_unit_outputs(&inv.out_dir, &inv.output_stem, is_executable);
            if outs.is_empty() {
                outs = art.filenames.clone();
            }
            let uplift = art.executable.as_ref().and_then(|uplifted| {
                let deps_bin = inv
                    .out_dir
                    .join(crate::platform::exe_name(&inv.output_stem));
                (deps_bin.is_file() && &deps_bin != uplifted)
                    .then(|| (normalize_path(&deps_bin), uplifted.clone()))
            });
            (dep.is_file().then_some(dep), outs, uplift)
        } else {
            // Unrecorded fresh unit: derive `.d` and outputs from Cargo's `filenames`.
            let dep = derive_dep_info_from_filenames(&art.filenames);
            (dep, art.filenames.clone(), None)
        };

        let cwd = matched_inv
            .as_ref()
            .map(|i| i.cwd.as_path())
            .unwrap_or(ws.root.as_path());
        let (dep_files, env_deps) = read_dep_info_stamps(
            dep_info_path.as_deref(),
            cwd,
            matched_inv.as_ref().map(|i| &i.env),
        );
        let outputs: Vec<FileStamp> = output_paths
            .iter()
            .filter_map(|p| stamp_artifact(p))
            .collect();
        let uplift_stamp = uplift.as_ref().and_then(|(_, dst)| stamp_artifact(dst));

        if let Some(exe_path) = &art.executable
            && art
                .target_kinds
                .iter()
                .any(|k| k == "bin" || k == "example")
        {
            let runtime_env = build_runtime_env(
                &art.manifest_path,
                &art.target_name,
                matched_inv.as_ref(),
                build_script_out_dirs,
            );
            executables.push(ExecutableInfo {
                target_name: art.target_name.clone(),
                manifest_path: art.manifest_path.clone(),
                path: exe_path.clone(),
                runner: runner.clone(),
                runtime_env,
            });
        }

        units.push(PlanUnit {
            unit_key,
            crate_name,
            crate_types: art.crate_types.clone(),
            is_executable,
            is_proc_macro,
            uses_lto,
            invocation: matched_inv,
            dep_info_path,
            dep_files,
            env_deps,
            outputs,
            uplift,
            uplift_stamp,
            deps: Vec::new(),
            dependents: Vec::new(),
        });
    }

    if units.is_empty() {
        return None;
    }

    // Build intra-workspace DAG edges by matching each unit's `--extern` paths
    // against upstream units' output paths. Also collect external (non-workspace)
    // `--extern` paths into `external_deps`.
    let mut output_owner: HashMap<PathBuf, usize> = HashMap::new();
    for (idx, u) in units.iter().enumerate() {
        for o in &u.outputs {
            output_owner.insert(normalize_path(&o.path), idx);
        }
    }
    let mut external_dep_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for idx in 0..units.len() {
        let externs = units[idx]
            .invocation
            .as_ref()
            .map(|i| i.extern_paths.clone())
            .unwrap_or_default();
        let mut upstream = BTreeSet::new();
        for ext in externs {
            if let Some(&owner) = output_owner.get(&ext) {
                if owner != idx {
                    upstream.insert(owner);
                }
            } else if ext.is_file() {
                external_dep_paths.insert(ext);
            }
        }
        units[idx].deps = upstream.into_iter().collect();
    }
    for idx in 0..units.len() {
        let deps = units[idx].deps.clone();
        for d in deps {
            units[d].dependents.push(idx);
        }
    }

    // Collect Cargo-level file triggers, absent probes, watched dirs, and build-script triggers.
    let mut manifest_files: Vec<FileStamp> = Vec::new();
    let mut absent_probes: Vec<PathBuf> = Vec::new();
    let mut watched_dirs: Vec<DirStamp> = Vec::new();
    let mut cargo_env_triggers: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut has_untracked_build_script = false;

    let mut seen_files: HashSet<PathBuf> = HashSet::new();
    let mut seen_absent: HashSet<PathBuf> = HashSet::new();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();

    let mut track_path = |p: PathBuf| {
        let p = normalize_path(&p);
        if p.is_file() {
            if seen_files.insert(p.clone())
                && let Some(s) = stamp_file(&p)
            {
                manifest_files.push(s);
            }
        } else if p.is_dir() {
            if seen_dirs.insert(p.clone())
                && let Some(d) = stamp_dir(&p)
            {
                watched_dirs.push(d);
            }
        } else if seen_absent.insert(p.clone()) {
            absent_probes.push(p);
        }
    };

    for m in &manifest_set {
        track_path(m.clone());
    }
    track_path(ws.root.join("Cargo.lock"));
    track_path(ws.root.join("rust-toolchain.toml"));
    track_path(ws.root.join("rust-toolchain"));
    track_path(ws.root.join(".cargo/config.toml"));
    track_path(ws.root.join(".cargo/config"));
    track_path(home.join("config.toml"));
    track_path(home.join("config"));

    // Per-package Cargo auto-discovery probes: `build.rs`, `src/main.rs`,
    // `src/lib.rs`, `src/bin/`, `examples/`.
    for pkg_dir in &pkg_dirs {
        track_path(pkg_dir.join("build.rs"));
        // Only probe existence for auto-discovered entry points that don't yet exist
        // (existing ones are already covered in unit.dep_files!).
        for entry in ["src/main.rs", "src/lib.rs"] {
            let p = pkg_dir.join(entry);
            if !p.exists() {
                track_path(p);
            }
        }
        // Watch `src/bin/` for added/removed binary targets.
        track_path(pkg_dir.join("src/bin"));
    }

    // Build-script `rerun-if-changed` & `rerun-if-env-changed` triggers.
    for (out_dir, manifest_dir) in &local_out_dirs {
        let stdout_path = crate::target_layout::build_script_stdout(out_dir);
        let Ok(text) = std::fs::read_to_string(&stdout_path) else {
            has_untracked_build_script = true;
            continue;
        };
        let declared = rerun_inputs(&text);
        if declared.is_empty() {
            has_untracked_build_script = true;
            continue;
        }
        for item in declared {
            if let Some(rel) = item.strip_prefix("file:") {
                let full = manifest_dir.join(rel);
                track_path(full);
            } else if let Some(var) = item.strip_prefix("env:") {
                let val = std::env::var(var).ok();
                cargo_env_triggers.insert(var.to_owned(), val);
            }
        }
    }

    let external_deps: Vec<FileStamp> = external_dep_paths
        .iter()
        .filter_map(|p| stamp_artifact(p))
        .collect();

    let run_executable = resolve_run_executable(&executables, &ws.package_dir);

    Some(BuildPlan {
        version: PLAN_VERSION,
        created_unix_secs: now_unix_secs(),
        workspace_root: ws.root.clone(),
        target_dir: ws.target_dir.clone(),
        plan_env: capture_plan_env(),
        manifest_files,
        absent_probes,
        watched_dirs,
        cargo_env_triggers,
        has_untracked_build_script,
        external_deps,
        units,
        executables,
        run_executable,
    })
}

fn match_recorded_invocation<'a>(
    art: &CargoArtifactMsg,
    crate_name: &str,
    is_executable: bool,
    recorded: &'a [RecordedInvocation],
) -> Option<&'a RecordedInvocation> {
    let manifest_dir = art.manifest_path.parent().map(normalize_path);
    // 1. Exact match by (crate_name, is_executable, input_path, manifest_dir).
    if let Some(found) = recorded.iter().find(|r| {
        r.crate_name == crate_name
            && r.is_executable == is_executable
            && r.input_path == art.src_path
            && r.manifest_dir == manifest_dir
    }) {
        return Some(found);
    }
    // 2. Match by artifact filename inside `out_dir` with matching stem.
    recorded.iter().find(|r| {
        r.crate_name == crate_name
            && r.is_executable == is_executable
            && art.filenames.iter().any(|f| {
                f.parent() == Some(r.out_dir.as_path())
                    && f.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        n.starts_with(&format!("lib{}.", r.output_stem))
                            || n.starts_with(&format!("{}.", r.output_stem))
                            || n == crate::platform::exe_name(&r.output_stem)
                    })
            })
    })
}

fn collect_unit_outputs(out_dir: &Path, stem: &str, is_executable: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if is_executable {
        let bin = out_dir.join(crate::platform::exe_name(stem));
        if bin.is_file() {
            out.push(normalize_path(&bin));
        }
    } else {
        for ext in ["rlib", "rmeta", "dylib", "so", "dll", "a"] {
            let lib = out_dir.join(format!("lib{stem}.{ext}"));
            if lib.is_file() {
                out.push(normalize_path(&lib));
            }
            let plain = out_dir.join(format!("{stem}.{ext}"));
            if plain.is_file() && !out.contains(&plain) {
                out.push(normalize_path(&plain));
            }
        }
    }
    out
}

fn derive_dep_info_from_filenames(filenames: &[PathBuf]) -> Option<PathBuf> {
    for f in filenames {
        let name = f.file_name()?.to_str()?;
        let stem = name.strip_prefix("lib").unwrap_or(name).split('.').next()?;
        let candidate = f.with_file_name(format!("{stem}.d"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn read_dep_info_stamps(
    dep_info_path: Option<&Path>,
    cwd: &Path,
    inv_env: Option<&BTreeMap<String, String>>,
) -> (Vec<FileStamp>, BTreeMap<String, Option<String>>) {
    let Some(path) = dep_info_path else {
        return (Vec::new(), BTreeMap::new());
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (Vec::new(), BTreeMap::new());
    };
    let dep_paths: Vec<PathBuf> = cache_key::dep_info_files(&raw)
        .into_iter()
        .map(|rel| normalize_path(&cwd.join(rel)))
        .collect();
    let dep_files = stamp_files_parallel(&dep_paths);
    let mut env_deps = BTreeMap::new();
    for name in cache_key::env_dep_names(&raw) {
        if name.starts_with("CARGO_") {
            continue;
        }
        let ambient = std::env::var(&name).ok();
        // Skip env vars injected by Cargo / `build.rs` (`cargo:rustc-env=...`)
        // rather than inherited from the caller's shell environment.
        if let Some(recorded_env) = inv_env
            && recorded_env.get(&name) != ambient.as_ref()
        {
            continue;
        }
        env_deps.insert(name, ambient);
    }
    (dep_files, env_deps)
}

fn resolve_run_executable(
    executables: &[ExecutableInfo],
    package_dir: &Path,
) -> Option<ExecutableInfo> {
    if executables.len() == 1 {
        return Some(executables[0].clone());
    }
    if executables.len() > 1 {
        // Respect `[package] default-run = "..."` if set in current package manifest.
        let manifest = package_dir.join("Cargo.toml");
        if let Ok(text) = std::fs::read_to_string(&manifest)
            && let Ok(val) = toml::from_str::<toml::Value>(&text)
            && let Some(default_run) = val
                .get("package")
                .and_then(|p| p.get("default-run"))
                .and_then(|v| v.as_str())
            && let Some(found) = executables.iter().find(|e| e.target_name == default_run)
        {
            return Some(found.clone());
        }
    }
    None
}

fn build_runtime_env(
    manifest_path: &Path,
    target_name: &str,
    inv: Option<&RecordedInvocation>,
    build_script_out_dirs: &[PathBuf],
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if let Some(dir) = manifest_path.parent() {
        env.insert(
            "CARGO_MANIFEST_DIR".into(),
            dir.to_string_lossy().into_owned(),
        );
    }
    env.insert(
        "CARGO_MANIFEST_PATH".into(),
        manifest_path.to_string_lossy().into_owned(),
    );
    env.insert("CARGO_BIN_NAME".into(), target_name.to_owned());

    // Copy Cargo package metadata & dynamic loader paths from the recorded rustc env.
    if let Some(inv) = inv {
        for (k, v) in &inv.env {
            if k.starts_with("CARGO_PKG_")
                || matches!(
                    k.as_str(),
                    "DYLD_FALLBACK_LIBRARY_PATH" | "LD_LIBRARY_PATH" | "OUT_DIR"
                )
            {
                env.insert(k.clone(), v.clone());
            }
        }
    }

    // Prepend any build-script OUT_DIRs to the platform dynamic library search path.
    if !build_script_out_dirs.is_empty() {
        let loader_var = if cfg!(target_os = "macos") {
            "DYLD_FALLBACK_LIBRARY_PATH"
        } else if cfg!(unix) {
            "LD_LIBRARY_PATH"
        } else {
            "PATH"
        };
        let sep = if cfg!(windows) { ";" } else { ":" };
        let mut parts: Vec<String> = build_script_out_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if let Some(existing) = env
            .get(loader_var)
            .cloned()
            .or_else(|| std::env::var(loader_var).ok())
            && !existing.is_empty()
        {
            parts.push(existing);
        }
        env.insert(loader_var.into(), parts.join(sep));
    }

    env
}

fn extract_target_arg(cargo_args: &[OsString]) -> Option<String> {
    let mut iter = cargo_args.iter();
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else { continue };
        if s == "--target"
            && let Some(val) = iter.next().and_then(|v| v.to_str())
        {
            return Some(val.to_owned());
        }
        if let Some(val) = s.strip_prefix("--target=") {
            return Some(val.to_owned());
        }
    }
    None
}

fn resolve_target_runner(cwd: &Path, cargo_args: &[OsString]) -> Vec<String> {
    let Ok(cfg) = cargo_config2::Config::load_with_cwd(cwd) else {
        return Vec::new();
    };
    let target_triple = extract_target_arg(cargo_args)
        .or_else(|| {
            cfg.build
                .target
                .as_ref()
                .and_then(|t| t.first())
                .map(|t| t.triple().to_owned())
        })
        .or_else(|| cfg.host_triple().ok().map(str::to_owned));
    let Some(triple) = target_triple else {
        return Vec::new();
    };
    let Ok(Some(runner)) = cfg.runner(triple.as_str()) else {
        return Vec::new();
    };
    let mut out = vec![runner.path.to_string_lossy().into_owned()];
    out.extend(
        runner
            .args
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned()),
    );
    out
}

fn load_plan(path: &Path) -> Option<BuildPlan> {
    let text = std::fs::read_to_string(path).ok()?;
    let plan: BuildPlan = serde_json::from_str(&text).ok()?;
    (plan.version == PLAN_VERSION).then_some(plan)
}

fn save_plan(path: &Path, plan: &BuildPlan) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = UPLIFT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".plan-tmp-{}-{seq}", std::process::id()));
    let data = serde_json::to_vec(plan)?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Filter `--message-format*` out of `ns dev`'s `cargo build` args so the
/// shape key is stable across TTY/non-TTY runs.
fn dev_build_os_args(args: &[String]) -> Vec<OsString> {
    args.iter()
        .skip_while(|a| a.as_str() == "build")
        .filter(|a| !a.starts_with("--message-format"))
        .map(OsString::from)
        .collect()
}

fn dev_plan_path(
    root: &Path,
    cargo_args: &[OsString],
    live: Option<&str>,
    driver: Option<&Path>,
) -> Option<(DiscoveredWorkspace, PathBuf)> {
    let root = normalize_path(root);
    let ws = discover_workspace(&root, cargo_args)?;
    let mut h = blake3::Hasher::new();
    h.update(b"naspeed-dev-direct-plan-v1\x1f");
    h.update(ws.root.to_string_lossy().as_bytes());
    h.update(b"\x1f");
    for arg in cargo_args {
        h.update(arg.to_string_lossy().as_bytes());
        h.update(b"\x1e");
    }
    h.update(b"\x1f");
    if let Some(sel) = live {
        h.update(sel.as_bytes());
    }
    h.update(b"\x1f");
    if let Some(drv) = driver {
        h.update(drv.to_string_lossy().as_bytes());
    }
    let key = h.finalize().to_hex()[..32].to_owned();
    let plan_path = ws.target_dir.join(".naspeed-plan").join(format!("dev-{key}.json"));
    Some((ws, plan_path))
}

/// Allocate a temporary JSONL path for recording workspace units during an
/// `ns dev` Cargo build.
pub(crate) fn new_dev_record_path(root: &Path, args: &[String]) -> Option<PathBuf> {
    if disabled_by_env() {
        return None;
    }
    let os_args = dev_build_os_args(args);
    let root = normalize_path(root);
    let ws = discover_workspace(&root, &os_args)?;
    let plan_dir = ws.target_dir.join(".naspeed-plan");
    std::fs::create_dir_all(&plan_dir).ok()?;
    let seq = UPLIFT_SEQ.fetch_add(1, Ordering::Relaxed);
    Some(plan_dir.join(format!(".dev-rec-{}-{seq}.jsonl", std::process::id())))
}

/// Persist a Zero-Cargo `BuildPlan` after a successful `ns dev` Cargo build so
/// subsequent `.rs` edits skip Cargo completely.
pub(crate) fn record_dev_plan(
    root: &Path,
    args: &[String],
    live: Option<&str>,
    driver: Option<&Path>,
    raw_json_lines: &[String],
    record_file: &Path,
) {
    let recorded = read_recorded_invocations(record_file);
    let _ = std::fs::remove_file(record_file);
    if disabled_by_env() {
        return;
    }
    let os_args = dev_build_os_args(args);
    let Some((ws, plan_path)) = dev_plan_path(root, &os_args, live, driver) else {
        return;
    };
    let mut artifacts = Vec::new();
    let mut build_script_out_dirs = Vec::new();
    for line in raw_json_lines {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match msg["reason"].as_str() {
            Some("compiler-artifact") => {
                if let Some(a) = parse_artifact_msg(&msg) {
                    artifacts.push(a);
                }
            }
            Some("build-script-executed") => {
                if let Some(out_dir) = msg["out_dir"].as_str() {
                    build_script_out_dirs.push(normalize_path(Path::new(out_dir)));
                }
            }
            _ => {}
        }
    }
    let prev_plan = load_plan(&plan_path);
    if let Some(plan) = compile_plan(
        &ws,
        &os_args,
        &artifacts,
        &build_script_out_dirs,
        &recorded,
        prev_plan.as_ref(),
    ) {
        let _ = save_plan(&plan_path, &plan);
    }
}

/// Try to serve an `ns dev` build cycle without spawning Cargo (Tier 0 no-op
/// or Tier 1 direct in-process DAG rebuild, supporting both plain `rustc` and
/// `naspeed-rustc-demand` / `lazy` / `split` workspace drivers).
///
/// Returns `Ok(Some(outcome))` when handled directly, or `Ok(None)` to fall
/// back cleanly to `run_cargo`.
pub(crate) fn try_dev_build(
    root: &Path,
    args: &[String],
    live: Option<&str>,
    driver: Option<&Path>,
    bus: &crate::dev::log_bus::LogBus,
) -> Result<Option<crate::dev::cargo_runner::CargoOutcome>> {
    use crate::dev::cargo_runner::CargoOutcome;
    use crate::dev::log_bus::{LogSource, Stream};

    if disabled_by_env() {
        return Ok(None);
    }
    let settings = Settings::load();
    if settings.disabled {
        return Ok(None);
    }
    let os_args = dev_build_os_args(args);
    if !is_supported_cargo_args(&os_args) {
        return Ok(None);
    }
    let Some((_, plan_path)) = dev_plan_path(root, &os_args, live, driver) else {
        return Ok(None);
    };
    let Some(mut plan) = load_plan(&plan_path) else {
        return Ok(None);
    };
    if !check_cargo_triggers(&plan) {
        return Ok(None);
    }

    let executables = |p: &BuildPlan| -> Vec<(String, PathBuf)> {
        p.executables
            .iter()
            .map(|e| (e.target_name.clone(), e.path.clone()))
            .collect()
    };

    match classify_units(&plan) {
        UnitCheck::AllClean => {
            info!("direct_build(dev): tier0 hit (0 cargo, 0 rustc)");
            Ok(Some(CargoOutcome {
                success: true,
                errors: Vec::new(),
                executables: executables(&plan),
                interrupted: false,
            }))
        }
        UnitCheck::DirectDirty(dirty_indices) => {
            if !can_direct_rebuild(&plan, &dirty_indices) {
                return Ok(None);
            }
            info!(
                dirty = dirty_indices.len(),
                "direct_build(dev): tier1 direct DAG rebuild (0 cargo)"
            );
            let sink = Arc::new(DiagnosticSink::default());
            match execute_direct_dag(&mut plan, &dirty_indices, &settings, Some(Arc::clone(&sink)))
            {
                Ok(code) => {
                    let lines = sink.lines.lock().unwrap().clone();
                    let errors = sink.errors.lock().unwrap().clone();
                    for chunk in lines {
                        for l in chunk.lines() {
                            bus.log(LogSource::Build, Stream::Stderr, l.to_owned());
                        }
                    }
                    if code == 0 {
                        plan.created_unix_secs = now_unix_secs();
                        let _ = save_plan(&plan_path, &plan);
                        Ok(Some(CargoOutcome {
                            success: true,
                            errors: Vec::new(),
                            executables: executables(&plan),
                            interrupted: false,
                        }))
                    } else {
                        Ok(Some(CargoOutcome {
                            success: false,
                            errors,
                            executables: Vec::new(),
                            interrupted: false,
                        }))
                    }
                }
                Err(e) => {
                    warn!("direct_build(dev): tier1 error, falling back to cargo: {e:#}");
                    Ok(None)
                }
            }
        }
        UnitCheck::NeedsCargo(_) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Zero-Cargo `ns test` driver
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedTestBin {
    binary: PathBuf,
    base_args: Vec<String>,
    cwd: PathBuf,
    cargo_env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TestBuildPlan {
    version: u32,
    build: BuildPlan,
    test_bins: Vec<RecordedTestBin>,
    test_plan_path: PathBuf,
}

pub(crate) struct TestRecording {
    pub units_file: PathBuf,
    pub bins_file: PathBuf,
    plan_path: PathBuf,
    test_plan_dst: PathBuf,
}

impl TestRecording {
    pub(crate) fn cleanup(self) {
        let _ = std::fs::remove_file(&self.units_file);
        let _ = std::fs::remove_file(&self.bins_file);
    }
}

fn split_test_args(args: &[OsString]) -> (&[OsString], &[OsString]) {
    if let Some(pos) = args.iter().position(|a| a == "--") {
        (&args[..pos], &args[pos + 1..])
    } else {
        (args, &[])
    }
}

fn is_supported_test_cargo_args(cargo_part: &[OsString]) -> bool {
    if !is_supported_cargo_args(cargo_part) {
        return false;
    }
    for arg in cargo_part {
        let Some(s) = arg.to_str() else {
            return false;
        };
        if matches!(s, "--doc" | "--fail-fast" | "--no-fail-fast") {
            if s == "--doc" {
                return false;
            }
        }
    }
    true
}

fn excludes_doctests(cargo_part: &[OsString]) -> bool {
    cargo_part.iter().any(|a| {
        a.to_str().is_some_and(|s| {
            matches!(
                s,
                "--lib"
                    | "--bin"
                    | "--bins"
                    | "--test"
                    | "--tests"
                    | "--example"
                    | "--examples"
                    | "--bench"
                    | "--benches"
                    | "--no-run"
            ) || s.starts_with("--bin=")
                || s.starts_with("--test=")
                || s.starts_with("--example=")
                || s.starts_with("--bench=")
        })
    })
}

fn test_shape_key(workspace_root: &Path, cwd: &Path, cargo_part: &[OsString]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"naspeed-test-direct-plan-v1\x1f");
    h.update(workspace_root.to_string_lossy().as_bytes());
    h.update(b"\x1f");
    h.update(cwd.to_string_lossy().as_bytes());
    h.update(b"\x1f");
    for arg in cargo_part {
        // Normalize out `--no-fail-fast` so it doesn't fragment plans.
        if arg == "--no-fail-fast" {
            continue;
        }
        h.update(arg.to_string_lossy().as_bytes());
        h.update(b"\x1e");
    }
    h.finalize().to_hex()[..32].to_owned()
}

/// Called from `testcache::run_binary` when `NASPEED_RECORD_TEST_BINS` is set.
pub(crate) fn record_test_bin_invocation(record_path: &Path, binary: &Path, args: &[OsString]) {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let Some(base_args) = args
        .iter()
        .map(|a| a.to_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
    else {
        return;
    };
    let mut cargo_env = BTreeMap::new();
    for (k, v) in current_env() {
        if (k.starts_with("CARGO_") && k != "CARGO_MAKEFLAGS")
            || matches!(
                k.as_str(),
                "OUT_DIR" | "DYLD_FALLBACK_LIBRARY_PATH" | "LD_LIBRARY_PATH"
            )
        {
            cargo_env.insert(k, v);
        }
    }
    let rec = RecordedTestBin {
        binary: normalize_path(&cwd.join(binary)),
        base_args,
        cwd: normalize_path(&cwd),
        cargo_env,
    };
    if let Ok(mut line) = serde_json::to_string(&rec) {
        line.push('\n');
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(record_path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

fn selected_packages_have_lib(project: &crate::project::Project, cargo_part: &[OsString]) -> bool {
    let mut selected: Vec<String> = Vec::new();
    let mut all = false;
    let mut iter = cargo_part.iter();
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else { continue };
        match s {
            "-p" | "--package" => {
                if let Some(pkg) = iter.next().and_then(|v| v.to_str()) {
                    selected.push(pkg.to_owned());
                }
            }
            "--workspace" | "--all" => all = true,
            other if other.starts_with("--package=") => {
                selected.push(other["--package=".len()..].to_owned());
            }
            _ => {}
        }
    }
    if all {
        return project.graph.members.iter().any(|m| m.has_lib);
    }
    if !selected.is_empty() {
        return project
            .graph
            .members
            .iter()
            .any(|m| selected.contains(&m.name) && m.has_lib);
    }
    let cwd = std::env::current_dir()
        .map(|p| normalize_path(&p))
        .unwrap_or_default();
    if let Some(member) = project
        .graph
        .members
        .iter()
        .find(|m| normalize_path(&m.dir) == cwd)
    {
        return member.has_lib;
    }
    project.graph.members.iter().any(|m| m.has_lib)
}

pub(crate) fn prepare_test_recording(
    project: &crate::project::Project,
    cargo_args: &[OsString],
) -> Option<TestRecording> {
    if disabled_by_env() {
        return None;
    }
    if std::env::var_os("RUSTC_WORKSPACE_WRAPPER").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let (cargo_part, _) = split_test_args(cargo_args);
    if !is_supported_test_cargo_args(cargo_part) {
        return None;
    }
    // Only record when doctests won't run (either excluded by flags or none of
    // the selected packages has a `lib` target).
    if !excludes_doctests(cargo_part) && selected_packages_have_lib(project, cargo_part) {
        return None;
    }
    let cwd = normalize_path(&std::env::current_dir().ok()?);
    let root = normalize_path(&project.graph.root);
    let target_dir = normalize_path(&project.graph.target_dir);
    let plan_dir = target_dir.join(".naspeed-plan");
    std::fs::create_dir_all(&plan_dir).ok()?;
    let key = test_shape_key(&root, &cwd, cargo_part);
    let seq = UPLIFT_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let units_file = plan_dir.join(format!(".test-units-{pid}-{seq}.jsonl"));
    let bins_file = plan_dir.join(format!(".test-bins-{pid}-{seq}.jsonl"));
    let _ = std::fs::remove_file(&units_file);
    let _ = std::fs::remove_file(&bins_file);
    Some(TestRecording {
        units_file,
        bins_file,
        plan_path: plan_dir.join(format!("test-{key}.json")),
        test_plan_dst: plan_dir.join(format!("testplan-{key}.json")),
    })
}

fn load_cached_invocations_in_plan_dir(plan_dir: &Path) -> Vec<RecordedInvocation> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(plan_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || name.starts_with("testplan-") || name.starts_with('.') {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if name.starts_with("test-") {
            if let Ok(tp) = serde_json::from_str::<TestBuildPlan>(&text) {
                for u in tp.build.units {
                    if let Some(inv) = u.invocation {
                        out.push(inv);
                    }
                }
            }
        } else if let Ok(p) = serde_json::from_str::<BuildPlan>(&text) {
            for u in p.units {
                if let Some(inv) = u.invocation {
                    out.push(inv);
                }
            }
        }
    }
    out
}

pub(crate) fn finish_test_recording(
    project: &crate::project::Project,
    cargo_args: &[OsString],
    tmp_test_plan_path: &Path,
    rec: TestRecording,
) {
    let recorded_units = read_recorded_invocations(&rec.units_file);
    let mut test_bins: Vec<RecordedTestBin> = std::fs::File::open(&rec.bins_file)
        .ok()
        .map(|f| {
            BufReader::new(f)
                .lines()
                .map_while(Result::ok)
                .filter_map(|l| serde_json::from_str(&l).ok())
                .collect()
        })
        .unwrap_or_default();
    let _ = std::fs::remove_file(&rec.units_file);
    let _ = std::fs::remove_file(&rec.bins_file);

    let (cargo_part, binary_part) = split_test_args(cargo_args);
    let no_run = cargo_part.iter().any(|a| a == "--no-run");
    if !no_run && test_bins.is_empty() {
        return;
    }
    // Strip the trailing `-- <binary_part>` args from each recorded test bin so
    // subsequent calls with different `-- <args>` reuse the same plan.
    let trailing: Vec<String> = binary_part
        .iter()
        .filter_map(|a| a.to_str().map(str::to_owned))
        .collect();
    if !trailing.is_empty() {
        for tb in &mut test_bins {
            if tb.base_args.ends_with(&trailing) {
                let keep = tb.base_args.len() - trailing.len();
                tb.base_args.truncate(keep);
            }
        }
    }

    // Persist the TestPlan JSON so Zero-Cargo `ns test` never needs `cargo metadata`.
    if let Ok(bytes) = std::fs::read(tmp_test_plan_path) {
        let seq = UPLIFT_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = rec
            .test_plan_dst
            .with_file_name(format!(".tp-tmp-{}-{seq}", std::process::id()));
        if std::fs::write(&tmp, bytes).is_err() || std::fs::rename(&tmp, &rec.test_plan_dst).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
    } else {
        return;
    }

    let root = normalize_path(&project.graph.root);
    let target_dir = normalize_path(&project.graph.target_dir);
    let plan_dir = target_dir.join(".naspeed-plan");

    // Index all known recorded invocations (newly recorded take priority over
    // previously saved plans in `.naspeed-plan/`).
    let mut inv_by_stem: HashMap<(PathBuf, String), RecordedInvocation> = HashMap::new();
    for inv in load_cached_invocations_in_plan_dir(&plan_dir) {
        inv_by_stem.insert((inv.out_dir.clone(), inv.output_stem.clone()), inv);
    }
    for inv in recorded_units {
        inv_by_stem.insert((inv.out_dir.clone(), inv.output_stem.clone()), inv);
    }
    let mut output_to_stem: HashMap<PathBuf, (PathBuf, String)> = HashMap::new();
    for ((out_dir, stem), inv) in &inv_by_stem {
        for p in collect_unit_outputs(out_dir, stem, inv.is_executable) {
            output_to_stem.insert(p, (out_dir.clone(), stem.clone()));
        }
    }

    // Seed with recorded test binaries and any `CARGO_BIN_EXE_*` binaries plus
    // all newly recorded units, then close transitively over `--extern` edges.
    let mut needed_stems: BTreeSet<(PathBuf, String)> = BTreeSet::new();
    let mut queue: Vec<(PathBuf, String)> = Vec::new();
    let mut unrecorded_bins: Vec<PathBuf> = Vec::new();

    for tb in &test_bins {
        if let Some(key) = output_to_stem.get(&tb.binary) {
            if needed_stems.insert(key.clone()) {
                queue.push(key.clone());
            }
        } else {
            unrecorded_bins.push(tb.binary.clone());
        }
        for (k, v) in &tb.cargo_env {
            if k.starts_with("CARGO_BIN_EXE_") {
                let p = normalize_path(Path::new(v));
                if let Some(key) = output_to_stem.get(&p)
                    && needed_stems.insert(key.clone())
                {
                    queue.push(key.clone());
                }
            }
        }
    }
    // If `--no-run` had no executed bins, seed with everything just recorded.
    if queue.is_empty() {
        for key in inv_by_stem.keys() {
            if needed_stems.insert(key.clone()) {
                queue.push(key.clone());
            }
        }
    }

    let mut unrecorded_workspace_rlibs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut external_dep_paths: BTreeSet<PathBuf> = BTreeSet::new();
    while let Some(key) = queue.pop() {
        let Some(inv) = inv_by_stem.get(&key) else {
            continue;
        };
        for ext in &inv.extern_paths {
            if let Some(up_key) = output_to_stem.get(ext) {
                if needed_stems.insert(up_key.clone()) {
                    queue.push(up_key.clone());
                }
            } else if ext.is_file() {
                if let Some(dep_file) = derive_dep_info_from_filenames(std::slice::from_ref(ext))
                    && let Ok(raw) = std::fs::read_to_string(&dep_file)
                    && cache_key::dep_info_files(&raw)
                        .iter()
                        .any(|f| normalize_path(&root.join(f)).starts_with(&root))
                {
                    unrecorded_workspace_rlibs.insert(ext.clone());
                } else {
                    external_dep_paths.insert(ext.clone());
                }
            }
        }
    }

    // Build `PlanUnit`s for all recorded + unrecorded workspace units.
    let mut units: Vec<PlanUnit> = Vec::new();
    let mut local_out_dirs: BTreeSet<(PathBuf, PathBuf)> = BTreeSet::new();

    for key in &needed_stems {
        let Some(inv) = inv_by_stem.get(key) else {
            continue;
        };
        if let Some(od) = inv.env.get("OUT_DIR")
            && let Some(mdir) = &inv.manifest_dir
        {
            local_out_dirs.insert((normalize_path(Path::new(od)), mdir.clone()));
        }
        let dep_path = inv.out_dir.join(format!("{}.d", inv.output_stem));
        let dep_info_path = dep_path.is_file().then_some(dep_path);
        let (dep_files, env_deps) =
            read_dep_info_stamps(dep_info_path.as_deref(), &inv.cwd, Some(&inv.env));
        let output_paths = collect_unit_outputs(&inv.out_dir, &inv.output_stem, inv.is_executable);
        let outputs: Vec<FileStamp> = output_paths
            .iter()
            .filter_map(|p| stamp_artifact(p))
            .collect();
        let unit_key = format!(
            "{}|{}|{}",
            inv.out_dir.display(),
            inv.output_stem,
            inv.input_path.display()
        );
        units.push(PlanUnit {
            unit_key,
            crate_name: inv.crate_name.clone(),
            crate_types: inv.crate_types.clone(),
            is_executable: inv.is_executable,
            is_proc_macro: inv.is_proc_macro,
            uses_lto: inv.uses_lto,
            invocation: Some(inv.clone()),
            dep_info_path,
            dep_files,
            env_deps,
            outputs,
            uplift: None,
            uplift_stamp: None,
            deps: Vec::new(),
            dependents: Vec::new(),
        });
    }

    // Track unrecorded fresh workspace test binaries or workspace libs for Tier 0 soundness.
    for path in unrecorded_bins
        .into_iter()
        .chain(unrecorded_workspace_rlibs.into_iter())
    {
        let dep_info_path = derive_dep_info_from_filenames(std::slice::from_ref(&path));
        let (dep_files, env_deps) = read_dep_info_stamps(dep_info_path.as_deref(), &root, None);
        let outputs: Vec<FileStamp> = stamp_artifact(&path).into_iter().collect();
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned();
        units.push(PlanUnit {
            unit_key: format!("unrecorded|{}", path.display()),
            crate_name: name,
            crate_types: Vec::new(),
            is_executable: true,
            is_proc_macro: false,
            uses_lto: false,
            invocation: None,
            dep_info_path,
            dep_files,
            env_deps,
            outputs,
            uplift: None,
            uplift_stamp: None,
            deps: Vec::new(),
            dependents: Vec::new(),
        });
    }

    if units.is_empty() {
        return;
    }

    // Wire DAG edges between units.
    let mut output_owner: HashMap<PathBuf, usize> = HashMap::new();
    for (idx, u) in units.iter().enumerate() {
        for o in &u.outputs {
            output_owner.insert(normalize_path(&o.path), idx);
        }
    }
    for idx in 0..units.len() {
        let externs = units[idx]
            .invocation
            .as_ref()
            .map(|i| i.extern_paths.clone())
            .unwrap_or_default();
        let mut upstream = BTreeSet::new();
        for ext in externs {
            if let Some(&owner) = output_owner.get(&ext)
                && owner != idx
            {
                upstream.insert(owner);
            }
        }
        units[idx].deps = upstream.into_iter().collect();
    }
    for idx in 0..units.len() {
        let deps = units[idx].deps.clone();
        for d in deps {
            units[d].dependents.push(idx);
        }
    }

    // Collect manifest, config, toolchain, `ns.toml`, `build.rs`, `src/bin/`, `tests/` triggers.
    let home = cargo_home();
    let mut manifest_files: Vec<FileStamp> = Vec::new();
    let mut absent_probes: Vec<PathBuf> = Vec::new();
    let mut watched_dirs: Vec<DirStamp> = Vec::new();
    let mut cargo_env_triggers: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut has_untracked_build_script = false;
    let mut seen_files: HashSet<PathBuf> = HashSet::new();
    let mut seen_absent: HashSet<PathBuf> = HashSet::new();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();

    let mut track_path = |p: PathBuf| {
        let p = normalize_path(&p);
        if p.is_file() {
            if seen_files.insert(p.clone())
                && let Some(s) = stamp_file(&p)
            {
                manifest_files.push(s);
            }
        } else if p.is_dir() {
            if seen_dirs.insert(p.clone())
                && let Some(d) = stamp_dir(&p)
            {
                watched_dirs.push(d);
            }
        } else if seen_absent.insert(p.clone()) {
            absent_probes.push(p);
        }
    };

    track_path(root.join("Cargo.toml"));
    track_path(root.join("Cargo.lock"));
    track_path(root.join("ns.toml"));
    track_path(root.join("rust-toolchain.toml"));
    track_path(root.join("rust-toolchain"));
    track_path(root.join(".cargo/config.toml"));
    track_path(root.join(".cargo/config"));
    track_path(home.join("config.toml"));
    track_path(home.join("config"));

    for m in &project.graph.members {
        track_path(m.manifest_path.clone());
        track_path(m.dir.join("build.rs"));
        track_path(m.dir.join("src/bin"));
        track_path(m.dir.join("tests"));
        for entry in ["src/main.rs", "src/lib.rs"] {
            let p = m.dir.join(entry);
            if !p.exists() {
                track_path(p);
            }
        }
    }

    for (out_dir, manifest_dir) in &local_out_dirs {
        let stdout_path = crate::target_layout::build_script_stdout(out_dir);
        let Ok(text) = std::fs::read_to_string(&stdout_path) else {
            has_untracked_build_script = true;
            continue;
        };
        let declared = rerun_inputs(&text);
        if declared.is_empty() {
            has_untracked_build_script = true;
            continue;
        }
        for item in declared {
            if let Some(rel) = item.strip_prefix("file:") {
                track_path(manifest_dir.join(rel));
            } else if let Some(var) = item.strip_prefix("env:") {
                cargo_env_triggers.insert(var.to_owned(), std::env::var(var).ok());
            }
        }
    }

    let external_deps: Vec<FileStamp> = external_dep_paths
        .iter()
        .filter_map(|p| stamp_artifact(p))
        .collect();

    let tplan = TestBuildPlan {
        version: PLAN_VERSION,
        build: BuildPlan {
            version: PLAN_VERSION,
            created_unix_secs: now_unix_secs(),
            workspace_root: root,
            target_dir,
            plan_env: capture_plan_env(),
            manifest_files,
            absent_probes,
            watched_dirs,
            cargo_env_triggers,
            has_untracked_build_script,
            external_deps,
            units,
            executables: Vec::new(),
            run_executable: None,
        },
        test_bins,
        test_plan_path: rec.test_plan_dst,
    };

    let seq = UPLIFT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = rec
        .plan_path
        .with_file_name(format!(".tplan-tmp-{}-{seq}", std::process::id()));
    if let Ok(data) = serde_json::to_vec(&tplan)
        && std::fs::write(&tmp, data).is_ok()
    {
        if std::fs::rename(&tmp, &rec.plan_path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Zero-Cargo fast path for `ns test`. Skips `cargo metadata` and `cargo test`
/// when a valid `TestBuildPlan` exists: Tier 0 replays cached passes in ~10 ms;
/// Tier 1 rebuilds only dirty crates/harnesses directly in-process with `.rmeta`
/// pipelining and runs each test binary via `testcache::run_binary_in`.
pub(crate) fn try_test(args: &crate::testcache::TestArgs) -> Result<Option<u8>> {
    if disabled_by_env() || args.summarize {
        return Ok(None);
    }
    if std::env::var_os("RUSTC_WORKSPACE_WRAPPER").is_some_and(|v| !v.is_empty()) {
        return Ok(None);
    }
    let settings = Settings::load();
    if settings.disabled {
        return Ok(None);
    }
    let (cargo_part, binary_part) = split_test_args(&args.cargo_args);
    if !is_supported_test_cargo_args(cargo_part) {
        return Ok(None);
    }
    let Ok(cwd) = std::env::current_dir() else {
        return Ok(None);
    };
    let cwd = normalize_path(&cwd);
    let Some(ws) = discover_workspace(&cwd, cargo_part) else {
        return Ok(None);
    };
    let key = test_shape_key(&ws.root, &cwd, cargo_part);
    let plan_path = ws
        .target_dir
        .join(".naspeed-plan")
        .join(format!("test-{key}.json"));

    let Ok(text) = std::fs::read_to_string(&plan_path) else {
        return Ok(None);
    };
    let Ok(mut tplan) = serde_json::from_str::<TestBuildPlan>(&text) else {
        return Ok(None);
    };
    if tplan.version != PLAN_VERSION || !tplan.test_plan_path.is_file() {
        return Ok(None);
    }
    if !check_cargo_triggers(&tplan.build) {
        return Ok(None);
    }

    match classify_units(&tplan.build) {
        UnitCheck::AllClean => {
            info!("direct_build(test): tier0 hit (0 cargo, 0 rustc)");
        }
        UnitCheck::DirectDirty(dirty_indices) => {
            if !can_direct_rebuild(&tplan.build, &dirty_indices) {
                return Ok(None);
            }
            info!(
                dirty = dirty_indices.len(),
                "direct_build(test): tier1 direct DAG rebuild (0 cargo)"
            );
            match execute_direct_dag(&mut tplan.build, &dirty_indices, &settings, None) {
                Ok(0) => {
                    tplan.build.created_unix_secs = now_unix_secs();
                    let seq = UPLIFT_SEQ.fetch_add(1, Ordering::Relaxed);
                    let tmp = plan_path
                        .with_file_name(format!(".tplan-tmp-{}-{seq}", std::process::id()));
                    if let Ok(data) = serde_json::to_vec(&tplan)
                        && std::fs::write(&tmp, data).is_ok()
                    {
                        let _ = std::fs::rename(&tmp, &plan_path);
                    }
                }
                Ok(code) => return Ok(Some(code.clamp(0, 255) as u8)),
                Err(e) => {
                    warn!("direct_build(test): tier1 error, falling back to cargo: {e:#}");
                    return Ok(None);
                }
            }
        }
        UnitCheck::NeedsCargo(_) => return Ok(None),
    }

    if cargo_part.iter().any(|a| a == "--no-run") {
        return Ok(Some(0));
    }

    let Ok(test_plan) = crate::testcache::test_plan::TestPlan::read(&tplan.test_plan_path) else {
        return Ok(None);
    };
    let ambient_env = current_env();
    let mut first_fail: Option<i32> = None;

    for tb in &tplan.test_bins {
        if !tb.binary.is_file() {
            return Ok(None);
        }
        let mut run_args: Vec<OsString> = tb.base_args.iter().map(OsString::from).collect();
        run_args.extend(binary_part.iter().cloned());

        let mut merged_env = ambient_env.clone();
        for (k, v) in &tb.cargo_env {
            merged_env.insert(k.clone(), v.clone());
        }

        let code = if args.no_cache {
            crate::wrapper::run_permitted_in(
                &tb.binary,
                &run_args,
                &tb.cwd,
                &merged_env,
                None,
                crate::wrapper::StderrMode::Raw,
                None,
            )
        } else {
            crate::testcache::run_binary_in(
                &tb.binary,
                &run_args,
                &test_plan,
                &tb.cwd,
                &merged_env,
                args.explain,
                None,
            )
        };
        if code != 0 {
            first_fail = first_fail.or(Some(code));
            if args.fail_fast {
                break;
            }
        }
    }

    Ok(Some(first_fail.unwrap_or(0).clamp(0, 255) as u8))
}

//! Cache the *run* of registry/git crates' build scripts (`OUT_DIR` plus
//! the `cargo:` directives they print). Scripts such as jemalloc-sys or
//! aws-lc-sys spend 30+ s compiling C in every fresh target dir.
//!
//! Cargo runs build scripts itself, not through `RUSTC_WRAPPER`. naspeed
//! therefore swaps the build-script binary it just compiled (or restored)
//! for a tiny shell launcher; the real binary sits next to it as
//! `<name>.naspeed-real`. Cargo uplifts and runs the launcher, which calls
//! `naspeed __build-script <real> <binary-hash> …`.
//!
//! The key follows cargo's own freshness model and is deliberately wide:
//! - tier 1: the script binary, the package sources, the toolchain, the
//!   host C toolchain (`cc --version`, tools on PATH), cargo's build-script
//!   env (`TARGET`, `PROFILE`, features, `CARGO_CFG_*`, `DEP_*`), C/C++
//!   and `*_SYS_*`-style configuration variables, and the content of every
//!   `DEP_*` directory inside this profile dir;
//! - tier 2: the current values of every `rerun-if-env-changed` variable
//!   and the content of every `rerun-if-changed` path the script declared
//!   the first time it ran.
//!
//! A hit empties `OUT_DIR`, restores the stored tree (clones; text files
//! that name the target dir are rewritten) and replays the output. A miss
//! also starts from an empty `OUT_DIR`, exactly like a fresh target dir.
//! `OUT_DIR` mutation runs under `.naspeed-out.lock` in the unit dir: an
//! orphaned launcher can otherwise empty the dir between a script's run
//! and its snapshot, caching an empty tree whose output still advertises
//! generated files. Entries that would serve such output are dropped.

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use super::cache_key::{Contents, FsContents, TracedHasher};
use super::cacheability::{SourceKind, source_root};
use super::execute::run_teed;
use super::key_inputs::{self, KeyField, KeyRecord};
use super::{Env, current_env, exit_code, extern_identity, toolchain_fingerprint};
use crate::config::{Settings, cargo_home};
use crate::setup::installed_binary;
use crate::store::content_hash::{TEXT_LIMIT, hash_dir, hash_file};
use crate::store::path_placeholders::{PROFILE_TOKEN, Placeholders};
use crate::store::usage_log::Record;
use crate::store::{
    DepInfoFile, ENTRY_VERSION, Entry, Manifest, OutputFile, Store, cow_copy, key_lock, now_secs,
    volume_root,
};

pub const KEY_VERSION: &str = "naspeed-build-script-v2";
pub const REAL_SUFFIX: &str = ".naspeed-real";
const LAUNCHER_MARKER: &str = "# naspeed build-script launcher";
/// Ends the trailer of a Windows launcher (`launcher/build_script_launcher.rs`).
const LAUNCHER_MAGIC: &[u8; 16] = b"NASPEED-LAUNCH01";
/// Workspace scripts often generate large code naming the package
/// (Slint, bindgen): text files up to this size get the package path
/// replaced, so another checkout can share the run.
const LOCAL_TEXT_LIMIT: u64 = 64 * 1024 * 1024;
/// Manifest input that keys a workspace run by the raw package dir: some
/// output stored as raw bytes names it, so only this checkout may restore it.
const CHECKOUT_INPUT: &str = "checkout";

/// Host tools whose identity changes what C-building scripts produce.
const HOST_TOOLS: &[&str] = &[
    "cc",
    "c++",
    "clang",
    "gcc",
    "ar",
    "ranlib",
    "cmake",
    "make",
    "ninja",
    "nasm",
    "perl",
    "pkg-config",
    "autoconf",
    "go",
];

const DROPPED_ENV: &[&str] = &[
    "CARGO_MAKEFLAGS",
    "MAKEFLAGS",
    "MFLAGS",
    "NUM_JOBS",
    "CARGO_BUILD_JOBS",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_HOME",
    "CARGO_INCREMENTAL",
    "CARGO_BUILD_INCREMENTAL",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTC",
    "RUSTDOC",
    "OUT_DIR",
];
const DROPPED_ENV_PREFIXES: &[&str] = &[
    "CARGO_TERM_",
    "CARGO_HTTP_",
    "CARGO_NET_",
    "CARGO_REGISTRIES_",
    "CARGO_REGISTRY_",
];
const KEPT_ENV: &[&str] = &[
    "TARGET",
    "HOST",
    "PROFILE",
    "OPT_LEVEL",
    "DEBUG",
    "RUSTC_LINKER",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "SDKROOT",
    "DEVELOPER_DIR",
    "CROSS_COMPILE",
    "LIBCLANG_PATH",
    "CLANG_PATH",
];
const KEPT_ENV_PREFIXES: &[&str] = &[
    "CARGO_",
    "DEP_",
    "CC",
    "CXX",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "AR",
    "RANLIB",
    "LD_",
    "PKG_CONFIG",
    "CMAKE",
    "BINDGEN_",
];
/// Other variables a script reads (`OPENSSL_DIR`, `ZSTD_SYS_USE_PKG_CONFIG`,
/// …) are covered by tier 2 through the script's `rerun-if-env-changed`
/// declarations, which is also all cargo itself tracks.
fn keep_env(name: &str) -> bool {
    if DROPPED_ENV.contains(&name) || DROPPED_ENV_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    KEPT_ENV.contains(&name) || KEPT_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
}

#[cfg(not(windows))]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Where the real build-script binary moves: `<binary>.naspeed-real`, or
/// `<stem>.naspeed-real.exe` on Windows, which runs `.exe` files only.
pub fn real_path(binary: &Path) -> PathBuf {
    if cfg!(windows) {
        let mut name = binary.file_stem().unwrap_or_default().to_os_string();
        name.push(REAL_SUFFIX);
        name.push(".exe");
        return binary.with_file_name(name);
    }
    let mut name = binary.file_name().unwrap_or_default().to_os_string();
    name.push(REAL_SUFFIX);
    binary.with_file_name(name)
}

/// The wrapper cargo is using right now (normally `~/.cargo/bin/naspeed`),
/// so the launcher and the compile always agree on the store and format.
fn naspeed_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| installed_binary())
}

/// Move the real build-script binary aside and put the launcher in place.
#[cfg(not(windows))]
pub fn install_launcher(binary: &Path, binary_hash: &str) -> Result<()> {
    let real = real_path(binary);
    std::fs::rename(binary, &real).with_context(|| format!("rename {}", binary.display()))?;
    let naspeed = naspeed_exe();
    let script = format!(
        "#!/bin/sh\n{LAUNCHER_MARKER}\nn={n}\nif [ -x \"$n\" ]; then exec \"$n\" __build-script {r} {h} \"$@\"; fi\nexec {r} \"$@\"\n",
        n = shell_quote(&naspeed.to_string_lossy()),
        r = shell_quote(&real.to_string_lossy()),
        h = shell_quote(binary_hash),
    );
    std::fs::write(binary, script)?;
    crate::platform::set_mode(binary, 0o755)?;
    let _ = extern_identity::mark_placed(binary);
    Ok(())
}

/// Move the real build-script binary aside and put the launcher in place:
/// the embedded launcher executable plus a trailer naming naspeed, the real
/// binary and its hash (format in `launcher/build_script_launcher.rs`).
#[cfg(windows)]
pub fn install_launcher(binary: &Path, binary_hash: &str) -> Result<()> {
    static LAUNCHER: &[u8] = include_bytes!(env!("NASPEED_BUILD_SCRIPT_LAUNCHER"));
    if LAUNCHER.is_empty() {
        bail!("naspeed was built without the build-script launcher");
    }
    let real = real_path(binary);
    let naspeed = naspeed_exe();
    let (Some(n), Some(r)) = (naspeed.to_str(), real.to_str()) else {
        bail!("non-UTF-8 path");
    };
    let payload = format!("{n}\n{r}\n{binary_hash}");
    let mut bytes = Vec::with_capacity(LAUNCHER.len() + payload.len() + 24);
    bytes.extend_from_slice(LAUNCHER);
    bytes.extend_from_slice(payload.as_bytes());
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(LAUNCHER_MAGIC);
    std::fs::rename(binary, &real).with_context(|| format!("rename {}", binary.display()))?;
    std::fs::write(binary, bytes)?;
    let _ = extern_identity::mark_placed(binary);
    Ok(())
}

pub fn is_launcher(path: &Path) -> bool {
    std::fs::read(path)
        .map(|b| {
            b.ends_with(LAUNCHER_MAGIC)
                || (b.len() < 4096 && String::from_utf8_lossy(&b).contains(LAUNCHER_MARKER))
        })
        .unwrap_or(false)
}

fn exec_real(real: &Path, args: &[OsString]) -> i32 {
    match Command::new(real).args(args).status() {
        Ok(status) => exit_code(status),
        Err(e) => {
            eprintln!(
                "naspeed: failed to run build script {}: {e}",
                real.display()
            );
            1
        }
    }
}

/// `naspeed __build-script <real> <binary-hash> args…`
pub fn run(real: &Path, binary_hash: &str, args: &[OsString]) -> i32 {
    let settings = Settings::load();
    if settings.disabled || !settings.build_script_cache {
        return exec_real(real, args);
    }
    match Run::prepare(&settings, real, binary_hash) {
        Some(run) => run.execute(args),
        None => exec_real(real, args),
    }
}

struct Run<'a> {
    real: &'a Path,
    env: Env,
    manifest_dir: PathBuf,
    source_root: PathBuf,
    /// A workspace package: its sources are not hashed in tier 1, so every
    /// declared file counts in tier 2, and only runs that declared some are
    /// stored.
    local: bool,
    profile_dir: PathBuf,
    out_dir: PathBuf,
    store: Store,
    placeholders: Placeholders,
    tier1: String,
    /// The fields `tier1` hashed, as `naspeed explain` shows them.
    tier1_fields: Vec<KeyField>,
    /// `key_inputs::unit_id` of this `OUT_DIR`, checkout-independent.
    unit: String,
    cow_mode: crate::config::CowMode,
    min_free_disk_pct: f64,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct HostToolsMemo {
    created: u64,
    xcode_link_mtime: u128,
    cc_version: String,
    tools: Vec<(String, String)>,
}

const HOST_TOOLS_MEMO_SECS: u64 = 3600;

fn xcode_select_mtime() -> u128 {
    #[cfg(target_os = "macos")]
    {
        std::fs::symlink_metadata("/var/db/xcode_select_link")
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos())
    }
    #[cfg(not(target_os = "macos"))]
    {
        0
    }
}

fn host_tools_memoised(env: &Env, memo_dir: &Path) -> (String, Vec<(String, String)>) {
    let mut key_h = blake3::Hasher::new();
    key_h.update(b"host-tools-v2\0");
    for var in ["CC", "PATH", "DEVELOPER_DIR", "SDKROOT"]
        .iter()
        .chain(MSVC_ENV)
    {
        key_h.update(var.as_bytes());
        key_h.update(b"=");
        if let Some(v) = env.get(*var) {
            key_h.update(v.as_bytes());
        }
        key_h.update(b"\0");
    }
    let memo_path = memo_dir
        .join("host-tools")
        .join(format!("{}.json", key_h.finalize().to_hex()));
    let now = now_secs();
    let xcode_mtime = xcode_select_mtime();
    if let Ok(bytes) = std::fs::read(&memo_path)
        && let Ok(m) = serde_json::from_slice::<HostToolsMemo>(&bytes)
        && now.saturating_sub(m.created) < HOST_TOOLS_MEMO_SECS
        && m.xcode_link_mtime == xcode_mtime
    {
        return (m.cc_version, m.tools);
    }
    let cc = cc_version(env);
    let tools: Vec<(String, String)> = HOST_TOOLS
        .iter()
        .map(|t| ((*t).to_owned(), tool_identity(t, env)))
        .collect();
    if let Some(parent) = memo_path.parent() {
        let _ = std::fs::create_dir_all(parent);
        let tmp = parent.join(format!(".tmp.{}", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec(&HostToolsMemo {
            created: now,
            xcode_link_mtime: xcode_mtime,
            cc_version: cc.clone(),
            tools: tools.clone(),
        }) && std::fs::write(&tmp, bytes).is_ok()
        {
            if std::fs::rename(&tmp, &memo_path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    (cc, tools)
}

fn tool_identity(name: &str, env: &Env) -> String {
    let names = [name.to_owned(), crate::platform::exe_name(name)];
    let Some(path) = env.get("PATH").and_then(|p| {
        std::env::split_paths(p)
            .flat_map(|d| names.iter().map(move |n| d.join(n)))
            .find(|c| c.is_file())
    }) else {
        return "-".into();
    };
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    let meta = std::fs::metadata(&canonical).ok();
    format!(
        "{}:{}:{:?}",
        canonical.display(),
        meta.as_ref().map(|m| m.len()).unwrap_or(0),
        meta.and_then(|m| m.modified().ok())
    )
}

fn cc_version(env: &Env) -> String {
    let cc = env.get("CC").cloned().unwrap_or_else(|| "cc".into());
    let version = Command::new(cc)
        .arg("--version")
        .env_clear()
        .envs(env)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if cfg!(windows) {
        format!("{version}\n{}", msvc_identity(env))
    } else {
        version
    }
}

/// Variables a Developer Command Prompt sets; the `cc` crate prefers them
/// over its own Visual Studio lookup. Keys are upper case on Windows.
const MSVC_ENV: &[&str] = &[
    "INCLUDE",
    "LIB",
    "LIBPATH",
    "VCINSTALLDIR",
    "VCTOOLSINSTALLDIR",
    "VCTOOLSVERSION",
    "WINDOWSSDKDIR",
    "WINDOWSSDKVERSION",
    "VSCMD_ARG_TGT_ARCH",
];

/// The C toolchain the `cc` crate finds on Windows without `CC`: `cl.exe`
/// from a Visual Studio install, not from `PATH`. Covers each install
/// `vswhere` reports with its default MSVC toolset version, the installed
/// Windows SDK versions and the developer-prompt variables.
fn msvc_identity(env: &Env) -> String {
    let mut parts: Vec<String> = MSVC_ENV
        .iter()
        .map(|v| format!("{v}={}", env.get(*v).map_or("", String::as_str)))
        .collect();
    let Some(program_files) = env.get("PROGRAMFILES(X86)").map(PathBuf::from) else {
        return parts.join("\n");
    };
    let vswhere = program_files.join(r"Microsoft Visual Studio\Installer\vswhere.exe");
    let installs = Command::new(&vswhere)
        .args([
            "-all",
            "-products",
            "*",
            "-format",
            "value",
            "-property",
            "installationPath",
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut installs: Vec<&str> = installs
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    installs.sort();
    for install in installs {
        let toolset = std::fs::read_to_string(
            Path::new(install).join(r"VC\Auxiliary\Build\Microsoft.VCToolsVersion.default.txt"),
        )
        .unwrap_or_default();
        parts.push(format!("vs={install} toolset={}", toolset.trim()));
    }
    let mut sdks: Vec<String> = std::fs::read_dir(program_files.join(r"Windows Kits\10\Lib"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    sdks.sort();
    parts.push(format!("sdks={}", sdks.join(",")));
    parts.join("\n")
}

/// `rerun-if-env-changed` names and `rerun-if-changed` paths from the
/// script's stdout, stored in the manifest as `env:NAME` / `file:PATH`.
pub fn rerun_inputs(stdout: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let rest = line
            .strip_prefix("cargo::")
            .or_else(|| line.strip_prefix("cargo:"));
        let Some(rest) = rest else { continue };
        if let Some(v) = rest.strip_prefix("rerun-if-env-changed=") {
            out.push(format!("env:{}", v.trim()));
        } else if let Some(v) = rest.strip_prefix("rerun-if-changed=") {
            out.push(format!("file:{}", v.trim()));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// An absolute path under some base that a `cargo:` directive mentions.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdvertisedPath {
    path: PathBuf,
    /// From `rustc-link-search`: a search dir, which rustc and the linker
    /// skip when it does not exist, rather than a file someone reads.
    link_search: bool,
}

/// Every absolute path under `base` a `cargo:` directive mentions, so a
/// hit can check that what it is about to advertise actually came back.
/// Tokens end at whitespace and quotes: build-script env paths are plain,
/// and a path glued to flag syntax (e.g. `rustc-link-arg=-L<dir>`) simply
/// fails to parse here, which only ever means a refused cache, not a bad
/// hit.
fn advertised_paths(stdout: &str, base: &Path) -> Vec<AdvertisedPath> {
    let base = base.to_string_lossy().into_owned();
    let mut out: Vec<AdvertisedPath> = Vec::new();
    for line in stdout.lines() {
        let Some(rest) = line
            .strip_prefix("cargo::")
            .or_else(|| line.strip_prefix("cargo:"))
        else {
            continue;
        };
        // Warnings are free text; every other directive's value is consumed
        // by cargo or a later rustc.
        if rest.starts_with("warning") {
            continue;
        }
        let link_search = rest.starts_with("rustc-link-search=");
        for (i, _) in rest.match_indices(&base) {
            let after_base = i + base.len();
            let end = rest[after_base..]
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'') || (!cfg!(windows) && c == '\\')
                })
                .map(|j| after_base + j)
                .unwrap_or(rest.len());
            let path = PathBuf::from(&rest[i..end]);
            if !path.starts_with(&base) {
                continue;
            }
            match out.iter_mut().find(|a| a.path == path) {
                // Also read by something else: it has to exist.
                Some(seen) => seen.link_search &= link_search,
                None => out.push(AdvertisedPath { path, link_search }),
            }
        }
    }
    out
}

/// `rel` comes back when the entry captured it or captured something
/// below it, which makes the restore create `rel` as a directory.
fn path_covered(entry: &Entry, rel: &Path) -> bool {
    let captured = |name: &String| Path::new(name) == rel;
    entry
        .dirs
        .iter()
        .any(|d| captured(d) || Path::new(d).starts_with(rel))
        || entry.outputs.iter().any(|o| captured(&o.name))
        || entry.texts.iter().any(|t| captured(&t.name))
        || entry.symlinks.iter().any(|(n, _)| captured(n))
}

fn entry_is_empty(entry: &Entry) -> bool {
    entry.dirs.is_empty()
        && entry.outputs.is_empty()
        && entry.texts.is_empty()
        && entry.symlinks.is_empty()
}

/// `OUT_DIR` paths `stdout`'s `cargo:` lines advertise that `entry` does
/// not capture. Replayed as-is, a hit would hand cargo paths to files
/// that are not there, so such entries are never served.
///
/// One exception: a `rustc-link-search` dir the script never created
/// (boring-sys advertises `out/build/crypto/` while CMake puts
/// `libcrypto.a` in `out/build/`). rustc and the linker skip a missing
/// search dir, so restoring the entry without it reproduces the run
/// exactly. The exception needs a non-empty capture: an emptied `OUT_DIR`
/// (the failure this check exists for) loses every advertised path, and a
/// capture of nothing at all is never trusted.
fn uncovered_refs(entry: &Entry, stdout: &str, out_dir: &Path) -> Vec<PathBuf> {
    let empty = entry_is_empty(entry);
    advertised_paths(stdout, out_dir)
        .into_iter()
        .filter(|a| {
            a.path.strip_prefix(out_dir).is_ok_and(|rel| {
                !rel.as_os_str().is_empty()
                    && !path_covered(entry, rel)
                    && (empty || !a.link_search)
            })
        })
        .map(|a| a.path)
        .collect()
}

/// Paths a restored entry advertises that should exist now but do not.
/// Search dirs under `OUT_DIR` the entry never captured were absent when
/// the script ran as well (`uncovered_refs` allowed them), so they are not
/// expected back.
fn missing_after_restore(entry: &Entry, stdout: &str, out_dir: &Path, base: &Path) -> Vec<PathBuf> {
    advertised_paths(stdout, base)
        .into_iter()
        .filter(|a| {
            let absent_at_store = a.link_search
                && a.path
                    .strip_prefix(out_dir)
                    .is_ok_and(|rel| !rel.as_os_str().is_empty() && !path_covered(entry, rel));
            !absent_at_store && std::fs::symlink_metadata(&a.path).is_err()
        })
        .map(|a| a.path)
        .collect()
}

impl<'a> Run<'a> {
    fn prepare(settings: &Settings, real: &'a Path, binary_hash: &str) -> Option<Run<'a>> {
        let env = current_env();
        let cwd = std::env::current_dir().ok()?;
        let out_dir = PathBuf::from(env.get("OUT_DIR")?);
        let manifest_dir = PathBuf::from(env.get("CARGO_MANIFEST_DIR")?);
        let cargo_home = env
            .get("CARGO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(cargo_home);
        // A workspace package (no registry/git checkout) is mutable: its run
        // is keyed by what the script declared (see `store_run`), with the
        // package dir as the workspace placeholder so other checkouts share.
        let (source_kind, source_root) = source_root(&manifest_dir.join("Cargo.toml"), &cargo_home)
            .unwrap_or((SourceKind::Local, manifest_dir.clone()));
        let local = source_kind == SourceKind::Local;
        if local && !settings.workspace_cache {
            return None;
        }
        let profile_dir = crate::target_layout::build_script_run_profile(&out_dir)?.to_path_buf();
        let store_root = volume_root::store_for(&out_dir, &settings.stores)?;
        let store = Store::open(&store_root, settings.cow_mode).ok()?;
        let toolchain = toolchain_fingerprint::resolve(
            Path::new(env.get("RUSTC")?),
            &cwd,
            &env,
            &store.memo_dir(),
        )
        .inspect_err(|e| warn!("build script toolchain: {e:#}"))
        .ok()?;
        let mut placeholders = Placeholders::new(&profile_dir, &cargo_home);
        if local {
            placeholders = placeholders.with_workspace(&manifest_dir);
        }
        let memo = store.memo_dir();
        let contents = FsContents {
            memo_dir: Some(&memo),
            placeholders: Some(&placeholders),
        };

        let mut h = TracedHasher::default();
        h.field("version", KEY_VERSION);
        h.field("binary", binary_hash);
        h.field("rustc", &toolchain.version_verbose);
        h.field("driver", &toolchain.driver_hash);
        if local {
            h.field("source", "local");
        } else {
            h.field(
                "source",
                &contents.source_tree(&source_root, &source_kind).ok()?,
            );
        }
        let (cc, tools) = host_tools_memoised(&env, &memo);
        h.field("cc", &cc);
        for (tool, id) in &tools {
            h.field(&format!("tool:{tool}"), id);
        }
        let mut dep_dirs = Vec::new();
        let mut dep_files = Vec::new();
        for (name, value) in &env {
            if !keep_env(name) {
                continue;
            }
            let encoded = placeholders.encode(value);
            h.field(&format!("env:{name}"), &encoded);
            // Headers and libs a dependency's build script left in its
            // OUT_DIR (DEP_Z_INCLUDE, DEP_OPENSSL_ROOT, …).
            if name.starts_with("DEP_") && encoded.starts_with(PROFILE_TOKEN) {
                let p = PathBuf::from(value);
                if p.is_dir() && !dep_dirs.contains(&p) {
                    dep_dirs.push(p);
                } else if p.is_file() && !dep_files.contains(&p) {
                    dep_files.push(p);
                }
            }
        }
        dep_dirs.sort();
        for dir in &dep_dirs {
            h.field(
                &format!("dep-dir:{}", placeholders.encode(&dir.to_string_lossy())),
                &contents.dir(dir).ok()?,
            );
        }
        dep_files.sort();
        for file in &dep_files {
            h.field(
                &format!("dep-file:{}", placeholders.encode(&file.to_string_lossy())),
                &contents.file(file).ok()?,
            );
        }
        let (tier1, tier1_fields) = h.finish();
        let unit = key_inputs::unit_id(&[
            "build-script-run",
            &placeholders.encode(&out_dir.to_string_lossy()),
        ]);
        Some(Run {
            real,
            env,
            manifest_dir,
            source_root,
            local,
            profile_dir,
            out_dir,
            store,
            placeholders,
            tier1,
            tier1_fields,
            unit,
            cow_mode: settings.cow_mode,
            min_free_disk_pct: settings.min_free_disk_pct,
        })
    }

    fn tier2(&self, inputs: &[String]) -> String {
        self.tier2_inner(inputs, false).0
    }

    /// `tier2` plus its recorded fields (without the tier-1 key itself).
    fn tier2_traced(&self, inputs: &[String]) -> (String, Vec<KeyField>) {
        self.tier2_inner(inputs, true)
    }

    fn tier2_inner(&self, inputs: &[String], trace: bool) -> (String, Vec<KeyField>) {
        let mut h = if trace {
            TracedHasher::default()
        } else {
            TracedHasher::untraced()
        };
        h.hash_only("version", KEY_VERSION);
        h.hash_only("tier1", &self.tier1);
        for input in inputs {
            if let Some(name) = input.strip_prefix("env:") {
                let value = self.env.get(name).map(|v| self.placeholders.encode(v));
                h.field(input, value.as_deref().unwrap_or("\0unset"));
            } else if input == CHECKOUT_INPUT {
                h.field(input, &self.manifest_dir.to_string_lossy());
            } else if let Some(path) = input.strip_prefix("file:") {
                // Skip paths inside `OUT_DIR` / profile dir (generated by the
                // script itself; absent before restore) and paths inside an
                // immutable registry/git `source_root` (already hashed in tier1).
                if path.starts_with(PROFILE_TOKEN) {
                    continue;
                }
                let decoded = self.placeholders.decode(path);
                let full = self.manifest_dir.join(&decoded);
                if full.starts_with(&self.profile_dir)
                    || (!self.local && full.starts_with(&self.source_root))
                {
                    continue;
                }
                let content = if full.is_dir() {
                    hash_dir(&full, &[]).map(|x| x.to_hex().to_string())
                } else {
                    hash_file(&full).map(|x| x.to_hex().to_string())
                };
                h.field(input, content.as_deref().unwrap_or("\0missing"));
            }
        }
        h.finish()
    }

    fn execute(self, args: &[OsString]) -> i32 {
        let Ok(_shared) = self.store.shared_lock() else {
            return exec_real(self.real, args);
        };
        self.store.append_usage(&Record::Target {
            profile_dir: self.profile_dir.clone(),
        });
        // Only cargo knows whether two build-script runs share an OUT_DIR;
        // they usually cannot run concurrently. A launcher orphaned by a
        // killed cargo can outlive that guarantee, though, and its
        // empty-dir/restore/snapshot mutates the dir lock-free (the tier-1
        // key lock is per cache key, not per OUT_DIR). Serialized here so a
        // second launcher's empty_dir cannot land between our script and
        // our snapshot — the race that cached an empty tree whose replayed
        // stdout still advertised generated files (also refused below).
        let Ok(_out_lock) = self.out_lock() else {
            return exec_real(self.real, args);
        };
        if let Some(code) = self.try_hit() {
            return code;
        }
        let (_key_lock, waited_on_lock) = match self.store.try_key_lock(&self.tier1) {
            Ok(Some(lock)) => (lock, false),
            Ok(None) => match self.store.key_lock(&self.tier1) {
                Ok(lock) => (lock, true),
                Err(_) => return exec_real(self.real, args),
            },
            Err(_) => return exec_real(self.real, args),
        };
        if waited_on_lock && let Some(code) = self.try_hit() {
            return code;
        }
        if let Some(code) = self.try_peer() {
            return code;
        }
        key_inputs::log_miss(
            &self.store,
            &self.unit,
            self.env.get("CARGO_PKG_NAME").map_or("", String::as_str),
            &self.tier1,
            &self.tier1_fields,
            || {
                let inputs = self
                    .store
                    .read_manifest(&self.tier1)
                    .map(|m| m.env_deps)
                    .unwrap_or_default();
                self.tier2_traced(&inputs).1
            },
        );
        self.run_and_store(args)
    }

    /// Exclusive lock covering every mutation of `OUT_DIR`. The file lives
    /// in the unit dir (not inside `out/`, which gets emptied).
    fn out_lock(&self) -> std::io::Result<key_lock::FileLock> {
        if let Some(unit) = self.out_dir.parent() {
            std::fs::create_dir_all(unit)?;
        }
        key_lock::lock(
            &self.out_dir.with_file_name(".naspeed-out.lock"),
            key_lock::Mode::Exclusive,
        )
    }

    fn try_peer(&self) -> Option<i32> {
        let settings = Settings::load();
        let client = crate::remote::peer_client::PeerClient::new(&self.store, &settings)?;
        match client.fetch(&self.tier1, &|manifest| self.tier2(&manifest.env_deps)) {
            Ok(key) => key.and_then(|_| self.try_hit()),
            Err(e) => Some(crate::remote::peer_client::fail_required(&e)),
        }
    }

    fn try_hit(&self) -> Option<i32> {
        let manifest = self.store.read_manifest(&self.tier1)?;
        let key = self.tier2(&manifest.env_deps);
        let entry = self.store.read_entry(&key)?;
        let stdout = self.placeholders.decode(&entry.stdout);
        let uncovered = uncovered_refs(&entry, &stdout, &self.out_dir);
        if !uncovered.is_empty() {
            // The entry replays paths it never restores: stored from a run
            // whose OUT_DIR was emptied before the snapshot. Replaying it
            // breaks the dependent compile, so drop it and run the script.
            warn!(
                ?uncovered,
                "build script entry cannot restore its advertised paths"
            );
            self.store.remove_entry(&key);
            return None;
        }
        let restore_started = std::time::Instant::now();
        if let Err(e) = self.restore(&entry) {
            warn!(out_dir = %self.out_dir.display(), "build script restore failed, running it: {e:#}");
            return None;
        }
        let missing = missing_after_restore(
            &entry,
            &stdout,
            &self.out_dir,
            &self.placeholders.profile_dir(),
        );
        if !missing.is_empty() {
            warn!(
                ?missing,
                "build script replay advertises paths that are not there, running it"
            );
            return None;
        }
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(stdout.as_bytes());
        let _ = out.flush();
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(self.placeholders.decode(&entry.stderr).as_bytes());
        let restore_ms = restore_started.elapsed().as_millis() as u64;
        self.store.append_usage(&Record::Hit {
            key,
            saved_ms: entry.compile_ms.saturating_sub(restore_ms),
        });
        info!(crate_name = %entry.crate_name, "build script hit");
        Some(0)
    }

    fn restore(&self, entry: &Entry) -> Result<()> {
        for o in &entry.outputs {
            let ok = std::fs::metadata(self.store.object_path(&o.object))
                .is_ok_and(|m| m.len() == o.size);
            if !ok {
                bail!("object {} missing", o.object);
            }
        }
        empty_dir(&self.out_dir)?;
        for dir in &entry.dirs {
            std::fs::create_dir_all(self.out_dir.join(dir))?;
        }
        for o in &entry.outputs {
            let dst = self.out_dir.join(&o.name);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            cow_copy::clone_or_copy(&self.store.object_path(&o.object), &dst, self.cow_mode)?;
            if self.cow_mode != crate::config::CowMode::Hardlink {
                crate::platform::set_mode(&dst, o.mode | 0o200)?;
                filetime::set_file_mtime(&dst, filetime::FileTime::now())?;
            }
        }
        for t in &entry.texts {
            let dst = self.out_dir.join(&t.name);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&dst, self.placeholders.decode(&t.text))?;
        }
        for (name, target) in &entry.symlinks {
            let dst = self.out_dir.join(name);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            crate::platform::symlink(self.placeholders.decode(target), &dst)?;
        }
        Ok(())
    }

    fn run_and_store(&self, args: &[OsString]) -> i32 {
        // Same starting point as a fresh target dir: no leftovers (possibly
        // restored from another target dir) for the script to build on.
        let _ = empty_dir(&self.out_dir);
        let started = std::time::Instant::now();
        let output = match run_teed(self.real, args) {
            Ok(o) => o,
            Err(e) => {
                eprintln!(
                    "naspeed: failed to run build script {}: {e:#}",
                    self.real.display()
                );
                return 1;
            }
        };
        let code = exit_code(output.status);
        if code != 0 {
            return code;
        }
        let (Some(stdout), Some(stderr)) = (&output.stdout, &output.stderr) else {
            return code;
        };
        let run_ms = started.elapsed().as_millis() as u64;
        match self.store_run(stdout, stderr, run_ms) {
            Ok(key) => {
                info!(%key, out_dir = %self.out_dir.display(), "build script stored");
            }
            Err(e) => warn!(out_dir = %self.out_dir.display(), "build script not stored: {e:#}"),
        }
        crate::gc::auto::maybe_spawn(&self.store.root, self.min_free_disk_pct);
        code
    }

    fn store_run(&self, stdout: &str, stderr: &str, run_ms: u64) -> Result<String> {
        let mut inputs = rerun_inputs(stdout)
            .into_iter()
            .map(|i| match i.strip_prefix("file:") {
                Some(p) => format!("file:{}", self.placeholders.encode(p)),
                None => i,
            })
            .collect::<Vec<_>>();
        if self.local && !inputs.iter().any(|i| i.starts_with("file:")) {
            // Without `rerun-if-changed`, cargo reruns the script when any
            // file of the package changes; nothing short of the whole
            // package would key the run.
            bail!("workspace build script declared no rerun-if-changed");
        }
        let mut entry = Entry {
            version: ENTRY_VERSION,
            key: String::new(),
            tier1: self.tier1.clone(),
            crate_name: self
                .env
                .get("CARGO_PKG_NAME")
                .map(|n| format!("{n} (build script run)"))
                .unwrap_or_default(),
            outputs: Vec::new(),
            dep_info: None,
            stdout: self.placeholders.encode(stdout),
            stderr: self.placeholders.encode(stderr),
            created: now_secs(),
            texts: Vec::new(),
            symlinks: Vec::new(),
            dirs: Vec::new(),
            compile_ms: run_ms,
        };
        self.store.ensure_room(self.min_free_disk_pct)?;
        self.snapshot(&self.out_dir, &mut entry)?;
        if self.local && self.raw_output_names_package(&entry)? {
            inputs.push(CHECKOUT_INPUT.to_owned());
        }
        let uncovered = uncovered_refs(&entry, stdout, &self.out_dir);
        if !uncovered.is_empty() {
            // The script advertised files that are not in the tree we just
            // captured: something emptied OUT_DIR between the run and the
            // snapshot (or the script never wrote them). Storing the entry
            // would replay those paths to a dir that lacks them.
            bail!("OUT_DIR misses advertised paths {uncovered:?}");
        }
        let (key, tier2_fields) = self.tier2_traced(&inputs);
        entry.key = key.clone();
        self.store.write_entry(&entry)?;
        self.store
            .write_manifest(&self.tier1, &Manifest::new(inputs))?;
        key_inputs::write(
            &self.store,
            &KeyRecord {
                version: key_inputs::RECORD_VERSION,
                key: key.clone(),
                tier1: self.tier1.clone(),
                crate_name: entry.crate_name.clone(),
                unit: self.unit.clone(),
                created: entry.created,
                tier1_fields: self.tier1_fields.clone(),
                tier2_fields,
            },
        );
        self.store.append_usage(&Record::Miss {
            key: key.clone(),
            crate_name: entry.crate_name.clone(),
            size: entry.size(),
            compile_ms: run_ms,
        });
        Ok(key)
    }

    /// Whether an output stored as raw bytes (not rewritten text) names the
    /// package dir, as given, canonical, or escaped (`\\` per backslash).
    fn raw_output_names_package(&self, entry: &Entry) -> Result<bool> {
        let mut needles: Vec<String> = Vec::new();
        let canonical = crate::platform::canonicalize(&self.manifest_dir).ok();
        for dir in std::iter::once(self.manifest_dir.as_path()).chain(canonical.as_deref()) {
            let raw = dir.to_string_lossy().into_owned();
            let escaped = raw.replace('\\', "\\\\");
            for needle in [raw, escaped] {
                if !needles.contains(&needle) {
                    needles.push(needle);
                }
            }
        }
        for output in &entry.outputs {
            let bytes = std::fs::read(self.store.object_path(&output.object))?;
            if needles
                .iter()
                .any(|n| super::check_mode::contains(&bytes, n.as_bytes()))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn snapshot(&self, dir: &Path, entry: &mut Entry) -> Result<()> {
        let mut children: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let path = child.path();
            let rel = path
                .strip_prefix(&self.out_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path)?;
                entry
                    .symlinks
                    .push((rel, self.placeholders.encode(&target.to_string_lossy())));
            } else if meta.is_dir() {
                entry.dirs.push(rel);
                self.snapshot(&path, entry)?;
            } else if meta.is_file() {
                let limit = if self.local {
                    LOCAL_TEXT_LIMIT
                } else {
                    TEXT_LIMIT
                };
                if meta.len() <= limit
                    && let Ok(text) = std::fs::read_to_string(&path)
                {
                    let encoded = self.placeholders.encode(&text);
                    if encoded != text {
                        entry.texts.push(DepInfoFile {
                            name: rel,
                            text: encoded,
                        });
                        continue;
                    }
                }
                let (object, size) = self.store.ingest_object(&path)?;
                entry.outputs.push(OutputFile {
                    name: rel,
                    object,
                    size,
                    mode: crate::platform::mode_of(&meta),
                });
            }
        }
        Ok(())
    }
}

fn empty_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    for child in std::fs::read_dir(dir)? {
        let path = child?.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rerun_directives_both_syntaxes() {
        let out = "cargo:rustc-link-lib=z\ncargo:rerun-if-env-changed=ZLIB_STATIC\ncargo::rerun-if-changed=build.rs\ncargo:rerun-if-changed=src/zlib\nnoise\n";
        assert_eq!(
            rerun_inputs(out),
            vec!["env:ZLIB_STATIC", "file:build.rs", "file:src/zlib"]
        );
    }

    #[test]
    fn env_filter_keeps_build_config_and_drops_volatile() {
        for k in [
            "TARGET",
            "CARGO_FEATURE_STD",
            "CARGO_CFG_TARGET_OS",
            "DEP_Z_INCLUDE",
            "CC_x86_64_unknown_linux_gnu",
            "CFLAGS",
            "MACOSX_DEPLOYMENT_TARGET",
        ] {
            assert!(keep_env(k), "{k}");
        }
        for k in [
            "CARGO_MAKEFLAGS",
            "NUM_JOBS",
            "PATH",
            "HOME",
            "TERM",
            "OUT_DIR",
            "RUSTC_WRAPPER",
            "CK_REPORTS_DIR",
            "SSH_AUTH_SOCK",
        ] {
            assert!(!keep_env(k), "{k}");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn launcher_replaces_binary_and_points_at_real() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("build_script_build-0123456789abcdef");
        std::fs::write(&bin, b"\x7fELF real").unwrap();
        install_launcher(&bin, "abc").unwrap();
        assert!(is_launcher(&bin));
        assert_eq!(std::fs::read(real_path(&bin)).unwrap(), b"\x7fELF real");
        let script = std::fs::read_to_string(&bin).unwrap();
        assert!(script.contains("__build-script"));
        assert!(script.contains(&*real_path(&bin).to_string_lossy()));
    }

    #[cfg(windows)]
    #[test]
    fn windows_launcher_is_an_exe_whose_trailer_points_at_real() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("build_script_build-0123456789abcdef.exe");
        std::fs::write(&bin, b"MZ real").unwrap();
        install_launcher(&bin, "abc").unwrap();
        let real = real_path(&bin);
        assert_eq!(
            real.file_name().unwrap(),
            "build_script_build-0123456789abcdef.naspeed-real.exe"
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"MZ real");
        assert!(is_launcher(&bin));
        let bytes = std::fs::read(&bin).unwrap();
        assert!(bytes.starts_with(b"MZ"), "a PE executable");
        let end = bytes.len() - LAUNCHER_MAGIC.len();
        let len = u64::from_le_bytes(bytes[end - 8..end].try_into().unwrap()) as usize;
        let payload = std::str::from_utf8(&bytes[end - 8 - len..end - 8]).unwrap();
        let parts: Vec<&str> = payload.split('\n').collect();
        assert_eq!(parts[1], real.to_str().unwrap());
        assert_eq!(parts[2], "abc");
    }

    #[test]
    fn profile_dir_from_out_dir() {
        use crate::target_layout::build_script_run_profile;
        assert_eq!(
            build_script_run_profile(Path::new("/t/debug/build/zstd-sys-0123/out")),
            Some(Path::new("/t/debug"))
        );
        assert_eq!(
            build_script_run_profile(Path::new("/t/debug/build/zstd-sys/0123456789abcdef/out")),
            Some(Path::new("/t/debug"))
        );
        assert_eq!(
            build_script_run_profile(Path::new("/t/debug/deps/out")),
            None
        );
    }

    fn entry_with(outputs: &[&str], dirs: &[&str], stdout: &str) -> Entry {
        Entry {
            version: ENTRY_VERSION,
            key: String::new(),
            tier1: String::new(),
            crate_name: String::new(),
            outputs: outputs
                .iter()
                .map(|name| OutputFile {
                    name: name.to_string(),
                    object: String::new(),
                    size: 0,
                    mode: 0o644,
                })
                .collect(),
            dep_info: None,
            stdout: stdout.to_string(),
            stderr: String::new(),
            created: 0,
            texts: Vec::new(),
            symlinks: Vec::new(),
            dirs: dirs.iter().map(|d| d.to_string()).collect(),
            compile_ms: 0,
        }
    }

    #[test]
    fn advertised_out_dir_paths_are_found() {
        let out_dir = Path::new("/t/debug/build/p-0123456789abcdef/out");
        let stdout = "cargo:rustc-env=G=/t/debug/build/p-0123456789abcdef/out/gen.rs\n\
                      cargo:rustc-link-search=native=/t/debug/build/p-0123456789abcdef/out/lib\n\
                      cargo:warning=see /t/debug/build/p-0123456789abcdef/out/nope.txt\n\
                      cargo::metadata=inc=/t/elsewhere/out/x\n\
                      plain /t/debug/build/p-0123456789abcdef/out/skip\n";
        assert_eq!(
            advertised_paths(stdout, out_dir),
            vec![
                AdvertisedPath {
                    path: PathBuf::from("/t/debug/build/p-0123456789abcdef/out/gen.rs"),
                    link_search: false,
                },
                AdvertisedPath {
                    path: PathBuf::from("/t/debug/build/p-0123456789abcdef/out/lib"),
                    link_search: true,
                },
            ]
        );
    }

    /// boring-sys2 on macOS/Linux: CMake leaves `libcrypto.a`/`libssl.a` in
    /// `out/build/`, but the script also advertises `out/build/crypto/` and
    /// `out/build/ssl/` (trailing slash, never created). Those search dirs
    /// were absent when the script ran, so an entry without them restores
    /// the run exactly and must be stored and served.
    #[test]
    fn missing_link_search_dirs_do_not_block_a_real_capture() {
        let out_dir = Path::new("/t/debug/build/boring-sys2-0123456789abcdef/out");
        let stdout = "cargo:rustc-link-search=native=/t/debug/build/boring-sys2-0123456789abcdef/out/build/crypto/\n\
                      cargo:rustc-link-search=native=/t/debug/build/boring-sys2-0123456789abcdef/out/build/ssl/\n\
                      cargo:rustc-link-search=native=/t/debug/build/boring-sys2-0123456789abcdef/out/build/\n\
                      cargo:rustc-link-search=native=/t/debug/build/boring-sys2-0123456789abcdef/out/build\n\
                      cargo:rustc-link-lib=static=crypto\n";
        let entry = entry_with(&["build/libcrypto.a", "build/libssl.a"], &["build"], stdout);
        assert!(uncovered_refs(&entry, stdout, out_dir).is_empty());
        // Nothing to expect back for the dirs that never existed.
        assert!(
            missing_after_restore(&entry, stdout, out_dir, out_dir)
                .iter()
                .all(|p| !p.ends_with("crypto") && !p.ends_with("ssl"))
        );

        // An empty capture still proves nothing: refused (`build/` and
        // `build` are one path).
        let empty = entry_with(&[], &[], stdout);
        assert_eq!(uncovered_refs(&empty, stdout, out_dir).len(), 3);

        // A missing path something else reads (here `rustc-env`) stays
        // fatal even when the same path is also a search dir.
        let env_stdout = format!(
            "{stdout}cargo:rustc-env=CRYPTO_DIR=/t/debug/build/boring-sys2-0123456789abcdef/out/build/crypto\n"
        );
        assert_eq!(
            uncovered_refs(&entry, &env_stdout, out_dir),
            vec![PathBuf::from(
                "/t/debug/build/boring-sys2-0123456789abcdef/out/build/crypto/"
            )]
        );
    }

    /// After a restore, a captured search dir that did not come back is
    /// still reported; only never-captured ones are exempt.
    #[test]
    fn restored_search_dirs_that_were_captured_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(out_dir.join("build")).unwrap();
        let stdout = format!(
            "cargo:rustc-link-search=native={o}/build\ncargo:rustc-link-search=native={o}/build/crypto/\n",
            o = out_dir.display()
        );
        let entry = entry_with(&["build/libcrypto.a"], &["build"], &stdout);
        assert!(missing_after_restore(&entry, &stdout, &out_dir, dir.path()).is_empty());
        std::fs::remove_dir_all(out_dir.join("build")).unwrap();
        assert_eq!(
            missing_after_restore(&entry, &stdout, &out_dir, dir.path()),
            vec![out_dir.join("build")]
        );
    }

    #[test]
    fn uncovered_entry_is_the_poisoned_shape() {
        let out_dir = Path::new("/t/debug/build/p-0123456789abcdef/out");
        let stdout = "cargo:rustc-env=G=/t/debug/build/p-0123456789abcdef/out/gen.rs\n";
        // The bug's signature: a file is advertised but nothing was captured.
        let empty = entry_with(&[], &[], stdout);
        assert_eq!(
            uncovered_refs(&empty, stdout, out_dir),
            vec![PathBuf::from(
                "/t/debug/build/p-0123456789abcdef/out/gen.rs"
            )]
        );
        // Captured file, or a file inside a captured dir: covered.
        let full = entry_with(&["gen.rs"], &[], stdout);
        assert!(uncovered_refs(&full, stdout, out_dir).is_empty());
        let nested_stdout = stdout.replace("gen.rs", "sub/gen.rs");
        let nested = entry_with(&["sub/gen.rs"], &["sub"], &nested_stdout);
        assert!(uncovered_refs(&nested, &nested_stdout, out_dir).is_empty());
        let dir_stdout =
            "cargo:rustc-link-search=native=/t/debug/build/p-0123456789abcdef/out/sub\n";
        let dir_entry = entry_with(&["sub/f.a"], &["sub"], dir_stdout);
        assert!(uncovered_refs(&dir_entry, dir_stdout, out_dir).is_empty());
    }
}

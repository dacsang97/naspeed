// The choice of key inputs follows sccache `src/compiler/rust.rs`
// (`generate_hash_key`), Copyright 2016 Mozilla Foundation, Apache-2.0.
// Differences: source files are hashed per package dir instead of running
// rustc for dep-info, paths are replaced by placeholders so keys match
// across target dirs, and `--extern` artifacts use their stored identity.

//! Two-tier cache key.
//!
//! Tier 1 covers everything known before compiling. Tier 2 adds the current
//! values of the `# env-dep:` variables rustc reported the first time the
//! crate was built (stored in the tier-1 manifest).

use std::path::Path;

use anyhow::{Context, Result};

use super::Env;
use super::build_script_run::rerun_inputs;
use super::cacheability::{Cacheable, SourceKind, UnitKind};
use super::extern_identity;
use super::key_inputs::{self, KeyField};
use super::link_inputs::{self, LINK_DEP, LINKER_ENV, LinkerQuery};
use super::rustc_args::RustcInvocation;
use super::toolchain_fingerprint::Toolchain;
use crate::store::content_hash::{
    dir_stat_signature, hash_dir, hash_dir_normalized, hash_file, hash_file_normalized,
};
use crate::store::path_placeholders::{PROFILE_TOKEN, Placeholders};

/// Bump whenever the inputs or their encoding change.
pub const KEY_VERSION: &str = "naspeed-key-v4";

/// Arguments that only carry paths or presentation; their file inputs are
/// hashed separately.
const DROPPED_FLAGS: &[&str] = &[
    "--out-dir",
    "--diagnostic-width",
    "--color",
    "-L",
    "--extern",
];

/// `CARGO_*` variables that never change rustc output.
const DROPPED_CARGO_ENV: &[&str] = &[
    "CARGO_MAKEFLAGS",
    "CARGO_BUILD_JOBS",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_HOME",
    // Cargo never passes -C incremental to registry crates.
    "CARGO_INCREMENTAL",
    "CARGO_BUILD_INCREMENTAL",
    // Set when building a workspace member directly (`cargo build`), unset when
    // building it as a dependency (`cargo build -p bin`). If a crate reads it
    // via `option_env!`, rustc reports it in `# env-dep:` for tier 2.
    "CARGO_PRIMARY_PACKAGE",
    // Cargo driver/logging/wrapper knobs that never affect rustc output.
    "CARGO_LOG",
    "CARGO_CACHE_RUSTC_INFO",
    "CARGO_BUILD_PIPELINING",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    // `<target dir>/tmp`, set for integration tests and benches only. It
    // reaches the output only through `env!`, which rustc reports as an
    // env-dep (keyed in tier 2, by raw value when the binary holds it).
    "CARGO_TARGET_TMPDIR",
];
const DROPPED_CARGO_ENV_PREFIXES: &[&str] = &[
    "CARGO_REGISTRIES_",
    "CARGO_REGISTRY_",
    "CARGO_HTTP_",
    "CARGO_NET_",
    "CARGO_TERM_",
    // Profile settings are already reflected in the rustc CLI flags.
    "CARGO_PROFILE_",
];

/// Variables outside `CARGO_*` that change object files but do not appear
/// in `# env-dep:` (e.g. `MACOSX_DEPLOYMENT_TARGET` changes `minos`).
const EXTRA_ENV: &[&str] = &[
    "RUSTFLAGS",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "SDKROOT",
    "ZERO_AR_DATE",
];
// `CC*`/`CFLAGS*`/`AR*` are deliberately absent: rustc does not read them
// for libraries or proc-macros. C code reaches an rlib only through a build
// script's `OUT_DIR` (hashed in `tier1`) and the build-script run key.

/// File content lookups, behind a trait so key logic is testable without a
/// real registry.
pub trait Contents {
    fn source_tree(&self, root: &Path, kind: &SourceKind) -> Result<String>;
    fn extern_identity(&self, path: &Path) -> Result<String>;
    /// Metadata-only identity for `.rlib` externs when this compile never
    /// links dependency object files (`cargo check` or non-LTO `lib`/`rlib`).
    fn extern_rmeta_identity(&self, path: &Path) -> Result<String> {
        self.extern_identity(path)
    }
    fn dir(&self, path: &Path) -> Result<String>;
    fn file(&self, path: &Path) -> Result<String>;
    /// What the crate's build script printed when cargo last ran it.
    fn build_script_stdout(&self, out_dir: &Path) -> Result<String>;
    /// Content of a path a build script declared; directories leave out the
    /// `skip` names. A path that does not exist is a value, not an error.
    fn declared_path(&self, path: &Path, skip: &[&str]) -> Result<String>;
    /// Identity of the linker (and SDK) an executable links with.
    fn linker(&self, query: &LinkerQuery) -> Result<String>;
}

pub struct FsContents<'a> {
    /// `<store>/memo`; `None` disables the source-tree memo.
    pub memo_dir: Option<&'a Path>,
    /// Normalise target-dir paths inside text files when hashing dirs, so an
    /// `OUT_DIR` restored into another target dir hashes the same.
    pub placeholders: Option<&'a Placeholders>,
}

impl Contents for FsContents<'_> {
    fn source_tree(&self, root: &Path, kind: &SourceKind) -> Result<String> {
        // Registry and git checkouts are immutable once `.cargo-ok` exists,
        // so its size/mtime is a valid memo stamp.
        let marker = std::fs::metadata(root.join(".cargo-ok"))
            .ok()
            .and_then(|m| {
                let mtime = m
                    .modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?;
                Some(format!("{}:{}", m.len(), mtime.as_nanos()))
            });
        let memo = match (self.memo_dir, &marker) {
            (Some(dir), Some(_)) => Some(
                dir.join("src").join(
                    blake3::hash(root.as_os_str().as_encoded_bytes())
                        .to_hex()
                        .as_str(),
                ),
            ),
            _ => None,
        };
        if let (Some(memo), Some(marker)) = (&memo, &marker)
            && let Ok(text) = std::fs::read_to_string(memo)
            && let Some((stamp, hash)) = text.split_once(' ')
            && stamp == marker
        {
            return Ok(hash.trim().to_owned());
        }
        let skip: &[&str] = match kind {
            SourceKind::Registry => &[".cargo-ok", "target"],
            SourceKind::Git => &[".cargo-ok", ".git", "target"],
            // Local sources are keyed file by file in tier 2.
            SourceKind::Local => anyhow::bail!("local sources have no tree hash"),
        };
        let hash = hash_dir(root, skip)
            .with_context(|| format!("hash {}", root.display()))?
            .to_hex()
            .to_string();
        if let (Some(memo), Some(marker)) = (memo, marker)
            && let Some(parent) = memo.parent()
        {
            let _ = std::fs::create_dir_all(parent);
            let tmp = parent.join(format!(".tmp.{}", std::process::id()));
            if std::fs::write(&tmp, format!("{marker} {hash}")).is_ok() {
                let _ = std::fs::rename(&tmp, &memo);
            }
        }
        Ok(hash)
    }

    fn extern_identity(&self, path: &Path) -> Result<String> {
        extern_identity::identity(path).with_context(|| format!("identity {}", path.display()))
    }

    fn extern_rmeta_identity(&self, path: &Path) -> Result<String> {
        extern_identity::rmeta_identity(path)
            .with_context(|| format!("rmeta identity {}", path.display()))
    }

    fn dir(&self, path: &Path) -> Result<String> {
        let memo_stamp = if let Some(memo_dir) = self.memo_dir
            && let Ok(Some(sig)) = dir_stat_signature(path, &[])
        {
            let mut key_h = blake3::Hasher::new();
            key_h.update(b"dir-memo-v1\0");
            key_h.update(path.as_os_str().as_encoded_bytes());
            key_h.update(b"\0");
            if let Some(ph) = self.placeholders {
                key_h.update(ph.encode(&path.to_string_lossy()).as_bytes());
            }
            let memo_file = memo_dir
                .join("dirs")
                .join(key_h.finalize().to_hex().as_str());
            if let Ok(text) = std::fs::read_to_string(&memo_file)
                && let Some((stamp, hash)) = text.split_once(' ')
                && stamp == sig
            {
                return Ok(hash.trim().to_owned());
            }
            Some((memo_file, sig))
        } else {
            None
        };
        let hash = match self.placeholders {
            Some(ph) => hash_dir_normalized(path, &|text| ph.encode(text)),
            None => hash_dir(path, &[]),
        };
        let hash = hash
            .with_context(|| format!("hash {}", path.display()))?
            .to_hex()
            .to_string();
        if let Some((memo_file, sig)) = memo_stamp
            && let Some(parent) = memo_file.parent()
        {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = std::fs::create_dir_all(parent);
            let tmp = parent.join(format!(".tmp.{}.{seq}", std::process::id()));
            if std::fs::write(&tmp, format!("{sig} {hash}")).is_ok() {
                if std::fs::rename(&tmp, &memo_file).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Ok(hash)
    }

    fn file(&self, path: &Path) -> Result<String> {
        Ok(hash_file(path)
            .with_context(|| format!("hash {}", path.display()))?
            .to_hex()
            .to_string())
    }

    fn build_script_stdout(&self, out_dir: &Path) -> Result<String> {
        let output = crate::target_layout::build_script_stdout(out_dir);
        std::fs::read_to_string(&output).with_context(|| format!("read {}", output.display()))
    }

    fn declared_path(&self, path: &Path, skip: &[&str]) -> Result<String> {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok("\0missing".into()),
            Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
        };
        let hash = if meta.is_dir() {
            hash_dir(path, skip)
        } else {
            hash_file(path)
        };
        Ok(hash
            .with_context(|| format!("hash {}", path.display()))?
            .to_hex()
            .to_string())
    }

    fn linker(&self, query: &LinkerQuery) -> Result<String> {
        link_inputs::probe(query, self.memo_dir)
    }
}

pub struct KeyContext<'a> {
    pub inv: &'a RustcInvocation,
    pub cacheable: &'a Cacheable,
    pub cwd: &'a Path,
    pub env: &'a Env,
    pub toolchain: &'a Toolchain,
    pub placeholders: &'a Placeholders,
}

/// Labelled fields separated so that no two field lists hash alike.
pub struct KeyHasher(pub blake3::Hasher);

impl KeyHasher {
    pub fn field(&mut self, label: &str, value: &str) {
        self.0.update(label.as_bytes());
        self.0.update(b"\x1f");
        self.0.update(value.as_bytes());
        self.0.update(b"\x1e");
    }

    pub fn finish(self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}

/// A `KeyHasher` that also keeps each field in the form `naspeed explain`
/// shows (see `key_inputs::shown`): the label, and the value itself only
/// for arguments, a short hash otherwise. The key is unchanged.
pub struct TracedHasher {
    hasher: KeyHasher,
    fields: Vec<KeyField>,
    trace: bool,
}

impl Default for TracedHasher {
    fn default() -> Self {
        TracedHasher {
            hasher: KeyHasher(blake3::Hasher::new()),
            fields: Vec::new(),
            trace: true,
        }
    }
}

impl TracedHasher {
    /// A `TracedHasher` that skips recording fields (zero per-field
    /// allocations and zero extra hashes on cache hits).
    pub fn untraced() -> Self {
        TracedHasher {
            hasher: KeyHasher(blake3::Hasher::new()),
            fields: Vec::new(),
            trace: false,
        }
    }

    pub fn field(&mut self, label: &str, value: &str) {
        self.hasher.field(label, value);
        if self.trace {
            key_inputs::record(&mut self.fields, label, value);
        }
    }

    /// Hashed like `field`, but not recorded (e.g. the tier-1 key inside
    /// tier 2, which is recorded on its own).
    pub fn hash_only(&mut self, label: &str, value: &str) {
        self.hasher.field(label, value);
    }

    pub fn finish(self) -> (String, Vec<KeyField>) {
        (self.hasher.finish(), self.fields)
    }
}

fn keep_cargo_env(name: &str) -> bool {
    name.starts_with("CARGO_")
        && !DROPPED_CARGO_ENV.contains(&name)
        && !DROPPED_CARGO_ENV_PREFIXES
            .iter()
            .any(|p| name.starts_with(p))
}

fn keep_extra_env(name: &str) -> bool {
    EXTRA_ENV.contains(&name)
}

pub fn tier1(ctx: &KeyContext, contents: &dyn Contents) -> Result<String> {
    tier1_inner(ctx, contents, false).map(|(key, _)| key)
}

/// `tier1` plus the recorded fields it hashed.
pub fn tier1_traced(ctx: &KeyContext, contents: &dyn Contents) -> Result<(String, Vec<KeyField>)> {
    tier1_inner(ctx, contents, true)
}

fn tier1_inner(
    ctx: &KeyContext,
    contents: &dyn Contents,
    trace: bool,
) -> Result<(String, Vec<KeyField>)> {
    let ph = ctx.placeholders;
    let mut h = if trace {
        TracedHasher::default()
    } else {
        TracedHasher::untraced()
    };
    h.field("version", KEY_VERSION);
    h.field("rustc", &ctx.toolchain.version_verbose);
    // Content identity, not the install path: keys match across home dirs.
    h.field("driver", &ctx.toolchain.driver_hash);

    for token in &ctx.inv.tokens {
        if DROPPED_FLAGS.contains(&token.flag.as_str()) {
            continue;
        }
        // The incremental dir is a cache of rustc's own; outputs do not
        // depend on it (only local crates ever get one).
        if token.flag == "-C"
            && token
                .value
                .as_deref()
                .and_then(|v| v.to_str())
                .is_some_and(|v| v.starts_with("incremental="))
        {
            continue;
        }
        let value = token
            .value
            .as_deref()
            .map(|v| ph.encode(&v.to_string_lossy()))
            .unwrap_or_default();
        h.field(&format!("arg{}", token.flag), &value);
    }

    match ctx.cacheable.source_kind {
        // Mutable sources: tier 2 hashes the files rustc read last time.
        SourceKind::Local => h.field("source", "local"),
        ref kind => h.field(
            "source",
            &contents.source_tree(&ctx.cacheable.source_root, kind)?,
        ),
    }

    let use_rmeta_externs = can_use_rmeta_externs(ctx.inv, ctx.cacheable.kind);
    let mut externs = ctx.inv.externs.clone();
    externs.sort();
    for (name, path) in &externs {
        let identity = match path {
            Some(path) if use_rmeta_externs => {
                contents.extern_rmeta_identity(&ctx.cwd.join(path))?
            }
            Some(path) => contents.extern_identity(&ctx.cwd.join(path))?,
            None => String::from("-"),
        };
        h.field(&format!("extern:{name}"), &identity);
    }

    // Build script output: generated sources and native libs bundled into
    // the rlib. Only dirs inside this profile dir; system dirs are not ours.
    let mut native_dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Some(out_dir) = ctx.env.get("OUT_DIR").map(|d| ctx.cwd.join(d))
        && out_dir.is_dir()
    {
        native_dirs.push(out_dir);
    }
    for (kind, path) in &ctx.inv.link_paths {
        let path = ctx.cwd.join(path);
        if matches!(kind.as_str(), "native" | "all" | "framework")
            && ph
                .encode(&path.to_string_lossy())
                .starts_with(PROFILE_TOKEN)
            && path.is_dir()
            && !native_dirs.contains(&path)
        {
            native_dirs.push(path);
        }
    }
    if ctx.cacheable.source_kind == SourceKind::Local
        && let Some(out_dir) = ctx.env.get("OUT_DIR").map(|d| ctx.cwd.join(d))
    {
        hash_declared_inputs(&mut h, ctx, contents, &out_dir)?;
    }
    native_dirs.sort();
    for dir in &native_dirs {
        h.field(
            &format!("dir:{}", ph.encode(&dir.to_string_lossy())),
            &contents.dir(dir)?,
        );
    }
    for (kind, name) in &ctx.inv.link_libs {
        if kind != "static" {
            continue;
        }
        for (_, dir) in &ctx.inv.link_paths {
            let dir = ctx.cwd.join(dir);
            if native_dirs.contains(&dir) {
                continue;
            }
            for file in [
                format!("lib{name}.a"),
                format!("{name}.lib"),
                format!("{name}.a"),
            ] {
                let candidate = dir.join(&file);
                if candidate.is_file() {
                    h.field(&format!("staticlib:{name}"), &contents.file(&candidate)?);
                }
            }
        }
    }

    let executable = ctx.cacheable.kind == UnitKind::Executable;
    if executable {
        // What a link reads beyond the externs: the linker and SDK here,
        // the transitive rlibs and other files in tier 2 (`link:` deps).
        let target = link_inputs::target(ctx.inv, &ctx.toolchain.version_verbose)
            .context("no target triple")?;
        let linker = link_inputs::linker(ctx.inv, target);
        h.field(
            "linker",
            &contents.linker(&LinkerQuery {
                linker: &linker,
                target,
                cwd: ctx.cwd,
                env: ctx.env,
                sysroot: &ctx.toolchain.sysroot,
            })?,
        );
    }

    for (name, value) in ctx.env {
        if keep_cargo_env(name)
            || keep_extra_env(name)
            || (executable && LINKER_ENV.contains(&name.as_str()))
        {
            h.field(&format!("env:{name}"), &ph.encode(value));
        }
    }

    Ok(h.finish())
}

/// Hash what a local crate's build script declared with `rerun-if-*`.
///
/// A proc-macro can read inputs rustc does not list in dep-info, such as
/// `sqlx::migrate!` reading `migrations/`. The build script is how a crate
/// tells cargo about them, so cargo recompiles when they change, and the key
/// has to change as well or that recompile hits the old artifact. A crate
/// declaring nothing keeps its previous key, so `KEY_VERSION` stays put and
/// the rest of the store remains valid; a crate declaring something gets a
/// new key from these fields.
fn hash_declared_inputs(
    h: &mut TracedHasher,
    ctx: &KeyContext,
    contents: &dyn Contents,
    out_dir: &Path,
) -> Result<()> {
    let ph = ctx.placeholders;
    let manifest_dir = ctx
        .env
        .get("CARGO_MANIFEST_DIR")
        .map(|d| ctx.cwd.join(d))
        .context("CARGO_MANIFEST_DIR is not set")?;
    for input in rerun_inputs(&contents.build_script_stdout(out_dir)?) {
        if let Some(name) = input.strip_prefix("env:") {
            // Windows `Env` keys are upper-cased; see `tier2`.
            let lookup = if cfg!(windows) {
                name.to_uppercase()
            } else {
                name.to_owned()
            };
            match ctx.env.get(lookup.as_str()) {
                Some(value) => h.field(&format!("declared-env:{name}"), &ph.encode(value)),
                None => h.field(&format!("declared-env-unset:{name}"), ""),
            }
        } else if let Some(declared) = input.strip_prefix("file:") {
            let path = manifest_dir.join(declared);
            // Under the profile dir: rewritten by every build, and OUT_DIR is
            // hashed as a whole in `tier1`.
            if path.starts_with(&ctx.cacheable.profile_dir) {
                continue;
            }
            let target = target_dir_name(&path, &ctx.cacheable.profile_dir);
            let mut skip = vec![".git", "target"];
            skip.extend(target.as_deref());
            h.field(
                &format!("declared-file:{}", ph.encode(declared)),
                &contents.declared_path(&path, &skip)?,
            );
        }
    }
    Ok(())
}

/// Name of the entry under `declared` that holds the profile dir, for a build
/// script declaring a parent of a custom target dir (`rerun-if-changed=.`).
fn target_dir_name(declared: &Path, profile_dir: &Path) -> Option<String> {
    profile_dir
        .strip_prefix(declared)
        .ok()?
        .components()
        .next()?
        .as_os_str()
        .to_str()
        .map(str::to_owned)
}

/// Prefix of manifest entries that are source files (local crates).
pub const FILE_DEP: &str = "file:";

/// Prefix of an executable's env-dep whose value named a local path when it
/// was stored (`env!("CARGO_MANIFEST_DIR")`, `CARGO_BIN_EXE_<name>`,
/// `CARGO_TARGET_TMPDIR`, `OUT_DIR`). The binary holds that absolute path and
/// uses it at run time (a test harness reads fixtures there or runs that
/// binary), so it is keyed by its raw value: such an executable hits only in
/// the checkout and target dir it was linked for.
pub const PATH_ENV_DEP: &str = "env-path:";

/// Prefix of a dep for a local path an output holds without the crate
/// reading it from an env-dep (the checkout root, written by a proc-macro
/// or into generated code). The value is placeholder-encoded and keyed
/// decoded, so the output hits only in the checkout it names. See
/// `baked_paths`.
pub const BAKED_PATH_DEP: &str = "baked-path:";

/// Tier 2: tier 1 plus the current (placeholder-encoded) value of every
/// variable the crate read through `env!`/`option_env!`, and for local
/// crates the current content of every source file rustc read last time
/// (`file:<path>`, relative to `cwd` or placeholder-encoded), and for
/// executables every file the link read last time (`link:<path>`) and the
/// raw value of env-deps that named a local path (`env-path:<name>`).
///
/// Direct mode: rustc's set of read files is a
/// function of the content of the files it read, so if every one of them
/// is unchanged the compile is unchanged; any edit that pulls in a new
/// file (`mod x;`, `include!`) changes a listed file and misses.
pub fn tier2(tier1: &str, deps: &[String], env: &Env, ph: &Placeholders, cwd: &Path) -> String {
    tier2_inner(tier1, deps, env, ph, cwd, false).0
}

/// `tier2` plus the recorded fields it hashed (the tier-1 key itself is
/// left out of them: it is recorded on its own).
pub fn tier2_traced(
    tier1: &str,
    deps: &[String],
    env: &Env,
    ph: &Placeholders,
    cwd: &Path,
) -> (String, Vec<KeyField>) {
    tier2_inner(tier1, deps, env, ph, cwd, true)
}

fn uses_lto(inv: &RustcInvocation) -> bool {
    inv.tokens.iter().any(|t| {
        t.flag == "-C"
            && t.value
                .as_deref()
                .and_then(|v| v.to_str())
                .is_some_and(|v| {
                    if v == "lto" || v == "linker-plugin-lto" {
                        return true;
                    }
                    if let Some(val) = v.strip_prefix("lto=") {
                        return !matches!(val, "off" | "no" | "n" | "false");
                    }
                    if let Some(val) = v.strip_prefix("linker-plugin-lto=") {
                        return !matches!(val, "off" | "no" | "n" | "false");
                    }
                    false
                })
    })
}

/// True when rustc only reads `lib.rmeta` from `--extern *.rlib` dependencies
/// (never their `.rcgu.o` object files): metadata-only `cargo check`, or
/// non-LTO `lib`/`rlib` compilations.
fn can_use_rmeta_externs(inv: &RustcInvocation, kind: UnitKind) -> bool {
    let emits_link = inv.emit_kinds().any(|k| k == "link");
    if !emits_link {
        return true;
    }
    kind == UnitKind::Library
        && !inv.crate_types.is_empty()
        && inv.crate_types.iter().all(|t| t == "lib" || t == "rlib")
        && !uses_lto(inv)
}

fn tier2_dep_value(dep: &str, env: &Env, ph: &Placeholders, cwd: &Path) -> (String, String) {
    if let Some(path) = dep.strip_prefix(FILE_DEP) {
        let full = cwd.join(ph.decode(path));
        // Generated files (a build script's `OUT_DIR`) are restored with
        // their paths rewritten for this target dir and checkout, so they are
        // hashed normalised, like `OUT_DIR` in tier 1.
        let generated = path.starts_with(PROFILE_TOKEN);
        let content = match std::fs::metadata(&full) {
            Ok(m) if m.is_dir() => hash_dir(&full, &[".git", "target"])
                .map(|x| x.to_hex().to_string())
                .unwrap_or_else(|_| "\0missing".into()),
            Ok(_) if generated => hash_file_normalized(&full, &|text| ph.encode(text))
                .map(|x| x.to_hex().to_string())
                .unwrap_or_else(|_| "\0missing".into()),
            Ok(_) => hash_file(&full)
                .map(|x| x.to_hex().to_string())
                .unwrap_or_else(|_| "\0missing".into()),
            Err(_) => "\0missing".into(),
        };
        return (dep.to_owned(), content);
    }
    if let Some(path) = dep.strip_prefix(LINK_DEP) {
        return (dep.to_owned(), link_inputs::link_dep_content(path, ph, cwd));
    }
    if let Some(encoded) = dep.strip_prefix(BAKED_PATH_DEP) {
        return (dep.to_owned(), ph.decode(encoded));
    }
    if let Some(name) = dep.strip_prefix(PATH_ENV_DEP) {
        let lookup = if cfg!(windows) {
            name.to_uppercase()
        } else {
            name.to_owned()
        };
        return match env.get(lookup.as_str()) {
            Some(value) => (dep.to_owned(), value.clone()),
            None => (format!("env-dep-unset:{name}"), String::new()),
        };
    }
    // Windows names are case-insensitive and `Env` keys are upper-cased
    // there, while rustc records the name as the source spelled it.
    let name = if cfg!(windows) {
        dep.to_uppercase()
    } else {
        dep.to_owned()
    };
    match env.get(name.as_str()) {
        Some(value) => (format!("env-dep:{dep}"), ph.encode(value)),
        None => (format!("env-dep-unset:{dep}"), String::new()),
    }
}

fn tier2_inner(
    tier1: &str,
    deps: &[String],
    env: &Env,
    ph: &Placeholders,
    cwd: &Path,
    trace: bool,
) -> (String, Vec<KeyField>) {
    let mut deps: Vec<&String> = deps.iter().collect();
    deps.sort();
    deps.dedup();
    let mut h = if trace {
        TracedHasher::default()
    } else {
        TracedHasher::untraced()
    };
    h.hash_only("version", KEY_VERSION);
    h.hash_only("tier1", tier1);
    // Hash large file/link dep lists (e.g. 300+ transitive rlibs on an
    // executable or big workspace crate) in parallel while preserving exact
    // sorted field order.
    let io_deps = deps
        .iter()
        .filter(|d| d.starts_with(FILE_DEP) || d.starts_with(LINK_DEP))
        .count();
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    if io_deps > 16 && threads > 1 {
        let chunk_size = deps.len().div_ceil(threads);
        let chunks: Vec<Vec<(String, String)>> = std::thread::scope(|s| {
            let handles: Vec<_> = deps
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        chunk
                            .iter()
                            .map(|dep| tier2_dep_value(dep, env, ph, cwd))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|j| j.join().unwrap_or_default())
                .collect()
        });
        for chunk in chunks {
            for (label, value) in chunk {
                h.field(&label, &value);
            }
        }
    } else {
        for dep in deps {
            let (label, value) = tier2_dep_value(dep, env, ph, cwd);
            h.field(&label, &value);
        }
    }
    h.finish()
}

/// Source files from the first rule of a `.d` file (`target: a.rs b.rs`),
/// with `\ ` unescaped. Paths are as rustc wrote them (relative to its cwd
/// or absolute).
pub fn dep_info_files(dep_info: &str) -> Vec<String> {
    let Some(line) = dep_info.lines().next() else {
        return Vec::new();
    };
    let Some((_, deps)) = line.split_once(": ") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = deps.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                current.push(' ');
                chars.next();
            }
            ' ' => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out.sort();
    out.dedup();
    out
}

/// Variable names from `# env-dep:NAME[=value]` lines of a `.d` file.
pub fn env_dep_names(dep_info: &str) -> Vec<String> {
    let mut names: Vec<String> = dep_info
        .lines()
        .filter_map(|l| l.strip_prefix("# env-dep:"))
        .map(|rest| rest.split_once('=').map_or(rest, |(n, _)| n).to_owned())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod flip_tests;

#[cfg(test)]
mod tests {
    use super::super::cacheability::{
        check,
        tests::{REGISTRY, fixture},
    };
    use super::super::rustc_args::parse;
    use super::*;
    use std::path::PathBuf;

    /// Content is a function of the placeholder-encoded path, so the same
    /// crate in two target dirs sees identical inputs, as it would after
    /// naspeed restored its deps from one store object.
    struct FakeContents {
        ph: Placeholders,
        extern_salt: String,
    }

    impl Contents for FakeContents {
        fn source_tree(&self, root: &Path, _: &SourceKind) -> Result<String> {
            Ok(format!("src:{}", self.ph.encode(&root.to_string_lossy())))
        }
        fn extern_identity(&self, path: &Path) -> Result<String> {
            Ok(format!(
                "ext:{}{}",
                self.ph.encode(&path.to_string_lossy()),
                self.extern_salt
            ))
        }
        fn dir(&self, path: &Path) -> Result<String> {
            Ok(format!("dir:{}", self.ph.encode(&path.to_string_lossy())))
        }
        fn file(&self, path: &Path) -> Result<String> {
            Ok(format!("file:{}", path.display()))
        }
        fn build_script_stdout(&self, _: &Path) -> Result<String> {
            Ok(String::new())
        }
        fn declared_path(&self, path: &Path, _: &[&str]) -> Result<String> {
            Ok(format!("declared:{}", path.display()))
        }
        fn linker(&self, query: &LinkerQuery) -> Result<String> {
            Ok(format!("linker:{:?}:{}", query.linker, query.target))
        }
    }

    #[test]
    fn target_dir_is_found_under_a_declared_parent() {
        let profile = Path::new("/ws/storage/out-dir/debug");
        assert_eq!(
            target_dir_name(Path::new("/ws/storage"), profile).as_deref(),
            Some("out-dir")
        );
        assert_eq!(
            target_dir_name(Path::new("/ws/storage/migrations"), profile),
            None
        );
    }

    fn toolchain(name: &str) -> Toolchain {
        Toolchain {
            sysroot: PathBuf::from(format!("/home/dev/.rustup/toolchains/{name}")),
            version_verbose: "rustc 1.98.0 (88d9e12ae 2026-08-18)\nhost: aarch64-apple-darwin\n"
                .into(),
            driver_hash: blake3::hash(name.as_bytes()).to_hex().to_string(),
        }
    }

    fn key_with(
        name: &str,
        edit: impl FnOnce(&mut Vec<std::ffi::OsString>, &mut Env),
        tc: &str,
    ) -> String {
        let (mut args, mut env, cwd) = fixture(name);
        edit(&mut args, &mut env);
        let home = Path::new("/home/dev/.cargo");
        let inv = parse(&args);
        let c = check(Path::new("rustc"), &inv, &cwd, &env, home, REGISTRY).expect("cacheable");
        let ph = Placeholders::new(&c.profile_dir, home);
        let contents = FakeContents {
            ph: ph.clone(),
            extern_salt: String::new(),
        };
        let ctx = KeyContext {
            inv: &inv,
            cacheable: &c,
            cwd: &cwd,
            env: &env,
            toolchain: &toolchain(tc),
            placeholders: &ph,
        };
        let t1 = tier1(&ctx, &contents).unwrap();
        // serde/serde_core read OUT_DIR through env!: tier 2 must ignore the
        // target-dir part of its value.
        tier2(&t1, &["OUT_DIR".to_owned()], &env, &ph, Path::new("/"))
    }

    fn key(name: &str) -> String {
        key_with(name, |_, _| {}, "stable-aarch64-apple-darwin")
    }

    #[test]
    fn same_crate_in_two_target_dirs_has_same_key() {
        for c in ["itoa", "serde", "tokio", "proc_macro2", "serde_derive"] {
            assert_eq!(key(&format!("{c}_ta")), key(&format!("{c}_tb")), "{c}");
        }
    }

    #[test]
    fn different_crates_differ() {
        assert_ne!(key("itoa_ta"), key("serde_ta"));
    }

    fn replace_arg(args: &mut [std::ffi::OsString], from: &str, to: &str) {
        let mut hit = false;
        for a in args.iter_mut() {
            if a.to_str() == Some(from) {
                *a = to.into();
                hit = true;
            }
        }
        assert!(hit, "fixture has no {from}");
    }

    #[test]
    fn inputs_that_change_output_change_key() {
        let base = key("serde_ta");
        let tc = "stable-aarch64-apple-darwin";
        let feature = key_with(
            "serde_ta",
            |a, _| replace_arg(a, "feature=\"std\"", "feature=\"alloc\""),
            tc,
        );
        let profile = key_with(
            "serde_ta",
            |a, _| replace_arg(a, "debuginfo=2", "debuginfo=0"),
            tc,
        );
        let target = key_with(
            "serde_ta",
            |a, _| {
                a.push("--target".into());
                a.push("x86_64-unknown-linux-gnu".into());
            },
            tc,
        );
        let rustflags = key_with(
            "serde_ta",
            |_, e| {
                e.insert(
                    "CARGO_ENCODED_RUSTFLAGS".into(),
                    "-Ctarget-cpu=native".into(),
                );
            },
            tc,
        );
        let macos = key_with(
            "serde_ta",
            |_, e| {
                e.insert("MACOSX_DEPLOYMENT_TARGET".into(), "11.0".into());
            },
            tc,
        );
        let toolchain = key_with("serde_ta", |_, _| {}, "1.99.0-aarch64-apple-darwin");
        let all = [
            &base, &feature, &profile, &target, &rustflags, &macos, &toolchain,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn jobserver_and_target_dir_env_do_not_change_key() {
        let tc = "stable-aarch64-apple-darwin";
        let base = key("itoa_ta");
        let changed = key_with(
            "itoa_ta",
            |_, e| {
                e.insert("CARGO_MAKEFLAGS".into(), "-j --jobserver-fds=9,10".into());
                e.insert("CARGO_TARGET_DIR".into(), "/elsewhere".into());
                e.insert("CARGO_BUILD_JOBS".into(), "7".into());
            },
            tc,
        );
        assert_eq!(base, changed);
    }

    #[test]
    fn extern_identity_changes_key() {
        let (args, env, cwd) = fixture("serde_derive_ta");
        let home = Path::new("/home/dev/.cargo");
        let inv = parse(&args);
        let c = check(Path::new("rustc"), &inv, &cwd, &env, home, REGISTRY).unwrap();
        let ph = Placeholders::new(&c.profile_dir, home);
        let ctx = KeyContext {
            inv: &inv,
            cacheable: &c,
            cwd: &cwd,
            env: &env,
            toolchain: &toolchain("stable-aarch64-apple-darwin"),
            placeholders: &ph,
        };
        let a = tier1(
            &ctx,
            &FakeContents {
                ph: ph.clone(),
                extern_salt: "1".into(),
            },
        )
        .unwrap();
        let b = tier1(
            &ctx,
            &FakeContents {
                ph: ph.clone(),
                extern_salt: "2".into(),
            },
        )
        .unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn env_dep_values_split_tier2() {
        let ph = Placeholders::new(Path::new("/w/t/debug"), Path::new("/h/.cargo"));
        let mut env = Env::new();
        env.insert("FOO".into(), "1".into());
        let a = tier2("t1", &["FOO".into()], &env, &ph, Path::new("/"));
        env.insert("FOO".into(), "2".into());
        let b = tier2("t1", &["FOO".into()], &env, &ph, Path::new("/"));
        env.remove("FOO");
        let c = tier2("t1", &["FOO".into()], &env, &ph, Path::new("/"));
        assert!(a != b && b != c && a != c);
    }

    #[test]
    fn dep_info_files_unescape_spaces() {
        let d = "/t/deps/x-1.d: src/lib.rs src/my\\ mod.rs /abs/gen.rs\n\nsrc/lib.rs:\n";
        assert_eq!(
            dep_info_files(d),
            vec!["/abs/gen.rs", "src/lib.rs", "src/my mod.rs"]
        );
    }

    #[test]
    fn tier2_tracks_listed_source_content() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn a() {}").unwrap();
        let ph = Placeholders::new(&dir.path().join("target/debug"), Path::new("/h/.cargo"))
            .with_workspace(dir.path());
        let deps = vec!["file:src/lib.rs".to_owned(), "file:src/gone.rs".to_owned()];
        let env = Env::new();
        let a = tier2("t1", &deps, &env, &ph, dir.path());
        assert_eq!(a, tier2("t1", &deps, &env, &ph, dir.path()));
        std::fs::write(dir.path().join("src/lib.rs"), "pub fn b() {}").unwrap();
        let b = tier2("t1", &deps, &env, &ph, dir.path());
        assert_ne!(a, b);
        std::fs::write(dir.path().join("src/gone.rs"), "").unwrap();
        assert_ne!(b, tier2("t1", &deps, &env, &ph, dir.path()));
    }

    #[test]
    fn path_env_deps_of_executables_are_keyed_raw() {
        let ph_a = Placeholders::new(Path::new("/a/target/debug"), Path::new("/h/.cargo"))
            .with_workspace(Path::new("/a"));
        let ph_b = Placeholders::new(Path::new("/b/target/debug"), Path::new("/h/.cargo"))
            .with_workspace(Path::new("/b"));
        let env = |root: &str| -> Env {
            [("CARGO_MANIFEST_DIR".to_owned(), format!("{root}/crates/x"))]
                .into_iter()
                .collect()
        };
        // Placeholder-encoded (libraries): the same in both checkouts.
        let deps = vec!["CARGO_MANIFEST_DIR".to_owned()];
        assert_eq!(
            tier2("t1", &deps, &env("/a"), &ph_a, Path::new("/a")),
            tier2("t1", &deps, &env("/b"), &ph_b, Path::new("/b"))
        );
        // Raw (an executable that baked the path in): differs.
        let raw = vec![format!("{PATH_ENV_DEP}CARGO_MANIFEST_DIR")];
        let a = tier2("t1", &raw, &env("/a"), &ph_a, Path::new("/a"));
        assert_ne!(a, tier2("t1", &raw, &env("/b"), &ph_b, Path::new("/b")));
        assert_eq!(a, tier2("t1", &raw, &env("/a"), &ph_a, Path::new("/a")));
        assert_ne!(a, tier2("t1", &raw, &Env::new(), &ph_a, Path::new("/a")));
    }

    #[test]
    fn parses_env_dep_names() {
        let d = "x.rlib: a.rs\n\na.rs:\n\n# env-dep:OUT_DIR=/t/out\n# env-dep:CARGO_PKG_VERSION=1\n# env-dep:NO_VALUE\n";
        assert_eq!(
            env_dep_names(d),
            vec!["CARGO_PKG_VERSION", "NO_VALUE", "OUT_DIR"]
        );
    }
}

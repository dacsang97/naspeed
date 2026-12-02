//! Hit / miss flow for one cacheable rustc invocation.
//!
//! Hit: clone every stored output into `--out-dir`, rewrite the `.d` file,
//! replay rustc's stdout/stderr, exit 0. No rustc, no slot.
//! Miss: hold the key lock, run rustc with stdout/stderr teed line by line
//! (cargo must see the rmeta artifact notification immediately to keep
//! pipelining), then store the outputs.
//!
//! Every failure before rustc starts returns `None` so the caller passes
//! through; failures after rustc ran only cost the cache entry.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use filetime::FileTime;
use tracing::{debug, info, warn};

use super::baked_paths;
use super::build_script_run;
use super::cache_key::{self, FsContents, KeyContext};
use super::cacheability::{self, Cacheable, SourceKind, UnitKind};
use super::check_mode::{self, CheckMode, Verdict};
use super::executable;
use super::extern_identity;
use super::key_inputs::{self, KeyField, KeyRecord};
use super::link_inputs::{self, LinkScope};
use super::rustc_args::{self, RustcInvocation};
use super::toolchain_fingerprint;
use super::{Env, StderrMode, current_env, exit_code, render_rustc_stderr_line};
use crate::config::{CowMode, Settings, cargo_home};
use crate::engine::rust;
use crate::jobserver;
use crate::remote::peer_client::PeerClient;
use crate::store::path_placeholders::Placeholders;
use crate::store::usage_log::Record;
use crate::store::{
    DepInfoFile, ENTRY_VERSION, Entry, Manifest, OutputFile, Store, cow_copy, now_secs, volume_root,
};

/// Prefixes local crates' artifacts carry instead of real paths.
pub const REMAP_WORKSPACE: &str = "/naspeed/workspace";
pub const REMAP_TARGET: &str = "/naspeed/target";

struct Job<'a> {
    settings: &'a Settings,
    program: &'a Path,
    /// Cargo's arguments, plus the remap flags naspeed adds for local crates.
    args: &'a [OsString],
    cwd: std::path::PathBuf,
    env: Env,
    cacheable: Cacheable,
    store: Store,
    placeholders: Placeholders,
    tier1: String,
    /// Lazily computed fields `tier1` hashed, populated only on a miss.
    tier1_fields: std::cell::OnceCell<Vec<KeyField>>,
    toolchain: toolchain_fingerprint::Toolchain,
    /// `key_inputs::unit_id` of this crate output, checkout-independent.
    unit: String,
    /// `NASPEED_CHECK` and the expanded rustc args it recompiles with.
    check: Option<(CheckMode, Vec<OsString>)>,
    /// Expanded rustc args for an incremental warm-up after a hit
    /// (workspace crates compiled with `-C incremental` only).
    warm_args: Option<Vec<OsString>>,
    rust_action_cache: bool,
    crate_name: &'a str,
    explicit_process_env: bool,
    stderr_mode: StderrMode,
}

pub fn run(settings: &Settings, program: &Path, args: &[OsString]) -> Option<i32> {
    let cwd = std::env::current_dir().ok()?;
    let env = current_env();
    run_in(settings, program, args, cwd, env, false, StderrMode::Raw)
}

pub(crate) fn run_in(
    settings: &Settings,
    program: &Path,
    args: &[OsString],
    cwd: std::path::PathBuf,
    env: Env,
    explicit_process_env: bool,
    stderr_mode: StderrMode,
) -> Option<i32> {
    if !cacheability::is_rustc_program(program) {
        return None;
    }
    let cargo_home = env
        .get("CARGO_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(cargo_home);
    let mut expanded = rustc_args::expand_response_files(args, &cwd).ok()?;
    let inv = rustc_args::parse(&expanded);
    let cacheable = match cacheability::check(
        program,
        &inv,
        &cwd,
        &env,
        &cargo_home,
        cacheability::Allow {
            local: settings.workspace_cache,
            executables: settings.executable_cache,
        },
    ) {
        Ok(c) => c,
        Err(reason) => {
            debug!(crate_name = ?inv.crate_name, %reason, "passthrough");
            return None;
        }
    };
    // Local crates: keep the checkout path out of the artifacts so other
    // worktrees can share them (debuggers see the remapped prefixes).
    let local = cacheable.source_kind == SourceKind::Local;
    let mut remapped;
    // A remap the user (or `ns release`, for CARGO_HOME) already set is kept;
    // ours is skipped only when one covers the crate's own sources.
    let (run_args, inv) = if local && !remaps_path(&inv, &cacheable.source_root) {
        let extra = workspace_remap_args(&cacheable.source_root, &cacheable.profile_dir);
        remapped = args.to_vec();
        remapped.extend(extra.iter().cloned());
        expanded.extend(extra);
        let inv = rustc_args::parse(&expanded);
        (remapped.as_slice(), inv)
    } else {
        (args, inv)
    };
    let Some(store_root) = volume_root::store_for(&cacheable.out_dir, &settings.stores) else {
        debug!(out_dir = %cacheable.out_dir.display(), "no store on this volume");
        return None;
    };
    let store = Store::open(&store_root, settings.cow_mode)
        .inspect_err(|e| warn!("open store: {e:#}"))
        .ok()?;
    let _shared = store.shared_lock().ok()?;

    let toolchain = toolchain_fingerprint::resolve(program, &cwd, &env, &store.memo_dir())
        .inspect_err(|e| warn!("toolchain: {e:#}"))
        .ok()?;
    // An executable's key needs the link command rustc prints to a file;
    // a compiler without `--print KIND=PATH` links as if naspeed were absent.
    if cacheable.kind == UnitKind::Executable
        && !link_inputs::supports_print_to_path(&toolchain.version_verbose)
    {
        debug!(crate_name = ?inv.crate_name, "passthrough: rustc too old for --print link-args=PATH");
        return None;
    }
    let mut placeholders = Placeholders::new(&cacheable.profile_dir, &cargo_home);
    if local {
        placeholders = placeholders.with_workspace(&cacheable.source_root);
    }
    let memo = store.memo_dir();
    let tier1 = cache_key::tier1(
        &KeyContext {
            inv: &inv,
            cacheable: &cacheable,
            cwd: &cwd,
            env: &env,
            toolchain: &toolchain,
            placeholders: &placeholders,
        },
        &FsContents {
            memo_dir: Some(&memo),
            placeholders: Some(&placeholders),
        },
    )
    .inspect_err(|e| warn!("key: {e:#}"))
    .ok()?;

    store.append_usage(&Record::Target {
        profile_dir: cacheable.profile_dir.clone(),
    });
    // Cargo never removes stale `-<hash>` variants on its own. While it
    // works, a detached sweep+dedup reclaims them under the build lock;
    // throttled to once per INTERVAL per profile dir by the stamp.
    crate::commands::sweep_target::maybe_spawn(&cacheable.profile_dir);
    let warm_args = (local && inv.incremental && settings.warm_incremental).then(|| {
        if cacheable.kind == UnitKind::Executable {
            super::incremental_warm::strip_executable_link(&expanded)
        } else {
            expanded.clone()
        }
    });
    let check = CheckMode::from_env().map(|mode| (mode, expanded));
    let unit = key_inputs::unit_id(&[
        "rustc",
        &placeholders.encode(&cacheable.out_dir.to_string_lossy()),
        &cacheable.output_stem,
    ]);
    let rust_action_cache = settings.rust_action_cache
        && local
        && cacheable.kind == UnitKind::Library
        && inv.crate_types.iter().all(|t| t == "lib" || t == "rlib")
        && inv.emit_kinds().any(|k| k == "dep-info");
    let job = Job {
        settings,
        program,
        args: run_args,
        cwd,
        env,
        cacheable,
        store,
        placeholders,
        tier1,
        tier1_fields: std::cell::OnceCell::new(),
        toolchain,
        unit,
        check,
        warm_args,
        rust_action_cache,
        crate_name: inv.crate_name.as_deref().unwrap_or_default(),
        explicit_process_env,
        stderr_mode,
    };

    if let Some(code) = job.try_hit() {
        return Some(code);
    }
    // Waiting here holds no rustc slot: if another build is compiling the
    // same key we will most likely hit once it finishes. When the lock is
    // uncontended, skip the redundant second tier-2 hash pass.
    let (_key_lock, waited_on_lock) = match job.store.try_key_lock(&job.tier1) {
        Ok(Some(lock)) => (lock, false),
        Ok(None) => (job.store.key_lock(&job.tier1).ok()?, true),
        Err(_) => return None,
    };
    if waited_on_lock && let Some(code) = job.try_hit() {
        return Some(code);
    }
    if let Some(code) = job.try_peer() {
        return Some(code);
    }
    job.log_why_miss(&inv);
    Some(job.compile_and_store(&inv))
}

impl Job<'_> {
    /// Fetch the entry from a peer store into the local one, then restore it.
    fn try_peer(&self) -> Option<i32> {
        if self.rust_action_cache {
            return None;
        }
        let client = PeerClient::new(&self.store, self.settings)?;
        let fetched = client.fetch(&self.tier1, &|manifest| {
            cache_key::tier2(
                &self.tier1,
                &manifest.env_deps,
                &self.env,
                &self.placeholders,
                &self.cwd,
            )
        });
        match fetched {
            Ok(key) => key.and_then(|_| self.try_hit()),
            Err(e) => Some(crate::remote::peer_client::fail_required(&e)),
        }
    }

    fn try_hit(&self) -> Option<i32> {
        let manifest = if self.rust_action_cache {
            rust::read_manifest(&self.store, &self.tier1)?
        } else {
            self.store.read_manifest(&self.tier1)?
        };
        let restore_started = Instant::now();
        let (key, entry) = manifest.all_env_deps().find_map(|deps| {
            let key = cache_key::tier2(
                &self.tier1,
                deps,
                &self.env,
                &self.placeholders,
                &self.cwd,
            );
            let entry = if self.rust_action_cache {
                rust::read(
                    &self.store,
                    &self.tier1,
                    &key,
                    &self.cacheable.output_stem,
                    self.crate_name,
                )?
            } else {
                self.store.read_entry(&key)?
            };
            Some((key, entry))
        })?;
        match self.restore(&entry.outputs, entry.dep_info.as_ref(), false) {
            Ok(()) => {}
            Err(e) => {
                warn!(crate_name = %entry.crate_name, "restore failed, recompiling: {e:#}");
                if !self.rust_action_cache && e.downcast_ref::<CorruptObject>().is_some() {
                    self.store.remove_entry(&key);
                }
                return None;
            }
        }
        self.install_build_script_launcher(&entry);
        replay(&entry, &self.placeholders, self.stderr_mode);
        if !self.explicit_process_env
            && let Some(args) = &self.warm_args
        {
            super::incremental_warm::spawn(self.program, args);
        }
        let restore_ms = restore_started.elapsed().as_millis() as u64;
        self.store.append_usage(&Record::Hit {
            key: key.clone(),
            saved_ms: entry.compile_ms.saturating_sub(restore_ms),
        });
        info!(crate_name = %entry.crate_name, "hit");
        Some(self.check_hit(&entry, &key))
    }

    /// Check mode: recompile a sampled hit into a throwaway dir and compare
    /// (see `check_mode`). Returns the exit code for cargo: 0, or 1 for a
    /// mismatch under `NASPEED_CHECK=fail`.
    fn check_hit(&self, entry: &Entry, key: &str) -> i32 {
        let Some((mode, args)) = &self.check else {
            return 0;
        };
        if !mode.sampled(key) {
            return 0;
        }
        let ctx = check_mode::CheckContext {
            settings: self.settings,
            store: &self.store,
            program: self.program,
            args,
            profile_dir: &self.cacheable.profile_dir,
            workspace: (self.cacheable.source_kind == SourceKind::Local)
                .then_some(self.cacheable.source_root.as_path()),
            out_dir: &self.cacheable.out_dir,
            executable: (self.cacheable.kind == UnitKind::Executable).then(|| {
                (
                    crate::platform::exe_name(&self.cacheable.output_stem),
                    self.cacheable.output_stem.as_str(),
                )
            }),
        };
        let crate_name = &entry.crate_name;
        match check_mode::verify(&ctx, &entry.outputs) {
            Ok(Verdict::Same { compared }) => {
                info!(%crate_name, %key, compared, "check: identical to a fresh compile");
            }
            Ok(Verdict::Skipped(why)) => {
                info!(%crate_name, %key, why, "check: skipped");
            }
            Ok(Verdict::PathDependent { files }) => {
                info!(%crate_name, %key, ?files, "check: differs only in outputs that embed a local path");
            }
            Ok(Verdict::Inconclusive { files }) => {
                info!(%crate_name, %key, ?files, "check: inconclusive (incremental session names differ in length)");
            }
            Ok(Verdict::Mismatch { files }) => {
                warn!(%crate_name, %key, ?files, "check: MISMATCH with a fresh compile");
                eprintln!(
                    "naspeed check: cached {crate_name} (key {key}) differs from a fresh compile: {}",
                    files.join(", ")
                );
                if mode.fail {
                    return 1;
                }
            }
            Err(e) => warn!(%crate_name, %key, "check: not verified: {e:#}"),
        }
        0
    }

    /// Raw paths that make this crate's outputs checkout-specific.
    fn baked_scope(&self) -> baked_paths::BakedScope<'_> {
        baked_paths::BakedScope {
            ph: &self.placeholders,
            profile_dir: &self.cacheable.profile_dir,
            checkout: (self.cacheable.source_kind == SourceKind::Local)
                .then_some(self.cacheable.source_root.as_path()),
        }
    }

    fn get_tier1_fields(&self, inv: &RustcInvocation) -> &[KeyField] {
        self.tier1_fields
            .get_or_init(|| {
                let memo = self.store.memo_dir();
                cache_key::tier1_traced(
                    &KeyContext {
                        inv,
                        cacheable: &self.cacheable,
                        cwd: &self.cwd,
                        env: &self.env,
                        toolchain: &self.toolchain,
                        placeholders: &self.placeholders,
                    },
                    &FsContents {
                        memo_dir: Some(&memo),
                        placeholders: Some(&self.placeholders),
                    },
                )
                .map(|(_, fields)| fields)
                .unwrap_or_default()
            })
            .as_slice()
    }

    /// At info level, name the key inputs that changed since this unit was
    /// last stored (nothing is computed when info logging is off).
    fn log_why_miss(&self, inv: &RustcInvocation) {
        if !tracing::enabled!(tracing::Level::INFO) {
            return;
        }
        key_inputs::log_miss(
            &self.store,
            &self.unit,
            self.crate_name,
            &self.tier1,
            self.get_tier1_fields(inv),
            || {
                let deps = self
                    .store
                    .read_manifest(&self.tier1)
                    .map(|m| m.env_deps)
                    .unwrap_or_default();
                cache_key::tier2_traced(
                    &self.tier1,
                    &deps,
                    &self.env,
                    &self.placeholders,
                    &self.cwd,
                )
                .1
            },
        );
    }

    fn restore(
        &self,
        outputs: &[OutputFile],
        dep_info: Option<&DepInfoFile>,
        link_finished_libraries_only: bool,
    ) -> Result<()> {
        let out_dir = &self.cacheable.out_dir;
        let pid = std::process::id();
        let mut staged = Vec::with_capacity(outputs.len() + 1);
        let result = (|| -> Result<()> {
            for (i, o) in outputs.iter().enumerate() {
                let finished_library = is_finished_rust_library(&o.name);
                if link_finished_libraries_only && !finished_library {
                    continue;
                }
                let object = self.store.object_path(&o.object);
                if !self.rust_action_cache
                    && !std::fs::metadata(&object).is_ok_and(|m| m.len() == o.size)
                {
                    return Err(CorruptObject(o.object.clone()).into());
                }
                let mode = if self.settings.cow_mode == CowMode::Hardlink
                    && ((self.rust_action_cache && !finished_library)
                        || self.cacheable.kind == UnitKind::Executable)
                {
                    // Scratch object files may be opened for writing by
                    // rustc on the next build, and the next link rewrites
                    // an executable's files in place. Only final library
                    // files are aliases.
                    CowMode::Auto
                } else {
                    self.settings.cow_mode
                };
                // Bundle files (`app.dSYM/…`) are staged flat, then moved
                // into their dirs.
                let tmp = if o.name.contains('/') {
                    out_dir.join(format!(".naspeed-{pid}-n{i}"))
                } else {
                    out_dir.join(format!(".naspeed-{pid}-{}", o.name))
                };
                let _ = std::fs::remove_file(&tmp);
                let method = cow_copy::clone_or_copy(&object, &tmp, mode)
                    .with_context(|| format!("restore {}", o.name))?;
                staged.push((tmp.clone(), out_dir.join(&o.name)));
                if method != cow_copy::Method::Hardlink {
                    // Clones keep the object's read-only mode; rustc must be
                    // able to overwrite these files on a later rebuild.
                    crate::platform::set_mode(&tmp, o.mode | 0o200)?;
                    filetime::set_file_mtime(&tmp, FileTime::now())?;
                    if is_extern_stampable(&o.name) {
                        let _ = extern_identity::stamp(&tmp, &o.object);
                    }
                    let _ = extern_identity::mark_placed(&tmp);
                }
            }
            if let Some(dep) = dep_info {
                let tmp = out_dir.join(format!(".naspeed-{pid}-{}", dep.name));
                std::fs::write(&tmp, self.placeholders.decode_dep_info(&dep.text))?;
                let _ = extern_identity::mark_placed(&tmp);
                staged.push((tmp, out_dir.join(&dep.name)));
            }
            for (tmp, dst) in &staged {
                if let Some(parent) = dst.parent()
                    && parent != out_dir
                {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("create {}", parent.display()))?;
                }
                std::fs::rename(tmp, dst)
                    .with_context(|| format!("rename into {}", dst.display()))?;
            }
            Ok(())
        })();
        if result.is_err() {
            for (tmp, _) in &staged {
                let _ = std::fs::remove_file(tmp);
            }
        }
        result
    }

    #[cfg(unix)]
    fn detach_library_aliases(&self) -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let stem = &self.cacheable.output_stem;
        let candidates = [
            format!("lib{stem}.rlib"),
            format!("lib{stem}.rmeta"),
            format!("lib{stem}.dylib"),
            format!("lib{stem}.so"),
            format!("{stem}.dll"),
            crate::platform::exe_name(stem),
        ];
        for name in candidates {
            let path = self.cacheable.out_dir.join(name);
            if std::fs::symlink_metadata(&path)
                .is_ok_and(|m| m.is_file() && (m.nlink() > 1 || m.permissions().readonly()))
            {
                // rustc requires writable output paths even when it would
                // replace the inode. Unlink our name, not the CAS's bytes.
                std::fs::remove_file(&path)
                    .with_context(|| format!("detach shared Rust output {}", path.display()))?;
            }
        }
        Ok(())
    }

    fn compile_and_store(&self, inv: &RustcInvocation) -> i32 {
        #[cfg(unix)]
        if self.settings.cow_mode == CowMode::Hardlink
            && let Err(e) = self.detach_library_aliases()
        {
            eprintln!("naspeed: {e:#}");
            return 1;
        }
        // An executable's link also prints the linker command line, which
        // says what the link read (see `link_inputs`).
        let printed = (self.cacheable.kind == UnitKind::Executable)
            .then(|| TempFile(self.store.tmp_path("link-args")));
        let mut run_args = self.args.to_vec();
        if let Some(printed) = &printed {
            run_args.extend(link_inputs::print_args(&printed.0));
        }
        let started = SystemTime::now();
        let permit = jobserver::acquire(self.settings, self.args);
        debug!("rustc start");
        let rustc_started = Instant::now();
        let output = if self.explicit_process_env {
            run_teed_in(
                self.program,
                &run_args,
                &self.cwd,
                &self.env,
                Some(&permit),
                self.stderr_mode,
            )
        } else {
            run_teed_permitted(self.program, &run_args, &[], Some(&permit))
        };
        let compile_ms = rustc_started.elapsed().as_millis() as u64;
        debug!("rustc end");
        drop(permit);
        let output = match output {
            Ok(output) => output,
            Err(e) => {
                eprintln!("naspeed: failed to run {}: {e:#}", self.program.display());
                return 1;
            }
        };
        let code = exit_code(output.status);
        if code != 0 {
            return code;
        }
        let printed = printed.as_ref().map(|p| p.0.as_path());
        match self.store_outputs(inv, &output, started, compile_ms, printed) {
            Ok(key) => {
                info!(crate_name = ?inv.crate_name, %key, "miss stored");
                if self.cacheable.kind == UnitKind::BuildScript
                    && let Some(entry) = self.store.read_entry(&key)
                {
                    self.install_build_script_launcher(&entry);
                }
            }
            Err(e) => warn!(crate_name = ?inv.crate_name, "not stored: {e:#}"),
        }
        // Also after a refused store: a full volume is when gc matters most.
        crate::gc::auto::maybe_spawn(&self.store.root, self.settings.min_free_disk_pct);
        code
    }

    /// For a build script, put naspeed's launcher where cargo expects the
    /// binary so the script's run can be cached too (see `build_script_run`).
    fn install_build_script_launcher(&self, entry: &Entry) {
        // The launcher is a shell script standing in for the binary; Windows
        // runs build scripts as `.exe` only, so their runs are not cached
        // there (their compilation still is).
        if cfg!(windows)
            || self.cacheable.kind != UnitKind::BuildScript
            || !self.settings.build_script_cache
        {
            return;
        }
        let stem = &self.cacheable.output_stem;
        let Some(binary) = entry.outputs.iter().find(|o| o.name == *stem) else {
            return;
        };
        if let Err(e) =
            build_script_run::install_launcher(&self.cacheable.out_dir.join(stem), &binary.object)
        {
            warn!(%stem, "launcher not installed: {e:#}");
        }
    }

    fn store_outputs(
        &self,
        inv: &RustcInvocation,
        output: &TeedOutput,
        started: SystemTime,
        compile_ms: u64,
        printed_link: Option<&Path>,
    ) -> Result<String> {
        let (Some(stdout), Some(stderr)) = (&output.stdout, &output.stderr) else {
            bail!("rustc output is not UTF-8");
        };
        let out_dir = &self.cacheable.out_dir;
        let stem = &self.cacheable.output_stem;
        let (plain, lib) = (format!("{stem}."), format!("lib{stem}."));
        let dep_name = format!("{stem}.d");
        // Files written by this rustc only; older same-stem files are stale.
        let since = started - Duration::from_secs(1);

        // Outputs are ingested only after every check below passed, so a
        // refused store never leaves unreferenced objects behind.
        let mut pending = Vec::new();
        let mut dep_info = None;
        let mut env_deps = Vec::new();
        let mut stamped = Vec::new();
        let emit_link = inv.emit_kinds().any(|k| k == "link");
        let emit_meta = inv.emit_kinds().any(|k| k == "metadata");
        let mut names: Vec<_> = std::fs::read_dir(out_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            // A build script's binary is exactly `<stem>` (`<stem>.exe` on
            // Windows, which the `<stem>.` prefix already covers).
            .filter(|n| {
                !n.ends_with(".naspeed-real")
                    && !n.starts_with(".naspeed-")
                    && (n.starts_with(&plain) || n.starts_with(&lib) || n == stem)
            })
            .collect();
        names.sort();
        for name in names {
            let path = out_dir.join(&name);
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.is_dir() && name.ends_with(".dSYM") {
                if emit_link {
                    executable::collect_bundle(out_dir, &name, since, &mut pending)?;
                }
                continue;
            }
            if !meta.file_type().is_file() {
                bail!("unexpected non-file output {name}");
            }
            if meta.modified()? < since {
                continue;
            }
            if name == dep_name {
                let raw = std::fs::read_to_string(&path)?;
                env_deps = cache_key::env_dep_names(&raw);
                if self.cacheable.source_kind == SourceKind::Local {
                    env_deps.extend(cache_key::dep_info_files(&raw).into_iter().map(|f| {
                        format!("{}{}", cache_key::FILE_DEP, self.placeholders.encode(&f))
                    }));
                }
                dep_info = Some(DepInfoFile {
                    name,
                    text: self.placeholders.encode(&raw),
                });
            } else {
                // Guard against ingesting stale sibling artifacts left by an
                // earlier emit kind within the 1s mtime window (e.g. an `.rlib`
                // from `cargo build` when this call is `cargo check`).
                if name.ends_with(".rmeta") && !emit_meta {
                    continue;
                }
                if (name.ends_with(".rlib")
                    || name.ends_with(".dylib")
                    || name.ends_with(".so")
                    || name.ends_with(".dll")
                    || name == crate::platform::exe_name(stem))
                    && !emit_link
                {
                    continue;
                }
                pending.push((name, path, crate::platform::mode_of(&meta)));
            }
        }
        let has_main_output = match self.cacheable.kind {
            UnitKind::Library => pending.iter().any(|(name, _, _)| {
                name.ends_with(".rlib")
                    || name.ends_with(".rmeta")
                    || name.ends_with(".dylib")
                    || name.ends_with(".so")
                    || name.ends_with(".dll")
            }),
            UnitKind::BuildScript | UnitKind::Executable => pending
                .iter()
                .any(|(name, _, _)| *name == crate::platform::exe_name(stem)),
        };
        if !has_main_output {
            bail!("no main output found for {stem}");
        }
        if inv.emit_kinds().any(|k| k == "dep-info") && dep_info.is_none() {
            bail!("missing {dep_name}");
        }

        if self.cacheable.source_kind == SourceKind::Local
            && !env_deps.iter().any(|d| d.starts_with(cache_key::FILE_DEP))
        {
            // Without the list of files rustc read, the key would not cover
            // the sources at all.
            bail!("no source files in dep-info");
        }
        // A source edited while rustc ran: the output matches the old text
        // but the key would hash the new one, so the result is not stored.
        // Sub-second mtimes are compared with the start exactly, so a file
        // saved just before the build (`ns dev` builds 150 ms after a save)
        // is still stored; whole-second mtimes keep the 1 s slack.
        // Files under the profile dir (a build script's OUT_DIR) are always
        // fresh and nobody edits them by hand; their content is in the key.
        // Check that no local source was modified or deleted during the compile.
        let check_sources_fresh = |deps: &[String]| -> Result<()> {
            for dep in deps {
                if let Some(path) = dep.strip_prefix(cache_key::FILE_DEP) {
                    if path.starts_with(crate::store::path_placeholders::PROFILE_TOKEN) {
                        continue;
                    }
                    let path = self.cwd.join(self.placeholders.decode(path));
                    let mtime = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .with_context(|| format!("{} disappeared during the compile", path.display()))?;
                    if edited_during(mtime, started) {
                        bail!("{} changed during the compile", path.display());
                    }
                }
            }
            Ok(())
        };
        check_sources_fresh(&env_deps)?;
        let mut prehashed = std::collections::HashMap::new();
        if self.cacheable.kind == UnitKind::Executable {
            let incremental_dir = inv
                .tokens
                .iter()
                .filter(|t| t.flag == "-C")
                .find_map(|t| t.value.as_deref()?.to_str()?.strip_prefix("incremental="))
                .map(|d| self.cwd.join(d));
            let link = executable::read_link(
                printed_link.context("no printed link command")?,
                &LinkScope {
                    cwd: &self.cwd,
                    out_dir,
                    stem,
                    incremental_dir: incremental_dir.as_deref(),
                    sysroot: &self.toolchain.sysroot,
                },
                &self.placeholders,
            )?;
            executable::add_own_objects(&mut pending, out_dir, link.own_objects)?;
            executable::check_size(&pending, self.settings.executable_cache_max_entry_mb)?;
            let binary = out_dir.join(crate::platform::exe_name(stem));
            prehashed = baked_paths::key_baked_paths_with_hashes(
                &mut env_deps,
                &[binary.as_path()],
                &self.env,
                &self.baked_scope(),
            )?;
            env_deps.extend(link.deps);
        } else if self.cacheable.source_kind == SourceKind::Local {
            check_workspace_entry_size(&pending, self.settings.workspace_cache_max_entry_mb)?;
            if self.cacheable.kind == UnitKind::Library {
                // Prefer non-.rmeta library outputs when present (rlib / proc-macro
                // carries everything rustc wrote); fall back to .rmeta on `cargo check`.
                let mut libraries: Vec<&Path> = pending
                    .iter()
                    .filter(|(name, ..)| !name.ends_with(".rmeta"))
                    .map(|(_, path, _)| path.as_path())
                    .collect();
                if libraries.is_empty() {
                    libraries = pending.iter().map(|(_, path, _)| path.as_path()).collect();
                }
                prehashed = baked_paths::key_baked_paths_with_hashes(
                    &mut env_deps,
                    &libraries,
                    &self.env,
                    &self.baked_scope(),
                )?;
            }
        }
        // Compute tier-2 key before ingesting large outputs and re-check source
        // freshness afterwards to close the TOCTOU window where a source edit
        // lands between compile end and hashing.
        let (key, tier2_fields) = cache_key::tier2_traced(
            &self.tier1,
            &env_deps,
            &self.env,
            &self.placeholders,
            &self.cwd,
        );
        check_sources_fresh(&env_deps)?;
        self.store.ensure_room(self.settings.min_free_disk_pct)?;
        let mut outputs = Vec::new();
        for (name, path, mode) in pending {
            let pre = prehashed.remove(&path);
            let (object, size) =
                self.store
                    .ingest_object_prehashed(&path, pre, self.rust_action_cache)?;
            if self.settings.cow_mode != CowMode::Hardlink && is_extern_stampable(&name) {
                stamped.push((path, object.clone()));
            }
            outputs.push(OutputFile {
                name,
                object,
                size,
                mode,
            });
        }
        let entry = Entry {
            version: ENTRY_VERSION,
            key: key.clone(),
            tier1: self.tier1.clone(),
            crate_name: inv.crate_name.clone().unwrap_or_default(),
            outputs,
            dep_info,
            stdout: self.placeholders.encode(stdout),
            stderr: self.placeholders.encode(stderr),
            created: now_secs(),
            texts: Vec::new(),
            symlinks: Vec::new(),
            dirs: Vec::new(),
            compile_ms,
        };
        let manifest = Manifest::new(env_deps);
        if self.rust_action_cache {
            rust::publish(&self.store, &entry, &manifest)?;
            if self.settings.cow_mode == CowMode::Hardlink {
                // Rustc has exited. Replace its private output names with
                // read-only aliases; readers that already opened rmeta keep
                // their old inode until they finish. Never chmod an alias.
                for o in entry
                    .outputs
                    .iter()
                    .filter(|o| is_finished_rust_library(&o.name))
                {
                    let _ = extern_identity::stamp(&self.store.object_path(&o.object), &o.object);
                }
                if let Err(e) = self.restore(&entry.outputs, None, true) {
                    warn!("could not hardlink compiled action outputs: {e:#}");
                }
            }
        } else {
            // Write entry before manifest so a failed entry write never leaves
            // a manifest pointing to a missing entry.
            self.store.write_entry(&entry)?;
            self.store.write_manifest(&self.tier1, &manifest)?;
        }
        for (path, object) in &stamped {
            let _ = extern_identity::stamp(path, object);
        }
        if self.cacheable.kind == UnitKind::Executable {
            executable::drop_replaced(&self.store, &self.unit, &key);
        }
        key_inputs::write(
            &self.store,
            &KeyRecord {
                version: key_inputs::RECORD_VERSION,
                key: key.clone(),
                tier1: self.tier1.clone(),
                crate_name: entry.crate_name.clone(),
                unit: self.unit.clone(),
                created: entry.created,
                tier1_fields: self.get_tier1_fields(inv).to_vec(),
                tier2_fields,
            },
        );
        self.store.append_usage(&Record::Miss {
            key: key.clone(),
            crate_name: entry.crate_name.clone(),
            size: entry.size(),
            compile_ms,
        });
        Ok(key)
    }
}

/// The `--remap-path-prefix` pair added to workspace crates so their
/// artifacts (and keys) do not depend on the checkout or target path.
pub(crate) fn workspace_remap_args(source_root: &Path, profile_dir: &Path) -> Vec<OsString> {
    let mut out = Vec::with_capacity(4);
    for (from, to) in [(source_root, REMAP_WORKSPACE), (profile_dir, REMAP_TARGET)] {
        out.push("--remap-path-prefix".into());
        out.push(format!("{}={to}", from.display()).into());
    }
    out
}

fn is_finished_rust_library(name: &str) -> bool {
    name.ends_with(".rlib") || name.ends_with(".rmeta")
}

/// Only files that can later be passed as `--extern` or `link:` inputs need
/// the `user.naspeed.id` xattr stamp (skipping `.rcgu.o`, `.dSYM/*`, etc.).
fn is_extern_stampable(name: &str) -> bool {
    name.ends_with(".rlib")
        || name.ends_with(".rmeta")
        || name.ends_with(".dylib")
        || name.ends_with(".so")
        || name.ends_with(".dll")
        || name.ends_with(".a")
}

/// True when one of the invocation's `--remap-path-prefix` rules already covers
/// `dir` (i.e. `from` is `dir` or an ancestor of `dir`).
fn remaps_path(inv: &RustcInvocation, dir: &Path) -> bool {
    inv.tokens
        .iter()
        .filter(|t| t.flag == "--remap-path-prefix")
        .filter_map(|t| {
            t.value
                .as_ref()?
                .to_str()?
                .split_once('=')
                .map(|(from, _)| from.to_owned())
        })
        .any(|from| dir.starts_with(Path::new(&from)))
}

/// True when an input with mtime `t` may have changed after a compile that
/// started at `started` began.
fn edited_during(t: SystemTime, started: SystemTime) -> bool {
    let whole_seconds = t
        .duration_since(std::time::UNIX_EPOCH)
        .is_ok_and(|d| d.subsec_nanos() == 0);
    if whole_seconds {
        t >= started - Duration::from_secs(1)
    } else {
        t >= started
    }
}

/// Refuse a workspace crate whose outputs total more than `max_mb` MiB
/// (0: no limit). Such a crate is usually a big binary or rlib rebuilt on
/// every save: storing it pins about its size per save until gc, and the
/// hash pass rereads all of it, for entries that almost never hit again.
fn check_workspace_entry_size(
    pending: &[(String, std::path::PathBuf, u32)],
    max_mb: u64,
) -> Result<()> {
    if max_mb == 0 {
        return Ok(());
    }
    let total: u64 = pending
        .iter()
        .filter_map(|(_, path, _)| std::fs::metadata(path).ok())
        .map(|m| m.len())
        .sum();
    let limit = max_mb.saturating_mul(1024 * 1024);
    if total > limit {
        bail!(
            "outputs are {} MiB, above workspace_cache_max_entry_mb = {max_mb}",
            total / (1024 * 1024)
        );
    }
    Ok(())
}

/// A file removed when dropped (the printed link command).
struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Debug)]
struct CorruptObject(String);

impl std::fmt::Display for CorruptObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object {} missing or truncated", self.0)
    }
}

impl std::error::Error for CorruptObject {}

fn replay(entry: &Entry, ph: &Placeholders, stderr_mode: StderrMode) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(ph.decode(&entry.stdout).as_bytes());
    let _ = out.flush();
    let mut err = std::io::stderr().lock();
    for line in entry.stderr.split_inclusive('\n') {
        let decoded = if line.starts_with('{') {
            ph.decode_json(line)
        } else {
            ph.decode(line)
        };
        match stderr_mode {
            StderrMode::Raw => {
                let _ = err.write_all(decoded.as_bytes());
            }
            StderrMode::RenderRustcJson => {
                if let Some(rendered) = render_rustc_stderr_line(&decoded) {
                    let _ = err.write_all(rendered.as_bytes());
                }
            }
        }
    }
    let _ = err.flush();
}

pub(crate) struct TeedOutput {
    pub status: std::process::ExitStatus,
    /// `None` when the stream was not valid UTF-8 (then nothing is stored).
    pub stdout: Option<String>,
    pub stderr: Option<String>,
}

fn tee<R: Read + Send + 'static, W: Write>(src: R, mut dst: W) -> Vec<u8> {
    let mut reader = BufReader::new(src);
    let mut all = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let _ = dst.write_all(&line);
                let _ = dst.flush();
                all.extend_from_slice(&line);
            }
        }
    }
    all
}

fn tee_stderr<R: Read + Send + 'static>(src: R, mode: StderrMode) -> Vec<u8> {
    let mut reader = BufReader::new(src);
    let mut all = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                match mode {
                    StderrMode::Raw => {
                        let mut dst = std::io::stderr().lock();
                        let _ = dst.write_all(&line);
                        let _ = dst.flush();
                    }
                    StderrMode::RenderRustcJson => {
                        let text = String::from_utf8_lossy(&line);
                        if let Some(rendered) = render_rustc_stderr_line(&text) {
                            let mut dst = std::io::stderr().lock();
                            let _ = dst.write_all(rendered.as_bytes());
                            let _ = dst.flush();
                        }
                    }
                }
                all.extend_from_slice(&line);
            }
        }
    }
    all
}

/// Run a program, forwarding each stdout/stderr line as soon as it is written.
pub(crate) fn run_teed(program: &Path, args: &[OsString]) -> Result<TeedOutput> {
    run_teed_env(program, args, &[])
}

/// `run_teed` with extra environment variables for the child.
pub(crate) fn run_teed_env(
    program: &Path,
    args: &[OsString],
    envs: &[(OsString, OsString)],
) -> Result<TeedOutput> {
    run_teed_permitted(program, args, envs, None)
}

/// `run_teed_env` for a rustc run under a permit, which learns the child's
/// pid while it runs and its peak memory once it exits.
pub(crate) fn run_teed_permitted(
    program: &Path,
    args: &[OsString],
    envs: &[(OsString, OsString)],
    permit: Option<&jobserver::RustcPermit>,
) -> Result<TeedOutput> {
    let mut cmd = Command::new(program);
    cmd.args(args).envs(envs.iter().map(|(k, v)| (k, v)));
    run_teed_command(program, cmd, permit, StderrMode::Raw)
}

/// Run a rustc command with explicit working directory and environment,
/// optionally rendering JSON diagnostics to human stderr while preserving
/// raw rustc stderr in `TeedOutput` for CAS storage.
pub(crate) fn run_teed_in(
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &Env,
    permit: Option<&jobserver::RustcPermit>,
    stderr_mode: StderrMode,
) -> Result<TeedOutput> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd).env_clear().envs(env);
    run_teed_command(program, cmd, permit, stderr_mode)
}

fn run_teed_command(
    program: &Path,
    mut cmd: Command,
    permit: Option<&jobserver::RustcPermit>,
    stderr_mode: StderrMode,
) -> Result<TeedOutput> {
    let mut child = cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {}", program.display()))?;
    let stdout = child.stdout.take().context("stdout")?;
    let stderr = child.stderr.take().context("stderr")?;
    let out_thread = std::thread::spawn(move || tee(stdout, std::io::stdout()));
    let err_thread = std::thread::spawn(move || tee_stderr(stderr, stderr_mode));
    if let Some(p) = permit {
        p.started(child.id());
    }
    let status = child.wait()?;
    if let Some(p) = permit {
        p.finished(&child);
    }
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok(TeedOutput {
        status,
        stdout: String::from_utf8(stdout).ok(),
        stderr: String::from_utf8(stderr).ok(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_entry_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libbig-0123456789abcdef.rlib");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(3 * 1024 * 1024).unwrap();
        let pending = vec![("libbig-0123456789abcdef.rlib".to_string(), path, 0o644)];
        assert!(check_workspace_entry_size(&pending, 0).is_ok());
        assert!(check_workspace_entry_size(&pending, 3).is_ok());
        assert!(check_workspace_entry_size(&pending, 2).is_err());
    }

    #[test]
    fn edits_before_the_compile_are_not_too_new() {
        let started = SystemTime::UNIX_EPOCH + Duration::new(1_000, 500_000_000);
        // Saved 150 ms before the build started (ns dev): storable.
        assert!(!edited_during(
            started - Duration::from_millis(150),
            started
        ));
        assert!(edited_during(started + Duration::from_millis(1), started));
        // Whole-second mtimes (coarse filesystems) keep the 1 s slack.
        assert!(edited_during(
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            started
        ));
        assert!(!edited_during(
            SystemTime::UNIX_EPOCH + Duration::from_secs(998),
            started
        ));
    }
}

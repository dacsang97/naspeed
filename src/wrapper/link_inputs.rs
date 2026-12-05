//! What a link reads, for executables (`--crate-type bin` and `--test`
//! harnesses) that go through the store.
//!
//! A library's key covers its direct `--extern`s, its sources and its
//! build script's output. A link reads more than that:
//!
//! - every transitive rlib. rustc finds them through `-L dependency=` by the
//!   crate hashes the direct externs record, so a dependency two levels down
//!   whose code changed while its metadata did not (a comment that moves
//!   line numbers in a warmed incremental session) changes no direct extern;
//! - native libraries and files named in link arguments
//!   (`-Wl,-exported_symbols_list,<file>`, `-T<script>`);
//! - the linker, and on Apple targets the SDK it links against.
//!
//! The first two are files, keyed like a local crate's sources: the first
//! link of a tier-1 key runs with `--print link-args=<file>`, `link_files`
//! turns that command line into the files it names, and they are stored in
//! the tier-1 manifest as `link:<path>` (placeholder-encoded). Tier 2 hashes
//! their current content (`link_dep_content`). Which files a link reads is
//! a function of tier-1 inputs: the rlibs rustc loads are fixed by the
//! direct externs' content, and the arguments are in tier 1. Files under
//! the toolchain's sysroot are covered by the toolchain identity, and the
//! link's own objects (`<stem>.*` in the out dir, the incremental dir,
//! rustc's temp dir) are outputs, not inputs.
//!
//! The linker and SDK depend on machine state (`PATH`, `xcode-select`,
//! `DEVELOPER_DIR`) rather than on files a manifest could list, so `probe`
//! computes their identity on every lookup and tier 1 hashes it. It costs a
//! few short process runs per executable unit (about 50 ms on macOS).
//!
//! Not covered: a library that appears later in an earlier `-L` dir outside
//! the target dir (the linker would pick it; the manifest names the old
//! one), and the content of system dylibs (a binary records only their
//! install name). Search dirs inside the target dir are hashed whole in
//! tier 1, and the SDK identity covers the system libraries on macOS.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::Env;
use super::extern_identity;
use super::rustc_args::RustcInvocation;
use super::toolchain_fingerprint::resolve_program;
use crate::store::content_hash::hash_file;
use crate::store::path_placeholders::{
    CARGO_HOME_TOKEN, PROFILE_TOKEN, Placeholders, WORKSPACE_TOKEN,
};

/// Prefix of manifest entries that are files a link read.
pub const LINK_DEP: &str = "link:";

/// Environment variables the linker (not rustc) reads, keyed for
/// executables only so library keys stay as they are.
/// `MACOSX_DEPLOYMENT_TARGET`, `SDKROOT` and `ZERO_AR_DATE` are already
/// keyed for every crate.
pub const LINKER_ENV: &[&str] = &[
    "DEVELOPER_DIR",
    "LIBRARY_PATH",
    "LD_RUN_PATH",
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
    // Cargo turns this into `-C linker`; a rustc driven directly reads it.
    "RUSTC_LINKER",
];

/// A linker probe that hangs makes the unit uncacheable, not the build stuck.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Who links: a program found like rustc finds it, or the `rust-lld` the
/// toolchain ships (already covered by the toolchain identity).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Linker {
    Builtin,
    /// `link.exe`, found by rustc in the Visual Studio install. The printed
    /// link command names it, so `link_files` keys it in tier 2.
    Msvc,
    Program(PathBuf),
}

/// The target triple rustc builds for: `--target`, else the host.
pub fn target<'a>(inv: &'a RustcInvocation, version_verbose: &'a str) -> Option<&'a str> {
    inv.target.as_deref().or_else(|| {
        version_verbose
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .map(str::trim)
    })
}

/// The linker rustc runs for `inv`: the last `-C linker=`, else the
/// target's default (`cc` for the Unix-like targets cached here).
pub fn linker(inv: &RustcInvocation, target: &str) -> Linker {
    let explicit = inv
        .tokens
        .iter()
        .rev()
        .filter(|t| t.flag == "-C")
        .find_map(|t| t.value.as_deref()?.to_str()?.strip_prefix("linker="));
    match explicit {
        Some(program) => Linker::Program(PathBuf::from(program)),
        None if target.contains("emscripten") => Linker::Program("emcc".into()),
        None if target.starts_with("wasm") || target.contains("-none") => Linker::Builtin,
        None if target.ends_with("-msvc") => Linker::Msvc,
        None => Linker::Program("cc".into()),
    }
}

/// Everything `probe` needs to identify the link tools.
pub struct LinkerQuery<'a> {
    pub linker: &'a Linker,
    pub target: &'a str,
    pub cwd: &'a Path,
    pub env: &'a Env,
    /// Toolchain sysroot: rustc puts `<sysroot>/lib/rustlib/<host>/bin`
    /// first on the linker's `PATH` (`rust-lld`, `gcc-ld`).
    pub sysroot: &'a Path,
}

/// A memoised probe is trusted at most this long, even when every file it
/// watched is unchanged (a build session; bounds what an unwatched change
/// to the linker setup can cost).
const PROBE_MEMO_FOR: Duration = Duration::from_secs(3600);

/// Identity of the linker (and the SDK on Apple targets): the linker
/// executable's content, what it says for `--version`, the `ld` it drives
/// and that `ld`'s version, and the SDK's path and `SDKSettings.json`.
///
/// Probing runs 3-4 short processes, and every executable lookup (hits
/// included) needs the identity, so it is memoised under
/// `<memo>/linker-probes`: per linker, target, toolchain and the
/// environment the probes see, and reused while every file the probe
/// depended on (the linker, its `ld`, the SDK settings, the
/// `xcode-select` link) keeps its size, mtime and inode, for up to
/// `PROBE_MEMO_FOR`.
pub fn probe(q: &LinkerQuery, memo_dir: Option<&Path>) -> Result<String> {
    let Some(dir) = memo_dir else {
        return probe_uncached(q, None).map(|(id, _)| id);
    };
    let memo = dir.join("linker-probes").join(probe_memo_name(q));
    if let Some(id) = read_probe_memo(&memo) {
        return Ok(id);
    }
    let (id, watched) = probe_uncached(q, memo_dir)?;
    write_probe_memo(&memo, &id, &watched);
    Ok(id)
}

/// Memo file name: everything the probe's answer depends on besides the
/// watched files.
fn probe_memo_name(q: &LinkerQuery) -> String {
    let mut h = blake3::Hasher::new();
    let mut field = |name: &str, value: &[u8]| {
        h.update(name.as_bytes());
        h.update(&(value.len() as u64).to_le_bytes());
        h.update(value);
    };
    field("target", q.target.as_bytes());
    match q.linker {
        Linker::Builtin => field("linker", b"\0builtin"),
        Linker::Msvc => field("linker", b"\0msvc"),
        Linker::Program(p) => field("linker", p.as_os_str().as_encoded_bytes()),
    }
    field("cwd", q.cwd.as_os_str().as_encoded_bytes());
    field("sysroot", q.sysroot.as_os_str().as_encoded_bytes());
    for name in ["PATH", "SDKROOT"].iter().chain(LINKER_ENV) {
        field(name, q.env.get(*name).map_or(b"\0unset", |v| v.as_bytes()));
    }
    h.finalize().to_hex().to_string()
}

/// Size, mtime, inode (and link text for a symlink) of `path`.
fn file_stamp(path: &Path) -> String {
    let link = std::fs::read_link(path)
        .map(|t| t.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Ok(meta) = std::fs::metadata(path) else {
        return format!("missing {link}");
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0u64;
    format!("{}:{mtime}:{inode} {link}", meta.len())
}

/// `created <secs>`, one `watch <path>\t<stamp>` line per watched file,
/// `---`, then the identity.
fn read_probe_memo(memo: &Path) -> Option<String> {
    let text = std::fs::read_to_string(memo).ok()?;
    let (head, id) = text.split_once("\n---\n")?;
    let mut lines = head.lines();
    let created: u64 = lines.next()?.strip_prefix("created ")?.parse().ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    if now.saturating_sub(created) > PROBE_MEMO_FOR.as_secs() || created > now {
        return None;
    }
    for line in lines {
        let (path, stamp) = line.strip_prefix("watch ")?.split_once('\t')?;
        if file_stamp(Path::new(path)) != stamp {
            return None;
        }
    }
    Some(id.to_owned())
}

fn write_probe_memo(memo: &Path, id: &str, watched: &[PathBuf]) {
    let Some(parent) = memo.parent() else {
        return;
    };
    // A path that cannot be written on one line is not memoised.
    if watched
        .iter()
        .any(|p| p.to_string_lossy().contains(['\n', '\t']))
    {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut text = format!("created {now}\n");
    for path in watched {
        text.push_str(&format!("watch {}\t{}\n", path.display(), file_stamp(path)));
    }
    text.push_str("---\n");
    text.push_str(id);
    let _ = std::fs::create_dir_all(parent);
    let tmp = parent.join(format!(".tmp.{}.{}", std::process::id(), now));
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, memo).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// `probe` without the memo: the identity and the files it depended on.
fn probe_uncached(q: &LinkerQuery, memo_dir: Option<&Path>) -> Result<(String, Vec<PathBuf>)> {
    let mut parts = Vec::new();
    let mut watched = Vec::new();
    match q.linker {
        Linker::Builtin => parts.push("builtin rust-lld".to_owned()),
        Linker::Msvc => parts.push("msvc link.exe".to_owned()),
        Linker::Program(program) => {
            let env = probe_env(q);
            let resolved = resolve_program(program, q.cwd, &env)
                .filter(|p| p.is_file())
                .with_context(|| format!("linker {} not found", program.display()))?;
            watched.push(resolved.clone());
            parts.push(format!("content {}", memo_file_hash(&resolved, memo_dir)?));
            parts.push(format!(
                "version {}",
                run_probe(&resolved, &["--version"], q.cwd, &env)?
            ));
            let ld = run_probe(&resolved, &["-print-prog-name=ld"], q.cwd, &env)?;
            if let Some(ld_path) = ld
                .lines()
                .nth(1)
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .and_then(|l| resolve_program(Path::new(l), q.cwd, &env))
                .filter(|p| p.is_file())
            {
                watched.push(ld_path.clone());
                parts.push(format!(
                    "ld {} {}",
                    memo_file_hash(&ld_path, memo_dir)?,
                    run_probe(&ld_path, &["-v"], q.cwd, &env)?
                ));
            } else {
                parts.push(format!("ld {ld}"));
            }
        }
    }
    if let Some(sdk) = apple_sdk_name(q.target) {
        let (identity, settings) = sdk_identity(sdk, q)?;
        parts.push(identity);
        watched.push(settings);
    }
    // `/usr/bin/cc`, `ld` and `xcrun` on macOS are shims that run the
    // developer dir `xcode-select` points at.
    if cfg!(target_os = "macos") {
        watched.push(PathBuf::from("/var/db/xcode_select_link"));
    }
    Ok((parts.join("\n"), watched))
}

/// The environment rustc gives the linker: the build's, with the
/// toolchain's own tool dir first on `PATH`.
fn probe_env(q: &LinkerQuery) -> Env {
    let mut env = q.env.clone();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(q.sysroot.join("lib/rustlib"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path().join("bin"))
        .filter(|d| d.is_dir())
        .collect();
    dirs.sort();
    if let Some(path) = env.get("PATH") {
        dirs.extend(std::env::split_paths(path));
    }
    if let Ok(joined) = std::env::join_paths(dirs) {
        env.insert("PATH".into(), joined.to_string_lossy().into_owned());
    }
    env
}

/// `xcrun --sdk` name for an Apple target, `None` elsewhere.
fn apple_sdk_name(target: &str) -> Option<&'static str> {
    if !target.contains("-apple-") {
        return None;
    }
    let sim = target.ends_with("-sim") || target.starts_with("x86_64-apple-ios");
    Some(
        if target.contains("-darwin") || target.ends_with("-macabi") {
            "macosx"
        } else if target.contains("-ios") {
            if sim { "iphonesimulator" } else { "iphoneos" }
        } else if target.contains("-tvos") {
            if sim { "appletvsimulator" } else { "appletvos" }
        } else if target.contains("-watchos") {
            if sim { "watchsimulator" } else { "watchos" }
        } else if target.contains("-visionos") {
            if sim { "xrsimulator" } else { "xros" }
        } else {
            "macosx"
        },
    )
}

/// The SDK rustc links against: `SDKROOT` when it names a dir, else what
/// `xcrun` reports for the target's platform (rustc asks it the same way).
/// Also returns the `SDKSettings.json` path, which the probe memo watches.
fn sdk_identity(sdk: &str, q: &LinkerQuery) -> Result<(String, PathBuf)> {
    let root = match q.env.get("SDKROOT").map(PathBuf::from) {
        Some(root) if root.is_dir() => root,
        _ => {
            let out = run_probe(
                Path::new("xcrun"),
                &["--sdk", sdk, "--show-sdk-path"],
                q.cwd,
                q.env,
            )?;
            if !out.starts_with("status:0\n") {
                anyhow::bail!("xcrun failed for {sdk} SDK: {out}");
            }
            let path = out
                .lines()
                .nth(1)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .with_context(|| format!("xcrun found no {sdk} SDK: {out}"))?;
            PathBuf::from(path)
        }
    };
    let settings_path = root.join("SDKSettings.json");
    let settings = hash_file(&settings_path)
        .map(|h| h.to_hex().to_string())
        .unwrap_or_else(|_| "\0missing".into());
    Ok((format!("sdk {} {settings}", root.display()), settings_path))
}

/// `status:<code>` then stdout and stderr of a short probe run.
fn run_probe(program: &Path, args: &[&str], cwd: &Path, env: &Env) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("run {}", program.display()))?;
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        bail!("no pipes to {}", program.display());
    };
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{} {args:?} did not finish", program.display());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let out = out_reader.join().unwrap_or_default();
    let err = err_reader.join().unwrap_or_default();
    Ok(format!(
        "status:{}\n{}{}",
        status.code().map_or("signal".into(), |c| c.to_string()),
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    ))
}

/// blake3 of a tool's content, memoised by path plus size, mtime and inode
/// (compilers and linkers can be 100+ MB).
fn memo_file_hash(path: &Path, memo_dir: Option<&Path>) -> Result<String> {
    let real = crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&real).with_context(|| format!("stat {}", real.display()))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0u64;
    let stamp = format!("{}:{mtime}:{inode}", meta.len());
    let memo = memo_dir.map(|dir| {
        dir.join("linker-ids").join(
            blake3::hash(real.as_os_str().as_encoded_bytes())
                .to_hex()
                .as_str(),
        )
    });
    if let Some(memo) = &memo
        && let Ok(text) = std::fs::read_to_string(memo)
        && let Some((s, hash)) = text.split_once(' ')
        && s == stamp
    {
        return Ok(hash.trim().to_owned());
    }
    let hash = hash_file(&real)
        .with_context(|| format!("hash {}", real.display()))?
        .to_hex()
        .to_string();
    if let Some(memo) = memo
        && let Some(parent) = memo.parent()
    {
        let _ = std::fs::create_dir_all(parent);
        let tmp = parent.join(format!(".tmp.{}", std::process::id()));
        if std::fs::write(&tmp, format!("{stamp} {hash}")).is_ok() {
            let _ = std::fs::rename(&tmp, &memo);
        }
    }
    Ok(hash)
}

/// First rustc release whose `--print KIND=PATH` is stable (rust-lang/rust
/// #114183, Rust 1.74.0). Older compilers reject the argument, so their
/// links must not get it.
const PRINT_TO_PATH_SINCE: (u64, u64) = (1, 74);

/// Whether the rustc that printed `version_verbose` (`rustc -vV`) accepts
/// `print_args`. A pre-release (`1.74.0-nightly`, `-beta.N`) of the first
/// stable version may predate the stabilization, so it needs the next minor.
/// An unreadable version counts as too old.
pub fn supports_print_to_path(version_verbose: &str) -> bool {
    let Some(release) = version_verbose
        .lines()
        .find_map(|l| l.strip_prefix("release: "))
        .map(str::trim)
    else {
        return false;
    };
    let (numbers, pre_release) = match release.split_once('-') {
        Some((n, _)) => (n, true),
        None => (release, false),
    };
    let mut parts = numbers.split('.').map(str::parse::<u64>);
    let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
        return false;
    };
    let need = PRINT_TO_PATH_SINCE;
    (major, minor) > need || ((major, minor) == need && !pre_release)
}

/// The two arguments that make rustc write its linker command line to
/// `path` (`--print KIND=PATH`; see `supports_print_to_path`). They change
/// nothing rustc writes into the outputs.
pub fn print_args(path: &Path) -> [OsString; 2] {
    let mut value = OsString::from("link-args=");
    value.push(path);
    ["--print".into(), value]
}

/// `[program, args…]` from what `--print link-args` wrote: rustc prints the
/// command as `[env -u NAME…] [NAME="value"…] "program" "arg"…`, each word
/// in Rust's `Debug` string quoting. `None` if it cannot be read.
pub fn parse_command(text: &str) -> Option<Vec<String>> {
    let words = split_words(text.trim())?;
    let start = words.iter().position(|(_, quoted)| *quoted)?;
    Some(words.into_iter().skip(start).map(|(w, _)| w).collect())
}

/// Words separated by whitespace outside quotes, with quotes removed and
/// escapes decoded, each flagged when it was one quoted string.
fn split_words(text: &str) -> Option<Vec<(String, bool)>> {
    let mut words = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Some(words);
        }
        let mut word = String::new();
        let starts_quoted = chars.peek() == Some(&'"');
        let mut quoted_parts = 0;
        let mut plain = false;
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            chars.next();
            if c != '"' {
                word.push(c);
                plain = true;
                continue;
            }
            quoted_parts += 1;
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => word.push(unescape(&mut chars)?),
                    c => word.push(c),
                }
            }
        }
        words.push((word, starts_quoted && quoted_parts == 1 && !plain));
    }
}

fn unescape(chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<char> {
    Some(match chars.next()? {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        '0' => '\0',
        '\\' => '\\',
        '"' => '"',
        '\'' => '\'',
        'u' => {
            if chars.next()? != '{' {
                return None;
            }
            let mut hex = String::new();
            loop {
                match chars.next()? {
                    '}' => break,
                    c => hex.push(c),
                }
            }
            char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
        }
        // `\xNN`: a byte that is not UTF-8. Such a path is not keyed.
        _ => return None,
    })
}

/// Where a link's own outputs and the toolchain live: files there are not
/// inputs to key.
pub struct LinkScope<'a> {
    pub cwd: &'a Path,
    pub out_dir: &'a Path,
    /// `<crate name><extra filename>`: the link's own files start with it.
    pub stem: &'a str,
    pub incremental_dir: Option<&'a Path>,
    pub sysroot: &'a Path,
}

/// Files the linker command `cmd` (`[program, args…]`) reads, sorted: every
/// argument that names an existing file (also inside `-Wl,a,b` lists,
/// `--opt=file` and `-T<file>`), plus each `-l<name>` resolved in the
/// command's `-L` dirs (every match, so a superset of what the linker took).
/// For MSVC, `link.exe` itself (an absolute path rustc found in the Visual
/// Studio install) and each bare `<name>.lib` resolved in the `/LIBPATH:`
/// dirs; libraries only `LIB` finds are the SDK's, like `-lc` on Unix.
pub fn link_files(cmd: &[String], scope: &LinkScope) -> Vec<PathBuf> {
    let own_dirs = variants(scope.out_dir);
    let skipped: Vec<PathBuf> = [Some(scope.sysroot), scope.incremental_dir]
        .into_iter()
        .flatten()
        .flat_map(variants)
        .collect();
    // Cache `parent -> is_own_dir` so canonicalize() runs once per unique dir
    // instead of 600+ times for the same `deps/` directory.
    let mut own_parent_cache: std::collections::HashMap<PathBuf, bool> =
        std::collections::HashMap::new();
    let mut keep = |p: &Path| -> bool {
        if !p.is_absolute() || !std::fs::metadata(p).is_ok_and(|m| m.is_file()) {
            return false;
        }
        if skipped.iter().any(|d| p.starts_with(d)) || in_rustlib(p) {
            return false;
        }
        let own = p.parent().is_some_and(|parent| {
            *own_parent_cache
                .entry(parent.to_path_buf())
                .or_insert_with(|| {
                    let parent_variants = variants(parent);
                    own_dirs.iter().any(|d| parent_variants.contains(d))
                })
        }) && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            n == scope.stem
                || n.strip_prefix(scope.stem)
                    .is_some_and(|rest| rest.starts_with('.'))
        });
        !own
    };
    let mut found = BTreeSet::new();
    let mut search = Vec::new();
    let mut libs = Vec::new();
    let mut msvc_libs = Vec::new();
    let msvc = cmd.first().is_some_and(|program| {
        Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("link.exe"))
    });
    if msvc {
        let program = Path::new(&cmd[0]);
        if keep(program) {
            found.insert(program.to_path_buf());
        }
    }
    let mut args = cmd.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            a if msvc && msvc_option(a, "LIBPATH").is_some() => {
                search.extend(msvc_option(a, "LIBPATH").map(|d| scope.cwd.join(d)));
            }
            "-L" => search.extend(args.next().map(|d| scope.cwd.join(d))),
            "-l" => libs.extend(args.next().cloned()),
            a if a.starts_with("-L") => search.push(scope.cwd.join(&a[2..])),
            a if a.starts_with("-l") => libs.push(a[2..].to_owned()),
            a => {
                if msvc
                    && !a.starts_with('/')
                    && Path::new(a).is_relative()
                    && Path::new(a)
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("lib"))
                {
                    msvc_libs.push(a.to_owned());
                }
                for candidate in candidates(a) {
                    let path = scope.cwd.join(candidate);
                    if keep(&path) {
                        found.insert(path);
                    }
                }
            }
        }
    }
    for file in &msvc_libs {
        for dir in &search {
            let path = dir.join(file);
            if keep(&path) {
                found.insert(path);
            }
        }
    }
    for name in &libs {
        // `-l:libfoo.a` (GNU ld) names the file itself.
        let files: Vec<String> = match name.strip_prefix(':') {
            Some(file) => vec![file.to_owned()],
            None => ["tbd", "dylib", "so", "a"]
                .iter()
                .map(|ext| format!("lib{name}.{ext}"))
                .collect(),
        };
        for dir in &search {
            for file in &files {
                let path = dir.join(file);
                if keep(&path) {
                    found.insert(path);
                }
            }
        }
    }
    // A path through `.` or `..` (`-L ../native`) is keyed by its real
    // location: `check_link_dep` refuses such entries.
    let mut out: Vec<PathBuf> = found
        .into_iter()
        .map(|p| {
            if p.components().all(|c| {
                !matches!(
                    c,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            }) {
                p
            } else {
                crate::platform::canonicalize(&p).unwrap_or(p)
            }
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The path as given and canonicalized.
fn variants(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if let Ok(c) = crate::platform::canonicalize(path)
        && c != path
    {
        out.push(c);
    }
    out
}

/// `…/lib/rustlib/…`: a toolchain's own files, wherever it is installed.
fn in_rustlib(path: &Path) -> bool {
    let names: Vec<_> = path.components().map(|c| c.as_os_str()).collect();
    names.windows(2).any(|w| w[0] == "lib" && w[1] == "rustlib")
}

/// The value of a link.exe option `/<name>:<value>` (or `-<name>:`), any case.
fn msvc_option<'a>(arg: &'a str, name: &str) -> Option<&'a str> {
    let rest = arg.strip_prefix(['/', '-'])?;
    let (option, value) = rest.split_once(':')?;
    option.eq_ignore_ascii_case(name).then_some(value)
}

/// Parts of one linker argument that may name a file.
fn candidates(arg: &str) -> Vec<&str> {
    let mut out = vec![arg];
    if arg.contains(',') {
        out.extend(arg.split(','));
    }
    for part in arg.split(',') {
        if let Some((_, value)) = part.split_once('=') {
            out.push(value);
        }
    }
    if arg.starts_with('-') && arg.len() > 2 && arg.is_char_boundary(2) {
        out.push(&arg[2..]);
    }
    out.retain(|c| !c.is_empty() && !c.starts_with('-'));
    out.dedup();
    out
}

/// The link's own object files the command names (`<out dir>/<stem>.*.o`,
/// the objects `split-debuginfo=unpacked` leaves next to the binary). After
/// an incremental relink, objects reused from the session are hardlinks
/// with their old mtime, so only the command says which ones belong to it.
pub fn own_objects(cmd: &[String], scope: &LinkScope) -> Vec<PathBuf> {
    let own_dirs = variants(scope.out_dir);
    let mut own_parent_cache: std::collections::HashMap<PathBuf, bool> =
        std::collections::HashMap::new();
    let mut out: Vec<PathBuf> = cmd
        .iter()
        .skip(1)
        .map(|a| scope.cwd.join(a))
        .filter(|p| {
            p.extension().is_some_and(|e| e == "o")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix(scope.stem))
                    .is_some_and(|rest| rest.starts_with('.'))
                && p.parent().is_some_and(|parent| {
                    *own_parent_cache
                        .entry(parent.to_path_buf())
                        .or_insert_with(|| {
                            let parent_variants = variants(parent);
                            own_dirs.iter().any(|d| parent_variants.contains(d))
                        })
                })
                && std::fs::metadata(p).is_ok_and(|m| m.is_file())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Manifest entries for the files a link read, placeholder-encoded.
pub fn manifest_entries(files: &[PathBuf], ph: &Placeholders) -> Vec<String> {
    files
        .iter()
        .map(|f| {
            let encoded = ph.encode(&f.to_string_lossy());
            let normalized = if encoded.starts_with(PROFILE_TOKEN)
                || encoded.starts_with(CARGO_HOME_TOKEN)
                || encoded.starts_with(WORKSPACE_TOKEN)
            {
                encoded.replace('\\', "/")
            } else {
                encoded
            };
            format!("{LINK_DEP}{normalized}")
        })
        .collect()
}

/// A link input above this size is keyed by size and mtime instead of
/// content. No real rlib or native library comes near it; it bounds the
/// read a manifest entry can cause.
const MAX_LINK_INPUT_BYTES: u64 = 8 << 30;

/// Dirs whose entries are devices or kernel state, never link inputs.
const PSEUDO_FS_ROOTS: &[&str] = &["/dev", "/proc", "/sys"];

/// Shape of a `link:` entry (the part after the prefix), checked before
/// it is decoded: a placeholder followed by a relative path that stays
/// inside it, or a plain absolute path without `.`/`..` outside the
/// pseudo-filesystems. Placeholders anywhere else are refused, since
/// decoding would splice a local path into the middle of the entry.
pub fn check_link_dep(encoded: &str) -> Result<(), String> {
    const TOKENS: [&str; 3] = [PROFILE_TOKEN, CARGO_HOME_TOKEN, WORKSPACE_TOKEN];
    if encoded.contains('\0') {
        return Err("NUL in path".into());
    }
    let rest = TOKENS
        .iter()
        .find_map(|t| encoded.strip_prefix(t))
        .unwrap_or(encoded);
    if TOKENS.iter().any(|t| rest.contains(t)) {
        return Err(format!("{encoded:?} has a placeholder inside the path"));
    }
    // `.`/`..` segments and empty ones (`a//b`), split on both separators
    // so a Windows spelling cannot slip through.
    let plain_segments = |p: &str| {
        p.split(['/', '\\'])
            .all(|s| !s.is_empty() && s != "." && s != "..")
    };
    if rest.len() != encoded.len() {
        return match rest.strip_prefix('/') {
            Some(rel) if plain_segments(rel) => Ok(()),
            _ => Err(format!("{encoded:?} leaves its placeholder root")),
        };
    }
    let path = Path::new(encoded);
    let posix_abs = encoded.starts_with('/') && !encoded.starts_with("//");
    let body = encoded.strip_prefix('/').unwrap_or(encoded);
    if !(path.is_absolute() || posix_abs) || !plain_segments(body.trim_start_matches(['/', '\\'])) {
        return Err(format!("{encoded:?} is not a plain absolute path"));
    }
    if PSEUDO_FS_ROOTS
        .iter()
        .any(|r| path.starts_with(r) || encoded == *r || encoded.starts_with(&format!("{r}/")))
    {
        return Err(format!("{encoded:?} is under a pseudo-filesystem"));
    }
    Ok(())
}

/// Extensions of the absolute-path link inputs a peer or an imported
/// archive may name: libraries and objects. An absolute path is a file
/// outside the build (Homebrew's `libssl.a`, a system `.tbd`); limiting it
/// to these keeps a manifest from making the wrapper hash, and report the
/// key of, arbitrary user files such as `~/.ssh/id_ed25519`. Inputs under a
/// placeholder root (the target dir, the workspace, `CARGO_HOME`) may have
/// any name: linker scripts and export lists live there.
/// `exe` is MSVC's `link.exe`, which the printed command names.
const SHARED_ABSOLUTE_EXTENSIONS: &[&str] = &[
    "a", "so", "dylib", "tbd", "lib", "o", "obj", "rlib", "rmeta", "exe",
];

/// `check_link_dep` for a manifest that came from a peer or an archive:
/// an absolute path must also name a library or object file.
pub fn check_shared_link_dep(encoded: &str) -> Result<(), String> {
    check_link_dep(encoded)?;
    let path = Path::new(encoded);
    if !path.is_absolute() && !encoded.starts_with('/') {
        return Ok(());
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    // `libfoo.so.1.2` counts as `.so`.
    let library = name.split('.').skip(1).any(|ext| {
        SHARED_ABSOLUTE_EXTENSIONS
            .iter()
            .any(|e| e.eq_ignore_ascii_case(ext))
    });
    if library {
        Ok(())
    } else {
        Err(format!("{encoded:?} is not a library or object file"))
    }
}

/// Open `path` for reading without blocking on a FIFO, and accept it only
/// when the opened handle is a regular file.
fn open_regular_file(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok((file, meta))
}

/// Tier-2 content of a `link:` entry (the part after the prefix). Files in
/// the target dir use the memoised extern identity (each restored or
/// compiled rlib carries it); others are hashed without writing to them.
/// Only regular files are read: a malformed entry, a device, a FIFO or a
/// dir gives a fixed marker instead (the key then misses, it never hangs).
pub fn link_dep_content(encoded: &str, ph: &Placeholders, cwd: &Path) -> String {
    if check_link_dep(encoded).is_err() {
        return "\0invalid".into();
    }
    let path = cwd.join(ph.decode(encoded));
    // Fast path for target-dir artifacts: check metadata + xattr memo before
    // opening the file (saves 300-500 open/fstat/close syscalls per exe hit).
    if encoded.starts_with(PROFILE_TOKEN)
        && let Ok(meta) = std::fs::metadata(&path)
        && meta.is_file()
        && meta.len() <= MAX_LINK_INPUT_BYTES
        && let Some(hash) = extern_identity::memoised_with_meta(&path, &meta)
    {
        return hash;
    }
    let Ok((file, meta)) = open_regular_file(&path) else {
        return "\0missing".into();
    };
    if meta.len() > MAX_LINK_INPUT_BYTES {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        return format!("\0too-large:{}:{mtime}", meta.len());
    }
    let hash = if encoded.starts_with(PROFILE_TOKEN) {
        extern_identity::identity_of_open(&path, file)
    } else {
        let mut hasher = blake3::Hasher::new();
        hasher
            .update_reader(file)
            .map(|h| h.finalize().to_hex().to_string())
    };
    hash.unwrap_or_else(|_| "\0missing".into())
}

#[cfg(test)]
mod tests {
    use super::super::rustc_args::parse;
    use super::*;

    const PRINTED: &str = r#"env -u IPHONEOS_DEPLOYMENT_TARGET -u TVOS_DEPLOYMENT_TARGET LC_ALL="C" PATH="/a b/bin:/usr/bin" SDKROOT="/sdk" VSLANG="1033" ZERO_AR_DATE="1" "cc" "/t/debug/deps/rustcX/symbols.o" "/t/debug/deps/app-1.cgu.rcgu.o" "/t/debug/deps/liba-1.rlib" "-Wl,-exported_symbols_list,/w/my\"q.txt" "-lSystem" "-o" "/t/debug/deps/app-1""#;

    #[test]
    fn parses_the_printed_command() {
        let cmd = parse_command(PRINTED).unwrap();
        assert_eq!(cmd[0], "cc");
        assert_eq!(cmd[3], "/t/debug/deps/liba-1.rlib");
        assert_eq!(cmd[4], "-Wl,-exported_symbols_list,/w/my\"q.txt");
        assert_eq!(cmd.last().unwrap(), "/t/debug/deps/app-1");
        assert_eq!(
            parse_command(r#""cc" "\u{e9}\t""#).unwrap(),
            vec!["cc", "é\t"]
        );
        // Unreadable output is not keyed (and then not stored).
        assert!(parse_command("").is_none());
        assert!(parse_command(r#""cc" "unterminated"#).is_none());
        assert!(parse_command(r#""cc" "\xff""#).is_none());
        assert!(parse_command("LC_ALL=C cc").is_none());
    }

    #[test]
    fn print_to_path_needs_rust_1_74() {
        let vv = |release: &str| format!("rustc x\nbinary: rustc\nrelease: {release}\n");
        for ok in ["1.74.0", "1.74.1", "1.75.0-nightly", "1.100.0", "2.0.0"] {
            assert!(supports_print_to_path(&vv(ok)), "{ok}");
        }
        for old in [
            "1.73.0",
            "1.60.0",
            "1.74.0-nightly",
            "1.74.0-beta.3",
            "0.99.0",
        ] {
            assert!(!supports_print_to_path(&vv(old)), "{old}");
        }
        assert!(
            !supports_print_to_path("rustc 1.80.0\nhost: x\n"),
            "no release line"
        );
        assert!(!supports_print_to_path(&vv("garbage")));
    }

    #[test]
    fn default_and_explicit_linkers() {
        let inv = parse(&["--crate-name".into(), "a".into()]);
        assert_eq!(
            linker(&inv, "aarch64-apple-darwin"),
            Linker::Program("cc".into())
        );
        assert_eq!(linker(&inv, "wasm32-unknown-unknown"), Linker::Builtin);
        assert_eq!(linker(&inv, "thumbv7em-none-eabihf"), Linker::Builtin);
        assert_eq!(linker(&inv, "x86_64-pc-windows-msvc"), Linker::Msvc);
        assert_eq!(
            linker(&inv, "x86_64-pc-windows-gnu"),
            Linker::Program("cc".into())
        );
        let inv = parse(&[
            "-C".into(),
            "linker=/x/zigcc".into(),
            "-Clinker=/y/clang".into(),
            "-C".into(),
            "linker-flavor=gcc".into(),
        ]);
        assert_eq!(
            linker(&inv, "x86_64-unknown-linux-gnu"),
            Linker::Program("/y/clang".into())
        );
        let vv = "rustc 1.99.1\nhost: aarch64-apple-darwin\n";
        assert_eq!(target(&parse(&[]), vv), Some("aarch64-apple-darwin"));
        let cross = parse(&["--target".into(), "x86_64-unknown-linux-gnu".into()]);
        assert_eq!(target(&cross, vv), Some("x86_64-unknown-linux-gnu"));
        assert_eq!(
            apple_sdk_name("aarch64-apple-ios-sim"),
            Some("iphonesimulator")
        );
        assert_eq!(apple_sdk_name("aarch64-apple-ios"), Some("iphoneos"));
        assert_eq!(apple_sdk_name("x86_64-unknown-linux-gnu"), None);
    }

    #[test]
    fn link_files_are_the_inputs_not_the_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonicalize(dir.path()).unwrap();
        let deps = root.join("t/debug/deps");
        let native = root.join("t/debug/build/z-1/out");
        let sysroot = root.join("toolchain");
        let rustlib = sysroot.join("lib/rustlib/aarch64-apple-darwin/lib");
        let ws = root.join("ws");
        for d in [
            &deps,
            &native,
            &rustlib,
            &ws.join("link"),
            &root.join("inc"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let file = |p: PathBuf| {
            std::fs::write(&p, b"x").unwrap();
            p
        };
        let rlib = file(deps.join("liba-1.rlib"));
        let transitive = file(deps.join("libb-2.rlib"));
        let own_object = file(deps.join("app-1.cgu.tok.rcgu.o"));
        let own_exe = file(deps.join("app-1"));
        let std_rlib = file(rustlib.join("libstd-x.rlib"));
        let exports = file(ws.join("link/exports.txt"));
        let script = file(ws.join("link/memory.x"));
        let archive = file(native.join("libz.a"));
        let other_lib = file(native.join("libother.a"));
        let incr = file(root.join("inc/s.o"));
        let cmd: Vec<String> = [
            "cc".to_owned(),
            own_object.display().to_string(),
            rlib.display().to_string(),
            transitive.display().to_string(),
            std_rlib.display().to_string(),
            incr.display().to_string(),
            deps.join("rustcX/symbols.o").display().to_string(),
            format!("-Wl,-exported_symbols_list,{}", exports.display()),
            "-Tlink/memory.x".to_owned(),
            "-L".to_owned(),
            native.display().to_string(),
            "-lz".to_owned(),
            "-l".to_owned(),
            "System".to_owned(),
            "-o".to_owned(),
            own_exe.display().to_string(),
        ]
        .into();
        let files = link_files(
            &cmd,
            &LinkScope {
                cwd: &ws,
                out_dir: &deps,
                stem: "app-1",
                incremental_dir: Some(&root.join("inc")),
                sysroot: &sysroot,
            },
        );
        let mut want = vec![rlib, transitive, exports, script, archive];
        want.sort();
        assert_eq!(files, want);
        assert!(!files.contains(&other_lib), "only -l'd archives");
        let scope = LinkScope {
            cwd: &ws,
            out_dir: &deps,
            stem: "app-1",
            incremental_dir: Some(&root.join("inc")),
            sysroot: &sysroot,
        };
        assert_eq!(own_objects(&cmd, &scope), vec![own_object]);
    }

    #[test]
    fn msvc_link_files_key_link_exe_and_libpath_libraries() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonicalize(dir.path()).unwrap();
        let deps = root.join("t/debug/deps");
        let native = root.join("t/debug/build/z-1/out");
        let vs = root.join("vs/bin");
        let sysroot = root.join("toolchain");
        let ws = root.join("ws");
        for d in [&deps, &native, &vs, &sysroot, &ws] {
            std::fs::create_dir_all(d).unwrap();
        }
        let file = |p: PathBuf| {
            std::fs::write(&p, b"x").unwrap();
            p
        };
        let link_exe = file(vs.join("link.exe"));
        let rlib = file(deps.join("liba-1.rlib"));
        let import_lib = file(native.join("z.lib"));
        let unused_lib = file(native.join("other.lib"));
        let own_exe = file(deps.join("app-1.exe"));
        let own_pdb = file(deps.join("app-1.pdb"));
        let cmd: Vec<String> = [
            link_exe.display().to_string(),
            "/NOLOGO".to_owned(),
            rlib.display().to_string(),
            "kernel32.lib".to_owned(),
            "z.lib".to_owned(),
            format!("/LIBPATH:{}", native.display()),
            "/defaultlib:msvcrt".to_owned(),
            format!("/OUT:{}", own_exe.display()),
            "/DEBUG".to_owned(),
            "/PDBALTPATH:%_PDB%".to_owned(),
        ]
        .into();
        let files = link_files(
            &cmd,
            &LinkScope {
                cwd: &ws,
                out_dir: &deps,
                stem: "app-1",
                incremental_dir: None,
                sysroot: &sysroot,
            },
        );
        let mut want = vec![link_exe, rlib, import_lib];
        want.sort();
        assert_eq!(files, want);
        assert!(!files.contains(&unused_lib) && !files.contains(&own_pdb));
    }

    #[test]
    fn link_dep_content_follows_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("t/debug");
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        let ph = Placeholders::new(&profile, Path::new("/h/.cargo"));
        let rlib = profile.join("deps/liba-1.rlib");
        std::fs::write(&rlib, b"one").unwrap();
        let entries = manifest_entries(std::slice::from_ref(&rlib), &ph);
        assert_eq!(
            entries,
            vec![format!("{LINK_DEP}{PROFILE_TOKEN}/deps/liba-1.rlib")]
        );
        let encoded = entries[0].strip_prefix(LINK_DEP).unwrap();
        let one = link_dep_content(encoded, &ph, dir.path());
        assert_eq!(one, blake3::hash(b"one").to_hex().to_string());
        std::thread::sleep(Duration::from_millis(10));
        std::fs::write(&rlib, b"two!").unwrap();
        assert_ne!(link_dep_content(encoded, &ph, dir.path()), one);
        std::fs::remove_file(&rlib).unwrap();
        assert_eq!(link_dep_content(encoded, &ph, dir.path()), "\0missing");
    }

    /// Entries that name devices, FIFOs or paths outside their root are
    /// never read: each gives a marker at once (a FIFO without a writer
    /// would otherwise block the wrapper forever).
    #[cfg(unix)]
    #[test]
    fn link_dep_content_reads_only_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("t/debug");
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        let ph = Placeholders::new(&profile, Path::new("/h/.cargo"));
        let fifo = profile.join("deps/libfifo.a");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        // A device reached through a symlink passes the path check; the
        // opened handle is what refuses it.
        std::os::unix::fs::symlink("/dev/zero", profile.join("deps/libzero.a")).unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, b"key").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let ph2 = ph.clone();
        let root = dir.path().to_path_buf();
        let secret_escape = format!("{PROFILE_TOKEN}/../../secret");
        std::thread::spawn(move || {
            let got: Vec<String> = [
                "/dev/zero",
                &format!("{PROFILE_TOKEN}/deps/libzero.a"),
                &format!("{PROFILE_TOKEN}/deps/libfifo.a"),
                &format!("{PROFILE_TOKEN}/deps"),
                &secret_escape,
            ]
            .iter()
            .map(|e| link_dep_content(e, &ph2, &root))
            .collect();
            let _ = tx.send(got);
        });
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("link_dep_content blocked");
        assert_eq!(
            got,
            [
                "\0invalid",
                "\0missing",
                "\0missing",
                "\0missing",
                "\0invalid"
            ]
        );
        assert!(
            extern_identity::read_xattr(&secret).is_none(),
            "nothing outside the root is stamped"
        );
        // An absolute path outside every root is hashed locally (the
        // manifest was written here); peers' manifests are checked first.
        let abs = secret.to_string_lossy().into_owned();
        assert_eq!(
            link_dep_content(&abs, &ph, dir.path()),
            blake3::hash(b"key").to_hex().to_string()
        );
        assert!(check_shared_link_dep(&abs).is_err());
    }

    #[test]
    fn link_dep_shapes() {
        for ok in [
            format!("{PROFILE_TOKEN}/deps/liba-1.rlib"),
            format!("{WORKSPACE_TOKEN}/link/memory.x"),
            "/opt/homebrew/lib/libz.dylib".to_owned(),
        ] {
            assert_eq!(check_link_dep(&ok), Ok(()), "{ok}");
        }
        for bad in [
            format!("{PROFILE_TOKEN}/../x"),
            format!("{PROFILE_TOKEN}/"),
            format!("{PROFILE_TOKEN}x/../../y"),
            format!("{CARGO_HOME_TOKEN}/a/{PROFILE_TOKEN}/b"),
            "/dev/zero".to_owned(),
            "/sys/kernel/x.a".to_owned(),
            "/a/./b.a".to_owned(),
            "/a/../b.a".to_owned(),
            "relative/x.a".to_owned(),
            "/a\0b".to_owned(),
        ] {
            assert!(check_link_dep(&bad).is_err(), "{bad:?}");
        }
    }

    /// A second lookup reuses the probe without running the linker; a
    /// changed linker is probed again.
    #[cfg(unix)]
    #[test]
    fn probe_is_memoised_until_the_linker_changes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let memo = dir.path().join("memo");
        std::fs::create_dir_all(&bin).unwrap();
        let runs = dir.path().join("runs");
        let write_linker = |version: &str| {
            let path = bin.join("mycc");
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\necho x >> '{}'\ncase \"$1\" in --version) echo {version};; *) echo ld;; esac\n",
                    runs.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let mut env = Env::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
        let linker = Linker::Program("mycc".into());
        let id = || {
            probe(
                &LinkerQuery {
                    linker: &linker,
                    target: "x86_64-unknown-linux-gnu",
                    cwd: dir.path(),
                    env: &env,
                    sysroot: &dir.path().join("no-sysroot"),
                },
                Some(&memo),
            )
            .unwrap()
        };
        let count = || {
            std::fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count()
        };
        write_linker("1.0");
        let first = id();
        let spawned = count();
        assert!(spawned >= 2);
        assert_eq!(id(), first);
        assert_eq!(count(), spawned, "the memo answered");
        std::thread::sleep(Duration::from_millis(10));
        write_linker("2.0");
        assert_ne!(id(), first, "a rewritten linker is probed again");
        assert!(count() > spawned);
    }

    #[cfg(unix)]
    #[test]
    fn probe_identifies_a_linker_by_content_and_version() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let write_linker = |version: &str| {
            let path = bin.join("mycc");
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\ncase \"$1\" in --version) echo {version};; *) echo ld;; esac\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let mut env = Env::new();
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
        let linker = Linker::Program("mycc".into());
        let id = |env: &Env| {
            probe(
                &LinkerQuery {
                    linker: &linker,
                    target: "x86_64-unknown-linux-gnu",
                    cwd: dir.path(),
                    env,
                    sysroot: &dir.path().join("no-sysroot"),
                },
                None,
            )
            .unwrap()
        };
        write_linker("1.0");
        let a = id(&env);
        assert_eq!(a, id(&env), "probing is deterministic");
        write_linker("2.0");
        assert_ne!(id(&env), a, "another version is another linker");
        let missing = Linker::Program("no-such-linker".into());
        assert!(
            probe(
                &LinkerQuery {
                    linker: &missing,
                    target: "x86_64-unknown-linux-gnu",
                    cwd: dir.path(),
                    env: &env,
                    sysroot: dir.path(),
                },
                None,
            )
            .is_err(),
            "an unknown linker makes the unit uncacheable"
        );
    }
}

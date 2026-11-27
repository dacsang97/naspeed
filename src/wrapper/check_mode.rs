//! Check mode (`NASPEED_CHECK`): a sample of hits also runs rustc, into a
//! throwaway dir, and compares what it wrote with the restored outputs.
//!
//! The store is never written. A hit's outputs are restored as usual, so
//! the build is the same with or without the check; only the time differs.
//!
//! What is compared: `.rlib` and `.rmeta`, byte for byte (by their blake3
//! digest, which is the store object's name). rustc writes them
//! deterministically: archive members carry no timestamps and no out-dir
//! path. Linked outputs (proc-macro dylibs, build-script binaries) embed
//! object-file paths and mtimes in their debug map, so they are skipped.
//!
//! Incremental compiles (workspace crates) name their codegen-unit objects
//! `<cgu>.<session token>.rcgu.o`, and the token is new for every fresh
//! session, so two incremental compiles of the same input differ in those
//! names (archive members and `lib.rmeta-link`) and nowhere else. For them
//! the token is replaced by a fixed one of the same length in both files
//! before comparing; tokens of different lengths make the file
//! inconclusive.
//!
//! Executables (binaries, test harnesses) are compared too; see
//! `check_executable` for how their out-dir paths, session tokens, UUID and
//! code signature are handled.
//!
//! A fresh output that contains the current profile dir, workspace root
//! or the check's own out dir is path-dependent: the cached copy was
//! possibly built in another target dir and then names that one instead
//! (typically debug info for sources generated into `OUT_DIR`). It is
//! reported as such, not as a mismatch, because no rebuild here can show
//! what that other dir held.
//!
//! A registry crate that includes a file from `OUT_DIR` can also carry that
//! dir's path only as a hash (the crate hash, SVH): no path text to find.
//! Such an output counts as path-dependent only after a second compile with
//! a copy of `OUT_DIR` elsewhere shows that the path alone changes exactly
//! the bytes where the cached copy differs (`out_dir_path_hashed`). The
//! `OUT_DIR` path is placeholder-encoded in the key like the checkout root
//! (its content is keyed); this is the same normalization, made visible.
//! Everything else that differs is a mismatch.
//!
//! `NASPEED_CHECK` values: `1` (every hit), a rate such as `0.1`, or
//! `fail` / `fail:<rate>` to also make the rustc call fail on a mismatch.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use super::incremental_warm::redirect_out_dir;
use crate::config::Settings;
use crate::jobserver;
use crate::store::content_hash::hash_file;
use crate::store::{OutputFile, Store};

pub const ENV: &str = "NASPEED_CHECK";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CheckMode {
    /// Share of hits checked, in (0, 1].
    pub rate: f64,
    /// Fail the rustc call when a hit does not match a fresh compile.
    pub fail: bool,
}

impl CheckMode {
    pub fn from_env() -> Option<CheckMode> {
        let value = std::env::var(ENV).ok()?;
        let parsed = parse(&value);
        if parsed.is_none() && !is_off(&value) {
            tracing::warn!(value, "{ENV} not understood; check mode is off");
        }
        parsed
    }

    /// Whether this hit is in the sample.
    pub fn sampled(&self, key: &str) -> bool {
        if self.rate >= 1.0 {
            return true;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h = blake3::Hasher::new();
        h.update(key.as_bytes());
        h.update(&nanos.to_le_bytes());
        h.update(&std::process::id().to_le_bytes());
        let bytes = h.finalize();
        let draw = u64::from_le_bytes(bytes.as_bytes()[..8].try_into().unwrap_or([0; 8]));
        (draw as f64 / u64::MAX as f64) < self.rate
    }
}

fn is_off(v: &str) -> bool {
    matches!(v.trim(), "" | "0" | "false" | "off" | "no")
}

pub fn parse(value: &str) -> Option<CheckMode> {
    let v = value.trim().to_ascii_lowercase();
    if is_off(&v) {
        return None;
    }
    let (fail, rate) = match v.strip_prefix("fail") {
        Some("") => (true, "1"),
        Some(rest) => (true, rest.strip_prefix(':')?),
        None => (false, v.as_str()),
    };
    let rate = match rate {
        "1" | "true" | "on" | "yes" => 1.0,
        r => r.parse::<f64>().ok().filter(|r| *r > 0.0 && *r <= 1.0)?,
    };
    Some(CheckMode { rate, fail })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Every compared output is byte-identical.
    Same {
        compared: usize,
    },
    /// Differences only in outputs that embed a local path.
    PathDependent {
        files: Vec<String>,
    },
    /// At least one output differs for another reason, or is missing.
    Mismatch {
        files: Vec<String>,
    },
    /// Incremental session tokens of different lengths: not comparable.
    Inconclusive {
        files: Vec<String>,
    },
    Skipped(&'static str),
}

/// Where the hit's outputs live and which local paths may leak into them.
pub struct CheckContext<'a> {
    pub settings: &'a Settings,
    pub store: &'a Store,
    pub program: &'a Path,
    /// Expanded rustc arguments the wrapper would have run.
    pub args: &'a [OsString],
    pub profile_dir: &'a Path,
    pub workspace: Option<&'a Path>,
    /// The hit's `--out-dir`.
    pub out_dir: &'a Path,
    /// For an executable: its file name and `<crate name><extra filename>`.
    pub executable: Option<(String, &'a str)>,
}

fn compared(outputs: &[OutputFile]) -> Vec<&OutputFile> {
    outputs
        .iter()
        .filter(|o| o.name.ends_with(".rlib") || o.name.ends_with(".rmeta"))
        .collect()
}

/// `args` with `-C incremental=` pointed at `dir` (both spellings), so the
/// check neither reuses nor disturbs the real session.
pub(super) fn redirect_incremental(args: &[OsString], dir: &Path) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter().peekable();
    let fresh = || {
        let mut v = OsString::from("incremental=");
        v.push(dir);
        v
    };
    while let Some(arg) = it.next() {
        if arg == "-C"
            && it
                .peek()
                .and_then(|v| v.to_str())
                .is_some_and(|v| v.starts_with("incremental="))
        {
            it.next();
            out.push(arg.clone());
            out.push(fresh());
        } else if arg
            .to_str()
            .is_some_and(|a| a.starts_with("-Cincremental="))
        {
            let mut v = OsString::from("-C");
            v.push(fresh());
            out.push(v);
        } else {
            out.push(arg.clone());
        }
    }
    out
}

pub(super) struct TempDir(pub(super) PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run the check's compile (`args` already point at throwaway dirs).
pub(super) fn compile(ctx: &CheckContext, args: &[OsString]) -> Result<()> {
    compile_with_out_dir(ctx, args, None)
}

/// `compile`, with the build script's `OUT_DIR` replaced when given.
fn compile_with_out_dir(
    ctx: &CheckContext,
    args: &[OsString],
    out_dir_env: Option<&Path>,
) -> Result<()> {
    let permit = jobserver::acquire(ctx.settings, args);
    let mut command = Command::new(ctx.program);
    if let Some(dir) = out_dir_env {
        command.env("OUT_DIR", dir);
    }
    let child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {}", ctx.program.display()))?;
    permit.started(child.id());
    let output = child.wait_with_output()?;
    drop(permit);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "check compile failed ({}): {}",
            output.status,
            stderr.lines().take(5).collect::<Vec<_>>().join(" | ")
        );
    }
    Ok(())
}

pub fn verify(ctx: &CheckContext, outputs: &[OutputFile]) -> Result<Verdict> {
    if let Some((exe, stem)) = &ctx.executable {
        return super::check_executable::verify(ctx, outputs, exe, stem);
    }
    let files = compared(outputs);
    if files.is_empty() {
        return Ok(Verdict::Skipped(
            "no rlib/rmeta output (linked outputs embed object paths and mtimes)",
        ));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp =
        TempDir(std::env::temp_dir().join(format!("naspeed-check-{}-{nanos}", std::process::id())));
    let out_dir = tmp.0.join("out");
    std::fs::create_dir_all(&out_dir).with_context(|| format!("create {}", out_dir.display()))?;
    let args = redirect_incremental(&redirect_out_dir(ctx.args, &out_dir), &tmp.0.join("inc"));
    compile(ctx, &args)?;

    let local: Vec<Vec<u8>> = [Some(ctx.profile_dir), ctx.workspace, Some(tmp.0.as_path())]
        .into_iter()
        .flatten()
        .map(|p| p.as_os_str().as_encoded_bytes().to_vec())
        .filter(|p| p.len() > 1)
        .collect();
    let incremental = args
        .iter()
        .any(|a| a.to_str().is_some_and(|a| a.contains("incremental=")));
    let (mut dependent, mut mismatched, mut inconclusive) = (Vec::new(), Vec::new(), Vec::new());
    for o in &files {
        let fresh = out_dir.join(&o.name);
        let Ok(hash) = hash_file(&fresh) else {
            mismatched.push(format!("{} (not produced)", o.name));
            continue;
        };
        if hash.to_hex().as_str() == o.object {
            continue;
        }
        let bytes = std::fs::read(&fresh)?;
        if incremental {
            let cached = std::fs::read(ctx.store.object_path(&o.object))
                .with_context(|| format!("read cached {}", o.name))?;
            match same_modulo_session(&bytes, &cached) {
                SessionCompare::Same => continue,
                SessionCompare::Inconclusive => {
                    inconclusive.push(o.name.clone());
                    continue;
                }
                SessionCompare::Differ => {}
            }
        }
        if local.iter().any(|p| contains(&bytes, p)) {
            dependent.push(o.name.clone());
        } else {
            mismatched.push(o.name.clone());
        }
    }
    if !mismatched.is_empty() && !incremental {
        let hashed = out_dir_path_hashed(ctx, &args, &tmp.0, &out_dir, outputs, &mismatched)?;
        mismatched.retain(|name| !hashed.contains(name));
        dependent.extend(hashed);
    }
    Ok(if !mismatched.is_empty() {
        Verdict::Mismatch { files: mismatched }
    } else if !inconclusive.is_empty() {
        Verdict::Inconclusive {
            files: inconclusive,
        }
    } else if !dependent.is_empty() {
        Verdict::PathDependent { files: dependent }
    } else {
        Verdict::Same {
            compared: files.len(),
        }
    })
}

/// Largest `OUT_DIR` copied to test whether its path changes the output.
const MAX_RELOCATED_OUT_DIR: u64 = 256 << 20;

/// Outputs among `mismatched` that differ from the cached copy only where
/// the build script's `OUT_DIR` *path* changes them.
///
/// A crate that reads a file from `OUT_DIR` (`include_str!(concat!(env!(
/// "OUT_DIR"), "/x"))`) and is not path-remapped (registry crates) records
/// that file's absolute path in the source map, and rustc folds it into the
/// crate hash (SVH) in every rlib and rmeta: the bytes differ between target
/// dirs although no path text and no included content differs. (`OUT_DIR`'s
/// content is in the key; its path is placeholder-encoded, like the
/// checkout root.) This is checked, not assumed: the crate is compiled once
/// more with an identical copy of `OUT_DIR` in two other places. When that
/// changes the output, and the cached copy differs from the fresh one only
/// at bytes where a relocated compile also differs, the difference is the
/// path.
fn out_dir_path_hashed(
    ctx: &CheckContext,
    args: &[OsString],
    tmp: &Path,
    fresh_dir: &Path,
    outputs: &[OutputFile],
    mismatched: &[String],
) -> Result<Vec<String>> {
    let Some(out_dir) = std::env::var_os("OUT_DIR").map(PathBuf::from) else {
        return Ok(Vec::new());
    };
    if !out_dir.starts_with(ctx.profile_dir) || !out_dir.is_dir() {
        return Ok(Vec::new());
    }
    // Two places: a hash byte can come out the same for one other path
    // (1 in 256), rarely for two.
    let mut relocated_dirs = Vec::new();
    for place in ["a", "b"] {
        let moved = tmp.join(format!("relocated-out-dir-{place}"));
        if !copy_tree(&out_dir, &moved, &mut 0)? {
            return Ok(Vec::new());
        }
        let dir = tmp.join(format!("relocated-{place}"));
        std::fs::create_dir_all(&dir)?;
        compile_with_out_dir(ctx, &redirect_out_dir(args, &dir), Some(&moved))?;
        relocated_dirs.push(dir);
    }
    let mut hashed = Vec::new();
    for name in mismatched {
        let Some(o) = outputs.iter().find(|o| o.name == *name) else {
            continue;
        };
        let (Ok(fresh), Ok(cached)) = (
            std::fs::read(fresh_dir.join(name)),
            std::fs::read(ctx.store.object_path(&o.object)),
        ) else {
            continue;
        };
        let Ok(relocated) = relocated_dirs
            .iter()
            .map(|d| std::fs::read(d.join(name)))
            .collect::<std::io::Result<Vec<_>>>()
        else {
            continue;
        };
        if differs_only_where(&fresh, &cached, &relocated) {
            hashed.push(name.clone());
        }
    }
    Ok(hashed)
}

/// True when the `relocated` compiles differ from `fresh`, all have one
/// length, and every byte where `cached` differs from `fresh` also differs
/// in at least one relocated compile.
fn differs_only_where(fresh: &[u8], cached: &[u8], relocated: &[Vec<u8>]) -> bool {
    fresh.len() == cached.len()
        && relocated.iter().all(|r| r.len() == fresh.len())
        && relocated.iter().any(|r| r.as_slice() != fresh)
        && fresh
            .iter()
            .zip(cached)
            .enumerate()
            .all(|(i, (f, c))| f == c || relocated.iter().any(|r| r[i] != *f))
}

/// Copy a dir tree (files' content, following symlinks). `false` when it is
/// above `MAX_RELOCATED_OUT_DIR` or holds something else than files and dirs.
fn copy_tree(from: &Path, to: &Path, total: &mut u64) -> Result<bool> {
    std::fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let meta = std::fs::metadata(&src)?;
        if meta.is_dir() {
            if !copy_tree(&src, &dst, total)? {
                return Ok(false);
            }
        } else if meta.is_file() {
            *total += meta.len();
            if *total > MAX_RELOCATED_OUT_DIR {
                return Ok(false);
            }
            std::fs::copy(&src, &dst).with_context(|| format!("copy {}", src.display()))?;
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The session token in `<cgu>.<token>.rcgu.o` (first occurrence).
pub(super) fn session_token(bytes: &[u8]) -> Option<Vec<u8>> {
    static RE: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| {
        regex::bytes::Regex::new(r"\.([0-9a-z]{4,13})\.rcgu\.o").expect("valid regex")
    });
    Some(RE.captures(bytes)?.get(1)?.as_bytes().to_vec())
}

/// Replace every `.<token>.rcgu.o` by `.000….rcgu.o` (same length, so
/// archive offsets stay put).
pub(super) fn normalize_session(bytes: &[u8], token: &[u8]) -> Vec<u8> {
    let mut from = b".".to_vec();
    from.extend_from_slice(token);
    from.extend_from_slice(b".rcgu.o");
    let mut to = b".".to_vec();
    to.extend(std::iter::repeat_n(b'0', token.len()));
    to.extend_from_slice(b".rcgu.o");
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some(i) = find(rest, &from) {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(&to);
        rest = &rest[i + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

enum SessionCompare {
    Same,
    Differ,
    Inconclusive,
}

/// Compare two incremental outputs modulo their session token.
fn same_modulo_session(fresh: &[u8], cached: &[u8]) -> SessionCompare {
    match (session_token(fresh), session_token(cached)) {
        (Some(a), Some(b)) if a.len() == b.len() => {
            if normalize_session(fresh, &a) == normalize_session(cached, &b) {
                SessionCompare::Same
            } else {
                SessionCompare::Differ
            }
        }
        (Some(_), Some(_)) => SessionCompare::Inconclusive,
        _ => SessionCompare::Differ,
    }
}

pub(super) fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rates_and_fail() {
        assert_eq!(parse("0"), None);
        assert_eq!(parse(""), None);
        assert_eq!(parse("off"), None);
        assert_eq!(
            parse("1"),
            Some(CheckMode {
                rate: 1.0,
                fail: false
            })
        );
        assert_eq!(
            parse("0.25"),
            Some(CheckMode {
                rate: 0.25,
                fail: false
            })
        );
        assert_eq!(
            parse("fail"),
            Some(CheckMode {
                rate: 1.0,
                fail: true
            })
        );
        assert_eq!(
            parse("FAIL:0.5"),
            Some(CheckMode {
                rate: 0.5,
                fail: true
            })
        );
        assert_eq!(parse("2"), None);
        assert_eq!(parse("fail:"), None);
        assert_eq!(parse("sometimes"), None);
    }

    #[test]
    fn full_rate_samples_everything() {
        let all = CheckMode {
            rate: 1.0,
            fail: false,
        };
        assert!((0..100).all(|i| all.sampled(&i.to_string())));
        let some = CheckMode {
            rate: 0.5,
            fail: false,
        };
        let hits = (0..2000).filter(|i| some.sampled(&i.to_string())).count();
        assert!((700..1300).contains(&hits), "{hits}");
    }

    #[test]
    fn incremental_dir_is_replaced_in_both_spellings() {
        let args: Vec<OsString> = [
            "-C",
            "incremental=/t/inc",
            "-Cincremental=/t/inc",
            "-C",
            "opt-level=0",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let got = redirect_incremental(&args, Path::new("/tmp/c"));
        let got: Vec<&str> = got.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            got,
            [
                "-C",
                "incremental=/tmp/c",
                "-Cincremental=/tmp/c",
                "-C",
                "opt-level=0"
            ]
        );
    }

    #[test]
    fn only_rust_libraries_are_compared() {
        let o = |name: &str| OutputFile {
            name: name.into(),
            object: String::new(),
            size: 0,
            mode: 0o644,
        };
        let outs = [
            o("libx-1.rlib"),
            o("libx-1.rmeta"),
            o("libpm-1.dylib"),
            o("build_script_build-1"),
        ];
        let names: Vec<_> = compared(&outs).iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["libx-1.rlib", "libx-1.rmeta"]);
    }

    #[test]
    fn incremental_session_tokens_are_normalized() {
        let a = b"!<arch>\nx-1.cguA.0pv52j7.rcgu.o\0data\0x-1.cguB.0pv52j7.rcgu.o".to_vec();
        let b = b"!<arch>\nx-1.cguA.1xj1shx.rcgu.o\0data\0x-1.cguB.1xj1shx.rcgu.o".to_vec();
        assert!(matches!(same_modulo_session(&a, &b), SessionCompare::Same));
        let c = b"!<arch>\nx-1.cguA.1xj1shx.rcgu.o\0DATA\0x-1.cguB.1xj1shx.rcgu.o".to_vec();
        assert!(matches!(
            same_modulo_session(&a, &c),
            SessionCompare::Differ
        ));
        let d = b"!<arch>\nx-1.cguA.1xj1sh.rcgu.o\0data\0x-1.cguB.1xj1sh.rcgu.o".to_vec();
        assert!(matches!(
            same_modulo_session(&a, &d),
            SessionCompare::Inconclusive
        ));
        // Non-incremental names (`-cgu.00.rcgu.o`) carry no token.
        assert_eq!(session_token(b"x.c79-cgu.00.rcgu.o"), None);
    }

    #[test]
    fn path_hash_differences_are_told_apart_from_content() {
        let fresh = b"rlib triple SVH-AAAA name body";
        // One relocation happens to keep a hash byte; the other covers it.
        let relocated = vec![
            b"rlib triple SVH-BBAB name body".to_vec(),
            b"rlib triple SVH-DDDD name body".to_vec(),
        ];
        // Built in another target dir: only the hashed bytes differ.
        assert!(differs_only_where(
            fresh,
            b"rlib triple SVH-CCCC name body",
            &relocated
        ));
        // Anything else that differs is not the path.
        assert!(!differs_only_where(
            fresh,
            b"rlib triple SVH-CCCC name BODY",
            &relocated
        ));
        assert!(!differs_only_where(
            fresh,
            b"rlib triple SVH-CCCC name bod",
            &relocated
        ));
        // The path does not change the output: nothing is explained by it.
        let same = vec![fresh.to_vec(), fresh.to_vec()];
        assert!(!differs_only_where(
            fresh,
            b"rlib triple SVH-CCCC name body",
            &same
        ));
    }

    #[test]
    fn finds_embedded_paths() {
        assert!(contains(b"abc/t/debug/x", b"/t/debug"));
        assert!(!contains(b"abc", b"/t/debug"));
        assert!(!contains(b"abc", b""));
    }
}

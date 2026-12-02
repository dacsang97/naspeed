//! Outputs that hold a raw local path are keyed by that path.
//!
//! Local crates are compiled with `--remap-path-prefix` for the checkout
//! and the profile dir, so their sources' paths (panic locations, debug
//! info) never name the checkout. A path still lands in an output when the
//! crate reads it as a value: `env!("CARGO_MANIFEST_DIR")`, `OUT_DIR`,
//! `CARGO_BIN_EXE_<name>`, a proc-macro or build script that writes the
//! checkout path into generated code. Such an output is only right for the
//! checkout it was built in (a test reading fixtures, a binary running a
//! sibling), so its key takes the raw path and it hits only there.
//!
//! What counts as baked: the output (an rlib, a binary) contains the raw
//! value of one of the crate's path env-deps, or the raw checkout root.
//! Occurrences that continue into the profile dir are not counted: ld64's
//! debug map names every object it linked by its path in the target dir,
//! and registry crates (not remapped) carry their `OUT_DIR` sources' paths
//! in panic locations. Neither is a value the program uses, and counting
//! them would make every executable checkout-specific. A local crate that
//! bakes its own `OUT_DIR` is still caught by its `OUT_DIR` env-dep.
//!
//! A library that bakes a path gets a checkout-specific key the same way,
//! so another checkout compiles its own copy; an executable linking it then
//! differs through that rlib's content (`link:` deps) as well.
//!
//! Files are read in chunks, never whole: test harnesses are often
//! hundreds of MB.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::Env;
use super::cache_key::{BAKED_PATH_DEP, PATH_ENV_DEP};
use crate::store::path_placeholders::Placeholders;

const CHUNK: usize = 4 << 20;

/// What to look for: each needle's bytes and whether it has been found.
struct Needle {
    bytes: Vec<u8>,
    found: bool,
}

fn escape_regex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        match b {
            b'\\' | b'.' | b'+' | b'*' | b'?' | b'(' | b')' | b'|' | b'[' | b']' | b'{'
            | b'}' | b'^' | b'$' | b'-' => {
                out.push('\\');
                out.push(b as char);
            }
            0x20..=0x7e => out.push(b as char),
            _ => {
                use std::fmt::Write;
                let _ = write!(out, "\\x{b:02x}");
            }
        }
    }
    out
}

/// Search `files` for each needle (as raw bytes), streaming, and optionally
/// compute `(blake3_hex, size)` in the same single pass so the caller does
/// not have to read 100+ MB binaries/rlibs a second time for CAS ingest.
/// An occurrence is ignored when the bytes there start with one of
/// `profile_dirs` and the needle is a prefix of it (the occurrence is a path
/// inside the target dir).
fn scan(
    files: &[&Path],
    needles: &mut [Needle],
    profile_dirs: &[Vec<u8>],
    compute_hashes: bool,
) -> Result<HashMap<PathBuf, (String, u64)>> {
    let mut hashes = HashMap::new();
    if needles.is_empty() && !compute_hashes {
        return Ok(hashes);
    }
    let re = if needles.is_empty() {
        None
    } else {
        let mut alternatives: Vec<&[u8]> = needles.iter().map(|n| n.bytes.as_slice()).collect();
        alternatives.sort_by_key(|n| std::cmp::Reverse(n.len()));
        alternatives.dedup();
        let pattern = alternatives
            .iter()
            .map(|n| escape_regex_bytes(n))
            .collect::<Vec<_>>()
            .join("|");
        Some(
            regex::bytes::RegexBuilder::new(&pattern)
                .unicode(false)
                .build()
                .context("baked-path pattern")?,
        )
    };
    let longest = needles.iter().map(|n| n.bytes.len()).max().unwrap_or(0);
    // Enough of the previous chunk to see a whole needle plus the profile
    // dir after its start.
    let keep = profile_dirs.iter().map(Vec::len).fold(longest, usize::max);
    let mut all_found = needles.is_empty();
    for file in files {
        if all_found && !compute_hashes {
            break;
        }
        let mut reader =
            std::fs::File::open(file).with_context(|| format!("open {}", file.display()))?;
        let mut hasher = compute_hashes.then(blake3::Hasher::new);
        let mut total_size: u64 = 0;
        let mut buf: Vec<u8> = Vec::with_capacity(CHUNK + keep);
        loop {
            let start = buf.len();
            buf.resize(start + CHUNK, 0);
            let n = reader
                .read(&mut buf[start..])
                .with_context(|| format!("read {}", file.display()))?;
            buf.truncate(start + n);
            if n > 0 {
                total_size += n as u64;
                if let Some(h) = hasher.as_mut() {
                    h.update(&buf[start..start + n]);
                }
            }
            let eof = n == 0;
            if !all_found
                && let Some(re) = &re
            {
                // Matches starting at `limit` or later may be cut off; they are
                // looked at with the next chunk.
                let limit = if eof {
                    buf.len()
                } else {
                    buf.len().saturating_sub(keep)
                };
                let mut at = 0;
                while let Some(m) = re.find_at(&buf, at) {
                    if m.start() >= limit {
                        break;
                    }
                    let here = &buf[m.start()..];
                    let profile = profile_dirs.iter().find(|p| here.starts_with(p));
                    for needle in needles.iter_mut().filter(|n| !n.found) {
                        if here.starts_with(&needle.bytes)
                            && !profile.is_some_and(|p| p.starts_with(&needle.bytes))
                        {
                            needle.found = true;
                        }
                    }
                    if needles.iter().all(|n| n.found) {
                        all_found = true;
                        if !compute_hashes {
                            return Ok(hashes);
                        }
                        break;
                    }
                    // Skip past an ignored profile_dir prefix (e.g. ld64 debug
                    // map paths) instead of advancing by 1 byte.
                    at = match profile {
                        Some(p) => m.start() + p.len(),
                        None => m.start() + 1,
                    };
                }
                if !eof {
                    buf.drain(..limit);
                }
            } else if !eof {
                buf.clear();
            }
            if eof {
                break;
            }
        }
        if let Some(h) = hasher {
            hashes.insert(
                (*file).to_path_buf(),
                (h.finalize().to_hex().to_string(), total_size),
            );
        }
    }
    Ok(hashes)
}

/// A path as given and canonicalized (an output may hold either).
fn forms(path: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if let Ok(c) = crate::platform::canonicalize(path)
        && c != path
    {
        out.push(c);
    }
    out
}

/// Where a crate's outputs may hold raw paths that make them
/// checkout-specific.
pub struct BakedScope<'a> {
    pub ph: &'a Placeholders,
    pub profile_dir: &'a Path,
    /// The checkout (workspace root) of a local crate.
    pub checkout: Option<&'a Path>,
}

/// Key what `outputs` bake (see the module docs): an env-dep whose value
/// they contain becomes `PATH_ENV_DEP` (its raw value is keyed), and the
/// checkout root adds `BAKED_PATH_DEP` for it. Values the outputs do not
/// contain (`include!(concat!(env!("OUT_DIR"), …))` reads the path at
/// compile time only) stay placeholder-encoded, so those outputs still hit
/// in other checkouts.
pub fn key_baked_paths(
    env_deps: &mut Vec<String>,
    outputs: &[&Path],
    env: &Env,
    scope: &BakedScope,
) -> Result<()> {
    key_baked_paths_inner(env_deps, outputs, env, scope, false).map(|_| ())
}

/// Like `key_baked_paths`, also returning `(blake3_hex, size)` for each file
/// in `outputs` computed in the same streaming pass.
pub fn key_baked_paths_with_hashes(
    env_deps: &mut Vec<String>,
    outputs: &[&Path],
    env: &Env,
    scope: &BakedScope,
) -> Result<HashMap<PathBuf, (String, u64)>> {
    key_baked_paths_inner(env_deps, outputs, env, scope, true)
}

fn key_baked_paths_inner(
    env_deps: &mut Vec<String>,
    outputs: &[&Path],
    env: &Env,
    scope: &BakedScope,
    compute_hashes: bool,
) -> Result<HashMap<PathBuf, (String, u64)>> {
    let mut needles = Vec::new();
    let mut owners: Vec<Option<usize>> = Vec::new();
    for (i, dep) in env_deps.iter().enumerate() {
        if dep.contains(':') {
            continue;
        }
        let lookup = if cfg!(windows) {
            dep.to_uppercase()
        } else {
            dep.clone()
        };
        let Some(value) = env.get(lookup.as_str()) else {
            continue;
        };
        if value.is_empty() || scope.ph.encode(value) == *value {
            continue;
        }
        for form in forms(Path::new(value)) {
            let bytes = form.as_os_str().as_encoded_bytes();
            if bytes.is_empty() {
                continue;
            }
            needles.push(Needle {
                bytes: bytes.to_vec(),
                found: false,
            });
            owners.push(Some(i));
        }
    }
    for form in scope.checkout.map(forms).iter().flatten() {
        let text = form.to_string_lossy();
        let text = text.trim_end_matches(['/', '\\']);
        if text.is_empty() {
            continue;
        }
        needles.push(Needle {
            bytes: text.as_bytes().to_vec(),
            found: false,
        });
        owners.push(None);
    }
    let profile_dirs: Vec<Vec<u8>> = forms(scope.profile_dir)
        .iter()
        .map(|p| {
            p.to_string_lossy()
                .trim_end_matches(['/', '\\'])
                .as_bytes()
                .to_vec()
        })
        .collect();
    let hashes = scan(outputs, &mut needles, &profile_dirs, compute_hashes)?;
    let mut checkout_found = false;
    let mut promoted: Vec<bool> = vec![false; env_deps.len()];
    for (needle, owner) in needles.iter().zip(&owners) {
        if !needle.found {
            continue;
        }
        match owner {
            Some(i) if !promoted[*i] => {
                promoted[*i] = true;
                env_deps[*i] = format!("{PATH_ENV_DEP}{}", env_deps[*i]);
            }
            Some(_) => {}
            None => checkout_found = true,
        }
    }
    if checkout_found && let Some(root) = scope.checkout {
        env_deps.push(format!(
            "{BAKED_PATH_DEP}{}",
            scope.ph.encode(&root.to_string_lossy())
        ));
    }
    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        [
            ("CARGO_MANIFEST_DIR", "/w/a/crates/app"),
            ("OUT_DIR", "/w/a/target/debug/build/app-1/out"),
            ("CARGO_PKG_VERSION", "0.1.0"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
    }

    fn ph() -> Placeholders {
        Placeholders::new(Path::new("/w/a/target/debug"), Path::new("/h/.cargo"))
            .with_workspace(Path::new("/w/a"))
    }

    fn deps() -> Vec<String> {
        vec![
            "CARGO_MANIFEST_DIR".to_owned(),
            "CARGO_PKG_VERSION".to_owned(),
            "OUT_DIR".to_owned(),
            "file:src/main.rs".to_owned(),
            "UNSET".to_owned(),
        ]
    }

    fn run(content: &[u8], checkout: Option<&Path>) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("app-1");
        std::fs::write(&binary, content).unwrap();
        let ph = ph();
        let mut deps = deps();
        key_baked_paths(
            &mut deps,
            &[binary.as_path()],
            &env(),
            &BakedScope {
                ph: &ph,
                profile_dir: Path::new("/w/a/target/debug"),
                checkout,
            },
        )
        .unwrap();
        deps
    }

    #[test]
    fn only_paths_the_output_holds_are_keyed_raw() {
        let deps = run(b"\0\0/w/a/crates/app/fixtures\0rest", None);
        assert_eq!(
            deps,
            vec![
                format!("{PATH_ENV_DEP}CARGO_MANIFEST_DIR"),
                "CARGO_PKG_VERSION".to_owned(),
                "OUT_DIR".to_owned(),
                "file:src/main.rs".to_owned(),
                "UNSET".to_owned(),
            ]
        );
    }

    #[test]
    fn non_ascii_paths_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("app-1");
        std::fs::write(&binary, "x/w/café/data\0".as_bytes()).unwrap();
        let ph = Placeholders::new(Path::new("/w/café/target/debug"), Path::new("/h/.cargo"))
            .with_workspace(Path::new("/w/café"));
        let mut deps = Vec::new();
        key_baked_paths(
            &mut deps,
            &[binary.as_path()],
            &Env::new(),
            &BakedScope {
                ph: &ph,
                profile_dir: Path::new("/w/café/target/debug"),
                checkout: Some(Path::new("/w/café")),
            },
        )
        .unwrap();
        assert_eq!(deps.len(), 1, "{deps:?}");
    }

    #[test]
    fn the_checkout_root_counts_except_inside_the_profile_dir() {
        let root = Some(Path::new("/w/a"));
        // A debug-map entry for an object in the target dir.
        let deps = run(b"x/w/a/target/debug/deps/app-1.o\0", root);
        assert_eq!(deps, super::tests::deps(), "target-dir paths are not baked");
        // A path elsewhere in the checkout (a proc-macro wrote it).
        let deps = run(b"x/w/a/data/seed.sql\0", root);
        assert_eq!(
            deps.last().unwrap(),
            &format!(
                "{BAKED_PATH_DEP}{}",
                crate::store::path_placeholders::WORKSPACE_TOKEN
            )
        );
        // Both: the one outside the target dir decides.
        let deps = run(b"/w/a/target/debug/x.o\0/w/a/fixtures", root);
        assert!(deps.last().unwrap().starts_with(BAKED_PATH_DEP));
    }

    /// Needles split across a chunk boundary are found, and a match the
    /// profile-dir rule ignores does not hide a later real one.
    #[test]
    fn scans_across_chunks() {
        for offset in [CHUNK - 30, CHUNK - 5, CHUNK, CHUNK + 1, 2 * CHUNK - 7] {
            let mut content = vec![b'.'; offset];
            content.extend_from_slice(b"/w/a/crates/app/fixtures");
            content.extend(std::iter::repeat_n(b'.', 100));
            let deps = run(&content, None);
            assert_eq!(
                deps[0],
                format!("{PATH_ENV_DEP}CARGO_MANIFEST_DIR"),
                "offset {offset}"
            );
        }
        let mut content = vec![b'.'; CHUNK - 8];
        content.extend_from_slice(b"/w/a/target/debug/deps/x.o");
        content.extend(std::iter::repeat_n(b'.', CHUNK));
        content.extend_from_slice(b"/w/a/README");
        let deps = run(&content, Some(Path::new("/w/a")));
        assert!(deps.last().unwrap().starts_with(BAKED_PATH_DEP));
        let deps = run(&vec![b'.'; 3 * CHUNK], Some(Path::new("/w/a")));
        assert_eq!(deps, super::tests::deps());
    }
}

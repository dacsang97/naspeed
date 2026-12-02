//! Check mode for executables: relink a sampled hit and compare binaries.
//!
//! A non-incremental link is byte-for-byte reproducible in the same out dir
//! (rustc sets `ZERO_AR_DATE`, so ld64's debug map carries no mtimes). What
//! differs between two links of the same inputs, and is normalized here:
//!
//! - the out dir: ld64's debug map (`N_OSO`) names the link's own objects
//!   by absolute path. The check links into a dir whose path has the same
//!   length as the real out dir, then rewrites that path to the real one,
//!   so nothing shifts;
//! - incremental session tokens in those objects' names
//!   (`<stem>.<cgu>.<token>.rcgu.o`), replaced by a fixed same-length token
//!   in both binaries (different lengths: inconclusive);
//! - on Mach-O, `LC_UUID` and the ad-hoc code signature, which ld64 derives
//!   from the bytes above. Both are zeroed in the two copies before
//!   comparing; everything else must match.
//!
//! A cached binary that does not contain this profile dir was linked in
//! another target dir: its debug map names that dir, so a difference is
//! reported as path-dependent, not as a mismatch.

use std::path::Path;

use anyhow::{Context, Result};

use super::check_mode::{
    CheckContext, TempDir, Verdict, compile, contains, find, normalize_session,
    redirect_incremental,
};
use super::incremental_warm::redirect_out_dir;
use crate::store::OutputFile;
use crate::store::content_hash::hash_file;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_UUID: u32 = 0x1b;
const LC_CODE_SIGNATURE: u32 = 0x1d;

pub fn verify(
    ctx: &CheckContext,
    outputs: &[OutputFile],
    exe: &str,
    stem: &str,
) -> Result<Verdict> {
    let Some(cached) = outputs.iter().find(|o| o.name == exe) else {
        return Ok(Verdict::Skipped("no executable among the outputs"));
    };
    let Some(out) = same_length_dir(ctx.profile_dir, ctx.out_dir)? else {
        return Ok(Verdict::Skipped(
            "out dir path too short for a same-length check dir",
        ));
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let inc = TempDir(
        std::env::temp_dir().join(format!("naspeed-check-inc-{}-{nanos}", std::process::id())),
    );
    let args = redirect_incremental(&redirect_out_dir(ctx.args, &out.0), &inc.0);
    compile(ctx, &args)?;

    let fresh_path = out.0.join(exe);
    let Ok(hash) = hash_file(&fresh_path) else {
        return Ok(Verdict::Mismatch {
            files: vec![format!("{exe} (not produced)")],
        });
    };
    if hash.to_hex().as_str() == cached.object {
        return Ok(Verdict::Same { compared: 1 });
    }
    let fresh = std::fs::read(&fresh_path)?;
    let cached_bytes = std::fs::read(ctx.store.object_path(&cached.object))
        .with_context(|| format!("read cached {exe}"))?;
    Ok(compare(
        fresh,
        cached_bytes,
        &Paths {
            check_dir: &out.0,
            out_dir: ctx.out_dir,
            profile_dir: ctx.profile_dir,
        },
        stem,
        exe,
    ))
}

struct Paths<'a> {
    check_dir: &'a Path,
    out_dir: &'a Path,
    profile_dir: &'a Path,
}

fn compare(fresh: Vec<u8>, cached: Vec<u8>, paths: &Paths, stem: &str, exe: &str) -> Verdict {
    let bytes = |p: &Path| p.as_os_str().as_encoded_bytes().to_vec();
    let mut fresh = replace_all(&fresh, &bytes(paths.check_dir), &bytes(paths.out_dir));
    let mut cached = cached;
    match (
        own_session_token(&fresh, stem),
        own_session_token(&cached, stem),
    ) {
        (Some(a), Some(b)) if a.len() == b.len() => {
            fresh = normalize_session(&fresh, &a);
            cached = normalize_session(&cached, &b);
        }
        (Some(_), Some(_)) => {
            return Verdict::Inconclusive {
                files: vec![exe.to_owned()],
            };
        }
        _ => {}
    }
    mask_macho(&mut fresh);
    mask_macho(&mut cached);
    if fresh == cached {
        Verdict::Same { compared: 1 }
    } else if contains(&fresh, &bytes(paths.profile_dir))
        && !contains(&cached, &bytes(paths.profile_dir))
    {
        Verdict::PathDependent {
            files: vec![exe.to_owned()],
        }
    } else {
        Verdict::Mismatch {
            files: vec![exe.to_owned()],
        }
    }
}

/// The session token of the link's own objects, `<stem>.<cgu>.<token>.rcgu.o`
/// (dependencies' objects carry their own sessions' tokens).
fn own_session_token(bytes: &[u8], stem: &str) -> Option<Vec<u8>> {
    let pattern = format!(
        r"{}\.[0-9a-z]+\.([0-9a-z]{{4,13}})\.rcgu\.o",
        regex::escape(stem)
    );
    let re = regex::bytes::Regex::new(&pattern).ok()?;
    Some(re.captures(bytes)?.get(1)?.as_bytes().to_vec())
}

/// Name prefix of the check's throwaway dirs (`gc::target_sweep` removes
/// ones a crashed check left behind).
pub const CHECK_DIR_PREFIX: &str = ".nck";

/// Where check dirs may be made: the profile dir and its parents up to the
/// target dir (the one holding cargo's `CACHEDIR.TAG`), never above it into
/// the workspace, where file watchers would see them. Only the profile dir
/// when no target dir is found.
pub fn check_dir_parents(profile: &Path) -> Vec<&Path> {
    let mut out = Vec::new();
    for dir in profile.ancestors() {
        out.push(dir);
        if dir.join("CACHEDIR.TAG").is_file() {
            return out;
        }
    }
    vec![profile]
}

/// A fresh dir whose path is exactly as long as `out_dir`'s: in the profile
/// dir, or in the nearest parent of it inside the target dir that leaves
/// room for a name (a flat `<profile>/deps` is too short for one in the
/// profile dir). `None` when no such dir can be made.
fn same_length_dir(profile: &Path, out_dir: &Path) -> Result<Option<TempDir>> {
    let want = out_dir.as_os_str().len();
    for parent in check_dir_parents(profile) {
        let prefix = parent.as_os_str().len() + 1;
        if let Some(name_len) = want.checked_sub(prefix).filter(|n| *n >= 6)
            && let Some(dir) = fresh_dir(parent, name_len)?
        {
            return Ok(Some(dir));
        }
    }
    Ok(None)
}

fn fresh_dir(parent: &Path, name_len: usize) -> Result<Option<TempDir>> {
    for attempt in 0u32..8 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut h = blake3::Hasher::new();
        h.update(&nanos.to_le_bytes());
        h.update(&std::process::id().to_le_bytes());
        h.update(&attempt.to_le_bytes());
        let hex = h.finalize().to_hex().to_string();
        let name: String = CHECK_DIR_PREFIX
            .chars()
            .chain(hex.chars().cycle())
            .take(name_len)
            .collect();
        let dir = parent.join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(Some(TempDir(dir))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            // Not writable: try a higher parent.
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

fn replace_all(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some(i) = find(rest, from) {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(to);
        rest = &rest[i + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// Zero `LC_UUID` and the code signature of a thin 64-bit Mach-O; other
/// formats are left as they are.
fn mask_macho(bytes: &mut [u8]) {
    if read_u32(bytes, 0) != Some(MH_MAGIC_64) {
        return;
    }
    let Some(ncmds) = read_u32(bytes, 16) else {
        return;
    };
    let mut at = 32usize;
    for _ in 0..ncmds {
        let (Some(cmd), Some(size)) = (read_u32(bytes, at), read_u32(bytes, at + 4)) else {
            return;
        };
        let size = size as usize;
        if size < 8 || at + size > bytes.len() {
            return;
        }
        match cmd {
            LC_UUID if size >= 24 => bytes[at + 8..at + 24].fill(0),
            LC_CODE_SIGNATURE if size >= 16 => {
                let (Some(off), Some(len)) = (read_u32(bytes, at + 8), read_u32(bytes, at + 12))
                else {
                    return;
                };
                let (off, len) = (off as usize, len as usize);
                if let Some(region) = bytes.get_mut(off..off.saturating_add(len)) {
                    region.fill(0);
                }
            }
            _ => {}
        }
        at += size;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal Mach-O: header, LC_UUID, LC_CODE_SIGNATURE, then a string
    /// table with an object path and the signature blob.
    fn macho(uuid: u8, path: &str, signature: u8) -> Vec<u8> {
        let mut b = Vec::new();
        for v in [MH_MAGIC_64, 0x0100_000c, 0, 2, 2, 24 + 16, 0, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&LC_UUID.to_le_bytes());
        b.extend_from_slice(&24u32.to_le_bytes());
        b.extend_from_slice(&[uuid; 16]);
        let sig_at = (b.len() + 16 + path.len()) as u32;
        b.extend_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&sig_at.to_le_bytes());
        b.extend_from_slice(&8u32.to_le_bytes());
        b.extend_from_slice(path.as_bytes());
        b.extend_from_slice(&[signature; 8]);
        b
    }

    fn paths() -> Paths<'static> {
        Paths {
            check_dir: Path::new("/t/debug/.nckab"),
            out_dir: Path::new("/t/debug/deps01"),
            profile_dir: Path::new("/t/debug"),
        }
    }

    #[test]
    fn same_link_modulo_dir_token_uuid_and_signature() {
        let cached = macho(1, "/t/debug/deps01/app-1.a1.tok1.rcgu.o", 7);
        let fresh = macho(2, "/t/debug/.nckab/app-1.a1.tok2.rcgu.o", 9);
        assert_eq!(
            compare(fresh, cached, &paths(), "app-1", "app-1"),
            Verdict::Same { compared: 1 }
        );
    }

    #[test]
    fn other_differences_are_mismatches_or_path_dependent() {
        let cached = macho(1, "/t/debug/deps01/app-1.a1.tok1.rcgu.o", 7);
        let fresh = macho(1, "/t/debug/.nckab/app-1.b2.tok1.rcgu.o", 7);
        assert!(matches!(
            compare(fresh.clone(), cached, &paths(), "app-1", "app-1"),
            Verdict::Mismatch { .. }
        ));
        // Linked in another target dir: the cached map names that dir.
        let elsewhere = macho(1, "/u/debug/deps01/app-1.a1.tok1.rcgu.o", 7);
        assert!(matches!(
            compare(fresh, elsewhere, &paths(), "app-1", "app-1"),
            Verdict::PathDependent { .. }
        ));
        let longer = macho(1, "/t/debug/deps01/app-1.a1.tok22.rcgu.o", 7);
        let fresh = macho(1, "/t/debug/.nckab/app-1.a1.tok1.rcgu.o", 7);
        assert!(matches!(
            compare(fresh, longer, &paths(), "app-1", "app-1"),
            Verdict::Inconclusive { .. }
        ));
    }

    #[test]
    fn check_dir_has_the_out_dir_length() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        std::fs::create_dir_all(&profile).unwrap();
        let out = profile.join("build/app/0123456789abcdef/out");
        let made = same_length_dir(&profile, &out).unwrap().unwrap();
        assert_eq!(made.0.as_os_str().len(), out.as_os_str().len());
        assert!(made.0.is_dir());
        let path = made.0.clone();
        drop(made);
        assert!(!path.exists(), "removed after the check");
        // A flat `<profile>/deps` gets its dir one level up, in the target
        // dir; without a target dir marker it never leaves the profile dir.
        let deps = profile.join("deps");
        assert!(same_length_dir(&profile, &deps).unwrap().is_none());
        std::fs::write(dir.path().join("CACHEDIR.TAG"), b"Signature").unwrap();
        let made = same_length_dir(&profile, &deps).unwrap().unwrap();
        assert_eq!(made.0.as_os_str().len(), deps.as_os_str().len());
        assert_eq!(made.0.parent(), Some(dir.path()));
        assert_eq!(
            check_dir_parents(&profile),
            vec![profile.as_path(), dir.path()]
        );
        assert!(
            same_length_dir(Path::new("/a"), Path::new("/a/b"))
                .unwrap()
                .is_none()
        );
    }
}

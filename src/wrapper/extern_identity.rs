//! Identity of an `--extern` artifact for the cache key.
//!
//! The identity is the blake3 of the file content, memoised in the xattr
//! `user.naspeed.id` (an alternate data stream on Windows) as
//! `<hash>:<size>:<mtime_ns>`. Every artifact naspeed
//! restores is a clone of one store object, so the same dependency has the
//! same identity in every target dir; artifacts built twice independently
//! (they embed their own `OUT_DIR` paths) differ and simply miss.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::store::content_hash::hash_file;

pub const XATTR_NAME: &str = "user.naspeed.id";
/// Memoised blake3 hash of the `lib.rmeta` (+ `lib.rmeta-link` if present)
/// member(s) inside an `.rlib` archive, used for cross-crate early cutoff on
/// `cargo check` and non-LTO `lib`/`rlib` builds.
pub const RMETA_XATTR_NAME: &str = "user.naspeed.rmeta";

fn stat_stamp(path: &Path) -> io::Result<(u64, u128)> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Ok((meta.len(), mtime))
}

pub fn read_xattr(path: &Path) -> Option<String> {
    String::from_utf8(crate::platform::get_attr(path, XATTR_NAME)?).ok()
}

/// The memoised hash if the file has not changed since it was stamped.
pub(crate) fn memoised_with_meta(path: &Path, meta: &std::fs::Metadata) -> Option<String> {
    let value = read_xattr(path)?;
    let mut parts = value.split(':');
    let (hash, size, mtime) = (parts.next()?, parts.next()?, parts.next()?);
    let cur_mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (size.parse::<u64>().ok()? == meta.len() && mtime.parse::<u128>().ok()? == cur_mtime)
        .then(|| hash.to_owned())
}

/// The memoised hash if the file has not changed since it was stamped.
fn memoised(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    memoised_with_meta(path, &meta)
}

/// Record `hash` (the file's content hash) on `path`. Best effort: a volume
/// without xattr support just loses the memo.
pub fn stamp(path: &Path, hash: &str) -> io::Result<()> {
    stamp_attr(path, XATTR_NAME, hash)
}

fn stamp_attr(path: &Path, attr: &str, hash: &str) -> io::Result<()> {
    let (size, mtime) = stat_stamp(path)?;
    let value = format!("{hash}:{size}:{mtime}");
    crate::platform::set_attr(path, attr, value.as_bytes())
}

fn memoised_attr(path: &Path, attr: &str) -> Option<String> {
    let value = String::from_utf8(crate::platform::get_attr(path, attr)?).ok()?;
    let mut parts = value.split(':');
    let (hash, size, mtime) = (parts.next()?, parts.next()?, parts.next()?);
    let (cur_size, cur_mtime) = stat_stamp(path).ok()?;
    (size.parse::<u64>().ok()? == cur_size && mtime.parse::<u128>().ok()? == cur_mtime)
        .then(|| hash.to_owned())
}

pub fn identity(path: &Path) -> io::Result<String> {
    if let Some(hash) = memoised(path) {
        return Ok(hash);
    }
    let hash = hash_file(path)?.to_hex().to_string();
    let _ = stamp(path, &hash);
    Ok(hash)
}

/// Identity of an `--extern` dependency for compilations that only read Rust
/// metadata (`cargo check` and non-LTO `lib`/`rlib` builds — never linking
/// `.rcgu.o` object files from dependencies).
///
/// For `.rlib` archives, hashes only `lib.rmeta` (plus `lib.rmeta-link` if
/// present) inside the `ar` archive and memoises it in `user.naspeed.rmeta`.
/// Editing a private function body in a dependency changes its `.rcgu.o`
/// member while leaving `lib.rmeta` identical, giving downstream crates an
/// early-cutoff cache hit (and skipping 90% of the bytes on cold hash).
/// Falls back to full-file `identity(path)` for non-`.rlib` files (`.rmeta`,
/// proc-macro `.dylib`/`.so`) or non-standard archives.
pub fn rmeta_identity(path: &Path) -> io::Result<String> {
    if path.extension().and_then(|e| e.to_str()) != Some("rlib") {
        return identity(path);
    }
    if let Some(hash) = memoised_attr(path, RMETA_XATTR_NAME) {
        return Ok(format!("rmeta:{hash}"));
    }
    match hash_rlib_rmeta(path)? {
        Some(hash) => {
            let _ = stamp_attr(path, RMETA_XATTR_NAME, &hash);
            Ok(format!("rmeta:{hash}"))
        }
        None => identity(path),
    }
}

/// Hash the `lib.rmeta` (and optional `lib.rmeta-link`) member(s) inside a
/// Unix `ar` archive (supports plain, BSD `#1/<len>`, and GNU `//` extended
/// member names). Returns `Ok(None)` if `path` is not a standard `ar` archive
/// or contains no `lib.rmeta` member.
fn hash_rlib_rmeta(path: &Path) -> io::Result<Option<String>> {
    let mut f = std::fs::File::open(path)?;
    let mut magic = [0u8; 8];
    if f.read_exact(&mut magic).is_err() || &magic != b"!<arch>\n" {
        return Ok(None);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"rmeta-v1\0");
    let mut found_rmeta = false;
    let mut found_rmeta_link = false;
    let mut gnu_names: Vec<u8> = Vec::new();
    let mut header = [0u8; 60];
    loop {
        match f.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        if &header[58..60] != b"`\n" {
            return Ok(None);
        }
        let size_str = std::str::from_utf8(&header[48..58]).ok().map(str::trim);
        let Some(member_size) = size_str.and_then(|s| s.parse::<u64>().ok()) else {
            return Ok(None);
        };
        let raw_name = std::str::from_utf8(&header[0..16])
            .unwrap_or("")
            .trim_end_matches(' ');
        let mut payload_size = member_size;
        let name: String = if let Some(len_str) = raw_name.strip_prefix("#1/") {
            let Some(name_len) = len_str.parse::<usize>().ok() else {
                return Ok(None);
            };
            if (name_len as u64) > member_size || name_len > 4096 {
                return Ok(None);
            }
            let mut nbuf = vec![0u8; name_len];
            f.read_exact(&mut nbuf)?;
            payload_size -= name_len as u64;
            while nbuf.last() == Some(&0) {
                nbuf.pop();
            }
            String::from_utf8_lossy(&nbuf).into_owned()
        } else if raw_name == "//" {
            if member_size <= 4 * 1024 * 1024 {
                gnu_names.resize(member_size as usize, 0);
                f.read_exact(&mut gnu_names)?;
                if member_size % 2 == 1 {
                    let _ = f.seek(SeekFrom::Current(1));
                }
                continue;
            }
            String::new()
        } else if let Some(off_str) = raw_name.strip_prefix('/')
            && !off_str.is_empty()
            && off_str.bytes().all(|b| b.is_ascii_digit())
        {
            let off = off_str.parse::<usize>().unwrap_or(usize::MAX);
            if off < gnu_names.len() {
                let tail = &gnu_names[off..];
                let end = tail
                    .iter()
                    .position(|&b| b == b'/' || b == b'\n')
                    .unwrap_or(tail.len());
                String::from_utf8_lossy(&tail[..end]).into_owned()
            } else {
                String::new()
            }
        } else {
            raw_name.trim_end_matches('/').to_owned()
        };

        if name == "lib.rmeta" || name == "lib.rmeta-link" {
            if name == "lib.rmeta" {
                found_rmeta = true;
            } else {
                found_rmeta_link = true;
            }
            hasher.update(name.as_bytes());
            hasher.update(b"\0");
            hasher.update(&payload_size.to_le_bytes());
            let mut limited = (&mut f).take(payload_size);
            hasher.update_reader(&mut limited)?;
            if member_size % 2 == 1 {
                let _ = f.seek(SeekFrom::Current(1));
            }
            if found_rmeta && found_rmeta_link {
                break;
            }
        } else {
            let skip = payload_size + (member_size % 2);
            f.seek(SeekFrom::Current(skip as i64))?;
        }
    }
    Ok(found_rmeta.then(|| hasher.finalize().to_hex().to_string()))
}

/// `identity` for a file the caller already opened (and checked): a miss
/// of the memo hashes `file` rather than opening `path` again.
pub fn identity_of_open(path: &Path, file: std::fs::File) -> io::Result<String> {
    if let Some(hash) = memoised(path) {
        return Ok(hash);
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    let hash = hasher.finalize().to_hex().to_string();
    let _ = stamp(path, &hash);
    Ok(hash)
}

/// Marks files naspeed restored from the store (not ones rustc wrote), so
/// `purge` can find exactly those.
pub const PLACED_XATTR: &str = "user.naspeed.placed";

pub fn mark_placed(path: &Path) -> io::Result<()> {
    crate::platform::set_attr(path, PLACED_XATTR, b"1")
}

pub fn is_placed(path: &Path) -> bool {
    crate::platform::get_attr(path, PLACED_XATTR).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_content_hash_and_memo_invalidates() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("libx.rmeta");
        std::fs::write(&p, b"one").unwrap();
        let first = identity(&p).unwrap();
        assert_eq!(first, blake3::hash(b"one").to_hex().to_string());

        // Rewriting changes size/mtime, so the stale memo must not be used.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&p, b"two!").unwrap();
        assert_eq!(
            identity(&p).unwrap(),
            blake3::hash(b"two!").to_hex().to_string()
        );
    }

    fn ar_member(name: &str, data: &[u8], bsd: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if bsd {
            let mut nbytes = name.as_bytes().to_vec();
            while !nbytes.len().is_multiple_of(4) {
                nbytes.push(0);
            }
            let total = nbytes.len() + data.len();
            let header = format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                format!("#1/{}", nbytes.len()),
                0,
                0,
                0,
                "100644",
                total
            );
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(&nbytes);
            out.extend_from_slice(data);
        } else {
            let header = format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                format!("{name}/"),
                0,
                0,
                0,
                "100644",
                data.len()
            );
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(data);
        }
        if out.len() % 2 == 1 {
            out.push(b'\n');
        }
        out
    }

    #[test]
    fn rmeta_identity_ignores_object_body_changes_in_bsd_and_gnu_rlibs() {
        let dir = tempfile::tempdir().unwrap();
        for bsd in [true, false] {
            let p = dir.path().join(format!("libfoo_{bsd}.rlib"));
            let mut v1 = b"!<arch>\n".to_vec();
            v1.extend_from_slice(&ar_member("__.SYMDEF", b"sym1", bsd));
            v1.extend_from_slice(&ar_member("lib.rmeta", b"META-BYTES", bsd));
            v1.extend_from_slice(&ar_member("foo.cgu0.rcgu.o", b"OBJ-BODY-V1", bsd));
            std::fs::write(&p, &v1).unwrap();
            let id1 = rmeta_identity(&p).unwrap();
            assert!(id1.starts_with("rmeta:"), "bsd={bsd}: {id1}");

            // Private body edit changes `.rcgu.o` and `__.SYMDEF` but keeps
            // `lib.rmeta` identical -> same rmeta_identity (early cutoff!).
            std::thread::sleep(std::time::Duration::from_millis(10));
            let mut v2 = b"!<arch>\n".to_vec();
            v2.extend_from_slice(&ar_member("__.SYMDEF", b"sym2-longer", bsd));
            v2.extend_from_slice(&ar_member("lib.rmeta", b"META-BYTES", bsd));
            v2.extend_from_slice(&ar_member("foo.cgu0.rcgu.o", b"OBJ-BODY-V2-CHANGED", bsd));
            std::fs::write(&p, &v2).unwrap();
            let id2 = rmeta_identity(&p).unwrap();
            assert_eq!(id1, id2);
            assert_ne!(identity(&p).unwrap(), id1);

            // Signature / inline change modifies `lib.rmeta` -> must flip!
            std::thread::sleep(std::time::Duration::from_millis(10));
            let mut v3 = b"!<arch>\n".to_vec();
            v3.extend_from_slice(&ar_member("lib.rmeta", b"META-BYTES-V2", bsd));
            v3.extend_from_slice(&ar_member("foo.cgu0.rcgu.o", b"OBJ-BODY-V2-CHANGED", bsd));
            std::fs::write(&p, &v3).unwrap();
            let id3 = rmeta_identity(&p).unwrap();
            assert_ne!(id1, id3);
        }
    }
}

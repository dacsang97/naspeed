//! blake3 helpers for files and directory trees.

use std::io;
use std::path::Path;

pub fn hash_file(path: &Path) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(path)?)?;
    Ok(hasher.finalize())
}

/// Hash a directory tree: sorted relative paths, file contents and symlink
/// targets. `skip` names (e.g. `.git`, `target`) are ignored at any depth.
pub fn hash_dir(root: &Path, skip: &[&str]) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hash_dir_into(root, root, skip, &mut hasher, &|p| hash_file(p))?;
    Ok(hasher.finalize())
}

/// Text files up to this size are path-normalised by `hash_dir_normalized`,
/// and build-script runs store them with their paths rewritten. Generated
/// code is often well over 1 MiB (Slint, bindgen); one limit for both keeps
/// a restored tree hashing like the original.
pub const TEXT_LIMIT: u64 = 64 * 1024 * 1024;

/// `hash_dir`, but UTF-8 files up to `TEXT_LIMIT` are hashed after `encode`
/// (placeholder substitution). A build script's `OUT_DIR`
/// restored into another target dir has its pkg-config/cmake files
/// rewritten to the new paths; this keeps its hash identical.
pub fn hash_dir_normalized(
    root: &Path,
    encode: &dyn Fn(&str) -> String,
) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hash_dir_into(root, root, &[], &mut hasher, &|p| {
        hash_file_normalized(p, encode)
    })?;
    Ok(hasher.finalize())
}

/// One file as `hash_dir_normalized` hashes it: UTF-8 up to `TEXT_LIMIT`
/// after `encode`, anything else as raw bytes.
pub fn hash_file_normalized(
    path: &Path,
    encode: &dyn Fn(&str) -> String,
) -> io::Result<blake3::Hash> {
    let len = std::fs::metadata(path)?.len();
    if len <= TEXT_LIMIT {
        let bytes = std::fs::read(path)?;
        return if let Ok(text) = std::str::from_utf8(&bytes) {
            Ok(blake3::hash(encode(text).as_bytes()))
        } else {
            Ok(blake3::hash(&bytes))
        };
    }
    hash_file(path)
}

/// Fast metadata-only signature of a directory tree (sorted relative paths,
/// file sizes, mtimes, inodes, and symlink targets). Returns `None` if any
/// file's mtime falls within the 2-second racy window so callers avoid
/// memoizing mid-write trees.
pub fn dir_stat_signature(root: &Path, skip: &[&str]) -> io::Result<Option<String>> {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(2))
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let mut hasher = blake3::Hasher::new();
    if !stat_dir_into(root, root, skip, cutoff, &mut hasher)? {
        return Ok(None);
    }
    Ok(Some(hasher.finalize().to_hex().to_string()))
}

fn stat_dir_into(
    root: &Path,
    dir: &Path,
    skip: &[&str],
    cutoff: std::time::SystemTime,
    hasher: &mut blake3::Hasher,
) -> io::Result<bool> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| skip.contains(&n)) {
            continue;
        }
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            hasher.update(b"D\0");
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
            if !stat_dir_into(root, &path, skip, cutoff, hasher)? {
                return Ok(false);
            }
        } else if file_type.is_symlink() {
            hasher.update(b"L\0");
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
            hasher.update(std::fs::read_link(&path)?.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
        } else if file_type.is_file() {
            let meta = entry.metadata()?;
            let modified = meta.modified()?;
            if modified >= cutoff {
                return Ok(false);
            }
            let mtime_ns = modified
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            hasher.update(b"F\0");
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
            hasher.update(&meta.len().to_le_bytes());
            hasher.update(&mtime_ns.to_le_bytes());
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                hasher.update(&meta.ino().to_le_bytes());
                hasher.update(&meta.ctime().to_le_bytes());
                hasher.update(&meta.ctime_nsec().to_le_bytes());
            }
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

fn hash_dir_into(
    root: &Path,
    dir: &Path,
    skip: &[&str],
    hasher: &mut blake3::Hasher,
    file_hash: &dyn Fn(&Path) -> io::Result<blake3::Hash>,
) -> io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| skip.contains(&n)) {
            continue;
        }
        let path = entry.path();
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            hasher.update(b"D\0");
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
            hash_dir_into(root, &path, skip, hasher, file_hash)?;
        } else if file_type.is_symlink() {
            hasher.update(b"L\0");
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
            hasher.update(std::fs::read_link(&path)?.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
        } else if file_type.is_file() {
            hasher.update(b"F\0");
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update(b"\0");
            hasher.update(file_hash(&path)?.as_bytes());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_hash_tracks_content_and_names_but_skips() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for d in [a.path(), b.path()] {
            std::fs::create_dir_all(d.join("src")).unwrap();
            std::fs::write(d.join("src/lib.rs"), "fn x() {}").unwrap();
        }
        std::fs::create_dir_all(b.path().join(".git")).unwrap();
        std::fs::write(b.path().join(".git/HEAD"), "ref").unwrap();
        let skip = [".git"];
        assert_eq!(
            hash_dir(a.path(), &skip).unwrap(),
            hash_dir(b.path(), &skip).unwrap()
        );
        std::fs::write(b.path().join("src/lib.rs"), "fn y() {}").unwrap();
        assert_ne!(
            hash_dir(a.path(), &skip).unwrap(),
            hash_dir(b.path(), &skip).unwrap()
        );
    }
}

//! Replace byte-identical files across target dirs with clones of one copy.
//!
//! Most rlib/rmeta built before naspeed are not byte-identical across
//! target dirs (rmeta embeds its `OUT_DIR`), so this mainly recovers build
//! script output and other identical blobs; the big saving comes from
//! rebuilding through the store.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use filetime::FileTime;

use crate::store::content_hash::hash_file;
use crate::store::cow_copy;
use crate::store::physical_usage::private_size;
use crate::wrapper::extern_identity::{PLACED_XATTR, XATTR_NAME};

pub const MIN_SIZE: u64 = 64 * 1024;
const DEDUP_TMP_PREFIX: &str = ".naspeed-dedup-";

#[derive(Debug, Default, Clone)]
pub struct DedupStats {
    pub candidates: usize,
    pub replaced: usize,
    pub bytes_freed: u64,
}

fn walk(dir: &Path, dry_run: bool, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Ok(t) = e.file_type() else { continue };
        let path = e.path();
        if t.is_dir() {
            walk(&path, dry_run, out);
        } else if t.is_file() {
            if e.file_name()
                .to_string_lossy()
                .starts_with(DEDUP_TMP_PREFIX)
            {
                // Clean up temp files left by a crashed earlier dedup instead
                // of treating them as dedup keepers.
                if !dry_run {
                    let _ = std::fs::remove_file(&path);
                }
                continue;
            }
            if let Ok(m) = e.metadata()
                && m.len() >= MIN_SIZE
            {
                out.push((path, m.len()));
            }
        }
    }
}

fn copy_xattrs(from: &Path, to: &Path) {
    for name in [XATTR_NAME, PLACED_XATTR] {
        if let Some(value) = crate::platform::get_attr(from, name) {
            let _ = crate::platform::set_attr(to, name, &value);
        }
    }
}

/// Clone `keeper` over `dup` keeping `dup`'s mode, mtime and atime (cargo
/// compares mtimes; changing them would cause rebuilds).
fn replace_with_clone(keeper: &Path, dup: &Path) -> std::io::Result<()> {
    let meta = std::fs::metadata(dup)?;
    let tmp = dup.with_file_name(format!(
        ".naspeed-dedup-{}-{}",
        std::process::id(),
        dup.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    let _ = std::fs::remove_file(&tmp);
    if !cow_copy::try_clone_only(keeper, &tmp)? {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::other("volume does not support clones"));
    }
    copy_xattrs(dup, &tmp);
    // Times before the mode: setting times needs write access, which a
    // read-only mode takes away on Windows.
    filetime::set_file_times(
        &tmp,
        FileTime::from_last_access_time(&meta),
        FileTime::from_last_modification_time(&meta),
    )?;
    std::fs::set_permissions(&tmp, meta.permissions())?;
    std::fs::rename(&tmp, dup).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `dirs` must already be locked against cargo by the caller.
pub fn dedup(dirs: &[PathBuf], dry_run: bool) -> Result<DedupStats> {
    let mut stats = DedupStats::default();
    // Partition by filesystem device so cross-volume files never attempt
    // clones across mount boundaries (and same-volume pairs still dedup).
    let mut by_dev: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    for dir in dirs {
        let dev = crate::platform::device_of(dir).unwrap_or(0);
        by_dev.entry(dev).or_default().push(dir.clone());
    }
    for dev_dirs in by_dev.into_values() {
        let mut files = Vec::new();
        for dir in &dev_dirs {
            walk(dir, dry_run, &mut files);
        }
        let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
        for (path, size) in files {
            by_size.entry(size).or_default().push(path);
        }
        for (size, paths) in by_size {
            if paths.len() < 2 {
                continue;
            }
            // Check private_size before hashing: if every file in this size
            // bucket is already fully shared (e.g., store clones), skip reading
            // and hashing GBs of data for zero gain.
            let sized: Vec<(PathBuf, Option<u64>)> = paths
                .into_iter()
                .map(|p| {
                    let priv_sz = private_size(&p);
                    (p, priv_sz)
                })
                .collect();
            if sized.iter().all(|(_, p)| *p == Some(0)) {
                continue;
            }
            let mut by_hash: HashMap<blake3::Hash, Vec<(PathBuf, Option<u64>)>> = HashMap::new();
            for (p, priv_sz) in sized {
                if let Ok(h) = hash_file(&p) {
                    by_hash.entry(h).or_default().push((p, priv_sz));
                }
            }
            for (_, mut group) in by_hash {
                if group.len() < 2 {
                    continue;
                }
                // Prefer an already-shared file (private_size == Some(0), such
                // as a store clone) as the keeper so unshared copies clone from
                // it and actually release their private blocks.
                group.sort_by(|a, b| {
                    let a_shared = a.1 == Some(0);
                    let b_shared = b.1 == Some(0);
                    b_shared.cmp(&a_shared).then_with(|| a.0.cmp(&b.0))
                });
                let (keeper, _) = group.remove(0);
                for (dup, priv_sz) in group {
                    if priv_sz == Some(0) {
                        continue;
                    }
                    let reclaimable = priv_sz.unwrap_or(size);
                    stats.candidates += 1;
                    if dry_run {
                        stats.bytes_freed += reclaimable;
                        continue;
                    }
                    if replace_with_clone(&keeper, &dup).is_ok() {
                        stats.replaced += 1;
                        stats.bytes_freed += reclaimable;
                    }
                }
            }
        }
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedups_and_keeps_metadata() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a/debug/build/x-1/out");
        let b = t.path().join("b/debug/build/x-1/out");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let blob = vec![42u8; 200 * 1024];
        std::fs::write(a.join("gen.rs"), &blob).unwrap();
        std::fs::write(b.join("gen.rs"), &blob).unwrap();
        let old = FileTime::from_unix_time(1_600_000_000, 0);
        filetime::set_file_mtime(b.join("gen.rs"), old).unwrap();
        crate::platform::set_mode(&b.join("gen.rs"), 0o600).unwrap();
        let mode = crate::platform::mode_of(&std::fs::metadata(b.join("gen.rs")).unwrap());

        let stats = dedup(&[t.path().join("a"), t.path().join("b")], false).unwrap();
        if !cow_copy::supports_clone(t.path()) {
            return;
        }
        assert_eq!(stats.replaced, 1);
        let meta = std::fs::metadata(b.join("gen.rs")).unwrap();
        assert_eq!(FileTime::from_last_modification_time(&meta), old);
        assert_eq!(crate::platform::mode_of(&meta), mode);
        assert_eq!(std::fs::read(b.join("gen.rs")).unwrap(), blob);
        assert_eq!(private_size(&b.join("gen.rs")).unwrap_or(0), 0);
    }
}

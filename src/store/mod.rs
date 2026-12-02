//! Content-addressed store, one per volume.
//!
//! ```text
//! <root>/objects/<2>/<blake3>        immutable, read-only file content
//! <root>/entries/<2>/<key>.json      outputs of one cached rustc call
//! <root>/manifests/<2>/<tier1>.json  env-dep names seen for a tier-1 key
//! <root>/locks/<tier1>.lock          one compile per key at a time
//! <root>/store.lock                  shared: wrappers; exclusive: gc
//! <root>/index.sqlite                entry sizes, last use, hit counts
//! <root>/usage.log                   append-only hits/misses/target dirs
//! <root>/tests/<2>/<key>.json        cached passing test-binary runs
//! <root>/memo/                       source-tree hash memo
//! <root>/tmp/
//! <root>/staging/<exec>/                private per-execution dir; lease id = exec id
//! <root>/views/<project>/<view>/        per-worktree view bookkeeping
//! ```
//!
//! Objects are written before the entry that references them; gc leaves
//! unreferenced objects alone for a grace period so an in-flight writer's
//! objects are never collected.

pub mod action_cache;
#[cfg(windows)]
mod block_clone;
pub mod content_hash;
pub mod cow_copy;
pub mod key_lock;
pub mod lease;
pub mod path_placeholders;
pub mod physical_usage;
pub mod tree;
pub mod usage_log;
pub mod volume_root;

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::CowMode;
use key_lock::{FileLock, Mode};

pub const ENTRY_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputFile {
    /// File name inside rustc's `--out-dir`.
    pub name: String,
    pub object: String,
    pub size: u64,
    pub mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DepInfoFile {
    pub name: String,
    /// Placeholder-encoded `.d` text.
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub version: u32,
    pub key: String,
    pub tier1: String,
    pub crate_name: String,
    pub outputs: Vec<OutputFile>,
    pub dep_info: Option<DepInfoFile>,
    /// Placeholder-encoded rustc stdout / stderr, replayed on hit.
    pub stdout: String,
    pub stderr: String,
    pub created: u64,
    /// Build-script runs only: small text files that mention this target
    /// dir (pkg-config, cmake configs), stored placeholder-encoded. `name`
    /// is relative to `OUT_DIR`, like `outputs[].name`.
    #[serde(default)]
    pub texts: Vec<DepInfoFile>,
    /// Build-script runs only: (relative path, placeholder-encoded target).
    #[serde(default)]
    pub symlinks: Vec<(String, String)>,
    /// Build-script runs only: every directory, so empty ones come back too.
    #[serde(default)]
    pub dirs: Vec<String>,
    /// Wall time of the rustc / build-script run that produced the entry;
    /// what a hit saves (0 for entries written before it was recorded).
    #[serde(default)]
    pub compile_ms: u64,
}

impl Entry {
    pub fn size(&self) -> u64 {
        self.outputs.iter().map(|o| o.size).sum()
    }
}

/// Maximum distinct `env_deps` variants kept per tier-1 manifest (so switching
/// branches/worktrees with different `mod`/`include!` file sets doesn't clobber
/// the other branch's manifest).
pub const MAX_MANIFEST_VARIANTS: usize = 8;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub env_deps: Vec<String>,
    /// Previous distinct `env_deps` sets observed under this tier-1 key,
    /// newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<Vec<String>>,
}

impl Manifest {
    pub fn new(env_deps: Vec<String>) -> Self {
        Manifest {
            env_deps,
            variants: Vec::new(),
        }
    }

    /// Iterate every recorded `env_deps` set (newest primary set first, then
    /// historical variants).
    pub fn all_env_deps(&self) -> impl Iterator<Item = &[String]> {
        std::iter::once(self.env_deps.as_slice())
            .chain(self.variants.iter().map(Vec::as_slice))
    }

    /// Merge `previous`'s `env_deps` sets behind `self.env_deps`, keeping up
    /// to `MAX_MANIFEST_VARIANTS` total distinct sets.
    pub fn merge_previous(&mut self, previous: &Manifest) {
        for prev in previous.all_env_deps() {
            if prev.is_empty() || prev == self.env_deps.as_slice() {
                continue;
            }
            if self.variants.iter().any(|v| v.as_slice() == prev) {
                continue;
            }
            if self.variants.len() + 1 >= MAX_MANIFEST_VARIANTS {
                break;
            }
            self.variants.push(prev.to_vec());
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    pub root: PathBuf,
    pub cow_mode: CowMode,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn sharded(dir: &Path, name: &str, ext: &str) -> PathBuf {
    let shard = name.get(..2).unwrap_or("xx");
    dir.join(shard).join(format!("{name}{ext}"))
}

fn write_atomic(path: &Path, bytes: &[u8], tmp_dir: &Path) -> io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = tmp_dir.join(format!(
        "w.{}.{}.{seq}.{}",
        std::process::id(),
        now_nanos(),
        path.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_nanos()
}

impl Store {
    /// Open (creating the layout if needed) an existing store root.
    pub fn open(root: &Path, cow_mode: CowMode) -> Result<Store> {
        // Fast path: once the newest layout directory (`views`) and `objects`
        // exist, skip 12 `create_dir_all` syscalls on every rustc invocation.
        if !(root.join("views").is_dir() && root.join("objects").is_dir()) {
            for sub in [
                "objects",
                "entries",
                "manifests",
                "locks",
                "tmp",
                "memo",
                "tests",
                "actions",
                "trees",
                "leases",
                "staging",
                "views",
            ] {
                std::fs::create_dir_all(root.join(sub))
                    .with_context(|| format!("create {}", root.join(sub).display()))?;
            }
        }
        Ok(Store {
            root: root.to_path_buf(),
            cow_mode,
        })
    }

    pub fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }
    pub fn entries_dir(&self) -> PathBuf {
        self.root.join("entries")
    }
    pub fn manifests_dir(&self) -> PathBuf {
        self.root.join("manifests")
    }
    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }
    pub fn memo_dir(&self) -> PathBuf {
        self.root.join("memo")
    }
    pub fn tests_dir(&self) -> PathBuf {
        self.root.join("tests")
    }
    pub fn actions_dir(&self) -> PathBuf {
        self.root.join("actions")
    }
    pub fn trees_dir(&self) -> PathBuf {
        self.root.join("trees")
    }
    pub fn leases_dir(&self) -> PathBuf {
        self.root.join("leases")
    }
    pub fn index_path(&self) -> PathBuf {
        self.root.join("index.sqlite")
    }

    pub fn object_path(&self, hash: &str) -> PathBuf {
        sharded(&self.objects_dir(), hash, "")
    }
    pub fn entry_path(&self, key: &str) -> PathBuf {
        sharded(&self.entries_dir(), key, ".json")
    }
    pub fn manifest_path(&self, tier1: &str) -> PathBuf {
        sharded(&self.manifests_dir(), tier1, ".json")
    }
    pub fn test_result_path(&self, key: &str) -> PathBuf {
        sharded(&self.tests_dir(), key, ".json")
    }
    /// Action-result record under `actions/<2>/<key>.json`.
    pub fn action_path(&self, key: &str) -> PathBuf {
        sharded(&self.actions_dir(), key, ".json")
    }
    /// Output-tree record under `trees/<2>/<digest>.json`.
    pub fn tree_path(&self, digest: &str) -> PathBuf {
        sharded(&self.trees_dir(), digest, ".json")
    }
    /// Lease directory for one action key (`leases/<key>/`).
    pub fn lease_dir(&self, key: &str) -> PathBuf {
        self.leases_dir().join(key)
    }
    /// Per-action-key write lock inside the key's lease dir.
    pub fn action_lock_path(&self, key: &str) -> PathBuf {
        self.lease_dir(key).join("write.lock")
    }
    /// Private execution dirs: `staging/<lease-id>/` on the store volume.
    pub fn staging_dir(&self) -> PathBuf {
        self.root.join("staging")
    }
    /// Per-worktree view bookkeeping: `views/<project>/<view>/manifest.json`.
    pub fn views_dir(&self) -> PathBuf {
        self.root.join("views")
    }

    pub fn shared_lock(&self) -> io::Result<FileLock> {
        key_lock::lock(&self.root.join("store.lock"), Mode::Shared)
    }
    pub fn exclusive_lock(&self) -> io::Result<FileLock> {
        key_lock::lock(&self.root.join("store.lock"), Mode::Exclusive)
    }
    pub fn try_exclusive_lock(&self) -> io::Result<Option<FileLock>> {
        key_lock::try_lock(&self.root.join("store.lock"), Mode::Exclusive)
    }
    pub fn key_lock(&self, tier1: &str) -> io::Result<FileLock> {
        key_lock::lock(
            &self.root.join("locks").join(format!("{tier1}.lock")),
            Mode::Exclusive,
        )
    }
    pub fn try_key_lock(&self, tier1: &str) -> io::Result<Option<FileLock>> {
        key_lock::try_lock(
            &self.root.join("locks").join(format!("{tier1}.lock")),
            Mode::Exclusive,
        )
    }

    pub fn read_entry(&self, key: &str) -> Option<Entry> {
        let text = std::fs::read(self.entry_path(key)).ok()?;
        let entry: Entry = serde_json::from_slice(&text).ok()?;
        (entry.version == ENTRY_VERSION && entry.key == key).then_some(entry)
    }

    /// Write `bytes` to a store file through `tmp/` (atomic rename).
    pub fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        write_atomic(path, bytes, &self.tmp_dir())?;
        Ok(())
    }

    pub fn write_entry(&self, entry: &Entry) -> Result<()> {
        let bytes = serde_json::to_vec(entry)?;
        write_atomic(&self.entry_path(&entry.key), &bytes, &self.tmp_dir())?;
        Ok(())
    }

    pub fn remove_entry(&self, key: &str) {
        let _ = std::fs::remove_file(self.entry_path(key));
    }

    pub fn read_manifest(&self, tier1: &str) -> Option<Manifest> {
        let text = std::fs::read(self.manifest_path(tier1)).ok()?;
        serde_json::from_slice(&text).ok()
    }

    pub fn write_manifest(&self, tier1: &str, manifest: &Manifest) -> Result<()> {
        let mut merged = manifest.clone();
        if let Some(prev) = self.read_manifest(tier1) {
            merged.merge_previous(&prev);
        }
        let bytes = serde_json::to_vec(&merged)?;
        write_atomic(&self.manifest_path(tier1), &bytes, &self.tmp_dir())?;
        Ok(())
    }

    /// Put `src`'s content into `objects/` (cloned, so free on CoW volumes)
    /// and return its hash and size. Existing objects are reused.
    pub fn ingest_object(&self, src: &Path) -> Result<(String, u64)> {
        self.ingest(src, None, false)
    }

    /// Like `ingest_object`, reusing a `(blake3_hex, size)` already computed
    /// while streaming `src` (e.g., fused with baked-path scanning). When
    /// `verify` is set, an existing digest path is verified before reuse and a
    /// corrupt same-size object is replaced atomically.
    pub(crate) fn ingest_object_prehashed(
        &self,
        src: &Path,
        prehashed: Option<(String, u64)>,
        verify: bool,
    ) -> Result<(String, u64)> {
        self.ingest(src, prehashed, verify)
    }

    fn ingest(
        &self,
        src: &Path,
        prehashed: Option<(String, u64)>,
        verify: bool,
    ) -> Result<(String, u64)> {
        let src_meta = std::fs::metadata(src)?;
        let (hash, size) = match prehashed {
            Some((hash, size)) if size == src_meta.len() => (hash, size),
            _ => {
                let hash = content_hash::hash_file(src)
                    .with_context(|| format!("hash {}", src.display()))?
                    .to_hex()
                    .to_string();
                (hash, src_meta.len())
            }
        };
        let dst = self.object_path(&hash);
        if if verify {
            action_cache::verify_object(self, &hash, size)
        } else {
            std::fs::metadata(&dst).is_ok_and(|m| m.len() == size)
        } {
            return Ok((hash, size));
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.tmp_path("o");
        // Hardlink mode still stores an independent copy: target files must
        // never share an inode with the objects they were built from.
        let mode = match self.cow_mode {
            CowMode::Hardlink => CowMode::Auto,
            other => other,
        };
        cow_copy::clone_or_copy(src, &tmp, mode)
            .with_context(|| format!("store {}", src.display()))?;
        // Read-only, exec bits kept: binaries must run from the CAS.
        let mode = crate::platform::mode_of(&src_meta) & !0o222;
        if let Err(e) = crate::platform::set_mode(&tmp, mode) {
            let _ = crate::platform::remove_file(&tmp);
            return Err(e.into());
        }
        place_object(&tmp, &dst, size, verify)?;
        Ok((hash, size))
    }

    /// Move a fully written, hash-verified file from `tmp/` into `objects/`.
    pub fn install_object(&self, tmp: &Path, hash: &str) -> Result<()> {
        let dst = self.object_path(hash);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Strip write bits, keep the rest (exec bits included).
        let meta = std::fs::metadata(tmp)?;
        let mode = crate::platform::mode_of(&meta) & !0o222;
        crate::platform::set_mode(tmp, mode)?;
        place_object(tmp, &dst, meta.len(), false)?;
        Ok(())
    }

    /// A fresh, unique path under `tmp/`. The counter keeps two threads of
    /// one process apart when the clock's resolution gives them the same
    /// nanoseconds (it does on macOS): sharing a temp file would let one
    /// thread rename the other's bytes into place under its own hash.
    pub fn tmp_path(&self, prefix: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.tmp_dir().join(format!(
            "{prefix}.{}.{}.{seq}",
            std::process::id(),
            now_nanos()
        ))
    }

    /// True when the store's volume has less than `min_pct` percent free.
    /// Unknown free space (the call failed) counts as enough room.
    pub fn low_on_disk(&self, min_pct: f64) -> bool {
        disk_below(&self.root, min_pct)
    }

    /// Refuse to ingest while the volume is nearly full. Cloned objects cost
    /// nothing now but keep their blocks once rustc replaces the target/
    /// copy, so storing on a full volume is what fills it the rest of the way.
    pub fn ensure_room(&self, min_pct: f64) -> Result<()> {
        if self.low_on_disk(min_pct) {
            anyhow::bail!("less than {min_pct}% free on the store's volume (min_free_disk_pct)");
        }
        Ok(())
    }

    pub fn append_usage(&self, record: &usage_log::Record) {
        usage_log::append(&self.root, record);
    }
}

/// Whether the volume holding `dir` has less than `min_pct` percent free.
pub fn disk_below(dir: &Path, min_pct: f64) -> bool {
    if min_pct <= 0.0 {
        return false;
    }
    match crate::platform::disk_space(dir) {
        Some((avail, total)) if total > 0 => (avail as f64) < (total as f64) * min_pct / 100.0,
        _ => false,
    }
}

/// Rename a finished object into place. Objects are content-addressed, so a
/// concurrent writer that got there first (Windows refuses to replace its
/// read-only file) leaves exactly the bytes we wanted — unless `replace` is
/// set (healing a corrupt same-size object), in which case we clear read-only
/// on `dst` and retry.
fn place_object(tmp: &Path, dst: &Path, size: u64, replace: bool) -> std::io::Result<()> {
    match std::fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(e) if replace => {
            let _ = crate::platform::set_mode(dst, 0o644);
            let _ = crate::platform::remove_file(dst);
            match std::fs::rename(tmp, dst) {
                Ok(()) => Ok(()),
                Err(_) => {
                    let _ = crate::platform::remove_file(tmp);
                    Err(e)
                }
            }
        }
        Err(_) if std::fs::metadata(dst).is_ok_and(|m| m.len() == size) => {
            let _ = crate::platform::remove_file(tmp);
            Ok(())
        }
        Err(e) => {
            let _ = crate::platform::remove_file(tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_guard_follows_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), CowMode::Auto).unwrap();
        // 0 turns the guard off; demanding more than 100% free always trips it.
        assert!(!store.low_on_disk(0.0));
        assert!(store.ensure_room(0.0).is_ok());
        assert!(store.low_on_disk(100.1));
        assert!(store.ensure_room(100.1).is_err());
    }

    #[test]
    fn placing_over_an_existing_read_only_object_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("obj");
        std::fs::write(&dst, b"same").unwrap();
        crate::platform::set_mode(&dst, 0o444).unwrap();
        let tmp = dir.path().join("tmp");
        std::fs::write(&tmp, b"same").unwrap();
        crate::platform::set_mode(&tmp, 0o444).unwrap();
        place_object(&tmp, &dst, 4, false).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"same");
        assert!(!tmp.exists());
        crate::platform::remove_file(&dst).unwrap();
        assert!(!dst.exists());
    }
}

//! `ns cache import`: merge an export dir into the store.
//!
//! Everything in the dir is untrusted (a restored cache archive, possibly
//! truncated or tampered with). Each entry must pass the same checks as one
//! from a peer (`remote::validate_entry`: key, paths inside the out dir,
//! plain modes) and come with a valid manifest. Each object, raw or zstd, is
//! decompressed or copied into `tmp/`, checked against its blake3 and size,
//! and only then renamed into `objects/`; a bad one never enters the store.
//! An entry is written only after all of its objects are in, so an import
//! that stops half-way, or meets a corrupt record, leaves complete entries
//! or none, never one that points at a missing or wrong object.
//!
//! Objects are verified on every core. Entries, objects, manifests and memo
//! files the store already has are left alone. Imported entries are
//! registered in `index.sqlite` with their exported `last_used`, so `gc`'s
//! LRU and the next export keep the original order.

use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use rusqlite::params;

use super::{LAST_USED_FILE, hex_stem, is_hex_name, walk_files, write_atomic};
use crate::config::CowMode;
use crate::remote::compression::{self, CopyError};
use crate::remote::{validate_entry, validate_manifest};
use crate::store::physical_usage::human;
use crate::store::{Entry, Manifest, Store, content_hash, cow_copy, usage_log};

/// Memo files are a few hundred bytes; anything big is not ours.
const MEMO_MAX_BYTES: u64 = 64 * 1024;
/// Upper bound on verification threads.
const MAX_THREADS: usize = 8;

#[derive(Debug, Default)]
struct ImportReport {
    entries: usize,
    entries_present: usize,
    /// Entry files that do not parse or fail validation.
    invalid: usize,
    /// Valid entries left out because an object or the manifest is missing
    /// or bad.
    incomplete: usize,
    objects_copied: usize,
    objects_compressed: usize,
    objects_present: usize,
    objects_missing: usize,
    objects_corrupt: usize,
    bytes_copied: u64,
    memo: usize,
}

/// What happened to one object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectState {
    /// In the store (already, or imported and verified now).
    Ready,
    /// Neither `<hash>` nor `<hash>.zst` is in the dir.
    Missing,
    /// In the dir, but it does not decompress to its hash and size.
    Corrupt,
}

fn read_last_used(dir: &Path) -> HashMap<String, i64> {
    let text = std::fs::read_to_string(dir.join(LAST_USED_FILE)).unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let (key, ts) = line.split_once('\t')?;
            Some((key.to_owned(), ts.trim().parse().ok()?))
        })
        .filter(|(key, _)| is_hex_name(key))
        .collect()
}

/// Parse an exported entry file; `None` unless it is a well-formed entry for
/// exactly the key its file name claims that only writes inside its out dir.
fn read_entry(path: &Path) -> Option<Entry> {
    let key = hex_stem(path)?;
    let entry: Entry = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    validate_entry(&entry, &key, None).ok()?;
    Some(entry)
}

/// The manifest `tier1` from the dir, if it parses and passes the checks a
/// peer's manifest must pass.
fn read_manifest(src: &Store, tier1: &str) -> Option<Manifest> {
    let path = src.manifest_path(tier1);
    if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    validate_manifest(&manifest).ok()?;
    Some(manifest)
}

/// A regular file (never a symlink planted in a restored archive).
fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Bring object `hash` from the dir into the store, verified. Returns its
/// state and whether it came compressed.
fn import_object(
    store: &Store,
    src: &Store,
    hash: &str,
    size: u64,
    mode: CowMode,
) -> Result<(ObjectState, bool)> {
    let raw = src.object_path(hash);
    let mut zst = raw.clone().into_os_string();
    zst.push(compression::SUFFIX);
    let zst = PathBuf::from(zst);
    let compressed = is_plain_file(&zst);
    let from = if compressed {
        zst
    } else if is_plain_file(&raw) {
        raw
    } else {
        return Ok((ObjectState::Missing, false));
    };
    let tmp = store.tmp_path("import");
    let verified = if compressed {
        decompress_verified(&from, &tmp, hash, size)
    } else {
        clone_verified(&from, &tmp, hash, size, mode)
    };
    match verified {
        Ok(true) => {
            store.install_object(&tmp, hash).inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })?;
            Ok((ObjectState::Ready, compressed))
        }
        Ok(false) => {
            let _ = std::fs::remove_file(&tmp);
            // Drop it from the dir too, so the next export into this dir
            // writes a good copy instead of keeping the bad one.
            let _ = std::fs::remove_file(&from);
            Ok((ObjectState::Corrupt, compressed))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Decompress `from` into `tmp`; false when it is not object `hash`.
fn decompress_verified(from: &Path, tmp: &Path, hash: &str, size: u64) -> Result<bool> {
    let file = std::fs::File::open(from).with_context(|| format!("open {}", from.display()))?;
    let mut out = BufWriter::with_capacity(
        compression::BUF_BYTES,
        std::fs::File::create(tmp).with_context(|| format!("create {}", tmp.display()))?,
    );
    let Ok(mut dec) = compression::decoder(file) else {
        return Ok(false);
    };
    match compression::copy_verified(&mut dec, &mut out, hash, size, &mut |_| Ok(())) {
        Ok(()) => {
            out.flush()?;
            Ok(true)
        }
        // A truncated or corrupt frame reads as an error from the decoder.
        Err(CopyError::Read(_) | CopyError::Mismatch { .. }) => Ok(false),
        Err(e @ CopyError::Write(_)) => {
            Err(anyhow::Error::new(e).context(format!("write {}", tmp.display())))
        }
    }
}

/// Clone (free on a CoW volume) or copy `from` into `tmp`, then hash the
/// copy; false when it is not object `hash`.
fn clone_verified(from: &Path, tmp: &Path, hash: &str, size: u64, mode: CowMode) -> Result<bool> {
    if std::fs::metadata(from).map(|m| m.len()).unwrap_or(u64::MAX) != size {
        return Ok(false);
    }
    // Store objects must never share an inode with a file outside the store.
    let mode = match mode {
        CowMode::Hardlink => CowMode::Auto,
        other => other,
    };
    cow_copy::clone_or_copy(from, tmp, mode).with_context(|| format!("copy {}", from.display()))?;
    if std::fs::metadata(tmp)?.len() != size {
        return Ok(false);
    }
    let got = content_hash::hash_file(tmp).with_context(|| format!("hash {}", tmp.display()))?;
    Ok(got.to_hex().as_str() == hash)
}

/// Import `objects` on every core.
fn import_objects(
    store: &Store,
    src: &Store,
    objects: &[(String, u64)],
    mode: CowMode,
) -> Result<HashMap<String, (ObjectState, bool)>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, MAX_THREADS)
        .min(objects.len().max(1));
    let next = AtomicUsize::new(0);
    let results = Mutex::new(HashMap::with_capacity(objects.len()));
    let first_error = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((hash, size)) = objects.get(i) else {
                        break;
                    };
                    match import_object(store, src, hash, *size, mode) {
                        Ok(state) => {
                            results
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(hash.clone(), state);
                        }
                        Err(e) => {
                            first_error
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert(e);
                            next.store(objects.len(), Ordering::Relaxed);
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = first_error.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(e);
    }
    Ok(results.into_inner().unwrap_or_else(|e| e.into_inner()))
}

/// Copy memo files the store does not have yet.
fn import_memo(store: &Store, src: &Store) -> Result<usize> {
    let mut files = Vec::new();
    walk_files(&src.memo_dir(), &mut files);
    let mut n = 0;
    for from in files {
        let Ok(rel) = from.strip_prefix(src.memo_dir()) else {
            continue;
        };
        let safe = rel.components().all(|c| match c {
            Component::Normal(name) => !name.to_string_lossy().starts_with('.'),
            _ => false,
        });
        let dst = store.memo_dir().join(rel);
        if !safe
            || dst.exists()
            || std::fs::metadata(&from).map_or(true, |m| m.len() > MEMO_MAX_BYTES)
        {
            continue;
        }
        let bytes = std::fs::read(&from).with_context(|| format!("read {}", from.display()))?;
        write_atomic(&dst, &bytes)?;
        n += 1;
    }
    Ok(n)
}

/// Copy cached test results the store does not have; each must parse and
/// carry the key it is named after.
fn import_tests(store: &Store, src: &Store) -> Result<usize> {
    let mut files = Vec::new();
    walk_files(&src.tests_dir(), &mut files);
    let mut n = 0;
    for from in files {
        let Some(key) = hex_stem(&from) else {
            continue;
        };
        let dst = store.test_result_path(&key);
        if dst.exists() {
            continue;
        }
        let bytes = std::fs::read(&from).with_context(|| format!("read {}", from.display()))?;
        let valid = serde_json::from_slice::<crate::testcache::TestResult>(&bytes)
            .is_ok_and(|r| r.key == key && r.version == crate::testcache::TEST_RESULT_VERSION);
        if valid {
            write_atomic(&dst, &bytes)?;
            n += 1;
        }
    }
    Ok(n)
}

pub fn run(root: &Path, dir: &Path, cow_mode: CowMode) -> Result<()> {
    let store = Store::open(root, cow_mode)?;
    // Exclusive: index.sqlite is only written under the exclusive lock.
    let _lock = store.exclusive_lock().context("lock store")?;
    let src = Store {
        root: dir.to_path_buf(),
        cow_mode,
    };
    let last_used = read_last_used(dir);
    let mut report = ImportReport::default();

    // Pass 1: entries and manifests (small, checked one by one).
    let mut files = Vec::new();
    walk_files(&src.entries_dir(), &mut files);
    files.sort();
    let mut candidates: Vec<(Entry, Option<Manifest>)> = Vec::new();
    for path in files {
        if hex_stem(&path).is_none() {
            continue;
        }
        let Some(entry) = read_entry(&path) else {
            report.invalid += 1;
            continue;
        };
        if store.read_entry(&entry.key).is_some() {
            report.entries_present += 1;
            continue;
        }
        let manifest = if store.read_manifest(&entry.tier1).is_some() {
            None
        } else if let Some(m) = read_manifest(&src, &entry.tier1) {
            Some(m)
        } else {
            // Unreachable without its manifest: not worth the objects.
            report.incomplete += 1;
            continue;
        };
        candidates.push((entry, manifest));
    }

    // Pass 2: the objects those entries need, verified in parallel.
    let mut needed: HashMap<String, u64> = HashMap::new();
    let mut states: HashMap<String, (ObjectState, bool)> = HashMap::new();
    for (entry, _) in &candidates {
        for o in &entry.outputs {
            if states.contains_key(&o.object) || needed.contains_key(&o.object) {
                continue;
            }
            if std::fs::metadata(store.object_path(&o.object)).is_ok_and(|m| m.len() == o.size) {
                states.insert(o.object.clone(), (ObjectState::Ready, false));
                report.objects_present += 1;
            } else {
                needed.insert(o.object.clone(), o.size);
            }
        }
    }
    let mut needed: Vec<(String, u64)> = needed.into_iter().collect();
    // Biggest first: the long ones start early and the tail stays short.
    needed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let imported = import_objects(&store, &src, &needed, cow_mode)?;
    for (hash, size) in &needed {
        let (state, compressed) = imported
            .get(hash)
            .copied()
            .unwrap_or((ObjectState::Missing, false));
        match state {
            ObjectState::Ready => {
                report.objects_copied += 1;
                report.bytes_copied += size;
                if compressed {
                    report.objects_compressed += 1;
                }
            }
            ObjectState::Missing => report.objects_missing += 1,
            ObjectState::Corrupt => report.objects_corrupt += 1,
        }
    }
    states.extend(imported);

    // Pass 3: entries whose objects all made it, manifest before entry.
    let mut registered: Vec<(Entry, i64)> = Vec::new();
    for (entry, manifest) in candidates {
        let complete = entry.outputs.iter().all(|o| {
            states
                .get(&o.object)
                .is_some_and(|(s, _)| *s == ObjectState::Ready)
        });
        if !complete {
            report.incomplete += 1;
            continue;
        }
        if let Some(manifest) = &manifest {
            store.write_manifest(&entry.tier1, manifest)?;
        }
        store.write_entry(&entry)?;
        let used = last_used
            .get(&entry.key)
            .copied()
            .unwrap_or(entry.created as i64);
        registered.push((entry, used));
        report.entries += 1;
    }
    report.memo = import_memo(&store, &src)?;
    let test_results = import_tests(&store, &src)?;

    let mut conn = usage_log::open_index(&store.root)?;
    let tx = conn.transaction()?;
    for (entry, used) in &registered {
        tx.execute(
            "INSERT INTO entries (key, crate_name, size, created, last_used)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(key) DO UPDATE SET last_used = max(last_used, ?5)",
            params![
                entry.key,
                entry.crate_name,
                entry.size() as i64,
                entry.created as i64,
                used
            ],
        )?;
    }
    tx.commit()?;

    crate::ui_info!(format!("imported {} entries", report.entries);
        objects_copied = report.objects_copied, size = human(report.bytes_copied),
        compressed = report.objects_compressed, already_present = report.entries_present);
    let skipped = report.invalid + report.incomplete;
    if skipped > 0 {
        crate::ui_warn!(format!("skipped {skipped} invalid or incomplete entries");
            invalid = report.invalid, incomplete = report.incomplete,
            corrupt_objects = report.objects_corrupt, missing_objects = report.objects_missing,
            dir = dir.display());
    }
    if report.memo > 0 {
        crate::ui_info!(format!("added {} memo files", report.memo));
    }
    if test_results > 0 {
        crate::ui_info!(format!("added {test_results} cached test results"));
    }
    // A bad cache archive is not a failed job: what was left out compiles.
    Ok(())
}

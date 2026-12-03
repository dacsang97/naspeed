//! `ns cache export`: most recently used entries first, until the size cap.
//!
//! Objects are written zstd-compressed (`<blake3>.zst`) when that pays, and
//! as they are otherwise (`<blake3>`), so the cap bounds the bytes actually
//! in the dir, which is what the CI cache uploads. Compression runs on every
//! core; an entry is selected only as a whole (its objects, entry JSON,
//! manifest and last-used row), and an entry whose raw size already fits is
//! taken without waiting for its compressed size, which can only be smaller.
//!
//! Exporting into a dir that already holds an earlier export is incremental:
//! files that are already there are kept, and everything the new selection
//! no longer references is pruned, so a cache dir restored and re-exported
//! on every CI run stays under the cap instead of growing without bound.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};

use super::{LAST_USED_FILE, hex_stem, temp_sibling, walk_files, write_atomic};
use crate::config::{CowMode, ExportExecutables};
use crate::remote::compression;
use crate::store::physical_usage::human;
use crate::store::{Entry, Store, cow_copy, usage_log};
use crate::wrapper::link_inputs::LINK_DEP;

/// Entries that did not fit even compressed, in a row, after which only
/// entries whose raw size fits are still considered (no more compressing
/// just to find out).
const MAX_SPECULATIVE_MISSES: usize = 8;
/// Upper bound on compression threads.
const MAX_THREADS: usize = 8;

#[derive(Debug, Default)]
struct ExportReport {
    entries: usize,
    entries_skipped: usize,
    executables: usize,
    executables_skipped: usize,
    objects: usize,
    objects_written: usize,
    objects_kept: usize,
    objects_compressed: usize,
    /// Everything selected, as stored in the dir; compared against the cap.
    bytes: u64,
    /// Selected objects: decompressed and as stored in the dir.
    object_raw_bytes: u64,
    object_bytes: u64,
    bytes_written: u64,
    pruned: usize,
}

/// What `run` selected and copied, for the caller's logs and the
/// machine-readable export summary.
#[derive(Debug, Default)]
pub(crate) struct ExportOutcome {
    /// Selected native bytes as stored in the dir (entries, objects, memo,
    /// cached tests): the amount the shared cap subtracts.
    pub selected_bytes: u64,
    /// Object and small-cache bytes actually written into the transfer dir
    /// this run (entry/manifest JSON is negligible and uncounted).
    pub bytes_new: u64,
    /// Decompressed size of the selected objects.
    pub object_raw_bytes: u64,
    /// The same objects as stored in the dir.
    pub object_bytes: u64,
    pub entries: usize,
    pub entries_skipped: usize,
    pub executables: usize,
    pub executables_skipped: usize,
}

/// One candidate entry.
struct Candidate {
    entry: Entry,
    json: Vec<u8>,
    last_used: i64,
    executable: bool,
}

/// An executable entry (binary or test harness) records the files its link
/// read as `link:` deps in its manifest; libraries and build scripts never
/// do. A binary that linked nothing outside the sysroot has none and is
/// treated as a library, which only matters for tiny binaries.
fn is_executable(store: &Store, entry: &Entry) -> bool {
    store
        .read_manifest(&entry.tier1)
        .is_some_and(|m| m.env_deps.iter().any(|d| d.starts_with(LINK_DEP)))
}

/// Every readable entry with its last use (index, else creation time),
/// newest first.
fn entries_by_recency(store: &Store) -> Result<Vec<Candidate>> {
    let mut conn = usage_log::open_index(&store.root)?;
    usage_log::merge(&store.root, &mut conn)?;
    // Load all indexed `last_used` timestamps in one query instead of N queries.
    let mut indexed_last_used: HashMap<String, i64> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT key, last_used FROM entries")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows.flatten() {
            indexed_last_used.insert(row.0, row.1);
        }
    }
    let mut exec_by_tier1: HashMap<String, bool> = HashMap::new();
    let mut files = Vec::new();
    walk_files(&store.entries_dir(), &mut files);
    let mut out = Vec::new();
    for path in files {
        let Some(key) = hex_stem(&path) else { continue };
        let Ok(json) = std::fs::read(&path) else {
            continue;
        };
        let Ok(entry) = serde_json::from_slice::<Entry>(&json) else {
            continue;
        };
        if entry.version != crate::store::ENTRY_VERSION || entry.key != key {
            continue;
        }
        let last_used = indexed_last_used
            .get(&key)
            .copied()
            .unwrap_or(entry.created as i64);
        let executable = *exec_by_tier1
            .entry(entry.tier1.clone())
            .or_insert_with(|| is_executable(store, &entry));
        out.push(Candidate {
            entry,
            json,
            last_used,
            executable,
        });
    }
    // Newest first; the key breaks ties so the selection is deterministic.
    out.sort_by(|a, b| {
        b.last_used
            .cmp(&a.last_used)
            .then_with(|| a.entry.key.cmp(&b.entry.key))
    });
    Ok(out)
}

/// Where and how big one object ended up in the dir.
#[derive(Debug, Clone)]
struct Placed {
    path: PathBuf,
    bytes: u64,
    written: u64,
    compressed: bool,
}

/// `<dir object path>.zst`.
fn zst_path(out: &Store, hash: &str) -> PathBuf {
    let mut p = out.object_path(hash).into_os_string();
    p.push(compression::SUFFIX);
    PathBuf::from(p)
}

/// Put object `hash` (`size` bytes) into the export dir: reuse a copy an
/// earlier export left there, else write it compressed when that pays and
/// as it is otherwise. Never takes more room in the dir than `size`.
fn place_object(
    store: &Store,
    out: &Store,
    hash: &str,
    size: u64,
    mode: CowMode,
) -> Result<Placed> {
    let src = store.object_path(hash);
    let zst = zst_path(out, hash);
    let raw = out.object_path(hash);
    if let Ok(meta) = std::fs::symlink_metadata(&zst)
        && meta.is_file()
        && meta.len() < size.max(1)
        && compression::frame_content_size(&zst) == Some(size)
    {
        return Ok(Placed {
            path: zst,
            bytes: meta.len(),
            written: 0,
            compressed: true,
        });
    }
    let raw_ok = std::fs::symlink_metadata(&raw).is_ok_and(|m| m.is_file() && m.len() == size);
    // A raw copy from an older export is kept only while compressing would
    // not pay; otherwise it is replaced by a compressed one below.
    if raw_ok {
        let mut file =
            std::fs::File::open(&src).with_context(|| format!("open {}", src.display()))?;
        if !compression::worth_compressing(&mut file, size)? {
            return Ok(Placed {
                path: raw,
                bytes: size,
                written: 0,
                compressed: false,
            });
        }
    }
    let tmp = temp_sibling(&zst)?;
    let compressed = compression::compress_file(&src, &tmp, size, compression::EXPORT_LEVEL)
        .with_context(|| format!("compress {}", src.display()));
    match compressed {
        Ok(true) => {
            let bytes = std::fs::metadata(&tmp)?.len();
            std::fs::rename(&tmp, &zst)
                .inspect_err(|_| {
                    let _ = std::fs::remove_file(&tmp);
                })
                .with_context(|| format!("rename to {}", zst.display()))?;
            return Ok(Placed {
                path: zst,
                bytes,
                written: bytes,
                compressed: true,
            });
        }
        Ok(false) => {}
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    if raw_ok {
        return Ok(Placed {
            path: raw,
            bytes: size,
            written: 0,
            compressed: false,
        });
    }
    let tmp = temp_sibling(&raw)?;
    cow_copy::clone_or_copy(&src, &tmp, mode)
        .with_context(|| format!("copy {} → {}", src.display(), tmp.display()))?;
    std::fs::rename(&tmp, &raw)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(|| format!("rename to {}", raw.display()))?;
    Ok(Placed {
        path: raw,
        bytes: size,
        written: size,
        compressed: false,
    })
}

/// Place `objects` on every core; the results land in `placed`.
fn place_all(
    store: &Store,
    out: &Store,
    objects: &[(String, u64)],
    mode: CowMode,
    placed: &mut HashMap<String, Placed>,
) -> Result<()> {
    let todo: Vec<&(String, u64)> = objects
        .iter()
        .filter(|(h, _)| !placed.contains_key(h))
        .collect();
    if todo.is_empty() {
        return Ok(());
    }
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, MAX_THREADS)
        .min(todo.len());
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(todo.len()));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((hash, size)) = todo.get(i) else {
                        break;
                    };
                    let r = place_object(store, out, hash, *size, mode);
                    let failed = r.is_err();
                    results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((hash.clone(), r));
                    if failed {
                        // Stop the others early: the export fails anyway.
                        next.store(todo.len(), Ordering::Relaxed);
                    }
                }
            });
        }
    });
    for (hash, r) in results.into_inner().unwrap_or_else(|e| e.into_inner()) {
        placed.insert(hash, r?);
    }
    Ok(())
}

/// Remove files under `dir` that are not in `keep`.
fn prune(dir: &Path, keep: &HashSet<PathBuf>) -> usize {
    let mut files = Vec::new();
    walk_files(dir, &mut files);
    files
        .into_iter()
        .filter(|f| !keep.contains(f))
        .filter(|f| std::fs::remove_file(f).is_ok())
        .count()
}

/// Select memo and cached-test files newest-first within `cap`. Test file
/// names remain validated; writer temp files are ignored. Returns
/// `(selected bytes, bytes actually written, test results, pruned)`.
fn mirror_small_caches(store: &Store, out: &Store, cap: u64) -> Result<(u64, u64, usize, usize)> {
    let mut candidates: Vec<(PathBuf, PathBuf, std::time::SystemTime, u64)> = Vec::new();
    let mut memo = Vec::new();
    walk_files(&store.memo_dir(), &mut memo);
    for src in memo {
        let Ok(rel) = src.strip_prefix(store.memo_dir()).map(Path::to_path_buf) else {
            continue;
        };
        if rel
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        let meta = std::fs::metadata(&src).ok();
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .unwrap_or(std::time::UNIX_EPOCH);
        let size = meta.map_or(u64::MAX, |m| m.len());
        candidates.push((src, out.memo_dir().join(rel), mtime, size));
    }
    let mut tests = Vec::new();
    walk_files(&store.tests_dir(), &mut tests);
    for src in tests {
        let Some(key) = hex_stem(&src) else { continue };
        let meta = std::fs::metadata(&src).ok();
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .unwrap_or(std::time::UNIX_EPOCH);
        let size = meta.map_or(u64::MAX, |m| m.len());
        candidates.push((src, out.test_result_path(&key), mtime, size));
    }
    candidates.sort_by(|(a, _, am, _), (b, _, bm, _)| bm.cmp(am).then_with(|| a.cmp(b)));
    let mut used = 0u64;
    let mut written = 0u64;
    let mut keep = HashSet::new();
    let mut test_results = 0;
    for (src, dst, _, size) in candidates {
        if cap == 0 || size > cap.saturating_sub(used) {
            continue;
        }
        let bytes = std::fs::read(&src).with_context(|| format!("read {}", src.display()))?;
        if std::fs::read(&dst).ok().as_deref() != Some(bytes.as_slice()) {
            write_atomic(&dst, &bytes)?;
            written += size;
        }
        used += size;
        if dst.starts_with(out.tests_dir()) {
            test_results += 1;
        }
        keep.insert(dst);
    }
    let pruned = prune(&out.memo_dir(), &keep) + prune(&out.tests_dir(), &keep);
    Ok((used, written, test_results, pruned))
}

/// Greedy selection in recency order under `cap`, as stored in the dir.
struct Selector<'s> {
    store: &'s Store,
    out: &'s Store,
    mode: CowMode,
    cap: u64,
    /// Exact bytes of what is selected and placed.
    used: u64,
    /// Selected entries (indices into the candidates).
    chosen: Vec<usize>,
    /// Objects of the selected entries, with their decompressed size.
    selected: HashMap<String, u64>,
    manifests: HashSet<String>,
    /// Objects waiting to be placed, and their raw size (an upper bound of
    /// what they will take in the dir).
    batch: Vec<(String, u64)>,
    batch_raw: u64,
    placed: HashMap<String, Placed>,
    speculative_misses: usize,
}

impl Selector<'_> {
    fn flush(&mut self) -> Result<()> {
        let batch = std::mem::take(&mut self.batch);
        place_all(self.store, self.out, &batch, self.mode, &mut self.placed)?;
        self.used += batch.iter().map(|(h, _)| self.placed[h].bytes).sum::<u64>();
        self.batch_raw = 0;
        Ok(())
    }

    /// Consider candidate `i`; false when it was skipped.
    fn offer(&mut self, i: usize, c: &Candidate) -> Result<bool> {
        let mut new: Vec<(String, u64)> = Vec::new();
        for o in &c.entry.outputs {
            if !self.selected.contains_key(&o.object) && !new.iter().any(|(h, _)| h == &o.object) {
                new.push((o.object.clone(), o.size));
            }
        }
        let manifest_bytes = if self.manifests.contains(&c.entry.tier1) {
            0
        } else {
            std::fs::metadata(self.store.manifest_path(&c.entry.tier1))
                .map(|m| m.len())
                .unwrap_or(0)
        };
        let last_used_bytes = format!("{}\t{}\n", c.entry.key, c.last_used).len() as u64;
        let fixed = c.json.len() as u64 + manifest_bytes + last_used_bytes;
        let raw: u64 = new.iter().map(|(_, s)| s).sum();
        let fits_raw = |s: &Self| s.used + s.batch_raw + fixed + raw <= s.cap;
        if !fits_raw(self) && !self.batch.is_empty() {
            // Learn what the pending entries really take first.
            self.flush()?;
        }
        if fits_raw(self) {
            self.used += fixed;
            self.batch_raw += raw;
            self.batch.extend(new.iter().cloned());
        } else {
            if self.speculative_misses >= MAX_SPECULATIVE_MISSES || self.used + fixed > self.cap {
                return Ok(false);
            }
            // Might fit compressed: compress it to find out. What is placed
            // stays placed, so a later entry sharing objects reuses it, and
            // the final prune removes the rest.
            place_all(self.store, self.out, &new, self.mode, &mut self.placed)?;
            let bytes: u64 = new.iter().map(|(h, _)| self.placed[h].bytes).sum();
            if self.used + fixed + bytes > self.cap {
                self.speculative_misses += 1;
                return Ok(false);
            }
            self.speculative_misses = 0;
            self.used += fixed + bytes;
        }
        self.selected.extend(new);
        self.manifests.insert(c.entry.tier1.clone());
        self.chosen.push(i);
        Ok(true)
    }
}

pub fn run(
    root: &Path,
    dir: &Path,
    cap: u64,
    cow_mode: CowMode,
    executables: ExportExecutables,
) -> Result<ExportOutcome> {
    let store = Store::open(root, cow_mode)?;
    // Exclusive: the usage log is folded into the index (for last_used) and
    // no wrapper can be half-way through writing an entry we would copy.
    let _lock = store.exclusive_lock().context("lock store")?;
    // Always create a recognizable transfer layout, including for Go/image-
    // only stores with no native entries.
    let out = Store::open(dir, cow_mode)?;
    // Export files must never share an inode with store objects.
    let copy_mode = match cow_mode {
        CowMode::Hardlink => CowMode::Auto,
        other => other,
    };

    let mut report = ExportReport::default();
    let mut candidates = entries_by_recency(&store)?;
    match executables {
        ExportExecutables::Yes => {}
        // Stable: recency order within each group.
        ExportExecutables::Fill => candidates.sort_by_key(|c| c.executable),
        ExportExecutables::No => {
            let before = candidates.len();
            candidates.retain(|c| !c.executable);
            report.executables_skipped = before - candidates.len();
            report.entries_skipped = report.executables_skipped;
        }
    }

    let mut sel = Selector {
        store: &store,
        out: &out,
        mode: copy_mode,
        cap,
        used: 0,
        chosen: Vec::new(),
        selected: HashMap::new(),
        manifests: HashSet::new(),
        batch: Vec::new(),
        batch_raw: 0,
        placed: HashMap::new(),
        speculative_misses: 0,
    };
    for (i, c) in candidates.iter().enumerate() {
        let complete = c.entry.outputs.iter().all(|o| {
            std::fs::metadata(store.object_path(&o.object)).is_ok_and(|m| m.len() == o.size)
        });
        if !complete || !sel.offer(i, c)? {
            report.entries_skipped += 1;
            if c.executable {
                report.executables_skipped += 1;
            }
        }
    }
    sel.flush()?;
    report.bytes = sel.used;

    // Objects are all placed before any entry is written, as in the store:
    // a reader of a half-written export never sees an entry whose objects
    // are missing.
    let mut keep_objects = HashSet::new();
    for (hash, size) in &sel.selected {
        let p = &sel.placed[hash];
        report.object_raw_bytes += size;
        keep_objects.insert(p.path.clone());
        report.objects += 1;
        report.object_bytes += p.bytes;
        if p.written > 0 {
            report.objects_written += 1;
            report.bytes_written += p.written;
        } else {
            report.objects_kept += 1;
        }
        if p.compressed {
            report.objects_compressed += 1;
        }
    }
    let mut keep_entries = HashSet::new();
    let mut keep_manifests = HashSet::new();
    let mut last_used_tsv = String::new();
    for &i in &sel.chosen {
        let c = &candidates[i];
        let entry = &c.entry;
        if c.executable {
            report.executables += 1;
        }
        let dst = out.entry_path(&entry.key);
        if std::fs::read(&dst).ok().as_deref() != Some(c.json.as_slice()) {
            write_atomic(&dst, &c.json)?;
        }
        keep_entries.insert(dst);
        let manifest = store.manifest_path(&entry.tier1);
        if let Ok(text) = std::fs::read(&manifest) {
            let dst = out.manifest_path(&entry.tier1);
            if std::fs::read(&dst).ok() != Some(text.clone()) {
                write_atomic(&dst, &text)?;
            }
            keep_manifests.insert(dst);
        }
        last_used_tsv.push_str(&format!("{}\t{}\n", entry.key, c.last_used));
    }
    report.entries = sel.chosen.len();
    write_atomic(&dir.join(LAST_USED_FILE), last_used_tsv.as_bytes())?;

    report.pruned = prune(&out.entries_dir(), &keep_entries)
        + prune(&out.manifests_dir(), &keep_manifests)
        + prune(&out.objects_dir(), &keep_objects);
    let (small_bytes, small_written, test_results, pruned_small) =
        mirror_small_caches(&store, &out, cap.saturating_sub(report.bytes))?;
    report.bytes += small_bytes;
    report.pruned += pruned_small;

    crate::ui_info!(format!("exported {} entries", report.entries);
        objects = report.objects, size = human(report.object_raw_bytes),
        stored = human(report.object_bytes), compressed = report.objects_compressed);
    crate::ui_info!(format!("copied {} objects", report.objects_written);
        size = human(report.bytes_written), already_there = report.objects_kept,
        pruned = report.pruned);
    if report.entries_skipped > 0 {
        crate::ui_info!(format!("skipped {} entries over the cap or incomplete", report.entries_skipped);
            cap = human(cap), executables = report.executables_skipped);
    }
    if test_results > 0 {
        crate::ui_info!(format!("exported {test_results} cached test results"));
    }
    Ok(ExportOutcome {
        selected_bytes: report.bytes,
        bytes_new: report.bytes_written + small_written,
        object_raw_bytes: report.object_raw_bytes,
        object_bytes: report.object_bytes,
        entries: report.entries,
        entries_skipped: report.entries_skipped,
        executables: report.executables,
        executables_skipped: report.executables_skipped,
    })
}

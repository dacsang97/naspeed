//! Shrink the store below its cap by evicting least-recently-used entries,
//! then drop unreferenced objects older than the grace period.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use rusqlite::params;

use crate::store::{Entry, Store, usage_log};

/// Objects without an entry are kept this long: a wrapper writes objects
/// first and its entry a moment later.
pub const GRACE: Duration = Duration::from_secs(3600);

#[derive(Debug, Default)]
pub struct LruReport {
    pub entries_before: usize,
    pub entries_removed: usize,
    pub objects_removed: usize,
    pub bytes_before: u64,
    pub bytes_freed: u64,
    pub tmp_removed: usize,
    pub test_results_removed: usize,
    /// ActionResult records evicted (age only).
    pub actions_removed: usize,
    /// Output-tree records swept once nothing references them.
    pub trees_removed: usize,
    /// Dead lease files reaped.
    pub leases_removed: usize,
    /// Abandoned staging dirs (owning lease gone) removed.
    pub staging_removed: usize,
    /// Orphan view records (worktree gone) removed.
    pub views_removed: usize,
    /// `naspeed explain` records and unit pointers whose entry is gone.
    pub key_records_removed: usize,
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        match e.file_type() {
            Ok(t) if t.is_dir() => walk_files(&e.path(), out),
            Ok(t) if t.is_file() => out.push(e.path()),
            _ => {}
        }
    }
}

fn older_than(path: &Path, age: Duration) -> bool {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|d| d >= age)
}

/// Caller must hold the exclusive store lock.
/// Caller must hold the exclusive store lock. Entries are evicted oldest
/// first while the store is above `cap_bytes`, and regardless of size when
/// unused for longer than `max_age`.
pub fn run(
    store: &Store,
    cap_bytes: u64,
    max_age: Option<Duration>,
    dry_run: bool,
    grace: Duration,
) -> Result<LruReport> {
    let mut conn = usage_log::open_index(&store.root)?;
    usage_log::merge(&store.root, &mut conn)?;
    run_with_conn(store, &mut conn, cap_bytes, max_age, dry_run, grace)
}

pub fn run_with_conn(
    store: &Store,
    conn: &mut rusqlite::Connection,
    cap_bytes: u64,
    max_age: Option<Duration>,
    dry_run: bool,
    grace: Duration,
) -> Result<LruReport> {
    let stale_before =
        max_age.map(|age| crate::store::now_secs().saturating_sub(age.as_secs()) as i64);
    let mut report = LruReport::default();

    // Load all known last_used timestamps in one query instead of N SELECTs.
    let mut indexed_last_used: HashMap<String, i64> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT key, last_used FROM entries")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows.flatten() {
            indexed_last_used.insert(row.0, row.1);
        }
    }

    let mut entry_files = Vec::new();
    walk_files(&store.entries_dir(), &mut entry_files);
    let mut entries: Vec<(Entry, PathBuf, i64)> = Vec::new();
    let mut to_insert: Vec<(String, String, i64, i64, i64)> = Vec::new();
    for path in entry_files {
        let Some(entry) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Entry>(&b).ok())
        else {
            // Unreadable entry: it can never hit, remove it.
            if !dry_run {
                let _ = crate::platform::remove_file(&path);
            }
            continue;
        };
        let last_used: i64 = match indexed_last_used.get(&entry.key) {
            Some(&ts) => ts,
            None => {
                // Not indexed yet (fetched, pushed or imported): the entry
                // file's mtime is when it arrived here, `created` is when some
                // machine first built it.
                let arrived = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                let ts = entry.created.max(arrived) as i64;
                to_insert.push((
                    entry.key.clone(),
                    entry.crate_name.clone(),
                    entry.size() as i64,
                    entry.created as i64,
                    ts,
                ));
                ts
            }
        };
        entries.push((entry, path, last_used));
    }
    if !to_insert.is_empty() && !dry_run {
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO entries (key, crate_name, size, created, last_used)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (key, crate_name, size, created, last_used) in &to_insert {
                stmt.execute(params![key, crate_name, size, created, last_used])?;
            }
        }
        tx.commit()?;
    }
    report.entries_before = entries.len();

    // Object sizes and reference counts (shared across entries and actions).
    let mut object_files = Vec::new();
    walk_files(&store.objects_dir(), &mut object_files);
    let mut sizes: HashMap<String, (PathBuf, u64)> = HashMap::new();
    for path in object_files {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        sizes.insert(name, (path, size));
    }
    let mut refs: HashMap<String, usize> = HashMap::new();
    for (entry, _, _) in &entries {
        for o in &entry.outputs {
            *refs.entry(o.object.clone()).or_default() += 1;
        }
    }
    let mut total: u64 = sizes.values().map(|(_, s)| s).sum();

    // `naspeed explain` records count toward the cap. Each lives as long as
    // its entry or action; a unit pointer as long as the record it names.
    let key_dir = crate::wrapper::key_inputs::dir(store);
    let units_dir = key_dir.join("units");
    let mut key_files = Vec::new();
    walk_files(&key_dir, &mut key_files);
    let mut records: HashMap<String, (PathBuf, u64)> = HashMap::new();
    let mut unit_pointers = Vec::new();
    for path in key_files {
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        total += size;
        if path.starts_with(&units_dir) {
            unit_pointers.push(path);
        } else if let Some(key) = path.file_stem().map(|k| k.to_string_lossy().into_owned()) {
            records.insert(key, (path, size));
        }
    }
    report.bytes_before = total;

    // ---- Mark phase: active leases and action records ----
    // Walk `leases/` once to gather both active keys and guarded objects.
    let active_leases = crate::store::lease::active(store, grace);
    let mut live_keys: HashSet<String> = HashSet::with_capacity(active_leases.len());
    let mut pinned_objects: HashSet<String> = HashSet::new();
    for (k, _, info) in active_leases {
        live_keys.insert(k);
        if let Some(info) = info {
            pinned_objects.extend(info.guards);
        }
    }

    struct ActionItem {
        key: String,
        path: PathBuf,
        last_used: i64,
        objects: Vec<String>,
        tree_digest: String,
    }
    let mut live_trees: HashSet<String> = HashSet::new();
    let mut tree_refs: HashMap<String, usize> = HashMap::new();
    let mut dead_action_files = Vec::new();
    let mut live_actions: Vec<ActionItem> = Vec::new();
    let mut leased_action_keys: HashSet<String> = HashSet::new();
    let mut action_files = Vec::new();
    walk_files(&store.actions_dir(), &mut action_files);
    for path in action_files {
        let mtime = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let key = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let leased = live_keys.contains(&key);
        let parsed = std::fs::read(&path).ok().and_then(|b| {
            serde_json::from_slice::<crate::engine::action_result::ActionResult>(&b).ok()
        });
        let mut last_used = mtime as i64;
        let (objects, tree_ok, tree_digest) = match parsed.as_ref().filter(|r| r.action_key == key)
        {
            Some(r) => {
                last_used = r.created.max(mtime) as i64;
                let mut objects = Vec::new();
                let mut tree_ok = r.output_tree.is_empty();
                if !r.output_tree.is_empty()
                    && let Ok(tb) = std::fs::read(store.tree_path(&r.output_tree))
                    && let Ok(t) = serde_json::from_slice::<crate::store::tree::Tree>(&tb)
                {
                    tree_ok = true;
                    for e in &t.entries {
                        if !e.digest.is_empty() {
                            objects.push(e.digest.clone());
                        }
                    }
                }
                for s in [&r.stdout, &r.stderr].into_iter().flatten() {
                    objects.push(s.digest.clone());
                }
                (objects, tree_ok, r.output_tree.clone())
            }
            None => (Vec::new(), false, String::new()),
        };
        let too_old = stale_before.is_some_and(|t| last_used < t);
        let broken = !tree_ok;
        if leased {
            if !tree_digest.is_empty() {
                live_trees.insert(tree_digest);
            }
            pinned_objects.extend(objects);
            leased_action_keys.insert(key);
        } else if too_old || (broken && older_than(&path, grace)) {
            dead_action_files.push(path);
        } else {
            if !tree_digest.is_empty() {
                *tree_refs.entry(tree_digest.clone()).or_default() += 1;
            }
            for obj in &objects {
                *refs.entry(obj.clone()).or_default() += 1;
            }
            live_actions.push(ActionItem {
                key,
                path,
                last_used,
                objects,
                tree_digest,
            });
        }
    }

    // Unified LRU eviction over legacy entries and unleased action records so
    // `store_cap_gb` is strictly enforced even with `rust_action_cache = true`.
    enum LruKind {
        Entry(usize),
        Action(usize),
    }
    let mut order: Vec<(i64, LruKind)> = Vec::with_capacity(entries.len() + live_actions.len());
    for (i, (_, _, last_used)) in entries.iter().enumerate() {
        order.push((*last_used, LruKind::Entry(i)));
    }
    for (i, a) in live_actions.iter().enumerate() {
        order.push((a.last_used, LruKind::Action(i)));
    }
    order.sort_by_key(|(last_used, _)| *last_used);

    let mut removed_objects: HashSet<String> = HashSet::new();
    let mut evicted = Vec::new();
    let mut evicted_action_indices: HashSet<usize> = HashSet::new();
    for (last_used, kind) in order {
        let too_old = stale_before.is_some_and(|t| last_used < t);
        if total <= cap_bytes && !too_old {
            // Sorted by last use: nothing after this is older either.
            break;
        }
        match kind {
            LruKind::Entry(i) => {
                let (entry, path, _) = &entries[i];
                if let Some((_, size)) = records.get(&entry.key) {
                    total = total.saturating_sub(*size);
                    report.bytes_freed += size;
                }
                for o in &entry.outputs {
                    let count = refs.entry(o.object.clone()).or_default();
                    *count = count.saturating_sub(1);
                    if *count == 0
                        && !pinned_objects.contains(&o.object)
                        && removed_objects.insert(o.object.clone())
                        && let Some((_, size)) = sizes.get(&o.object)
                    {
                        total = total.saturating_sub(*size);
                        report.bytes_freed += size;
                    }
                }
                evicted.push((entry.key.clone(), path.clone()));
            }
            LruKind::Action(i) => {
                let action = &live_actions[i];
                if let Some((_, size)) = records.get(&action.key) {
                    total = total.saturating_sub(*size);
                    report.bytes_freed += size;
                }
                if !action.tree_digest.is_empty()
                    && let Some(c) = tree_refs.get_mut(&action.tree_digest)
                {
                    *c = c.saturating_sub(1);
                }
                for obj in &action.objects {
                    let count = refs.entry(obj.clone()).or_default();
                    *count = count.saturating_sub(1);
                    if *count == 0
                        && !pinned_objects.contains(obj)
                        && removed_objects.insert(obj.clone())
                        && let Some((_, size)) = sizes.get(obj)
                    {
                        total = total.saturating_sub(*size);
                        report.bytes_freed += size;
                    }
                }
                evicted_action_indices.insert(i);
                dead_action_files.push(action.path.clone());
            }
        }
    }
    for (tree, count) in tree_refs {
        if count > 0 {
            live_trees.insert(tree);
        }
    }
    report.actions_removed = dead_action_files.len();
    report.entries_removed = evicted.len();

    let evicted_keys: HashSet<&str> = evicted
        .iter()
        .map(|(k, _)| k.as_str())
        .chain(
            evicted_action_indices
                .iter()
                .map(|&i| live_actions[i].key.as_str()),
        )
        .collect();
    let mut live_entry_keys: HashSet<&str> = entries
        .iter()
        .map(|(e, _, _)| e.key.as_str())
        .filter(|k| !evicted_keys.contains(k))
        .collect();
    for k in &leased_action_keys {
        live_entry_keys.insert(k.as_str());
    }
    for (i, a) in live_actions.iter().enumerate() {
        if !evicted_action_indices.contains(&i) {
            live_entry_keys.insert(a.key.as_str());
        }
    }
    let mut dead_records = Vec::new();
    let mut live_records: HashSet<&str> = HashSet::new();
    for (key, (path, size)) in &records {
        if live_entry_keys.contains(key.as_str()) {
            live_records.insert(key.as_str());
        } else if evicted_keys.contains(key.as_str()) {
            // Its size was freed with the entry.
            dead_records.push(path.clone());
        } else if older_than(path, grace) {
            report.bytes_freed += size;
            dead_records.push(path.clone());
        } else {
            live_records.insert(key.as_str());
        }
    }
    let dead_pointers: Vec<PathBuf> = unit_pointers
        .into_iter()
        .filter(|p| {
            let named = std::fs::read_to_string(p).unwrap_or_default();
            !live_records.contains(named.trim()) && older_than(p, grace)
        })
        .collect();
    report.key_records_removed = dead_records.len() + dead_pointers.len();

    // Unreferenced objects past the grace period (e.g. left by a crash).
    for (name, (path, size)) in &sizes {
        if pinned_objects.contains(name.as_str()) {
            continue;
        }
        if refs.get(name.as_str()).copied().unwrap_or(0) == 0
            && !removed_objects.contains(name)
            && older_than(path, grace)
        {
            removed_objects.insert(name.clone());
            report.bytes_freed += size;
        }
    }

    // ---- Sweeps for the new store areas, all after the mark phase ----
    // Output-tree records with no live record referencing them.
    let mut tree_files = Vec::new();
    walk_files(&store.trees_dir(), &mut tree_files);
    let stale_trees: Vec<_> = tree_files
        .into_iter()
        .filter(|p| {
            let digest = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            !live_trees.contains(&digest) && older_than(p, grace)
        })
        .collect();
    report.trees_removed = stale_trees.len();

    // Abandoned staging dirs (owning lease dead) and dead lease files.
    let abandoned = crate::engine::staging::recover_abandoned(store, grace, dry_run);
    report.staging_removed = abandoned.len();
    report.leases_removed = crate::store::lease::sweep_dead(store, grace, dry_run);

    // Orphan view bookkeeping (worktree gone). Materialization bytes live
    // inside the worktree and go with it.
    report.views_removed = crate::engine::output_view::sweep_orphans(store, grace, dry_run).len();
    report.objects_removed = removed_objects.len();

    let mut tmp_files = Vec::new();
    walk_files(&store.tmp_dir(), &mut tmp_files);
    let stale_tmp: Vec<_> = tmp_files
        .into_iter()
        .filter(|p| older_than(p, grace))
        .collect();
    report.tmp_removed = stale_tmp.len();

    // Cached test results: tiny, so only age matters (a replay bumps mtime).
    let mut test_results = Vec::new();
    if let Some(age) = max_age {
        walk_files(&store.tests_dir(), &mut test_results);
        test_results.retain(|p| older_than(p, age));
    }
    report.test_results_removed = test_results.len();

    if dry_run {
        return Ok(report);
    }
    for path in dead_records.iter().chain(&dead_pointers) {
        let _ = crate::platform::remove_file(path);
    }
    for path in dead_action_files.iter().chain(stale_trees.iter()) {
        let _ = crate::platform::remove_file(path);
    }
    if !evicted.is_empty() {
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare("DELETE FROM entries WHERE key = ?1")?;
            for (key, path) in &evicted {
                let _ = crate::platform::remove_file(path);
                stmt.execute(params![key])?;
            }
        }
        tx.commit()?;
    }
    for name in &removed_objects {
        if let Some((path, _)) = sizes.get(name) {
            let _ = crate::platform::remove_file(path);
        }
    }
    for path in stale_tmp.into_iter().chain(test_results) {
        let _ = crate::platform::remove_file(path);
    }
    // Prune expired memo files (`memo/linker-probes`, `memo/host-tools`,
    // `memo/dirs`, etc.) so they don't accumulate forever.
    let memo_age = max_age
        .unwrap_or(Duration::from_secs(7 * 86_400))
        .max(grace);
    let mut memo_files = Vec::new();
    walk_files(&store.memo_dir(), &mut memo_files);
    for path in memo_files {
        if older_than(&path, memo_age) {
            let _ = crate::platform::remove_file(path);
        }
    }
    // No wrapper holds a key lock while we hold the exclusive store lock,
    // so lock files can go without breaking mutual exclusion.
    let mut locks = Vec::new();
    walk_files(&store.root.join("locks"), &mut locks);
    for path in locks {
        let _ = crate::platform::remove_file(path);
    }
    // Manifests whose tier-1 key has no entry left.
    let live_tier1: HashSet<&str> = entries
        .iter()
        .filter(|(e, _, _)| !evicted_keys.contains(e.key.as_str()))
        .map(|(e, _, _)| e.tier1.as_str())
        .collect();
    let mut manifests = Vec::new();
    walk_files(&store.manifests_dir(), &mut manifests);
    let rust_manifests = crate::engine::rust::manifest_dir(store);
    for path in manifests {
        if path.starts_with(&rust_manifests) {
            if max_age.is_some_and(|age| older_than(&path, age.max(grace))) {
                let _ = crate::platform::remove_file(&path);
            }
            continue;
        }
        let tier1 = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !live_tier1.contains(tier1.as_str()) && older_than(&path, grace) {
            let _ = crate::platform::remove_file(path);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CowMode;
    use crate::store::{ENTRY_VERSION, OutputFile};
    use crate::wrapper::key_inputs::{self, KeyRecord};

    fn backdate(path: &Path) {
        let old = filetime::FileTime::from_system_time(SystemTime::now() - 2 * GRACE);
        filetime::set_file_mtime(path, old).unwrap();
    }

    fn record(store: &Store, key: &str, unit: &str) {
        key_inputs::write(
            store,
            &KeyRecord {
                version: key_inputs::RECORD_VERSION,
                key: key.to_owned(),
                tier1: "1".repeat(64),
                crate_name: "x".into(),
                unit: unit.to_owned(),
                created: 0,
                tier1_fields: vec![("field".into(), "#x".repeat(500))],
                tier2_fields: Vec::new(),
            },
        );
    }

    #[test]
    fn key_records_count_toward_the_cap_and_go_with_their_entry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), CowMode::Copy).unwrap();
        let src = dir.path().join("src.bin");
        std::fs::write(&src, b"object").unwrap();
        let (object, size) = store.ingest_object(&src).unwrap();
        let live_key = "a".repeat(64);
        store
            .write_entry(&Entry {
                version: ENTRY_VERSION,
                key: live_key.clone(),
                tier1: "1".repeat(64),
                crate_name: "x".into(),
                outputs: vec![OutputFile {
                    name: "libx.rlib".into(),
                    object,
                    size,
                    mode: 0o644,
                }],
                dep_info: None,
                stdout: String::new(),
                stderr: String::new(),
                created: crate::store::now_secs(),
                texts: Vec::new(),
                symlinks: Vec::new(),
                dirs: Vec::new(),
                compile_ms: 0,
            })
            .unwrap();
        record(&store, &live_key, &"c".repeat(64));
        let orphan = "b".repeat(64);
        record(&store, &orphan, &"d".repeat(64));
        let mut files = Vec::new();
        walk_files(&key_inputs::dir(&store), &mut files);
        assert_eq!(files.len(), 4, "two records, two unit pointers");
        for f in &files {
            backdate(f);
        }
        let record_bytes: u64 = files
            .iter()
            .map(|f| std::fs::metadata(f).unwrap().len())
            .sum();

        let r = run(&store, u64::MAX, None, false, GRACE).unwrap();
        assert_eq!(r.bytes_before, size + record_bytes);
        assert_eq!(r.key_records_removed, 2, "orphan record and its pointer");
        assert!(key_inputs::read(&store, &live_key).is_some());
        assert!(key_inputs::read(&store, &orphan).is_none());

        // Over the cap: the entry is evicted and its record with it.
        let r = run(&store, 0, None, false, GRACE).unwrap();
        assert_eq!(r.entries_removed, 1);
        assert!(key_inputs::read(&store, &live_key).is_none());
        let mut left = Vec::new();
        walk_files(&key_inputs::dir(&store), &mut left);
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn actions_are_evicted_under_store_cap() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), CowMode::Auto).unwrap();
        let blob = dir.path().join("big.rlib");
        std::fs::write(&blob, vec![7u8; 4096]).unwrap();
        let (digest, size) = store.ingest_object(&blob).unwrap();
        let entries = vec![crate::store::tree::TreeEntry {
            path: "libfoo.rlib".into(),
            kind: crate::store::tree::EntryKind::File,
            digest: digest.clone(),
            size,
            mode: 0o644,
            target: String::new(),
        }];
        let tree_digest = crate::store::tree::write_tree(&store, entries).unwrap();
        let action_key = "1".repeat(64);
        let result = crate::engine::action_result::ActionResult {
            version: crate::engine::action_result::ACTION_RESULT_VERSION,
            action_key: action_key.clone(),
            exit_status: 0,
            stdout: None,
            stderr: None,
            output_tree: tree_digest,
            duration_ms: 10,
            resources: Default::default(),
            provenance: crate::engine::action_result::Provenance {
                producer: "local".into(),
                trust: "trusted".into(),
                origin: String::new(),
            },
            created: crate::store::now_secs(),
        };
        crate::store::action_cache::store_result(&store, &action_key, &result).unwrap();

        // Cap = 0 must evict the unleased action and reclaim its object.
        let r = run(&store, 0, None, false, GRACE).unwrap();
        assert_eq!(r.actions_removed, 1);
        assert_eq!(r.objects_removed, 1);
        assert!(!store.action_path(&action_key).exists());
        assert!(!store.object_path(&digest).exists());
    }
}

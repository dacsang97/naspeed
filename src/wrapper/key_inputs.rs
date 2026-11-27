//! Side records of what went into a cache key, for `naspeed explain` and
//! for the "why did this miss" line at `NASPEED_LOG=info`.
//!
//! The key itself is a hash, so a miss says nothing about which input
//! changed. Every stored miss therefore also writes
//! `<store>/keyinputs/<2>/<key>.json`: the labels of the fields its tier-1
//! and tier-2 hashes covered, each with the value in a shown form (see
//! `shown`). Values are never stored when they could be secret: only
//! rustc arguments (which cargo prints with `-v` anyway) appear as text,
//! every other value (environment variables, content hashes) as a short
//! hash, which is enough to tell that two keys differ in that field.
//!
//! `<store>/keyinputs/units/<2>/<unit>` points from a unit (the same crate
//! output in the same profile layout, independent of the checkout path) to
//! the key last stored for it, so a later miss of that unit can name the
//! fields that changed.
//!
//! Records are written on misses only, so a hit costs nothing extra beyond
//! keeping the labels in memory while hashing. They are bounded: at most
//! `MAX_FIELDS` fields per tier, and a shard holding more than `PRUNE_AT`
//! files drops records whose store entry is gone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

use crate::store::Store;

/// (label, shown value).
pub type KeyField = (String, String);

pub const RECORD_VERSION: u32 = 1;
/// Fields recorded per tier; a crate with more (huge dep-info lists) keeps
/// the first ones and a `…truncated` marker.
pub const MAX_FIELDS: usize = 4096;
const TRUNCATED: &str = "…truncated";
/// Argument values longer than this are shown as a hash too.
const MAX_SHOWN_LEN: usize = 256;
/// A shard with more files than this is pruned on the next write.
const PRUNE_AT: usize = 256;
/// Records younger than this are never pruned.
const PRUNE_GRACE: std::time::Duration = std::time::Duration::from_secs(3600);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRecord {
    pub version: u32,
    pub key: String,
    pub tier1: String,
    pub crate_name: String,
    /// `unit_id` of the unit this key was stored for.
    pub unit: String,
    pub created: u64,
    pub tier1_fields: Vec<KeyField>,
    pub tier2_fields: Vec<KeyField>,
}

/// The form a field value is recorded in: `=<value>` for rustc arguments
/// (already placeholder-encoded, so a leaked absolute path is visible) and
/// a few fixed markers, `#<16 hex>` (blake3 prefix) for everything else.
pub fn shown(label: &str, value: &str) -> String {
    let plain = (label.starts_with("arg") && value.len() <= MAX_SHOWN_LEN)
        || label == "version"
        || (label == "source" && value == "local")
        || value.is_empty();
    if plain {
        format!("={value}")
    } else {
        let hash = blake3::hash(value.as_bytes()).to_hex();
        format!("#{}", &hash.as_str()[..16])
    }
}

/// Append one field, keeping at most `MAX_FIELDS` (plus a marker).
pub fn record(fields: &mut Vec<KeyField>, label: &str, value: &str) {
    if fields.len() < MAX_FIELDS {
        fields.push((label.to_owned(), shown(label, value)));
    } else if fields.len() == MAX_FIELDS {
        fields.push((TRUNCATED.to_owned(), String::new()));
    }
}

/// Stable id of a unit: what it is plus where its outputs go, with paths
/// placeholder-encoded by the caller so two checkouts share it.
pub fn unit_id(parts: &[&str]) -> String {
    let mut h = blake3::Hasher::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update(b"\0");
    }
    h.finalize().to_hex().to_string()
}

pub fn dir(store: &Store) -> PathBuf {
    store.root.join("keyinputs")
}

/// Whether the store at `root` has any key records (no dirs are created).
pub fn dir_exists(root: &Path) -> bool {
    root.join("keyinputs").is_dir()
}

fn shard(dir: &Path, name: &str) -> PathBuf {
    dir.join(name.get(..2).unwrap_or("xx"))
}

fn record_path(store: &Store, key: &str) -> PathBuf {
    shard(&dir(store), key).join(format!("{key}.json"))
}

fn unit_path(store: &Store, unit: &str) -> PathBuf {
    shard(&dir(store).join("units"), unit).join(unit)
}

/// Store `rec` and point its unit at it. Best effort: a failure only costs
/// the explanation, never the build.
pub fn write(store: &Store, rec: &KeyRecord) {
    if let Err(e) = try_write(store, rec) {
        debug!("key inputs not recorded: {e:#}");
    }
}

fn try_write(store: &Store, rec: &KeyRecord) -> Result<()> {
    let path = record_path(store, &rec.key);
    store.write_file(&path, &serde_json::to_vec(rec)?)?;
    let unit = unit_path(store, &rec.unit);
    store.write_file(&unit, rec.key.as_bytes())?;
    // A record lives while its store entry does; a unit pointer while the
    // record it names does.
    if let Some(shard) = path.parent() {
        prune(shard, |file| {
            file.file_stem()
                .is_some_and(|key| store.entry_path(&key.to_string_lossy()).exists())
        });
    }
    if let Some(shard) = unit.parent() {
        prune(shard, |file| {
            std::fs::read_to_string(file).is_ok_and(|key| record_path(store, key.trim()).exists())
        });
    }
    Ok(())
}

/// Drop the files of an oversized shard that are past the grace period
/// and no longer `live`.
fn prune(shard: &Path, live: impl Fn(&Path) -> bool) {
    let Ok(read) = std::fs::read_dir(shard) else {
        return;
    };
    let files: Vec<_> = read.flatten().collect();
    if files.len() <= PRUNE_AT {
        return;
    }
    let now = std::time::SystemTime::now();
    for f in files {
        let old = f
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > PRUNE_GRACE);
        if old && !live(&f.path()) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

pub fn read(store: &Store, key: &str) -> Option<KeyRecord> {
    let bytes = std::fs::read(record_path(store, key)).ok()?;
    let rec: KeyRecord = serde_json::from_slice(&bytes).ok()?;
    (rec.version == RECORD_VERSION && rec.key == key).then_some(rec)
}

/// The record last stored for `unit`.
pub fn previous(store: &Store, unit: &str) -> Option<KeyRecord> {
    let key = std::fs::read_to_string(unit_path(store, unit)).ok()?;
    read(store, key.trim())
}

/// Recorded keys starting with `prefix` (at least 2 hex characters).
pub fn resolve_prefix(store: &Store, prefix: &str) -> Vec<String> {
    if prefix.len() < 2 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Vec::new();
    }
    let prefix = prefix.to_ascii_lowercase();
    let mut keys: Vec<String> = std::fs::read_dir(shard(&dir(store), &prefix))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let key = name.strip_suffix(".json")?;
            key.starts_with(&prefix).then(|| key.to_owned())
        })
        .collect();
    keys.sort();
    keys
}

/// Every record whose crate is `name` (build-script runs are
/// `<package> (build script run)`), newest first.
pub fn by_crate(store: &Store, name: &str) -> Vec<KeyRecord> {
    let mut out = Vec::new();
    for shard in std::fs::read_dir(dir(store))
        .into_iter()
        .flatten()
        .flatten()
    {
        if shard.file_name() == "units" {
            continue;
        }
        for f in std::fs::read_dir(shard.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let Ok(bytes) = std::fs::read(f.path()) else {
                continue;
            };
            let Ok(rec) = serde_json::from_slice::<KeyRecord>(&bytes) else {
                continue;
            };
            let matches = rec.crate_name == name
                || rec
                    .crate_name
                    .strip_suffix(" (build script run)")
                    .is_some_and(|n| n == name);
            if matches {
                out.push(rec);
            }
        }
    }
    out.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.key.cmp(&b.key)));
    out
}

/// One label whose values differ between two field lists. Labels can
/// repeat (`arg--cfg`), so each side is the sorted list of its values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDiff {
    pub label: String,
    pub a: Vec<String>,
    pub b: Vec<String>,
}

pub fn diff(a: &[KeyField], b: &[KeyField]) -> Vec<FieldDiff> {
    fn group(fields: &[KeyField]) -> BTreeMap<&str, Vec<String>> {
        let mut map: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (label, value) in fields {
            map.entry(label.as_str()).or_default().push(value.clone());
        }
        for values in map.values_mut() {
            values.sort();
        }
        map
    }
    let (ga, gb) = (group(a), group(b));
    let mut labels: Vec<&str> = ga.keys().chain(gb.keys()).copied().collect();
    labels.sort();
    labels.dedup();
    labels
        .into_iter()
        .filter_map(|label| {
            let va = ga.get(label).cloned().unwrap_or_default();
            let vb = gb.get(label).cloned().unwrap_or_default();
            (va != vb).then(|| FieldDiff {
                label: label.to_owned(),
                a: va,
                b: vb,
            })
        })
        .collect()
}

/// `a, b, c (+N more)`.
pub fn summarize(diffs: &[FieldDiff], max: usize) -> String {
    let mut s = diffs
        .iter()
        .take(max)
        .map(|d| d.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if diffs.len() > max {
        s.push_str(&format!(" (+{} more)", diffs.len() - max));
    }
    s
}

/// Log at info level which recorded inputs changed since `unit` was last
/// stored. `tier2_now` computes the current tier-2 fields for the earlier
/// record's tier-1 key (only called when tier 1 matched). Cheap: reads two
/// small files, and runs only on a miss with info logging enabled.
pub fn log_miss(
    store: &Store,
    unit: &str,
    crate_name: &str,
    tier1: &str,
    tier1_fields: &[KeyField],
    tier2_now: impl FnOnce() -> Vec<KeyField>,
) {
    if !tracing::enabled!(tracing::Level::INFO) {
        return;
    }
    let Some(prev) = previous(store, unit) else {
        debug!(crate_name, "miss: no earlier entry recorded for this unit");
        return;
    };
    let (tier, diffs) = if prev.tier1 != tier1 {
        ("1", diff(&prev.tier1_fields, tier1_fields))
    } else {
        ("2", diff(&prev.tier2_fields, &tier2_now()))
    };
    info!(
        crate_name,
        previous = %prev.key,
        tier,
        changed = %summarize(&diffs, 8),
        "miss: key inputs differ from the last stored entry of this unit (naspeed explain {} <new key>)",
        &prev.key[..prev.key.len().min(12)]
    );
}

/// Reads a key argument: a full key, or a unique recorded prefix.
pub fn resolve_one(store: &Store, arg: &str) -> Result<Option<String>> {
    // Keys are hex; anything else never reaches a path join.
    if arg.is_empty() || !arg.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("{arg:?} is not a cache key (hex digits)");
    }
    if read(store, arg).is_some() {
        return Ok(Some(arg.to_owned()));
    }
    let keys = resolve_prefix(store, arg);
    match keys.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        many => Err(anyhow::anyhow!(
            "{arg} matches {} recorded keys in {}; use a longer prefix",
            many.len(),
            store.root.display()
        ))
        .context("ambiguous key"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(label: &str, value: &str) -> KeyField {
        (label.to_owned(), shown(label, value))
    }

    #[test]
    fn only_arguments_are_shown_as_text() {
        assert_eq!(shown("arg--crate-name", "serde"), "=serde");
        assert_eq!(shown("source", "local"), "=local");
        let secret = shown("env-dep:API_TOKEN", "hunter2");
        assert!(secret.starts_with('#') && secret.len() == 17, "{secret}");
        assert!(!secret.contains("hunter2"));
        assert!(shown("env:RUSTFLAGS", "-Ctarget-cpu=native").starts_with('#'));
        let long = "x".repeat(MAX_SHOWN_LEN + 1);
        assert!(shown("arg-C", &long).starts_with('#'));
    }

    #[test]
    fn record_is_bounded() {
        let mut fields = Vec::new();
        for i in 0..MAX_FIELDS + 10 {
            record(&mut fields, "arg--cfg", &i.to_string());
        }
        assert_eq!(fields.len(), MAX_FIELDS + 1);
        assert_eq!(fields.last().unwrap().0, TRUNCATED);
    }

    #[test]
    fn diff_groups_repeated_labels() {
        let a = vec![
            f("arg--cfg", "feature=\"a\""),
            f("arg--cfg", "feature=\"b\""),
            f("env:X", "1"),
            f("dir:@P@/out", "h1"),
        ];
        let b = vec![
            f("arg--cfg", "feature=\"b\""),
            f("arg--cfg", "feature=\"a\""),
            f("env:X", "1"),
            f("dir:@P@/out", "h2"),
            f("extern:new", "h3"),
        ];
        let d = diff(&a, &b);
        let labels: Vec<_> = d.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(labels, ["dir:@P@/out", "extern:new"]);
        assert!(d[1].a.is_empty() && d[1].b.len() == 1);
        assert_eq!(summarize(&d, 1), "dir:@P@/out (+1 more)");
        assert!(diff(&a, &a).is_empty());
    }

    #[test]
    fn records_round_trip_and_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), crate::config::CowMode::Auto).unwrap();
        let rec = KeyRecord {
            version: RECORD_VERSION,
            key: "ab".repeat(32),
            tier1: "cd".repeat(32),
            crate_name: "demo".into(),
            unit: unit_id(&["rustc", "@P@/deps", "demo-1"]),
            created: 7,
            tier1_fields: vec![f("arg--crate-name", "demo")],
            tier2_fields: vec![f("file:src/lib.rs", "h")],
        };
        write(&store, &rec);
        assert_eq!(read(&store, &rec.key).as_ref(), Some(&rec));
        assert_eq!(previous(&store, &rec.unit).as_ref(), Some(&rec));
        assert_eq!(resolve_one(&store, "abab").unwrap(), Some(rec.key.clone()));
        assert_eq!(resolve_one(&store, "ff").unwrap(), None);
        assert!(resolve_one(&store, "../etc").is_err());
        assert_eq!(by_crate(&store, "demo"), vec![rec.clone()]);
        assert!(by_crate(&store, "other").is_empty());
    }
}

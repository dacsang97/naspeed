//! `ns cache export|import` end to end: a store exported after one build,
//! imported into an empty store, serves a fresh checkout at another path;
//! the export size cap is honoured and re-exports prune what no longer fits;
//! compressed exports verify every object on import, so truncated or
//! corrupt records never reach the store, and exports from before
//! compression still import.

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

use common::{NASPEED, Sandbox};

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let t = e.file_type().unwrap();
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() {
                out.push(e.path());
            }
        }
    }
    out
}

fn bytes_under(dir: &Path) -> u64 {
    files_under(dir)
        .iter()
        .map(|f| std::fs::metadata(f).unwrap().len())
        .sum()
}

/// `naspeed cache ...` against an explicit store.
fn cache_cmd(sb: &Sandbox, store: &Path, args: &[&str]) -> String {
    let out = Command::new(NASPEED)
        .env("NO_COLOR", "1")
        .arg("cache")
        .args(args)
        .env("NASPEED_CONFIG_DIR", &sb.config)
        .env("NASPEED_STORE", store)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "cache {args:?} failed: {text}");
    text
}

fn usage(store: &Path) -> (usize, usize) {
    let text = std::fs::read_to_string(store.join("usage.log")).unwrap_or_default();
    let count = |kind: &str| text.lines().filter(|l| l.starts_with(kind)).count();
    (count("H\t"), count("M\t"))
}

#[test]
fn imported_store_serves_a_fresh_checkout() {
    let sb = Sandbox::new("xfer");
    sb.run("t1", &["build"]);
    let (_, cold_misses) = usage(&sb.store);
    assert!(cold_misses >= 10, "cold build stored {cold_misses} entries");

    let export = sb.root.join("ci-cache");
    let text = cache_cmd(&sb, &sb.store, &["export", export.to_str().unwrap()]);
    assert!(text.contains("exported"), "{text}");
    let exported = files_under(&export.join("entries")).len();
    let stored = files_under(&sb.store.join("entries")).len();
    assert_eq!(exported, stored, "every entry fits in 5 GB: {text}");
    let compressed = files_under(&export.join("objects"))
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "zst"))
        .count();
    assert!(compressed > 0, "no object was compressed: {text}");
    // Objects are smaller in the export than in the store.
    assert!(bytes_under(&export.join("objects")) < bytes_under(&sb.store.join("objects")));

    // A second runner: empty store, checkout at another path.
    let store2 = sb.root.join("store-two");
    let ws2 = sb.root.join("fresh-checkout");
    common::copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample_workspace"),
        &ws2,
    );
    let text = cache_cmd(&sb, &store2, &["import", export.to_str().unwrap()]);
    assert!(
        text.contains(&format!("imported {exported} entries")),
        "{text}"
    );
    let again = cache_cmd(&sb, &store2, &["import", export.to_str().unwrap()]);
    assert!(again.contains("imported 0 entries"), "{again}");

    // Imported entries are in the LRU index.
    assert_eq!(indexed_entries(&store2), exported);

    let out = sb
        .cargo("t2", &["build"])
        .current_dir(&ws2)
        .env("NASPEED_STORE", &store2)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (hits, misses) = usage(&store2);
    let rate = hits as f64 / (hits + misses) as f64;
    eprintln!("fresh checkout after import: {hits} hits, {misses} misses\n{text}");
    assert!(
        rate >= 0.95,
        "hit rate {rate} ({hits} hits, {misses} misses)"
    );
    let run = Command::new(sb.root.join("t2/debug/sample-app"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&run.stdout).trim(),
        r#"{"text":"hello","count":3} 42 lz4=true"#
    );
}

/// Entries registered in the store's LRU index.
fn indexed_entries(store: &Path) -> usize {
    let conn = rusqlite::Connection::open(store.join("index.sqlite")).unwrap();
    conn.query_row("SELECT count(*) FROM entries", [], |r| r.get::<_, i64>(0))
        .unwrap() as usize
}

#[test]
fn export_honours_the_size_cap_and_prunes() {
    let sb = Sandbox::new("xfercap");
    sb.run("t1", &["build"]);
    let export = sb.root.join("ci-cache");
    let dir = export.to_str().unwrap();

    cache_cmd(&sb, &sb.store, &["export", dir]);
    let full_entries = files_under(&export.join("entries")).len();
    let full_bytes = bytes_under(&export.join("objects"));
    assert!(full_entries >= 10 && full_bytes > 0);

    // Re-export of an unchanged store copies nothing.
    let text = cache_cmd(&sb, &sb.store, &["export", dir]);
    assert!(text.contains("copied 0 objects"), "{text}");

    // A cap below the full size: fewer entries, objects within the cap,
    // and the earlier, larger export is pruned down to the new selection.
    let cap_bytes = full_bytes / 4;
    let cap_gb = cap_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    cache_cmd(
        &sb,
        &sb.store,
        &["export", dir, "--max-gb", &format!("{cap_gb:.9}")],
    );
    let capped_entries = files_under(&export.join("entries")).len();
    let capped_bytes = bytes_under(&export.join("objects"));
    assert!(
        capped_entries > 0 && capped_entries < full_entries,
        "{capped_entries} of {full_entries} entries"
    );
    assert!(
        capped_bytes <= cap_bytes,
        "{capped_bytes} bytes exported over a {cap_bytes}-byte cap"
    );

    cache_cmd(&sb, &sb.store, &["export", dir, "--max-gb", "0"]);
    assert!(files_under(&export.join("entries")).is_empty());
    assert_eq!(bytes_under(&export.join("objects")), 0);
}

#[test]
fn import_rejects_tampered_objects() {
    let sb = Sandbox::new("xfertamper");
    sb.run("t1", &["build"]);
    let export = sb.root.join("ci-cache");
    let dir = export.to_str().unwrap();
    cache_cmd(&sb, &sb.store, &["export", dir]);
    let objects = files_under(&export.join("objects"));
    let victim = objects
        .iter()
        .max_by_key(|p| std::fs::metadata(p).unwrap().len())
        .unwrap();
    let len = std::fs::metadata(victim).unwrap().len() as usize;
    std::fs::remove_file(victim).unwrap();
    std::fs::write(victim, vec![0u8; len]).unwrap();

    let store2 = sb.root.join("store-two");
    let text = cache_cmd(&sb, &store2, &["import", dir]);
    assert!(text.contains("invalid or incomplete"), "{text}");
    assert!(text.contains("corrupt_objects=1"), "{text}");
    assert_no_entry_uses(&store2, victim);
    // The bad file is dropped from the dir, so the next export rewrites it.
    assert!(!victim.exists());
    cache_cmd(&sb, &sb.store, &["export", dir]);
    let store3 = sb.root.join("store-three");
    let text = cache_cmd(&sb, &store3, &["import", dir]);
    assert!(!text.contains("invalid or incomplete"), "{text}");
}

/// Hash named by an export object file (`<hash>` or `<hash>.zst`).
fn object_hash(path: &Path) -> String {
    let name = path.file_name().unwrap().to_str().unwrap();
    name.strip_suffix(".zst").unwrap_or(name).to_owned()
}

fn assert_no_entry_uses(store: &Path, object: &Path) {
    let hash = object_hash(object);
    for entry in files_under(&store.join("entries")) {
        let json = std::fs::read_to_string(entry).unwrap();
        assert!(
            !json.contains(&hash),
            "entry with a bad object {hash} imported"
        );
    }
    let mut stored = Vec::new();
    for o in files_under(&store.join("objects")) {
        stored.push(object_hash(&o));
    }
    assert!(
        !stored.contains(&hash),
        "bad object {hash} entered the store"
    );
}

#[test]
fn truncated_or_garbled_export_never_reaches_the_store() {
    let sb = Sandbox::new("xfertrunc");
    sb.run("t1", &["build"]);
    let export = sb.root.join("ci-cache");
    let dir = export.to_str().unwrap();
    cache_cmd(&sb, &sb.store, &["export", dir]);
    let mut zst: Vec<PathBuf> = files_under(&export.join("objects"))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "zst"))
        .collect();
    zst.sort_by_key(|p| std::cmp::Reverse(std::fs::metadata(p).unwrap().len()));
    assert!(zst.len() >= 2, "need two compressed objects");
    // A cache archive cut off mid-file, and one with a flipped byte.
    let truncated = &zst[0];
    let len = std::fs::metadata(truncated).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(truncated)
        .unwrap()
        .set_len(len / 2)
        .unwrap();
    let flipped = &zst[1];
    let mut bytes = std::fs::read(flipped).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x40;
    std::fs::write(flipped, &bytes).unwrap();
    // An entry file cut off mid-JSON.
    let entries = files_under(&export.join("entries"));
    let cut = &entries[0];
    let json = std::fs::read(cut).unwrap();
    std::fs::write(cut, &json[..json.len() / 2]).unwrap();

    let store2 = sb.root.join("store-two");
    let text = cache_cmd(&sb, &store2, &["import", dir]);
    assert!(text.contains("invalid or incomplete"), "{text}");
    assert!(text.contains("invalid=1"), "{text}");
    assert_no_entry_uses(&store2, truncated);
    assert_no_entry_uses(&store2, flipped);
    let cut_key = object_hash(&cut.with_extension(""));
    assert!(
        !files_under(&store2.join("entries"))
            .iter()
            .any(|e| e.to_string_lossy().contains(&cut_key)),
        "cut-off entry imported"
    );
    // Everything else arrived and verifies: no temp files left behind.
    assert!(files_under(&store2.join("entries")).len() * 2 >= entries.len());
    assert!(files_under(&store2.join("tmp")).is_empty());
}

#[test]
fn export_written_before_compression_still_imports() {
    let sb = Sandbox::new("xferold");
    sb.run("t1", &["build"]);
    let export = sb.root.join("ci-cache");
    let dir = export.to_str().unwrap();
    cache_cmd(&sb, &sb.store, &["export", dir]);
    // Rewrite the dir the way older naspeed versions wrote it: every
    // object as plain bytes under its hash.
    for path in files_under(&export.join("objects")) {
        if path.extension().is_some_and(|e| e == "zst") {
            let raw = zstd::stream::decode_all(std::fs::File::open(&path).unwrap()).unwrap();
            std::fs::write(path.with_extension(""), raw).unwrap();
            std::fs::remove_file(&path).unwrap();
        }
    }
    let entries = files_under(&export.join("entries")).len();
    let store2 = sb.root.join("store-two");
    let text = cache_cmd(&sb, &store2, &["import", dir]);
    assert!(
        text.contains(&format!("imported {entries} entries")),
        "{text}"
    );
    assert!(text.contains("compressed=0"), "{text}");

    // Re-exporting into the old dir upgrades it in place.
    let text = cache_cmd(&sb, &sb.store, &["export", dir]);
    assert!(
        files_under(&export.join("objects"))
            .iter()
            .any(|p| p.extension().is_some_and(|e| e == "zst")),
        "{text}"
    );
    let store3 = sb.root.join("store-three");
    let text = cache_cmd(&sb, &store3, &["import", dir]);
    assert!(
        text.contains(&format!("imported {entries} entries")),
        "{text}"
    );
}

#[test]
fn executables_follow_the_export_setting() {
    let sb = Sandbox::new("xferexe");
    sb.run("t1", &["build"]);
    let summary = |export: &Path| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(export.join(".naspeed/export-summary.json")).unwrap())
            .unwrap()
    };
    let all = sb.root.join("all");
    cache_cmd(&sb, &sb.store, &["export", all.to_str().unwrap()]);
    let s = summary(&all);
    assert!(s["executables"].as_u64().unwrap() >= 1, "{s}");
    assert!(s["objects_bytes"].as_u64().unwrap() < s["objects_raw_bytes"].as_u64().unwrap());

    let libs = sb.root.join("libs");
    cache_cmd(
        &sb,
        &sb.store,
        &["export", libs.to_str().unwrap(), "--executables", "no"],
    );
    let s2 = summary(&libs);
    assert_eq!(s2["executables"], 0, "{s2}");
    assert_eq!(s2["executables_skipped"], s["executables"], "{s2}");
    assert_eq!(
        s2["entries"].as_u64().unwrap() + s["executables"].as_u64().unwrap(),
        s["entries"].as_u64().unwrap()
    );
}

//! `naspeed explain`: show what went into a cache key, or which inputs
//! differ between two keys, from the records stored with each miss (see
//! `wrapper::key_inputs`).

use std::fmt::Write as _;

use anyhow::{Result, bail};

use crate::cli::ExplainArgs;
use crate::config::Settings;
use crate::store::Store;
use crate::wrapper::key_inputs::{self, FieldDiff, KeyRecord};

/// How many records `--crate` lists before diffing the newest two.
const LISTED: usize = 10;

pub fn run(args: ExplainArgs) -> Result<u8> {
    let settings = Settings::load();
    let stores: Vec<Store> = settings
        .stores
        .iter()
        .filter(|root| key_inputs::dir_exists(root))
        .map(|root| Store {
            root: root.clone(),
            cow_mode: settings.cow_mode,
        })
        .collect();
    if stores.is_empty() {
        bail!("no store has key records yet (they are written on each cache miss)");
    }
    let now = crate::store::now_secs();
    if let Some(name) = &args.crate_name {
        let mut records: Vec<KeyRecord> = stores
            .iter()
            .flat_map(|s| key_inputs::by_crate(s, name))
            .collect();
        records.sort_by_key(|r| std::cmp::Reverse(r.created));
        if records.is_empty() {
            bail!("no key records for crate {name}");
        }
        println!(
            "{} recorded key(s) for {name}, newest first:",
            records.len()
        );
        for r in records.iter().take(LISTED) {
            println!("  {}  {}", r.key, ago(now, r.created));
        }
        match records.as_slice() {
            [only] => print!("\n{}", show(only, now)),
            [newer, older, ..] => print!("\n{}", compare(older, newer, now)),
            [] => {}
        }
        return Ok(0);
    }
    let records = args
        .keys
        .iter()
        .map(|k| find(&stores, k))
        .collect::<Result<Vec<_>>>()?;
    match records.as_slice() {
        [one] => print!("{}", show(one, now)),
        [a, b] => print!("{}", compare(a, b, now)),
        _ => bail!("give one or two keys, or --crate <name>"),
    }
    Ok(0)
}

fn find(stores: &[Store], arg: &str) -> Result<KeyRecord> {
    for store in stores {
        if let Some(key) = key_inputs::resolve_one(store, arg)?
            && let Some(rec) = key_inputs::read(store, &key)
        {
            return Ok(rec);
        }
    }
    bail!(
        "no key record for {arg}: records exist only for entries stored by this naspeed version (one per miss)"
    )
}

fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

const LEGEND: &str = "values: `=text` is the argument as hashed (paths as placeholders), `#hash` a hash prefix of a value that is not shown\n";

fn header(tag: &str, r: &KeyRecord, now: u64) -> String {
    format!(
        "{tag}{}  {}  (tier 1 {}, recorded {})\n",
        r.key,
        r.crate_name,
        &r.tier1[..r.tier1.len().min(16)],
        ago(now, r.created)
    )
}

/// Every recorded field of one key.
pub fn show(r: &KeyRecord, now: u64) -> String {
    let mut out = header("", r, now);
    out.push_str(LEGEND);
    for (title, fields) in [("tier 1", &r.tier1_fields), ("tier 2", &r.tier2_fields)] {
        let _ = writeln!(out, "{title} ({} fields):", fields.len());
        for (label, value) in fields {
            let _ = writeln!(out, "  {label} {value}");
        }
    }
    out
}

fn diff_section(out: &mut String, title: &str, diffs: &[FieldDiff]) {
    if diffs.is_empty() {
        let _ = writeln!(out, "{title}: same fields");
        return;
    }
    let _ = writeln!(out, "{title}: {} field(s) differ", diffs.len());
    for d in diffs {
        let side = |v: &[String]| {
            if v.is_empty() {
                "(absent)".to_owned()
            } else {
                v.join(" ")
            }
        };
        let _ = writeln!(
            out,
            "  {}\n    a: {}\n    b: {}",
            d.label,
            side(&d.a),
            side(&d.b)
        );
    }
}

/// The fields that differ between `a` and `b`.
pub fn compare(a: &KeyRecord, b: &KeyRecord, now: u64) -> String {
    let mut out = header("a  ", a, now);
    out.push_str(&header("b  ", b, now));
    if a.key == b.key {
        out.push_str("same key\n");
        return out;
    }
    out.push_str(LEGEND);
    let t1 = key_inputs::diff(&a.tier1_fields, &b.tier1_fields);
    if a.tier1 != b.tier1 && t1.is_empty() {
        out.push_str(
            "tier 1: keys differ but no recorded field does (key version or a truncated record)\n",
        );
    } else {
        diff_section(&mut out, "tier 1", &t1);
    }
    diff_section(
        &mut out,
        "tier 2",
        &key_inputs::diff(&a.tier2_fields, &b.tier2_fields),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(key: &str, tier1: &str, t1: &[(&str, &str)], t2: &[(&str, &str)]) -> KeyRecord {
        let fields = |v: &[(&str, &str)]| {
            v.iter()
                .map(|(l, x)| (l.to_string(), key_inputs::shown(l, x)))
                .collect()
        };
        KeyRecord {
            version: key_inputs::RECORD_VERSION,
            key: key.into(),
            tier1: tier1.into(),
            crate_name: "naspeed".into(),
            unit: "u".into(),
            created: 100,
            tier1_fields: fields(t1),
            tier2_fields: fields(t2),
        }
    }

    #[test]
    fn compare_names_the_changed_field_only() {
        let a = rec(
            "aaaa",
            "t1a",
            &[("arg--crate-name", "naspeed"), ("dir:@P@/build/n/out", "x")],
            &[("file:src/lib.rs", "h")],
        );
        let b = rec(
            "bbbb",
            "t1b",
            &[("arg--crate-name", "naspeed"), ("dir:@P@/build/n/out", "y")],
            &[("file:src/lib.rs", "h")],
        );
        let text = compare(&a, &b, 160);
        assert!(text.contains("tier 1: 1 field(s) differ"), "{text}");
        assert!(text.contains("  dir:@P@/build/n/out\n"), "{text}");
        assert!(!text.contains("arg--crate-name"), "{text}");
        assert!(text.contains("tier 2: same fields"), "{text}");
        assert!(text.contains("recorded 1m ago"), "{text}");
        assert!(compare(&a, &a, 100).contains("same key"));
    }

    #[test]
    fn show_lists_every_field_without_secret_values() {
        let r = rec(
            "aaaa",
            "t1",
            &[("arg--edition", "2024"), ("env:CARGO_PKG_NAME", "naspeed")],
            &[("env-dep:API_TOKEN", "s3cr3t")],
        );
        let text = show(&r, 100);
        assert!(text.contains("arg--edition =2024"));
        assert!(text.contains("env-dep:API_TOKEN #"));
        assert!(!text.contains("s3cr3t"));
    }
}

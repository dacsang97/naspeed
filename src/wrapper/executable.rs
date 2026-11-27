//! Storing linked executables: binaries (`--crate-type bin`) and test
//! harnesses (`--test`). The key side is `link_inputs`.
//!
//! An executable entry holds the binary (exec bits kept: objects keep their
//! mode, restores add only the owner's write bit), its `.d` file, and the
//! debug info the link left next to it: with macOS's default
//! `split-debuginfo=unpacked` the `<stem>.<cgu>.rcgu.o` objects, with
//! `packed` the `<stem>.dSYM` bundle (stored file by file), on Linux any
//! `.dwo`/`.dwp`. A restore is a CoW clone of the same bytes, so the ad-hoc
//! code signature ld64 writes stays valid.
//!
//! Debug info and other target dirs: with `unpacked`, ld64 records each
//! object's absolute path in the binary's debug map (`N_OSO`). A binary
//! restored into the target dir it was linked in finds its objects (they are
//! restored with it). Restored into another target dir it still runs the
//! same, but debuggers and backtrace symbolication look for the objects in
//! the original target dir; once that dir is gone or rebuilt, they lose
//! file/line info for that binary's own code. `packed` and Linux's default
//! keep debug info self-contained.
//!
//! Executables change on every edit of any crate they link, and an entry is
//! about the binary's size (100+ MB in debug builds). So that an edit loop
//! does not fill the store with binaries nobody restores again, each
//! executable unit (same output in the same profile layout, any checkout)
//! keeps only its newest entry: storing one drops the entry it replaces.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};

use super::key_inputs;
use super::link_inputs::{self, LinkScope};
use crate::store::Store;
use crate::store::path_placeholders::Placeholders;

/// An output waiting to be stored: (name relative to the out dir, path, mode).
pub type Pending = (String, PathBuf, u32);

/// Add the files of `<stem>.dSYM` written by this link (named relative to
/// the out dir, e.g. `app.dSYM/Contents/Resources/DWARF/app`).
pub fn collect_bundle(
    out_dir: &Path,
    name: &str,
    since: SystemTime,
    pending: &mut Vec<Pending>,
) -> Result<()> {
    let mut stack = vec![out_dir.join(name)];
    let mut found = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(out_dir)
                    .context("bundle file outside the out dir")?
                    .to_string_lossy()
                    .replace('\\', "/");
                found.push((rel, path, crate::platform::mode_of(&meta), meta.modified()?));
            } else {
                bail!("unexpected non-file output {}", path.display());
            }
        }
    }
    // A bundle left over from an earlier link (another split-debuginfo
    // setting) is not this link's output.
    if found.iter().any(|(.., modified)| *modified >= since) {
        found.sort();
        pending.extend(
            found
                .into_iter()
                .map(|(rel, path, mode, _)| (rel, path, mode)),
        );
    }
    Ok(())
}

/// What the command line rustc printed to `printed` says about a link.
pub struct Link {
    /// Manifest entries (`link:<path>`) for the files the link read.
    pub deps: Vec<String>,
    /// The link's own objects, to store with the binary whatever their mtime.
    pub own_objects: Vec<PathBuf>,
}

/// Read the printed link command. A missing or unreadable one refuses the
/// store: the key would not cover the link.
pub fn read_link(printed: &Path, scope: &LinkScope, ph: &Placeholders) -> Result<Link> {
    let text = std::fs::read_to_string(printed)
        .with_context(|| format!("read the printed link command {}", printed.display()))?;
    let Some(cmd) = link_inputs::parse_command(&text) else {
        bail!("could not parse the printed link command");
    };
    let deps = link_inputs::manifest_entries(&link_inputs::link_files(&cmd, scope), ph);
    // An entry tier 2 would not hash leaves that input out of the key.
    for dep in &deps {
        let encoded = dep.strip_prefix(link_inputs::LINK_DEP).unwrap_or(dep);
        if let Err(why) = link_inputs::check_link_dep(encoded) {
            bail!("link input cannot be keyed: {why}");
        }
    }
    Ok(Link {
        deps,
        own_objects: link_inputs::own_objects(&cmd, scope),
    })
}

/// Add the link's own objects that the mtime filter left out.
pub fn add_own_objects(
    pending: &mut Vec<Pending>,
    out_dir: &Path,
    objects: Vec<PathBuf>,
) -> Result<()> {
    for path in objects {
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if pending.iter().any(|(n, ..)| *n == name) {
            continue;
        }
        let meta = std::fs::metadata(out_dir.join(&name))?;
        pending.push((name, path, crate::platform::mode_of(&meta)));
    }
    Ok(())
}

/// Refuse an executable whose outputs total more than `max_mb` MiB (0: no
/// limit).
pub fn check_size(pending: &[Pending], max_mb: u64) -> Result<()> {
    if max_mb == 0 {
        return Ok(());
    }
    let total: u64 = pending
        .iter()
        .filter_map(|(_, path, _)| std::fs::metadata(path).ok())
        .map(|m| m.len())
        .sum();
    if total > max_mb.saturating_mul(1024 * 1024) {
        bail!(
            "outputs are {} MiB, above executable_cache_max_entry_mb = {max_mb}",
            total / (1024 * 1024)
        );
    }
    Ok(())
}

/// Drop the entry `unit` had before `key` was stored for it (call before
/// recording `key`). Its objects go with the next gc. A restore racing with
/// this fails its size check and recompiles.
pub fn drop_replaced(store: &Store, unit: &str, key: &str) {
    if let Some(previous) = key_inputs::previous(store, unit)
        && previous.key != key
        && store.read_entry(&previous.key).is_some()
    {
        store.remove_entry(&previous.key);
        tracing::debug!(
            crate_name = %previous.crate_name,
            key = %previous.key,
            "replaced executable entry dropped"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_are_stored_file_by_file_when_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let dwarf = dir.path().join("app-1.dSYM/Contents/Resources/DWARF");
        std::fs::create_dir_all(&dwarf).unwrap();
        std::fs::write(dwarf.join("app-1"), b"dwarf").unwrap();
        std::fs::write(dir.path().join("app-1.dSYM/Contents/Info.plist"), b"plist").unwrap();
        let before = SystemTime::now() - std::time::Duration::from_secs(5);
        let mut pending = Vec::new();
        collect_bundle(dir.path(), "app-1.dSYM", before, &mut pending).unwrap();
        let names: Vec<_> = pending.iter().map(|(n, ..)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "app-1.dSYM/Contents/Info.plist",
                "app-1.dSYM/Contents/Resources/DWARF/app-1"
            ]
        );
        let mut stale = Vec::new();
        let after = SystemTime::now() + std::time::Duration::from_secs(5);
        collect_bundle(dir.path(), "app-1.dSYM", after, &mut stale).unwrap();
        assert!(stale.is_empty(), "an older bundle is not this link's");
    }

    #[test]
    fn executable_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-1");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(3 * 1024 * 1024)
            .unwrap();
        let pending = vec![("app-1".to_owned(), path, 0o755)];
        assert!(check_size(&pending, 0).is_ok());
        assert!(check_size(&pending, 3).is_ok());
        assert!(check_size(&pending, 2).is_err());
    }
}

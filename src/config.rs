//! naspeed's own settings: `<config dir>/config.toml` plus `NASPEED_*` env
//! overrides. Read on every wrapper call, so it stays a tiny flat file.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use toml_edit::{DocumentMut, value};

/// Memory left untouched on top of the running jobs' reservations. Each
/// rustc also reserves its own learned peak, so this is only a safety margin
/// for everything else on the machine.
pub const DEFAULT_MIN_FREE_MEM_MB: u64 = 1024;
/// Default slots allow one rustc per this much RAM (and per CPU).
const RAM_PER_DEFAULT_SLOT: u64 = 2 * 1024 * 1024 * 1024;
pub const DEFAULT_STORE_CAP_GB: f64 = 20.0;
pub const DEFAULT_STORE_MAX_AGE_DAYS: f64 = 14.0;
/// Below this share of free space on a store's volume, misses are not stored.
/// A nearly full SSD fragments every write and stalls its controller; on
/// USB enclosures those stalls end in a reset (the drive disconnects).
pub const DEFAULT_MIN_FREE_DISK_PCT: f64 = 10.0;
/// Workspace crates whose outputs exceed this are not stored: a big crate
/// rebuilt on every save pins a fresh copy per save and almost never hits.
pub const DEFAULT_WORKSPACE_CACHE_MAX_ENTRY_MB: u64 = 256;
/// Executables (binaries, test harnesses) bigger than this, debug info
/// included, are linked but not stored. Each executable unit keeps only its
/// newest entry, so this bounds one entry, not the edit loop's churn.
pub const DEFAULT_EXECUTABLE_CACHE_MAX_ENTRY_MB: u64 = 1024;
/// How long a wrapper waits for a peer to answer a lookup (manifest and
/// entry) before it compiles locally; a peer that misses it is skipped for a
/// minute like an unreachable one.
pub const DEFAULT_REMOTE_WAIT_MS: u64 = 500;

/// Which executable entries (binaries, test harnesses) `cache export` takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ExportExecutables {
    /// Never: libraries and build scripts only.
    No,
    /// After every other entry, with whatever room the cap leaves.
    Fill,
    /// Like any other entry, most recently used first.
    Yes,
}

impl ExportExecutables {
    pub fn parse(v: &str) -> Option<ExportExecutables> {
        match v.trim().to_ascii_lowercase().as_str() {
            "no" | "false" | "0" | "never" => Some(ExportExecutables::No),
            "fill" | "last" => Some(ExportExecutables::Fill),
            "yes" | "true" | "1" | "always" => Some(ExportExecutables::Yes),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CowMode {
    /// clonefile / reflink, falling back to a plain copy.
    Auto,
    /// Never clone; always copy (testing, or filesystems with broken clones).
    Copy,
    /// Hardlink objects into target/. Opt-in only: objects must stay read-only.
    Hardlink,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub config_dir: PathBuf,
    /// Store roots, one per volume. A target dir is only cached through a
    /// store on the same device.
    pub stores: Vec<PathBuf>,
    pub slots: usize,
    pub min_free_mem_mb: u64,
    pub store_cap_gb: f64,
    pub cow_mode: CowMode,
    pub disabled: bool,
    /// Cache registry crates' build-script runs (OUT_DIR + output).
    pub build_script_cache: bool,
    /// gc evicts store entries unused for longer than this.
    pub store_max_age_days: f64,
    /// Misses are not stored while the store's volume has less free space
    /// than this percentage; gc runs early instead. 0 disables the guard.
    pub min_free_disk_pct: f64,
    /// Workspace (local) crates whose outputs total more than this many MiB
    /// are compiled but not stored. 0 removes the limit.
    pub workspace_cache_max_entry_mb: u64,
    /// Cache workspace members and path dependencies (keyed per source file).
    pub workspace_cache: bool,
    /// Cache linked executables: binaries and test harnesses (keyed on
    /// everything the link reads, see `wrapper::link_inputs`).
    pub executable_cache: bool,
    /// Executables whose outputs total more than this many MiB are linked
    /// but not stored. 0 removes the limit.
    pub executable_cache_max_entry_mb: u64,
    /// Use verified local ActionResults for workspace libraries.
    pub rust_action_cache: bool,
    /// Peer stores (`naspeed cache serve`, e.g. over Tailscale) asked on a
    /// local miss, in order.
    pub remotes: Vec<String>,
    /// Bearer token for peers; read only when a peer is contacted.
    pub remote_token_file: PathBuf,
    /// Bound on a peer lookup before compiling locally (see
    /// `DEFAULT_REMOTE_WAIT_MS`). Object downloads get their own budget.
    pub remote_wait_ms: u64,
    /// CI: a peer that cannot be asked (down, too slow, bad data) fails the
    /// compile instead of falling back to a local build. Clean misses still
    /// compile.
    pub remote_required: bool,
    /// Executable entries in `cache export`.
    pub export_executables: ExportExecutables,
    /// After a workspace crate is restored from the store, rebuild its
    /// incremental state in the background so the next edit is incremental.
    pub warm_incremental: bool,
}

/// `$HOME`; on Windows `%USERPROFILE%` first, like cargo and rustup (a
/// `HOME` set by MSYS or Cygwin is not where `.cargo` lives).
pub fn home_dir() -> PathBuf {
    let var = |name| std::env::var_os(name).filter(|h| !h.is_empty());
    let home = if cfg!(windows) {
        var("USERPROFILE").or_else(|| var("HOME"))
    } else {
        var("HOME")
    };
    home.map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("NASPEED_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    home_dir().join(".config").join("naspeed")
}

pub fn cargo_home() -> PathBuf {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".cargo"))
}

/// One slot per CPU, but no more than one per 2 GiB of RAM: a 16 GB laptop
/// with 12 cores gets 8, an 8 GB one gets 4.
pub fn default_slots() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);
    slots_for(cpus, crate::jobserver::memory_probe::total_bytes())
}

fn slots_for(cpus: usize, total_ram: Option<u64>) -> usize {
    let by_ram = total_ram.map_or(usize::MAX, |b| (b / RAM_PER_DEFAULT_SLOT).max(1) as usize);
    cpus.min(by_ram).max(1)
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| !v.is_empty() && v != "0" && v != "false")
        .unwrap_or(false)
}

impl Settings {
    pub fn load() -> Settings {
        let config_dir = config_dir();
        let doc = read_doc(&config_dir.join("config.toml")).unwrap_or_default();
        let mut settings = Settings::from_doc(config_dir, &doc);
        settings.apply_env();
        if cfg!(windows) && settings.cow_mode == CowMode::Hardlink {
            // The read-only attribute of store objects is shared by every hard
            // link, so rustc could not overwrite them on a rebuild.
            settings.cow_mode = CowMode::Auto;
        }
        settings
    }

    pub(crate) fn from_doc(config_dir: PathBuf, doc: &DocumentMut) -> Settings {
        let stores = doc
            .get("stores")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let int = |key: &str| doc.get(key).and_then(|v| v.as_integer());
        let cow_mode = match doc.get("cow_mode").and_then(|v| v.as_str()) {
            Some("copy") => CowMode::Copy,
            Some("hardlink") => CowMode::Hardlink,
            _ => CowMode::Auto,
        };
        let remotes = doc
            .get("remotes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let remote_token_file = doc
            .get("remote_token_file")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir.join("remote.token"));
        Settings {
            config_dir,
            stores,
            slots: int("slots")
                .filter(|n| *n > 0)
                .map(|n| n as usize)
                .unwrap_or_else(default_slots),
            min_free_mem_mb: int("min_free_mem_mb")
                .map(|n| n.max(0) as u64)
                .unwrap_or(DEFAULT_MIN_FREE_MEM_MB),
            store_cap_gb: doc
                .get("store_cap_gb")
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .unwrap_or(DEFAULT_STORE_CAP_GB),
            cow_mode,
            disabled: false,
            build_script_cache: doc
                .get("build_script_cache")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            store_max_age_days: doc
                .get("store_max_age_days")
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .unwrap_or(DEFAULT_STORE_MAX_AGE_DAYS),
            min_free_disk_pct: doc
                .get("min_free_disk_pct")
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .map(|p| p.clamp(0.0, 100.0))
                .unwrap_or(DEFAULT_MIN_FREE_DISK_PCT),
            workspace_cache_max_entry_mb: int("workspace_cache_max_entry_mb")
                .map(|n| n.max(0) as u64)
                .unwrap_or(DEFAULT_WORKSPACE_CACHE_MAX_ENTRY_MB),
            workspace_cache: doc
                .get("workspace_cache")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            executable_cache: doc
                .get("executable_cache")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            executable_cache_max_entry_mb: int("executable_cache_max_entry_mb")
                .map(|n| n.max(0) as u64)
                .unwrap_or(DEFAULT_EXECUTABLE_CACHE_MAX_ENTRY_MB),
            rust_action_cache: doc
                .get("rust_action_cache")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            remotes,
            remote_token_file,
            remote_wait_ms: int("remote_wait_ms")
                .map(|n| n.max(0) as u64)
                .unwrap_or(DEFAULT_REMOTE_WAIT_MS),
            remote_required: doc
                .get("remote_required")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            export_executables: doc
                .get("export_executables")
                .and_then(|v| {
                    v.as_str().and_then(ExportExecutables::parse).or_else(|| {
                        v.as_bool().map(|b| {
                            if b {
                                ExportExecutables::Yes
                            } else {
                                ExportExecutables::No
                            }
                        })
                    })
                })
                .unwrap_or(ExportExecutables::Fill),
            warm_incremental: doc
                .get("warm_incremental")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
        }
    }

    fn apply_env(&mut self) {
        if let Some(store) = std::env::var_os("NASPEED_STORE") {
            self.stores = vec![PathBuf::from(store)];
        }
        if let Some(n) = std::env::var("NASPEED_SLOTS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
        {
            self.slots = n;
        }
        if let Some(n) = std::env::var("NASPEED_MIN_FREE_MEM_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.min_free_mem_mb = n;
        }
        if let Some(p) = std::env::var("NASPEED_MIN_FREE_DISK_PCT")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|p| p.is_finite())
        {
            self.min_free_disk_pct = p.clamp(0.0, 100.0);
        }
        if let Some(n) = std::env::var("NASPEED_WORKSPACE_CACHE_MAX_ENTRY_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.workspace_cache_max_entry_mb = n;
        }
        match std::env::var("NASPEED_COW_MODE").as_deref() {
            Ok("copy") => self.cow_mode = CowMode::Copy,
            Ok("hardlink") => self.cow_mode = CowMode::Hardlink,
            Ok("auto") => self.cow_mode = CowMode::Auto,
            _ => {}
        }
        self.disabled = env_flag("NASPEED_DISABLE");
        if let Ok(v) = std::env::var("NASPEED_BUILD_SCRIPT_CACHE") {
            self.build_script_cache = !(v == "0" || v == "false");
        }
        if let Ok(v) = std::env::var("NASPEED_WORKSPACE_CACHE") {
            self.workspace_cache = !(v == "0" || v == "false");
        }
        if let Ok(v) = std::env::var("NASPEED_EXECUTABLE_CACHE") {
            self.executable_cache = !(v == "0" || v == "false");
        }
        if let Some(n) = std::env::var("NASPEED_EXECUTABLE_CACHE_MAX_ENTRY_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.executable_cache_max_entry_mb = n;
        }
        if std::env::var_os("NASPEED_RUST_ACTION_CACHE").is_some() {
            self.rust_action_cache = env_flag("NASPEED_RUST_ACTION_CACHE");
        }
        if let Ok(v) = std::env::var("NASPEED_WARM_INCREMENTAL") {
            self.warm_incremental = !(v == "0" || v == "false");
        }
        if let Some(n) = std::env::var("NASPEED_REMOTE_WAIT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.remote_wait_ms = n;
        }
        if std::env::var_os("NASPEED_REMOTE_REQUIRED").is_some() {
            self.remote_required = env_flag("NASPEED_REMOTE_REQUIRED");
        }
        if let Some(v) = std::env::var("NASPEED_EXPORT_EXECUTABLES")
            .ok()
            .as_deref()
            .and_then(ExportExecutables::parse)
        {
            self.export_executables = v;
        }
        // Comma-separated; empty turns peers off for this shell.
        if let Ok(v) = std::env::var("NASPEED_REMOTES") {
            self.remotes = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
        }
    }

    pub fn slots_dir(&self) -> PathBuf {
        self.config_dir.join("slots")
    }

    /// `NASPEED_REMOTE_TOKEN`, else the first line of `remote_token_file`.
    pub fn remote_token(&self) -> Option<String> {
        if let Ok(t) = std::env::var("NASPEED_REMOTE_TOKEN")
            && !t.trim().is_empty()
        {
            return Some(t.trim().to_owned());
        }
        std::fs::read_to_string(&self.remote_token_file)
            .ok()
            .and_then(|t| t.lines().next().map(|l| l.trim().to_owned()))
            .filter(|t| !t.is_empty())
    }
}

pub fn read_doc(path: &Path) -> Result<DocumentMut> {
    let text = std::fs::read_to_string(path)?;
    text.parse::<DocumentMut>()
        .with_context(|| format!("parse {}", path.display()))
}

/// Persist the store list (and leave every other key as the owner wrote it).
pub fn save_stores(config_dir: &Path, stores: &[PathBuf]) -> Result<()> {
    std::fs::create_dir_all(config_dir)?;
    let path = config_dir.join("config.toml");
    let mut doc = read_doc(&path).unwrap_or_default();
    let mut arr = toml_edit::Array::new();
    for store in stores {
        arr.push(store.to_string_lossy().as_ref());
    }
    doc["stores"] = value(arr);
    std::fs::write(&path, doc.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flat_config() {
        let doc: DocumentMut = r#"
stores = ["/Volumes/Work/.naspeed"]
slots = 6
min_free_mem_mb = 1024
store_cap_gb = 12.5
cow_mode = "copy"
min_free_disk_pct = 15
workspace_cache_max_entry_mb = 64
executable_cache = false
executable_cache_max_entry_mb = 300
remotes = ["http://buildbox:7878"]
remote_wait_ms = 250
remote_required = true
export_executables = "no"
"#
        .parse()
        .unwrap();
        let s = Settings::from_doc(PathBuf::from("/tmp/x"), &doc);
        assert_eq!(s.stores, vec![PathBuf::from("/Volumes/Work/.naspeed")]);
        assert_eq!(s.slots, 6);
        assert_eq!(s.min_free_mem_mb, 1024);
        assert_eq!(s.store_cap_gb, 12.5);
        assert_eq!(s.cow_mode, CowMode::Copy);
        assert_eq!(s.min_free_disk_pct, 15.0);
        assert_eq!(s.workspace_cache_max_entry_mb, 64);
        assert!(!s.executable_cache);
        assert_eq!(s.executable_cache_max_entry_mb, 300);
        assert_eq!(s.remotes, vec!["http://buildbox:7878".to_string()]);
        assert_eq!(s.remote_token_file, PathBuf::from("/tmp/x/remote.token"));
        assert_eq!(s.remote_wait_ms, 250);
        assert!(s.remote_required);
        assert_eq!(s.export_executables, ExportExecutables::No);
        let defaults = Settings::from_doc(PathBuf::from("/tmp/x"), &DocumentMut::new());
        assert_eq!(defaults.remote_wait_ms, DEFAULT_REMOTE_WAIT_MS);
        assert!(!defaults.remote_required);
        assert_eq!(defaults.export_executables, ExportExecutables::Fill);
        for (text, want) in [
            ("fill", Some(ExportExecutables::Fill)),
            ("YES", Some(ExportExecutables::Yes)),
            ("0", Some(ExportExecutables::No)),
            ("sometimes", None),
        ] {
            assert_eq!(ExportExecutables::parse(text), want, "{text}");
        }
    }

    #[test]
    fn defaults_when_empty() {
        let s = Settings::from_doc(PathBuf::from("/tmp/x"), &DocumentMut::new());
        assert!(s.stores.is_empty());
        assert_eq!(s.slots, default_slots());
        assert_eq!(s.store_cap_gb, DEFAULT_STORE_CAP_GB);
        assert_eq!(s.cow_mode, CowMode::Auto);
        assert_eq!(s.min_free_disk_pct, DEFAULT_MIN_FREE_DISK_PCT);
        assert_eq!(
            s.workspace_cache_max_entry_mb,
            DEFAULT_WORKSPACE_CACHE_MAX_ENTRY_MB
        );
        assert!(s.executable_cache);
        assert_eq!(
            s.executable_cache_max_entry_mb,
            DEFAULT_EXECUTABLE_CACHE_MAX_ENTRY_MB
        );
    }

    #[test]
    fn default_slots_respect_ram() {
        const GB: u64 = 1024 * 1024 * 1024;
        assert_eq!(slots_for(12, Some(16 * GB)), 8);
        assert_eq!(slots_for(8, Some(8 * GB)), 4);
        assert_eq!(slots_for(8, Some(64 * GB)), 8);
        assert_eq!(slots_for(4, Some(GB)), 1);
        assert_eq!(slots_for(6, None), 6);
    }
}

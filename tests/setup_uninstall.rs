//! `setup` / `uninstall` against a throwaway CARGO_HOME and config dir.

use std::path::{Path, PathBuf};
use std::process::Command;

const NASPEED: &str = env!("CARGO_BIN_EXE_naspeed");

const ORIGINAL: &str = "# Existing user config.\n[build]\nrustc-wrapper = \"sccache\"\njobs = 2\nincremental = false\n\n[env]\nSCCACHE_IDLE_TIMEOUT = \"600\"\n";

struct Home {
    _dir: tempfile::TempDir,
    home: PathBuf,
    cargo_home: PathBuf,
    config: PathBuf,
    store: PathBuf,
}

impl Home {
    fn new(config_text: Option<&str>) -> Home {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cargo_home = home.join(".cargo");
        std::fs::create_dir_all(&cargo_home).unwrap();
        if let Some(text) = config_text {
            std::fs::write(cargo_home.join("config.toml"), text).unwrap();
        }
        let store = dir.path().join("store");
        Home {
            config: home.join(".config/naspeed"),
            home,
            cargo_home,
            store,
            _dir: dir,
        }
    }

    /// Any program with this throwaway home in effect.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("NO_COLOR", "1")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("CARGO_HOME", &self.cargo_home)
            .env("NASPEED_CONFIG_DIR", &self.config)
            .env_remove("RUSTC_WRAPPER")
            .env_remove("NASPEED_STORE");
        cmd
    }

    fn naspeed(&self, args: &[&str]) -> String {
        let out = self.command(NASPEED).args(args).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "naspeed {args:?} failed: {text}");
        text
    }

    fn setup(&self) -> String {
        self.naspeed(&["setup", "--store", self.store.to_str().unwrap()])
    }

    fn config_text(&self) -> Option<String> {
        std::fs::read_to_string(self.cargo_home.join("config.toml")).ok()
    }

    fn first_backup(&self) -> PathBuf {
        self.config.join("backups/config.toml.before-naspeed")
    }
}

fn bin(home: &Home) -> PathBuf {
    home.cargo_home
        .join("bin")
        .join(format!("naspeed{}", std::env::consts::EXE_SUFFIX))
}

/// `build.rustc-wrapper` as a string (TOML may quote a Windows path either way).
fn rustc_wrapper(cfg: &str) -> Option<String> {
    let doc: toml_edit::DocumentMut = cfg.parse().unwrap();
    doc.get("build")?
        .get("rustc-wrapper")?
        .as_str()
        .map(str::to_owned)
}

/// The `ns` alias: a symlink to `naspeed` on Unix, a hard link (or copy)
/// with the same bytes on Windows.
fn assert_ns_alias(ns: &Path, bin: &Path) {
    if cfg!(windows) {
        assert_eq!(std::fs::read(ns).unwrap(), std::fs::read(bin).unwrap());
    } else {
        assert_eq!(std::fs::read_link(ns).unwrap(), PathBuf::from("naspeed"));
    }
}

#[test]
fn setup_then_uninstall_is_byte_identical() {
    let h = Home::new(Some(ORIGINAL));
    let out = h.setup();
    let cfg = h.config_text().unwrap();
    assert_eq!(
        rustc_wrapper(&cfg).as_deref(),
        Some(bin(&h).to_string_lossy().as_ref()),
        "{cfg}"
    );
    // The owner's `jobs` wins; setup writes none by default.
    assert!(cfg.contains("jobs = 2"), "{cfg}");
    assert!(
        cfg.contains("incremental = false"),
        "incremental kept off by default"
    );
    assert!(!cfg.contains("SCCACHE_"));
    assert!(cfg.starts_with("# Existing user config."));
    assert!(bin(&h).is_file());
    let ns = h
        .cargo_home
        .join("bin")
        .join(format!("ns{}", std::env::consts::EXE_SUFFIX));
    assert_ns_alias(&ns, &bin(&h));
    // Through the alias: CLI only, never wrapper mode.
    let help_out = Command::new(&ns).arg("--help").output().unwrap();
    let help = String::from_utf8_lossy(&help_out.stdout);
    for cmd in ["dev", "release", "image", "ci", "cache", "setup", "gc"] {
        assert!(help.contains(cmd), "ns --help lacks {cmd}: {help}");
    }
    let rustc_out = Command::new(&ns)
        .args(["rustc", "--version"])
        .output()
        .unwrap();
    assert!(!rustc_out.status.success(), "ns rustc must not run rustc");
    assert!(out.contains("incremental = false kept"), "{out}");

    h.naspeed(&["uninstall"]);
    assert_eq!(h.config_text().unwrap(), ORIGINAL);
    assert!(!bin(&h).exists());
    assert!(ns.symlink_metadata().is_err(), "ns alias removed");
}

#[test]
fn uninstall_keeps_later_owner_edits() {
    let h = Home::new(Some(ORIGINAL));
    h.setup();
    let edited = h
        .config_text()
        .unwrap()
        .replace("[env]", "[env]\nMY_VAR = \"1\"");
    std::fs::write(h.cargo_home.join("config.toml"), edited).unwrap();
    h.naspeed(&["uninstall"]);
    let cfg = h.config_text().unwrap();
    assert!(cfg.contains("MY_VAR = \"1\""), "{cfg}");
    assert!(cfg.contains("rustc-wrapper = \"sccache\""), "{cfg}");
    assert!(cfg.contains("jobs = 2"));
    assert!(cfg.contains("SCCACHE_IDLE_TIMEOUT = \"600\""));
}

#[test]
fn second_setup_keeps_first_backup_and_is_idempotent() {
    let h = Home::new(Some(ORIGINAL));
    h.setup();
    let after_first = h.config_text().unwrap();
    let out = h.setup();
    assert!(out.contains("cargo config already set"), "{out}");
    assert_eq!(h.config_text().unwrap(), after_first);
    assert_eq!(std::fs::read_to_string(h.first_backup()).unwrap(), ORIGINAL);
    let backups = std::fs::read_dir(h.config.join("backups")).unwrap().count();
    assert_eq!(backups, 2, "first backup + one timestamped backup");
    h.naspeed(&["uninstall"]);
    assert_eq!(h.config_text().unwrap(), ORIGINAL);
}

#[test]
fn explicit_jobs_is_written_and_a_later_default_setup_removes_it() {
    let h = Home::new(Some(ORIGINAL));
    let store = h.store.to_str().unwrap().to_owned();
    h.naspeed(&["setup", "--store", &store, "--jobs", "4"]);
    assert!(h.config_text().unwrap().contains("jobs = 4"));
    // Setup without `--jobs` (as after upgrading from a version that wrote 4
    // by default) removes the `jobs` it wrote, so cargo runs one job per core
    // and memory admission decides; uninstall still restores the original.
    let out = h.setup();
    assert!(out.contains("cargo config updated"), "{out}");
    let cfg = h.config_text().unwrap();
    assert!(!cfg.contains("jobs"), "{cfg}");
    // The owner's value comes back (re-added at the end of `[build]`).
    h.naspeed(&["uninstall"]);
    let cfg = h.config_text().unwrap();
    assert!(cfg.contains("jobs = 2"), "{cfg}");
    assert_eq!(rustc_wrapper(&cfg).as_deref(), Some("sccache"), "{cfg}");

    // A `jobs` the owner set after setup is theirs: kept.
    let h = Home::new(Some(ORIGINAL));
    let store = h.store.to_str().unwrap().to_owned();
    h.naspeed(&["setup", "--store", &store, "--jobs", "4"]);
    let edited = h.config_text().unwrap().replace("jobs = 4", "jobs = 6");
    std::fs::write(h.cargo_home.join("config.toml"), edited).unwrap();
    h.setup();
    assert!(h.config_text().unwrap().contains("jobs = 6"));

    // No config at all: no `jobs` is written.
    let h = Home::new(None);
    h.setup();
    assert!(!h.config_text().unwrap().contains("jobs"));
}

#[test]
fn incremental_and_deps_debug_are_set_and_undone() {
    let h = Home::new(Some(ORIGINAL));
    let store = h.store.to_str().unwrap().to_owned();
    h.naspeed(&[
        "setup",
        "--store",
        &store,
        "--enable-incremental",
        "--deps-debug",
        "line-tables-only",
    ]);
    let cfg = h.config_text().unwrap();
    assert!(!cfg.contains("incremental"), "{cfg}");
    assert!(cfg.contains("[profile.dev.package.\"*\"]"), "{cfg}");
    assert!(cfg.contains("debug = \"line-tables-only\""), "{cfg}");
    h.naspeed(&["uninstall"]);
    assert_eq!(h.config_text().unwrap(), ORIGINAL);
}

#[test]
fn missing_config_is_removed_again() {
    let h = Home::new(None);
    h.setup();
    assert!(h.config_text().is_some());
    h.naspeed(&["uninstall"]);
    assert!(h.config_text().is_none());
}

#[test]
fn uninstall_without_state_uses_first_backup() {
    let h = Home::new(Some(ORIGINAL));
    h.setup();
    std::fs::remove_file(h.config.join("setup-state.json")).unwrap();
    h.naspeed(&["uninstall"]);
    assert_eq!(h.config_text().unwrap(), ORIGINAL);
}

#[test]
fn status_runs_and_reports_store() {
    let h = Home::new(Some(ORIGINAL));
    h.setup();
    let out = h.naspeed(&["status"]);
    assert!(out.contains("cargo wraps rustc with naspeed"), "{out}");
    assert!(
        out.contains(&format!(
            "path={}",
            naspeed::platform::canonicalize(&h.store).unwrap().display()
        )),
        "{out}"
    );
}

#[test]
fn shell_rc_wrapper_is_reported_not_edited() {
    let h = Home::new(Some(ORIGINAL));
    let rc = h.home.join(".zshrc");
    std::fs::write(&rc, "export RUSTC_WRAPPER=sccache\n").unwrap();
    let out = h.setup();
    assert!(out.contains(".zshrc:1"), "{out}");
    assert_eq!(
        std::fs::read_to_string(rc).unwrap(),
        "export RUSTC_WRAPPER=sccache\n"
    );
}

/// `ns update` on a Windows manual install (the install script, a downloaded
/// zip): there is no package manager to go through, so it fetches the release
/// zip for this CPU, checks it against the `.sha256` uploaded with it and
/// runs the unpacked binary's `setup` from a temp dir.
#[cfg(windows)]
mod manual_update {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::sync::{Arc, Mutex};

    use sha2::{Digest, Sha256};

    use super::{Home, assert_ns_alias, bin};

    /// Where the fake release's `setup` records the file it ran from.
    const SETUP_RAN: &str = "NASPEED_TEST_SETUP_RAN";

    struct ReleaseServer {
        hits: Arc<Mutex<Vec<String>>>,
        api: String,
    }

    impl ReleaseServer {
        /// Answers the `latest` API with `asset` attached, and serves the
        /// zip with `sidecar` next to it.
        fn start(asset: &str, zip: Vec<u8>, sidecar: String) -> ReleaseServer {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let api = format!("http://{}", server.server_addr());
            let latest = serde_json::json!({
                "tag_name": "v99.0.0",
                "assets": [{
                    "name": asset,
                    "browser_download_url": format!("{api}/dl/{asset}"),
                }],
            })
            .to_string()
            .into_bytes();
            let sidecar = sidecar.into_bytes();
            let hits = Arc::new(Mutex::new(Vec::new()));
            let logged = hits.clone();
            std::thread::spawn(move || {
                for request in server.incoming_requests() {
                    let path = request.url().to_string();
                    logged.lock().unwrap().push(path.clone());
                    let (body, kind) = match path.as_str() {
                        p if p.starts_with("/repos/") => (latest.clone(), "application/json"),
                        p if p.ends_with(".sha256") => (sidecar.clone(), "text/plain"),
                        p if p.starts_with("/dl/") => (zip.clone(), "application/zip"),
                        _ => (Vec::new(), "text/plain"),
                    };
                    let response = tiny_http::Response::from_data(body)
                        .with_header(tiny_http::Header::from_bytes("Content-Type", kind).unwrap());
                    let _ = request.respond(response);
                }
            });
            ReleaseServer { hits, api }
        }

        fn requested(&self, path: &str) -> bool {
            self.hits.lock().unwrap().iter().any(|p| p == path)
        }
    }

    /// A stand-in release binary: `setup` records the file it ran from.
    fn fake_binary(dir: &Path) -> PathBuf {
        let src = dir.join("fake.rs");
        std::fs::write(
            &src,
            r#"fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("setup") {
        let ran_from = std::env::current_exe().unwrap();
        std::fs::write(std::env::var("SETUP_RAN").unwrap(), ran_from.display().to_string()).unwrap();
    }
}
"#
            .replace("SETUP_RAN", SETUP_RAN),
        )
        .unwrap();
        let exe = dir.join("naspeed.exe");
        let out = Command::new("rustc")
            .args(["--edition", "2021", "-O"])
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "rustc failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        exe
    }

    /// The release zip for this CPU and the `.sha256` uploaded with it.
    fn release(dir: &Path, binary: &Path) -> (String, Vec<u8>, String) {
        let asset = format!(
            "naspeed-v99.0.0-{}-pc-windows-msvc.zip",
            std::env::consts::ARCH
        );
        let license = dir.join("LICENSE");
        std::fs::write(&license, "Apache-2.0").unwrap();
        let zip = dir.join("release.zip");
        naspeed::release::archive::write_archive(
            naspeed::project::ns_config::ArchiveFormat::Zip,
            &zip,
            asset.trim_end_matches(".zip"),
            &[
                naspeed::release::archive::Entry {
                    name: "LICENSE".into(),
                    source: license,
                    executable: false,
                },
                naspeed::release::archive::Entry {
                    name: "naspeed.exe".into(),
                    source: binary.to_path_buf(),
                    executable: true,
                },
            ],
            0,
        )
        .unwrap();
        let zip = std::fs::read(&zip).unwrap();
        let digest = naspeed::release::checksums::hex(&Sha256::digest(&zip));
        let sidecar = format!("{digest} *{asset}\n");
        (asset, zip, sidecar)
    }

    fn shown(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    #[test]
    fn manual_install_updates_from_the_release_zip() {
        let dir = tempfile::tempdir().unwrap();
        let h = Home::new(None);
        h.setup();
        let ns = h.cargo_home.join("bin").join("ns.exe");
        let installed = std::fs::read(bin(&h)).unwrap();
        let marker = dir.path().join("setup-ran");
        let (asset, zip, sidecar) = release(dir.path(), &fake_binary(dir.path()));
        let update = |server: &ReleaseServer, args: &[&str]| {
            h.command(&ns)
                .args(args)
                .env("NASPEED_RELEASE_API", &server.api)
                .env(SETUP_RAN, &marker)
                .output()
                .unwrap()
        };

        // `--check` names the command and does nothing else.
        let good = ReleaseServer::start(&asset, zip.clone(), sidecar);
        let out = update(&good, &["update", "--check"]);
        let text = shown(&out);
        assert!(
            out.status.success() && text.contains("update with: ns update"),
            "{text}"
        );
        assert!(!marker.exists());

        // The update fetches the zip for this CPU with its checksum, and runs
        // the unpacked binary from a temp dir that is gone afterwards.
        let out = update(&good, &["update"]);
        let text = shown(&out);
        assert!(
            out.status.success() && text.contains("updated to 99.0.0"),
            "{text}"
        );
        assert!(
            good.requested(&format!("/dl/{asset}"))
                && good.requested(&format!("/dl/{asset}.sha256")),
            "{:?}",
            good.hits.lock().unwrap()
        );
        let ran_from = PathBuf::from(std::fs::read_to_string(&marker).unwrap());
        assert!(
            ran_from.starts_with(std::env::temp_dir()) && !ran_from.exists(),
            "{}",
            ran_from.display()
        );

        // A checksum that does not match stops before anything runs.
        std::fs::remove_file(&marker).unwrap();
        let wrong = format!("{} *{asset}\n", "0".repeat(64));
        let bad = ReleaseServer::start(&asset, zip, wrong);
        let out = update(&bad, &["update"]);
        let text = shown(&out);
        assert!(
            !out.status.success() && text.contains("checksum mismatch"),
            "{text}"
        );
        assert!(!marker.exists());

        // The fake release does not install: the old binary is still there.
        assert_eq!(std::fs::read(bin(&h)).unwrap(), installed);
        assert_ns_alias(&ns, &bin(&h));
    }
}

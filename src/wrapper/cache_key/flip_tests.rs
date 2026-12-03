//! Key-flip tests: starting from one complete set of key inputs, changing
//! any single input must change the cache key, and moving the checkout or
//! the target dir must not. A key that ignores an input is a stale hit
//! waiting to happen; a key that includes the checkout path is a miss in
//! every other worktree.

use std::path::{Path, PathBuf};

use super::super::cacheability::{Allow, SourceKind, check, tests::fixture};
use super::super::link_inputs::{LINK_DEP, LINKER_ENV, LinkerQuery};
use super::super::rustc_args::parse;
use super::super::toolchain_fingerprint::Toolchain;
use super::*;

/// Content lookups where every kind of content can be changed on its
/// own (`salt_kind`), standing in for an edited dependency, source tree,
/// `OUT_DIR`, static lib or declared input.
struct SaltedContents {
    ph: Placeholders,
    salt_kind: &'static str,
    declared_stdout: String,
}

impl SaltedContents {
    fn salt(&self, kind: &str) -> &'static str {
        if self.salt_kind == kind {
            "+changed"
        } else {
            ""
        }
    }
}

impl Contents for SaltedContents {
    fn source_tree(&self, root: &Path, _: &SourceKind) -> Result<String> {
        Ok(format!(
            "src:{}{}",
            self.ph.encode(&root.to_string_lossy()),
            self.salt("source")
        ))
    }
    fn extern_identity(&self, path: &Path) -> Result<String> {
        Ok(format!(
            "ext:{}{}",
            self.ph.encode(&path.to_string_lossy()),
            self.salt("extern")
        ))
    }
    fn dir(&self, path: &Path) -> Result<String> {
        Ok(format!(
            "dir:{}{}",
            self.ph.encode(&path.to_string_lossy()),
            self.salt("dir")
        ))
    }
    fn file(&self, path: &Path) -> Result<String> {
        Ok(format!(
            "file:{}{}",
            self.ph.encode(&path.to_string_lossy()),
            self.salt("file")
        ))
    }
    fn build_script_stdout(&self, _: &Path) -> Result<String> {
        Ok(self.declared_stdout.clone())
    }
    fn declared_path(&self, path: &Path, _: &[&str]) -> Result<String> {
        Ok(format!(
            "declared:{}{}",
            self.ph.encode(&path.to_string_lossy()),
            self.salt("declared")
        ))
    }
    fn linker(&self, query: &LinkerQuery) -> Result<String> {
        Ok(format!(
            "linker:{:?}:{}{}",
            query.linker,
            query.target,
            self.salt("linker")
        ))
    }
}

/// Everything one key is computed from, so a test can change one input
/// at a time.
#[derive(Clone)]
struct KeyInputs {
    args: Vec<std::ffi::OsString>,
    env: Env,
    cwd: PathBuf,
    version_verbose: String,
    driver_hash: String,
    salt_kind: &'static str,
    declared_stdout: String,
    env_deps: Vec<String>,
    /// Workspace crates: checkout root and profile dir for the remap
    /// flags execute.rs adds (`None`: registry crate).
    workspace: Option<(PathBuf, PathBuf)>,
}

/// Files a link read, under a real temp dir so tier 2 can hash them.
#[cfg(not(windows))]
struct LinkFiles {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl KeyInputs {
    fn registry() -> KeyInputs {
        KeyInputs::registry_from("serde_ta")
    }

    fn registry_from(name: &str) -> KeyInputs {
        let (args, mut env, cwd) = fixture(name);
        // An OUT_DIR'd crate also reads a dir and a static lib.
        env.insert("RUSTFLAGS".into(), "-Cforce-frame-pointers=yes".into());
        KeyInputs {
            args,
            env,
            cwd,
            version_verbose: "rustc 1.99.1 (aaaa 2026-11-01)\nhost: aarch64-apple-darwin\n".into(),
            driver_hash: "d".repeat(64),
            salt_kind: "",
            declared_stdout: String::new(),
            env_deps: vec!["OUT_DIR".into(), "CARGO_PKG_VERSION".into()],
            workspace: None,
        }
    }

    /// A workspace crate `app` checked out at `root`, target dir
    /// `<root>/<target>`, with a build script that declared inputs.
    fn workspace(root: &str, target: &str) -> KeyInputs {
        let root = PathBuf::from(root);
        let profile = root.join(target).join("debug");
        let deps = profile.join("deps");
        let mut args: Vec<std::ffi::OsString> = [
            "--crate-name",
            "app",
            "--edition=2024",
            "crates/app/src/lib.rs",
            "--error-format=json",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "embed-bitcode=no",
            "-C",
            "debuginfo=2",
            "--cfg",
            "feature=\"default\"",
            "-C",
            "metadata=0123456789abcdef",
            "-C",
            "extra-filename=-0123456789abcdef",
        ]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
        args.push("--out-dir".into());
        args.push(deps.clone().into());
        args.push("-C".into());
        args.push(format!("incremental={}", profile.join("incremental").display()).into());
        args.push("-L".into());
        args.push(format!("dependency={}", deps.display()).into());
        args.push("--extern".into());
        args.push(
            format!(
                "serde={}",
                deps.join("libserde-ae1951d040a87054.rmeta").display()
            )
            .into(),
        );
        let manifest = root.join("crates/app");
        let env: Env = [
            ("CARGO_PKG_NAME", "app".to_owned()),
            ("CARGO_PKG_VERSION", "0.1.0".to_owned()),
            ("CARGO_CRATE_NAME", "app".to_owned()),
            ("CARGO_MANIFEST_DIR", manifest.display().to_string()),
            (
                "CARGO_MANIFEST_PATH",
                manifest.join("Cargo.toml").display().to_string(),
            ),
            ("CARGO_PRIMARY_PACKAGE", "1".to_owned()),
            ("CARGO_TARGET_DIR", root.join(target).display().to_string()),
            (
                "OUT_DIR",
                profile
                    .join("build/app-0123456789abcdef/out")
                    .display()
                    .to_string(),
            ),
            ("CARGO_MAKEFLAGS", "-j --jobserver-fds=3,5".to_owned()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        KeyInputs {
            args,
            env,
            cwd: root.clone(),
            version_verbose: "rustc 1.99.1 (aaaa 2026-11-01)\nhost: aarch64-apple-darwin\n".into(),
            driver_hash: "d".repeat(64),
            salt_kind: "",
            declared_stdout:
                "cargo:rerun-if-changed=migrations\ncargo:rerun-if-env-changed=APP_MODE\n".into(),
            env_deps: Vec::new(),
            workspace: Some((root, profile)),
        }
    }

    /// The workspace crate as a binary (`--crate-type bin`, linked) whose
    /// last link read the rlibs and archive listed in `env_deps` as `link:`
    /// entries, placed under `links.root/<target>/debug`.
    #[cfg(not(windows))]
    fn executable(root: &str, target: &str, links: &LinkFiles) -> KeyInputs {
        let mut k = KeyInputs::workspace(root, target);
        for a in k.args.iter_mut() {
            if a == "lib" {
                *a = "bin".into();
            }
            if a == "--emit=dep-info,metadata,link" {
                *a = "--emit=dep-info,link".into();
            }
            if a == "crates/app/src/lib.rs" {
                *a = "crates/app/src/main.rs".into();
            }
        }
        k.args.push("-C".into());
        k.args.push("link-arg=-Wl,-dead_strip".into());
        k.env.insert("CARGO_BIN_NAME".into(), "app".into());
        k.env
            .insert("DEVELOPER_DIR".into(), "/Applications/Xcode.app".into());
        let profile = links.root.join(target).join("debug");
        let ph = Placeholders::new(&profile, Path::new("/home/dev/.cargo"));
        k.env_deps = [
            "deps/libserde-ae1951d040a87054.rlib",
            "deps/libserde_core-0123456789abcdef.rlib",
            "build/zstd-sys-0123456789abcdef/out/libzstd.a",
        ]
        .iter()
        .map(|f| {
            format!(
                "{LINK_DEP}{}",
                ph.encode(&profile.join(f).to_string_lossy())
            )
        })
        .collect();
        k
    }

    /// tier-2 key, or `None` when the changed input makes the call
    /// uncacheable (also a correct outcome: no stale hit possible).
    fn key(&self) -> Option<String> {
        let home = Path::new("/home/dev/.cargo");
        let mut args = self.args.clone();
        if let Some((root, profile)) = &self.workspace {
            args.extend(super::super::execute::workspace_remap_args(root, profile));
        }
        let inv = parse(&args);
        let c = check(
            Path::new("rustc"),
            &inv,
            &self.cwd,
            &self.env,
            home,
            Allow {
                local: self.workspace.is_some(),
                executables: true,
            },
        )
        .ok()?;
        let mut ph = Placeholders::new(&c.profile_dir, home);
        if self.workspace.is_some() {
            ph = ph.with_workspace(&c.source_root);
        }
        let toolchain = Toolchain {
            sysroot: PathBuf::from("/home/dev/.rustup/toolchains/x"),
            version_verbose: self.version_verbose.clone(),
            driver_hash: self.driver_hash.clone(),
        };
        let ctx = KeyContext {
            inv: &inv,
            cacheable: &c,
            cwd: &self.cwd,
            env: &self.env,
            toolchain: &toolchain,
            placeholders: &ph,
        };
        let contents = SaltedContents {
            ph: ph.clone(),
            salt_kind: self.salt_kind,
            declared_stdout: self.declared_stdout.clone(),
        };
        let t1 = tier1(&ctx, &contents).ok()?;
        Some(tier2(&t1, &self.env_deps, &self.env, &ph, &self.cwd))
    }

    /// Like `key`, but with the link files of `links` standing for this
    /// checkout's target dir (tier 2 decodes `link:` paths there).
    #[cfg(not(windows))]
    fn key_linked(&self, links: &LinkFiles, target: &str) -> Option<String> {
        let mut moved = self.clone();
        let (_, profile) = self.workspace.as_ref()?;
        let real = links.root.join(target).join("debug");
        // Same placeholder-encoded entries; tier 2 resolves them against
        // the profile dir the key is computed for, so point it at `real`.
        let profile_s = profile.display().to_string();
        let real_s = real.display().to_string();
        for a in moved.args.iter_mut() {
            let s = a.to_string_lossy().replace(&profile_s, &real_s);
            *a = s.into();
        }
        for v in moved.env.values_mut() {
            *v = v.replace(&profile_s, &real_s);
        }
        if let Some((_, p)) = moved.workspace.as_mut() {
            *p = real;
        }
        moved.key()
    }
}

#[cfg(not(windows))]
impl LinkFiles {
    fn new(targets: &[&str]) -> LinkFiles {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonicalize(dir.path()).unwrap();
        for target in targets {
            let profile = root.join(target).join("debug");
            for (f, content) in [
                ("deps/libserde-ae1951d040a87054.rlib", "serde"),
                ("deps/libserde_core-0123456789abcdef.rlib", "serde_core"),
                ("build/zstd-sys-0123456789abcdef/out/libzstd.a", "zstd"),
            ] {
                let path = profile.join(f);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
            }
        }
        LinkFiles { _dir: dir, root }
    }
}

/// Arguments whose values are paths into the target dir or presentation
/// only; dropped from the key on purpose (their content is keyed
/// separately: `--extern` identities, `-L` static libs).
fn dropped_value(flag: &str) -> bool {
    matches!(
        flag,
        "--out-dir" | "-L" | "--extern" | "--color" | "--diagnostic-width"
    )
}

fn assert_every_input_flips(base: &KeyInputs, what: &str) {
    let key = base
        .key()
        .unwrap_or_else(|| panic!("{what}: baseline must be cacheable"));
    let (mut checked, mut keyed) = (0, 0);
    let mut flipped = |name: String, changed: KeyInputs| {
        if let Some(k) = changed.key() {
            assert_ne!(k, key, "{what}: changing {name} kept the key");
            keyed += 1;
        }
        checked += 1;
    };
    // Every argument (skipping the dropped path-only values).
    for i in 0..base.args.len() {
        let arg = base.args[i].to_string_lossy().into_owned();
        let prev = i
            .checked_sub(1)
            .map(|j| base.args[j].to_string_lossy().into_owned());
        if dropped_value(&arg) || prev.as_deref().is_some_and(dropped_value) {
            continue;
        }
        // Flag names themselves: a mangled one is an unknown flag
        // (passed through); their values are what a build varies.
        if arg.starts_with("incremental=") || (arg.starts_with('-') && !arg.contains('=')) {
            continue;
        }
        let mut changed = base.clone();
        changed.args[i] = format!("{arg}x").into();
        flipped(format!("argument {arg}"), changed);
    }
    let executable = base.args.iter().any(|a| a == "--emit=dep-info,link");
    // Every variable rustc or cargo can see in the output.
    for name in base.env.keys() {
        if !(keep_cargo_env(name)
            || keep_extra_env(name)
            || (executable && LINKER_ENV.contains(&name.as_str())))
        {
            continue;
        }
        let mut changed = base.clone();
        changed.env.get_mut(name).unwrap().push('x');
        flipped(format!("env {name}"), changed);
    }
    let linker_env: &[&str] = if executable { LINKER_ENV } else { &[] };
    for name in EXTRA_ENV.iter().chain(linker_env) {
        let mut changed = base.clone();
        let v = changed.env.entry(name.to_string()).or_default();
        v.push_str("-changed");
        flipped(format!("extra env {name}"), changed);
    }
    let mut changed = base.clone();
    changed.version_verbose.push_str("LLVM version: 21\n");
    flipped("rustc -vV".into(), changed);
    let mut changed = base.clone();
    changed.driver_hash = "e".repeat(64);
    flipped("driver binary".into(), changed);
    let salts: &[&str] = if executable {
        &["extern", "declared", "linker"]
    } else if base.workspace.is_some() {
        &["extern", "declared"]
    } else {
        &["source", "extern"]
    };
    for kind in salts {
        let mut changed = base.clone();
        changed.salt_kind = kind;
        flipped(format!("{kind} content"), changed);
    }
    // tier 2: values of the variables rustc reported reading.
    for dep in base.env_deps.iter().filter(|d| !d.starts_with(LINK_DEP)) {
        let mut changed = base.clone();
        changed.env.entry(dep.clone()).or_default().push('x');
        flipped(format!("env-dep {dep}"), changed);
    }
    if base.workspace.is_some() {
        let mut changed = base.clone();
        changed.env.insert("APP_MODE".into(), "prod".into());
        flipped("declared env APP_MODE".into(), changed);
    }
    // Most changes stay cacheable; the rest (an unknown crate type, a
    // non-rustc emit) are passed through, which cannot hit stale either.
    assert!(checked > 20, "{what}: only {checked} inputs exercised");
    assert!(keyed * 10 >= checked * 8, "{what}: {keyed}/{checked} keyed");
    eprintln!("{what}: {keyed}/{checked} inputs changed the key");
}

#[test]
fn every_key_input_changes_a_registry_key() {
    assert_every_input_flips(&KeyInputs::registry(), "registry crate");
}

#[test]
fn every_key_input_changes_a_workspace_key() {
    assert_every_input_flips(
        &KeyInputs::workspace("/work/a/repo", "target"),
        "workspace crate",
    );
}

#[test]
fn checkout_root_and_target_dir_do_not_change_the_key() {
    let a = KeyInputs::workspace("/work/a/repo", "target")
        .key()
        .unwrap();
    for (root, target) in [
        ("/work/b/repo", "target"),
        ("/Volumes/other/checkout-2", "target"),
        ("/work/a/repo", "custom-target"),
    ] {
        assert_eq!(
            KeyInputs::workspace(root, target).key().as_deref(),
            Some(a.as_str()),
            "{root} {target}"
        );
    }
    // Registry crates: the same crate in two target dirs (fixtures ta/tb
    // differ in target dir only).
    assert_eq!(
        KeyInputs::registry_from("serde_ta").key(),
        KeyInputs::registry_from("serde_tb").key()
    );
}

#[cfg(not(windows))]
#[test]
fn every_key_input_changes_an_executable_key() {
    let links = LinkFiles::new(&["target"]);
    let base = KeyInputs::executable("/work/a/repo", "target", &links);
    // `key()` resolves `link:` entries against the fixture's own profile
    // dir, where nothing exists; flips of everything else still apply.
    assert_every_input_flips(&base, "executable");
}

#[cfg(not(windows))]
#[test]
fn link_inputs_change_an_executable_key_and_the_checkout_does_not() {
    let links = LinkFiles::new(&["target", "custom-target"]);
    let base = KeyInputs::executable("/work/a/repo", "target", &links);
    let key = base.key_linked(&links, "target").unwrap();
    // Each file the last link read, transitive rlibs included: an edit of
    // a dependency that left every direct extern alone still relinks.
    for f in [
        "deps/libserde_core-0123456789abcdef.rlib",
        "build/zstd-sys-0123456789abcdef/out/libzstd.a",
    ] {
        let path = links.root.join("target/debug").join(f);
        let before = std::fs::read(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&path, b"edited").unwrap();
        assert_ne!(base.key_linked(&links, "target").unwrap(), key, "{f}");
        std::fs::remove_file(&path).unwrap();
        assert_ne!(base.key_linked(&links, "target").unwrap(), key, "{f} gone");
        std::fs::write(&path, before).unwrap();
        assert_eq!(base.key_linked(&links, "target").unwrap(), key, "{f} back");
    }
    // The same files in another checkout and target dir: same key.
    let other = KeyInputs::executable("/work/b/repo", "custom-target", &links);
    assert_eq!(other.key_linked(&links, "custom-target").unwrap(), key);
    // An executable and a library of the same crate never share a key.
    let lib = KeyInputs::workspace("/work/a/repo", "target")
        .key()
        .unwrap();
    assert_ne!(lib, key);
}

#[test]
fn cargo_primary_package_does_not_invalidate_workspace_library_key() {
    let with_primary = KeyInputs::workspace("/work/a/repo", "target");
    let mut without_primary = with_primary.clone();
    without_primary.env.remove("CARGO_PRIMARY_PACKAGE");
    assert_eq!(with_primary.key().unwrap(), without_primary.key().unwrap());
}

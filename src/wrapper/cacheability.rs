//! Decide whether a rustc invocation may go through the store. Anything we
//! are not sure about is passed through untouched.

use std::path::{Path, PathBuf};

use super::Env;
use super::rustc_args::RustcInvocation;
use crate::target_layout;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceKind {
    /// `$CARGO_HOME/registry/src/<index>/<pkg>-<ver>`
    Registry,
    /// `$CARGO_HOME/git/checkouts/<repo>/<rev>`
    Git,
    /// Workspace members and other path dependencies. Mutable sources: the
    /// key hashes exactly the files rustc read last time (from dep-info).
    /// `source_root` is the workspace root (rustc's cwd).
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitKind {
    /// `lib` / `rlib` / `proc-macro` into `<profile>/deps`, or with cargo
    /// 1.100's layout `<profile>/build/<pkg>/<hash>/out`.
    Library,
    /// A registry crate's `build.rs` compiled to
    /// `<profile>/build/<pkg>-<hash>/build_script_build-<hash>`, or
    /// `<profile>/build/<pkg>/<hash>/out/build_script_build`.
    BuildScript,
    /// A linked binary (`--crate-type bin`) or test harness (`--test`)
    /// into `<profile>/deps`, `<profile>/examples` or a per-unit `out` dir.
    /// Its key also covers what the link reads (see `link_inputs`).
    Executable,
}

/// Which kinds of invocation the settings let through the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allow {
    /// Workspace members and path dependencies (`workspace_cache`).
    pub local: bool,
    /// Binaries and test harnesses that link (`executable_cache`).
    pub executables: bool,
}

#[derive(Debug, Clone)]
pub struct Cacheable {
    pub kind: UnitKind,
    pub input: PathBuf,
    /// Package dir (registry) or whole checkout (git) whose content is hashed.
    pub source_root: PathBuf,
    pub source_kind: SourceKind,
    pub out_dir: PathBuf,
    /// Parent of `out_dir`: `target/<profile>` or `target/<triple>/<profile>`.
    pub profile_dir: PathBuf,
    pub output_stem: String,
}

/// `RUSTC_*` variables that do not change what rustc produces.
/// `RUSTC_WORKSPACE_WRAPPER` (set by `cargo clippy`) only applies to
/// workspace members; for registry crates cargo still runs plain rustc,
/// which `is_rustc_program` checks.
const BENIGN_RUSTC_ENV: &[&str] = &[
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTC_LINKER",
    "RUSTC_WORKSPACE_WRAPPER",
];

const ALLOWED_CRATE_TYPES: &[&str] = &["lib", "rlib", "proc-macro"];
/// Outputs of a `bin` or `--test` compile that only type-checks
/// (`cargo check`): one `.rmeta`, keyed like a library.
const METADATA_ONLY_EMIT: &[&str] = &["metadata", "dep-info"];
const ALLOWED_EMIT: &[&str] = &["link", "metadata", "dep-info"];

pub fn is_rustc_program(program: &Path) -> bool {
    matches!(
        program.file_name().and_then(|n| n.to_str()),
        Some("rustc") | Some("rustc.exe")
    )
}

pub fn check(
    program: &Path,
    inv: &RustcInvocation,
    cwd: &Path,
    env: &Env,
    cargo_home: &Path,
    allow: Allow,
) -> Result<Cacheable, String> {
    // With RUSTC_WORKSPACE_WRAPPER (clippy-driver, …) argv[1] is that tool.
    if !is_rustc_program(program) {
        return Err(format!("program is not rustc: {}", program.display()));
    }
    if let Some(flag) = inv.unknown_flags.first() {
        return Err(format!("unknown flag {flag}"));
    }
    if inv.print || inv.output_file || inv.unstable {
        return Err("print/-o/-Z".into());
    }
    if inv.tokens.iter().any(|t| {
        t.flag == "--sysroot"
            || (t.flag == "-C"
                && t.value
                    .as_deref()
                    .and_then(|v| v.to_str())
                    .is_some_and(|v| {
                        v.starts_with("profile-use=")
                            || v == "save-temps"
                            || v.starts_with("save-temps=")
                    }))
    }) {
        return Err("unkeyed sysroot/profile-use/save-temps".into());
    }
    let [input] = inv.inputs.as_slice() else {
        return Err(format!("{} inputs", inv.inputs.len()));
    };
    if input == "-" {
        return Err("stdin input".into());
    }
    let input = cwd.join(input);
    let (source_kind, source_root) = match source_root(&input, cargo_home) {
        Some(found) => found,
        None if allow.local => (SourceKind::Local, cwd.to_path_buf()),
        None => return Err("input outside registry/git checkouts".into()),
    };
    // Cargo only asks for incremental on local crates; outputs are the
    // same as a non-incremental compile, so a hit is still valid.
    if inv.incremental && source_kind != SourceKind::Local {
        return Err("incremental".into());
    }
    if source_kind != SourceKind::Local && env.contains_key("CARGO_PRIMARY_PACKAGE") {
        return Err("workspace member (CARGO_PRIMARY_PACKAGE)".into());
    }
    if let Some(var) = env
        .keys()
        .find(|k| k.starts_with("RUSTC_") && !BENIGN_RUSTC_ENV.contains(&k.as_str()))
    {
        return Err(format!("env {var}"));
    }
    // `build_script_build`, or `build_script_<stem>` for `build = "x/main.rs"`.
    // Workspace build scripts compile like other workspace crates (keyed by
    // their dep-info sources); `build_script_run` decides whether a run can
    // be cached.
    let named_build_script = inv
        .crate_name
        .as_deref()
        .is_some_and(|n| n.starts_with("build_script_"))
        && inv.crate_types == ["bin"]
        && !inv.test;
    let build_script = named_build_script;
    if inv.emit.len() != 1 || inv.emit_kinds().any(|k| !ALLOWED_EMIT.contains(&k)) {
        return Err(format!("emit {:?}", inv.emit));
    }
    if !inv.emit_kinds().any(|k| k == "link" || k == "metadata") {
        return Err("no link/metadata output".into());
    }
    // A binary or a test harness: `--crate-type bin`, or `--test` (cargo
    // passes no crate type with it).
    let program_crate = !named_build_script
        && if inv.test {
            inv.crate_types.is_empty() || inv.crate_types == ["bin"]
        } else {
            inv.crate_types == ["bin"]
        };
    let links = program_crate && inv.emit_kinds().any(|k| k == "link");
    if program_crate && !links && inv.emit_kinds().any(|k| !METADATA_ONLY_EMIT.contains(&k)) {
        return Err(format!("emit {:?}", inv.emit));
    }
    if !build_script
        && !program_crate
        && (inv.test
            || inv.crate_types.is_empty()
            || inv
                .crate_types
                .iter()
                .any(|t| !ALLOWED_CRATE_TYPES.contains(&t.as_str())))
    {
        return Err(format!(
            "crate types {:?} (test: {})",
            inv.crate_types, inv.test
        ));
    }
    if links {
        if !allow.executables {
            return Err("executable_cache is off".into());
        }
        // windows-gnu links through gcc/ld with the same `.pdb`-free output
        // as Unix, but its toolchains (MinGW, zig) are not probed here.
        // windows-msvc links through link.exe, identified in tier 2, and
        // rustc passes `/PDBALTPATH:%_PDB%`, so the binary names its `.pdb`
        // by file name only, not by the out dir.
        let windows = inv
            .target
            .as_deref()
            .map_or(cfg!(windows), |t| t.contains("windows"));
        let msvc = inv
            .target
            .as_deref()
            .map_or(cfg!(target_env = "msvc"), |t| t.ends_with("-msvc"));
        if windows && !msvc {
            return Err("executables are cached for windows-msvc targets only".into());
        }
    }
    let Some(output_stem) = inv.output_stem() else {
        return Err("no crate name".into());
    };
    let Some(out_dir) = inv.out_dir.as_ref().map(|d| cwd.join(d)) else {
        return Err("no --out-dir".into());
    };
    let (kind, profile_dir) = if build_script {
        let Some(profile) = target_layout::build_script_profile(&out_dir) else {
            return Err("build script --out-dir is not a unit dir under <profile>/build".into());
        };
        (UnitKind::BuildScript, profile)
    } else if links {
        let Some(profile) = executable_profile(&out_dir) else {
            return Err(
                "--out-dir is not <profile>/deps, <profile>/examples or a unit's out dir".into(),
            );
        };
        (UnitKind::Executable, profile)
    } else {
        let Some(profile) = executable_profile(&out_dir)
            .filter(|_| program_crate)
            .or_else(|| target_layout::library_profile(&out_dir))
        else {
            return Err("--out-dir is not <profile>/deps or a unit's out dir".into());
        };
        (UnitKind::Library, profile)
    };
    let profile_dir = profile_dir.to_path_buf();

    Ok(Cacheable {
        kind,
        input,
        source_root,
        source_kind,
        out_dir,
        profile_dir,
        output_stem,
    })
}

/// `<profile>` of a binary's or test's `--out-dir`: like a library's, plus
/// `<profile>/examples` (examples, flat layout).
fn executable_profile(out_dir: &Path) -> Option<&Path> {
    if out_dir.file_name().is_some_and(|n| n == "examples") {
        return out_dir.parent();
    }
    target_layout::library_profile(out_dir)
}

/// Package dir for registry sources, checkout dir for git sources.
pub fn source_root(input: &Path, cargo_home: &Path) -> Option<(SourceKind, PathBuf)> {
    let homes = [
        cargo_home.to_path_buf(),
        crate::platform::canonicalize(cargo_home).unwrap_or_else(|_| cargo_home.to_path_buf()),
    ];
    for home in &homes {
        for (kind, sub) in [
            (SourceKind::Registry, home.join("registry").join("src")),
            (SourceKind::Git, home.join("git").join("checkouts")),
        ] {
            if let Ok(rest) = input.strip_prefix(&sub) {
                // registry: <index>/<pkg-ver>/…   git: <repo>/<rev>/…
                let mut parts = rest.components();
                let (Some(a), Some(b)) = (parts.next(), parts.next()) else {
                    continue;
                };
                if parts.next().is_none() {
                    continue;
                }
                return Some((kind, sub.join(a).join(b)));
            }
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::rustc_args::parse;
    use super::*;
    use std::ffi::OsString;

    /// Registry and git crates only (`workspace_cache = false`).
    pub(crate) const REGISTRY: Allow = Allow {
        local: false,
        executables: true,
    };
    /// Everything the default settings cache.
    pub(crate) const ALL: Allow = Allow {
        local: true,
        executables: true,
    };

    pub(crate) fn fixture(name: &str) -> (Vec<OsString>, Env, PathBuf) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rustc_args");
        let args = std::fs::read_to_string(dir.join(format!("{name}.args"))).unwrap();
        let env = std::fs::read_to_string(dir.join(format!("{name}.env"))).unwrap();
        let cwd = std::fs::read_to_string(dir.join(format!("{name}.cwd"))).unwrap();
        (
            args.lines().map(OsString::from).collect(),
            env.lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
            PathBuf::from(cwd.trim()),
        )
    }

    fn decide(name: &str) -> Result<Cacheable, String> {
        let (args, env, cwd) = fixture(name);
        check(
            Path::new("rustc"),
            &parse(&args),
            &cwd,
            &env,
            Path::new("/home/dev/.cargo"),
            REGISTRY,
        )
    }

    #[test]
    fn registry_crates_are_cacheable() {
        for name in [
            "itoa_ta",
            "serde_tb",
            "tokio_ta",
            "proc_macro2_ta",
            "serde_derive_ta",
        ] {
            let c = decide(name).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(c.source_kind, SourceKind::Registry);
            assert!(c.profile_dir.ends_with("debug"), "{name}");
        }
        let c = decide("serde_ta").unwrap();
        assert!(
            c.source_root
                .ends_with("index.crates.io-1949cf8c6b5b557f/serde-1.0.229")
        );
    }

    #[test]
    fn workspace_crate_is_not_cacheable() {
        assert!(decide("probe2_ta").is_err());
    }

    #[test]
    fn workspace_lib_is_local_when_allowed() {
        let (args, env, cwd) = fixture("probe2_ta");
        let mut lib_args = args.clone();
        for a in lib_args.iter_mut() {
            if a == "bin" {
                *a = "lib".into();
            }
        }
        lib_args.push("-C".into());
        lib_args.push("incremental=/work/scratch/ta/debug/incremental".into());
        let home = Path::new("/home/dev/.cargo");
        let c = check(Path::new("rustc"), &parse(&lib_args), &cwd, &env, home, ALL).unwrap();
        assert_eq!(c.source_kind, SourceKind::Local);
        assert_eq!(c.source_root, cwd);
        assert_eq!(c.kind, UnitKind::Library);
        // Without workspace caching nothing local goes through the store.
        assert!(
            check(
                Path::new("rustc"),
                &parse(&args),
                &cwd,
                &env,
                home,
                REGISTRY
            )
            .is_err()
        );
    }

    fn with_args(name: &str, edit: impl FnOnce(&mut Vec<OsString>)) -> Result<Cacheable, String> {
        with_args_allowed(name, ALL, edit)
    }

    fn with_args_allowed(
        name: &str,
        allow: Allow,
        edit: impl FnOnce(&mut Vec<OsString>),
    ) -> Result<Cacheable, String> {
        let (mut args, env, cwd) = fixture(name);
        edit(&mut args);
        check(
            Path::new("rustc"),
            &parse(&args),
            &cwd,
            &env,
            Path::new("/home/dev/.cargo"),
            allow,
        )
    }

    fn replace(args: &mut [OsString], from: &str, to: &str) {
        let a = args
            .iter_mut()
            .find(|a| *a == from)
            .expect("fixture argument");
        *a = to.into();
    }

    #[cfg(not(windows))]
    #[test]
    fn workspace_binaries_and_test_harnesses_are_executables() {
        // `--crate-type bin --emit=dep-info,link` into <profile>/deps.
        let bin = with_args("probe2_ta", |_| {}).unwrap();
        // windows-msvc links through link.exe and is cached; windows-gnu not.
        let msvc = with_args("probe2_ta", |a| {
            a.push("--target".into());
            a.push("x86_64-pc-windows-msvc".into());
        })
        .unwrap();
        assert_eq!(msvc.kind, UnitKind::Executable);
        assert_eq!(bin.kind, UnitKind::Executable);
        assert_eq!(bin.source_kind, SourceKind::Local);
        assert!(bin.profile_dir.ends_with("ta/debug"));
        // Cargo builds a test harness with `--test` and no crate type.
        let test = with_args("probe2_ta", |a| {
            let i = a.iter().position(|a| a == "--crate-type").unwrap();
            a.drain(i..i + 2);
            a.push("--test".into());
        })
        .unwrap();
        assert_eq!(test.kind, UnitKind::Executable);
        // Examples land in <profile>/examples (flat layout).
        let example = with_args("probe2_ta", |a| {
            replace(
                a,
                "/work/scratch/ta/debug/deps",
                "/work/scratch/ta/debug/examples",
            );
        })
        .unwrap();
        assert_eq!(example.kind, UnitKind::Executable);
        assert!(example.profile_dir.ends_with("ta/debug"));
        // Cargo 1.100's per-unit layout.
        let unit = with_args("probe2_ta", |a| {
            replace(
                a,
                "/work/scratch/ta/debug/deps",
                "/work/scratch/ta/debug/build/probe2/0123456789abcdef/out",
            );
        })
        .unwrap();
        assert_eq!(unit.kind, UnitKind::Executable);
        assert!(unit.profile_dir.ends_with("ta/debug"));
    }

    #[test]
    fn executables_follow_the_setting_and_check_builds_stay_libraries() {
        let off = Allow {
            local: true,
            executables: false,
        };
        assert!(with_args_allowed("probe2_ta", off, |_| {}).is_err());
        // `cargo check` of a binary or test only writes an rmeta: keyed like
        // a library, whatever `executable_cache` says.
        for test in [false, true] {
            let c = with_args_allowed("probe2_ta", off, |a| {
                replace(a, "--emit=dep-info,link", "--emit=dep-info,metadata");
                if test {
                    a.push("--test".into());
                }
            })
            .unwrap();
            assert_eq!(c.kind, UnitKind::Library);
        }
    }

    #[test]
    fn unsupported_programs_pass_through() {
        // A binary that also emits object files, or with another crate type.
        assert!(
            with_args("probe2_ta", |a| replace(
                a,
                "--emit=dep-info,link",
                "--emit=link,obj"
            ))
            .is_err()
        );
        assert!(with_args("probe2_ta", |a| replace(a, "bin", "bin,lib")).is_err());
        assert!(with_args("probe2_ta", |a| replace(a, "bin", "cdylib")).is_err());
        // `--test` on a library crate type is not what cargo runs.
        assert!(
            with_args("probe2_ta", |a| {
                replace(a, "bin", "lib");
                a.push("--test".into());
            })
            .is_err()
        );
        // A build script is a `BuildScript` unit, never an executable: named
        // like one but outside `<profile>/build`, it is refused.
        assert!(with_args("probe2_ta", |a| replace(a, "probe2", "build_script_build")).is_err());
        // windows-gnu targets are not cached.
        assert!(
            with_args("probe2_ta", |a| {
                a.push("--target".into());
                a.push("x86_64-pc-windows-gnu".into());
            })
            .is_err()
        );
        // An out dir that is not a cargo unit dir.
        assert!(
            with_args("probe2_ta", |a| replace(
                a,
                "/work/scratch/ta/debug/deps",
                "/work/out"
            ))
            .is_err()
        );
    }

    #[test]
    fn workspace_wrapper_drivers_pass_executables_through() {
        // `ns run --lazy` / `--split-link` and clippy run a workspace driver
        // in rustc's place: argv[1] is not rustc, so the wrapper stays out.
        let (args, env, cwd) = fixture("probe2_ta");
        let home = Path::new("/home/dev/.cargo");
        for driver in [
            "/x/naspeed-rustc-split",
            "/x/naspeed-rustc-lazy",
            "/x/clippy-driver",
        ] {
            assert!(check(Path::new(driver), &parse(&args), &cwd, &env, home, ALL).is_err());
        }
    }

    #[test]
    fn stdin_print_and_workspace_wrapper_pass_through() {
        let (_, env, cwd) = fixture("itoa_ta");
        let home = Path::new("/home/dev/.cargo");
        let stdin = parse(
            &[
                "-",
                "--crate-name",
                "___",
                "--print=file-names",
                "--crate-type",
                "lib",
            ]
            .map(OsString::from),
        );
        assert!(check(Path::new("rustc"), &stdin, &cwd, &env, home, REGISTRY).is_err());

        let (args, _, _) = fixture("itoa_ta");
        let inv = parse(&args);
        assert!(
            check(
                Path::new("/x/clippy-driver"),
                &inv,
                &cwd,
                &env,
                home,
                REGISTRY
            )
            .is_err()
        );

        let mut env2 = env.clone();
        env2.insert("RUSTC_BOOTSTRAP".into(), "1".into());
        assert!(check(Path::new("rustc"), &inv, &cwd, &env2, home, REGISTRY).is_err());

        let mut env3 = env.clone();
        env3.insert("RUSTC_WORKSPACE_WRAPPER".into(), "/x/clippy-driver".into());
        assert!(check(Path::new("rustc"), &inv, &cwd, &env3, home, REGISTRY).is_ok());
    }

    #[test]
    fn git_checkout_root() {
        let (kind, root) = source_root(
            Path::new("/h/.cargo/git/checkouts/rig-abc/1a2b3c4/rig-core/src/lib.rs"),
            Path::new("/h/.cargo"),
        )
        .unwrap();
        assert_eq!(kind, SourceKind::Git);
        assert_eq!(root, Path::new("/h/.cargo/git/checkouts/rig-abc/1a2b3c4"));
    }
}

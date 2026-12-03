//! End-to-end integration tests for the Zero-Cargo Native Build Driver
//! (`src/engine/direct_build.rs`).
//!
//! Setting `CARGO=/nonexistent-naspeed-test-cargo` on Tier 0 (no-op) and
//! Tier 1 (`.rs` edit) runs proves mechanically that `cargo` is NEVER spawned.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const NASPEED: &str = env!("CARGO_BIN_EXE_naspeed");
const FAKE_CARGO: &str = "/nonexistent-naspeed-test-cargo";

fn run_ns(
    ns: &Path,
    store: &Path,
    at: &Path,
    args: &[&str],
    cargo_override: Option<&str>,
) -> Output {
    let mut cmd = Command::new(ns);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy();
        if (k.starts_with("CARGO_") && k != "CARGO_HOME")
            || k.starts_with("NASPEED_")
            || k.starts_with("RUSTC_")
            || k == "RUSTFLAGS"
        {
            cmd.env_remove(k.as_ref());
        }
    }
    if let Some(fake) = cargo_override {
        cmd.env("CARGO", fake);
    }
    cmd.args(args)
        .current_dir(at)
        .env("RUSTC_WRAPPER", NASPEED)
        .env("CARGO_TARGET_DIR", at.join("target"))
        .env("CARGO_INCREMENTAL", "0")
        .env("NASPEED_CONFIG_DIR", store.with_file_name("config"))
        .env("NASPEED_STORE", store)
        .env("NASPEED_MIN_FREE_DISK_PCT", "0")
        .env("NASPEED_MIN_FREE_MEM_MB", "0")
        .env("NASPEED_NO_AUTO_GC", "1")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn assert_ok(out: Output) -> Output {
    assert!(
        out.status.success(),
        "expected success, got {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn find_rlib(target_debug: &Path, prefix: &str) -> PathBuf {
    let deps = target_debug.join("deps");
    for entry in fs::read_dir(&deps).unwrap().flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "rlib")
            && entry.file_name().to_string_lossy().starts_with(prefix)
        {
            return p;
        }
    }
    panic!("no {prefix}*.rlib in {}", deps.display());
}

fn write_three_crate_workspace(root: &Path) {
    fs::create_dir_all(root.join("core/src")).unwrap();
    fs::create_dir_all(root.join("mid/src")).unwrap();
    fs::create_dir_all(root.join("app/src")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['core', 'mid', 'app']\nresolver = '3'\n",
    )
    .unwrap();
    fs::write(
        root.join("core/Cargo.toml"),
        "[package]\nname = 'zb-core'\nversion = '0.1.0'\nedition = '2024'\n",
    )
    .unwrap();
    fs::write(
        root.join("core/src/lib.rs"),
        "#[inline(never)]\npub fn value() -> u32 { 10 }\n",
    )
    .unwrap();

    fs::write(
        root.join("mid/Cargo.toml"),
        "[package]\nname = 'zb-mid'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nzb-core = { path = '../core' }\n",
    )
    .unwrap();
    fs::write(
        root.join("mid/src/lib.rs"),
        "pub fn doubled() -> u32 { zb_core::value() * 2 }\n",
    )
    .unwrap();

    fs::write(
        root.join("app/Cargo.toml"),
        "[package]\nname = 'zb-app'\nversion = '0.1.0'\nedition = '2024'\n[dependencies]\nzb-mid = { path = '../mid' }\n",
    )
    .unwrap();
    fs::write(
        root.join("app/src/main.rs"),
        r#"fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        println!("{}:{}", env!("CARGO_PKG_VERSION"), zb_mid::doubled());
    } else {
        println!("{}:{}", zb_mid::doubled(), args.join(","));
    }
}
"#,
    )
    .unwrap();
}

#[test]
fn zero_cargo_noop_leaf_edit_rmeta_cutoff_and_errors() {
    let sandbox = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = sandbox.path();
    let ns = root.join("ns");
    let store = root.join("store");
    let ws = root.join("ws");
    fs::create_dir(&store).unwrap();
    symlink(NASPEED, &ns).unwrap();
    write_three_crate_workspace(&ws);

    // 1. Cold build via Cargo records the workspace DAG & plan.
    assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["build", "--offline", "-p", "zb-app"],
        None,
    ));

    // 2. Tier 0 Request Certificate: both `ns build` and `ns run -- args`
    //    succeed with CARGO pointing to a nonexistent binary!
    assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["build", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    let run1 = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app", "--", "a", "b"],
        Some(FAKE_CARGO),
    ));
    assert_eq!(String::from_utf8_lossy(&run1.stdout), "20:a,b\n");

    // 3. Tier 1 Leaf Edit (ZERO Cargo): edit `app/src/main.rs`, verify upstream
    //    `core` and `mid` `.rlib`s are NOT touched while `app` rebuilds & uplifts.
    let core_rlib = find_rlib(&ws.join("target/debug"), "libzb_core-");
    let mid_rlib = find_rlib(&ws.join("target/debug"), "libzb_mid-");
    let core_sig = {
        let m = fs::metadata(&core_rlib).unwrap();
        (m.ino(), m.modified().unwrap())
    };
    let mid_sig = {
        let m = fs::metadata(&mid_rlib).unwrap();
        (m.ino(), m.modified().unwrap())
    };
    fs::write(
        ws.join("app/src/main.rs"),
        "fn main() { println!(\"leaf:{}:{}\", env!(\"CARGO_PKG_VERSION\"), zb_mid::doubled()); }\n",
    )
    .unwrap();
    let run2 = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert_eq!(String::from_utf8_lossy(&run2.stdout), "leaf:0.1.0:20\n");
    assert_eq!(
        {
            let m = fs::metadata(&core_rlib).unwrap();
            (m.ino(), m.modified().unwrap())
        },
        core_sig,
        "core must not be rebuilt on a leaf app edit"
    );
    assert_eq!(
        {
            let m = fs::metadata(&mid_rlib).unwrap();
            (m.ino(), m.modified().unwrap())
        },
        mid_sig,
        "mid must not be rebuilt on a leaf app edit"
    );

    // 4. Tier 1 Deep Edit across 3-crate DAG (ZERO Cargo):
    //    Edit `core` -> rebuilds `core`, propagates through `mid` -> `app`
    //    cleanly in topological order without spawning Cargo.
    fs::write(
        ws.join("core/src/lib.rs"),
        "#[inline(never)]\npub fn value() -> u32 { 21 }\n",
    )
    .unwrap();
    let run3 = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert_eq!(String::from_utf8_lossy(&run3.stdout), "leaf:0.1.0:42\n");

    // 5. Public API Change in `core` + use in `mid` (still ZERO Cargo!):
    fs::write(
        ws.join("core/src/lib.rs"),
        "#[inline(never)]\npub fn value() -> u32 { 21 }\npub fn bonus() -> u32 { 5 }\n",
    )
    .unwrap();
    fs::write(
        ws.join("mid/src/lib.rs"),
        "pub fn doubled() -> u32 { zb_core::value() * 2 + zb_core::bonus() }\n",
    )
    .unwrap();
    let run4 = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert_eq!(String::from_utf8_lossy(&run4.stdout), "leaf:0.1.0:47\n");

    // 6. Compile error propagates cleanly without falling back to Cargo and
    //    without leaking raw `$message_type` JSON to stderr.
    fs::write(
        ws.join("app/src/main.rs"),
        "fn main() { let x: u32 = \"not_a_number\"; println!(\"{x}\"); }\n",
    )
    .unwrap();
    let broken = run_ns(
        &ns,
        &store,
        &ws,
        &["build", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    );
    assert!(!broken.status.success(), "compile error must fail");
    let stderr = String::from_utf8_lossy(&broken.stderr);
    assert!(
        stderr.contains("error[E0308]"),
        "expected rendered rustc diagnostic, got:\n{stderr}"
    );
    assert!(
        !stderr.contains("\"$message_type\""),
        "raw rustc JSON leaked to stderr:\n{stderr}"
    );

    // Restore valid code and confirm zero-Cargo works again.
    fs::write(
        ws.join("app/src/main.rs"),
        "fn main() { println!(\"ok:{}:{}\", env!(\"CARGO_PKG_VERSION\"), zb_mid::doubled()); }\n",
    )
    .unwrap();
    let recovered = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert_eq!(String::from_utf8_lossy(&recovered.stdout), "ok:0.1.0:47\n");
}

#[test]
fn manifest_and_build_script_changes_fallback_soundly() {
    let sandbox = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = sandbox.path();
    let ns = root.join("ns");
    let store = root.join("store");
    let ws = root.join("ws");
    fs::create_dir(&store).unwrap();
    symlink(NASPEED, &ns).unwrap();
    write_three_crate_workspace(&ws);

    // Cold build + verify zero-Cargo works.
    assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["build", "--offline", "-p", "zb-app"],
        None,
    ));
    let out1 = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert_eq!(String::from_utf8_lossy(&out1.stdout), "0.1.0:20\n");

    // 1. Edit Cargo.toml version -> must invalidate certificate & fall back to Cargo,
    //    then re-record plan so subsequent run is zero-Cargo again.
    fs::write(
        ws.join("app/Cargo.toml"),
        "[package]\nname = 'zb-app'\nversion = '0.2.0'\nedition = '2024'\n[dependencies]\nzb-mid = { path = '../mid' }\n",
    )
    .unwrap();
    let out2 = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        None,
    ));
    assert_eq!(String::from_utf8_lossy(&out2.stdout), "0.2.0:20\n");
    let out2_zero = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert_eq!(String::from_utf8_lossy(&out2_zero.stdout), "0.2.0:20\n");

    // 2. Add a brand-new `build.rs` (caught by `absent_probes`) with
    //    `cargo:rerun-if-changed=build.rs`, then confirm subsequent `.rs` edits
    //    still run zero-Cargo!
    fs::write(
        ws.join("app/build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); println!(\"cargo:rustc-env=ZB_TAG=built\"); }\n",
    )
    .unwrap();
    fs::write(
        ws.join("app/src/main.rs"),
        "fn main() { println!(\"{}:{}\", env!(\"ZB_TAG\"), zb_mid::doubled()); }\n",
    )
    .unwrap();
    let out3 = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        None,
    ));
    assert_eq!(String::from_utf8_lossy(&out3.stdout), "built:20\n");

    // Now edit `app/src/main.rs` — build.rs did NOT change, so ZERO Cargo!
    fs::write(
        ws.join("app/src/main.rs"),
        "fn main() { println!(\"again:{}:{}\", env!(\"ZB_TAG\"), zb_mid::doubled()); }\n",
    )
    .unwrap();
    let out4 = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["run", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert_eq!(String::from_utf8_lossy(&out4.stdout), "again:built:20\n");
}

#[test]
fn zero_cargo_test_cached_replay_and_edit_rebuild() {
    let sandbox = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = sandbox.path();
    let ns = root.join("ns");
    let store = root.join("store");
    let ws = root.join("ws");
    fs::create_dir(&store).unwrap();
    symlink(NASPEED, &ns).unwrap();
    write_three_crate_workspace(&ws);

    // Add unit tests to `zb-app` (bin-only crate) and `zb-mid` (lib crate).
    fs::write(
        ws.join("mid/src/lib.rs"),
        "pub fn doubled() -> u32 { zb_core::value() * 2 }\n\
         #[cfg(test)] mod tests { #[test] fn mid_works() { assert_eq!(super::doubled(), 20); } }\n",
    )
    .unwrap();
    fs::write(
        ws.join("app/src/main.rs"),
        "fn main() { println!(\"{}\", zb_mid::doubled()); }\n\
         #[cfg(test)] mod tests { #[test] fn app_works() { assert_eq!(zb_mid::doubled(), 20); } }\n",
    )
    .unwrap();

    // 1. Cold `ns test --offline -p zb-app` (records units + test binaries + TestPlan).
    let cold = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["test", "--offline", "-p", "zb-app"],
        None,
    ));
    assert!(
        String::from_utf8_lossy(&cold.stdout).contains("test tests::app_works ... ok"),
        "stdout:\n{}",
        String::from_utf8_lossy(&cold.stdout)
    );

    // 2. Repeated `ns test` with FAKE_CARGO: Tier 0 hit + cached replay (0 cargo, 0 rustc!).
    let cached = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["test", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert!(
        String::from_utf8_lossy(&cached.stderr).contains("(cached)"),
        "expected cached test replay, stderr:\n{}",
        String::from_utf8_lossy(&cached.stderr)
    );
    assert!(String::from_utf8_lossy(&cached.stdout).contains("test tests::app_works ... ok"));

    // 3. Edit upstream `zb-core/src/lib.rs` to break the assertion (10 -> 99) ->
    //    `ns test` with FAKE_CARGO rebuilds core -> pipelines mid -> rebuilds app test
    //    and reports test failure, with ZERO cargo!
    fs::write(
        ws.join("core/src/lib.rs"),
        "#[inline(never)]\npub fn value() -> u32 { 99 }\n",
    )
    .unwrap();
    let failed = run_ns(
        &ns,
        &store,
        &ws,
        &["test", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    );
    assert!(
        !failed.status.success(),
        "expected test failure after value -> 99"
    );
    let fail_out = String::from_utf8_lossy(&failed.stdout);
    assert!(
        fail_out.contains("test tests::app_works ... FAILED"),
        "expected real test failure output, got:\nstdout:\n{fail_out}\nstderr:\n{}",
        String::from_utf8_lossy(&failed.stderr)
    );

    // 4. Update the assertion in `app/src/main.rs` to 198 -> passes with ZERO cargo!
    fs::write(
        ws.join("app/src/main.rs"),
        "fn main() { println!(\"{}\", zb_mid::doubled()); }\n\
         #[cfg(test)] mod tests { #[test] fn app_works() { assert_eq!(zb_mid::doubled(), 198); } }\n",
    )
    .unwrap();
    let passed = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &["test", "--offline", "-p", "zb-app"],
        Some(FAKE_CARGO),
    ));
    assert!(String::from_utf8_lossy(&passed.stdout).contains("test tests::app_works ... ok"));

    // 5. Also verify `--lib` test on a library crate (`zb-mid`) runs Zero-Cargo.
    fs::write(
        ws.join("mid/src/lib.rs"),
        "pub fn doubled() -> u32 { zb_core::value() * 2 }\n\
         #[cfg(test)] mod tests { #[test] fn mid_works() { assert_eq!(super::doubled(), 198); } }\n",
    )
    .unwrap();
    assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &[
            "test",
            "--offline",
            "--lib",
            "-p",
            "zb-mid",
            "--",
            "--nocapture",
        ],
        None,
    ));
    let mid_cached = assert_ok(run_ns(
        &ns,
        &store,
        &ws,
        &[
            "test",
            "--offline",
            "--lib",
            "-p",
            "zb-mid",
            "--",
            "--nocapture",
        ],
        Some(FAKE_CARGO),
    ));
    assert!(String::from_utf8_lossy(&mid_cached.stderr).contains("(cached)"));
}

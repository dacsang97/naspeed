//! Executables through the store: binaries (`--crate-type bin`) and test
//! harnesses (`--test`), with real cargo, rustc and the system linker.
//!
//! Needs the sample workspace's dependencies in the local registry
//! (`cargo fetch` once); every build runs `--offline`.

use std::process::Command;

mod common;

use common::Sandbox;
use naspeed::store::Entry;

/// Store entries of `crate_name`.
fn entries(sb: &Sandbox, crate_name: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    for shard in std::fs::read_dir(sb.store.join("entries"))
        .into_iter()
        .flatten()
        .flatten()
    {
        for file in std::fs::read_dir(shard.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(bytes) = std::fs::read(file.path())
                && let Ok(entry) = serde_json::from_slice::<Entry>(&bytes)
                && entry.crate_name == crate_name
            {
                out.push(entry);
            }
        }
    }
    out
}

fn only_entry(sb: &Sandbox, crate_name: &str) -> Entry {
    let mut all = entries(sb, crate_name);
    assert_eq!(
        all.len(),
        1,
        "one entry for {crate_name}, got {}",
        all.len()
    );
    all.remove(0)
}

fn run_ok(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The stored binary: `<stem>.exe` on Windows, the extension-less file elsewhere.
fn is_binary(name: &str) -> bool {
    if cfg!(windows) {
        name.ends_with(".exe")
    } else {
        !name.contains('.')
    }
}

const APP_OUTPUT: &str = r#"{"text":"hello","count":3} 42 lz4=true"#;

#[test]
#[cfg_attr(
    windows,
    ignore = "lz4-sys's build script recompiles C per target dir on Windows (build-script runs are not cached there), so lz4_sys and what links it differ"
)]
fn binary_hits_in_another_target_dir_and_runs() {
    let sb = Sandbox::new("exe-hit");
    sb.run("t1", &["build"]);
    let entry = only_entry(&sb, "sample_app");
    let exe = entry
        .outputs
        .iter()
        .find(|o| is_binary(&o.name))
        .expect("the binary is stored");
    if cfg!(unix) {
        assert_ne!(exe.mode & 0o111, 0, "exec bits kept: {:o}", exe.mode);
    }

    sb.run("t2", &["build"]);
    let (hits, _) = sb.usage();
    assert!(hits.contains(&entry.key), "the binary hit in t2");

    // Same bytes as the first link, runnable, signature intact.
    let (a, b) = (sb.binary("t1"), sb.binary("t2"));
    assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
    assert_eq!(run_ok(&mut Command::new(&b)).trim(), APP_OUTPUT);
    #[cfg(target_os = "macos")]
    run_ok(
        Command::new("codesign")
            .arg("--verify")
            .arg("--strict")
            .arg(&b),
    );

    // Cargo sees every unit fresh afterwards.
    let out = sb.run("t2", &["build", "-v"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Compiling"),
        "rebuilt something:\n{stderr}"
    );
}

#[test]
fn edits_relink_replace_the_entry_and_failed_links_are_not_stored() {
    let sb = Sandbox::new("exe-edit");
    sb.run("t1", &["build"]);
    let first = only_entry(&sb, "sample_app");

    let main = sb.workspace.join("src/main.rs");
    let text = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, text.replace("lz4={}", "lz4 is {}")).unwrap();
    sb.run("t1", &["build"]);
    assert_eq!(
        run_ok(&mut Command::new(sb.binary("t1"))).trim(),
        APP_OUTPUT.replace("lz4=", "lz4 is ")
    );
    // The new link replaced the old entry: one binary per unit.
    let second = only_entry(&sb, "sample_app");
    assert_ne!(second.key, first.key);

    // A dependency edit relinks even though the binary's sources did not
    // change.
    let lib = sb.workspace.join("greeting/src/lib.rs");
    let text = std::fs::read_to_string(&lib).unwrap();
    std::fs::write(
        &lib,
        text.replace(
            "pub count: u32,",
            "pub count: u32,\n    #[serde(skip)]\n    pub hidden: (),",
        ),
    )
    .unwrap();
    std::fs::write(
        &main,
        std::fs::read_to_string(&main)
            .unwrap()
            .replace("count: 3,", "count: 3,\n        hidden: (),"),
    )
    .unwrap();
    sb.run("t1", &["build"]);
    assert_ne!(only_entry(&sb, "sample_app").key, second.key);

    // A link that fails stores nothing.
    let before = only_entry(&sb, "sample_app").key;
    let failed = sb
        .cargo(
            "t1",
            &[
                "rustc",
                "--bin",
                "sample-app",
                "--",
                "-C",
                "link-arg=-Wl,-naspeed-no-such-flag",
            ],
        )
        .output()
        .unwrap();
    assert!(!failed.status.success(), "the bogus linker flag must fail");
    assert_eq!(only_entry(&sb, "sample_app").key, before);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "lz4-sys's build script recompiles C per target dir on Windows (build-script runs are not cached there), so lz4_sys and what links it differ"
)]
fn test_harnesses_hit_unless_they_bake_in_a_checkout_path() {
    let sb = Sandbox::new("exe-test");
    let tests = sb.workspace.join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(
        tests.join("plain.rs"),
        "#[test] fn table() { assert_eq!(greeting::table_len(), 1 << 20); }\n",
    )
    .unwrap();
    std::fs::write(
        tests.join("fixture.rs"),
        "#[test] fn manifest() {\n    let dir = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\"));\n    assert!(dir.join(\"Cargo.toml\").is_file());\n    println!(\"MANIFEST_DIR={}\", dir.display());\n}\n",
    )
    .unwrap();
    sb.run("t1", &["test", "--no-run"]);
    let plain = only_entry(&sb, "plain");
    let fixture = only_entry(&sb, "fixture");

    // A second checkout of the same sources.
    let ws2 = sb.root.join("ws2");
    common::copy_dir(&sb.workspace, &ws2);
    let mut cmd = sb.cargo("t2", &["test", "--no-run"]);
    run_ok(cmd.current_dir(&ws2));
    let (hits, _) = sb.usage();
    assert!(hits.contains(&plain.key), "a path-free harness hits");
    assert!(
        !hits.contains(&fixture.key),
        "a harness holding CARGO_MANIFEST_DIR must not run against the other checkout"
    );

    // The restored and the relinked harnesses both run, each against its
    // own checkout.
    let mut cmd = sb.cargo("t2", &["test"]);
    let out = run_ok(cmd.current_dir(&ws2).env("RUST_TEST_NOCAPTURE", "1"));
    assert!(out.contains("test table ... ok"), "{out}");
    let ws2_canonical = std::fs::canonicalize(&ws2).unwrap();
    assert!(
        out.contains(&format!("MANIFEST_DIR={}", ws2.display()))
            || out.contains(&format!("MANIFEST_DIR={}", ws2_canonical.display())),
        "{out}"
    );
}

#[test]
#[cfg_attr(
    windows,
    ignore = "lz4-sys's build script recompiles C per target dir on Windows (build-script runs are not cached there), so lz4_sys and what links it differ"
)]
fn setting_explain_and_check_mode_cover_executables() {
    let sb = Sandbox::new("exe-check");
    let out = sb
        .cargo("t1", &["build"])
        .env("NASPEED_EXECUTABLE_CACHE", "0")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        entries(&sb, "sample_app").is_empty(),
        "executable_cache off"
    );

    sb.run("t2", &["build"]);
    only_entry(&sb, "sample_app");
    let explained = sb.naspeed(&["explain", "--crate", "sample_app"]);
    assert!(explained.contains("linker"), "{explained}");
    assert!(
        explained.contains("link:@NASPEED_PROFILE_DIR@"),
        "{explained}"
    );

    // Check mode relinks sampled hits; it must agree with the store. In
    // the target dir the binary was linked in, the two compare equal; in
    // another one ld64's debug map names the first dir (path-dependent on
    // macOS, identical elsewhere).
    let log = sb.root.join("check.log");
    let check = |target: &str| {
        let out = sb
            .cargo(target, &["build"])
            .env("NASPEED_CHECK", "fail")
            .env("NASPEED_LOG", "naspeed=info")
            .env("NASPEED_LOG_FILE", &log)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "check mode failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    check("t3");
    assert!(sb.binary("t3").is_file());
    run_ok(&mut sb.cargo("t2", &["clean", "-p", "sample-app"]));
    check("t2");
    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("check:") && l.contains("sample_app"))
        .collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[1].contains("identical to a fresh compile"),
        "target dir it was linked in: {}",
        lines[1]
    );
    assert!(!text.contains("MISMATCH"), "{text}");
}

#[cfg(unix)]
#[test]
fn hardlink_mode_restores_executables_as_independent_files() {
    use std::os::unix::fs::MetadataExt;
    let sb = Sandbox::new("exe-hardlink");
    let build = |target: &str| {
        let out = sb
            .cargo(target, &["build"])
            .env("NASPEED_COW_MODE", "hardlink")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    build("t1");
    build("t2");
    let entry = only_entry(&sb, "sample_app");
    let exe = entry.outputs.iter().find(|o| is_binary(&o.name)).unwrap();
    let object = sb
        .store
        .join("objects")
        .join(&exe.object[..2])
        .join(&exe.object);
    let restored = sb.binary("t2");
    assert_ne!(
        std::fs::metadata(&restored).unwrap().ino(),
        std::fs::metadata(&object).unwrap().ino(),
        "a restored executable never aliases the store object"
    );
    // Relinking over the restored binary leaves the stored one intact.
    let main = sb.workspace.join("src/main.rs");
    let text = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, text.replace("lz4={}", "lz4: {}")).unwrap();
    build("t2");
    let digest = naspeed::store::content_hash::hash_file(&object).unwrap();
    assert_eq!(digest.to_hex().as_str(), exe.object);
}

/// A workspace library that bakes its checkout path (a fixtures dir from
/// `env!("CARGO_MANIFEST_DIR")`) hits only in its own checkout, and so does
/// every harness linking it: in another checkout both are rebuilt and the
/// harness reads that checkout's fixtures.
#[test]
fn a_library_baking_its_checkout_path_is_rebuilt_in_another_checkout() {
    let sb = Sandbox::new("exe-baked-lib");
    let lib = sb.workspace.join("greeting/src/lib.rs");
    let mut text = std::fs::read_to_string(&lib).unwrap();
    text.push_str(
        "\npub fn fixtures() -> &'static str {\n    concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/fixtures\")\n}\n",
    );
    std::fs::write(&lib, text).unwrap();
    let tests = sb.workspace.join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(
        tests.join("uses_fixtures.rs"),
        "#[test] fn fixtures() { println!(\"FIXTURES={}\", greeting::fixtures()); }\n",
    )
    .unwrap();
    sb.run("t1", &["test", "--no-run"]);
    let greeting = entries(&sb, "greeting");
    let harness = only_entry(&sb, "uses_fixtures");

    let ws2 = sb.root.join("ws2");
    common::copy_dir(&sb.workspace, &ws2);
    let mut cmd = sb.cargo("t2", &["test", "--no-run"]);
    run_ok(cmd.current_dir(&ws2));
    let (hits, _) = sb.usage();
    for e in &greeting {
        assert!(
            !hits.contains(&e.key),
            "the library holding /ws/greeting must not be restored into ws2"
        );
    }
    assert!(!hits.contains(&harness.key), "nor the harness linking it");

    let mut cmd = sb.cargo("t2", &["test", "--test", "uses_fixtures"]);
    let out = run_ok(cmd.current_dir(&ws2).env("RUST_TEST_NOCAPTURE", "1"));
    let ws2_canonical = std::fs::canonicalize(&ws2).unwrap();
    let fixtures =
        |ws: &std::path::Path| format!("FIXTURES={}/fixtures", ws.join("greeting").display());
    assert!(
        out.contains(&fixtures(&ws2)) || out.contains(&fixtures(&ws2_canonical)),
        "{out}"
    );

    // The first checkout still hits its own library entry (an executable
    // unit keeps only its newest entry, so ws2's link replaced the harness).
    sb.run("t3", &["test", "--no-run"]);
    let (hits, _) = sb.usage();
    assert!(
        greeting.iter().any(|e| hits.contains(&e.key)),
        "same checkout, new target dir"
    );
}

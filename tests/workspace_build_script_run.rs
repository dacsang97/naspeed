//! A workspace package's build-script run is cached when the script declares
//! its inputs with `rerun-if-changed`: a fresh target dir restores it, an
//! edited input reruns it, and another checkout shares the entry while the
//! restored output names that checkout. A script that declares nothing is
//! rerun by cargo on any package change, so its run is never stored.

use std::path::Path;
use std::process::Command;

mod common;

use common::Sandbox;

const WORKSPACE_MANIFEST: &str = r#"[workspace]
members = ["gen", "nodecl", "rawpath"]
resolver = "2"
"#;
const GEN_MANIFEST: &str = r#"[package]
name = "gen"
version = "0.1.0"
edition = "2021"
publish = false
"#;
/// Writes the declared input and the package path (as a Rust literal, so
/// escaped on Windows) into generated code.
const GEN_BUILD: &str = r#"
fn main() {
    println!("cargo:rerun-if-changed=input.txt");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let text = std::fs::read_to_string(format!("{dir}/input.txt")).unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(
        format!("{out}/gen.rs"),
        // Padding past 1 MiB: generated code is often that large (Slint).
        format!(
            "// {}\npub const TEXT: &str = {text:?};\npub const DIR: &str = {dir:?};\n",
            "x".repeat(1_500_000)
        ),
    )
    .unwrap();
}
"#;
/// Prints only the declared input: a binary holding `DIR` would bake the
/// checkout path and rightly be keyed by it.
const GEN_MAIN: &str = r#"#![allow(dead_code)]
include!(concat!(env!("OUT_DIR"), "/gen.rs"));
fn main() { print!("{TEXT}"); }
"#;
const NODECL_MANIFEST: &str = r#"[package]
name = "nodecl"
version = "0.1.0"
edition = "2021"
publish = false
"#;
const NODECL_BUILD: &str = r#"
fn main() {
    println!("cargo:rustc-env=NODECL=1");
}
"#;
const NODECL_LIB: &str = "pub const NODECL: &str = env!(\"NODECL\");\n";
const RAWPATH_MANIFEST: &str = r#"[package]
name = "rawpath"
version = "0.1.0"
edition = "2021"
publish = false
"#;
/// Names the package dir inside a file that is not text, so it cannot be
/// rewritten for another checkout.
const RAWPATH_BUILD: &str = r#"
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let mut bytes = vec![0xff, 0xfe, 0x00];
    bytes.extend_from_slice(dir.as_bytes());
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/raw.bin"), bytes).unwrap();
}
"#;

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

fn write_workspace(root: &Path, input: &str) {
    write(
        root,
        &[
            ("Cargo.toml", WORKSPACE_MANIFEST),
            ("gen/Cargo.toml", GEN_MANIFEST),
            ("gen/build.rs", GEN_BUILD),
            ("gen/src/main.rs", GEN_MAIN),
            ("gen/input.txt", input),
            ("nodecl/Cargo.toml", NODECL_MANIFEST),
            ("nodecl/build.rs", NODECL_BUILD),
            ("nodecl/src/lib.rs", NODECL_LIB),
            ("rawpath/Cargo.toml", RAWPATH_MANIFEST),
            ("rawpath/build.rs", RAWPATH_BUILD),
            ("rawpath/src/lib.rs", ""),
        ],
    );
}

struct Harness {
    sandbox: Sandbox,
    log: std::path::PathBuf,
}

impl Harness {
    /// Build `dir` into `target` and return what `gen` printed.
    fn build_and_run(&self, dir: &Path, target: &str) -> String {
        let mut cargo = self.sandbox.cargo(target, &["build"]);
        cargo
            .current_dir(dir)
            .env("NASPEED_LOG", "naspeed=info")
            .env("NASPEED_LOG_FILE", &self.log);
        let out = cargo.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bin = self.sandbox.root.join(target).join("debug/gen");
        String::from_utf8(Command::new(bin).output().unwrap().stdout).unwrap()
    }

    fn count(&self, needle: &str) -> usize {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains(needle))
            .count()
    }

    fn gen_run_hits(&self) -> usize {
        self.count("build script hit crate_name=gen (build script run)")
    }

    /// Hits of the `gen` crate itself (the binary), not of its build script.
    fn gen_bin_hits(&self) -> usize {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.ends_with(": hit crate_name=gen"))
            .count()
    }
}

/// Whether `target`'s generated `gen.rs` holds `checkout`'s package dir as
/// its `DIR` literal (escaped on Windows).
fn generated_names(h: &Harness, target: &str, checkout: &Path) -> bool {
    let needle = format!("{:?}", checkout.join("gen").to_string_lossy());
    let mut stack = vec![h.sandbox.root.join(target).join("debug").join("build")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "gen.rs")
                && std::fs::read_to_string(&path).is_ok_and(|t| t.contains(&needle))
            {
                return true;
            }
        }
    }
    false
}

#[test]
fn declared_workspace_build_script_runs_are_restored() {
    let sandbox = Sandbox::new("workspace-build-script-run");
    let ws = sandbox.root.join("checkout");
    write_workspace(&ws, "one");
    let log = sandbox.root.join("naspeed.log");
    let h = Harness { sandbox, log };

    assert_eq!(h.build_and_run(&ws, "a"), "one");
    assert!(generated_names(&h, "a", &ws));
    assert_eq!(h.gen_run_hits(), 0);

    // A fresh target dir restores the run.
    assert_eq!(h.build_and_run(&ws, "b"), "one");
    assert!(generated_names(&h, "b", &ws));
    assert_eq!(
        h.gen_run_hits(),
        1,
        "a fresh target dir must restore the run"
    );

    // Another checkout shares the first entry; its output names that
    // checkout. The binary including that output hits too: its key hashes
    // `OUT_DIR` with the checkout path normalised, large files included.
    let bin_hits = h.gen_bin_hits();
    let other = h.sandbox.root.join("checkout-two-at-another-path");
    write_workspace(&other, "one");
    assert_eq!(h.build_and_run(&other, "c"), "one");
    assert!(
        generated_names(&h, "c", &other),
        "the restored output must name the other checkout"
    );
    assert_eq!(h.gen_run_hits(), 2, "another checkout must share the entry");
    assert_eq!(
        h.gen_bin_hits(),
        bin_hits + 1,
        "the binary must hit in another checkout"
    );

    // An edited declared input reruns the script.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(ws.join("gen/input.txt"), "two").unwrap();
    assert_eq!(h.build_and_run(&ws, "b"), "two");
    assert_eq!(h.gen_run_hits(), 2, "an edited input must not hit");

    // Undeclared inputs: never stored, never restored.
    assert_eq!(h.count("crate_name=nodecl (build script run)"), 0);
    assert!(h.count("declared no rerun-if-changed") >= 1);

    // A binary output naming the package: same checkout only.
    assert_eq!(
        h.count("build script hit crate_name=rawpath (build script run)"),
        1,
        "restored into a new target dir of its own checkout, not into another"
    );
}

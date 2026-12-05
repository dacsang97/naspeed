//! Builds the test-input tracer (`trace/naspeed_trace.c`) as a shared library
//! for the target and hands its path to the crate as `NASPEED_TRACE_LIB`
//! (embedded with `include_bytes!`). Linux builds always produce a glibc
//! library, since that is what test binaries link against, even when naspeed
//! itself is a static musl binary (then through `zig cc`). Without a usable C
//! compiler the library is empty and `ns test` falls back to declared inputs.
//!
//! On windows-msvc it also builds the build-script launcher
//! (`launcher/build_script_launcher.rs`, `no_std`, kernel32 only) with this
//! build's rustc and hands it over as `NASPEED_BUILD_SCRIPT_LAUNCHER`.
//! Without it (an empty file), build-script runs are not cached.

use std::path::{Path, PathBuf};
use std::process::Command;

const TRACER_FALLBACK: &str = "naspeed test tracer not built; ns test uses declared inputs only";
const LAUNCHER_FALLBACK: &str =
    "naspeed build-script launcher not built; build-script runs are not cached";

fn compile(cmd: &mut Command, out: &Path, fallback: &str) -> bool {
    match cmd.status() {
        Ok(s) if s.success() && out.is_file() => true,
        Ok(s) => {
            println!("cargo:warning={fallback} ({s})");
            false
        }
        Err(e) => {
            println!("cargo:warning={fallback} ({e})");
            false
        }
    }
}

/// The Windows build-script launcher: a few-KB executable for the target,
/// built by the rustc compiling naspeed, without a C runtime.
fn build_launcher(out_dir: &Path, os: &str, env: &str, target: &str) {
    let src = Path::new("launcher/build_script_launcher.rs");
    println!("cargo:rerun-if-changed={}", src.display());
    let exe = out_dir.join("naspeed_build_script_launcher.exe");
    let _ = std::fs::remove_file(&exe);
    let built = os == "windows" && env == "msvc" && {
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let mut cmd = Command::new(rustc);
        cmd.args([
            "--edition=2024",
            "--crate-type=bin",
            "--crate-name=naspeed_build_script_launcher",
            "-Copt-level=z",
            "-Cpanic=abort",
            "-Cdebuginfo=0",
            "-Cstrip=symbols",
            "-Clink-arg=/NODEFAULTLIB",
            "-Clink-arg=/ENTRY:mainCRTStartup",
            "-Clink-arg=/SUBSYSTEM:CONSOLE",
            "--target",
            target,
            "-o",
        ])
        .arg(&exe)
        .arg(src);
        if let Some(linker) = std::env::var_os("RUSTC_LINKER") {
            let mut arg = std::ffi::OsString::from("-Clinker=");
            arg.push(linker);
            cmd.arg(arg);
        }
        compile(&mut cmd, &exe, LAUNCHER_FALLBACK)
    };
    if !built {
        std::fs::write(&exe, b"").expect("write empty launcher");
    }
    println!(
        "cargo:rustc-env=NASPEED_BUILD_SCRIPT_LAUNCHER={}",
        exe.display()
    );
}

fn main() {
    let src = Path::new("trace/naspeed_trace.c");
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-env-changed=NASPEED_TRACE_CC");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let host = std::env::var("HOST").unwrap_or_default();
    let target = std::env::var("TARGET").unwrap_or_default();
    let lib = out_dir.join("naspeed_trace.lib");
    let _ = std::fs::remove_file(&lib);

    let override_cc = std::env::var("NASPEED_TRACE_CC").ok();
    let built = match os.as_str() {
        "macos" => {
            // Universal by default: a traced test may start an x86_64 child
            // under Rosetta, and the variable reaches it too. An override
            // compiler builds just the target arch.
            let archs: Vec<&str> = match &override_cc {
                Some(_) if arch == "aarch64" => vec!["arm64"],
                Some(_) => vec![arch.as_str()],
                None => vec!["arm64", "x86_64"],
            };
            let cc = override_cc.clone().unwrap_or_else(|| "cc".into());
            let mut cmd = Command::new(cc);
            // A fixed install name: ld64 otherwise records the absolute `-o`
            // path, so every checkout embeds different bytes and the crate's
            // cache key (which hashes OUT_DIR) never matches across paths.
            // The library is only ever loaded through DYLD_INSERT_LIBRARIES,
            // which ignores the install name.
            cmd.args([
                "-dynamiclib",
                "-O1",
                "-mmacosx-version-min=11.0",
                "-install_name",
                "naspeed_trace.lib",
            ]);
            for a in &archs {
                cmd.args(["-arch", a]);
            }
            compile(cmd.arg("-o").arg(&lib).arg(src), &lib, TRACER_FALLBACK)
        }
        "linux" => {
            let triple = format!("{arch}-linux-gnu");
            let mut cmd = match override_cc {
                Some(cc) => Command::new(cc),
                // A native glibc build can use the system compiler.
                None if env == "gnu" && host == target => Command::new("cc"),
                // musl or cross: a glibc library from zig, if it is there.
                None => {
                    let mut c = Command::new("zig");
                    c.args(["cc", "-target", &format!("{triple}.2.17")]);
                    c
                }
            };
            cmd.args(["-shared", "-fPIC", "-O1", "-o"])
                .arg(&lib)
                .arg(src)
                .arg("-ldl");
            compile(&mut cmd, &lib, TRACER_FALLBACK)
        }
        _ => false,
    };
    if !built {
        std::fs::write(&lib, b"").expect("write empty tracer");
    }
    println!("cargo:rustc-env=NASPEED_TRACE_LIB={}", lib.display());
    build_launcher(&out_dir, &os, &env, &target);
}

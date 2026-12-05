//! `naspeed update` / `ns update`: bring this install to the latest release
//! through the channel it came from (Homebrew tap, `cargo install`, or a
//! manually downloaded archive), then refresh the `~/.cargo/bin` copy and the
//! `ns` alias via `naspeed setup`.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::cli::UpdateArgs;
use crate::config;
use crate::update::{self, CURRENT, InstallMethod, RELEASES_URL};

pub fn run(args: UpdateArgs) -> Result<u8> {
    let method = update::detect_install_method();
    let channel = match method {
        InstallMethod::Brew => "Homebrew tap",
        InstallMethod::Cargo => "cargo install",
        InstallMethod::Other => "manual install",
    };
    // `ns update` always asks the channel; the 20 h cache is for the passive
    // `ns dev` notice.
    let latest = update::latest_for(method).context("checking the latest release")?;
    let found = format!("naspeed {CURRENT} ({channel}), latest {latest}");
    if !update::newer_than(&latest, CURRENT) {
        crate::ui_info!(found);
        crate::ui_info!("already up to date");
        return Ok(0);
    }
    if args.check {
        crate::ui_info!(found);
        crate::ui_info!(format!("update with: {}", method.instructions()));
        return Ok(0);
    }
    // Windows cannot replace a running executable, and this is normally the
    // installed binary or its `ns.exe` hard link. The update continues from a
    // copy under the temp dir, so it never runs from the file it replaces;
    // that run prints the rest.
    #[cfg(windows)]
    if let Some(code) = update::rerun_outside_install()? {
        return Ok(code);
    }
    crate::ui_info!(found);
    match method {
        InstallMethod::Brew => {
            crate::ui_info!(format!("updating with: {}", method.instructions()));
            run_cmd(Command::new("brew").args(["upgrade", "dacsang97/tap/naspeed"]))?;
            // Run the *fresh* binary's setup so it copies itself over the
            // ~/.cargo/bin copy cargo is configured to load.
            let prefix = String::from_utf8(
                Command::new("brew")
                    .arg("--prefix")
                    .output()
                    .context("brew --prefix")?
                    .stdout,
            )?;
            let fresh = Path::new(prefix.trim())
                .join("bin")
                .join(crate::platform::exe_name("naspeed"));
            run_cmd(Command::new(fresh).arg("setup"))?;
        }
        InstallMethod::Cargo => {
            crate::ui_info!(format!("updating with: {}", method.instructions()));
            // `cargo install` puts a new file at the binary. The Windows
            // alias is a hard link to the old one: note that it is ours
            // before the bytes diverge, then relink it.
            #[cfg(windows)]
            let alias_was_ours = crate::setup::is_our_ns_alias(&crate::setup::ns_alias());
            run_cmd(Command::new("cargo").args(["install", "naspeed", "--locked"]))?;
            #[cfg(windows)]
            crate::setup::install_ns_alias(alias_was_ours).context("relink the ns alias")?;
            // On Unix `ns` is a symlink and this is a fast no-op.
            run_cmd(
                Command::new(
                    config::cargo_home()
                        .join("bin")
                        .join(crate::platform::exe_name("naspeed")),
                )
                .arg("setup"),
            )?;
        }
        InstallMethod::Other => {
            // Windows has no package manager for naspeed: the release zip is
            // the install (see docs/public/install.ps1), so fetch it the same
            // way.
            #[cfg(windows)]
            {
                let release = update::latest_release()?;
                let arch = std::env::consts::ARCH;
                let asset = release.windows_zip(arch).with_context(|| {
                    format!(
                        "release {} has no {}-pc-windows-msvc zip; download it from {}",
                        release.tag(),
                        arch,
                        RELEASES_URL
                    )
                })?;
                crate::ui_info!("updating from the GitHub release"; asset = asset.name);
                // The fresh binary's setup copies itself over ~/.cargo/bin
                // and relinks `ns.exe`.
                let fresh = update::unpack_asset(asset)?;
                run_cmd(Command::new(&fresh.exe).arg("setup"))?;
            }
            #[cfg(not(windows))]
            {
                crate::ui_info!(format!("updating with: {}", method.instructions()));
                println!("download the latest release from {RELEASES_URL}");
                println!("then run `naspeed setup` to refresh the cargo wrapper copy");
                return Ok(0);
            }
        }
    }
    crate::ui_info!(format!("updated to {latest}"));
    Ok(0)
}

fn run_cmd(cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("failed to start {:?}", cmd.get_program()))?;
    if !status.success() {
        bail!("{:?} exited with {status}", cmd.get_program());
    }
    Ok(())
}

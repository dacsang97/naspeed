# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.16.2](https://github.com/dacsang97/naspeed/compare/v0.16.1...v0.16.2) - 2026-12-14

### Fixed

- *(windows)* detached helpers no longer stall cargo or skip their work ([#77](https://github.com/dacsang97/naspeed/pull/77))

## [0.16.1](https://github.com/dacsang97/naspeed/compare/v0.16.0...v0.16.1) - 2026-12-05

### Added

- *(wrapper)* cache build-script runs on Windows and for workspace packages ([#73](https://github.com/dacsang97/naspeed/pull/73))

### Fixed

- *(wrapper)* stamp restored files with the kernel's clock ([#75](https://github.com/dacsang97/naspeed/pull/75))

## [0.16.0](https://github.com/dacsang97/naspeed/compare/v0.15.1...v0.16.0) - 2026-12-05

### Added

- *(wrapper)* cache executables on windows-msvc targets ([#72](https://github.com/dacsang97/naspeed/pull/72))

### Fixed

- *(dev)* pause on EX_CONFIG exit 78 and preserve crash retry backoff ([#70](https://github.com/dacsang97/naspeed/pull/70))

## [0.15.1](https://github.com/dacsang97/naspeed/compare/v0.15.0...v0.15.1) - 2026-12-04

### Fixed

- *(jobserver)* zero-initialize libc::sched_param for musl targets ([#68](https://github.com/dacsang97/naspeed/pull/68))

## [0.15.0](https://github.com/dacsang97/naspeed/compare/v0.14.0...v0.15.0) - 2026-12-03

### Added

- *(compiler)* lazy app patching, no-rustc fast path, default GC ([#57](https://github.com/dacsang97/naspeed/pull/57))

### Added

- `ns build` and `ns run` for ordinary Cargo projects, without changing `naspeed build` cross targets.
- Opt-in verified Rust workspace-library actions, with a single stored inode across same-volume hardlink checkouts.
- Opt-in function-level codegen for incremental, unoptimized Rust workspace builds, using naspeed's pinned rustc driver with Cargo's ordinary linker and test runner.
- `ns run --split-link` on macOS can reuse a native Rust dependency image and link only the edited binary on eligible dev runs.
- Opt-in `ns run --lazy` on Apple Silicon compiles Rust functions on first call with LLVM ORC, avoiding the system linker for the selected executable.
- Opt-in `ns run --lazy-ir SOURCE.rs` generates LLVM IR on first call for standalone Rust crates after normal Rust checking.
- `ns run --lazy-ir` supports Cargo dev executables on Apple Silicon, reusing per-function LLVM IR across runs and edits when rustc verifies that its codegen inputs are unchanged.
- Cargo's pre-run check for `ns run --lazy-ir` persists rustc's per-body type-check results across source edits without skipping required diagnostics.
- Opt-in `NASPEED_LAZY_DEP_IMAGE=1` lets Cargo `ns run --lazy-ir` map a cached, prelinked dependency image with `dyld` while leaving application code on demand.
- Opt-in `NASPEED_LAZY_APP_IMAGE=1` maps one cached application dylib per Cargo build to share read-only code pages across runs.
- Opt-in `NASPEED_LAZY_APP_PATCH=main,helper` reuses one Mach-O application base across compatible edits and binds independently cached function dylibs at launch.
- Opt-in `NASPEED_LAZY_APP_LIVE=1` lets a running Apple Silicon app apply compatible function builds from `ns build --lazy-ir` without a restart, preserving active frames and process state.
- `naspeed explain <key> [<key2>]` and `naspeed explain --crate <name>` show the recorded inputs of a cache key, or the fields that differ between two keys. With `NASPEED_LOG=info`, a miss logs which fields changed since that crate output was last stored. Secret values are never recorded: only hashes of them.
- Check mode: `NASPEED_CHECK=1` (or a rate such as `0.1`, or `fail`) recompiles hits into a throwaway dir and compares `.rlib`/`.rmeta` with the restored files, without writing the store.
- Binaries and test harnesses are cached. Their key also covers every file the link read (transitive rlibs, native archives, files in link arguments), the linker and SDK identity, and the raw value of checkout paths a binary holds through `env!`. Each executable keeps only its newest store entry. `executable_cache = false` (or `NASPEED_EXECUTABLE_CACHE=0`) turns this off, and `executable_cache_max_entry_mb` (default 1024) limits an entry's size. `cargo check` of binaries and tests is cached like a library. Check mode compares relinked binaries too.
- Peer cache: object bodies are zstd-compressed on the wire when both sides support it (`Accept-Encoding: zstd`; `encodings` in `/v1/info` for pushes). Small and incompressible objects, older peers and older clients use raw bytes as before. Objects are verified by the blake3 of the decompressed bytes and streamed, never buffered whole.
- A remote fetch never stalls a build: a peer lookup must answer within `remote_wait_ms` (`NASPEED_REMOTE_WAIT_MS`, default 500), and object downloads get a budget of the entry's recorded compile time (at least 2 s), abandoned early when the throughput says they will not make it. `remote_required = true` (`NASPEED_REMOTE_REQUIRED=1`) is for CI: a peer that is down, too slow or sends bad data fails the compile instead of compiling locally; clean misses still compile.
- `cache export --executables fill|yes|no` (config `export_executables`, `NASPEED_EXPORT_EXECUTABLES`). The default `fill` exports binaries and test harnesses only after every other entry, with the room the cap leaves. The export summary reports the objects' raw and stored bytes and exported/skipped executables.

### Fixed

- `cache import` checks entries and manifests like a peer's: an entry from a restored archive can no longer write outside its out dir or carry setuid bits, and an entry without a valid manifest is skipped instead of stored unreachable. Objects are verified in a temp file before they enter the store, so a corrupt object is no longer installed under its real hash, and its file is removed from the export dir so the next export rewrites it. Auxiliary (Go, BuildKit) files are imported and exported through temp files.
- Two threads of one process could get the same store temp file on macOS (the clock repeats nanoseconds), so one could rename the other's bytes into place. Temp names now carry a counter.
- Build-script runs that advertise a `rustc-link-search` dir they never create (boring-sys2's `out/build/crypto/`) are cached again. They were refused on every build, and every crate depending on them missed in each new checkout.
- naspeed's test tracer dylib no longer embeds its absolute output path, so the `naspeed` crate hits across checkouts.
- The incremental warm-up waits for the cargo build that triggered it to exit. Running alongside the build, it competed for slots and memory, and a large workspace second checkout took about 20 s instead of 12 s. It now also logs when it starts (debug) and when it finishes (info).
- A `link:` entry in a manifest from a peer or an imported archive is checked like a `file:` one: it must stay inside its placeholder root, or name a library or object file outside `/dev`, `/proc` and `/sys`. Link inputs are read only when they are regular files, without blocking on a FIFO and with a size cap, so a manifest can no longer hang a wrapper (`/dev/zero`, a FIFO) or make it hash, and stamp an xattr on, files outside the build.
- Executables are cached only with a rustc that accepts `--print link-args=<file>` (Rust 1.74 and later). With an older one, every binary and test link failed; they now link as without naspeed.
- A workspace library that holds a raw checkout path (`env!("CARGO_MANIFEST_DIR")`, `OUT_DIR`, or the checkout root written by a proc-macro) is keyed by that path, like an executable already was, so another checkout rebuilds it and every binary or test harness linking it instead of restoring one that reads the first checkout's files. The raw checkout root in a binary now counts as well. The scan streams outputs instead of reading a whole binary into memory.
- Check mode no longer reports `bindgen` and similar registry crates as mismatches across target dirs: when a second compile with `OUT_DIR` copied elsewhere shows that the dir's path alone (folded into the crate hash) explains every differing byte, the hit is path-dependent.
- With `remote_required`, one failed lookup no longer fails every compile for a minute: the lookup is retried once, and a required peer is never skipped as down. `remote_required` without a configured remote prints a warning instead of being silently ignored.
- A slow but healthy peer is no longer switched off for 60 s by one lookup that ran past `remote_wait_ms`: a peer is skipped only after three failed lookups in a row.
- The linker and SDK probe of an executable lookup is memoised in the store, so it no longer spawns 3-4 processes for every binary and test harness, hits included.
- `naspeed explain` records (`keyinputs/`) count toward `store_cap_gb` and are removed by gc with their entry; `naspeed status` shows their size.
- The incremental warm-up lowers only its rustc's priority, not its own: holding the admission or foreground-probe lock at idle priority could stall every foreground wrapper on a loaded machine.
- Check mode makes its throwaway dirs inside the target dir only (never in the workspace, where file watchers see them), and the target sweep removes stale ones.
- `naspeed status` reports memory still reserved by running rustc against their whole process tree's footprint, as admission does.

### Changed

- `cache export` writes objects zstd-compressed (`objects/<2>/<blake3>.zst`, level 3, on every core) unless they are small or do not compress, and `--max-gb` now counts the bytes in the export dir, compressed objects at their compressed size, so it bounds what the CI cache uploads. On a ~900-crate workspace the same cap holds the whole store instead of 62% of its entries. `cache import` reads both layouts and verifies objects on every core. A re-export into a dir from an older version recompresses its objects in place.
- Live function patching releases retired Mach-O images after the last call or unwind leaves their dispatch revision; no lifetime update cap.
- Opt-in `NASPEED_LAZY_APP_CACHE_KEEP=N` prunes old build generations and unreachable native patch images, keeping leased generations and recent rollback builds.
- Cargo `ns run --lazy-ir` loads verified cached machine objects directly into ORC, skipping LLVM bitcode parsing and re-encoding on object hits.
- Bound function-codegen object fan-out with stable shards, keep rustc's exact inline dependencies, and answer Cargo's compiler probes without starting a second driver.
- Parallelism follows free memory instead of a fixed `build.jobs`. `naspeed setup` no longer writes `build.jobs = 4` (pass `--jobs N` to write one; a `jobs` you set is kept, and one an older setup wrote is removed, with `uninstall` still restoring your original). Memory admission charges each rustc for its whole process tree (linker included) by `phys_footprint` on macOS and anonymous resident memory on Linux, keeps charging grants a job has not realized yet, learns each job's tree peak, and reserves the typical learned peak for unknown jobs instead of 512 MiB.
- Memory admission waits while swap is growing (or on critical kernel pressure) instead of on the macOS "warning" level, which stays on for hours on a Mac with swap in use and held builds to about one rustc at a time.
- The incremental warm-up only uses idle capacity: it starts when no build is running, drops to the OS background band while a build is active, and yields its slot and memory (its rustc is killed and retried later) as soon as a build has to wait.
- `ns dev` no longer runs `cargo check` before the startup build; `cargo build` reports the same errors, and startup no longer compiles every dependency twice.

- Scan each package tree once per test-cache plan; `ns test --no-cache` skips Cargo metadata and cache accounting.
- Keep dependency line tables rather than full dependency debug info in naspeed's dev and test builds. Naspeed's own debugger info and release settings are unchanged.

## [0.14.0](https://github.com/dacsang97/naspeed/compare/v0.13.6...v0.14.0) - 2026-12-01

### Added

- *(dev)* supervise external commands ([#65](https://github.com/dacsang97/naspeed/pull/65))

## [0.13.6](https://github.com/dacsang97/naspeed/compare/v0.13.5...v0.13.6) - 2026-11-30

### Fixed

- *(dev)* never block on output readers after app exit ([#63](https://github.com/dacsang97/naspeed/pull/63))

## [0.13.5](https://github.com/dacsang97/naspeed/compare/v0.13.4...v0.13.5) - 2026-11-29

### Added

- *(dev)* auto-restart apps that exit nonzero ([#60](https://github.com/dacsang97/naspeed/pull/60))

### Other

- *(dev)* rustfmt crash-restart lines ([#62](https://github.com/dacsang97/naspeed/pull/62))

## [0.13.4](https://github.com/dacsang97/naspeed/compare/v0.13.3...v0.13.4) - 2026-11-27

### Fixed

- *(dev)* stream plain dev logs to stdout ([#58](https://github.com/dacsang97/naspeed/pull/58))

## [0.13.3](https://github.com/dacsang97/naspeed/compare/v0.13.2...v0.13.3) - 2026-11-22

### Fixed

- *(dev)* refresh update checks and bound word highlighting ([#55](https://github.com/dacsang97/naspeed/pull/55))

### Fixed

- *(dev)* refresh cached no-update answers after 15 minutes so closely-spaced releases are announced
- *(dev)* keep double-click word highlighting off blank log rows and preserve the whole word on release

## [0.13.2](https://github.com/dacsang97/naspeed/compare/v0.13.1...v0.13.2) - 2026-11-22

### Fixed

- *(cross)* retry cargo-zigbuild wrapper races ([#53](https://github.com/dacsang97/naspeed/pull/53))

## [0.13.1](https://github.com/dacsang97/naspeed/compare/v0.13.0...v0.13.1) - 2026-11-22

### Added

- *(dev)* double-click selects the word under the pointer ([#51](https://github.com/dacsang97/naspeed/pull/51))

### Added

- *(dev)* double-click in the TUI log area selects and copies the word under the pointer

## [0.13.0](https://github.com/dacsang97/naspeed/compare/v0.12.2...v0.13.0) - 2026-11-21

### Added

- update notice in `ns dev` and an `ns update` command ([#49](https://github.com/dacsang97/naspeed/pull/49))
- *(test)* [test].bins = "scoped" keys tests on own-package binaries only ([#46](https://github.com/dacsang97/naspeed/pull/46))

### Fixed

- *(test)* make the update-notice test survive version bumps ([#50](https://github.com/dacsang97/naspeed/pull/50))
- *(store)* serialize OUT_DIR mutation and refuse entries that cannot restore their advertised paths ([#45](https://github.com/dacsang97/naspeed/pull/45))

## [0.12.2](https://github.com/dacsang97/naspeed/compare/v0.12.1...v0.12.2) - 2026-11-21

### Added

- *(cache)* carry the Go module download cache in cache transfer ([#42](https://github.com/dacsang97/naspeed/pull/42))

## [0.12.1](https://github.com/dacsang97/naspeed/compare/v0.12.0...v0.12.1) - 2026-11-21

### Added

- *(cache)* aux cache reporting + export summary for save-if-changed ([#40](https://github.com/dacsang97/naspeed/pull/40))

## [0.12.0](https://github.com/dacsang97/naspeed/compare/v0.11.0...v0.12.0) - 2026-11-18

### Added

- *(release)* support Go images and private modules ([#38](https://github.com/dacsang97/naspeed/pull/38))

### Added

- *(ci)* configure private Go repositories and proxies with separate file-backed credentials that are always cleaned up

## [0.11.0](https://github.com/dacsang97/naspeed/compare/v0.10.1...v0.11.0) - 2026-11-18

### Added

- *(dev)* support Go projects ([#37](https://github.com/dacsang97/naspeed/pull/37))

### Fixed

- *(dev)* preserve selection while wheel scrolling ([#35](https://github.com/dacsang97/naspeed/pull/35))

### Added

- *(dev)* watch, build, selectively restart and test Go modules and `go.work` workspaces

### Fixed

- *(dev)* preserve mouse text selection while wheel-scrolling beyond the TUI viewport

## [0.10.1](https://github.com/dacsang97/naspeed/compare/v0.10.0...v0.10.1) - 2026-11-16

### Fixed

- *(dev)* handle dropped file events without restarts ([#33](https://github.com/dacsang97/naspeed/pull/33))

## [0.10.0](https://github.com/dacsang97/naspeed/compare/v0.9.0...v0.10.0) - 2026-11-16

### Added

- *(jobserver)* admit rustc by learned peak memory ([#31](https://github.com/dacsang97/naspeed/pull/31))

## [0.9.0](https://github.com/dacsang97/naspeed/compare/v0.8.0...v0.9.0) - 2026-11-15

### Added

- support cargo 1.100's build-dir layout ([#30](https://github.com/dacsang97/naspeed/pull/30))
- *(dev)* sweep the project's target dir while ns dev runs ([#28](https://github.com/dacsang97/naspeed/pull/28))

## [0.8.0](https://github.com/dacsang97/naspeed/compare/v0.7.0...v0.8.0) - 2026-11-04

### Fixed

- *(wrapper)* key workspace crates on declared build script inputs ([#26](https://github.com/dacsang97/naspeed/pull/26))

## [0.7.0](https://github.com/dacsang97/naspeed/compare/v0.6.0...v0.7.0) - 2026-11-02

### Fixed

- *(dev)* stream cargo progress while checking and building ([#25](https://github.com/dacsang97/naspeed/pull/25))
- *(store)* stop filling the store's volume on repeated workspace rebuilds ([#23](https://github.com/dacsang97/naspeed/pull/23))

## [0.6.0](https://github.com/dacsang97/naspeed/compare/v0.5.0...v0.6.0) - 2026-11-02

### Added

- *(dev)* add multi-bin supervision and TUI ([#22](https://github.com/dacsang97/naspeed/pull/22))

### Other

- install steps for Windows ([#20](https://github.com/dacsang97/naspeed/pull/20))

### Added

- add multi-binary `ns dev` with selective restarts, captured and prefixed app output, per-app logs and a searchable TUI

## [0.5.0](https://github.com/dacsang97/naspeed/compare/v0.4.0...v0.5.0) - 2026-11-01

### Added

- support Windows hosts ([#17](https://github.com/dacsang97/naspeed/pull/17))

## [0.4.0](https://github.com/dacsang97/naspeed/compare/v0.3.0...v0.4.0) - 2026-10-31

### Added

- *(test)* run every binary by default and say why binaries ran ([#14](https://github.com/dacsang97/naspeed/pull/14))

### Fixed

- *(test)* start system binaries without the tracer inserted ([#15](https://github.com/dacsang97/naspeed/pull/15))

## [0.3.0](https://github.com/dacsang97/naspeed/compare/v0.2.0...v0.3.0) - 2026-10-31

### Added

- *(test)* track test inputs at run time and close dependency gaps ([#12](https://github.com/dacsang97/naspeed/pull/12))
- *(release)* make dist/ ignore itself ([#13](https://github.com/dacsang97/naspeed/pull/13))

### Other

- add GitHub Actions and AI agents guides ([#10](https://github.com/dacsang97/naspeed/pull/10))

## [0.2.0](https://github.com/dacsang97/naspeed/compare/v0.1.2...v0.2.0) - 2026-10-31

### Added

- add ns check and ns fmt ([#8](https://github.com/dacsang97/naspeed/pull/8))

## [0.1.2](https://github.com/dacsang97/naspeed/compare/v0.1.1...v0.1.2) - 2026-10-31

### Other

- build and test naspeed through naspeed-action ([#6](https://github.com/dacsang97/naspeed/pull/6))

## [0.1.1](https://github.com/dacsang97/naspeed/compare/v0.1.0...v0.1.1) - 2026-10-31

### Other

- add CODEOWNERS and FUNDING files; update status command for color output

## [0.1.0](https://github.com/dacsang97/naspeed/releases/tag/v0.1.0) - 2026-10-31

### Other

- update CI workflows, add release management and Homebrew support ([#3](https://github.com/dacsang97/naspeed/pull/3))
- add vitepress ([#2](https://github.com/dacsang97/naspeed/pull/2))
- add fmt, clippy and check workflow ([#1](https://github.com/dacsang97/naspeed/pull/1))
- Add end-to-end tests for naspeed setup and uninstall functionality

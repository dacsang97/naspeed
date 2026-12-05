# How it works

## Which calls are cached

On each call, cargo runs `naspeed rustc <args>`. For registry and git crates, a
call is cached only when all of the following hold:

- the input is under `$CARGO_HOME/registry/src` or `$CARGO_HOME/git/checkouts`;
- the crate type is `lib`, `rlib` or `proc-macro`, or the call compiles the
  crate's build script (`build_script_build`, `bin`);
- `--emit` contains only `link`, `metadata` or `dep-info`;
- there is no `-C incremental`, `-Z`, `--print`, stdin input or unknown flag;
- `CARGO_PRIMARY_PACKAGE` is not set and no unusual `RUSTC_*` variable is set.

Workspace crates and path dependencies follow their own rules,
[below](#workspace-crates-and-path-dependencies), and so do
[binaries and test harnesses](#binaries-and-test-harnesses). Every other call
is passed through to `rustc`.

## The cache key

The key is built in two tiers:

- **Tier 1** is a blake3 hash of: the toolchain (`rustc -vV` plus the sysroot
  resolved behind the rustup proxy); the normalized arguments; the package
  source tree; each `--extern` artifact's identity; the build script's
  `OUT_DIR` and native libs; `CARGO_*` variables; `RUSTFLAGS`; and variables
  that change object files without showing up in dep-info, such as
  `MACOSX_DEPLOYMENT_TARGET` and `SDKROOT`. `CC*`/`CFLAGS*` are not part of it:
  rustc does not read them, and C code reaches an rlib only through `OUT_DIR`.
  Paths under the profile dir and `$CARGO_HOME` are replaced with placeholders,
  so two target dirs produce the same key.
- **Tier 2** adds the current values of the `# env-dep:` variables that rustc
  reported the first time it compiled the crate.

An `--extern` artifact's identity is the blake3 hash of its content, memoized
in the xattr `user.naspeed.id`. Every restored artifact is a clone of one store
object, so a dependency has the same identity in every target dir.

### Explaining a miss

Each stored miss also writes a small record of the fields its two tiers
hashed (`<store>/keyinputs/`, at most 4096 fields per tier). Records count
toward `store_cap_gb`, `naspeed status` shows their size, and gc removes each
record with its entry. rustc arguments appear as text, with paths as placeholders, so a
leaked absolute path is visible. Every other value (environment variables,
content hashes) appears only as a 16-hex hash prefix, so secrets never land in
the store. A hit writes nothing.

- `naspeed explain <key>` lists the fields of one key; with two keys it prints
  only the fields that differ. `naspeed explain --crate <name>` compares the
  two newest keys of a crate.
- With `NASPEED_LOG=info`, a miss of a crate output that was stored before
  logs the fields that changed since then, for example
  `tier="1" changed=dir:@NASPEED_PROFILE_DIR@/build/naspeed/<hash>/out`.

A changed `dir:` field means the build script's `OUT_DIR` content differs. A
script that writes absolute paths into its outputs makes the dependent crate
miss in every other checkout. For example, a macOS dylib built without
`-install_name` records its own `-o` path.

### Check mode

`NASPEED_CHECK=1` makes every hit also run rustc into a throwaway dir and
compare its `.rlib` and `.rmeta` with the restored files. The store is never
written, and the build gets the restored outputs either way. Set a rate such
as `0.1` to check a sample of hits. `fail` (or `fail:<rate>`) also fails the
rustc call on a mismatch. Results are logged at `NASPEED_LOG=info`, and a
mismatch is printed to stderr.

- Proc-macro dylibs and build-script binaries are skipped: linked outputs
  embed object-file paths and mtimes.
- Binaries and test harnesses are relinked into a dir whose path is as long
  as the real out dir. That path is rewritten to the real one, the
  incremental session token of the link's own objects is normalized, and on
  Mach-O `LC_UUID` and the ad-hoc code signature are zeroed in both copies.
  Everything else must match. A binary linked in another target dir is
  reported as path-dependent on macOS, because ld64's debug map names that
  dir.
- Incremental compiles name their objects with a per-session token. The token
  is normalized before comparing.
- A crate whose output embeds the current target or checkout path, typically
  sources generated into `OUT_DIR`, is reported as path-dependent. Its cached
  copy was possibly built in another target dir and names that one instead.
  In the same target dir such crates compare byte for byte.
- A registry crate that includes a file from `OUT_DIR` (for example `bindgen`'s
  `include_str!(concat!(env!("OUT_DIR"), "/host-target.txt"))`) carries that
  file's path only inside its crate hash (SVH), not as text. Check mode then
  compiles it twice more with an identical copy of `OUT_DIR` elsewhere. When
  the path alone changes exactly the bytes where the cached copy differs, the
  hit is reported as path-dependent; any other difference is a mismatch. The
  key covers `OUT_DIR`'s content and placeholder-encodes its path, the same
  way it treats the checkout root.
- Check dirs are made inside the target dir only. A stale one left by a crash
  is removed by the next target sweep.

On naspeed's own build, check mode found no mismatches. A second checkout gave
183 identical hits, 5 path-dependent ones (crates that include `OUT_DIR`
code), and 39 skipped proc-macros and build scripts. After `cargo clean` in
the same target dir, all 189 compared hits were identical.

## Hit and miss

On a **hit**, naspeed clones the outputs into `--out-dir` and makes them
writable (`0644`), so rustc can overwrite them on a later rebuild. It then sets
their mtime to now, rewrites the `.d` file and replays rustc's output,
path-rewritten. No `rustc` runs and no slot is taken.

On a **miss**, naspeed holds a per-key lock, so a second build of the same
crate waits and then hits. It takes a slot and runs `rustc`, forwarding stdout
and stderr line by line so cargo's pipelining still sees the `rmeta`
notification right away. It then clones the outputs into the store.

## Workspace crates and path dependencies

These are cached too (turn this off with `workspace_cache = false` or
`NASPEED_WORKSPACE_CACHE=0`). Their build scripts are never cached; their
binaries and test harnesses follow [the rules below](#binaries-and-test-harnesses).
Local sources change, so the tier-1 key leaves them out. Tier 2 instead
hashes every file listed in the `.d` file from the last compile:

- the set of files rustc reads is decided by the content of those files, so an
  edit that pulls in a new file (`mod x;`, `include!`) changes a listed file and
  misses;
- a file edited while rustc runs is not stored;
- `-C incremental` still runs on a miss; a hit leaves the incremental dir
  untouched.

To let other checkouts share these artifacts, naspeed adds
`--remap-path-prefix <workspace>=/naspeed/workspace` and
`<profile dir>=/naspeed/target` for these crates. The trade-offs:

- a debugger shows those prefixes for workspace sources (lldb:
  `settings set target.source-map /naspeed/workspace <checkout>`);
- panic messages are unaffected, because cargo passes relative paths;
- a proc-macro that reads files rustc does not list (for example sqlx offline
  data) is not tracked, just as cargo itself does not rebuild for them.

To track such files, declare them in the crate's build script
(`cargo:rerun-if-changed=migrations`, `cargo:rerun-if-env-changed=NAME`). The
key of a workspace crate includes the current content of everything its build
script declared, so cargo recompiles and naspeed misses. A directory is hashed
without `.git` and the target dir. Generated files under the profile dir are
covered by the `OUT_DIR` hash.

## Binaries and test harnesses

Calls that link an executable are cached as well: `--crate-type bin` (binaries
and examples) and `--test` (unit-test and integration-test harnesses, and
benches built as tests). `executable_cache = false` or
`NASPEED_EXECUTABLE_CACHE=0` turns this off. Of the Windows targets only
`*-windows-msvc` is cached. A
`cargo check` of a binary or test writes only an `.rmeta` and is keyed like a
library. `ns run --lazy`, `--split-link` and clippy run their own driver in
rustc's place, so the wrapper passes those calls through.

On top of a library's key, an executable's key covers what the link reads:

- **Every file the linker read.** The first link of a tier-1 key runs with
  `--print link-args=<file>`. naspeed reads that command line and records
  every file it names in the tier-1 manifest, the way it records a workspace
  crate's sources. That includes every transitive rlib, not only the direct
  `--extern`s, plus native archives found through `-l`/`-L` and files in link
  arguments (`-Wl,-exported_symbols_list,<file>`, `-T<script>`). Tier 2 hashes
  their current content. A dependency two levels down whose code changed
  without changing its metadata therefore still relinks. Toolchain files are
  covered by the toolchain identity, and the link's own objects are outputs.
- **The linker and SDK.** These depend on `PATH`, `xcode-select` and
  `DEVELOPER_DIR`, not on files a manifest could list, so they are probed. On
  `*-windows-msvc`, rustc finds `link.exe` through the Visual Studio install
  instead; the printed command names it, so the manifest records `link.exe`
  like any other input file, plus the `.lib` files the command finds through
  `/LIBPATH:`. The
  probe covers the linker's content and `--version`, the `ld` it drives
  (content and `-v`) and, on Apple targets, the SDK path and its
  `SDKSettings.json`. Its result is memoised in the store for up to an hour,
  per linker, target, toolchain and environment, and reused while the linker,
  its `ld`, the SDK settings and the `xcode-select` link keep their size and
  mtime. So the 3-4 probe processes run once, not on every executable lookup.
- **Variables the linker reads:** `DEVELOPER_DIR`, `LIBRARY_PATH`,
  `LD_RUN_PATH`, `COMPILER_PATH`, `GCC_EXEC_PREFIX`, `RUSTC_LINKER` and the
  tvOS, watchOS and visionOS deployment targets. `RUSTFLAGS`,
  `MACOSX_DEPLOYMENT_TARGET`, `SDKROOT` and every `-C` flag (`linker`,
  `link-arg`, `panic`, `debuginfo`, `split-debuginfo`, `strip`) are keyed for
  every crate already.
- **Paths baked into the binary.** A test that uses
  `env!("CARGO_MANIFEST_DIR")`, `env!("CARGO_BIN_EXE_<name>")` or
  `env!("CARGO_TARGET_TMPDIR")` holds that absolute path and uses it at run
  time. When the linked binary contains the value of such a variable, the key
  uses the raw value instead of a placeholder. That harness then hits only in
  its own checkout and target dir. A path that is used only at compile time,
  such as `include!(concat!(env!("OUT_DIR"), "/gen.rs"))`, leaves no trace in
  the binary, so the harness still hits elsewhere. The raw checkout root counts
  too (a proc-macro or generated code can write it), except where it continues
  into the target dir: ld64's debug map and registry crates' `OUT_DIR` sources
  name the target dir in every binary without the program using it.
- **Paths baked into a workspace library.** A library that holds its own
  `env!("CARGO_MANIFEST_DIR")` or `OUT_DIR`, or the raw checkout root, is keyed
  the same way, so another checkout compiles its own copy instead of restoring
  one that points at the first checkout. Every executable linking it then
  relinks there too, because its key hashes that rlib. Libraries stored by
  earlier versions keep their old key until they are rebuilt.
- **The toolchain must print link arguments to a file.** `--print
  link-args=<file>` is stable since Rust 1.74. With an older rustc,
  executables are not cached and link as without naspeed.

An entry holds the binary (exec bits kept), its `.d` file and the debug info
the link left next to it: the `<stem>.*.rcgu.o` objects with macOS's default
`split-debuginfo=unpacked`, or the `.dSYM` bundle with `packed`. A restore is a
CoW clone of the same bytes, so the ad-hoc code signature stays valid, and a
test harness restored in another checkout has the bytes the test-result cache
already knows. A failed link is never stored.

Limits:

- **Debug info in another target dir (macOS).** With `unpacked`, ld64 records
  each object's absolute path in the binary. A binary restored into the target
  dir it was linked in finds its objects. Restored into another target dir it
  runs the same, but lldb and backtraces look for the objects in the first
  target dir and lose file and line info for the binary's own code once that
  dir is gone or rebuilt. `split-debuginfo = "packed"` keeps debug info in
  the `.dSYM` instead.
- **One entry per executable.** Executables change with every edit of any
  crate they link, and a debug binary can be 100+ MB. Each executable unit
  (the same output in the same profile layout, in any checkout) keeps only
  its newest entry: storing one drops the entry it replaces, and gc reclaims
  the objects. Entries larger than `executable_cache_max_entry_mb` (default
  1024 MiB, debug info included) are linked but not stored.
- Not covered: a library that later appears in an earlier `-L` dir outside the
  target dir (the linker would pick it; the key names the old one), and the
  content of system dylibs (a binary records only their install name).
  Search dirs inside the target dir are hashed whole.

### Native Rust action cache

Set `NASPEED_RUST_ACTION_CACHE=1` (or `rust_action_cache = true` in naspeed's
config) with naspeed active as `RUSTC_WRAPPER`. `ns build`, `ns run` and
`ns test` then reuse eligible workspace-library artifacts from verified
action records. Cargo still schedules rustc, links executables and runs
test harnesses; the test-result cache is unchanged. Registry crates, proc
macros, build scripts, binary links and test-harness links keep their
existing handling.

The local-only records share the same `objects/` store. Each hit checks the
tree and object digests before restoring Cargo's output paths and streams.
The old workspace-library entry is neither consulted nor written in this
mode. Peer/CI transfer does not include these records; `gc` expires them
by age, and the usual free-space and per-workspace-entry limits still gate
new writes.

On a same-volume Unix filesystem with hardlinks, `NASPEED_COW_MODE=hardlink`
makes both new and restored `.rlib` and `.rmeta` files read-only aliases of
the same stored files. Rustc's scratch outputs stay independent, and naspeed
unlinks the aliases before a rebuild. This works without reflinks. Use
hardlinks only in trusted worktrees; use a fresh target directory when
switching away from this mode. The default `auto` mode uses reflinks when
available and keeps target files independent.

### Incremental warm-up

A restored crate has no `-C incremental` session, so without help the first
edit in a fresh worktree recompiles the edited crate and its dependents in
full. After a hit on a workspace crate built with incremental, naspeed starts
the same rustc call detached, with `--out-dir` pointed at a throwaway dir. It
leaves a finalized session behind, and cargo never sees it. The warm-up starts
only after the cargo process that ran the build exits. Running alongside the
build, warm-ups took slots and memory from it: a mid-size workspace second checkout went
from about 12 s to about 20 s.

A warm-up is a background job: it uses only idle capacity and yields to real
builds.

- It starts only while no foreground rustc (one a build is waiting for) holds or
  waits for a slot, and then only if a slot is free and memory admission passes
  at once. It never queues in front of a build.
- It runs at nice 15 (`SCHED_IDLE` on Linux). While a build is active, its
  rustc and linker also sit in the macOS background band (efficiency cores,
  throttled I/O); on an idle machine the band is lifted so the warm-up can use
  idle performance cores.
- As soon as a foreground rustc has to wait for a slot or for memory, the
  warm-up's rustc (and linker) is killed, its slot and reservation go back, and
  the compile is retried once nothing in the foreground is running.

`NASPEED_LOG=info` logs `incremental warm-up finished` for each crate, with
the number of times it yielded. Restored binaries and test harnesses are warmed the same way; their
warm-up also links, into the throwaway dir. On a ~900-crate workspace, this added
about 45 s of background work after a second checkout (112 s instead of 65 s
for all warm-ups).

On a 12-crate workspace the first edit of a low-level crate after a fresh
worktree went from 29 s to about 15 s (cargo without naspeed: 10.5 s), and
later edits match cargo. On the same workspace, the first comment-only edit of a
low-level crate after a fresh checkout took 21 s with the warm-up and 87 s
without it. The fresh compile produced different metadata, so all 11 dependent
crates missed; the warmed session kept it, and they hit. On a workspace whose
crates compile in 1 to 3 s, there was no measurable difference.
`warm_incremental = false` turns this off.

## Build-script runs

Cargo runs build scripts itself, not through `RUSTC_WRAPPER`. After naspeed
compiles (or restores) a build script, it moves the binary
aside to `<name>.naspeed-real` and puts a short shell launcher in its place.
Cargo copies and runs the launcher, which calls `naspeed __build-script`.
Windows runs build scripts as `.exe` files only, so there the binary moves to
`<stem>.naspeed-real.exe` and the launcher is a small executable embedded in
naspeed, with naspeed's path, the real binary and its hash appended after the
executable image.

The run's key covers:

- the script binary;
- the package sources;
- the toolchain;
- the host C toolchain (`cc --version` and the identity of `cc`, `cmake`,
  `make` and similar tools on `PATH`). On Windows also MSVC, which the `cc`
  crate finds through Visual Studio rather than `PATH`: each Visual Studio
  install `vswhere` reports with its default MSVC toolset version, the
  installed Windows SDK versions, and the Developer Command Prompt variables
  (`INCLUDE`, `LIB`, `VCToolsInstallDir`, …);
- cargo's build-script environment: `TARGET`, `PROFILE`, features,
  `CARGO_CFG_*` and `DEP_*`;
- `CC*`, `CFLAGS*`, `PKG_CONFIG*` and `CMAKE*`;
- the content of every `DEP_*` directory in the profile;
- in a second tier, every `rerun-if-env-changed` variable and
  `rerun-if-changed` path that the script declared on its first run.

On a hit, naspeed empties `OUT_DIR`, restores the stored tree as clones,
rewrites small text files that name the target dir, and replays the output.
A run is stored only if every `OUT_DIR` path its `cargo:` lines advertise is
in the captured tree, so a replay never points cargo at missing files. One
exception: a `rustc-link-search` dir that the script never created, for
example boring-sys's `out/build/crypto/`. rustc skips missing search dirs, so
the restored tree matches the original run. This exception applies only when
the capture is not empty. On
a miss, the script runs in an empty `OUT_DIR`, exactly as in a fresh target
dir. To turn this off, set `build_script_cache = false` in the config or
`NASPEED_BUILD_SCRIPT_CACHE=0`.

A script that reads a variable or file without declaring it is not re-run by
cargo either. Across target dirs, naspeed reuses the result just as cargo would
within one target dir.

A workspace package's sources are mutable, so its run is keyed differently:
the package sources are not hashed in the first tier, and the run is stored
only if the script declared at least one `rerun-if-changed` path. Cargo then
re-runs it only when a declared path or variable changes, and those are what
the second tier hashes. A script that declares none is re-run by cargo after
any change in the package; naspeed runs it every time. Paths inside the
package are stored relative to it, so another checkout or worktree restores
the run with its own paths. The script binary is compiled like any workspace
crate; one that holds `env!("CARGO_MANIFEST_DIR")` is keyed by that raw path
and hits only in its own checkout.

## Machine-wide slots and memory admission

Each `rustc` that really runs, whether passed through or a miss, holds one of N
`flock`ed slot files in `~/.config/naspeed/slots/`. The default N is the number
of logical cores, but at most one per 2 GiB of RAM (a 16 GB machine gets at most
8). A killed process releases its slot automatically. N is a cap; memory
admission decides how many of those slots are used at a time, so parallelism
follows free memory instead of a fixed `build.jobs`.

A slot alone does not start rustc; memory admission does:

- **Footprint of the whole tree.** A job is charged for rustc and everything it
  starts (the linker, compilers a build script runs): `phys_footprint` on macOS
  (the number Activity Monitor shows; clean pages of the shared
  `librustc_driver` do not count), resident anonymous memory on Linux, the
  working set on Windows (rustc only).
- **Learned peaks.** While a rustc runs, naspeed samples its tree five times a
  second and records the largest total in `~/.config/naspeed/rustc-memory.sqlite`,
  keyed by crate, test harness or not, full build or metadata only, and opt
  level. A bigger sample replaces the stored peak at once; a smaller one lowers
  it slowly. A job never seen before is assumed to need what 9 in 10 known jobs
  stay under (between 128 and 512 MiB), or 512 MiB while fewer than 32 jobs are
  known.
- **Grants not yet realized are charged.** An admitted rustc leaves its expected
  peak next to its slot (`<slot>.res`). A new rustc starts only when available
  memory covers what the running ones are still expected to take (each one's
  reservation minus what its tree already holds, which is already gone from
  "available"; a job granted but not yet started counts in full), its own
  expected peak, and `min_free_mem_mb` (default 1024) on top. Decisions are
  taken one at a time, so a burst of wrappers starting together cannot all pass
  the same check.
- **Swap growth.** While the machine is pushing memory to swap (at least 16 MiB
  swapped out within a few seconds; the counter is shared through
  `slots/swap.watch`), no further rustc starts, and for 10 s after it stops.
  Swap that is merely in use does not hold builds back. On Linux, PSI
  `some avg10` of 10% or more counts the same way, and so does the macOS
  pressure level "critical". The macOS level "warning" is ignored: it stays on
  for hours on a Mac with a lot of swap in use, and treating it as pressure held
  a cold ~900-crate workspace build to about one rustc at a time.
- **Progress.** With no other admitted rustc running, the next one starts
  whatever the memory state, so a build never hangs. Otherwise it waits as long
  as needed (logged every 30 seconds with `NASPEED_LOG=info`).

Available memory means free + purgeable pages + the file-backed part of the
inactive list on macOS (anonymous inactive pages are left out: freeing them
costs compression or swap), `MemAvailable` on Linux, and available physical
memory on Windows. `naspeed status` shows it, the pressure state, what running
rustc still reserve, and the largest learned peaks. `min_free_mem_mb = 0` turns
memory admission off and leaves only the slot limit.

rustc still honors cargo's own jobserver. naspeed's slots are an extra,
machine-level limit. `naspeed setup` no longer writes `build.jobs`, so cargo
runs one job per core and admission throttles; an explicit `--jobs N`, or a
`build.jobs` / `-j` of yours, still wins. Build scripts (for example the `cc`
crate compiling C) take tokens from cargo's jobserver, not from naspeed slots.

## Action cache (engine contracts)

Beside the rustc-tier entries, the store keeps a language-neutral action
cache. `src/engine/` defines the contracts; adapters produce them:

- `ActionSpec` — executable and toolchain identity, canonical argv,
  environment allowlist (names + blake3 value hashes only, never values),
  platform, the working directory as the `@WORK_DIR@` placeholder, inputs
  (path + content digest), expected outputs, and a cacheability flag.
- `ActionResult` — exit status, stdout/stderr stream objects, the output
  tree, timing and resource observations, producer/trust provenance, and a
  schema version. The result is not part of its own key.

### Layout

```text
actions/<2>/<action-key>.json  ActionResult metadata
trees/<2>/<tree-digest>.json   sorted relative paths + object digest + mode
objects/<2>/<content-digest>   immutable bytes (shared with everything else)
leases/<action-key>/           per-key write locks and lease refs
```

The action key is `blake3` over a documented canonical byte encoding
(domain tag `naspeed/action-key/1`, fixed field order, u32le lengths and
counts, sorted env, `/`-separated logical paths). No absolute path is ever
encoded, so the same logical action keys identically under any worktree;
changing toolchain, platform, env, inputs, argv or cacheability changes it.
Golden vectors live in `src/engine/action_key.rs` tests.

### Trust boundary

Records are untrusted bytes. Before a lookup is a hit the store re-verifies:
the record parses with no unknown fields, the schema version is supported,
the embedded key matches the requested key, the output tree digest matches
its content, and every referenced object exists with matching size and
blake3 digest. Any failure is a typed cache miss and the bad record is
quarantined (removed) — a corrupt or hostile record can never produce a
partial hit. Failed actions stay observable but are never hits; unknown
versions fail closed. Tree paths are validated before any write: absolute
paths, `..`, `.` components, alternate separators, non-portable names,
symlink targets escaping the root, and case-colliding names are rejected.
Objects are committed read-only before any record references them, and
same-key writers serialize on a lock under `leases/<key>/`, so at most one
valid result lands and an interrupted object commit leaves an orphan that
gc can collect after its grace period.

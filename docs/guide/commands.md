# Commands

| Command | What it does |
|---|---|
| `naspeed status` | Wrapper in effect, slot use, available memory and pressure, largest learned rustc peaks, store entries, logical vs unshared bytes, 7-day hit rate, registered target dirs |
| `naspeed status --check` | Also builds a tiny crate with `cargo build -v` and confirms naspeed wraps `rustc` |
| `naspeed stats [--days N] [--json]` | Time saved: compile time of every rustc/build-script hit minus its restore time, test runs replayed by `ns test` and their run time, entries fetched from peers, and the crates that saved the most |
| `naspeed explain <key> [<key2>]` | Prints the inputs recorded for a cache key (rustc arguments as text, every other value as a short hash), or with two keys only the fields that differ. A key prefix works. Records are written with each miss, so keys stored by older versions have none. See [explaining a miss](./how-it-works#explaining-a-miss) |
| `naspeed explain --crate <name>` | Lists the recorded keys of a crate (or build-script package), newest first, and compares the newest two |
| `naspeed gc [--max-size-gb N] [--max-age-days D]` | Evicts store entries least-recently-used first until the store is under the cap (default 20 GB), and drops entries unused for D days (default 14). Runs on its own in the background at most once a day; `NASPEED_NO_AUTO_GC=1` turns that off |
| `naspeed gc --targets [--max-age-days D]` | Removes stale `-<hash>` variants and old incremental sessions from registered target dirs. Kept: the newest variant of each crate, the newest of each flavor (features, profile, target, flags: `check`, `build` and `test` variants stay) used within D days (default 14), and everything they depend on. `ns dev` runs this sweep on its own project every 30 minutes |
| `naspeed gc --dedup` | Replaces byte-identical files of 64 KiB or more across target dirs with clones |
| `naspeed purge --target <dir>` | Deletes the artifacts naspeed restored into a target dir, plus their fingerprints |
| `naspeed build --target universal2-apple-darwin` | Builds both macOS architectures, then runs `lipo -create` |
| `naspeed build --target x86_64-unknown-linux-gnu.2.17` | Links against glibc 2.17 through zig, in a separate target dir |
| `naspeed setup --jobs N` | Also writes `build.jobs = N`; without it setup leaves parallelism to memory admission and removes a `jobs` an older setup wrote |
| `naspeed setup --cross` | Installs zig linker shims for Linux gnu/musl and windows-gnu, and the msvc SDK if `--accept-msvc-license` is given |
| `naspeed uninstall [--purge]` | Undoes exactly the keys setup changed; `--purge` also deletes the store |

To verify the cache instead of trusting it, set `NASPEED_CHECK=1` for a build:
each hit is restored as usual and also recompiled into a throwaway dir for
comparison (see [check mode](./how-it-works#check-mode)).

Every `gc` mode takes `--dry-run`, and `--exclude <dir>` (repeatable) to leave
a project you are actively developing alone.

The project-level commands (`ns dev`, `ns test`, `ns release`, `ns image`,
`ns ci init`, `ns cache …`) are described in [ns front-end](./ns). `ns dev`
supports Cargo workspaces and Go modules/workspaces. `ns release` and
`ns image` support Go modules as described there; the remaining build and
test commands are Cargo-specific.

# Configuration

naspeed reads `~/.config/naspeed/config.toml`, which `setup` creates:

```toml
stores = ["/Volumes/Work/.naspeed"]
slots = 8           # cap on concurrent rustc; default: CPUs, at most one per 2 GiB of RAM
min_free_mem_mb = 1024  # kept free on top of running rustc reservations; within the cap, memory decides how many run (0: no memory admission)
store_cap_gb = 20
store_max_age_days = 14
min_free_disk_pct = 10   # below this share of free space on the store's volume, misses are not stored
build_script_cache = true
workspace_cache = true
rust_action_cache = false  # local, verified action results for workspace libraries
workspace_cache_max_entry_mb = 256  # workspace crates with bigger outputs are compiled but not stored (0: no limit)
executable_cache = true  # cache linked binaries and test harnesses
executable_cache_max_entry_mb = 1024  # executables with bigger outputs (debug info included) are linked but not stored (0: no limit)
cow_mode = "auto"   # auto | copy | hardlink (hardlink: opt-in, objects stay read-only)
warm_incremental = true  # rebuild incremental state of restored workspace crates in the background, on idle capacity only
remotes = []        # peer stores, e.g. ["http://desktop.tailnet-name.ts.net:7878"]
remote_token_file = "~/.config/naspeed/remote.token"
remote_wait_ms = 500       # how long a peer lookup may take before compiling locally
remote_required = false    # CI: a peer that cannot be asked fails the compile
export_executables = "fill" # `cache export`: "fill" (after libraries, in the room left), "yes" or "no"
```

Project-level settings for `ns` live in [`ns.toml`](./ns#ns-toml).

## Environment variables

These override the file:

| Variable | Effect |
|---|---|
| `NASPEED_STORE` | Use this store |
| `NASPEED_SLOTS` | Number of slots |
| `NASPEED_MIN_FREE_MEM_MB` | Memory kept free on top of rustc reservations (0: memory admission off) |
| `NASPEED_COW_MODE` | Copy mode |
| `NASPEED_CONFIG_DIR` | Config directory |
| `NASPEED_DISABLE=1` | Pass every call through |
| `NASPEED_BUILD_SCRIPT_CACHE=0` | Run build scripts uncached |
| `NASPEED_UPDATE_CHECK=0` | No update notice in `ns dev` |
| `NASPEED_WORKSPACE_CACHE=0` | Do not cache workspace crates |
| `NASPEED_RUST_ACTION_CACHE=1` | Enable the [native Rust action cache](./how-it-works#native-rust-action-cache) |
| `NASPEED_WORKSPACE_CACHE_MAX_ENTRY_MB` | Size limit for a stored workspace crate (0: none) |
| `NASPEED_EXECUTABLE_CACHE=0` | Do not cache [binaries and test harnesses](./how-it-works#binaries-and-test-harnesses) |
| `NASPEED_EXECUTABLE_CACHE_MAX_ENTRY_MB` | Size limit for a stored executable (0: none) |
| `NASPEED_MIN_FREE_DISK_PCT` | Free-space floor for storing misses (0: off) |
| `NASPEED_NO_AUTO_GC=1` | No background trim (daily, or every 30 min below the free-space floor), and no target sweep in `ns dev` |
| `NASPEED_WARM_INCREMENTAL=0` | No background incremental warm-up after a hit |
| `NASPEED_REMOTES=url,url` | Peer stores for this shell (empty: none) |
| `NASPEED_REMOTE_TOKEN` | Token for peers and `serve` |
| `NASPEED_REMOTE_CONNECT_MS` | Connect timeout per peer (default 800) |
| `NASPEED_REMOTE_WAIT_MS` | Longest a [peer lookup](./peer-cache#a-slow-peer-never-stalls-a-build) may take (default 500) |
| `NASPEED_REMOTE_REQUIRED=1` | A peer that is down, too slow or sends bad data fails the compile instead of compiling locally |
| `NASPEED_EXPORT_EXECUTABLES` | `fill`, `yes` or `no`: executable entries in `cache export` |
| `NASPEED_LOG=naspeed=debug` | Turn on logging |
| `NO_COLOR=1` | Plain log lines, no colors |
| `CLICOLOR_FORCE=1` | Colored log lines even when stderr is not a terminal (GitHub Actions is colored by default) |
| `NASPEED_UI_INDENT=<n>` | Start log lines `n` levels deep, so a wrapper's own steps can nest naspeed's (naspeed-action sets it) |

Command output is a tree of log lines on stderr: `• step` at the top, nested
`• detail` lines, `key=value` fields in one column and `• took: 12s` under
slow steps. Program output stays on stdout: test binaries,
`naspeed stats --json`, the image digest of `ns image`.
| `NASPEED_LOG_FILE=<path>` | Write logs to this file |

`NASPEED_DISABLE=1` affects only later builds; see [Limits](./limits).

# Peer cache over Tailscale

A store can serve other machines, so a laptop gets what a desktop or a build
VPS already compiled:

```sh
# on the machine with the warm store (binds its Tailscale IP, port 7878)
ns cache serve

# on the others, in ~/.config/naspeed/config.toml
remotes = ["http://desktop.tailnet-name.ts.net:7878"]
```

## How lookups work

On a local miss the wrapper asks each peer, in order, for the entry. It
verifies every object's blake3 hash and writes everything into the local store,
then restores as from a local hit. The next build on that machine needs no
network.

A peer that refuses or times out (`NASPEED_REMOTE_CONNECT_MS`, default 800)
three lookups in a row is skipped by every wrapper for 60 s, so being off the
tailnet costs a few timeouts, not one per crate. Any answer resets the count, so
one slow reply from a busy or distant peer does not switch it off.

Object bodies travel zstd-compressed when both sides support it: the wrapper
sends `Accept-Encoding: zstd`, and the peer compresses objects of 4 KiB and up
whose first 128 KiB shrink by at least a tenth. Anything else (small or already
compressed objects, an older peer, an older client) goes as raw bytes, so
mixed versions keep working. Either way the object is checked against the
blake3 of its decompressed bytes before it enters the store, and memory stays
bounded: bodies are streamed, never buffered whole. Keys are path-independent, so peers share entries across
checkout paths and user names. They must have the same toolchain and target,
because a different `rustc` simply misses.

## A slow peer never stalls a build

A lookup (manifest, then entry) must answer within `remote_wait_ms`
(`NASPEED_REMOTE_WAIT_MS`, default 500 ms); otherwise the crate compiles
locally, and the lookup counts toward the three failures in a row that skip
the peer for 60 s, like an unreachable one. The objects
then get a budget of what compiling would cost: the compile time the entry
recorded, at least 2 s. A download that will not finish in time, judged from
its throughput after a quarter second, is dropped and the crate compiles
locally; the peer stays in use for smaller entries.

For CI that relies on a cache server, set `remote_required = true` or
`NASPEED_REMOTE_REQUIRED=1`. Then there is no short wait and no download budget,
and a peer that is down, times out or sends bad data fails the compile with
`remote cache required … but …` instead of silently compiling. A failed lookup
is tried once more after half a second first, and a required peer is never
skipped as down, so one blip fails at most the compile it hit. A clean miss
(the peer does not have the entry) still compiles: new code always misses.
With `remote_required` set but no remote configured, every build prints a
warning (at most once a minute) and compiles locally.

## Shared cache with push

For a shared cache on a VPS, start it with `ns cache serve --allow-push` and a
token, then upload from CI or a desktop with `ns cache push http://vps:7878`.
Pushes are zstd-compressed when the peer lists `zstd` in `/v1/info` and accepts
pushes; older peers get raw bytes.

The token is the first line of `~/.config/naspeed/remote.token`
(`remote_token_file` in the config) or `NASPEED_REMOTE_TOKEN`. When set, every
request must send `Authorization: Bearer <token>`. The same token goes to every
configured remote over plain HTTP, which is fine inside a tailnet
(WireGuard-encrypted) but not across the internet.

## Trust

- Names are checked to be hex, and entries must parse and match their key.
- Output paths must stay inside the out dir and must not pass through the
  entry's own symlinks.
- File modes are limited to plain permission bits, and manifests may only name
  files inside the build.
- Objects are hash-verified after decompression, and a decompressed body may
  not exceed the object's size. A peer that stalls is cut off (see above) and
  treated as down.

No one can check that an rlib really matches its key, though, so only add peers
you would also let build your code: your own machines on your tailnet. Serving
binds the Tailscale address unless `--listen` says otherwise. Avoid `0.0.0.0`
outside a private network.

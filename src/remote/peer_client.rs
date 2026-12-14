//! Wrapper side of the peer cache: on a local miss, ask each peer for the
//! tier-1 manifest, compute the full key from it, fetch the entry and any
//! missing objects (hash-verified), and write them into the local store so
//! the normal restore path takes over. Also uploads entries (`cache push`).
//!
//! A peer that fails `DOWN_AFTER` lookups in a row (no answer, or no answer
//! within the wait) is skipped by every wrapper for `DOWN_FOR` (marker
//! files in the store's `tmp/`), so a laptop off the tailnet pays a few
//! connect timeouts, not one per crate, while one slow answer from a busy
//! or distant peer does not switch it off. Any answer resets the count.
//!
//! A remote fetch never stalls a build. The lookup (manifest and entry) must
//! answer within `remote_wait_ms`, or the peer counts as down. The objects
//! then get a budget of what compiling would cost (the entry's recorded
//! compile time, at least `MIN_FETCH_BUDGET`); a download that will not make
//! it is dropped and the crate compiles locally. With `remote_required` (CI)
//! there is no short wait and no budget, no peer is ever skipped as down, a
//! failed lookup is tried once more after `REQUIRED_RETRY_AFTER`, and a peer
//! that still cannot be asked is an error instead of a silent local build.
//! `remote_required` without any remote configured is reported, not
//! silently ignored.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, BufWriter, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use ureq::http::{self, Method, StatusCode};

use super::compression::{self, CopyError};
use super::{validate_entry, validate_manifest};
use crate::config::Settings;
use crate::store::usage_log::Record;
use crate::store::{Entry, Manifest, OutputFile, Store};

pub const DOWN_FOR: Duration = Duration::from_secs(60);
/// Failed lookups in a row (across wrappers) before a peer counts as down.
pub const DOWN_AFTER: u32 = 3;
/// Pause before the one retry of a required lookup.
const REQUIRED_RETRY_AFTER: Duration = Duration::from_millis(500);
const JSON_LIMIT: u64 = 64 << 20;
/// Objects may always take this long, whatever the entry's compile time.
const MIN_FETCH_BUDGET: Duration = Duration::from_secs(2);
/// Throughput assumed for entries that recorded no compile time.
const ASSUMED_COMPILE_BYTES_PER_SEC: u64 = 20 << 20;
/// A download is judged on its throughput once it has run this long.
const RATE_PROBE: Duration = Duration::from_millis(250);

pub struct PeerClient<'a> {
    store: &'a Store,
    peers: Vec<String>,
    token: Option<String>,
    agent: ureq::Agent,
    /// Bound on one peer's lookup; `None` with `remote_required`.
    lookup_wait: Option<Duration>,
    /// Floor of the object download budget; `None` disables the budget.
    min_fetch_budget: Option<Duration>,
    required: bool,
    /// Per peer: does it take `Content-Encoding: zstd` pushes?
    push_zstd: RefCell<HashMap<String, bool>>,
}

/// The peer did not answer; anything else (404, bad data) is not an outage.
#[derive(Debug)]
struct Unreachable(String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "peer unreachable: {}", self.0)
    }
}

impl std::error::Error for Unreachable {}

/// The peer answers, but its objects would arrive later than a local
/// compile finishes. Not an outage: smaller entries may still pay off.
#[derive(Debug)]
struct TooSlow(String);

impl std::fmt::Display for TooSlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "peer too slow: {}", self.0)
    }
}

impl std::error::Error for TooSlow {}

/// A required peer could not be asked: the compile must fail, not fall back.
#[derive(Debug)]
pub struct RemoteRequired(pub String);

impl std::fmt::Display for RemoteRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote cache required (remote_required / NASPEED_REMOTE_REQUIRED) but {}",
            self.0
        )
    }
}

impl std::error::Error for RemoteRequired {}

/// `remote_required` with no remote configured: say so on stderr (cargo
/// shows it), at most once a minute per store, and compile locally. Strict
/// mode is meant to catch a CI job whose remotes did not get configured.
fn warn_required_without_remotes(store: &Store) {
    let marker = store.tmp_dir().join("remote-required-without-remotes");
    let recent = std::fs::metadata(&marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < DOWN_FOR);
    if recent {
        return;
    }
    let _ = crate::platform::touch(&marker);
    tracing::warn!("remote_required is set but no remote is configured");
    eprintln!(
        "warning: naspeed: remote_required (NASPEED_REMOTE_REQUIRED) is set but no remote is \
         configured (remotes / NASPEED_REMOTES); compiling locally"
    );
}

/// Print a required-remote failure for cargo's output and return the exit
/// code the wrapper fails the compile with.
pub fn fail_required(e: &RemoteRequired) -> i32 {
    eprintln!("error: naspeed: {e}");
    1
}

/// Marks an error that came from the network side of a body read, so it is
/// not mistaken for a corrupt zstd stream once the decoder passes it on.
#[derive(Debug)]
struct Transport(io::Error);

impl std::fmt::Display for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Transport {}

/// A response body reader that tags its errors and counts wire bytes.
struct WireReader<R> {
    inner: R,
    bytes: u64,
}

impl<R: Read> Read for WireReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => {
                self.bytes += n as u64;
                Ok(n)
            }
            Err(e) => Err(io::Error::new(e.kind(), Transport(e))),
        }
    }
}

fn is_marked<T: std::error::Error + 'static>(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<T>())
}

/// Time left until `deadline`; an `Unreachable` once it has passed, so the
/// caller treats a peer that used up its wait like one that never answered.
fn remaining(deadline: Option<Instant>, what: &str) -> Result<Option<Duration>> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Unreachable(format!("{what}: no answer within the wait")).into());
    }
    Ok(Some(left))
}

/// Download state shared by the objects of one entry.
struct Budget {
    started: Instant,
    limit: Duration,
    /// Bytes still to fetch for the entry, and fetched so far.
    total: u64,
    done: u64,
}

impl Budget {
    fn deadline(&self) -> Instant {
        self.started + self.limit
    }

    /// Stop once the budget is spent, or as soon as the throughput seen so
    /// far says the rest cannot arrive in time.
    fn check(&self, done: u64) -> io::Result<()> {
        let elapsed = self.started.elapsed();
        let slow = |why: String| Err(io::Error::new(io::ErrorKind::TimedOut, TooSlow(why)));
        if elapsed >= self.limit {
            return slow(format!("budget of {:?} spent", self.limit));
        }
        if elapsed >= RATE_PROBE && done > 0 {
            let projected = elapsed.as_secs_f64() * self.total as f64 / done as f64;
            if projected > self.limit.as_secs_f64() {
                return slow(format!(
                    "{} bytes would take {projected:.1}s, budget {:?}",
                    self.total, self.limit
                ));
            }
        }
        Ok(())
    }
}

impl<'a> PeerClient<'a> {
    /// `None` when no peer is configured (the common, zero-cost case).
    pub fn new(store: &'a Store, settings: &Settings) -> Option<PeerClient<'a>> {
        if settings.remote_required && settings.remotes.is_empty() {
            warn_required_without_remotes(store);
            return None;
        }
        let mut client =
            PeerClient::with_peers(store, settings.remotes.clone(), settings.remote_token())?;
        client.required = settings.remote_required;
        if settings.remote_required {
            client.lookup_wait = None;
            client.min_fetch_budget = None;
        } else {
            client.lookup_wait = Some(Duration::from_millis(settings.remote_wait_ms.max(1)));
        }
        Some(client)
    }

    pub fn with_peers(
        store: &'a Store,
        peers: Vec<String>,
        token: Option<String>,
    ) -> Option<PeerClient<'a>> {
        if peers.is_empty() {
            return None;
        }
        let connect_ms = std::env::var("NASPEED_REMOTE_CONNECT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(800);
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_resolve(Some(Duration::from_secs(2)))
            .timeout_connect(Some(Duration::from_millis(connect_ms)))
            // Generous enough for a busy peer that fsyncs a pushed object;
            // the first timeout marks the peer down for `DOWN_FOR`, so only
            // one wrapper per minute ever waits this long.
            .timeout_recv_response(Some(Duration::from_secs(20)))
            .timeout_per_read(Some(Duration::from_secs(20)))
            .user_agent(concat!("naspeed/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Some(PeerClient {
            store,
            peers: peers
                .into_iter()
                .map(|p| p.trim_end_matches('/').to_owned())
                .collect(),
            token,
            agent,
            lookup_wait: None,
            min_fetch_budget: Some(MIN_FETCH_BUDGET),
            required: false,
            push_zstd: RefCell::new(HashMap::new()),
        })
    }

    fn down_marker(&self, peer: &str) -> PathBuf {
        let id = blake3::hash(peer.as_bytes()).to_hex();
        self.store
            .tmp_dir()
            .join(format!("peer-down.{}", &id.as_str()[..16]))
    }

    fn is_down(&self, peer: &str) -> bool {
        std::fs::metadata(self.down_marker(peer))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < DOWN_FOR)
    }

    fn mark_down(&self, peer: &str) {
        let _ = std::fs::write(self.down_marker(peer), peer);
    }

    /// Lookups of `peer` that failed in a row, shared by every wrapper.
    fn failure_counter(&self, peer: &str) -> PathBuf {
        let mut path = self.down_marker(peer).into_os_string();
        path.push(".failures");
        PathBuf::from(path)
    }

    /// Count a failed lookup; the `DOWN_AFTER`th in a row marks the peer
    /// down. Concurrent wrappers may lose an increment: the count only has
    /// to tell one blip from a peer that keeps failing.
    fn record_failure(&self, peer: &str) {
        let counter = self.failure_counter(peer);
        let count = std::fs::read_to_string(&counter)
            .ok()
            .and_then(|t| t.trim().parse::<u32>().ok())
            .unwrap_or(0)
            + 1;
        if count >= DOWN_AFTER {
            self.mark_down(peer);
            let _ = std::fs::remove_file(&counter);
            return;
        }
        let tmp = self.store.tmp_path("peer-failures");
        if std::fs::write(&tmp, count.to_string()).is_ok()
            && std::fs::rename(&tmp, &counter).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn record_answer(&self, peer: &str) {
        let _ = std::fs::remove_file(self.failure_counter(peer));
    }

    /// One request; `timeout` bounds the whole exchange, body included.
    fn send<B: ureq::AsSendBody>(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        timeout: Option<Duration>,
        body: B,
    ) -> Result<http::Response<ureq::Body>> {
        let mut builder = http::Request::builder().method(method).uri(url);
        if let Some(token) = &self.token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut req = builder.body(body)?;
        if timeout.is_some() {
            req = self
                .agent
                .configure_request(req)
                .timeout_global(timeout)
                .build();
        }
        self.agent
            .run(req)
            .map_err(|e| Unreachable(format!("{url}: {e}")).into())
    }

    fn request<B: ureq::AsSendBody>(
        &self,
        method: Method,
        url: &str,
        body: B,
    ) -> Result<http::Response<ureq::Body>> {
        self.send(method, url, &[], None, body)
    }

    /// GET a small JSON document; `None` on 404.
    fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        timeout: Option<Duration>,
    ) -> Result<Option<T>> {
        let mut resp = self.send(Method::GET, url, &[], timeout, ())?;
        match resp.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Ok(None),
            s => bail!("GET {url}: {s}"),
        }
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(JSON_LIMIT)
            .read_to_vec()
            .map_err(|e| Unreachable(format!("{url}: {e}")))?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    /// Ask the peers in order. On success the entry (and everything it
    /// references) is in the local store; returns its key. `Ok(None)` is a
    /// miss (or, without `remote_required`, a peer that could not be asked).
    pub fn fetch(
        &self,
        tier1: &str,
        key_for: &dyn Fn(&Manifest) -> String,
    ) -> Result<Option<String>, RemoteRequired> {
        let mut failures = Vec::new();
        for peer in &self.peers {
            // A required peer is always asked: a marker left by an earlier
            // blip must not fail the compiles that follow it.
            if !self.required && self.is_down(peer) {
                continue;
            }
            let started = Instant::now();
            let mut result = self.fetch_from(peer, tier1, key_for);
            if self.required
                && let Err(e) = &result
            {
                tracing::warn!(%peer, "required peer failed, retrying once: {e:#}");
                std::thread::sleep(REQUIRED_RETRY_AFTER);
                result = self.fetch_from(peer, tier1, key_for);
            }
            match result {
                Ok(Some((key, bytes, wire))) => {
                    self.record_answer(peer);
                    let fetch_ms = started.elapsed().as_millis() as u64;
                    self.store.append_usage(&Record::RemoteHit {
                        key: key.clone(),
                        bytes,
                        fetch_ms,
                    });
                    tracing::info!(%peer, %key, bytes, wire, fetch_ms, "fetched from peer");
                    return Ok(Some(key));
                }
                Ok(None) => self.record_answer(peer),
                Err(e) => {
                    if e.downcast_ref::<Unreachable>().is_some() {
                        if !self.required {
                            self.record_failure(peer);
                        }
                    } else {
                        self.record_answer(peer);
                    }
                    if e.downcast_ref::<TooSlow>().is_some() {
                        tracing::info!(%peer, "compiling locally: {e:#}");
                    } else {
                        tracing::warn!(%peer, "peer fetch failed: {e:#}");
                    }
                    failures.push(format!("{peer}: {e:#}"));
                }
            }
        }
        if self.required && !failures.is_empty() {
            return Err(RemoteRequired(failures.join("; ")));
        }
        Ok(None)
    }

    /// `(key, object bytes fetched, bytes on the wire)` on a hit.
    fn fetch_from(
        &self,
        peer: &str,
        tier1: &str,
        key_for: &dyn Fn(&Manifest) -> String,
    ) -> Result<Option<(String, u64, u64)>> {
        let deadline = self.lookup_wait.map(|w| Instant::now() + w);
        let url = format!("{peer}/v1/manifests/{tier1}");
        let Some(manifest) = self.get_json::<Manifest>(&url, remaining(deadline, &url)?)? else {
            return Ok(None);
        };
        validate_manifest(&manifest)?;
        let key = key_for(&manifest);
        let url = format!("{peer}/v1/entries/{key}");
        let Some(entry) = self.get_json::<Entry>(&url, remaining(deadline, &url)?)? else {
            return Ok(None);
        };
        validate_entry(&entry, &key, Some(tier1))?;
        let missing: Vec<&OutputFile> = entry
            .outputs
            .iter()
            .filter(|o| {
                !std::fs::metadata(self.store.object_path(&o.object))
                    .is_ok_and(|m| m.len() == o.size)
            })
            .collect();
        let total: u64 = missing.iter().map(|o| o.size).sum();
        let mut budget = self.min_fetch_budget.map(|floor| Budget {
            started: Instant::now(),
            limit: fetch_budget(&entry, total, floor),
            total,
            done: 0,
        });
        let mut wire = 0;
        for o in missing {
            wire += self.download_object(peer, &o.object, o.size, budget.as_mut())?;
        }
        // Same order as a local store: objects, manifest, entry.
        self.store.write_manifest(tier1, &manifest)?;
        self.store.write_entry(&entry)?;
        Ok(Some((key, total, wire)))
    }

    /// Fetch one object into the store; returns the bytes that crossed the
    /// wire (fewer than `size` when the peer compressed them).
    fn download_object(
        &self,
        peer: &str,
        hash: &str,
        size: u64,
        mut budget: Option<&mut Budget>,
    ) -> Result<u64> {
        let url = format!("{peer}/v1/objects/{hash}");
        let timeout = match &budget {
            Some(b) => Some(
                b.deadline()
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                    .ok_or_else(|| TooSlow(format!("{url}: budget spent")))?,
            ),
            None => None,
        };
        // An older peer ignores the header and sends raw bytes.
        let accept = [("Accept-Encoding", compression::ENCODING)];
        let mut resp = self.send(Method::GET, &url, &accept, timeout, ())?;
        if resp.status() != StatusCode::OK {
            bail!("GET {url}: {}", resp.status());
        }
        let zstd = resp
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case(compression::ENCODING));
        let tmp = self.store.tmp_path("peer");
        let result = (|| -> Result<u64> {
            let mut file =
                BufWriter::with_capacity(compression::BUF_BYTES, std::fs::File::create(&tmp)?);
            let mut wire = WireReader {
                inner: resp.body_mut().as_reader(),
                bytes: 0,
            };
            let base = budget.as_ref().map_or(0, |b| b.done);
            let mut progress = |got: u64| match budget.as_deref() {
                Some(b) => b.check(base + got),
                None => Ok(()),
            };
            let copied = if zstd {
                let mut dec = compression::decoder(&mut wire)
                    .map_err(|e| anyhow::anyhow!("{url}: zstd: {e}"))?;
                compression::copy_verified(&mut dec, &mut file, hash, size, &mut progress)
            } else {
                compression::copy_verified(&mut wire, &mut file, hash, size, &mut progress)
            };
            match copied {
                Ok(()) => {}
                Err(CopyError::Read(e)) if is_marked::<TooSlow>(&e) => {
                    return Err(TooSlow(format!("{url}: {e}")).into());
                }
                // A stalled or dropped transfer is an outage, not bad data.
                Err(CopyError::Read(e)) if is_marked::<Transport>(&e) => {
                    return Err(Unreachable(format!("{url}: {e}")).into());
                }
                Err(e) => bail!("object {hash} from {peer} does not verify: {e}"),
            }
            file.flush()?;
            drop(file);
            if let Some(b) = budget.as_deref_mut() {
                b.done += size;
            }
            // No fsync, as for locally ingested objects: on macOS it is
            // F_FULLFSYNC, which stalls (and can fail with EIO) on a busy
            // disk; a torn object fails the size check on restore.
            self.store.install_object(&tmp, hash)?;
            Ok(wire.bytes)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn exists(&self, url: &str) -> Result<bool> {
        let resp = self.request(Method::HEAD, url, ())?;
        match resp.status() {
            StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            s => bail!("HEAD {url}: {s}"),
        }
    }

    fn put<B: ureq::AsSendBody>(&self, url: &str, headers: &[(&str, &str)], body: B) -> Result<()> {
        let mut resp = self.send(Method::PUT, url, headers, None, body)?;
        if !resp.status().is_success() {
            let text = resp
                .body_mut()
                .with_config()
                .limit(4096)
                .read_to_string()
                .unwrap_or_default();
            bail!("PUT {url}: {} {}", resp.status(), text.trim());
        }
        Ok(())
    }

    /// Whether `peer` says (in `/v1/info`) it takes zstd-encoded pushes.
    /// Older peers do not list `encodings` and get raw bytes, and so does a
    /// read-only peer: it answers 403 before reading a body, which a raw
    /// upload of known length reports cleanly.
    fn accepts_zstd(&self, peer: &str) -> bool {
        if let Some(known) = self.push_zstd.borrow().get(peer) {
            return *known;
        }
        let yes = self
            .get_json::<serde_json::Value>(&format!("{peer}/v1/info"), None)
            .ok()
            .flatten()
            .and_then(|info| {
                let push = info.get("push")?.as_bool()?;
                let zstd = info
                    .get("encodings")?
                    .as_array()?
                    .iter()
                    .any(|e| e.as_str() == Some(compression::ENCODING));
                Some(push && zstd)
            })
            .unwrap_or(false);
        self.push_zstd.borrow_mut().insert(peer.to_owned(), yes);
        yes
    }

    /// Upload one entry unless the peer has it. Objects first, entry last,
    /// so the peer never holds an entry with missing objects. Returns the
    /// object bytes sent, `None` when the peer already had the entry.
    pub fn push_entry(&self, peer: &str, entry: &Entry) -> Result<Option<u64>> {
        let peer = peer.trim_end_matches('/');
        if self.exists(&format!("{peer}/v1/entries/{}", entry.key))? {
            return Ok(None);
        }
        let mut bytes = 0;
        for o in &entry.outputs {
            let url = format!("{peer}/v1/objects/{}", o.object);
            if self.exists(&url)? {
                continue;
            }
            let path = self.store.object_path(&o.object);
            let mut file =
                std::fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
            if self.accepts_zstd(peer) && compression::worth_compressing(&mut file, o.size)? {
                let body = compression::encoder(file, o.size, compression::WIRE_LEVEL)?;
                self.put(
                    &url,
                    &[("Content-Encoding", compression::ENCODING)],
                    ureq::SendBody::from_owned_reader(body),
                )?;
            } else {
                self.put(&url, &[], &file)?;
            }
            bytes += o.size;
        }
        let manifest = self
            .store
            .read_manifest(&entry.tier1)
            .with_context(|| format!("no manifest for {}", entry.tier1))?;
        self.put(
            &format!("{peer}/v1/manifests/{}", entry.tier1),
            &[],
            serde_json::to_vec(&manifest)?,
        )?;
        self.put(
            &format!("{peer}/v1/entries/{}", entry.key),
            &[],
            serde_json::to_vec(entry)?,
        )?;
        Ok(Some(bytes))
    }
}

/// What fetching `bytes` of `entry`'s objects may take: its recorded compile
/// time (what a hit saves), else an estimate from the size, never below
/// `floor`.
fn fetch_budget(entry: &Entry, bytes: u64, floor: Duration) -> Duration {
    let compile = if entry.compile_ms > 0 {
        Duration::from_millis(entry.compile_ms)
    } else {
        Duration::from_secs_f64(bytes as f64 / ASSUMED_COMPILE_BYTES_PER_SEC as f64)
    };
    compile.max(floor)
}

#[cfg(test)]
#[path = "peer_client_tests.rs"]
mod tests;
